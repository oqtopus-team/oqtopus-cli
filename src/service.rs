//! Process state and lifecycle helpers shared by managed services.
//!
//! Starting is split in two. [`prepare_start`] takes the start lock and runs the checks every
//! domain shares; the domain then builds its command and hands it to [`PendingStart::spawn`].
//! Stopping is one call, [`stop_process`], which returns a [`StopOutcome`] or a [`StopError`].
//! They write only lines that read the same for every domain; where domains describe an event
//! differently, they return what happened and each domain words it.

use std::collections::HashMap;
use std::fs;
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::thread;
use std::time::Duration;

use crate::process::{ChildError, ensure_command};
use crate::progress::{ProgressError, Reporter};

/// Observed process state for one managed service.
pub(crate) struct ServiceStatus {
    pub(crate) name: &'static str,
    pub(crate) pid: Option<u32>,
}

/// Returns the live PID recorded in `path`, if the PID file names a reachable process.
///
/// Invalid, missing, stale, or otherwise unreachable PID files return `None`.
pub(crate) fn running_pid(path: &Path) -> Option<u32> {
    if !path.is_file() {
        return None;
    }
    let contents = fs::read_to_string(path).ok()?;
    // Command substitution in Bash removes trailing newlines before the numeric check.
    let candidate = contents.trim_end_matches('\n');
    if candidate.is_empty() || !candidate.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let pid = candidate.parse::<libc::pid_t>().ok()?;
    // PID 0 addresses the caller's entire process group rather than one process. A corrupted PID
    // file must never turn a service stop into a group-wide signal.
    if pid == 0 {
        return None;
    }

    // SAFETY: signal 0 does not deliver a signal; it only checks whether the PID is reachable.
    (unsafe { libc::kill(pid, 0) } == 0).then_some(pid as u32)
}

/// A directly executable managed-service command.
pub(crate) struct ServiceCommand {
    pub(crate) program: &'static str,
    pub(crate) args: Vec<String>,
    pub(crate) environment: Vec<(&'static str, &'static str)>,
    /// Whether the child receives the exports of the environment's `config/.env`.
    pub(crate) config_env: bool,
}

/// `uv` arguments shared by every command that runs code from an installed component.
///
/// Environments are synchronized only by install and update, so starting a service or running a
/// setup step never installs or changes packages.
const UV_RUN: [&str; 2] = ["run", "--no-sync"];

/// Ensures `project` has the virtual environment that install and update create.
///
/// `uv run --no-sync` does not fail when the environment is missing: it creates an empty `.venv`
/// and runs anyway, so the command would fail later on an import error. The empty environment
/// would also satisfy install's completeness check, which would then reuse the broken
/// installation instead of replacing it. Call this before any [`UV_RUN`] command for `project`.
pub(crate) fn ensure_project_environment(project: &Path) -> Result<(), ProjectEnvironmentError> {
    let environment = project.join(".venv");
    if environment.is_dir() {
        Ok(())
    } else {
        Err(ProjectEnvironmentError::NotFound { environment })
    }
}

/// Why a project cannot run under `uv run --no-sync`.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ProjectEnvironmentError {
    /// The project's `.venv` directory, at `environment`, does not exist.
    #[error(
        "Python environment not found: {}. Install the component again to recreate it.",
        .environment.display()
    )]
    NotFound { environment: PathBuf },
}

/// A one-shot `uv run --no-sync --project <project>` step run directly by the CLI.
pub(crate) fn uv_run_command(project: &Path) -> Command {
    let mut command = Command::new("uv");
    command
        .args(UV_RUN)
        .arg("--project")
        .arg(project)
        // Only silences uv's mismatch warning; uv uses the project environment regardless.
        .env_remove("VIRTUAL_ENV");
    command
}

impl ServiceCommand {
    /// `uv run --no-sync` with `args`.
    pub(crate) fn uv_run(args: Vec<String>) -> Self {
        let mut command: Vec<String> = UV_RUN.iter().map(|&arg| arg.into()).collect();
        command.extend(args);
        Self {
            program: "uv",
            args: command,
            environment: Vec::new(),
            config_env: false,
        }
    }

    pub(crate) fn with_config_env(mut self) -> Self {
        self.config_env = true;
        self
    }
}

/// Where a background service writes its standard output and error.
pub(crate) enum BackgroundOutput {
    Null,
    Log(PathBuf),
}

/// How a prepared service runs once it is spawned.
pub(crate) enum StartMode {
    /// The child inherits the standard streams and the caller waits for it to exit.
    Foreground,
    /// The child is detached from the standard streams and must survive its first 200 ms.
    Background(BackgroundOutput),
}

