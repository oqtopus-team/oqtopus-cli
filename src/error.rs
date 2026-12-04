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

use crate::backend::BackendStopError;
use crate::cloud_local::CloudLocalStopError;
use crate::environment::EnvironmentError;
use crate::init::InitError;
use crate::manager::ManagerStopError;
use crate::metadata::ReadMetadataError;
use crate::operations::OperationError;
use crate::process::ChildError;
use crate::progress::ProgressError;
use crate::service::{StartError, StopError};
use crate::text::Report;
use crate::versions::VersionsError;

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
    /// The current directory is not a valid environment for the command's template.
    #[error(transparent)]
    Environment(#[from] EnvironmentError),
    /// `.metadata` could not be read as text outside environment validation.
    #[error(transparent)]
    ReadMetadata(#[from] ReadMetadataError),
    /// A component's versions could not be discovered.
    #[error(transparent)]
    Versions(#[from] VersionsError),
    /// `oqtopus init` could not create the environment.
    #[error(transparent)]
    Init(#[from] InitError),
    /// Installing, removing, updating, or building a component failed.
    #[error(transparent)]
    Operation(#[from] OperationError),
    /// A managed service could not be started. Deliberately without `#[from]`: a domain words
    /// some start failures itself, so each caller chooses to reword or to pass through.
    #[error(transparent)]
    Start(StartError),
    /// A managed service could not be stopped. Deliberately without `#[from]`, like
    /// [`Error::Start`]: each caller either wraps the error in its domain's wording or passes it
    /// through.
    #[error(transparent)]
    Stop(StopError),
    /// Stopping a backend service failed in a way backend words itself.
    #[error(transparent)]
    BackendStop(#[from] BackendStopError),
    /// Stopping a cloud-local service failed in a way cloud-local words itself.
    #[error(transparent)]
    CloudLocalStop(#[from] CloudLocalStopError),
    /// Stopping the manager failed in a way the manager words itself.
    #[error(transparent)]
    ManagerStop(#[from] ManagerStopError),
}

impl Error {
    /// The lines a report prints after the message, each on its own line.
    pub(crate) fn hint(&self) -> Vec<String> {
        match self {
            Error::Environment(
                EnvironmentError::MetadataNotFound { template }
                | EnvironmentError::InspectMetadata { template, .. },
            ) => {
                vec![format!(
                    "This directory is not an OQTOPUS {template} environment."
                )]
            }
            Error::Environment(EnvironmentError::RootMismatch {
                environment_root,
                current,
            }) => vec![
                format!("environment_root = {environment_root}"),
                format!("current          = {}", current.display()),
            ],
            Error::Init(InitError::InvalidEnvironmentName { .. }) => vec![
                "env_name must match: ^[a-z0-9][a-z0-9_.-]*$".to_owned(),
                "Use lowercase letters, digits, '.', '_' or '-', and start with a letter or digit."
                    .to_owned(),
            ],
            Error::Legacy(_)
            | Error::WriteResult { .. }
            | Error::Environment(
                EnvironmentError::InvalidMetadata(_)
                | EnvironmentError::UnreadableMetadata { .. }
                | EnvironmentError::MissingKey { .. }
                | EnvironmentError::TemplateMismatch { .. }
                | EnvironmentError::ResolveCurrentDirectory { .. },
            )
            | Error::Init(
                InitError::TargetExists { .. }
                | InitError::UnknownTemplate { .. }
                | InitError::CreateEnvironmentDirectory { .. }
                | InitError::ResolveEnvironmentDirectory { .. }
                | InitError::DownloadTemplate { .. }
                | InitError::CreateTemporaryDirectory { .. }
                | InitError::ExtractTemplate { .. }
                | InitError::TemplateNotFound { .. }
                | InitError::UnsafeTemplateLink { .. }
                | InitError::CopyTemplate { .. }
                | InitError::ReadBackendEnvironment { .. }
                | InitError::RenderBackendEnvironment { .. }
                | InitError::CreateRuntimeDirectory { .. }
                | InitError::HomeNotSet
                | InitError::ReadSystemTime { .. }
                | InitError::SystemTimeOutOfRange { .. }
                | InitError::ConvertSystemTime { .. }
                | InitError::WriteMetadata { .. },
            )
            | Error::ReadMetadata(_)
            | Error::Child(_)
            | Error::Progress(_)
            | Error::Versions(_)
            | Error::Operation(_)
            | Error::Start(_)
            | Error::Stop(_)
            | Error::BackendStop(_)
            | Error::CloudLocalStop(_)
            | Error::ManagerStop(_) => Vec::new(),
        }
    }
}

impl From<String> for Error {
    fn from(message: String) -> Self {
        Error::Legacy(message)
    }
}

// Temporary: removed when callers migrate (#48).
impl From<EnvironmentError> for String {
    fn from(error: EnvironmentError) -> Self {
        legacy(error)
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
        Error::from(EnvironmentError::MetadataNotFound {
            template: "backend",
        })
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
    fn a_root_mismatch_writes_both_directories_as_hint_lines() {
        let error = Error::from(EnvironmentError::RootMismatch {
            environment_root: "/srv/old".to_owned(),
            current: "/srv/new".into(),
        });

        let direct = written(&error);

        assert_eq!(
            direct,
            "Error: Current directory does not match environment_root.\n\
             environment_root = /srv/old\n\
             current          = /srv/new\n"
        );
        assert_eq!(written(&Error::from(legacy(error))), direct);
    }

    #[test]
    fn hintless_environment_errors_render_one_line() {
        let error = Error::from(EnvironmentError::MissingKey {
            key: "install_root",
        });

        assert!(error.hint().is_empty());
        assert_eq!(
            written(&error),
            "Error: invalid .metadata: missing install_root.\n"
        );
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
