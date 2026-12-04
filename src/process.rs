//! Lookup and execution of one-shot external programs such as `uv sync` and `docker build`.
//!
//! A one-shot program runs to completion with the standard streams the caller configured, and
//! only its success matters. [`ChildError`] tells apart a program missing from `PATH`, one that
//! could not be started, and one that exited unsuccessfully; callers word each failure for their
//! own command. A run carries two names: the caller's name for it, which the user knows (such as
//! `oqtopus-cloud-infra start`), and the executable actually run (such as `uv`). Long-running
//! services are started by `service`, not here.

use std::env;
use std::ffi::{OsStr, OsString};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, ExitStatus};

/// A one-shot external program that did not succeed.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ChildError {
    /// No executable file named `program` is in any directory of `PATH`.
    #[error("'{program}' is required but was not found on PATH.")]
    NotFound { program: &'static str },
    /// The executable `program` could not be started for the run the caller calls `name`.
    #[error("failed to run {}", program.display())]
    Spawn {
        name: &'static str,
        program: OsString,
        #[source]
        cause: io::Error,
    },
    /// The run the caller calls `name` exited unsuccessfully, or was terminated by a signal.
    #[error("{name} failed with {status}")]
    Status {
        name: &'static str,
        program: OsString,
        status: ExitStatus,
    },
}

/// Requires an executable file named `program` in some directory of `PATH`.
///
/// Checked before work that would otherwise fail halfway through, so a missing tool is reported
/// before anything changes.
pub(crate) fn ensure_command(program: &'static str) -> Result<(), ChildError> {
    let found = env::var_os("PATH").is_some_and(|path| is_on_path(&path, program));
    found.then_some(()).ok_or(ChildError::NotFound { program })
}

/// Reports whether a directory of the search path `path` holds an executable file `program`.
fn is_on_path(path: &OsStr, program: &str) -> bool {
    env::split_paths(path).any(|directory| {
        directory
            .join(program)
            .metadata()
            .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
    })
}

/// Runs `command`, which the user knows as `name`, to completion and requires it to exit
/// successfully.
///
/// `name` is the command as the user would type it, without arguments that vary (`uv sync`,
/// `docker build`, `oqtopus-cloud-infra start`); it may differ from the executable, as when
/// `oqtopus-cloud-infra` runs through `uv run`.
///
/// The command keeps the arguments, working directory, environment, and standard streams the
/// caller set; by default the child inherits this process's streams. The caller flushes its own
/// output first, so everything it wrote appears before the child's output.
pub(crate) fn run(name: &'static str, command: &mut Command) -> Result<(), ChildError> {
    let status = command.status().map_err(|cause| ChildError::Spawn {
        name,
        program: command.get_program().to_owned(),
        cause,
    })?;
    if status.success() {
        Ok(())
    } else {
        Err(ChildError::Status {
            name,
            program: command.get_program().to_owned(),
            status,
        })
    }
}

/// Serializes unit tests that spawn a child or hold a start lock.
///
/// A child forked by one test holds a copy of every descriptor open in the test binary until it
/// execs, so a start lock that another test has just released can still be held at that moment.
/// The CLI itself never forks while another thread holds a lock.
#[cfg(test)]
pub(crate) fn serial_test() -> std::sync::MutexGuard<'static, ()> {
    static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());
    SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use std::error::Error as _;
    use std::fs;
    use std::path::Path;

    use super::*;

    fn write_file(path: &Path, contents: &str, mode: u32) {
        fs::write(path, contents).expect("write fixture");
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("set fixture mode");
    }

    #[test]
    fn only_executable_files_on_the_search_path_are_found() {
        let first = tempfile::tempdir().expect("create PATH fixture");
        let second = tempfile::tempdir().expect("create PATH fixture");
        write_file(&first.path().join("plain"), "", 0o644);
        fs::create_dir(first.path().join("directory")).expect("create directory fixture");
        write_file(&second.path().join("tool"), "#!/bin/sh\n", 0o755);
        let path = env::join_paths([first.path(), second.path()]).expect("join PATH");

        assert!(is_on_path(&path, "tool"));
        assert!(!is_on_path(&path, "plain"));
        assert!(!is_on_path(&path, "directory"));
        assert!(!is_on_path(&path, "missing"));
        assert!(!is_on_path(OsStr::new(""), "tool"));
    }

    #[test]
    fn a_program_missing_from_path_is_not_found() {
        let error = ensure_command("oqtopus-test-program-that-does-not-exist")
            .expect_err("the program is not on PATH");

        assert!(matches!(
            error,
            ChildError::NotFound {
                program: "oqtopus-test-program-that-does-not-exist"
            }
        ));
        assert!(error.source().is_none());
    }

    #[test]
    fn not_found_keeps_the_existing_message() {
        let mut out = Vec::new();
        crate::text::write_error(
            &mut out,
            &crate::error::Error::from(ChildError::NotFound { program: "uv" }),
        )
        .expect("write to a vector");

        assert_eq!(out, b"Error: 'uv' is required but was not found on PATH.\n");
    }

    #[test]
    fn a_program_that_cannot_be_started_is_a_spawn_failure() {
        let _serial = serial_test();
        let directory = tempfile::tempdir().expect("create fixture directory");
        let program = directory.path().join("not-executable");
        write_file(&program, "#!/bin/sh\nexit 0\n", 0o644);

        let error =
            run("fake-tool", &mut Command::new(&program)).expect_err("a non-executable file fails");

        assert!(matches!(
            &error,
            ChildError::Spawn { name: "fake-tool", program: executable, .. }
                if *executable == program
        ));
        let cause = error.source().expect("cause is exposed through source()");
        assert_eq!(
            cause.downcast_ref::<io::Error>().map(io::Error::kind),
            Some(io::ErrorKind::PermissionDenied)
        );
    }

    #[test]
    fn an_unsuccessful_exit_is_a_status_failure() {
        let _serial = serial_test();
        let error = run("fake-infra", Command::new("sh").args(["-c", "exit 3"]))
            .expect_err("a non-zero exit fails");

        assert!(matches!(
            &error,
            ChildError::Status { name: "fake-infra", program, status }
                if program == "sh" && status.code() == Some(3)
        ));
        assert!(error.source().is_none());
    }

    #[test]
    fn the_command_runs_with_the_callers_arguments_directory_and_environment() {
        let _serial = serial_test();
        let directory = tempfile::tempdir().expect("create fixture directory");
        fs::create_dir(directory.path().join("here")).expect("create marker directory");
        let script = r#"test "$1" = expected && test -d here && test "$OQTOPUS_PROCESS_TEST" = 1"#;

        let result = run(
            "fake-tool",
            Command::new("sh")
                .args(["-c", script, "sh", "expected"])
                .current_dir(directory.path())
                .env("OQTOPUS_PROCESS_TEST", "1"),
        );

        assert!(result.is_ok());
    }
}