/// Starting a managed service failed.
///
/// Every variant reads the same for every domain except [`StartError::ExitedImmediately`], which
/// each domain words itself while keeping this error as the cause.
#[derive(Debug, thiserror::Error)]
pub(crate) enum StartError {
    /// The `pids` directory that holds the start lock could not be created.
    #[error("cannot create service PID directory: {cause}")]
    CreatePidDirectory {
        path: PathBuf,
        #[source]
        cause: io::Error,
    },
    /// The persistent start-guard file could not be opened or created.
    #[error("cannot open service start lock: {cause}")]
    OpenStartGuard {
        path: PathBuf,
        #[source]
        cause: io::Error,
    },
    /// Another caller holds the start lock; `owner` is its PID when that could be read.
    #[error(
        "cannot start '{service}'. Another start operation is already in progress{}.",
        owner_suffix(.owner)
    )]
    Busy {
        service: &'static str,
        owner: Option<u32>,
    },
    /// Locking the start guard failed for a reason other than another holder.
    #[error("cannot acquire service start lock: {cause}")]
    LockStartGuard {
        path: PathBuf,
        #[source]
        cause: io::Error,
    },
    /// The directory that names the lock owner could not be created.
    #[error("cannot start '{service}'. Could not acquire start lock: {}", .directory.display())]
    CreateLockDirectory {
        service: &'static str,
        directory: PathBuf,
        #[source]
        cause: io::Error,
    },
    /// The lock owner's PID could not be recorded.
    #[error("cannot write service start lock: {cause}")]
    WriteLockOwner {
        path: PathBuf,
        #[source]
        cause: io::Error,
    },
    /// A PID file left by a service that is no longer running could not be removed.
    #[error("failed to remove stale PID file: {cause}")]
    RemoveStalePidFile {
        path: PathBuf,
        #[source]
        cause: io::Error,
    },
    /// `uv`, which runs every managed service, is not on `PATH`.
    #[error("{cause}")]
    MissingUv {
        #[source]
        cause: ChildError,
    },
    /// The service log could not be opened for appending.
    #[error("failed to open service log {}: {cause}", .path.display())]
    OpenLog {
        path: PathBuf,
        #[source]
        cause: io::Error,
    },
    /// The service log descriptor could not be duplicated for standard error.
    #[error("failed to open service log: {cause}")]
    DuplicateLog {
        path: PathBuf,
        #[source]
        cause: io::Error,
    },
    /// The PID file the child publishes its PID into could not be created.
    #[error("failed to write PID file: {cause}")]
    CreatePidFile {
        path: PathBuf,
        #[source]
        cause: io::Error,
    },
    /// The child could not be started, or failed before `exec`, including PID publication.
    #[error("failed to start '{service}'. The process exited immediately.")]
    Spawn {
        service: &'static str,
        #[source]
        cause: ChildError,
    },
    /// A background service exited within its first 200 ms.
    #[error("failed to start '{service}'. The process exited immediately.")]
    ExitedImmediately {
        service: &'static str,
        status: ExitStatus,
    },
    /// Whether a background service had already exited could not be determined.
    #[error("failed to check '{service}': {cause}")]
    CheckExit {
        service: &'static str,
        #[source]
        cause: io::Error,
    },
    /// Waiting for a foreground service to exit failed.
    #[error("failed to wait for '{service}': {cause}")]
    Wait {
        service: &'static str,
        #[source]
        cause: io::Error,
    },
    /// Writing or flushing start progress failed.
    #[error("{cause}")]
    Progress {
        #[source]
        cause: ProgressError,
    },
}

/// ` (PID <owner>)` when the holder of a start lock is known, otherwise nothing.
fn owner_suffix(owner: &Option<u32>) -> String {
    owner.map(|pid| format!(" (PID {pid})")).unwrap_or_default()
}

/// Serializes startup using a kernel lock that is released even after SIGKILL.
///
/// The guard file is permanent: unlinking it would allow contenders to lock different inodes.
/// The directory and its PID only tell a contender which process holds the lock; they never
/// decide who gets it.
struct StartLock {
    directory: PathBuf,
    _guard: fs::File,
}

impl StartLock {
    fn acquire(root: &Path, service: &'static str) -> Result<Self, StartError> {
        let pids = root.join("pids");
        fs::create_dir_all(&pids).map_err(|cause| StartError::CreatePidDirectory {
            path: pids.clone(),
            cause,
        })?;
        let directory = pids.join(format!(".{service}.start.lock"));
        let guard_path = pids.join(format!(".{service}.start.guard"));
        let guard = open_guard(&guard_path).map_err(|cause| StartError::OpenStartGuard {
            path: guard_path.clone(),
            cause,
        })?;

        // SAFETY: guard owns a valid descriptor. LOCK_NB prevents waiting indefinitely.
        if unsafe { libc::flock(guard.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            let cause = io::Error::last_os_error();
            if cause.kind() == io::ErrorKind::WouldBlock {
                return Err(StartError::Busy {
                    service,
                    owner: running_pid(&directory.join("pid")),
                });
            }
            return Err(StartError::LockStartGuard {
                path: guard_path,
                cause,
            });
        }

        // The flock alone excludes other callers, so any directory already here was left by a
        // caller that died without cleanup, or by the Bash CLI. Its PID is stale even when it
        // names a live process: the number may have been reused.
        fs::create_dir_all(&directory).map_err(|cause| StartError::CreateLockDirectory {
            service,
            directory: directory.clone(),
            cause,
        })?;
        let owner = directory.join("pid");
        if let Err(cause) = fs::write(&owner, format!("{}\n", std::process::id())) {
            // Best-effort cleanup: the failed write is what gets reported.
            let _ = fs::remove_dir(&directory);
            return Err(StartError::WriteLockOwner { path: owner, cause });
        }
        Ok(Self {
            directory,
            _guard: guard,
        })
    }
}

/// Opens the persistent start-guard file for locking.
///
/// `flock` needs no write access, so an existing guard is opened read-only: the file outlives
/// every start, and one created by another user must not lock everyone else out permanently.
/// Creation still needs write access, and loses to a caller that created the file first.
fn open_guard(path: &Path) -> io::Result<fs::File> {
    match fs::File::open(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            match OpenOptions::new().create_new(true).write(true).open(path) {
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => fs::File::open(path),
                result => result,
            }
        }
        result => result,
    }
}

impl Drop for StartLock {
    fn drop(&mut self) {
        // Best-effort cleanup: the directory only names the owner, and the guard's flock is
        // released when its descriptor closes regardless.
        let _ = fs::remove_file(self.directory.join("pid"));
        let _ = fs::remove_dir(&self.directory);
    }
}

/// What [`prepare_start`] found under the start lock.
pub(crate) enum StartPreparation {
    /// The service already runs as `pid`; the start lock has been released.
    AlreadyRunning { pid: u32 },
    /// The service can be spawned; the start lock is held until the spawn finishes.
    Ready(PendingStart),
}

/// A service start that holds the start lock and has passed every shared check.
///
/// Dropping it without spawning releases the lock, so a domain that cannot build its command
/// simply returns its error.
pub(crate) struct PendingStart {
    root: PathBuf,
    service: &'static str,
    pid_file: PathBuf,
    lock: StartLock,
}

/// How a spawned service finished starting.
pub(crate) enum StartOutcome {
    /// A background service survived its immediate-exit check and keeps running.
    Running,
    /// A foreground service ran to completion.
    Exited { exit_code: i32 },
}

