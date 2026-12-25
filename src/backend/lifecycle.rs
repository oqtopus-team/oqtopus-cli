//! Backend service lifecycle commands.

use std::io::Write;

use crate::args::{is_help, single_target};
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
use crate::text::write_error;

use super::services::BackendService;

pub(crate) fn backend_start<W: Write>(
    args: &[String],
    out: &mut W,
) -> Result<LifecycleOutcome, String> {
    if is_help(args) {
        return Ok(usage(LifecycleKind::BackendStart, 0));
    }
    let environment = validate_environment("backend")?;
    let Some(target) = args.first().filter(|arg| !arg.is_empty()) else {
        return Ok(usage(LifecycleKind::BackendStart, 1));
    };
    let foreground = args.get(1).is_some_and(|arg| arg == "--foreground");
    if args.len() != 1 && !(args.len() == 2 && foreground) {
        return Ok(usage(LifecycleKind::BackendStart, 1));
    }
    if target == "all" {
        if foreground {
            return Err("oqtopus backend start all does not support --foreground. Start one service at a time in foreground mode.".into());
        }
        start_all(&environment, out)
    } else {
        let code = start_backend_service(&environment, target.parse()?, foreground, out)?;
        Ok(result_code(code))
    }
}

pub(crate) fn backend_stop<W: Write, E: Write>(
    args: &[String],
    out: &mut W,
    err: &mut E,
) -> Result<LifecycleOutcome, String> {
    if is_help(args) {
        return Ok(usage(LifecycleKind::BackendStop, 0));
    }
    let environment = validate_environment("backend")?;
    let Some(target) = single_target(args) else {
        return Ok(usage(LifecycleKind::BackendStop, 1));
    };
    if target == "all" {
        Ok(result_code(stop_all(&environment, out, err) as i32))
    } else {
        stop_backend_service(&environment, target.parse()?, out)?;
        Ok(success())
    }
}

pub(crate) fn backend_restart<W: Write, E: Write>(
    args: &[String],
    out: &mut W,
    err: &mut E,
) -> Result<LifecycleOutcome, String> {
    if is_help(args) {
        return Ok(usage(LifecycleKind::BackendRestart, 0));
    }
    let environment = validate_environment("backend")?;
    let Some(target) = single_target(args) else {
        return Ok(usage(LifecycleKind::BackendRestart, 1));
    };
    if target == "all" {
        restart_all(&environment, out, err)
    } else {
        restart_backend_service(&environment, target.parse()?, out)
    }
}

fn start_all<W: Write>(environment: &Environment, out: &mut W) -> Result<LifecycleOutcome, String> {
    for service in BackendService::START_ORDER {
        start_backend_service(environment, service, false, out)?;
    }
    Ok(success())
}

fn restart_all<W: Write, E: Write>(
    environment: &Environment,
    out: &mut W,
    err: &mut E,
) -> Result<LifecycleOutcome, String> {
    if stop_all(environment, out, err) {
        return Ok(result_code(1));
    }
    start_all(environment, out)
}

fn restart_backend_service<W: Write>(
    environment: &Environment,
    service: BackendService,
    out: &mut W,
) -> Result<LifecycleOutcome, String> {
    stop_backend_service(environment, service, out)?;
    start_backend_service(environment, service, false, out)?;
    Ok(success())
}

/// Starting a backend service failed in a way backend words itself.
#[derive(Debug, thiserror::Error)]
enum BackendStartError {
    #[error("failed to start '{service}'. The process exited immediately.")]
    ExitedImmediately {
        service: &'static str,
        #[source]
        cause: StartError,
    },
}

/// Words a shared start failure of `service` for backend.
fn start_failure(service: &'static str, error: StartError) -> String {
    match error {
        error @ StartError::ExitedImmediately { .. } => BackendStartError::ExitedImmediately {
            service,
            cause: error,
        }
        .to_string(),
        error => error::legacy(Error::Start(error)),
    }
}

