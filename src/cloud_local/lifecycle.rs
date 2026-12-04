//! Cloud-local service lifecycle commands.

use crate::args::{is_help, single_target, validate_member};
use crate::environment::{NamedEnvironment, validate_named_environment};
use crate::error::Error;
use crate::lifecycle::{
    LifecycleKind, LifecycleOutcome, result_code, success, usage, write_already_running,
};
use crate::process::{self, ensure_command};
use crate::progress::{ProgressError, Reporter};
use crate::service::{
    BackgroundOutput, ServiceCommand, StartError, StartMode, StartPreparation, StopError,
    StopOutcome, prepare_start, stop_process,
};
use crate::text::write_error;
use std::io::Write;

use super::{
    CloudLocalError, DATABASE, SERVICES, infra_command, require_cloud_directory,
    require_cloud_entry, require_project_environment,
};

// Startup follows the same domain inventory used by status. Shutdown reverses dependencies.
const STOP_ORDER: [&str; 6] = ["user", "provider", "admin", "user_signup", "worker", "db"];

pub(crate) fn cloud_local_start<W: Write, E: Write>(
    args: &[String],
    out: &mut W,
    _err: &mut E,
) -> Result<LifecycleOutcome, Error> {
    if is_help(args) {
        return Ok(usage(LifecycleKind::CloudLocalStart, 0));
    }
    let environment = validate_named_environment("cloud-local")?;
    let Some(target) = args.first().filter(|arg| !arg.is_empty()) else {
        return Ok(usage(LifecycleKind::CloudLocalStart, 1));
    };
    // Trailing start arguments remain ignored for compatibility with the established CLI behavior.
    let foreground = args.get(1).is_some_and(|arg| arg == "--foreground");
    if target == "all" {
        if foreground {
            return Err(CloudLocalError::ForegroundAll.into());
        }
        for service in SERVICES {
            start_cloud_service(&environment, service, false, out)?;
        }
    } else {
        let service = validate_member(target, &SERVICES)?;
        let code = start_cloud_service(&environment, service, foreground, out)?;
        return Ok(result_code(code));
    }
    Ok(success())
}

pub(crate) fn cloud_local_stop<W: Write, E: Write>(
    args: &[String],
    out: &mut W,
    err: &mut E,
) -> Result<LifecycleOutcome, Error> {
    if is_help(args) {
        return Ok(usage(LifecycleKind::CloudLocalStop, 0));
    }
    let environment = validate_named_environment("cloud-local")?;
    let Some(target) = single_target(args) else {
        return Ok(usage(LifecycleKind::CloudLocalStop, 1));
    };
    if target == "all" {
        let failed = stop_many_named(&environment, &STOP_ORDER, out, err);
        return Ok(result_code(failed as i32));
    }
    let service = validate_member(target, &SERVICES)?;
    stop_cloud_service(&environment, service, out)?;
    Ok(success())
}

pub(crate) fn cloud_local_restart<W: Write, E: Write>(
    args: &[String],
    out: &mut W,
    err: &mut E,
) -> Result<LifecycleOutcome, Error> {
    if is_help(args) {
        return Ok(usage(LifecycleKind::CloudLocalRestart, 0));
    }
    let environment = validate_named_environment("cloud-local")?;
    let Some(target) = single_target(args) else {
        return Ok(usage(LifecycleKind::CloudLocalRestart, 1));
    };
    if target == "all" {
        if stop_many_named(&environment, &STOP_ORDER, out, err) {
            return Ok(result_code(1));
        }
        for service in SERVICES {
            start_cloud_service(&environment, service, false, out)?;
        }
    } else {
        let service = validate_member(target, &SERVICES)?;
        stop_cloud_service(&environment, service, out)?;
        start_cloud_service(&environment, service, false, out)?;
    }
    Ok(success())
}

/// Words a shared start failure of `service` for cloud-local; the others pass through unchanged.
fn start_failure(service: &'static str, error: StartError) -> Error {
    match error {
        error @ StartError::ExitedImmediately { .. } => CloudLocalError::ExitedImmediately {
            service,
            cause: error,
        }
        .into(),
        error => Error::Start(error),
    }
}

