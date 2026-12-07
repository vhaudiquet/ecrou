/*
 * ecrou control helper: the guest end of the host-to-guest control
 * channel.
 *
 * The host side bridges each connection on the control Unix socket to
 * one connection on ECROU_CONTROL_PORT (AF_VSOCK). This program listens
 * on that port, accepts one connection per channel, runs the exec
 * request carried by exactly one length-prefixed frame, and streams
 * its stdout and stderr back as frames tagged with the channel id. A
 * connection that drops takes the children that channel started with
 * it; the machine itself keeps waiting for the next channel.
 *
 * `--unix PATH` listens on a Unix socket instead of the vsock port.
 * That is the test and diagnostic mode: the host half connects to it
 * with no machine in between, so `cargo test` drives this program
 * directly.
 *
 * Wire format, all integers big-endian:
 *
 *   frame:    u32 payload_len | u8 kind | u32 channel | payload
 *   request:  u32 argc, { u32 len, bytes } *, u32 cwd_len, bytes,
 *             u32 envc, { u32 len, bytes } *, u32 timeout_ms
 *   exit:     i32 code
 *
 * kind is 1 EXEC, 2 STDOUT, 3 STDERR, 4 EXIT, 5 ERROR. This file and
 * crates/ecrou/src/control.rs are the two halves of that contract; they
 * change together.
 */

#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <linux/vm_sockets.h>
#include <netinet/in.h>
#include <poll.h>
#include <pty.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/stat.h>
#include <sys/socket.h>
#include <sys/types.h>
#include <sys/un.h>
#include <termios.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>
#include <utmp.h>

#define FRAME_EXEC 1
#define FRAME_STDOUT 2
#define FRAME_STDERR 3
#define FRAME_EXIT 4
#define FRAME_ERROR 5
#define FRAME_STDIN 6
#define FRAME_PTY_OPEN 7
#define FRAME_PTY_RESIZE 8
#define FRAME_PTY_DATA 9
#define FRAME_PORT_OPEN 10
#define FRAME_PORT_OK 11

#define FRAME_HEADER 9u
#define MAX_FRAME (1024u * 1024u)
#define MAX_OUTPUT (32u * 1024u)
#define MAX_DATA (32u * 1024u)
#define MAX_ARGS 4096u
#define MAX_BUFFERED (1024u * 1024u)
#define MAX_CHANNELS 64

struct exec_request {
    char **argv;
    char **envp;
    char *cwd;
    uint32_t timeout_ms;
};

struct pty_request {
    char **argv;
    char **envp;
    char *cwd;
    uint16_t cols;
    uint16_t rows;
};

static uint16_t be16(const unsigned char *p) {
    return (uint16_t)(((uint16_t)p[0] << 8) | (uint16_t)p[1]);
}

static uint32_t be32(const unsigned char *p) {
    return ((uint32_t)p[0] << 24) | ((uint32_t)p[1] << 16) |
           ((uint32_t)p[2] << 8) | (uint32_t)p[3];
}

static void put_be32(unsigned char *p, uint32_t v) {
    p[0] = (unsigned char)(v >> 24);
    p[1] = (unsigned char)(v >> 16);
    p[2] = (unsigned char)(v >> 8);
    p[3] = (unsigned char)v;
}

static int read_full(int fd, void *buf, size_t len) {
    unsigned char *p = buf;
    while (len > 0) {
        ssize_t n = read(fd, p, len);
        if (n < 0) {
            if (errno == EINTR) {
                continue;
            }
            return -1;
        }
        if (n == 0) {
            return -1;
        }
        p += (size_t)n;
        len -= (size_t)n;
    }
    return 0;
}

static int write_full(int fd, const void *buf, size_t len) {
    const unsigned char *p = buf;
    while (len > 0) {
        ssize_t n = write(fd, p, len);
        if (n < 0) {
            if (errno == EINTR) {
                continue;
            }
            return -1;
        }
        p += (size_t)n;
        len -= (size_t)n;
    }
    return 0;
}

static int write_frame(int fd, uint8_t kind, uint32_t channel,
                       const void *payload, uint32_t len) {
    unsigned char header[FRAME_HEADER];
    put_be32(header, len);
    header[4] = kind;
    put_be32(header + 5, channel);
    if (write_full(fd, header, sizeof(header)) != 0) {
        return -1;
    }
    if (len > 0 && write_full(fd, payload, len) != 0) {
        return -1;
    }
    return 0;
}

/*
 * The socket runs nonblocking once the first frame is consumed. This
 * reader keeps the partial header and payload between polls, so a
 * host chunk split across reads never becomes a malformed frame.
 */
struct frame_reader {
    unsigned char header[FRAME_HEADER];
    size_t header_have;
    uint8_t kind;
    uint32_t channel;
    unsigned char *payload;
    uint32_t payload_len;
    uint32_t payload_have;
};

static void frame_reader_reset(struct frame_reader *r) {
    free(r->payload);
    memset(r, 0, sizeof(*r));
}

