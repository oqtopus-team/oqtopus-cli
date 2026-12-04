//! The command-level error that `cli` renders, aggregating the error types of the modules a
//! command calls.
//!
//! Each module defines the errors of its own operations; this module only gathers them into one
//! type at the command boundary and decides which of them carry hint lines. The layout of a report
//! lives in `text`.

use std::io;

use crate::args::{DecodeArgsError, ValidateMemberError};
use crate::backend::BackendError;
use crate::cli::RouteError;
use crate::cloud_local::CloudLocalError;
use crate::completion::CompletionError;
use crate::environment::EnvironmentError;
use crate::init::InitError;
use crate::manager::ManagerError;
use crate::metadata::ReadMetadataError;
use crate::operations::OperationError;
use crate::process::ChildError;
use crate::progress::ProgressError;
use crate::service::{StartError, StopError};
use crate::versions::VersionsError;

#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    /// The process arguments are not all UTF-8.
    #[error(transparent)]
    DecodeArgs(#[from] DecodeArgsError),
    /// The first argument names no command.
    #[error(transparent)]
    Route(#[from] RouteError),
    /// A target names no service of the command's inventory.
    #[error(transparent)]
    ValidateMember(#[from] ValidateMemberError),
    /// `oqtopus completion` was asked for a shell it has no script for.
    #[error(transparent)]
    Completion(#[from] CompletionError),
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
    /// A backend command failed in a way the backend domain words itself.
    #[error(transparent)]
    Backend(#[from] BackendError),
    /// A cloud-local command failed in a way cloud-local words itself.
    #[error(transparent)]
    CloudLocal(#[from] CloudLocalError),
    /// A manager command failed in a way the manager words itself.
    #[error(transparent)]
    Manager(#[from] ManagerError),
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
            Error::DecodeArgs(_)
            | Error::Route(_)
            | Error::ValidateMember(_)
            | Error::Completion(_)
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
            | Error::Backend(_)
            | Error::CloudLocal(_)
            | Error::Manager(_) => Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error as _;

    use super::*;
    use crate::progress::Reporter;
    use crate::text::{Report, write_error};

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
    fn a_hinted_error_writes_its_hint_after_the_message() {
        let error = hinted();
        let direct = written(&error);

        assert_eq!(
            direct,
            "Error: .metadata not found.\nThis directory is not an OQTOPUS backend environment.\n"
        );
        assert_eq!(direct.matches("Error: ").count(), 1);
        assert_eq!(format!("Error: {}\n", Report(&error)), direct);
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
        assert_eq!(format!("Error: {}\n", Report(&error)), direct);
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
    fn an_unknown_command_writes_one_line() {
        let error = Error::from(RouteError::UnknownCommand {
            command: "foo".to_owned(),
        });

        assert!(matches!(
            &error,
            Error::Route(RouteError::UnknownCommand { command }) if command == "foo"
        ));
        assert!(error.hint().is_empty());
        assert_eq!(written(&error), "Error: unknown command: foo\n");
    }

    #[test]
    fn a_non_utf8_argument_writes_one_line() {
        let error = Error::from(DecodeArgsError::NotUtf8 {
            argument: std::ffi::OsString::from("x"),
        });

        assert!(matches!(
            error,
            Error::DecodeArgs(DecodeArgsError::NotUtf8 { .. })
        ));
        assert!(error.hint().is_empty());
        assert_eq!(
            written(&error),
            "Error: command-line arguments must be valid UTF-8.\n"
        );
    }

    #[test]
    fn an_unknown_member_writes_one_line() {
        let error = Error::from(ValidateMemberError::Unknown {
            target: "nope".to_owned(),
        });

        assert!(matches!(error, Error::ValidateMember(_)));
        assert!(error.hint().is_empty());
        assert_eq!(written(&error), "Error: unknown service: nope\n");
    }

    #[test]
    fn an_unsupported_shell_writes_one_line() {
        let error = Error::from(CompletionError::UnsupportedShell {
            shell: "tcsh".to_owned(),
        });

        assert!(matches!(error, Error::Completion(_)));
        assert!(error.hint().is_empty());
        assert_eq!(written(&error), "Error: unsupported shell: tcsh\n");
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
    fn a_progress_failure_keeps_its_cause_and_text() {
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
    }
}