/// Starts `service`, an entry of [`SERVICES`].
fn start_cloud_service<W: Write>(
    environment: &NamedEnvironment,
    service: &'static str,
    foreground: bool,
    out: &mut W,
) -> Result<i32, Error> {
    if service == DATABASE {
        return run_database(environment, "start", out).map(|()| 0);
    }
    let root = &environment.environment.root;
    let pending =
        match prepare_start(root, service).map_err(|error| start_failure(service, error))? {
            StartPreparation::AlreadyRunning { pid } => {
                write_already_running(out, service, pid)?;
                return Ok(0);
            }
            StartPreparation::Ready(pending) => pending,
        };
    let command = cloud_command(environment, service)?;
    let mode = if foreground {
        StartMode::Foreground
    } else {
        StartMode::Background(BackgroundOutput::Log(
            root.join(format!("logs/{service}/service.log")),
        ))
    };
    let outcome = pending
        .spawn(command, mode, out)
        .map_err(|error| start_failure(service, error))?;
    Ok(outcome.exit_code())
}

fn cloud_command(
    environment: &NamedEnvironment,
    service: &'static str,
) -> Result<ServiceCommand, CloudLocalError> {
    let cloud = require_cloud_directory(&environment.environment, service, "start")?;
    if !cloud.is_dir() {
        return Err(CloudLocalError::CloudDirectoryNotFound {
            service,
            path: cloud,
        });
    }
    require_project_environment(&cloud, service, "start")?;
    let entry = match service {
        "user" => "oqtopus-cloud-user-api",
        "provider" => "oqtopus-cloud-provider-api",
        "admin" => "oqtopus-cloud-admin-api",
        "user_signup" => "oqtopus-cloud-user-signup-api",
        "worker" => "oqtopus-cloud-worker",
        _ => return Err(CloudLocalError::UnknownService { service }),
    };
    require_cloud_entry(&cloud, entry, service, "start")?;
    Ok(ServiceCommand::uv_run(vec![
        "--project".into(),
        cloud.display().to_string(),
        entry.into(),
    ])
    .with_config_env())
}

/// Delegates database and storage lifecycle, including readiness and setup, to the cloud.
fn run_database<W: Write>(
    environment: &NamedEnvironment,
    action: &'static str,
    out: &mut W,
) -> Result<(), Error> {
    ensure_command("docker")?;
    ensure_command("uv")?;
    let mut command = infra_command(environment, action)?;
    let (name, before, after) = match action {
        "start" => ("oqtopus-cloud-infra start", "Starting db", "Started db"),
        _ => ("oqtopus-cloud-infra stop", "Stopping db", "Stopped db"),
    };
    let mut progress = Reporter::new(out);
    // Flushed before the infra command inherits the stream.
    progress.line(before)?;
    process::run(name, &mut command)
        .map_err(|cause| CloudLocalError::Database { action, cause })?;
    progress.line(after)?;
    Ok(())
}

/// Words a shared stop failure for cloud-local; the others pass through unchanged.
fn stop_failure(error: StopError) -> Error {
    match error {
        StopError::Signal { service, pid, .. } => CloudLocalError::StopSignal {
            service,
            pid,
            cause: error,
        }
        .into(),
        StopError::Timeout { service, pid, .. } => CloudLocalError::StopTimeout {
            service,
            pid,
            cause: error,
        }
        .into(),
        error => Error::Stop(error),
    }
}

/// Stops `service`, an entry of [`SERVICES`].
fn stop_cloud_service<W: Write>(
    environment: &NamedEnvironment,
    service: &'static str,
    out: &mut W,
) -> Result<(), Error> {
    if service == DATABASE {
        return run_database(environment, "stop", out);
    }
    let outcome = stop_process(&environment.environment.root, service).map_err(stop_failure)?;
    write_stop_outcome(out, service, outcome)?;
    Ok(())
}

/// Writes cloud-local's line for a stop that succeeded, which names the PID it stopped.
fn write_stop_outcome<W: Write>(
    out: &mut W,
    service: &str,
    outcome: StopOutcome,
) -> Result<(), ProgressError> {
    let mut progress = Reporter::new(out);
    match outcome {
        StopOutcome::NotRunning => progress.line(format_args!("{service} is not running.")),
        StopOutcome::Stopped { pid } => {
            progress.line(format_args!("Stopped {service} (PID {pid})"))
        }
    }
}