/* 2: one frame is ready, 1: would block, 0: clean EOF, -1: error. */
static int frame_reader_read(struct frame_reader *r, int fd) {
    for (;;) {
        if (r->header_have < FRAME_HEADER) {
            ssize_t n = recv(fd, r->header + r->header_have,
                             FRAME_HEADER - r->header_have, MSG_DONTWAIT);
            if (n < 0) {
                if (errno == EINTR) {
                    continue;
                }
                if (errno == EAGAIN || errno == EWOULDBLOCK) {
                    return 1;
                }
                return -1;
            }
            if (n == 0) {
                return (r->header_have == 0 && r->payload_have == 0) ? 0 : -1;
            }
            r->header_have += (size_t)n;
            if (r->header_have < FRAME_HEADER) {
                continue;
            }
            r->payload_len = be32(r->header);
            r->kind = r->header[4];
            r->channel = be32(r->header + 5);
            if (r->payload_len > MAX_FRAME) {
                return -1;
            }
            r->payload_have = 0;
            if (r->payload_len > 0) {
                r->payload = malloc(r->payload_len);
                if (r->payload == NULL) {
                    return -1;
                }
            }
        }
        if (r->payload_have < r->payload_len) {
            ssize_t n = recv(fd, r->payload + r->payload_have,
                             r->payload_len - r->payload_have, MSG_DONTWAIT);
            if (n < 0) {
                if (errno == EINTR) {
                    continue;
                }
                if (errno == EAGAIN || errno == EWOULDBLOCK) {
                    return 1;
                }
                return -1;
            }
            if (n == 0) {
                return -1;
            }
            r->payload_have += (uint32_t)n;
        }
        if (r->payload_have == r->payload_len) {
            return 2;
        }
    }
}

/*
 * Bytes waiting for a nonblocking destination. A partial write keeps
 * the remainder; the poll loop asks for POLLOUT until it drains.
 */
struct byte_buffer {
    unsigned char *data;
    size_t len;
    size_t off;
};

static void byte_buffer_free(struct byte_buffer *b) {
    free(b->data);
    memset(b, 0, sizeof(*b));
}

static int byte_buffer_append(struct byte_buffer *b, const void *data,
                              size_t len) {
    if (len == 0) {
        return 0;
    }
    if (b->off > 0 && b->off == b->len) {
        b->len = 0;
        b->off = 0;
    }
    size_t have = b->len - b->off;
    if (len > MAX_BUFFERED - have) {
        return -1;
    }
    if (b->off > 0) {
        memmove(b->data, b->data + b->off, have);
        b->len = have;
        b->off = 0;
    }
    if (b->len + len > MAX_BUFFERED) {
        return -1;
    }
    unsigned char *grown = realloc(b->data, b->len + len);
    if (grown == NULL) {
        return -1;
    }
    b->data = grown;
    memcpy(b->data + b->len, data, len);
    b->len += len;
    return 0;
}

/* 1: drained, 0: would block, -1: error. */
static int byte_buffer_flush(int fd, struct byte_buffer *b) {
    while (b->off < b->len) {
        ssize_t n = write(fd, b->data + b->off, b->len - b->off);
        if (n < 0) {
            if (errno == EINTR) {
                continue;
            }
            if (errno == EAGAIN || errno == EWOULDBLOCK) {
                return 0;
            }
            return -1;
        }
        if (n == 0) {
            return 0;
        }
        b->off += (size_t)n;
    }
    b->off = 0;
    b->len = 0;
    return 1;
}

static int set_nonblocking(int fd) {
    int flags = fcntl(fd, F_GETFL, 0);
    if (flags < 0) {
        return -1;
    }
    return fcntl(fd, F_SETFL, flags | O_NONBLOCK);
}

/* Reap a child without letting a stop or a signal escape the loop:
 * waitpid returns EINTR for handled signals. */
static int wait_child(pid_t pid, int *status) {
    while (waitpid(pid, status, 0) < 0) {
        if (errno != EINTR) {
            return -1;
        }
    }
    return 0;
}

/* A terminal channel failure: diagnostic text, then the exit code a
 * shell uses for "cannot execute". */
static void fail_channel(int fd, uint32_t channel, const char *message) {
    write_frame(fd, FRAME_ERROR, channel, message, (uint32_t)strlen(message));
    unsigned char code[4];
    put_be32(code, 126);
    write_frame(fd, FRAME_EXIT, channel, code, sizeof(code));
}

/* A non-terminal failure: no command exists to report an exit for. */
static void error_only(int fd, uint32_t channel, const char *message) {
    write_frame(fd, FRAME_ERROR, channel, message, (uint32_t)strlen(message));
}

static int read_frame(int fd, uint8_t *kind, uint32_t *channel,
                      unsigned char **payload, uint32_t *len) {
    unsigned char header[FRAME_HEADER];
    if (read_full(fd, header, sizeof(header)) != 0) {
        return -1;
    }
    *len = be32(header);
    *kind = header[4];
    *channel = be32(header + 5);
    if (*len > MAX_FRAME) {
        return -1;
    }
    *payload = NULL;
    if (*len > 0) {
        *payload = malloc(*len);
        if (*payload == NULL) {
            return -1;
        }
        if (read_full(fd, *payload, *len) != 0) {
            free(*payload);
            *payload = NULL;
            return -1;
        }
    }
    return 0;
}

static void free_strings(char **items, uint32_t count) {
    if (items == NULL) {
        return;
    }
    for (uint32_t i = 0; i < count; i++) {
        free(items[i]);
    }
    free(items);
}