impl StartOutcome {
    /// The status the command exits with: the foreground service's own, otherwise success.
    pub(crate) fn exit_code(&self) -> i32 {
        match self {
            StartOutcome::Running => 0,
            StartOutcome::Exited { exit_code } => *exit_code,
        }
    }
}

/// Takes the start lock of `service` and runs the checks every domain shares, in a fixed order.
///
/// The order is: start lock, live PID, stale PID file removal, `uv` on `PATH`. A domain builds its
/// command only from [`StartPreparation::Ready`], so the first error reported never depends on
/// the domain. `service` is the name from the domain's inventory, never raw argv.
pub(crate) fn prepare_start(
    root: &Path,
    service: &'static str,
) -> Result<StartPreparation, StartError> {
    prepare_start_with(root, service, || ensure_command("uv"))
}

/// [`prepare_start`] with the `uv` lookup injected, so tests do not depend on the real `PATH`.
fn prepare_start_with(
    root: &Path,
    service: &'static str,
    require_uv: impl FnOnce() -> Result<(), ChildError>,
) -> Result<StartPreparation, StartError> {
    let lock = StartLock::acquire(root, service)?;
    let pid_file = root.join("pids").join(format!("{service}.pid"));
    if let Some(pid) = running_pid(&pid_file) {
        // The lock is released before the caller writes the "already running" line. This cannot
        // start the service twice: a contender that takes the lock meanwhile finds the same live
        // PID and skips as well, and one that finds the service gone starts it correctly.
        drop(lock);
        return Ok(StartPreparation::AlreadyRunning { pid });
    }
    if pid_file.is_file() {
        fs::remove_file(&pid_file).map_err(|cause| StartError::RemoveStalePidFile {
            path: pid_file.clone(),
            cause,
        })?;
    }
    require_uv().map_err(|cause| StartError::MissingUv { cause })?;
    Ok(StartPreparation::Ready(PendingStart {
        root: root.to_owned(),
        service,
        pid_file,
        lock,
    }))
}

impl PendingStart {
    /// Spawns `command` from the environment root and writes the "Started" progress line to `out`.
    ///
    /// A foreground child inherits stdout, so flush pending progress to preserve output order.
    /// If the flush fails, return before creating the PID file or spawning the child.
    /// The child publishes its own PID before `exec`. A background child never holds the standard
    /// streams, and its start lock is released after the progress line. Foreground startup releases
    /// the lock before the line and the wait.
    pub(crate) fn spawn<W: Write>(
        self,
        command: ServiceCommand,
        mode: StartMode,
        out: &mut W,
    ) -> Result<StartOutcome, StartError> {
        let Self {
            root,
            service,
            pid_file,
            lock,
        } = self;
        let program = command.program;
        let mut child_command = Command::new(program);
        child_command.args(&command.args).current_dir(&root);
        if command.config_env {
            child_command.envs(load_env_exports(&root.join("config/.env")));
        }
        // Removed after `.env` is applied: services must run in the project environment `uv`
        // selects, even when `.env` names another one.
        child_command.env_remove("VIRTUAL_ENV");
        for (key, value) in command.environment {
            child_command.env(key, value);
        }

        let foreground = match mode {
            StartMode::Foreground => {
                child_command
                    .stdin(Stdio::inherit())
                    .stdout(Stdio::inherit())
                    .stderr(Stdio::inherit());
                true
            }
            StartMode::Background(output) => {
                child_command.stdin(Stdio::null());
                match output {
                    BackgroundOutput::Null => {
                        child_command.stdout(Stdio::null()).stderr(Stdio::null());
                    }
                    BackgroundOutput::Log(path) => {
                        let log = OpenOptions::new()
                            .create(true)
                            .append(true)
                            .open(&path)
                            .map_err(|cause| StartError::OpenLog {
                                path: path.clone(),
                                cause,
                            })?;
                        let stderr = log
                            .try_clone()
                            .map_err(|cause| StartError::DuplicateLog { path, cause })?;
                        child_command
                            .stdout(Stdio::from(log))
                            .stderr(Stdio::from(stderr));
                    }
                }
                // Match the legacy subshell's `trap '' HUP` before it execs the service.
                // SAFETY: this callback only invokes the async-signal-safe `signal` function.
                unsafe {
                    child_command.pre_exec(|| {
                        libc::signal(libc::SIGHUP, libc::SIG_IGN);
                        Ok(())
                    });
                }
                false
            }
        };

        let mut progress = Reporter::new(out);
        progress
            .flush()
            .map_err(|cause| StartError::Progress { cause })?;
        let pid_record =
            fs::File::create(&pid_file).map_err(|cause| StartError::CreatePidFile {
                path: pid_file.clone(),
                cause,
            })?;
        let pid_descriptor = pid_record.as_raw_fd();
        // Publish the child's PID before executing the service. If this CLI is killed after fork,
        // the child still records its PID, and its inherited guard descriptor excludes other
        // starts until exec. Rust opens these descriptors with close-on-exec, so the running
        // service never retains the startup lock. There is no parent-only spawn-to-PID-write
        // recovery gap.
        // SAFETY: the callback only uses stack data and async-signal-safe getpid/write calls.
        // pid_record remains open through spawn; no allocation or Rust locks occur in the child.
        unsafe {
            child_command.pre_exec(move || publish_pid(pid_descriptor));
        }
        let spawned = child_command.spawn();
        drop(pid_record);
        let mut child = spawned.map_err(|cause| {
            // Best-effort cleanup: the spawn failure is what gets reported.
            let _ = fs::remove_file(&pid_file);
            StartError::Spawn {
                service,
                cause: ChildError::Spawn {
                    name: service,
                    program: program.into(),
                    cause,
                },
            }
        })?;
        let pid = child.id();

        if foreground {
            drop(lock);
            progress
                .line(format_args!("Started {service} in foreground (PID {pid})"))
                .map_err(|cause| StartError::Progress { cause })?;
            let status = child
                .wait()
                .map_err(|cause| StartError::Wait { service, cause })?;
            remove_matching_pid_file(&pid_file, pid);
            return Ok(StartOutcome::Exited {
                exit_code: exit_code(status),
            });
        }

        thread::sleep(Duration::from_millis(200));
        let exited = child
            .try_wait()
            .map_err(|cause| StartError::CheckExit { service, cause })?;
        if let Some(status) = exited {
            // Best-effort cleanup: the immediate exit is what gets reported.
            let _ = fs::remove_file(&pid_file);
            return Err(StartError::ExitedImmediately { service, status });
        }
        progress
            .line(format_args!("Started {service} (PID {pid})"))
            .map_err(|cause| StartError::Progress { cause })?;
        drop(lock);
        Ok(StartOutcome::Running)
    }
}

