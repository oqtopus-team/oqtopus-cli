//! Manager service lifecycle commands.

use std::io::Write;

use crate::args::is_help;
use crate::environment::{Environment, validate_environment};
use crate::error::Error;
use crate::lifecycle::{
    LifecycleKind, LifecycleOutcome, result_code, success, usage, write_already_running,
};
use crate::metadata::metadata_get;
use crate::progress::{ProgressError, Reporter};
use crate::service::{
    BackgroundOutput, ServiceCommand, StartError, StartMode, StartPreparation, StopError,
    StopOutcome, ensure_project_environment, prepare_start, stop_process,
};

use super::ManagerError;

/// The manager's name in its one-service inventory.
const MANAGER: &str = "manager";

pub(crate) fn manager_start<W: Write>(
    args: &[String],
    out: &mut W,
) -> Result<LifecycleOutcome, Error> {
    if is_help(args) {
        return Ok(usage(LifecycleKind::ManagerStart, 0));
    }
    let environment = validate_environment("manager")?;
    let foreground = args.first().is_some_and(|arg| arg == "--foreground");
    if (!foreground && !args.is_empty()) || (foreground && args.len() != 1) {
        return Ok(usage(LifecycleKind::ManagerStart, 1));
    }
    let code = start_manager(&environment, foreground, out)?;
    Ok(result_code(code))
}

pub(crate) fn manager_stop<W: Write>(
    args: &[String],
    out: &mut W,
) -> Result<LifecycleOutcome, Error> {
    if is_help(args) {
        return Ok(usage(LifecycleKind::ManagerStop, 0));
    }
    let environment = validate_environment("manager")?;
    if !args.is_empty() {
        return Ok(usage(LifecycleKind::ManagerStop, 1));
    }
    stop_manager(&environment, out)?;
    Ok(success())
}

pub(crate) fn manager_restart<W: Write>(
    args: &[String],
    out: &mut W,
) -> Result<LifecycleOutcome, Error> {
    if is_help(args) {
        return Ok(usage(LifecycleKind::ManagerRestart, 0));
    }
    let environment = validate_environment("manager")?;
    if !args.is_empty() {
        return Ok(usage(LifecycleKind::ManagerRestart, 1));
    }
    stop_manager(&environment, out)?;
    start_manager(&environment, false, out)?;
    Ok(success())
}

/// Words a shared start failure for the manager; the others pass through unchanged.
fn start_failure(error: StartError) -> Error {
    match error {
        error @ StartError::ExitedImmediately { .. } => {
            ManagerError::ExitedImmediately { cause: error }.into()
        }
        error => Error::Start(error),
    }
}

fn start_manager<W: Write>(
    environment: &Environment,
    foreground: bool,
    out: &mut W,
) -> Result<i32, Error> {
    let pending = match prepare_start(&environment.root, MANAGER).map_err(start_failure)? {
        StartPreparation::AlreadyRunning { pid } => {
            write_already_running(out, MANAGER, pid)?;
            return Ok(0);
        }
        StartPreparation::Ready(pending) => pending,
    };
    let command = manager_command(environment)?;
    let mode = if foreground {
        StartMode::Foreground
    } else {
        StartMode::Background(BackgroundOutput::Null)
    };
    let outcome = pending.spawn(command, mode, out).map_err(start_failure)?;
    Ok(outcome.exit_code())
}

/// Words a shared stop failure for the manager; the others pass through unchanged.
fn stop_failure(error: StopError) -> Error {
    match error {
        StopError::Signal { pid, .. } => ManagerError::StopSignal { pid, cause: error }.into(),
        error @ StopError::Timeout { .. } => ManagerError::StopTimeout { cause: error }.into(),
        error => Error::Stop(error),
    }
}

fn stop_manager<W: Write>(environment: &Environment, out: &mut W) -> Result<(), Error> {
    let outcome = stop_process(&environment.root, MANAGER).map_err(stop_failure)?;
    write_stop_outcome(out, outcome)?;
    Ok(())
}

