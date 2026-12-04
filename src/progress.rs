//! Explicitly flushed progress output for streaming commands.
//!
//! [`Reporter`] is the only writer of progress. Every update is flushed as soon as it is written,
//! including an update without a trailing newline, so a consumer reading the stream sees it while
//! the command is still working rather than when a buffer happens to fill. Code that hands the
//! stream to a child process calls [`Reporter::flush`] first, so nothing written before the child
//! starts can appear after the child's own output.

use std::fmt::Display;
use std::io::{self, Write};

/// Writing or flushing progress failed.
#[derive(Debug, thiserror::Error)]
#[error("failed to write progress: {cause}")]
pub(crate) struct ProgressError {
    #[source]
    cause: io::Error,
}

pub(crate) struct Reporter<'a, W: Write> {
    out: &'a mut W,
}

impl<'a, W: Write> Reporter<'a, W> {
    pub(crate) fn new(out: &'a mut W) -> Self {
        Self { out }
    }

    /// Writes `text` exactly as given, without adding a newline, and flushes it.
    pub(crate) fn update(&mut self, text: impl Display) -> Result<(), ProgressError> {
        write!(self.out, "{text}").map_err(|cause| ProgressError { cause })?;
        self.flush()
    }

    /// Writes `message` followed by a newline, and flushes it.
    pub(crate) fn line(&mut self, message: impl Display) -> Result<(), ProgressError> {
        self.update(format_args!("{message}\n"))
    }

    /// Flushes anything still pending; call it before a child process inherits the stream.
    pub(crate) fn flush(&mut self) -> Result<(), ProgressError> {
        self.out.flush().map_err(|cause| ProgressError { cause })
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::error::Error as _;
    use std::rc::Rc;

    use super::*;

    /// What a reader of the stream has received, recorded at every flush.
    #[derive(Default)]
    struct Observed {
        visible: Vec<u8>,
        flushes: Vec<String>,
    }

    /// A buffered sink: written bytes stay pending until a flush makes them visible.
    struct BufferedSink {
        pending: Vec<u8>,
        observed: Rc<RefCell<Observed>>,
    }

    impl BufferedSink {
        fn new() -> (Self, Rc<RefCell<Observed>>) {
            let observed = Rc::new(RefCell::new(Observed::default()));
            let sink = Self {
                pending: Vec::new(),
                observed: Rc::clone(&observed),
            };
            (sink, observed)
        }
    }

    impl Write for BufferedSink {
        fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
            self.pending.extend_from_slice(buffer);
            Ok(buffer.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            let mut observed = self.observed.borrow_mut();
            observed.visible.append(&mut self.pending);
            let snapshot = String::from_utf8(observed.visible.clone()).expect("UTF-8 progress");
            observed.flushes.push(snapshot);
            Ok(())
        }
    }

    /// Fails every flush, and every write as well when `fail_write` is set.
    struct FailingSink {
        fail_write: bool,
    }

    impl Write for FailingSink {
        fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
            if self.fail_write {
                Err(io::ErrorKind::BrokenPipe.into())
            } else {
                Ok(buffer.len())
            }
        }

        fn flush(&mut self) -> io::Result<()> {
            Err(io::ErrorKind::BrokenPipe.into())
        }
    }

    fn visible(observed: &RefCell<Observed>) -> String {
        String::from_utf8(observed.borrow().visible.clone()).expect("UTF-8 progress")
    }

    #[test]
    fn a_partial_line_update_is_visible_while_the_producer_runs() {
        let (mut sink, observed) = BufferedSink::new();
        let mut reporter = Reporter::new(&mut sink);

        reporter.update("Building image ... ").unwrap();
        // The producer still holds the stream and has not finished the line.
        assert_eq!(visible(&observed), "Building image ... ");

        reporter.update("50% ").unwrap();
        assert_eq!(visible(&observed), "Building image ... 50% ");

        reporter.line("done").unwrap();
        assert_eq!(
            observed.borrow().flushes,
            [
                "Building image ... ",
                "Building image ... 50% ",
                "Building image ... 50% done\n",
            ]
        );
    }

    #[test]
    fn flush_makes_pending_output_visible_before_a_hand_off() {
        let (mut sink, observed) = BufferedSink::new();
        // Written past the reporter, so it is still pending when the stream is handed off.
        sink.write_all(b"Starting db").unwrap();
        assert_eq!(visible(&observed), "");

        Reporter::new(&mut sink).flush().unwrap();

        assert_eq!(visible(&observed), "Starting db");
    }

    #[test]
    fn write_and_flush_failures_keep_their_cause() {
        for fail_write in [true, false] {
            let mut sink = FailingSink { fail_write };
            let error = Reporter::new(&mut sink)
                .line("Started core (PID 1)")
                .expect_err("a failing sink reports an error");

            let cause = error.source().expect("cause is exposed through source()");
            assert_eq!(
                cause.downcast_ref::<io::Error>().map(io::Error::kind),
                Some(io::ErrorKind::BrokenPipe),
                "fail_write: {fail_write}"
            );
        }
    }
}
