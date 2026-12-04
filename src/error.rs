//! The command-level error that `cli` renders, aggregating the error types of the modules a
//! command calls.
//!
//! Each module defines the errors of its own operations; this module only gathers them into one
//! type at the command boundary and decides which of them carry hint lines. The layout of a report
//! lives in `text`.
//!
//! The typed error migration is in progress (see `design/error.md`). Until it completes, code that
//! still reports a `String` reaches this type through [`Error::Legacy`], and a typed error handed
//! to such code is turned into a `String` with [`legacy`], which keeps its hint lines.

use std::io;

use crate::process::ChildError;
use crate::progress::ProgressError;
use crate::text::Report;

#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    /// A message from code not yet migrated to typed errors, rendered verbatim.
    #[error("{0}")]
    Legacy(String),
    /// A one-shot external program was missing, could not start, or failed.
    #[error(transparent)]
    Child(#[from] ChildError),
    /// Writing or flushing progress output failed, for example because stdout was closed or
    /// its file system is full.
    #[error(transparent)]
    Progress(#[from] ProgressError),
    /// Writing the final result of a command failed.
    #[error("failed to write {what}: {cause}")]
    WriteResult {
        what: &'static str,
        #[source]
        cause: io::Error,
    },
    /// Stands in for an error with hint lines until a module error that has them is migrated.
    #[cfg(test)]
    #[error("{message}")]
    Hinted {
        message: &'static str,
        hint: &'static [&'static str],
    },
}

impl Error {
    /// The lines a report prints after the message, each on its own line.
    pub(crate) fn hint(&self) -> Vec<String> {
        match self {
            Error::Legacy(_) | Error::Child(_) | Error::Progress(_) | Error::WriteResult { .. } => {
                Vec::new()
            }
            #[cfg(test)]
            Error::Hinted { hint, .. } => hint.iter().map(|&line| line.to_owned()).collect(),
        }
    }
}

impl From<String> for Error {
    fn from(message: String) -> Self {
        Error::Legacy(message)
    }
}

/// Converts a typed error for code that still reports `String`, keeping its hint lines.
///
/// The outermost [`crate::text::write_error`] adds the `Error: ` prefix, the trailing newline, and
/// the flush exactly once, so the result must not contain them.
pub(crate) fn legacy(error: impl Into<Error>) -> String {
    Report(&error.into()).to_string()
}

#[cfg(test)]
mod tests {
    use std::error::Error as _;

    use super::*;
    use crate::progress::Reporter;
    use crate::text::write_error;

    fn hinted() -> Error {
        Error::Hinted {
            message: ".metadata not found.",
            hint: &["This directory is not an OQTOPUS backend environment."],
        }
    }

    fn written(error: &Error) -> String {
        let mut out = Vec::new();
        write_error(&mut out, error).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn a_typed_error_through_legacy_writes_identical_bytes() {
        let direct = written(&hinted());
        let through_legacy = written(&Error::from(legacy(hinted())));

        assert_eq!(
            direct,
            "Error: .metadata not found.\nThis directory is not an OQTOPUS backend environment.\n"
        );
        assert_eq!(through_legacy, direct);
        assert_eq!(through_legacy.matches("Error: ").count(), 1);
    }

    #[test]
    fn legacy_text_is_rendered_verbatim() {
        let error = Error::from("unknown command: foo".to_owned());

        assert!(error.hint().is_empty());
        assert_eq!(written(&error), "Error: unknown command: foo\n");
    }

    #[test]
    fn write_result_keeps_its_cause() {
        let error = Error::WriteResult {
            what: "help",
            cause: io::Error::from(io::ErrorKind::BrokenPipe),
        };

        assert_eq!(
            error.to_string(),
            format!(
                "failed to write help: {}",
                io::Error::from(io::ErrorKind::BrokenPipe)
            )
        );
        let cause = error.source().expect("cause is exposed through source()");
        assert_eq!(
            cause.downcast_ref::<io::Error>().map(io::Error::kind),
            Some(io::ErrorKind::BrokenPipe)
        );
    }

    #[test]
    fn a_progress_failure_keeps_its_cause_and_text_through_legacy() {
        let mut full: &mut [u8] = &mut [];
        let progress = Reporter::new(&mut full)
            .line("Started core (PID 1)")
            .expect_err("a full sink fails");
        let cause = progress.source().expect("cause").to_string();

        let error = Error::from(progress);
        assert!(matches!(error, Error::Progress(_)));
        assert!(error.hint().is_empty());
        assert_eq!(
            error
                .source()
                .and_then(|source| source.downcast_ref::<io::Error>())
                .map(io::Error::kind),
            Some(io::ErrorKind::WriteZero)
        );

        let direct = written(&error);
        assert_eq!(
            direct,
            format!("Error: failed to write progress: {cause}\n")
        );
        assert_eq!(written(&Error::from(legacy(error))), direct);
    }
}
