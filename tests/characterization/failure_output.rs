//! Complete output of the service start and stop failures that the typed error migration rewrites.
//!
//! Each case pins the exit status and every byte of stdout and stderr, so a change to the error
//! types cannot alter the prefix, wording, stream, or trailing newline unnoticed.

use std::fs;
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use crate::harness::{ChildGuard, EnvironmentTemplate, PROCESS_TIMEOUT, TestContext};

/// A PID that no process can hold: it is above every platform's PID limit.
const UNUSED_PID: &str = "2147483647";

#[test]
fn manager_spawn_failure_reports_an_immediate_exit() {
    let context = TestContext::with_installed_manager();
    // `uv` passes the PATH check, but exec fails because its interpreter does not exist.
    context.write_executable("uv", b"#!/nonexistent/oqtopus-test-interpreter\n");

    // `execvp` treats ENOENT as "try the next PATH entry", so with the full PATH a real `uv`
    // installed on the machine would run instead. Only the fixture directory may be searched.
    let output = context
        .rust_command(["manager", "start"])
        .env("PATH", context.root().join("bin"))
        .output()
        .expect("Rust CLI should run");

    assert_failure(
        &output,
        "",
        "Error: failed to start 'manager'. The process exited immediately.\n",
    );
    assert!(!context.work_dir().join("pids/manager.pid").exists());
}

#[test]
fn manager_immediate_background_exit_uses_unquoted_wording() {
    let context = TestContext::with_installed_manager();
    let started = install_exiting_uv(&context);

    let output = run_exiting_uv(&context, ["manager", "start"], &started);

    assert_failure(
        &output,
        "",
        "Error: failed to start manager. The process exited immediately.\n",
    );
    // PID file cleanup and the retry after this failure are covered in `process_recovery`.
}

#[test]
fn backend_immediate_background_exit_quotes_the_service() {
    let context = TestContext::new();
    context.create_environment(
        EnvironmentTemplate::Backend,
        &[("engine_version", "v1.2.3")],
    );
    context.create_installed_project("backend/releases/engine-v1.2.3/core");
    let started = install_exiting_uv(&context);

    let output = run_exiting_uv(&context, ["backend", "start", "core"], &started);

    assert_failure(
        &output,
        "",
        "Error: failed to start 'core'. The process exited immediately.\n",
    );
    assert!(!context.work_dir().join("pids/core.pid").exists());
}

#[test]
fn backend_stop_timeout_reports_the_term_deadline() {
    assert_stop_timeout(
        EnvironmentTemplate::Backend,
        &["backend", "stop", "core"],
        "core",
        |_| {
            "Error: failed to stop 'core'. The process did not exit within 5 seconds after TERM was sent.\n"
                .to_owned()
        },
    );
}

#[test]
fn manager_stop_timeout_reports_the_term_deadline() {
    assert_stop_timeout(
        EnvironmentTemplate::Manager,
        &["manager", "stop"],
        "manager",
        |_| {
            "Error: failed to stop 'manager'. The process did not exit within 5 seconds after TERM was sent.\n"
                .to_owned()
        },
    );
}

#[test]
fn cloud_local_stop_timeout_names_the_pid() {
    assert_stop_timeout(
        EnvironmentTemplate::CloudLocal,
        &["cloud-local", "stop", "worker"],
        "worker",
        |pid| format!("Error: worker (PID {pid}) did not stop within 5 seconds.\n"),
    );
}

#[test]
fn concurrent_start_names_a_live_lock_owner() {
    let context = TestContext::with_installed_manager();
    let owner = std::process::id();
    let _guard = hold_start_guard(&context, Some(&format!("{owner}\n")));

    let output = run_within_deadline(&context, ["manager", "start"]);

    assert_failure(
        &output,
        "",
        &format!(
            "Error: cannot start 'manager'. Another start operation is already in progress (PID {owner}).\n"
        ),
    );
}

#[test]
fn concurrent_start_omits_an_unavailable_lock_owner() {
    let unused = format!("{UNUSED_PID}\n");
    for owner in [None, Some(unused.as_str())] {
        let context = TestContext::with_installed_manager();
        let _guard = hold_start_guard(&context, owner);

        let output = run_within_deadline(&context, ["manager", "start"]);

        assert_failure(
            &output,
            "",
            "Error: cannot start 'manager'. Another start operation is already in progress.\n",
        );
    }
}