static void free_command(char ***argvp, char **cwdp, char ***envpp) {
    if (*argvp != NULL) {
        uint32_t count = 0;
        while ((*argvp)[count] != NULL) {
            count++;
        }
        free_strings(*argvp, count);
        *argvp = NULL;
    }
    if (*envpp != NULL) {
        uint32_t count = 0;
        while ((*envpp)[count] != NULL) {
            count++;
        }
        free_strings(*envpp, count);
        *envpp = NULL;
    }
    free(*cwdp);
    *cwdp = NULL;
}

static void free_request(struct exec_request *req) {
    free_command(&req->argv, &req->cwd, &req->envp);
    req->timeout_ms = 0;
}

static void free_pty_request(struct pty_request *req) {
    free_command(&req->argv, &req->cwd, &req->envp);
    req->cols = 0;
    req->rows = 0;
}

/* Copy the next length-prefixed string out of a request payload. */
static int take_string(const unsigned char *buf, uint32_t len, uint32_t *off,
                       char **out) {
    if (*off > len || len - *off < 4) {
        return -1;
    }
    uint32_t n = be32(buf + *off);
    *off += 4;
    if (n > len - *off) {
        return -1;
    }
    if (memchr(buf + *off, '\0', n) != NULL) {
        return -1;
    }
    char *s = malloc((size_t)n + 1);
    if (s == NULL) {
        return -1;
    }
    memcpy(s, buf + *off, n);
    s[n] = '\0';
    *off += n;
    *out = s;
    return 0;
}

static int take_count(const unsigned char *buf, uint32_t len, uint32_t *off,
                      uint32_t *count, uint32_t limit) {
    if (*off > len || len - *off < 4) {
        return -1;
    }
    *count = be32(buf + *off);
    *off += 4;
    /* Every entry needs at least its four-byte length prefix. */
    if (*count > limit || *count > (len - *off) / 4) {
        return -1;
    }
    return 0;
}

/* Parse the argv, cwd, and env shared by EXEC and PTY_OPEN. */
static int parse_command(const unsigned char *buf, uint32_t len, uint32_t *off,
                         char ***argvp, char **cwdp, char ***envpp) {
    uint32_t argc = 0;
    if (take_count(buf, len, off, &argc, MAX_ARGS) != 0 || argc == 0) {
        return -1;
    }
    char **argv = calloc((size_t)argc + 1, sizeof(char *));
    if (argv == NULL) {
        return -1;
    }
    for (uint32_t i = 0; i < argc; i++) {
        if (take_string(buf, len, off, &argv[i]) != 0) {
            free_strings(argv, argc);
            return -1;
        }
    }
    char *cwd = NULL;
    if (take_string(buf, len, off, &cwd) != 0) {
        free_strings(argv, argc);
        return -1;
    }
    uint32_t envc = 0;
    if (take_count(buf, len, off, &envc, MAX_ARGS) != 0) {
        free(cwd);
        free_strings(argv, argc);
        return -1;
    }
    char **envp = calloc((size_t)envc + 1, sizeof(char *));
    if (envp == NULL) {
        free(cwd);
        free_strings(argv, argc);
        return -1;
    }
    for (uint32_t i = 0; i < envc; i++) {
        if (take_string(buf, len, off, &envp[i]) != 0) {
            free_strings(envp, envc);
            free(cwd);
            free_strings(argv, argc);
            return -1;
        }
    }
    *argvp = argv;
    *cwdp = cwd;
    *envpp = envp;
    return 0;
}

static int parse_request(const unsigned char *buf, uint32_t len,
                         struct exec_request *req) {
    uint32_t off = 0;
    memset(req, 0, sizeof(*req));
    if (parse_command(buf, len, &off, &req->argv, &req->cwd, &req->envp) != 0) {
        return -1;
    }
    if (off > len || len - off < 4) {
        free_request(req);
        return -1;
    }
    req->timeout_ms = be32(buf + off);
    off += 4;
    if (off != len) {
        free_request(req);
        return -1;
    }
    return 0;
}

static int parse_pty_request(const unsigned char *buf, uint32_t len,
                             struct pty_request *req) {
    uint32_t off = 0;
    memset(req, 0, sizeof(*req));
    if (parse_command(buf, len, &off, &req->argv, &req->cwd, &req->envp) != 0) {
        return -1;
    }
    if (off > len || len - off < 4) {
        free_pty_request(req);
        return -1;
    }
    req->cols = be16(buf + off);
    req->rows = be16(buf + off + 2);
    off += 4;
    if (off != len) {
        free_pty_request(req);
        return -1;
    }
    return 0;
}

static int64_t now_ms(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (int64_t)ts.tv_sec * 1000 + ts.tv_nsec / 1000000;
}

static void close_fd(int *fd) {
    if (*fd >= 0) {
        close(*fd);
        *fd = -1;
    }
}

static void kill_child(pid_t pid) {
    if (pid > 0) {
        kill(-pid, SIGKILL);
        kill(pid, SIGKILL);
        while (waitpid(pid, NULL, 0) < 0 && errno == EINTR) {
        }
    }
}