/// Stops `services` in order, reporting each failure on `err` and continuing.
///
/// Returns whether any service failed.
fn stop_many_named<W: Write, E: Write>(
    environment: &NamedEnvironment,
    services: &[&'static str],
    out: &mut W,
    err: &mut E,
) -> bool {
    let mut failed = false;
    for &service in services {
        if let Err(error) = stop_cloud_service(environment, service, out) {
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
    use crate::process::ChildError;

    fn exited_immediately(service: &'static str) -> StartError {
        StartError::ExitedImmediately {
            service,
            status: ExitStatus::from_raw(7 << 8),
        }
    }

    #[test]
    fn an_immediate_exit_is_worded_by_cloud_local_and_keeps_its_cause() {
        let error = start_failure("worker", exited_immediately("worker"));

        assert!(matches!(
            error,
            Error::CloudLocal(CloudLocalError::ExitedImmediately {
                service: "worker",
                ..
            })
        ));
        // The aggregate variant is transparent, so its source is the domain error's cause.
        assert!(matches!(
            error
                .source()
                .and_then(|cause| cause.downcast_ref::<StartError>()),
            Some(StartError::ExitedImmediately {
                service: "worker",
                ..
            })
        ));
        assert_eq!(
            reported(&error),
            "Error: failed to start 'worker'. The process exited immediately.\n"
        );
    }

    #[test]
    fn other_start_failures_pass_through_unchanged() {
        let busy = StartError::Busy {
            service: "worker",
            owner: None,
        };
        let expected = format!("Error: {busy}\n");

        let error = start_failure("worker", busy);

        assert!(matches!(
            error,
            Error::Start(StartError::Busy {
                service: "worker",
                ..
            })
        ));
        assert_eq!(reported(&error), expected);
    }

    #[test]
    fn a_bound_cloud_that_is_missing_is_reported_with_its_directory() {
        let root = tempfile::tempdir().expect("create fixture directory");
        let environment = NamedEnvironment {
            environment: crate::environment::Environment {
                metadata: "cloud_local_cloud_version=v1.8.0\n".to_owned(),
                root: root.path().join("env"),
                install_root: root.path().join("releases"),
            },
            name: "test".to_owned(),
        };

        let error = cloud_command(&environment, "worker").err();

        assert!(matches!(
            &error,
            Some(CloudLocalError::CloudDirectoryNotFound { service: "worker", path })
                if *path == root.path().join("releases/cloud-v1.8.0")
        ));
    }

    #[test]
    fn a_service_without_an_entry_point_is_unknown() {
        let root = tempfile::tempdir().expect("create fixture directory");
        let cloud = root.path().join("releases/cloud-v1.8.0");
        std::fs::create_dir_all(cloud.join(".venv")).expect("create cloud fixture");
        let environment = NamedEnvironment {
            environment: crate::environment::Environment {
                metadata: "cloud_local_cloud_version=v1.8.0\n".to_owned(),
                root: root.path().join("env"),
                install_root: root.path().join("releases"),
            },
            name: "test".to_owned(),
        };

        let error = cloud_command(&environment, DATABASE).err();

        assert!(matches!(
            error,
            Some(CloudLocalError::UnknownService { service: "db" })
        ));
    }

    #[test]
    fn a_failed_infra_command_is_worded_by_cloud_local_and_keeps_its_cause() {
        let error = Error::from(CloudLocalError::Database {
            action: "stop",
            cause: ChildError::Status {
                name: "oqtopus-cloud-infra stop",
                program: "uv".into(),
                status: ExitStatus::from_raw(7 << 8),
            },
        });

        assert!(matches!(
            error,
            Error::CloudLocal(CloudLocalError::Database { action: "stop", .. })
        ));
        assert!(matches!(
            error
                .source()
                .and_then(|cause| cause.downcast_ref::<ChildError>()),
            Some(ChildError::Status { status, .. }) if status.code() == Some(7)
        ));
        assert_eq!(reported(&error), "Error: failed to stop db.\n");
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
        let signal = stop_failure(signal_failure("worker"));
        assert!(matches!(
            signal,
            Error::CloudLocal(CloudLocalError::StopSignal {
                service: "worker",
                pid: 123,
                ..
            })
        ));
        assert_eq!(
            reported(&signal),
            "Error: failed to send TERM to worker (PID 123).\n"
        );
        assert!(matches!(
            signal
                .source()
                .and_then(|cause| cause.downcast_ref::<StopError>()),
            Some(StopError::Signal { pid: 123, .. })
        ));

        let timeout = stop_failure(timeout("worker"));
        assert!(matches!(
            timeout,
            Error::CloudLocal(CloudLocalError::StopTimeout {
                service: "worker",
                pid: 123,
                ..
            })
        ));
        assert_eq!(
            reported(&timeout),
            "Error: worker (PID 123) did not stop within 5 seconds.\n"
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
            path: "pids/worker.pid".into(),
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
        assert_eq!(
            written("worker", StopOutcome::NotRunning),
            "worker is not running.\n"
        );
        assert_eq!(
            written("worker", StopOutcome::Stopped { pid: 123 }),
            "Stopped worker (PID 123)\n"
        );
    }
}
