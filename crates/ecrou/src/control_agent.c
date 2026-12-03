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
#include <errno.h>
#include <fcntl.h>
#include <linux/vm_sockets.h>
#include <poll.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#define FRAME_EXEC 1
#define FRAME_STDOUT 2
#define FRAME_STDERR 3
#define FRAME_EXIT 4
#define FRAME_ERROR 5

#define FRAME_HEADER 9u
#define MAX_FRAME (1024u * 1024u)
#define MAX_OUTPUT (32u * 1024u)
#define MAX_ARGS 4096u

struct exec_request {
    char **argv;
    char **envp;
    char *cwd;
    uint32_t timeout_ms;
};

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

/* A terminal channel failure: diagnostic text, then the exit code a
 * shell uses for "cannot execute". */
static void fail_channel(int fd, uint32_t channel, const char *message) {
    write_frame(fd, FRAME_ERROR, channel, message, (uint32_t)strlen(message));
    unsigned char code[4];
    put_be32(code, 126);
    write_frame(fd, FRAME_EXIT, channel, code, sizeof(code));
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

static void free_request(struct exec_request *req) {
    if (req->argv != NULL) {
        uint32_t count = 0;
        while (req->argv[count] != NULL) {
            count++;
        }
        free_strings(req->argv, count);
    }
    if (req->envp != NULL) {
        uint32_t count = 0;
        while (req->envp[count] != NULL) {
            count++;
        }
        free_strings(req->envp, count);
    }
    free(req->cwd);
    memset(req, 0, sizeof(*req));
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

static int parse_request(const unsigned char *buf, uint32_t len,
                         struct exec_request *req) {
    uint32_t off = 0;
    uint32_t argc = 0;
    memset(req, 0, sizeof(*req));
    if (take_count(buf, len, &off, &argc, MAX_ARGS) != 0 || argc == 0) {
        return -1;
    }
    req->argv = calloc((size_t)argc + 1, sizeof(char *));
    if (req->argv == NULL) {
        return -1;
    }
    for (uint32_t i = 0; i < argc; i++) {
        if (take_string(buf, len, &off, &req->argv[i]) != 0) {
            free_request(req);
            return -1;
        }
    }
    if (take_string(buf, len, &off, &req->cwd) != 0) {
        free_request(req);
        return -1;
    }
    uint32_t envc = 0;
    if (take_count(buf, len, &off, &envc, MAX_ARGS) != 0) {
        free_request(req);
        return -1;
    }
    req->envp = calloc((size_t)envc + 1, sizeof(char *));
    if (req->envp == NULL) {
        free_request(req);
        return -1;
    }
    for (uint32_t i = 0; i < envc; i++) {
        if (take_string(buf, len, &off, &req->envp[i]) != 0) {
            free_request(req);
            return -1;
        }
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
 * Run one channel: parse the request frame, fork the command, relay
 * both streams, report the exit. The socket is the lifeline: a hangup
 * kills the command and ends the channel.
 */
static void run_channel(int fd, uint8_t kind, uint32_t channel,
                        const unsigned char *payload, uint32_t len) {
    struct exec_request req;
    if (kind != FRAME_EXEC) {
        fail_channel(fd, channel, "expected an EXEC frame");
        return;
    }
    if (parse_request(payload, len, &req) != 0) {
        fail_channel(fd, channel, "malformed EXEC frame");
        return;
    }

    int out_pipe[2] = {-1, -1};
    int err_pipe[2] = {-1, -1};
    if (pipe(out_pipe) != 0) {
        fail_channel(fd, channel, "cannot create pipes");
        free_request(&req);
        return;
    }
    if (pipe(err_pipe) != 0) {
        close(out_pipe[0]);
        close(out_pipe[1]);
        fail_channel(fd, channel, "cannot create pipes");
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
        int null_fd = open("/dev/null", O_RDONLY);
        if (null_fd >= 0) {
            dup2(null_fd, STDIN_FILENO);
            if (null_fd != STDIN_FILENO) {
                close(null_fd);
            }
        }
        dup2(out_pipe[1], STDOUT_FILENO);
        dup2(err_pipe[1], STDERR_FILENO);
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
        fail_channel(fd, channel, "cannot fork the command");
        close(out_pipe[0]);
        close(out_pipe[1]);
        close(err_pipe[0]);
        close(err_pipe[1]);
        free_request(&req);
        return;
    }
    setpgid(pid, pid);
    close(out_pipe[1]);
    close(err_pipe[1]);

    int out_fd = out_pipe[0];
    int err_fd = err_pipe[0];
    int timed_out = 0;
    int dropped = 0;
    int status = 0;
    int reaped = 0;
    int64_t deadline = 0;
    if (req.timeout_ms > 0) {
        deadline = now_ms() + (int64_t)req.timeout_ms;
    }

    while (!dropped) {
        struct pollfd fds[3];
        nfds_t nfds = 0;
        fds[nfds].fd = fd;
        fds[nfds].events = POLLIN | POLLRDHUP;
        fds[nfds].revents = 0;
        nfds++;
        if (out_fd >= 0) {
            fds[nfds].fd = out_fd;
            fds[nfds].events = POLLIN;
            fds[nfds].revents = 0;
            nfds++;
        }
        if (err_fd >= 0) {
            fds[nfds].fd = err_fd;
            fds[nfds].events = POLLIN;
            fds[nfds].revents = 0;
            nfds++;
        }

        int wait_ms = -1;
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
            wait_ms = (int)left;
        }

        int rc = poll(fds, nfds, wait_ms);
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

        if ((fds[0].revents & (POLLHUP | POLLERR | POLLRDHUP)) != 0) {
            dropped = 1;
            break;
        }
        /* The protocol has no host-to-guest frames after EXEC. Read
         * and discard anything the peer sends so the socket does not
         * spin; output is one-way after the request. */
        if ((fds[0].revents & POLLIN) != 0) {
            unsigned char sink[256];
            ssize_t ignored = read(fd, sink, sizeof(sink));
            (void)ignored;
        }

        nfds_t at = 1;
        if (out_fd >= 0) {
            if ((fds[at].revents & (POLLIN | POLLHUP | POLLERR)) != 0) {
                unsigned char buf[MAX_OUTPUT];
                ssize_t n = read(out_fd, buf, sizeof(buf));
                if (n > 0) {
                    if (write_frame(fd, FRAME_STDOUT, channel, buf,
                                    (uint32_t)n) != 0) {
                        dropped = 1;
                        break;
                    }
                } else if (n == 0 ||
                           (errno != EINTR && errno != EAGAIN)) {
                    close_fd(&out_fd);
                }
            }
            at++;
        }
        if (err_fd >= 0) {
            if ((fds[at].revents & (POLLIN | POLLHUP | POLLERR)) != 0) {
                unsigned char buf[MAX_OUTPUT];
                ssize_t n = read(err_fd, buf, sizeof(buf));
                if (n > 0) {
                    if (write_frame(fd, FRAME_STDERR, channel, buf,
                                    (uint32_t)n) != 0) {
                        dropped = 1;
                        break;
                    }
                } else if (n == 0 ||
                           (errno != EINTR && errno != EAGAIN)) {
                    close_fd(&err_fd);
                }
            }
        }

        if (out_fd < 0 && err_fd < 0) {
            while (waitpid(pid, &status, 0) < 0) {
                if (errno != EINTR) {
                    break;
                }
            }
            reaped = 1;
            break;
        }
    }

    if (dropped || (timed_out && !reaped)) {
        kill_child(pid);
        reaped = 1;
    }
    if (!reaped) {
        while (waitpid(pid, &status, 0) < 0) {
            if (errno != EINTR) {
                break;
            }
        }
    }
    close_fd(&out_fd);
    close_fd(&err_fd);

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

int main(int argc, char **argv) {
    if (argc != 2) {
        fprintf(stderr, "usage: %s VSOCK_PORT\n", argv[0]);
        return 126;
    }
    char *end = NULL;
    unsigned long port = strtoul(argv[1], &end, 10);
    if (end == argv[1] || *end != '\0' || port > UINT32_MAX) {
        fprintf(stderr, "ecrou-control: invalid vsock port %s\n", argv[1]);
        return 126;
    }

    signal(SIGPIPE, SIG_IGN);
    /* Channels are worker processes; the accept loop never waits for
     * them, and an ignored SIGCHLD reaps them as they end. */
    signal(SIGCHLD, SIG_IGN);

    int listener = socket(AF_VSOCK, SOCK_STREAM, 0);
    if (listener < 0) {
        perror("ecrou-control: socket(AF_VSOCK)");
        return 126;
    }
    struct sockaddr_vm addr;
    memset(&addr, 0, sizeof(addr));
    addr.svm_family = AF_VSOCK;
    addr.svm_cid = VMADDR_CID_ANY;
    addr.svm_port = (uint32_t)port;
    if (bind(listener, (struct sockaddr *)&addr, sizeof(addr)) != 0) {
        perror("ecrou-control: bind");
        return 126;
    }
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
        close(channel_fd);
    }
}
