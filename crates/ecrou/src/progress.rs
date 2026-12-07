//! Progress reporting for long-running operations.
//!
//! The library never touches the terminal: downloads and image builds
//! report their progress through the [`Progress`] sink supplied by the
//! caller.  Consumers choose what to render —
//! progress bars, spinners, structured events — or pass [`NoProgress`]
//! for silence.

/// What a progress operation counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unit {
    /// Bytes transferred (downloads).
    Bytes,
    /// Files processed (archive merges, the image build).
    Files,
}

/// Sink for progress of long-running library operations.
///
/// Operations are sequential: `begin` starts the next operation (any
/// previous one is implicitly over), `advance` counts completed units,
/// `finish` marks its end.  `message` reports uncounted status outside
/// that protocol — a wait, a decision, a retry — when there is nothing
/// to count.  Sinks must be callable from any thread.
pub trait Progress: Send + Sync {
    /// An operation labelled `label` starts, counting `unit`s; `total`
    /// is the unit count when known upfront.
    fn begin(&self, label: &str, unit: Unit, total: Option<u64>);

    /// `n` more units of the current operation completed.
    fn advance(&self, n: u64);

    /// The current operation ended.
    fn finish(&self);

    /// A status line outside the counted-operation protocol. The
    /// default discards it; rendering sinks surface it as a spinner
    /// message, starting one if no operation is active.
    fn message(&self, _text: &str) {}
}

/// Start an operation whose end rides the returned handle: the
/// begin/finish pairing is the borrow checker's, not a convention, so an
/// early return or a `?` cannot leave it half done. Prefer this to
/// calling [`Progress::begin`] and [`Progress::finish`] by hand.
pub fn operation<'a>(
    progress: &'a dyn Progress,
    label: &str,
    unit: Unit,
    total: Option<u64>,
) -> Operation<'a> {
    progress.begin(label, unit, total);
    Operation { progress }
}

/// An in-flight [`Progress`] operation: finishing it is dropping it.
#[must_use = "the operation ends as soon as the handle drops"]
pub struct Operation<'a> {
    progress: &'a dyn Progress,
}

impl Drop for Operation<'_> {
    fn drop(&mut self) {
        self.progress.finish();
    }
}

/// A [`Progress`] sink that discards every event.
pub struct NoProgress;

impl Progress for NoProgress {
    fn begin(&self, _: &str, _: Unit, _: Option<u64>) {}
    fn advance(&self, _: u64) {}
    fn finish(&self) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// A sink that records the protocol calls it receives.
    #[derive(Default)]
    struct Recorder {
        events: Mutex<Vec<String>>,
    }

    impl Recorder {
        fn events(&self) -> Vec<String> {
            self.events.lock().unwrap().clone()
        }
    }

    impl Progress for Recorder {
        fn begin(&self, label: &str, _: Unit, _: Option<u64>) {
            self.events.lock().unwrap().push(format!("begin {label}"));
        }

        fn advance(&self, n: u64) {
            self.events.lock().unwrap().push(format!("advance {n}"));
        }

        fn finish(&self) {
            self.events.lock().unwrap().push("finish".to_string());
        }
    }

    #[test]
    fn an_operation_finishes_when_its_handle_drops() {
        let sink = Recorder::default();
        {
            let _op = operation(&sink, "download", Unit::Bytes, Some(10));
            sink.advance(4);
        }
        assert_eq!(sink.events(), ["begin download", "advance 4", "finish"]);
    }

    #[test]
    fn an_early_return_still_finishes_the_operation() {
        fn failing(sink: &dyn Progress) -> Result<(), &'static str> {
            let _op = operation(sink, "layer", Unit::Files, None);
            Err("the body failed")
        }

        let sink = Recorder::default();
        assert_eq!(failing(&sink), Err("the body failed"));
        assert_eq!(sink.events(), ["begin layer", "finish"]);
    }
}
