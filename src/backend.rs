//! Native backend commands and their result data.

mod components;
mod lifecycle;
mod operations;
mod services;
mod versions;

pub(crate) use lifecycle::{backend_restart, backend_start, backend_stop};
pub(crate) use operations::{backend_build, backend_install, backend_uninstall, backend_update};
pub(crate) use versions::backend_versions;

use std::path::PathBuf;
use std::{fs, io};

use crate::environment::validate_environment;
use crate::error::Error;
use crate::service::{ServiceStatus, StartError, StopError, running_pid};
use services::BackendService;

/// A backend command failed in a way the backend domain words itself.
///
/// Failures of shared mechanisms that read the same for every domain reach
/// [`crate::error::Error`] through their own variants instead.
#[derive(Debug, thiserror::Error)]
pub(crate) enum BackendError {
    /// The second word of `oqtopus backend <command>` names no backend command.
    #[error("unknown backend command: {command}")]
    UnknownCommand { command: String },
    /// A command that takes no arguments was given some.
    #[error("oqtopus backend {command} does not accept arguments.")]
    UnexpectedArguments { command: &'static str },
    /// A lifecycle target names no backend service.
    #[error("unknown service: {name}")]
    UnknownService { name: String },
    /// `config/gateway/device_status` is missing or not a regular file.
    #[error("device status file not found: {}", .path.display())]
    DeviceStatusNotFound { path: PathBuf },
    /// The device status file could not be read as text.
    #[error("failed to read device status file: {cause}")]
    ReadDeviceStatus {
        path: PathBuf,
        #[source]
        cause: io::Error,
    },
    /// The new device status could not be written.
    #[error("failed to write device status file: {cause}")]
    WriteDeviceStatus {
        path: PathBuf,
        status: &'static str,
        #[source]
        cause: io::Error,
    },
    /// `install` was given an option it does not know.
    #[error("unknown install option: {option}")]
    UnknownInstallOption { option: String },
    /// `install all` was given a version, which only a single component accepts.
    #[error("oqtopus backend install all does not accept a version argument.")]
    InstallAllWithVersion { version: String },
    /// `--skip-sse-build` was given for a component other than `engine`.
    #[error("--skip-sse-build is only supported for 'engine' and 'all'.")]
    SkipSseBuildUnsupported { component: String },
    /// `build sse-runtime` found no engine binding in `.metadata`.
    #[error("engine is not installed in this backend environment.")]
    EngineNotInstalled,
    /// The directory the engine binding points to does not exist.
    #[error("installed engine release not found: {}", .path.display())]
    EngineReleaseNotFound { version: String, path: PathBuf },
    /// The bound engine lacks a project environment.
    #[error("engine {version} is not completely installed in this backend environment.")]
    EngineIncomplete { version: String, path: PathBuf },
    /// `start all` was asked to run in the foreground.
    #[error(
        "oqtopus backend start all does not support --foreground. Start one service at a time in foreground mode."
    )]
    StartAllInForeground,
    /// The component that provides a service has no version binding in `.metadata`.
    #[error("cannot start '{service}'. Missing {component}_version in .metadata.")]
    MissingComponentVersion {
        service: &'static str,
        component: &'static str,
    },
    /// The project directory a service runs from does not exist.
    #[error("cannot start '{service}'. Installed release directory not found: {}", .project.display())]
    ProjectNotFound {
        service: &'static str,
        project: PathBuf,
    },
    /// The project directory a service runs from has no Python environment.
    ///
    /// `detail` is the shared check's own message, which still reports a `String`.
    #[error("cannot start '{service}'. {detail}")]
    MissingProjectEnvironment {
        service: &'static str,
        project: PathBuf,
        detail: String,
    },
    /// A background service exited within its first 200 ms.
    #[error("failed to start '{service}'. The process exited immediately.")]
    ExitedImmediately {
        service: &'static str,
        #[source]
        cause: StartError,
    },
    /// TERM could not be sent to a running service.
    #[error("failed to stop '{service}'. Could not send TERM to PID {pid}.")]
    StopSignal {
        service: &'static str,
        pid: u32,
        #[source]
        cause: StopError,
    },
    /// A service was still running five seconds after TERM.
    #[error(
        "failed to stop '{service}'. The process did not exit within 5 seconds after TERM was sent."
    )]
    StopTimeout {
        service: &'static str,
        #[source]
        cause: StopError,
    },
}

/// Validated metadata rendered by the `info` command.
pub(crate) struct BackendInfo {
    pub(crate) metadata: String,
}

/// Status of every backend service in the order consumed by the Manager.
pub(crate) struct BackendStatus {
    pub(crate) services: Vec<ServiceStatus>,
}

