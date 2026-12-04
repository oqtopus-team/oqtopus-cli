//! Backend service lifecycle commands.

use std::io::Write;

use crate::args::{is_help, single_target};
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
use crate::text::write_error;

use super::BackendError;
use super::services::BackendService;

pub(crate) fn backend_start<W: Write>(
    args: &[String],
    out: &mut W,
) -> Result<LifecycleOutcome, Error> {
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
            return Err(BackendError::StartAllInForeground.into());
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
) -> Result<LifecycleOutcome, Error> {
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
) -> Result<LifecycleOutcome, Error> {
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

fn start_all<W: Write>(environment: &Environment, out: &mut W) -> Result<LifecycleOutcome, Error> {
    for service in BackendService::START_ORDER {
        start_backend_service(environment, service, false, out)?;
    }
    Ok(success())
}

fn restart_all<W: Write, E: Write>(
    environment: &Environment,
    out: &mut W,
    err: &mut E,
) -> Result<LifecycleOutcome, Error> {
    if stop_all(environment, out, err) {
        return Ok(result_code(1));
    }
    start_all(environment, out)
}

fn restart_backend_service<W: Write>(
    environment: &Environment,
    service: BackendService,
    out: &mut W,
) -> Result<LifecycleOutcome, Error> {
    stop_backend_service(environment, service, out)?;
    start_backend_service(environment, service, false, out)?;
    Ok(success())
}

/// Words a shared start failure of `service` for backend; the others pass through unchanged.
fn start_failure(service: &'static str, error: StartError) -> Error {
    match error {
        error @ StartError::ExitedImmediately { .. } => BackendError::ExitedImmediately {
            service,
            cause: error,
        }
        .into(),
        error => Error::Start(error),
    }
}

fn start_backend_service<W: Write>(
    environment: &Environment,
    service: BackendService,
    foreground: bool,
    out: &mut W,
) -> Result<i32, Error> {
    let name = service.name();
    let pending =
        match prepare_start(&environment.root, name).map_err(|error| start_failure(name, error))? {
            StartPreparation::AlreadyRunning { pid } => {
                write_already_running(out, name, pid)?;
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
) -> Result<ServiceCommand, BackendError> {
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
    let version = metadata_get(metadata, &format!("{component}_version"))
        .ok_or(BackendError::MissingComponentVersion { service, component })?;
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
        return Err(BackendError::ProjectNotFound { service, project });
    }
    if let Err(cause) = ensure_project_environment(&project) {
        return Err(BackendError::MissingProjectEnvironment {
            service,
            project,
            cause,
        });
    }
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

/// Words a shared stop failure for backend; the others pass through unchanged.
fn stop_failure(error: StopError) -> Error {
    match error {
        StopError::Signal { service, pid, .. } => BackendError::StopSignal {
            service,
            pid,
            cause: error,
        }
        .into(),
        StopError::Timeout { service, .. } => BackendError::StopTimeout {
            service,
            cause: error,
        }
        .into(),
        error => Error::Stop(error),
    }
}

fn stop_backend_service<W: Write>(
    environment: &Environment,
    service: BackendService,
    out: &mut W,
) -> Result<(), Error> {
    let name = service.name();
    let outcome = stop_process(&environment.root, name).map_err(stop_failure)?;
    write_stop_outcome(out, name, outcome)?;
    Ok(())
}

/// Writes backend's line for a stop that succeeded, which never shows the PID.
fn write_stop_outcome<W: Write>(
    out: &mut W,
    service: &str,
    outcome: StopOutcome,
) -> Result<(), ProgressError> {
    let mut progress = Reporter::new(out);
    match outcome {
        StopOutcome::NotRunning => progress.line(format_args!("{service}: Stopped")),
        StopOutcome::Stopped { .. } => progress.line(format_args!("Stopped {service}")),
    }
}

/// Stops every service in reverse start order, reporting each failure on `err` and continuing.
///
/// Returns whether any service failed.
fn stop_all<W: Write, E: Write>(environment: &Environment, out: &mut W, err: &mut E) -> bool {
    let mut failed = false;
    for service in BackendService::START_ORDER.into_iter().rev() {
        if let Err(error) = stop_backend_service(environment, service, out) {
            // A report that cannot be written has nowhere else to go; the exit status still says
            // that a service failed.
            let _ = write_error(err, &error);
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
    use crate::service::ProjectEnvironmentError;

    fn exited_immediately(service: &'static str) -> StartError {
        StartError::ExitedImmediately {
            service,
            status: ExitStatus::from_raw(7 << 8),
        }
    }

    #[test]
    fn an_immediate_exit_is_worded_by_backend_and_keeps_its_cause() {
        let error = start_failure("core", exited_immediately("core"));

        assert!(matches!(
            error,
            Error::Backend(BackendError::ExitedImmediately {
                service: "core",
                ..
            })
        ));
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
            reported(&error),
            "Error: failed to start 'core'. The process exited immediately.\n"
        );
    }

    #[test]
    fn other_start_failures_pass_through_unchanged() {
        let busy = StartError::Busy {
            service: "core",
            owner: None,
        };
        let expected = format!("Error: {busy}\n");

        let error = start_failure("core", busy);

        assert!(matches!(
            error,
            Error::Start(StartError::Busy {
                service: "core",
                owner: None
            })
        ));
        assert_eq!(reported(&error), expected);
    }

    /// An environment rooted at `root` whose metadata holds only `bindings`.
    fn environment(root: &std::path::Path, bindings: &str) -> Environment {
        Environment {
            metadata: bindings.to_owned(),
            root: root.join("work"),
            install_root: root.join("releases"),
        }
    }

    #[test]
    fn a_service_without_a_component_binding_cannot_be_started() {
        let root = tempfile::tempdir().unwrap();
        let environment = environment(root.path(), "");

        let error = backend_command(&environment, BackendService::Tranqu).err();

        assert!(matches!(
            error,
            Some(BackendError::MissingComponentVersion {
                service: "tranqu",
                component: "tranqu",
            })
        ));
        assert_eq!(
            error.map(|error| error.to_string()).as_deref(),
            Some("cannot start 'tranqu'. Missing tranqu_version in .metadata.")
        );
    }

    #[test]
    fn a_service_whose_project_is_missing_names_the_directory() {
        let root = tempfile::tempdir().unwrap();
        let environment = environment(root.path(), "engine_version=v1.2.3\n");
        let project = root.path().join("releases/engine-v1.2.3/mitigator");

        let error = backend_command(&environment, BackendService::Mitigator).err();

        assert!(matches!(
            &error,
            Some(BackendError::ProjectNotFound {
                service: "mitigator",
                project: path,
            }) if *path == project
        ));
    }

    #[test]
    fn a_service_whose_project_has_no_environment_keeps_the_project() {
        let root = tempfile::tempdir().unwrap();
        let environment = environment(root.path(), "gateway_version=branch:main\n");
        let project = root.path().join("work/gateway");
        std::fs::create_dir_all(&project).unwrap();

        let error = backend_command(&environment, BackendService::Gateway).err();

        assert!(matches!(
            &error,
            Some(BackendError::MissingProjectEnvironment {
                service: "gateway",
                project: path,
                ..
            }) if *path == project
        ));
        assert!(matches!(
            error
                .as_ref()
                .and_then(|error| error.source())
                .and_then(|cause| cause.downcast_ref::<ProjectEnvironmentError>()),
            Some(ProjectEnvironmentError::NotFound { environment })
                if *environment == project.join(".venv")
        ));
        assert_eq!(
            error.map(|error| error.to_string()),
            Some(format!(
                "cannot start 'gateway'. Python environment not found: {}. Install the component again to recreate it.",
                project.join(".venv").display()
            ))
        );
    }

    #[test]
    fn unknown_services_are_rejected_by_name() {
        let error = "unknown".parse::<BackendService>().err();

        assert!(matches!(
            &error,
            Some(BackendError::UnknownService { name }) if name == "unknown"
        ));
        assert_eq!(
            error.map(|error| error.to_string()).as_deref(),
            Some("unknown service: unknown")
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

    fn written(service: &'static str, outcome: StopOutcome) -> String {
        let mut out = Vec::new();
        write_stop_outcome(&mut out, service, outcome).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn signal_and_timeout_failures_are_worded_by_the_domain_and_keep_their_cause() {
        // The aggregate variant is transparent, so its source is the domain error's cause.
        let signal = stop_failure(signal_failure("core"));
        assert!(matches!(
            signal,
            Error::Backend(BackendError::StopSignal {
                service: "core",
                pid: 123,
                ..
            })
        ));
        assert_eq!(
            reported(&signal),
            "Error: failed to stop 'core'. Could not send TERM to PID 123.\n"
        );
        assert!(matches!(
            signal
                .source()
                .and_then(|cause| cause.downcast_ref::<StopError>()),
            Some(StopError::Signal { pid: 123, .. })
        ));

        let timeout = stop_failure(timeout("core"));
        assert!(matches!(
            timeout,
            Error::Backend(BackendError::StopTimeout {
                service: "core",
                ..
            })
        ));
        assert_eq!(
            reported(&timeout),
            "Error: failed to stop 'core'. The process did not exit within 5 seconds after TERM was sent.\n"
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
            path: "pids/core.pid".into(),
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
        assert_eq!(written("core", StopOutcome::NotRunning), "core: Stopped\n");
        assert_eq!(
            written("core", StopOutcome::Stopped { pid: 123 }),
            "Stopped core\n"
        );
    }
}