/*
 * Run one exec channel: parse the request frame, fork the command,
 * relay both streams, report the exit. The socket is the lifeline: a
 * hangup closes stdin; a failed output write or a timeout kills the
 * command. Incoming STDIN frames feed the child until EOF or exit.
 */
static void run_exec(int fd, uint32_t channel, const unsigned char *payload,
                     uint32_t len) {
    struct exec_request req;
    if (parse_request(payload, len, &req) != 0) {
        fail_channel(fd, channel, "malformed EXEC frame");
        return;
    }

    int in_pipe[2] = {-1, -1};
    int out_pipe[2] = {-1, -1};
    int err_pipe[2] = {-1, -1};
    if (pipe(in_pipe) != 0 || pipe(out_pipe) != 0 || pipe(err_pipe) != 0) {
        close_fd(&in_pipe[0]);
        close_fd(&in_pipe[1]);
        close_fd(&out_pipe[0]);
        close_fd(&out_pipe[1]);
        close_fd(&err_pipe[0]);
        close_fd(&err_pipe[1]);
        fail_channel(fd, channel, "cannot create pipes");
        free_request(&req);
        return;
    }
    if (set_nonblocking(in_pipe[1]) != 0) {
        close_fd(&in_pipe[0]);
        close_fd(&in_pipe[1]);
        close_fd(&out_pipe[0]);
        close_fd(&out_pipe[1]);
        close_fd(&err_pipe[0]);
        close_fd(&err_pipe[1]);
        fail_channel(fd, channel, "cannot set up stdin");
        free_request(&req);
        return;
    }

    /* Both sides set the group so a timeout or a hangup can kill the
     * whole command, including anything it spawned. */
    pid_t pid = fork();
    if (pid == 0) {
        setpgid(0, 0);
        signal(SIGCHLD, SIG_DFL);
        /* The helper ignores SIGPIPE (a dropped host must not kill it);
         * the command gets the normal disposition back. */
        signal(SIGPIPE, SIG_DFL);
        dup2(in_pipe[0], STDIN_FILENO);
        dup2(out_pipe[1], STDOUT_FILENO);
        dup2(err_pipe[1], STDERR_FILENO);
        close(in_pipe[0]);
        close(in_pipe[1]);
        close(out_pipe[0]);
        close(out_pipe[1]);
        close(err_pipe[0]);
        close(err_pipe[1]);
        if (req.cwd != NULL && req.cwd[0] != '\0') {
            if (chdir(req.cwd) != 0) {
                _exit(126);
            }
        }
        execvpe(req.argv[0], req.argv, req.envp);
        _exit(errno == ENOENT ? 127 : 126);
    }
    if (pid < 0) {
        close_fd(&in_pipe[0]);
        close_fd(&in_pipe[1]);
        close_fd(&out_pipe[0]);
        close_fd(&out_pipe[1]);
        close_fd(&err_pipe[0]);
        close_fd(&err_pipe[1]);
        fail_channel(fd, channel, "cannot fork the command");
        free_request(&req);
        return;
    }
    setpgid(pid, pid);
    close_fd(&in_pipe[0]);
    close_fd(&out_pipe[1]);
    close_fd(&err_pipe[1]);

    int in_fd = in_pipe[1];
    int out_fd = out_pipe[0];
    int err_fd = err_pipe[0];
    int stdin_open = 1;
    int stdin_eof = 0;
    int control_open = 1;
    int timed_out = 0;
    int dropped = 0;
    int status = 0;
    int reaped = 0;
    int64_t deadline = 0;
    struct frame_reader reader;
    struct byte_buffer stdin_buf;
    memset(&reader, 0, sizeof(reader));
    memset(&stdin_buf, 0, sizeof(stdin_buf));
    if (req.timeout_ms > 0) {
        deadline = now_ms() + (int64_t)req.timeout_ms;
    }

    while (!dropped) {
        /* The child can close its output and keep reading stdin; only
         * a reaped child means the channel is over. */
        if (out_fd < 0 && err_fd < 0) {
            pid_t w = waitpid(pid, &status, WNOHANG);
            if (w == pid) {
                reaped = 1;
                break;
            }
            if (w < 0 && errno != EINTR) {
                dropped = 1;
                break;
            }
        }

        struct pollfd fds[4];
        fds[0].fd = control_open ? fd : -1;
        fds[0].events = POLLIN | POLLRDHUP;
        fds[0].revents = 0;
        fds[1].fd = out_fd;
        fds[1].events = POLLIN;
        fds[1].revents = 0;
        fds[2].fd = err_fd;
        fds[2].events = POLLIN;
        fds[2].revents = 0;
        fds[3].fd = (stdin_open && stdin_buf.off < stdin_buf.len) ? in_fd : -1;
        fds[3].events = POLLOUT;
        fds[3].revents = 0;

        int wait_ms = (out_fd < 0 && err_fd < 0) ? 100 : -1;
        if (deadline != 0) {
            int64_t left = deadline - now_ms();
            if (left <= 0) {
                /* The command may have exited between the last poll
                 * and the deadline; reap it before declaring a
                 * timeout, so its own code wins that race. */
                pid_t w = waitpid(pid, &status, WNOHANG);
                if (w == pid) {
                    reaped = 1;
                } else {
                    timed_out = 1;
                    kill_child(pid);
                    reaped = 1;
                }
                break;
            }
            if (wait_ms < 0 || left < wait_ms) {
                wait_ms = (int)left;
            }
        }

        int rc = poll(fds, 4, wait_ms);
        if (rc < 0) {
            if (errno == EINTR) {
                continue;
            }
            dropped = 1;
            break;
        }
        if (rc == 0) {
            continue;
        }

        if (control_open &&
            (fds[0].revents & (POLLIN | POLLHUP | POLLERR | POLLRDHUP | POLLNVAL)) != 0) {
            for (;;) {
                int state = frame_reader_read(&reader, fd);
                if (state == 0) {
                    stdin_eof = 1;
                    control_open = 0;
                    break;
                }
                if (state < 0) {
                    dropped = 1;
                    break;
                }
                if (state == 1) {
                    break;
                }
                if (reader.kind == FRAME_STDIN) {
                    if (reader.payload_len == 0) {
                        /* An empty STDIN frame is the transport-friendly
                         * EOF; a half-closed bridge may drop the rest
                         * of the channel before the exit frame. */
                        stdin_eof = 1;
                    } else if (reader.payload_len > MAX_DATA ||
                               byte_buffer_append(&stdin_buf, reader.payload,
                                                  reader.payload_len) != 0) {
                        frame_reader_reset(&reader);
                        dropped = 1;
                        break;
                    }
                }
                frame_reader_reset(&reader);
            }
            if (dropped) {
                break;
            }
        }

        if (fds[3].fd >= 0 &&
            (fds[3].revents & (POLLOUT | POLLERR | POLLHUP | POLLNVAL)) != 0) {
            if ((fds[3].revents & POLLOUT) != 0 &&
                byte_buffer_flush(in_fd, &stdin_buf) < 0) {
                close_fd(&in_fd);
                stdin_open = 0;
            }
            if ((fds[3].revents & (POLLERR | POLLHUP | POLLNVAL)) != 0) {
                close_fd(&in_fd);
                stdin_open = 0;
            }
        }
        if (stdin_eof && stdin_open && stdin_buf.off == stdin_buf.len) {
            close_fd(&in_fd);
            stdin_open = 0;
        }

        if (out_fd >= 0 && (fds[1].revents & (POLLIN | POLLHUP | POLLERR | POLLNVAL)) != 0) {
            unsigned char buf[MAX_OUTPUT];
            ssize_t n = read(out_fd, buf, sizeof(buf));
            if (n > 0) {
                if (write_frame(fd, FRAME_STDOUT, channel, buf,
                                (uint32_t)n) != 0) {
                    dropped = 1;
                    break;
                }
            } else if (n == 0 || (errno != EINTR && errno != EAGAIN)) {
                close_fd(&out_fd);
            }
        }
        if (err_fd >= 0 && (fds[2].revents & (POLLIN | POLLHUP | POLLERR | POLLNVAL)) != 0) {
            unsigned char buf[MAX_OUTPUT];
            ssize_t n = read(err_fd, buf, sizeof(buf));
            if (n > 0) {
                if (write_frame(fd, FRAME_STDERR, channel, buf,
                                (uint32_t)n) != 0) {
                    dropped = 1;
                    break;
                }
            } else if (n == 0 || (errno != EINTR && errno != EAGAIN)) {
                close_fd(&err_fd);
            }
        }
    }

    if (dropped || (timed_out && !reaped)) {
        kill_child(pid);
        reaped = 1;
    }
    if (!reaped) {
        wait_child(pid, &status);
    }
    close_fd(&in_fd);
    close_fd(&out_fd);
    close_fd(&err_fd);
    frame_reader_reset(&reader);
    byte_buffer_free(&stdin_buf);

    if (dropped) {
        free_request(&req);
        return;
    }
    if (timed_out) {
        char msg[64];
        int n = snprintf(msg, sizeof(msg), "timed out after %u ms",
                         req.timeout_ms);
        if (n > 0) {
            write_frame(fd, FRAME_ERROR, channel, msg, (uint32_t)n);
        }
    }

    int32_t code;
    if (timed_out) {
        code = 124;
    } else if (WIFEXITED(status)) {
        code = WEXITSTATUS(status);
    } else if (WIFSIGNALED(status)) {
        code = 128 + WTERMSIG(status);
    } else {
        code = 126;
    }
    unsigned char exit_payload[4];
    put_be32(exit_payload, (uint32_t)code);
    write_frame(fd, FRAME_EXIT, channel, exit_payload, 4);
    free_request(&req);
}