/// Installs a `uv` that records that it ran, then exits with a failure status.
///
/// The record tells a process that started and exited apart from one that never started: both
/// produce the same report for a backend service.
fn install_exiting_uv(context: &TestContext) -> PathBuf {
    context.write_executable(
        "uv",
        b"#!/bin/sh\nset -eu\n: > \"$OQTOPUS_TEST_STARTED\"\nexit 7\n",
    );
    context.root().join("uv-started")
}

fn run_exiting_uv<const N: usize>(
    context: &TestContext,
    args: [&str; N],
    started: &Path,
) -> Output {
    let output = context
        .rust_command(args)
        .env("OQTOPUS_TEST_STARTED", started)
        .output()
        .expect("Rust CLI should run");
    assert!(started.is_file(), "the service process never started");
    output
}

/// Runs the CLI, failing the test instead of hanging if it has not exited by [`PROCESS_TIMEOUT`].
///
/// The caller may hold a lock the CLI wants; if the CLI waited for it, `Command::output` would
/// wait for the CLI forever.
fn run_within_deadline<const N: usize>(context: &TestContext, args: [&str; N]) -> Output {
    let mut command = context.rust_command(args);
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    ChildGuard::spawn(command).output_within(PROCESS_TIMEOUT)
}

/// Checks exit status 1 and every byte of both streams, which must be valid UTF-8.
fn assert_failure(output: &Output, stdout: &str, stderr: &str) {
    let text = |bytes: &[u8], stream: &str| {
        String::from_utf8(bytes.to_vec())
            .unwrap_or_else(|error| panic!("{stream} is not UTF-8: {error}"))
    };
    let actual_stderr = text(&output.stderr, "stderr");
    assert_eq!(output.status.code(), Some(1), "stderr: {actual_stderr}");
    assert_eq!(text(&output.stdout, "stdout"), stdout);
    assert_eq!(actual_stderr, stderr);
}

/// Stops `service` while its recorded process ignores TERM, and checks the timeout report.
fn assert_stop_timeout(
    template: EnvironmentTemplate,
    args: &[&str],
    service: &str,
    expected_stderr: impl FnOnce(u32) -> String,
) {
    let context = TestContext::new();
    context.create_environment(template, &[]);
    let service_process = spawn_term_ignoring_process();
    let pid = service_process.id();
    let pids = context.work_dir().join("pids");
    fs::create_dir_all(&pids).expect("create PID fixture");
    let pid_file = pids.join(format!("{service}.pid"));
    fs::write(&pid_file, format!("{pid}\n")).expect("write live PID");

    let output = context
        .rust_command(args)
        .output()
        .expect("Rust CLI should run");

    assert_failure(&output, "", &expected_stderr(pid));
    // The process is still running, so its PID file must still name it.
    assert_eq!(
        fs::read_to_string(&pid_file).expect("read PID file"),
        format!("{pid}\n")
    );
}

/// Holds the start guard of the manager, as another CLI in the middle of a start would.
///
/// `owner` is written where that CLI records its PID; `None` models the interval before it does.
fn hold_start_guard(context: &TestContext, owner: Option<&str>) -> fs::File {
    let pids = context.work_dir().join("pids");
    let lock = pids.join(".manager.start.lock");
    fs::create_dir_all(&lock).expect("create start lock directory");
    if let Some(owner) = owner {
        fs::write(lock.join("pid"), owner).expect("write start lock owner");
    }
    let guard = fs::File::create(pids.join(".manager.start.guard")).expect("create start guard");
    // SAFETY: `guard` owns a valid descriptor for the duration of the call.
    let locked = unsafe { libc::flock(guard.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    assert_eq!(locked, 0, "failed to lock the start guard");
    guard
}

/// Spawns a live process that survives TERM; the guard kills it when dropped.
fn spawn_term_ignoring_process() -> ChildGuard {
    let mut command = Command::new("sleep");
    command
        .arg("60")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // An ignored disposition survives exec, so `sleep` itself ignores TERM.
    // SAFETY: the callback only invokes the async-signal-safe `signal` function.
    unsafe {
        command.pre_exec(|| {
            libc::signal(libc::SIGTERM, libc::SIG_IGN);
            Ok(())
        });
    }
    ChildGuard::spawn(command)
}