/// Writes a decimal PID without allocation; called between fork and exec.
fn publish_pid(descriptor: RawFd) -> io::Result<()> {
    let mut buffer = [0_u8; 12];
    let mut start = buffer.len() - 1;
    buffer[start] = b'\n';
    // SAFETY: getpid has no preconditions and is async-signal-safe.
    let mut pid = unsafe { libc::getpid() } as u32;
    loop {
        start -= 1;
        buffer[start] = b'0' + (pid % 10) as u8;
        pid /= 10;
        if pid == 0 {
            break;
        }
    }
    while start < buffer.len() {
        // SAFETY: the descriptor is open and the buffer remains valid for the given length.
        let written = unsafe {
            libc::write(
                descriptor,
                buffer[start..].as_ptr().cast(),
                buffer.len() - start,
            )
        };
        if written < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if written == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        start += written as usize;
    }
    Ok(())
}

// Foreground cleanup may have removed the PID file before the stop caller observes exit.
fn remove_pid_file(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

/// How many times [`stop_process`] checks, one interval apart, whether a service exited after TERM.
const STOP_POLLS: u32 = 5;
/// The interval between the exit checks of [`stop_process`].
const STOP_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// What [`stop_process`] found or did; each domain words it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum StopOutcome {
    /// No live process was recorded; a stale PID file, if any, was removed.
    NotRunning,
    /// The recorded process exited after TERM and its PID file was removed.
    Stopped { pid: u32 },
}

/// Stopping a managed service failed.
///
/// [`StopError::Signal`] and [`StopError::Timeout`] are worded by each domain, which keeps this
/// error as the cause; the other variants read the same for every domain.
#[derive(Debug, thiserror::Error)]
pub(crate) enum StopError {
    /// A PID file that names no live process could not be removed.
    #[error("failed to remove stale PID file: {cause}")]
    RemoveStalePidFile {
        path: PathBuf,
        #[source]
        cause: io::Error,
    },
    /// TERM could not be sent to the recorded process.
    #[error("failed to send TERM to PID {pid}")]
    Signal {
        service: &'static str,
        pid: u32,
        #[source]
        cause: io::Error,
    },
    /// The process was still running when the stop timeout elapsed after TERM.
    #[error("PID {pid} did not exit within {} seconds", .timeout.as_secs())]
    Timeout {
        service: &'static str,
        pid: u32,
        timeout: Duration,
    },
    /// The PID file of a process that exited after TERM could not be removed.
    #[error("failed to remove PID file: {cause}")]
    RemovePidFile {
        path: PathBuf,
        #[source]
        cause: io::Error,
    },
}

/// Stops the process recorded for `service`: sends TERM and waits up to five seconds for it to
/// exit.
///
/// Writes nothing; the caller words the outcome and the failures that read differently per domain.
pub(crate) fn stop_process(root: &Path, service: &'static str) -> Result<StopOutcome, StopError> {
    stop_process_polling(root, service, STOP_POLL_INTERVAL)
}

fn stop_process_polling(
    root: &Path,
    service: &'static str,
    interval: Duration,
) -> Result<StopOutcome, StopError> {
    let pid_file = root.join("pids").join(format!("{service}.pid"));
    let Some(pid) = running_pid(&pid_file) else {
        if pid_file.is_file() {
            remove_pid_file(&pid_file).map_err(|cause| StopError::RemoveStalePidFile {
                path: pid_file.clone(),
                cause,
            })?;
        }
        return Ok(StopOutcome::NotRunning);
    };

    send_term(service, pid)?;
    for _ in 0..STOP_POLLS {
        thread::sleep(interval);
        if running_pid(&pid_file).is_none() {
            remove_pid_file(&pid_file).map_err(|cause| StopError::RemovePidFile {
                path: pid_file.clone(),
                cause,
            })?;
            return Ok(StopOutcome::Stopped { pid });
        }
    }
    Err(StopError::Timeout {
        service,
        pid,
        timeout: interval * STOP_POLLS,
    })
}

fn send_term(service: &'static str, pid: u32) -> Result<(), StopError> {
    // SAFETY: kill has no memory-safety preconditions. Callers pass a positive PID read from a PID
    // file, never 0 or a negative value, so the signal cannot address a process group.
    if unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) } == 0 {
        return Ok(());
    }
    Err(StopError::Signal {
        service,
        pid,
        cause: io::Error::last_os_error(),
    })
}

pub(crate) fn load_env_exports(path: &Path) -> HashMap<String, String> {
    let Ok(contents) = fs::read_to_string(path) else {
        return HashMap::new();
    };
    contents
        .lines()
        .filter_map(parse_env_line)
        .collect::<HashMap<_, _>>()
}

fn parse_env_line(line: &str) -> Option<(String, String)> {
    let line = line.strip_suffix('\r').unwrap_or(line);
    if line.trim().is_empty() || line.trim_start().starts_with('#') {
        return None;
    }
    let (key, raw_value) = line.split_once('=')?;
    let valid_key = !key.is_empty()
        && key.bytes().enumerate().all(|(index, byte)| {
            byte == b'_' || byte.is_ascii_alphabetic() || (index > 0 && byte.is_ascii_digit())
        });
    if !valid_key {
        return None;
    }
    let quoted = raw_value
        .strip_prefix('"')
        .and_then(|rest| rest.split_once('"').map(|(value, _)| value))
        .or_else(|| {
            raw_value
                .strip_prefix('\'')
                .and_then(|rest| rest.split_once('\'').map(|(value, _)| value))
        });
    let value = if let Some(value) = quoted {
        value
    } else {
        let comment = raw_value
            .as_bytes()
            .windows(2)
            .position(|pair| pair[0].is_ascii_whitespace() && pair[1] == b'#')
            .unwrap_or(raw_value.len());
        raw_value[..comment].trim_end_matches(|character: char| character.is_ascii_whitespace())
    };
    Some((key.to_owned(), value.to_owned()))
}