/* Wait up to `ms` for a child that already got its hangup. */
static int wait_briefly(pid_t pid, int *status, int ms) {
    int64_t deadline = now_ms() + ms;
    for (;;) {
        pid_t w = waitpid(pid, status, WNOHANG);
        if (w == pid) {
            return 1;
        }
        if (w < 0 && errno != EINTR) {
            return -1;
        }
        if (now_ms() >= deadline) {
            return 0;
        }
        struct timespec ts;
        ts.tv_sec = 0;
        ts.tv_nsec = 10 * 1000 * 1000;
        nanosleep(&ts, NULL);
    }
}

/*
 * Run one pty channel: the terminal is one output stream, STDIN is
 * keyboard input, and PTY_RESIZE changes the window size. A control
 * hangup closes the master, which sends SIGHUP to the foreground
 * group; a short grace period keeps the worker from parking in
 * waitpid when the command ignores it.
 */
static void run_pty(int fd, uint32_t channel, const unsigned char *payload,
                    uint32_t len) {
    struct pty_request req;
    if (parse_pty_request(payload, len, &req) != 0) {
        fail_channel(fd, channel, "malformed PTY_OPEN frame");
        return;
    }

    int master = -1;
    int slave = -1;
    if (openpty(&master, &slave, NULL, NULL, NULL) != 0) {
        fail_channel(fd, channel, "cannot open a pseudo-terminal");
        free_pty_request(&req);
        return;
    }
    struct winsize ws;
    memset(&ws, 0, sizeof(ws));
    ws.ws_col = req.cols;
    ws.ws_row = req.rows;
    if (ioctl(slave, TIOCSWINSZ, &ws) != 0) {
        close_fd(&master);
        close_fd(&slave);
        fail_channel(fd, channel, "cannot size the pseudo-terminal");
        free_pty_request(&req);
        return;
    }

    pid_t pid = fork();
    if (pid == 0) {
        signal(SIGCHLD, SIG_DFL);
        signal(SIGPIPE, SIG_DFL);
        close(master);
        /* A new session with the slave as the controlling terminal. */
        if (login_tty(slave) != 0) {
            _exit(126);
        }
        if (req.cwd != NULL && req.cwd[0] != '\0') {
            if (chdir(req.cwd) != 0) {
                _exit(126);
            }
        }
        execvpe(req.argv[0], req.argv, req.envp);
        _exit(errno == ENOENT ? 127 : 126);
    }
    if (pid < 0) {
        close_fd(&master);
        close_fd(&slave);
        fail_channel(fd, channel, "cannot fork the command");
        free_pty_request(&req);
        return;
    }
    close_fd(&slave);
    if (set_nonblocking(master) != 0) {
        close_fd(&master);
        kill_child(pid);
        fail_channel(fd, channel, "cannot set up the pseudo-terminal");
        free_pty_request(&req);
        return;
    }

    int control_open = 1;
    int master_open = 1;
    int hung_up = 0;
    int dropped = 0;
    int status = 0;
    struct frame_reader reader;
    struct byte_buffer input;
    memset(&reader, 0, sizeof(reader));
    memset(&input, 0, sizeof(input));

    while (control_open && master_open && !dropped) {
        struct pollfd fds[2];
        fds[0].fd = control_open ? fd : -1;
        fds[0].events = POLLIN | POLLRDHUP;
        fds[0].revents = 0;
        fds[1].fd = master_open ? master : -1;
        fds[1].events = POLLIN;
        if (input.off < input.len) {
            fds[1].events |= POLLOUT;
        }
        fds[1].revents = 0;

        int rc = poll(fds, 2, -1);
        if (rc < 0) {
            if (errno == EINTR) {
                continue;
            }
            dropped = 1;
            break;
        }
        if (rc == 0) {
            continue;
        }

        if (control_open &&
            (fds[0].revents & (POLLIN | POLLHUP | POLLERR | POLLRDHUP | POLLNVAL)) != 0) {
            for (;;) {
                int state = frame_reader_read(&reader, fd);
                if (state == 0) {
                    control_open = 0;
                    close_fd(&master);
                    master_open = 0;
                    if (wait_briefly(pid, &status, 250) != 1) {
                        kill_child(pid);
                    }
                    hung_up = 1;
                    break;
                }
                if (state < 0) {
                    dropped = 1;
                    break;
                }
                if (state == 1) {
                    break;
                }
                if (reader.kind == FRAME_STDIN) {
                    if (reader.payload_len > MAX_DATA ||
                        byte_buffer_append(&input, reader.payload,
                                           reader.payload_len) != 0) {
                        frame_reader_reset(&reader);
                        dropped = 1;
                        break;
                    }
                } else if (reader.kind == FRAME_PTY_RESIZE &&
                           reader.payload_len == 4) {
                    struct winsize size;
                    memset(&size, 0, sizeof(size));
                    size.ws_col = be16(reader.payload);
                    size.ws_row = be16(reader.payload + 2);
                    ioctl(master, TIOCSWINSZ, &size);
                }
                frame_reader_reset(&reader);
            }
            if (dropped || hung_up) {
                break;
            }
        }

        if (fds[1].revents & POLLOUT) {
            if (byte_buffer_flush(master, &input) < 0) {
                dropped = 1;
                break;
            }
        }
        if (fds[1].revents & (POLLIN | POLLHUP | POLLERR | POLLNVAL)) {
            unsigned char buf[MAX_OUTPUT];
            ssize_t n = read(master, buf, sizeof(buf));
            if (n > 0) {
                if (write_frame(fd, FRAME_PTY_DATA, channel, buf,
                                (uint32_t)n) != 0) {
                    dropped = 1;
                    break;
                }
            } else if (n == 0 || (errno != EINTR && errno != EAGAIN)) {
                master_open = 0;
                close_fd(&master);
            }
        }
    }

    if (dropped) {
        close_fd(&master);
        kill_child(pid);
    }
    frame_reader_reset(&reader);
    byte_buffer_free(&input);
    if (hung_up || dropped) {
        free_pty_request(&req);
        return;
    }

    close_fd(&master);
    wait_child(pid, &status);
    int32_t code = 126;
    if (WIFEXITED(status)) {
        code = WEXITSTATUS(status);
    } else if (WIFSIGNALED(status)) {
        code = 128 + WTERMSIG(status);
    }
    unsigned char exit_payload[4];
    put_be32(exit_payload, (uint32_t)code);
    write_frame(fd, FRAME_EXIT, channel, exit_payload, 4);
    free_pty_request(&req);
}

