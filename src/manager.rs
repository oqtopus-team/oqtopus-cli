//! The `oqtopus manager` commands: the manager's one-service inventory, its command policy, and
//! the wording of the failures the manager reports itself.

mod components;
mod lifecycle;
mod operations;
mod versions;

use std::path::PathBuf;

pub(crate) use lifecycle::{manager_restart, manager_start, manager_stop};
pub(crate) use operations::{manager_install, manager_uninstall, manager_update};
pub(crate) use versions::manager_versions;

use crate::environment::validate_environment;
use crate::error::Error;
use crate::service::{ServiceStatus, StartError, StopError, running_pid};

/// A manager command failed in a way the manager words itself.
///
/// Shared failures that read the same for every domain reach [`Error`] through their own
/// variants; the ones the manager rewords keep the shared error as their `cause`.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ManagerError {
    /// The word after `oqtopus manager` names no command.
    #[error("unknown manager command: {command}")]
    UnknownCommand { command: String },
    /// A command that takes no arguments received some.
    #[error("oqtopus manager {command} does not accept arguments.")]
    UnexpectedArguments { command: &'static str },
    /// `install` received an option; it accepts only a version.
    #[error("unknown install option: {option}")]
    UnknownInstallOption { option: String },
    /// `.metadata` binds no manager version, so there is nothing to start.
    #[error("cannot start manager. Missing manager_version in .metadata.")]
    MissingVersion,
    /// The bound manager version is not installed.
    #[error("cannot start manager. Installed release directory not found: {}", project.display())]
    ProjectNotFound { project: PathBuf },
    /// The installed manager has no Python environment to run in.
    ///
    /// `detail` is the message of the shared check, which does not report a typed error yet.
    #[error("cannot start manager. {detail}")]
    ProjectEnvironmentNotFound { project: PathBuf, detail: String },
    /// The background manager exited right after it was spawned.
    #[error("failed to start manager. The process exited immediately.")]
    ExitedImmediately {
        #[source]
        cause: StartError,
    },
    /// The running manager could not be sent TERM.
    #[error("failed to stop 'manager'. Could not send TERM to PID {pid}.")]
    StopSignal {
        pid: u32,
        #[source]
        cause: StopError,
    },
    /// The manager was sent TERM but kept running.
    #[error(
        "failed to stop 'manager'. The process did not exit within 5 seconds after TERM was sent."
    )]
    StopTimeout {
        #[source]
        cause: StopError,
    },
}

pub(crate) struct ManagerInfo {
    pub(crate) metadata: String,
}

pub(crate) struct ManagerStatus {
    pub(crate) service: ServiceStatus,
}

pub(crate) fn manager_info(args: &[String]) -> Result<ManagerInfo, Error> {
    if !args.is_empty() {
        return Err(ManagerError::UnexpectedArguments { command: "info" }.into());
    }

    let environment = validate_environment("manager")?;
    Ok(ManagerInfo {
        metadata: environment.metadata,
    })
}

pub(crate) fn manager_status(args: &[String]) -> Result<ManagerStatus, Error> {
    if !args.is_empty() {
        return Err(ManagerError::UnexpectedArguments { command: "status" }.into());
    }

    let environment = validate_environment("manager")?;
    Ok(ManagerStatus {
        service: ServiceStatus {
            name: "manager",
            pid: running_pid(&environment.root.join("pids/manager.pid")),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arguments() -> Vec<String> {
        vec!["unexpected".to_owned()]
    }

    #[test]
    fn info_and_status_reject_arguments_before_reading_the_environment() {
        assert!(matches!(
            manager_info(&arguments()),
            Err(Error::Manager(ManagerError::UnexpectedArguments {
                command: "info"
            }))
        ));
        assert!(matches!(
            manager_status(&arguments()),
            Err(Error::Manager(ManagerError::UnexpectedArguments {
                command: "status"
            }))
        ));
    }
}
