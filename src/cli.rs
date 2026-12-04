//! Command routing and output orchestration for the native CLI.

use std::io;

use crate::backend::{
    backend_build, backend_device_status, backend_info, backend_install, backend_restart,
    backend_start, backend_status, backend_stop, backend_uninstall, backend_update,
    backend_versions,
};
use crate::cloud_local::{
    cloud_local_info, cloud_local_install, cloud_local_restart, cloud_local_start,
    cloud_local_status, cloud_local_stop, cloud_local_uninstall, cloud_local_update,
    cloud_local_versions,
};
use crate::completion::completion;
use crate::error::Error;
use crate::init::init;
use crate::manager::{
    manager_info, manager_install, manager_restart, manager_start, manager_status, manager_stop,
    manager_uninstall, manager_update, manager_versions,
};
use crate::text;
use crate::version::version_info;

const EXIT_SUCCESS: i32 = 0;
const EXIT_FAILURE: i32 = 1;

/// Implementation selected for a command-line invocation.
///
/// Every route is native; there is no remaining fallback to a legacy implementation.
pub(crate) enum Route {
    Help,
    Version,
    Init,
    Completion,
    UnknownCommand,
    BackendHelp,
    BackendUnknown,
    BackendInfo,
    BackendStatus,
    BackendDeviceStatus,
    BackendVersions,
    BackendInstall,
    BackendBuild,
    BackendUninstall,
    BackendUpdate,
    BackendStart,
    BackendStop,
    BackendRestart,
    CloudLocalHelp,
    CloudLocalUnknown,
    CloudLocalInfo,
    CloudLocalStatus,
    CloudLocalVersions,
    CloudLocalInstall,
    CloudLocalUninstall,
    CloudLocalUpdate,
    CloudLocalStart,
    CloudLocalStop,
    CloudLocalRestart,
    ManagerHelp,
    ManagerUnknown,
    ManagerInfo,
    ManagerStatus,
    ManagerVersions,
    ManagerInstall,
    ManagerUninstall,
    ManagerUpdate,
    ManagerStart,
    ManagerStop,
    ManagerRestart,
}

/// Selects the Rust implementation for a command-line invocation.
pub(crate) fn route(args: &[String]) -> Route {
    // Only the two leading words select a route; the rest belongs to the command itself.
    let command = args.first().map(String::as_str);
    let action = args.get(1).map(String::as_str);

    match command {
        None | Some("" | "help" | "--help") => Route::Help,
        Some("version" | "--version") => Route::Version,
        Some("init") => Route::Init,
        Some("completion") => Route::Completion,
        Some("backend") => match action {
            None | Some("" | "help" | "--help") => Route::BackendHelp,
            Some("info") => Route::BackendInfo,
            Some("status") => Route::BackendStatus,
            Some("device-status") => Route::BackendDeviceStatus,
            Some("versions") => Route::BackendVersions,
            Some("install") => Route::BackendInstall,
            Some("build") => Route::BackendBuild,
            Some("uninstall") => Route::BackendUninstall,
            Some("update") => Route::BackendUpdate,
            Some("start") => Route::BackendStart,
            Some("stop") => Route::BackendStop,
            Some("restart") => Route::BackendRestart,
            Some(_) => Route::BackendUnknown,
        },
        Some("cloud-local") => match action {
            None | Some("" | "help" | "--help") => Route::CloudLocalHelp,
            Some("info") => Route::CloudLocalInfo,
            Some("status") => Route::CloudLocalStatus,
            Some("versions") => Route::CloudLocalVersions,
            Some("install") => Route::CloudLocalInstall,
            Some("uninstall") => Route::CloudLocalUninstall,
            Some("update") => Route::CloudLocalUpdate,
            Some("start") => Route::CloudLocalStart,
            Some("stop") => Route::CloudLocalStop,
            Some("restart") => Route::CloudLocalRestart,
            Some(_) => Route::CloudLocalUnknown,
        },
        Some("manager") => match action {
            None | Some("" | "help" | "--help") => Route::ManagerHelp,
            Some("info") => Route::ManagerInfo,
            Some("status") => Route::ManagerStatus,
            Some("versions") => Route::ManagerVersions,
            Some("install") => Route::ManagerInstall,
            Some("uninstall") => Route::ManagerUninstall,
            Some("update") => Route::ManagerUpdate,
            Some("start") => Route::ManagerStart,
            Some("stop") => Route::ManagerStop,
            Some("restart") => Route::ManagerRestart,
            Some(_) => Route::ManagerUnknown,
        },
        Some(_) => Route::UnknownCommand,
    }
}