/*
 * Run one port channel: connect to a loopback TCP port from inside the
 * guest, acknowledge, then pump raw bytes in both directions until
 * both halves close. TSI carries the connect; the host never dials the
 * VMM's loopback for this.
 */
static void run_port(int fd, uint32_t channel, const unsigned char *payload,
                     uint32_t len) {
    if (len != 2) {
        error_only(fd, channel, "malformed PORT_OPEN frame");
        return;
    }
    uint16_t port = be16(payload);
    int remote = socket(AF_INET, SOCK_STREAM, 0);
    if (remote < 0) {
        error_only(fd, channel, "cannot open a socket");
        return;
    }
    struct sockaddr_in addr;
    memset(&addr, 0, sizeof(addr));
    addr.sin_family = AF_INET;
    addr.sin_port = htons(port);
    addr.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    while (connect(remote, (struct sockaddr *)&addr, sizeof(addr)) != 0) {
        if (errno == EINTR) {
            continue;
        }
        char msg[128];
        snprintf(msg, sizeof(msg), "cannot connect to guest port %u: %s",
                 (unsigned)port, strerror(errno));
        error_only(fd, channel, msg);
        close(remote);
        return;
    }
    if (set_nonblocking(remote) != 0) {
        error_only(fd, channel, "cannot set up the port channel");
        close(remote);
        return;
    }
    if (write_frame(fd, FRAME_PORT_OK, channel, NULL, 0) != 0) {
        close(remote);
        return;
    }
    if (set_nonblocking(fd) != 0) {
        close(remote);
        return;
    }

    int control_read = 1;
    int remote_read = 1;
    int control_write = 1;
    int remote_write = 1;
    struct byte_buffer to_remote;
    struct byte_buffer to_control;
    memset(&to_remote, 0, sizeof(to_remote));
    memset(&to_control, 0, sizeof(to_control));

    while (control_read || remote_read ||
           to_remote.off < to_remote.len || to_control.off < to_control.len) {
        struct pollfd fds[2];
        fds[0].fd = fd;
        fds[0].events = 0;
        if (control_read) {
            fds[0].events |= POLLIN | POLLRDHUP;
        }
        if (to_control.off < to_control.len && control_write) {
            fds[0].events |= POLLOUT;
        }
        fds[0].revents = 0;
        fds[1].fd = remote;
        fds[1].events = 0;
        if (remote_read) {
            fds[1].events |= POLLIN | POLLRDHUP;
        }
        if (to_remote.off < to_remote.len && remote_write) {
            fds[1].events |= POLLOUT;
        }
        fds[1].revents = 0;

        int rc = poll(fds, 2, -1);
        if (rc < 0) {
            if (errno == EINTR) {
                continue;
            }
            break;
        }
        if (rc == 0) {
            continue;
        }

        if (fds[0].revents & POLLOUT) {
            if (byte_buffer_flush(fd, &to_control) < 0) {
                break;
            }
        }
        if (fds[0].revents & (POLLIN | POLLHUP | POLLERR | POLLRDHUP | POLLNVAL)) {
            unsigned char buf[MAX_OUTPUT];
            ssize_t n = read(fd, buf, sizeof(buf));
            if (n > 0) {
                if (byte_buffer_append(&to_remote, buf, (size_t)n) != 0) {
                    break;
                }
            } else if (n == 0) {
                control_read = 0;
            } else if (errno != EINTR && errno != EAGAIN) {
                break;
            }
        }

        if (fds[1].revents & POLLOUT) {
            if (byte_buffer_flush(remote, &to_remote) < 0) {
                break;
            }
        }
        if (fds[1].revents & (POLLIN | POLLHUP | POLLERR | POLLRDHUP | POLLNVAL)) {
            unsigned char buf[MAX_OUTPUT];
            ssize_t n = read(remote, buf, sizeof(buf));
            if (n > 0) {
                if (byte_buffer_append(&to_control, buf, (size_t)n) != 0) {
                    break;
                }
            } else if (n == 0) {
                remote_read = 0;
            } else if (errno != EINTR && errno != EAGAIN) {
                break;
            }
        }

        if (!control_read && to_remote.off == to_remote.len && remote_write) {
            shutdown(remote, SHUT_WR);
            remote_write = 0;
        }
        if (!remote_read && to_control.off == to_control.len && control_write) {
            shutdown(fd, SHUT_WR);
            control_write = 0;
        }
    }

    close(remote);
    byte_buffer_free(&to_remote);
    byte_buffer_free(&to_control);
}