pub(crate) enum BackendDeviceStatus {
    Help,
    Invalid,
    Show(String),
    Updated(&'static str),
}

impl BackendDeviceStatus {
    /// Exit status for this outcome. An unusable action prints usage and fails.
    pub(crate) fn exit_code(&self) -> i32 {
        match self {
            Self::Invalid => 1,
            Self::Help | Self::Show(_) | Self::Updated(_) => 0,
        }
    }
}

/// Validates the current backend environment and returns its metadata.
pub(crate) fn backend_info(args: &[String]) -> Result<BackendInfo, Error> {
    if !args.is_empty() {
        return Err(BackendError::UnexpectedArguments { command: "info" }.into());
    }

    let environment = validate_environment("backend")?;
    Ok(BackendInfo {
        metadata: environment.metadata,
    })
}

/// Returns the observed process state of each managed backend service.
pub(crate) fn backend_status(args: &[String]) -> Result<BackendStatus, Error> {
    if !args.is_empty() {
        return Err(BackendError::UnexpectedArguments { command: "status" }.into());
    }

    let environment = validate_environment("backend")?;
    let services = BackendService::STATUS_ORDER
        .into_iter()
        .map(BackendService::name)
        .map(|name| ServiceStatus {
            name,
            pid: running_pid(&environment.root.join("pids").join(format!("{name}.pid"))),
        })
        .collect();

    Ok(BackendStatus { services })
}

pub(crate) fn backend_device_status(args: &[String]) -> Result<BackendDeviceStatus, Error> {
    if args
        .first()
        .is_some_and(|arg| arg == "help" || arg == "--help")
    {
        return Ok(BackendDeviceStatus::Help);
    }

    let environment = validate_environment("backend")?;
    let path = environment.root.join("config/gateway/device_status");
    if !path.is_file() {
        return Err(BackendError::DeviceStatusNotFound { path }.into());
    }

    let status = match args.first().map(String::as_str) {
        Some("show") => match fs::read_to_string(&path) {
            Ok(status) => BackendDeviceStatus::Show(status),
            Err(cause) => return Err(BackendError::ReadDeviceStatus { path, cause }.into()),
        },
        Some("active") => update_device_status(path, "active")?,
        Some("inactive") => update_device_status(path, "inactive")?,
        Some("maintenance") => update_device_status(path, "maintenance")?,
        _ => BackendDeviceStatus::Invalid,
    };
    Ok(status)
}

fn update_device_status(
    path: PathBuf,
    status: &'static str,
) -> Result<BackendDeviceStatus, BackendError> {
    match fs::write(&path, format!("{status}\n")) {
        Ok(()) => Ok(BackendDeviceStatus::Updated(status)),
        Err(cause) => Err(BackendError::WriteDeviceStatus {
            path,
            status,
            cause,
        }),
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error as _;

    use super::*;

    #[test]
    fn info_and_status_reject_arguments_before_reading_the_environment() {
        let args = ["unexpected".to_owned()];

        assert!(matches!(
            backend_info(&args),
            Err(Error::Backend(BackendError::UnexpectedArguments {
                command: "info"
            }))
        ));
        assert!(matches!(
            backend_status(&args),
            Err(Error::Backend(BackendError::UnexpectedArguments {
                command: "status"
            }))
        ));
    }

    #[test]
    fn a_failed_device_status_write_keeps_the_path_status_and_cause() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("missing/device_status");

        let error = update_device_status(path.clone(), "maintenance").err();

        assert!(matches!(
            &error,
            Some(BackendError::WriteDeviceStatus {
                path: failed,
                status: "maintenance",
                ..
            }) if *failed == path
        ));
        let error = error.expect("writing into a missing directory fails");
        assert_eq!(
            error
                .source()
                .and_then(|cause| cause.downcast_ref::<io::Error>())
                .map(io::Error::kind),
            Some(io::ErrorKind::NotFound)
        );
        let cause = error.source().expect("cause").to_string();
        assert_eq!(
            error.to_string(),
            format!("failed to write device status file: {cause}")
        );
    }

    #[test]
    fn a_failed_device_status_read_keeps_the_path_and_cause() {
        let error = BackendError::ReadDeviceStatus {
            path: "config/gateway/device_status".into(),
            cause: io::Error::new(
                io::ErrorKind::InvalidData,
                "stream did not contain valid UTF-8",
            ),
        };

        assert_eq!(
            error
                .source()
                .and_then(|cause| cause.downcast_ref::<io::Error>())
                .map(io::Error::kind),
            Some(io::ErrorKind::InvalidData)
        );
        assert_eq!(
            Error::from(error).to_string(),
            "failed to read device status file: stream did not contain valid UTF-8"
        );
    }
}