fn start_backend_service<W: Write>(
    environment: &Environment,
    service: BackendService,
    foreground: bool,
    out: &mut W,
) -> Result<i32, String> {
    let name = service.name();
    let pending =
        match prepare_start(&environment.root, name).map_err(|error| start_failure(name, error))? {
            StartPreparation::AlreadyRunning { pid } => {
                write_already_running(out, name, pid).map_err(error::legacy)?;
                return Ok(0);
            }
            StartPreparation::Ready(pending) => pending,
        };
    let command = backend_command(environment, service)?;
    let mode = if foreground {
        StartMode::Foreground
    } else {
        StartMode::Background(BackgroundOutput::Null)
    };
    let outcome = pending
        .spawn(command, mode, out)
        .map_err(|error| start_failure(name, error))?;
    Ok(outcome.exit_code())
}

fn backend_command(
    environment: &Environment,
    service: BackendService,
) -> Result<ServiceCommand, String> {
    let (component, project_name, module) = match service {
        BackendService::Core | BackendService::SseEngine => {
            ("engine", Some("core"), "oqtopus_engine_core.app")
        }
        BackendService::Mitigator => ("engine", Some("mitigator"), "oqtopus_engine_mitigator.app"),
        BackendService::Estimator => ("engine", Some("estimator"), "oqtopus_engine_estimator.app"),
        BackendService::Combiner => ("engine", Some("combiner"), "oqtopus_engine_combiner.app"),
        BackendService::Tranqu => ("tranqu", None, "tranqu_server.proto.service"),
        BackendService::Gateway => ("gateway", None, "device_gateway.service"),
    };
    let service = service.name();
    let metadata = environment.metadata.as_str();
    let version = metadata_get(metadata, &format!("{component}_version")).ok_or_else(|| {
        format!("cannot start '{service}'. Missing {component}_version in .metadata.")
    })?;
    let mut project = if version.starts_with("branch:") {
        environment.root.join(component)
    } else {
        environment
            .install_root
            .join(format!("{component}-{version}"))
    };
    if let Some(name) = project_name {
        project.push(name);
    }
    if !project.is_dir() {
        return Err(format!(
            "cannot start '{service}'. Installed release directory not found: {}",
            project.display()
        ));
    }
    ensure_project_environment(&project)
        .map_err(|error| format!("cannot start '{service}'. {error}"))?;
    Ok(ServiceCommand::uv_run(vec![
        "--project".into(),
        project.display().to_string(),
        "python".into(),
        "-m".into(),
        module.into(),
        "-c".into(),
        environment
            .root
            .join(format!("config/{service}/config.yaml"))
            .display()
            .to_string(),
        "-l".into(),
        environment
            .root
            .join(format!("config/{service}/logging.yaml"))
            .display()
            .to_string(),
    ])
    .with_config_env())
}

fn stop_backend_service<W: Write>(
    environment: &Environment,
    service: BackendService,
    out: &mut W,
) -> Result<(), String> {
    stop_process(&environment.root, service.name(), StopStyle::Backend, out)
}

fn stop_all<W: Write, E: Write>(environment: &Environment, out: &mut W, err: &mut E) -> bool {
    let mut failed = false;
    for service in BackendService::START_ORDER.into_iter().rev() {
        if let Err(error) = stop_backend_service(environment, service, out) {
            let _ = write_error(err, &Error::from(error));
            failed = true;
        }
    }
    failed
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
    fn an_immediate_exit_is_worded_by_backend_and_keeps_its_cause() {
        let error = BackendStartError::ExitedImmediately {
            service: "core",
            cause: exited_immediately("core"),
        };

        assert!(matches!(
            error
                .source()
                .and_then(|cause| cause.downcast_ref::<StartError>()),
            Some(StartError::ExitedImmediately {
                service: "core",
                ..
            })
        ));
        assert_eq!(
            start_failure("core", exited_immediately("core")),
            "failed to start 'core'. The process exited immediately."
        );
    }

    #[test]
    fn other_start_failures_pass_through_unchanged() {
        let busy = StartError::Busy {
            service: "core",
            owner: None,
        };
        let expected = busy.to_string();

        assert_eq!(start_failure("core", busy), expected);
    }
}