/*
 * Dispatch one connection by its first frame. One connection carries
 * exactly one operation; the kind decides how the rest of the stream
 * is interpreted.
 */
static void run_channel(int fd, uint8_t kind, uint32_t channel,
                        const unsigned char *payload, uint32_t len) {
    if (kind == FRAME_EXEC) {
        run_exec(fd, channel, payload, len);
    } else if (kind == FRAME_PTY_OPEN) {
        run_pty(fd, channel, payload, len);
    } else if (kind == FRAME_PORT_OPEN) {
        run_port(fd, channel, payload, len);
    } else {
        fail_channel(fd, channel, "expected an EXEC, PTY_OPEN, or PORT_OPEN frame");
    }
}

static int live_workers = 0;

/* Workers are direct children; a finished one frees its slot here so
 * the cap bounds live channels rather than channels ever opened. */
static void reap_workers(void) {
    for (;;) {
        int status = 0;
        pid_t worker = waitpid(-1, &status, WNOHANG);
        if (worker > 0) {
            if (live_workers > 0) {
                live_workers--;
            }
            continue;
        }
        if (worker < 0 && errno == EINTR) {
            continue;
        }
        break;
    }
}

/* The production listener: the reserved vsock port the control init
 * script passes on the command line. */
static int bind_vsock(unsigned long port) {
    int fd = socket(AF_VSOCK, SOCK_STREAM, 0);
    if (fd < 0) {
        perror("ecrou-control: socket(AF_VSOCK)");
        return -1;
    }
    struct sockaddr_vm addr;
    memset(&addr, 0, sizeof(addr));
    addr.svm_family = AF_VSOCK;
    addr.svm_cid = VMADDR_CID_ANY;
    addr.svm_port = (uint32_t)port;
    if (bind(fd, (struct sockaddr *)&addr, sizeof(addr)) != 0) {
        perror("ecrou-control: bind");
        close(fd);
        return -1;
    }
    return fd;
}