/// Writes the manager's line for a stop that succeeded, which never shows the PID.
fn write_stop_outcome<W: Write>(out: &mut W, outcome: StopOutcome) -> Result<(), ProgressError> {
    let mut progress = Reporter::new(out);
    match outcome {
        StopOutcome::NotRunning => progress.line(format_args!("{MANAGER}: Stopped")),
        StopOutcome::Stopped { .. } => progress.line(format_args!("Stopped {MANAGER}")),
    }
}

/// Builds the command that runs the manager version bound in `.metadata`.
fn manager_command(environment: &Environment) -> Result<ServiceCommand, ManagerError> {
    let metadata = environment.metadata.as_str();
    let version = metadata_get(metadata, "manager_version").ok_or(ManagerError::MissingVersion)?;
    let project = if version.starts_with("branch:") {
        environment.root.join("manager")
    } else {
        environment.install_root.join(format!("manager-{version}"))
    };
    if !project.is_dir() {
        return Err(ManagerError::ProjectNotFound { project });
    }
    if let Err(cause) = ensure_project_environment(&project) {
        return Err(ManagerError::ProjectEnvironmentNotFound { project, cause });
    }
    Ok(ServiceCommand::uv_run(vec![
        "--project".into(),
        project.display().to_string(),
        "python".into(),
        "-m".into(),
        "oqtopus_manager.main".into(),
        "-c".into(),
        environment
            .root
            .join("config/config.yaml")
            .display()
            .to_string(),
        "-l".into(),
        environment
            .root
            .join("config/logging.yaml")
            .display()
            .to_string(),
    ]))
}

#[cfg(test)]
mod tests {
    use std::error::Error as _;
    use std::os::unix::process::ExitStatusExt;
    use std::path::Path;
    use std::process::ExitStatus;

    use super::*;
    use crate::service::ProjectEnvironmentError;
    use crate::text::write_error;

    fn exited_immediately(service: &'static str) -> StartError {
        StartError::ExitedImmediately {
            service,
            status: ExitStatus::from_raw(7 << 8),
        }
    }

    #[test]
    fn an_immediate_exit_is_worded_by_manager_and_keeps_its_cause() {
        let error = start_failure(exited_immediately(MANAGER));

        assert!(matches!(
            error,
            Error::Manager(ManagerError::ExitedImmediately { .. })
        ));
        // The aggregate variant is transparent, so its source is the domain error's cause.
        assert!(matches!(
            error
                .source()
                .and_then(|cause| cause.downcast_ref::<StartError>()),
            Some(StartError::ExitedImmediately {
                service: MANAGER,
                ..
            })
        ));
        assert_eq!(
            reported(&error),
            "Error: failed to start manager. The process exited immediately.\n"
        );
    }

    #[test]
    fn other_start_failures_pass_through_unchanged() {
        let busy = StartError::Busy {
            service: MANAGER,
            owner: None,
        };
        let expected = format!("Error: {busy}\n");

        let error = start_failure(busy);

        assert!(matches!(error, Error::Start(StartError::Busy { .. })));
        assert_eq!(reported(&error), expected);
    }

    fn environment(root: &Path, metadata: &str) -> Environment {
        Environment {
            metadata: metadata.to_owned(),
            root: root.to_path_buf(),
            install_root: root.join("releases"),
        }
    }

    #[test]
    fn a_missing_binding_cannot_build_the_command() {
        let root = tempfile::tempdir().unwrap();

        let error = manager_command(&environment(root.path(), "template=manager\n"));

        assert!(matches!(error, Err(ManagerError::MissingVersion)));
    }

    #[test]
    fn an_uninstalled_release_cannot_build_the_command() {
        let root = tempfile::tempdir().unwrap();
        let expected = root.path().join("releases/manager-v1.2.3");

        let error = manager_command(&environment(root.path(), "manager_version=v1.2.3\n"));

        assert!(matches!(
            error,
            Err(ManagerError::ProjectNotFound { project }) if project == expected
        ));
    }