/// Executes one CLI invocation and returns its process exit status.
pub(crate) fn run(args: &[String]) -> i32 {
    // Template subcommands consume two leading words. `init` and `completion` consume only their
    // top-level word.
    let command_args = args.get(2..).unwrap_or_default();
    let top_level_args = args.get(1..).unwrap_or_default();

    // Commands report their own exit status; a returned error is always a failure.
    //
    // Most commands compute a result and then render it, so they take the stdout lock only for the
    // rendering step. The install, build, uninstall, and update routes instead stream progress
    // while they work, so they hold one lock across both the command and its final output; that
    // keeps progress and result in a single ordered stream.
    let outcome: Result<i32, Error> = match route(args) {
        Route::Help => text::write_help(&mut io::stdout().lock())
            .map(|()| EXIT_SUCCESS)
            .map_err(write_failed("help")),
        Route::Version => text::write_version(&mut io::stdout().lock(), &version_info())
            .map(|()| EXIT_SUCCESS)
            .map_err(write_failed("version")),
        Route::Init => init(top_level_args)
            .map_err(Error::from)
            .and_then(|result| {
                text::write_init(&mut io::stdout().lock(), &result)
                    .map(|()| result.exit_code())
                    .map_err(write_failed("init result"))
            }),
        Route::Completion => completion(top_level_args)
            .map_err(Error::from)
            .and_then(|result| {
                text::write_completion(&mut io::stdout().lock(), &result)
                    .map(|()| result.exit_code())
                    .map_err(write_failed("completion result"))
            }),
        Route::UnknownCommand => Err(Error::from(format!("unknown command: {}", args[0]))),
        Route::BackendHelp => text::write_backend_help(&mut io::stdout().lock())
            .map(|()| EXIT_SUCCESS)
            .map_err(write_failed("backend help")),
        Route::BackendUnknown => Err(Error::from(format!("unknown backend command: {}", args[1]))),
        Route::BackendInfo => backend_info(command_args)
            .map_err(Error::from)
            .and_then(|info| {
                text::write_backend_info(&mut io::stdout().lock(), &info)
                    .map(|()| EXIT_SUCCESS)
                    .map_err(write_failed("backend info"))
            }),
        Route::BackendStatus => {
            backend_status(command_args)
                .map_err(Error::from)
                .and_then(|status| {
                    text::write_backend_status(&mut io::stdout().lock(), &status)
                        .map(|()| EXIT_SUCCESS)
                        .map_err(write_failed("backend status"))
                })
        }
        Route::BackendDeviceStatus => backend_device_status(command_args)
            .map_err(Error::from)
            .and_then(|status| {
                text::write_backend_device_status(&mut io::stdout().lock(), &status)
                    .map(|()| status.exit_code())
                    .map_err(write_failed("backend device status"))
            }),
        Route::BackendVersions => backend_versions(command_args)
            .map_err(Error::from)
            .and_then(|result| {
                text::write_versions(&mut io::stdout().lock(), &result)
                    .map(|()| result.exit_code())
                    .map_err(write_failed("backend versions"))
            }),
        Route::BackendInstall => operation_stdout(
            |out| backend_install(command_args, out),
            "backend install result",
        ),
        Route::BackendBuild => operation_stdout(
            |out| backend_build(command_args, out),
            "backend build result",
        ),
        Route::BackendUninstall => operation_stdout(
            |out| backend_uninstall(command_args, out),
            "backend uninstall result",
        ),
        Route::BackendUpdate => operation_stdout(
            |out| backend_update(command_args, out),
            "backend update result",
        ),
        Route::BackendStart => lifecycle_stdout(|out, _err| backend_start(command_args, out)),
        Route::BackendStop => lifecycle_stdout(|out, err| backend_stop(command_args, out, err)),
        Route::BackendRestart => {
            lifecycle_stdout(|out, err| backend_restart(command_args, out, err))
        }
        Route::CloudLocalHelp => text::write_cloud_local_help(&mut io::stdout().lock())
            .map(|()| EXIT_SUCCESS)
            .map_err(write_failed("cloud-local help")),
        Route::CloudLocalUnknown => Err(Error::from(format!(
            "unknown cloud-local command: {}",
            args[1]
        ))),
        Route::CloudLocalInfo => cloud_local_info(command_args)
            .map_err(Error::from)
            .and_then(|info| {
                text::write_cloud_local_info(&mut io::stdout().lock(), &info)
                    .map(|()| EXIT_SUCCESS)
                    .map_err(write_failed("cloud-local info"))
            }),
        Route::CloudLocalStatus => cloud_local_status(command_args)
            .map_err(Error::from)
            .and_then(|status| {
                text::write_cloud_local_status(&mut io::stdout().lock(), &status)
                    .map(|()| EXIT_SUCCESS)
                    .map_err(write_failed("cloud-local status"))
            }),
        Route::CloudLocalVersions => cloud_local_versions(command_args)
            .map_err(Error::from)
            .and_then(|result| {
                text::write_versions(&mut io::stdout().lock(), &result)
                    .map(|()| result.exit_code())
                    .map_err(write_failed("cloud-local versions"))
            }),
        Route::CloudLocalInstall => operation_stdout(
            |out| cloud_local_install(command_args, out),
            "cloud-local install result",
        ),
        Route::CloudLocalUninstall => operation_stdout(
            |out| cloud_local_uninstall(command_args, out),
            "cloud-local uninstall result",
        ),
        Route::CloudLocalUpdate => operation_stdout(
            |out| cloud_local_update(command_args, out),
            "cloud-local update result",
        ),
        Route::CloudLocalStart => {
            lifecycle_stdout(|out, err| cloud_local_start(command_args, out, err))
        }
        Route::CloudLocalStop => {
            lifecycle_stdout(|out, err| cloud_local_stop(command_args, out, err))
        }
        Route::CloudLocalRestart => {
            lifecycle_stdout(|out, err| cloud_local_restart(command_args, out, err))
        }
        Route::ManagerHelp => text::write_manager_help(&mut io::stdout().lock())
            .map(|()| EXIT_SUCCESS)
            .map_err(write_failed("manager help")),
        Route::ManagerUnknown => Err(Error::from(format!("unknown manager command: {}", args[1]))),
        Route::ManagerInfo => manager_info(command_args)
            .map_err(Error::from)
            .and_then(|info| {
                text::write_manager_info(&mut io::stdout().lock(), &info)
                    .map(|()| EXIT_SUCCESS)
                    .map_err(write_failed("manager info"))
            }),
        Route::ManagerStatus => {
            manager_status(command_args)
                .map_err(Error::from)
                .and_then(|status| {
                    text::write_manager_status(&mut io::stdout().lock(), &status)
                        .map(|()| EXIT_SUCCESS)
                        .map_err(write_failed("manager status"))
                })
        }
        Route::ManagerVersions => manager_versions(command_args)
            .map_err(Error::from)
            .and_then(|result| {
                text::write_versions(&mut io::stdout().lock(), &result)
                    .map(|()| result.exit_code())
                    .map_err(write_failed("manager versions"))
            }),
        Route::ManagerInstall => operation_stdout(
            |out| manager_install(command_args, out),
            "manager install result",
        ),
        Route::ManagerUninstall => operation_stdout(
            |out| manager_uninstall(command_args, out),
            "manager uninstall result",
        ),
        Route::ManagerUpdate => operation_stdout(
            |out| manager_update(command_args, out),
            "manager update result",
        ),
        Route::ManagerStart => lifecycle_stdout(|out, _err| manager_start(command_args, out)),
        Route::ManagerStop => lifecycle_stdout(|out, _err| manager_stop(command_args, out)),
        Route::ManagerRestart => lifecycle_stdout(|out, _err| manager_restart(command_args, out)),
    };

    match outcome {
        Ok(code) => code,
        Err(error) => {
            let _ = text::write_error(&mut io::stderr().lock(), &error);
            EXIT_FAILURE
        }
    }
}

fn lifecycle_stdout(
    command: impl FnOnce(
        &mut io::StdoutLock<'_>,
        &mut io::StderrLock<'_>,
    ) -> Result<crate::lifecycle::LifecycleOutcome, String>,
) -> Result<i32, Error> {
    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();
    let result = command(&mut stdout, &mut stderr)?;
    text::write_lifecycle(&mut stdout, &result)
        .map(|()| result.exit_code())
        .map_err(write_failed("lifecycle result"))
}

fn operation_stdout(
    command: impl FnOnce(&mut io::StdoutLock<'_>) -> Result<crate::operations::OperationOutcome, String>,
    what: &'static str,
) -> Result<i32, Error> {
    let mut stdout = io::stdout().lock();
    let result = command(&mut stdout)?;
    text::write_operation(&mut stdout, &result)
        .map(|()| result.exit_code())
        .map_err(write_failed(what))
}

/// Wraps a failure to write the final result of a command.
fn write_failed(what: &'static str) -> impl FnOnce(io::Error) -> Error {
    move |cause| Error::WriteResult { what, cause }
}