/* `--unix PATH`: a Unix socket instead of the vsock port, so the host
 * half can drive this program without a machine in between. */
static int bind_unix(const char *path) {
    const size_t max = sizeof(((struct sockaddr_un *)0)->sun_path);
    size_t len = strlen(path);
    if (len >= max) {
        fprintf(stderr,
                "ecrou-control: socket path is %zu bytes, over the %zu-byte limit\n",
                len, max - 1);
        return -1;
    }
    /* A socket left by a killed run is ours to replace; anything else
     * at the path is not. */
    struct stat st;
    if (lstat(path, &st) == 0) {
        if (!S_ISSOCK(st.st_mode)) {
            fprintf(stderr, "ecrou-control: %s exists and is not a socket\n",
                    path);
            return -1;
        }
        if (unlink(path) != 0) {
            perror("ecrou-control: unlink");
            return -1;
        }
    }
    int fd = socket(AF_UNIX, SOCK_STREAM, 0);
    if (fd < 0) {
        perror("ecrou-control: socket(AF_UNIX)");
        return -1;
    }
    struct sockaddr_un addr;
    memset(&addr, 0, sizeof(addr));
    addr.sun_family = AF_UNIX;
    memcpy(addr.sun_path, path, len);
    if (bind(fd, (struct sockaddr *)&addr, sizeof(addr)) != 0) {
        perror("ecrou-control: bind");
        close(fd);
        return -1;
    }
    return fd;
}

int main(int argc, char **argv) {
    int listener = -1;
    if (argc == 3 && strcmp(argv[1], "--unix") == 0) {
        listener = bind_unix(argv[2]);
    } else if (argc == 2 && strcmp(argv[1], "--unix") != 0) {
        char *end = NULL;
        unsigned long port = strtoul(argv[1], &end, 10);
        if (end == argv[1] || *end != '\0' || port > UINT32_MAX) {
            fprintf(stderr, "ecrou-control: invalid vsock port %s\n", argv[1]);
            return 126;
        }
        listener = bind_vsock(port);
    } else {
        fprintf(stderr, "usage: %s VSOCK_PORT\n       %s --unix SOCKET_PATH\n",
                argv[0], argv[0]);
        return 126;
    }
    if (listener < 0) {
        return 126;
    }

    signal(SIGPIPE, SIG_IGN);

    if (listen(listener, 16) != 0) {
        perror("ecrou-control: listen");
        return 126;
    }

    for (;;) {
        int channel_fd = accept4(listener, NULL, NULL, SOCK_CLOEXEC);
        if (channel_fd < 0) {
            if (errno == EINTR) {
                continue;
            }
            perror("ecrou-control: accept");
            return 126;
        }
        reap_workers();
        if (live_workers >= MAX_CHANNELS) {
            error_only(channel_fd, 0, "too many live control channels");
            close(channel_fd);
            continue;
        }
        pid_t worker = fork();
        if (worker == 0) {
            close(listener);
            signal(SIGCHLD, SIG_DFL);
            uint8_t kind = 0;
            uint32_t channel = 0;
            unsigned char *payload = NULL;
            uint32_t len = 0;
            if (read_frame(channel_fd, &kind, &channel, &payload, &len) == 0) {
                run_channel(channel_fd, kind, channel, payload, len);
            }
            free(payload);
            close(channel_fd);
            _exit(0);
        }
        if (worker < 0) {
            fprintf(stderr, "ecrou-control: fork failed: %s\n",
                    strerror(errno));
            close(channel_fd);
            continue;
        }
        live_workers++;
        close(channel_fd);
    }
}
