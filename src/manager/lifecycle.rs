//! Manager service lifecycle commands.

use std::io::Write;

use crate::args::is_help;
use crate::environment::{Environment, validate_environment};
use crate::error::{self, Error};
use crate::lifecycle::{
    LifecycleKind, LifecycleOutcome, result_code, success, usage, write_already_running,
};
use crate::metadata::metadata_get;
use crate::service::{
    BackgroundOutput, ServiceCommand, StartError, StartMode, StartPreparation, StopStyle,
    ensure_project_environment, prepare_start, stop_process,
};

/// The manager's name in its one-service inventory.
const MANAGER: &str = "manager";

pub(crate) fn manager_start<W: Write>(
    args: &[String],
    out: &mut W,
) -> Result<LifecycleOutcome, String> {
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
) -> Result<LifecycleOutcome, String> {
    if is_help(args) {
        return Ok(usage(LifecycleKind::ManagerStop, 0));
    }
    let environment = validate_environment("manager")?;
    if !args.is_empty() {
        return Ok(usage(LifecycleKind::ManagerStop, 1));
    }
    stop_process(&environment.root, "manager", StopStyle::Manager, out)?;
    Ok(success())
}

pub(crate) fn manager_restart<W: Write>(
    args: &[String],
    out: &mut W,
) -> Result<LifecycleOutcome, String> {
    if is_help(args) {
        return Ok(usage(LifecycleKind::ManagerRestart, 0));
    }
    let environment = validate_environment("manager")?;
    if !args.is_empty() {
        return Ok(usage(LifecycleKind::ManagerRestart, 1));
    }
    stop_process(&environment.root, "manager", StopStyle::Manager, out)?;
    start_manager(&environment, false, out)?;
    Ok(success())
}

/// Starting the manager failed in a way the manager words itself.
#[derive(Debug, thiserror::Error)]
enum ManagerStartError {
    #[error("failed to start manager. The process exited immediately.")]
    ExitedImmediately {
        #[source]
        cause: StartError,
    },
}

/// Words a shared start failure for the manager.
fn start_failure(error: StartError) -> String {
    match error {
        error @ StartError::ExitedImmediately { .. } => {
            ManagerStartError::ExitedImmediately { cause: error }.to_string()
        }
        error => error::legacy(Error::Start(error)),
    }
}

fn start_manager<W: Write>(
    environment: &Environment,
    foreground: bool,
    out: &mut W,
) -> Result<i32, String> {
    let pending = match prepare_start(&environment.root, MANAGER).map_err(start_failure)? {
        StartPreparation::AlreadyRunning { pid } => {
            write_already_running(out, MANAGER, pid).map_err(error::legacy)?;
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

fn manager_command(environment: &Environment) -> Result<ServiceCommand, String> {
    let metadata = environment.metadata.as_str();
    let version = metadata_get(metadata, "manager_version")
        .ok_or("cannot start manager. Missing manager_version in .metadata.")?;
    let project = if version.starts_with("branch:") {
        environment.root.join("manager")
    } else {
        environment.install_root.join(format!("manager-{version}"))
    };
    if !project.is_dir() {
        return Err(format!(
            "cannot start manager. Installed release directory not found: {}",
            project.display()
        ));
    }
    ensure_project_environment(&project)
        .map_err(|error| format!("cannot start manager. {error}"))?;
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
    use std::process::ExitStatus;

    use super::*;

    fn exited_immediately(service: &'static str) -> StartError {
        StartError::ExitedImmediately {
            service,
            status: ExitStatus::from_raw(7 << 8),
        }
    }

    #[test]
    fn an_immediate_exit_is_worded_by_manager_and_keeps_its_cause() {
        let error = ManagerStartError::ExitedImmediately {
            cause: exited_immediately(MANAGER),
        };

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
            start_failure(exited_immediately(MANAGER)),
            "failed to start manager. The process exited immediately."
        );
    }

    #[test]
    fn other_start_failures_pass_through_unchanged() {
        let busy = StartError::Busy {
            service: MANAGER,
            owner: None,
        };
        let expected = busy.to_string();

        assert_eq!(start_failure(busy), expected);
    }
}