fn remove_matching_pid_file(path: &Path, pid: u32) {
    if running_pid_text(path).is_some_and(|recorded| recorded == pid) {
        let _ = fs::remove_file(path);
    }
}

fn running_pid_text(path: &Path) -> Option<u32> {
    fs::read_to_string(path)
        .ok()?
        .trim_end_matches('\n')
        .parse()
        .ok()
}

fn exit_code(status: std::process::ExitStatus) -> i32 {
    status
        .code()
        .or_else(|| status.signal().map(|signal| 128 + signal))
        .unwrap_or(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error;
    use crate::text::Report;
    use std::error::Error as _;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn pid_cleanup_tolerates_absence_but_preserves_other_errors() {
        let root = tempfile::tempdir().unwrap();
        let pid = root.path().join("service.pid");
        super::remove_pid_file(&pid).unwrap();
        fs::write(&pid, "123").unwrap();
        super::remove_pid_file(&pid).unwrap();
        super::remove_pid_file(&pid).unwrap();
        fs::create_dir(&pid).unwrap();
        assert!(super::remove_pid_file(&pid).is_err());
    }

    #[test]
    fn missing_owner_pid_does_not_allow_stealing_a_live_start_lock() {
        let _serial = crate::process::serial_test();
        let directory = tempfile::tempdir().expect("create lock fixture");
        let first = StartLock::acquire(directory.path(), "manager").expect("acquire start lock");
        // Model the interval before owner PID publication, or an interrupted diagnostic write.
        fs::remove_file(first.directory.join("pid")).expect("remove diagnostic PID");

        let contender = StartLock::acquire(directory.path(), "manager");
        assert!(matches!(
            contender,
            Err(StartError::Busy {
                service: "manager",
                owner: None
            })
        ));

        drop(first);
        let retry = StartLock::acquire(directory.path(), "manager");
        assert!(retry.is_ok(), "normal release must permit another startup");
    }

    #[test]
    fn a_guard_file_without_write_permission_still_locks() {
        let _serial = crate::process::serial_test();
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            // Permission bits do not restrict root, so this case cannot be modeled here.
            return;
        }
        let directory = tempfile::tempdir().expect("create lock fixture");
        let pids = directory.path().join("pids");
        fs::create_dir_all(&pids).expect("create PID directory");
        let guard = pids.join(".manager.start.guard");
        fs::write(&guard, b"").expect("create guard fixture");
        // Model a guard left by another user: readable, but not writable by this caller.
        fs::set_permissions(&guard, fs::Permissions::from_mode(0o444))
            .expect("drop guard write permission");

        let lock = StartLock::acquire(directory.path(), "manager");
        assert!(
            lock.is_ok(),
            "a read-only guard must not lock out startup: {:?}",
            lock.err()
        );
        let contender = StartLock::acquire(directory.path(), "manager");
        assert!(matches!(contender, Err(StartError::Busy { .. })));
    }

    #[test]
    fn environment_exports_match_the_legacy_reader() {
        let directory = tempfile::tempdir().expect("create environment fixture");
        let path = directory.path().join(".env");
        fs::write(
            &path,
            "# ignored\nEMPTY=\nDOUBLE=\"quoted value\" ignored\nSINGLE='single value' ignored\nSEPARATORS=a=b=c\nCOMMENT=4194304  # 4MB\nNO_SPACE=value#kept\n   INDENTED=no\n1INVALID=no\nCRLF=accepted\r\nUNCLOSED=\"kept\n",
        )
        .expect("write environment fixture");

        let exports = load_env_exports(&path);
        assert_eq!(exports.get("EMPTY").map(String::as_str), Some(""));
        assert_eq!(
            exports.get("DOUBLE").map(String::as_str),
            Some("quoted value")
        );
        assert_eq!(
            exports.get("SINGLE").map(String::as_str),
            Some("single value")
        );
        assert_eq!(exports.get("SEPARATORS").map(String::as_str), Some("a=b=c"));
        assert_eq!(exports.get("COMMENT").map(String::as_str), Some("4194304"));
        assert_eq!(
            exports.get("NO_SPACE").map(String::as_str),
            Some("value#kept")
        );
        assert_eq!(exports.get("CRLF").map(String::as_str), Some("accepted"));
        assert_eq!(exports.get("UNCLOSED").map(String::as_str), Some("\"kept"));
        assert!(!exports.contains_key("INDENTED"));
        assert!(!exports.contains_key("1INVALID"));
    }

    #[test]
    fn pid_zero_is_never_treated_as_a_service_process() {
        let directory = tempfile::tempdir().expect("create PID fixture");
        let path = directory.path().join("service.pid");
        fs::write(&path, "0\n").expect("write PID fixture");

        assert_eq!(running_pid(&path), None);
    }

    const SERVICE: &str = "core";

    fn uv_found() -> Result<(), ChildError> {
        Ok(())
    }

    fn uv_missing() -> Result<(), ChildError> {
        Err(ChildError::NotFound { program: "uv" })
    }

    fn pid_file(root: &Path) -> PathBuf {
        root.join("pids").join(format!("{SERVICE}.pid"))
    }

    fn write_pid(root: &Path, contents: &str) {
        fs::create_dir_all(root.join("pids")).expect("create PID directory");
        fs::write(pid_file(root), contents).expect("write PID fixture");
    }

    fn ready(root: &Path) -> PendingStart {
        match prepare_start_with(root, SERVICE, uv_found) {
            Ok(StartPreparation::Ready(pending)) => pending,
            Ok(StartPreparation::AlreadyRunning { pid }) => panic!("already running as {pid}"),
            Err(error) => panic!("preparation failed: {error}"),
        }
    }

    fn shell(script: &str) -> ServiceCommand {
        ServiceCommand {
            program: "sh",
            args: vec!["-c".into(), script.into()],
            environment: Vec::new(),
            config_env: false,
        }
    }

    fn lock_is_free(root: &Path) -> bool {
        StartLock::acquire(root, SERVICE).is_ok()
    }

    /// A sink whose written bytes become visible only when flushed.
    #[derive(Default)]
    struct BufferedSink {
        pending: Vec<u8>,
        visible: Vec<u8>,
    }

    impl Write for BufferedSink {
        fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
            self.pending.extend_from_slice(buffer);
            Ok(buffer.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            self.visible.append(&mut self.pending);
            Ok(())
        }
    }

    /// A sink that accepts flushes but rejects every write.
    struct RejectingSink;

    impl Write for RejectingSink {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::ErrorKind::BrokenPipe.into())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// Rejects a flush before the first write. If startup skips that flush, the progress line
    /// after spawning can still be written and startup will wait for the foreground child.
    #[derive(Default)]
    struct RejectingInitialFlush {
        wrote_progress: bool,
    }

    impl Write for RejectingInitialFlush {
        fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
            self.wrote_progress = true;
            Ok(buffer.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            if self.wrote_progress {
                Ok(())
            } else {
                Err(io::ErrorKind::BrokenPipe.into())
            }
        }
    }

    #[test]
    fn a_busy_lock_names_its_live_owner_with_todays_text() {
        let _serial = crate::process::serial_test();
        let directory = tempfile::tempdir().expect("create lock fixture");
        let _held = StartLock::acquire(directory.path(), SERVICE).expect("acquire start lock");

        let result = prepare_start_with(directory.path(), SERVICE, uv_found);

        let owner = std::process::id();
        let Err(error) = result else {
            panic!("a held lock must refuse the start");
        };
        assert!(matches!(
            error,
            StartError::Busy { service: SERVICE, owner: Some(pid) } if pid == owner
        ));
        assert!(error.source().is_none());
        assert_eq!(
            Report(&error::Error::Start(error)).to_string(),
            format!(
                "cannot start 'core'. Another start operation is already in progress (PID {owner})."
            )
        );
    }

    #[test]
    fn a_live_service_is_already_running_and_its_lock_is_released() {
        let _serial = crate::process::serial_test();
        let directory = tempfile::tempdir().expect("create PID fixture");
        let pid = std::process::id();
        write_pid(directory.path(), &format!("{pid}\n"));

        // `uv` is missing, but an already running service is reported before `uv` is checked.
        let result = prepare_start_with(directory.path(), SERVICE, uv_missing);

        assert!(matches!(
            result,
            Ok(StartPreparation::AlreadyRunning { pid: found }) if found == pid
        ));
        assert!(lock_is_free(directory.path()));
        assert!(pid_file(directory.path()).is_file());
    }

    #[test]
    fn a_stale_pid_file_is_removed_before_uv_is_checked() {
        let _serial = crate::process::serial_test();
        let directory = tempfile::tempdir().expect("create PID fixture");
        // Above any kernel's pid_max, so it never names a live process.
        write_pid(directory.path(), "999999999\n");

        let result = prepare_start_with(directory.path(), SERVICE, uv_missing);

        let Err(error) = result else {
            panic!("a missing uv must refuse the start");
        };
        assert!(matches!(
            error,
            StartError::MissingUv {
                cause: ChildError::NotFound { program: "uv" }
            }
        ));
        let cause = error.source().expect("cause is exposed through source()");
        assert!(matches!(
            cause.downcast_ref::<ChildError>(),
            Some(ChildError::NotFound { program: "uv" })
        ));
        assert_eq!(
            error.to_string(),
            "'uv' is required but was not found on PATH."
        );
        assert!(!pid_file(directory.path()).exists());
        assert!(lock_is_free(directory.path()));
    }

    #[test]
    fn a_ready_start_holds_the_lock_until_it_is_dropped() {
        let _serial = crate::process::serial_test();
        let directory = tempfile::tempdir().expect("create PID fixture");

        let pending = ready(directory.path());

        assert!(matches!(
            StartLock::acquire(directory.path(), SERVICE),
            Err(StartError::Busy { .. })
        ));
        drop(pending);
        assert!(lock_is_free(directory.path()));
        assert!(
            directory
                .path()
                .join(format!("pids/.{SERVICE}.start.guard"))
                .is_file(),
            "the guard file is never deleted"
        );
    }

    #[test]
    fn a_stale_pid_file_that_cannot_be_removed_is_reported() {
        let _serial = crate::process::serial_test();
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            // Permission bits do not restrict root, so this case cannot be modeled here.
            return;
        }
        let directory = tempfile::tempdir().expect("create PID fixture");
        write_pid(directory.path(), "not a PID\n");
        // Create the lock files first, then forbid removing entries from `pids`.
        drop(StartLock::acquire(directory.path(), SERVICE).expect("acquire start lock"));
        fs::create_dir(directory.path().join(format!("pids/.{SERVICE}.start.lock")))
            .expect("create lock directory");
        let pids = directory.path().join("pids");
        fs::set_permissions(&pids, fs::Permissions::from_mode(0o555)).expect("lock PID directory");

        let result = prepare_start_with(directory.path(), SERVICE, uv_found);

        fs::set_permissions(&pids, fs::Permissions::from_mode(0o755)).expect("unlock directory");
        let Err(error) = result else {
            panic!("an unremovable stale PID file must refuse the start");
        };
        assert!(
            matches!(&error, StartError::RemoveStalePidFile { path, .. } if *path == pid_file(directory.path()))
        );
        assert_eq!(
            error
                .source()
                .and_then(|cause| cause.downcast_ref::<io::Error>())
                .map(io::Error::kind),
            Some(io::ErrorKind::PermissionDenied)
        );
    }

    #[test]
    fn an_immediate_exit_is_reported_after_flushing_and_cleans_up() {
        let _serial = crate::process::serial_test();
        let directory = tempfile::tempdir().expect("create PID fixture");
        let pending = ready(directory.path());
        let mut out = BufferedSink::default();
        out.write_all(b"pending progress").expect("buffer progress");

        let result = pending.spawn(
            shell("exit 3"),
            StartMode::Background(BackgroundOutput::Null),
            &mut out,
        );

        let Err(error) = result else {
            panic!("an immediate exit must fail the start");
        };
        assert!(matches!(
            &error,
            StartError::ExitedImmediately { service: SERVICE, status } if status.code() == Some(3)
        ));
        assert_eq!(
            error.to_string(),
            "failed to start 'core'. The process exited immediately."
        );
        // Flushed before the child could inherit the streams; nothing is written after it.
        assert_eq!(out.visible, b"pending progress");
        assert!(out.pending.is_empty());
        assert!(!pid_file(directory.path()).exists());
        assert!(lock_is_free(directory.path()));
    }

    #[test]
    fn a_program_that_cannot_be_spawned_keeps_its_cause() {
        let _serial = crate::process::serial_test();
        let directory = tempfile::tempdir().expect("create PID fixture");
        let pending = ready(directory.path());
        let command = ServiceCommand {
            program: "oqtopus-test-program-that-does-not-exist",
            args: Vec::new(),
            environment: Vec::new(),
            config_env: false,
        };

        let result = pending.spawn(command, StartMode::Foreground, &mut Vec::new());

        let Err(error) = result else {
            panic!("a missing program must fail the start");
        };
        assert!(matches!(
            &error,
            StartError::Spawn {
                service: SERVICE,
                cause: ChildError::Spawn { program, .. },
            } if program == "oqtopus-test-program-that-does-not-exist"
        ));
        let child = error.source().expect("cause is exposed through source()");
        assert_eq!(
            child
                .source()
                .and_then(|cause| cause.downcast_ref::<io::Error>())
                .map(io::Error::kind),
            Some(io::ErrorKind::NotFound)
        );
        assert!(!pid_file(directory.path()).exists());
        assert!(lock_is_free(directory.path()));
    }

    #[test]
    fn a_foreground_service_publishes_its_pid_and_returns_its_status() {
        let _serial = crate::process::serial_test();
        let directory = tempfile::tempdir().expect("create PID fixture");
        let pending = ready(directory.path());
        let mut out = Vec::new();

        let outcome = pending
            .spawn(
                shell("cat pids/core.pid > published; exit 7"),
                StartMode::Foreground,
                &mut out,
            )
            .expect("a foreground service runs to completion");

        assert!(matches!(outcome, StartOutcome::Exited { exit_code: 7 }));
        assert_eq!(outcome.exit_code(), 7);
        let published =
            fs::read_to_string(directory.path().join("published")).expect("read published PID");
        assert_eq!(
            String::from_utf8(out).expect("UTF-8 progress"),
            format!(
                "Started core in foreground (PID {})\n",
                published.trim_end()
            )
        );
        assert!(!pid_file(directory.path()).exists());
    }

    #[test]
    fn a_failed_progress_flush_prevents_pid_creation_and_spawn() {
        let _serial = crate::process::serial_test();
        let directory = tempfile::tempdir().expect("create PID fixture");
        let root = directory.path();
        let pending = ready(root);

        let result = pending.spawn(
            shell(": > child-started"),
            StartMode::Foreground,
            &mut RejectingInitialFlush::default(),
        );

        assert!(!pid_file(root).exists());
        assert!(!root.join("child-started").exists());
        assert!(lock_is_free(root));
        let Err(error) = result else {
            panic!("progress flush must stop startup");
        };
        assert!(matches!(error, StartError::Progress { .. }));
        let cause = io::Error::from(io::ErrorKind::BrokenPipe);
        assert_eq!(
            error.to_string(),
            format!("failed to write progress: {cause}")
        );
    }

    #[test]
    fn a_progress_failure_keeps_its_cause() {
        let _serial = crate::process::serial_test();
        let directory = tempfile::tempdir().expect("create PID fixture");
        let pending = ready(directory.path());

        let result = pending.spawn(shell("exit 0"), StartMode::Foreground, &mut RejectingSink);

        let Err(error) = result else {
            panic!("a rejected progress line must fail the start");
        };
        assert!(matches!(error, StartError::Progress { .. }));
        let cause = error.source().expect("cause is exposed through source()");
        assert!(cause.downcast_ref::<ProgressError>().is_some());
    }

    #[test]
    fn an_unopenable_log_fails_before_anything_is_spawned() {
        let _serial = crate::process::serial_test();
        let directory = tempfile::tempdir().expect("create PID fixture");
        let pending = ready(directory.path());
        let log = directory.path().join("missing/service.log");

        let result = pending.spawn(
            shell("exit 0"),
            StartMode::Background(BackgroundOutput::Log(log.clone())),
            &mut Vec::new(),
        );

        assert!(matches!(&result, Err(StartError::OpenLog { path, .. }) if *path == log));
        assert!(!pid_file(directory.path()).exists());
        assert!(lock_is_free(directory.path()));
    }

    #[test]
    fn stop_polling_allows_five_seconds_for_exit() {
        assert_eq!(
            STOP_POLL_INTERVAL * STOP_POLLS,
            Duration::from_secs(5),
            "the CLI reports a five-second stop timeout"
        );
    }

    /// The exit-check interval of the stop tests: short, but long enough for a TERM-ed child to
    /// be reaped before the stop gives up.
    const TEST_POLL: Duration = Duration::from_millis(100);

    fn stop(root: &Path) -> Result<StopOutcome, StopError> {
        stop_process_polling(root, SERVICE, TEST_POLL)
    }

    fn running_as_root() -> bool {
        // SAFETY: geteuid has no preconditions.
        unsafe { libc::geteuid() == 0 }
    }

    /// A child that is reaped as soon as it exits, as a detached service would be by `init`.
    ///
    /// Without a reaper the exited child would stay a zombie, which signal 0 still reaches.
    fn reaped_child(script: &str) -> (u32, thread::JoinHandle<()>) {
        let mut child = Command::new("sh")
            .args(["-c", script])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn stop fixture");
        let pid = child.id();
        // The script prints a line once it is ready to receive TERM.
        let mut ready = String::new();
        io::BufRead::read_line(
            &mut io::BufReader::new(child.stdout.take().expect("piped stdout")),
            &mut ready,
        )
        .expect("read readiness line");
        assert_eq!(ready, "ready\n");
        let reaper = thread::spawn(move || {
            child.wait().expect("reap stop fixture");
        });
        (pid, reaper)
    }

    #[test]
    fn a_service_without_a_pid_file_is_not_running() {
        let directory = tempfile::tempdir().expect("create PID fixture");

        assert_eq!(stop(directory.path()).ok(), Some(StopOutcome::NotRunning));
        assert!(!directory.path().join("pids").exists());
    }

    #[test]
    fn a_stale_or_zero_pid_file_is_removed_without_a_signal() {
        for contents in ["stale\n", "0\n", ""] {
            let directory = tempfile::tempdir().expect("create PID fixture");
            write_pid(directory.path(), contents);

            assert_eq!(stop(directory.path()).ok(), Some(StopOutcome::NotRunning));
            assert!(!pid_file(directory.path()).exists(), "{contents:?}");
        }
    }

    #[test]
    fn a_stale_pid_file_that_cannot_be_removed_fails_the_stop() {
        if running_as_root() {
            // Permission bits do not restrict root, so this case cannot be modeled here.
            return;
        }
        let directory = tempfile::tempdir().expect("create PID fixture");
        write_pid(directory.path(), "stale\n");
        let pids = directory.path().join("pids");
        fs::set_permissions(&pids, fs::Permissions::from_mode(0o555))
            .expect("make PID directory read-only");

        let result = stop(directory.path());

        fs::set_permissions(&pids, fs::Permissions::from_mode(0o755))
            .expect("restore PID directory");
        let Err(error) = result else {
            panic!("an unremovable stale PID file must fail the stop");
        };
        assert!(
            matches!(&error, StopError::RemoveStalePidFile { path, .. } if *path == pid_file(directory.path()))
        );
        assert_eq!(
            error
                .source()
                .and_then(|cause| cause.downcast_ref::<io::Error>())
                .map(io::Error::kind),
            Some(io::ErrorKind::PermissionDenied)
        );
    }

    #[test]
    fn a_running_service_is_stopped_and_its_pid_file_removed() {
        let _serial = crate::process::serial_test();
        let directory = tempfile::tempdir().expect("create PID fixture");
        let (pid, reaper) = reaped_child("echo ready; exec sleep 30");
        write_pid(directory.path(), &format!("{pid}\n"));

        let outcome = stop(directory.path());

        reaper.join().expect("the TERM-ed child exits");
        assert_eq!(outcome.ok(), Some(StopOutcome::Stopped { pid }));
        assert!(!pid_file(directory.path()).exists());
    }

    #[test]
    fn a_service_that_ignores_term_times_out_and_keeps_its_pid_file() {
        let _serial = crate::process::serial_test();
        let directory = tempfile::tempdir().expect("create PID fixture");
        // An ignored signal stays ignored across exec.
        let (pid, reaper) = reaped_child("trap '' TERM; echo ready; exec sleep 30");
        write_pid(directory.path(), &format!("{pid}\n"));

        let result = stop(directory.path());

        // SAFETY: `pid` is the live child spawned above, which the reaper has not yet waited for.
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
        reaper.join().expect("the killed child exits");
        let Err(error) = result else {
            panic!("a service that ignores TERM must time out");
        };
        assert!(matches!(
            error,
            StopError::Timeout { service: SERVICE, pid: timed_out, timeout }
                if timed_out == pid && timeout == TEST_POLL * STOP_POLLS
        ));
        assert!(error.source().is_none());
        assert!(pid_file(directory.path()).exists());
    }

    #[test]
    fn a_pid_file_that_cannot_be_removed_after_the_exit_fails_the_stop() {
        if running_as_root() {
            // Permission bits do not restrict root, so this case cannot be modeled here.
            return;
        }
        let _serial = crate::process::serial_test();
        let directory = tempfile::tempdir().expect("create PID fixture");
        let (pid, reaper) = reaped_child("echo ready; exec sleep 30");
        write_pid(directory.path(), &format!("{pid}\n"));
        let pids = directory.path().join("pids");
        fs::set_permissions(&pids, fs::Permissions::from_mode(0o555))
            .expect("make PID directory read-only");

        let result = stop(directory.path());

        fs::set_permissions(&pids, fs::Permissions::from_mode(0o755))
            .expect("restore PID directory");
        reaper.join().expect("the TERM-ed child exits");
        let Err(error) = result else {
            panic!("an unremovable PID file must fail the stop");
        };
        assert!(
            matches!(&error, StopError::RemovePidFile { path, .. } if *path == pid_file(directory.path()))
        );
        assert_eq!(
            error
                .source()
                .and_then(|cause| cause.downcast_ref::<io::Error>())
                .map(io::Error::kind),
            Some(io::ErrorKind::PermissionDenied)
        );
    }

    #[test]
    fn a_signal_that_cannot_be_sent_keeps_the_os_error() {
        // No system assigns PIDs this large, so the signal reaches no process.
        let pid = libc::pid_t::MAX as u32;

        let Err(error) = send_term(SERVICE, pid) else {
            panic!("a signal to a nonexistent PID must fail");
        };

        assert!(matches!(
            error,
            StopError::Signal { service: SERVICE, pid: signaled, .. } if signaled == pid
        ));
        assert_eq!(
            error
                .source()
                .and_then(|cause| cause.downcast_ref::<io::Error>())
                .and_then(io::Error::raw_os_error),
            Some(libc::ESRCH)
        );
    }

    #[test]
    fn a_project_without_venv_names_the_missing_environment() {
        let project = tempfile::tempdir().expect("create project fixture");

        let error = ensure_project_environment(project.path()).expect_err("no .venv exists");

        let expected = project.path().join(".venv");
        assert!(matches!(
            &error,
            ProjectEnvironmentError::NotFound { environment } if *environment == expected
        ));
        assert!(error.source().is_none());
        assert_eq!(
            error.to_string(),
            format!(
                "Python environment not found: {}. Install the component again to recreate it.",
                expected.display()
            )
        );

        fs::create_dir(&expected).expect("create .venv");
        assert!(ensure_project_environment(project.path()).is_ok());
    }
}