    #[test]
    fn a_branch_checkout_without_a_python_environment_cannot_build_the_command() {
        let root = tempfile::tempdir().unwrap();
        let checkout = root.path().join("manager");
        std::fs::create_dir(&checkout).unwrap();

        let error = manager_command(&environment(root.path(), "manager_version=branch:main\n"));

        assert!(matches!(
            &error,
            Err(ManagerError::ProjectEnvironmentNotFound { project, .. }) if *project == checkout
        ));
        assert!(matches!(
            error
                .as_ref()
                .err()
                .and_then(|error| error.source())
                .and_then(|cause| cause.downcast_ref::<ProjectEnvironmentError>()),
            Some(ProjectEnvironmentError::NotFound { environment })
                if *environment == checkout.join(".venv")
        ));
        assert_eq!(
            error.err().map(|error| error.to_string()),
            Some(format!(
                "cannot start manager. Python environment not found: {}. \
                 Install the component again to recreate it.",
                checkout.join(".venv").display()
            ))
        );
    }

    fn signal_failure(service: &'static str) -> StopError {
        StopError::Signal {
            service,
            pid: 123,
            cause: std::io::Error::from_raw_os_error(libc::EPERM),
        }
    }

    fn timeout(service: &'static str) -> StopError {
        StopError::Timeout {
            service,
            pid: 123,
            timeout: std::time::Duration::from_secs(5),
        }
    }

    fn reported(error: &Error) -> String {
        let mut out = Vec::new();
        write_error(&mut out, error).unwrap();
        String::from_utf8(out).unwrap()
    }

    fn written(outcome: StopOutcome) -> String {
        let mut out = Vec::new();
        write_stop_outcome(&mut out, outcome).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn signal_and_timeout_failures_are_worded_by_the_domain_and_keep_their_cause() {
        // The aggregate variant is transparent, so its source is the domain error's cause.
        let signal = stop_failure(signal_failure("manager"));
        assert!(matches!(
            signal,
            Error::Manager(ManagerError::StopSignal { pid: 123, .. })
        ));
        assert_eq!(
            reported(&signal),
            "Error: failed to stop 'manager'. Could not send TERM to PID 123.\n"
        );
        assert!(matches!(
            signal
                .source()
                .and_then(|cause| cause.downcast_ref::<StopError>()),
            Some(StopError::Signal { pid: 123, .. })
        ));

        let timeout = stop_failure(timeout("manager"));
        assert!(matches!(
            timeout,
            Error::Manager(ManagerError::StopTimeout { .. })
        ));
        assert_eq!(
            reported(&timeout),
            "Error: failed to stop 'manager'. The process did not exit within 5 seconds after TERM was sent.\n"
        );
        assert!(matches!(
            timeout
                .source()
                .and_then(|cause| cause.downcast_ref::<StopError>()),
            Some(StopError::Timeout { pid: 123, .. })
        ));
    }

    #[test]
    fn other_stop_failures_pass_through_unchanged() {
        let error = stop_failure(StopError::RemovePidFile {
            path: "pids/manager.pid".into(),
            cause: std::io::Error::from(std::io::ErrorKind::PermissionDenied),
        });

        assert!(matches!(
            error,
            Error::Stop(StopError::RemovePidFile { .. })
        ));
        assert_eq!(
            reported(&error),
            format!(
                "Error: failed to remove PID file: {}\n",
                std::io::Error::from(std::io::ErrorKind::PermissionDenied)
            )
        );
    }

    #[test]
    fn stop_outcomes_are_written_in_the_domain_wording() {
        assert_eq!(written(StopOutcome::NotRunning), "manager: Stopped\n");
        assert_eq!(
            written(StopOutcome::Stopped { pid: 123 }),
            "Stopped manager\n"
        );
    }
}
