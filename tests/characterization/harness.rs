use std::env;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// Gates the test-only HTTP fixture and clock-override hooks in `src/`, so they
/// stay inert outside this harness. The hooks are compiled only with the `test-hooks` feature.
const TEST_MODE: &str = "OQTOPUS_TEST_MODE";

/// How long a process a test waits on may run before the test gives up on it.
pub const PROCESS_TIMEOUT: Duration = Duration::from_secs(5);

const POLL_INTERVAL: Duration = Duration::from_millis(5);

pub const REMOTE_REFS_FIXTURE: &[u8] =
    b"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa refs/heads/main\n\
bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb refs/tags/v1.2.3\n\
cccccccccccccccccccccccccccccccccccccccc refs/tags/v1.10.0\n\
dddddddddddddddddddddddddddddddddddddddd refs/tags/v2.0.0\n\
eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee refs/tags/v2.0.0^{}\n\
ffffffffffffffffffffffffffffffffffffffff refs/tags/v2.0.0-rc.1\n";

/// Isolated filesystem and process environment shared by characterization tests.
///
/// Paths and locale-sensitive settings are controlled so snapshots describe CLI behavior rather
/// than properties of the developer machine running them.
pub struct TestContext {
    // Retaining the handle keeps the temporary tree alive for the lifetime of the context.
    _sandbox: tempfile::TempDir,
    root: PathBuf,
    work: PathBuf,
}

impl TestContext {
    pub fn new() -> Self {
        let sandbox = tempfile::tempdir().expect("create characterization sandbox");
        let root = fs::canonicalize(sandbox.path()).expect("resolve characterization sandbox");
        let work = root.join("work");

        for directory in [
            &work,
            &root.join("home"),
            &root.join("tmp"),
            &root.join("xdg-data"),
        ] {
            fs::create_dir_all(directory).expect("create characterization directory");
        }

        Self {
            _sandbox: sandbox,
            root,
            work,
        }
    }

    /// A context with a manager environment pinned to `v1.2.3` and that release installed.
    pub fn with_installed_manager() -> Self {
        let context = Self::new();
        context.create_environment(
            EnvironmentTemplate::Manager,
            &[("manager_version", "v1.2.3")],
        );
        context.create_installed_project("manager/releases/manager-v1.2.3");
        context
    }

    pub fn create_environment(&self, template: EnvironmentTemplate, bindings: &[(&str, &str)]) {
        let install_root = self
            .root
            .join("xdg-data/oqtopus")
            .join(template.name())
            .join("releases");
        fs::create_dir_all(&install_root).expect("create fixture install root");

        let mut metadata = format!(
            "template={}\ninstall_root={}\nenvironment_name=characterization\nenvironment_root={}\ncreated_at=2000-01-02T03:04:05Z\n",
            template.name(),
            install_root.display(),
            self.work.display(),
        );
        for (key, value) in bindings {
            metadata.push_str(&format!("{key}={value}\n"));
        }
        fs::write(self.work.join(".metadata"), metadata).expect("write fixture metadata");
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn work_dir(&self) -> &Path {
        &self.work
    }

    pub fn write_metadata(&self, contents: impl AsRef<[u8]>) {
        fs::write(self.work.join(".metadata"), contents).expect("write fixture metadata");
    }

    pub fn write_executable(&self, name: &str, contents: impl AsRef<[u8]>) {
        let bin = self.root.join("bin");
        fs::create_dir_all(&bin).expect("create fixture bin directory");
        let path = bin.join(name);
        fs::write(&path, contents).expect("write fixture executable");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755))
            .expect("make fixture executable runnable");
    }

    pub fn run_snapshot_subject<I, S>(&self, args: I) -> Output
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.run_rust(args)
    }

    /// Runs a command against a deterministic git smart-HTTP advertisement.
    ///
    /// Rust receives the fixture bytes through a test-only file hook, so this never depends on
    /// GitHub.
    pub fn run_snapshot_subject_with_remote_refs<I, S>(
        &self,
        args: I,
        refs: &[u8],
        fail_request: bool,
    ) -> Output
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let fixture = if fail_request {
            self.root.join("missing-remote-refs.fixture")
        } else {
            let fixture = self.root.join("remote-refs.fixture");
            fs::write(&fixture, refs).expect("write remote refs fixture");
            fixture
        };
        let mut command = self.rust_command(args);
        command.env("OQTOPUS_TEST_HTTP_RESPONSE_FILE", fixture);
        command.output().expect("Rust CLI should run")
    }

    pub fn run_snapshot_subject_with_template_archive<I, S>(
        &self,
        args: I,
        archive: Option<&[u8]>,
        expected_url: &str,
        created_at: &str,
    ) -> Output
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let fixture = self.root.join("template.tar.gz");
        if let Some(archive) = archive {
            fs::write(&fixture, archive).expect("write template archive fixture");
        }

        let mut command = self.rust_command(args);
        command
            .env("OQTOPUS_TEST_HTTP_RESPONSE_FILE", &fixture)
            .env("OQTOPUS_TEST_EXPECTED_HTTP_URL", expected_url)
            .env("OQTOPUS_TEST_CREATED_AT", created_at);
        command.output().expect("Rust CLI should run")
    }

    /// Runs a command with deterministic URL-to-response mappings.
    ///
    /// This supports operations such as `update` and branch installation that fetch refs first
    /// and an archive second. Rust reads the manifest through its test-only HTTP fixture hook.
    pub fn run_snapshot_subject_with_http_fixtures<I, S>(
        &self,
        args: I,
        fixtures: &[(&str, &[u8])],
    ) -> Output
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let manifest = self.root.join("http-fixtures.tsv");
        let mut mappings = String::new();
        for (index, (url, contents)) in fixtures.iter().enumerate() {
            let path = self.root.join(format!("http-fixture-{index}"));
            fs::write(&path, contents).expect("write HTTP fixture");
            mappings.push_str(url);
            mappings.push('\t');
            mappings.push_str(&path.to_string_lossy());
            mappings.push('\n');
        }
        fs::write(&manifest, mappings).expect("write HTTP fixture manifest");

        let mut command = self.rust_command(args);
        command.env("OQTOPUS_TEST_HTTP_FIXTURE_MANIFEST", manifest);
        command.output().expect("Rust CLI should run")
    }

    /// Installs a `uv` that echoes its arguments and creates the `.venv` the CLI looks for.
    ///
    /// Creating the directory is not cosmetic: the CLI treats it as the marker of a finished
    /// installation, so without it a second install would report the tree as incomplete.
    pub fn install_fake_uv(&self) {
        self.write_executable(
            "uv",
            b"#!/usr/bin/env bash\nset -eu\nprintf 'uv %s\\n' \"$*\"\nproject=\nwhile [[ $# -gt 0 ]]; do\n  if [[ $1 == --project ]]; then project=$2; shift 2; else shift; fi\ndone\n[[ -z $project ]] || mkdir -p \"$project/.venv\"\n",
        );
    }

    /// Creates an installed Python project under the shared install root and returns its path.
    ///
    /// It includes the `.venv` that install creates: services run with `uv run --no-sync` and
    /// refuse to start without it.
    pub fn create_installed_project(&self, relative: impl AsRef<Path>) -> PathBuf {
        let project = self.root.join("xdg-data/oqtopus").join(relative);
        fs::create_dir_all(project.join(".venv")).expect("create installed project fixture");
        project
    }

    pub fn install_fake_docker(&self) {
        self.write_executable(
            "docker",
            b"#!/usr/bin/env bash\nset -eu\nprintf 'docker %s\\n' \"$*\"\n",
        );
    }

    pub fn render_tree(&self, relative_root: impl AsRef<Path>) -> String {
        fn visit(root: &Path, directory: &Path, entries: &mut Vec<String>) {
            let mut children: Vec<_> = fs::read_dir(directory)
                .expect("read tree directory")
                .map(|entry| entry.expect("read tree entry"))
                .collect();
            children.sort_by_key(fs::DirEntry::file_name);
            for entry in children {
                let path = entry.path();
                let relative = path.strip_prefix(root).expect("tree entry below root");
                let kind = entry.file_type().expect("read tree entry type");
                if kind.is_dir() {
                    entries.push(format!("{}/", relative.display()));
                    visit(root, &path, entries);
                } else if kind.is_file() {
                    entries.push(relative.display().to_string());
                } else if kind.is_symlink() {
                    entries.push(format!("{} -> <SYMLINK>", relative.display()));
                }
            }
        }

        let root = self.work.join(relative_root);
        let mut entries = Vec::new();
        if root.is_dir() {
            visit(&root, &root, &mut entries);
        }
        if entries.is_empty() {
            "<EMPTY>\n".to_owned()
        } else {
            format!("{}\n", entries.join("\n"))
        }
    }

    pub fn normalize(&self, value: &str) -> String {
        // Canonicalize platform line endings and erase the random temporary-directory component.
        value
            .replace("\r\n", "\n")
            .replace(&self.root.display().to_string(), "<TEST_ROOT>")
    }

    pub fn render_output(&self, output: &Output) -> String {
        let stdout = self.normalize(&String::from_utf8_lossy(&output.stdout));
        let stderr = self.normalize(&String::from_utf8_lossy(&output.stderr));
        let exit_code = output
            .status
            .code()
            .map_or_else(|| "<SIGNAL>".to_owned(), |code| code.to_string());

        format!("exit: {exit_code}\n--- stdout ---\n{stdout}--- stderr ---\n{stderr}--- end ---\n")
    }

    fn run_rust<I, S>(&self, args: I) -> Output
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.rust_command(args)
            .output()
            .expect("Rust CLI should run")
    }

    pub(crate) fn rust_command<I, S>(&self, args: I) -> Command
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let mut command = Command::new(env!("CARGO_BIN_EXE_oqtopus"));
        command.args(args);
        self.configure(&mut command);
        // Enables the test-only hooks the fixture helpers rely on; see `TEST_MODE`. Set after
        // `configure`, which clears the environment.
        command.env(TEST_MODE, "1");
        command
    }

    fn configure(&self, command: &mut Command) {
        // Start from a deliberately small, deterministic environment. PATH is retained only so
        // fixture executables (fake `uv`, `docker`, ...) are found ahead of the real ones; all
        // filesystem-facing variables point into the sandbox.
        let fixture_path = env::join_paths(std::iter::once(self.root.join("bin")).chain(
            env::split_paths(&env::var_os("PATH").expect("PATH should be set")),
        ))
        .expect("construct fixture PATH");
        command
            .current_dir(&self.work)
            .env_clear()
            .env("PATH", fixture_path)
            .env("HOME", self.root.join("home"))
            .env("TMPDIR", self.root.join("tmp"))
            .env("XDG_DATA_HOME", self.root.join("xdg-data"))
            .env("LC_ALL", "C")
            .env("LANG", "C")
            .env("TZ", "UTC")
            .stdin(Stdio::null());
    }
}

/// A spawned process that is killed and reaped if the test ends before the process exits.
pub struct ChildGuard {
    child: Child,
    finished: bool,
}

impl ChildGuard {
    pub fn spawn(mut command: Command) -> Self {
        let child = command.spawn().expect("spawn child process");
        Self {
            child,
            finished: false,
        }
    }

    pub fn id(&self) -> u32 {
        self.child.id()
    }

    /// Returns whether the process has not exited yet, without waiting for it.
    pub fn is_running(&mut self) -> bool {
        let status = self.child.try_wait().expect("inspect child process");
        self.finished |= status.is_some();
        status.is_none()
    }

    /// Waits for the process to exit, failing the test if it is still running after `timeout`.
    pub fn wait_for_exit(&mut self, timeout: Duration) -> ExitStatus {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.child.try_wait().expect("wait for child process") {
                self.finished = true;
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "child process did not exit within {timeout:?}"
            );
            thread::sleep(POLL_INTERVAL);
        }
    }

    /// Waits as [`Self::wait_for_exit`] does, then reads the piped stdout and stderr.
    ///
    /// The pipes are read only after the exit, so the output must fit in the pipe buffers, and
    /// no process the child started may still hold them open.
    pub fn output_within(mut self, timeout: Duration) -> Output {
        let status = self.wait_for_exit(timeout);
        Output {
            status,
            stdout: read_pipe(self.child.stdout.take()),
            stderr: read_pipe(self.child.stderr.take()),
        }
    }

    pub fn signal(&self, signal: libc::c_int) {
        // SAFETY: `Child::id` is a positive PID belonging to this test's spawned process.
        let result = unsafe { libc::kill(self.child.id() as libc::pid_t, signal) };
        assert_eq!(result, 0, "failed to signal child process");
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// Reads a pipe to its end; a stream that was not piped reads as empty.
fn read_pipe(pipe: Option<impl Read>) -> Vec<u8> {
    let mut bytes = Vec::new();
    if let Some(mut pipe) = pipe {
        pipe.read_to_end(&mut bytes).expect("read child output");
    }
    bytes
}

/// One piece of a command's expected output, and the stream it is written to.
pub struct Written {
    stderr: bool,
    text: String,
}

/// Output expected on stdout; see [`assert_written`].
pub fn stdout(text: impl Into<String>) -> Written {
    Written {
        stderr: false,
        text: text.into(),
    }
}

/// Output expected on stderr; see [`assert_written`].
pub fn stderr(text: impl Into<String>) -> Written {
    Written {
        stderr: true,
        text: text.into(),
    }
}

/// Asserts that the command built by `command` exits with `code` and writes `expected`, both in
/// order and each piece to its own stream. `case` names the command in failure messages.
///
/// One run cannot show both, so the command runs twice and must behave the same each time:
///
/// - With stdout and stderr on one pipe, the output must be `expected` in order. This is what a
///   terminal, a `2>&1` redirection, or the Manager's streamed commands show. It cannot tell
///   which stream a piece was written to.
/// - With separate streams, stdout and stderr must each hold their own pieces. This is what the
///   Manager's captured commands read. It cannot tell the order between the streams.
pub fn assert_written(
    case: &str,
    mut command: impl FnMut() -> Command,
    code: i32,
    expected: &[Written],
) {
    let text = |stderr: Option<bool>| -> String {
        expected
            .iter()
            .filter(|written| stderr.is_none_or(|stderr| written.stderr == stderr))
            .map(|written| written.text.as_str())
            .collect()
    };

    let (merged_code, merged) = run_merged(command());
    assert_eq!(merged_code, Some(code), "{case}: exit status with one pipe");
    assert_eq!(merged, text(None), "{case}: order with one pipe");

    let output = command()
        .output()
        .expect("run command with separate streams");
    assert_eq!(
        output.status.code(),
        Some(code),
        "{case}: exit status with two pipes"
    );
    assert_eq!(
        String::from_utf8(output.stdout).expect("UTF-8 stdout"),
        text(Some(false)),
        "{case}: stdout"
    );
    assert_eq!(
        String::from_utf8(output.stderr).expect("UTF-8 stderr"),
        text(Some(true)),
        "{case}: stderr"
    );
}

/// Runs `command` with stdout and stderr on one pipe, and returns its exit code and everything
/// written to the pipe in the order it was written.
fn run_merged(mut command: Command) -> (Option<i32>, String) {
    let (mut reader, writer) = io::pipe().expect("create merged output pipe");
    let stderr = writer.try_clone().expect("share merged output pipe");
    let mut child = command
        .stdout(writer)
        .stderr(stderr)
        .spawn()
        .expect("run command with merged output");
    // The command holds the parent's write ends; close them so the read ends at the child's exit.
    drop(command);
    let mut output = String::new();
    reader
        .read_to_string(&mut output)
        .expect("read merged output");
    let status = child.wait().expect("wait for command with merged output");
    (status.code(), output)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EnvironmentTemplate {
    Backend,
    CloudLocal,
    Manager,
}

impl EnvironmentTemplate {
    fn name(self) -> &'static str {
        match self {
            Self::Backend => "backend",
            Self::CloudLocal => "cloud-local",
            Self::Manager => "manager",
        }
    }
}

#[test]
fn environment_fixtures_have_stable_metadata() {
    // Keep fixture construction under test because every command snapshot relies on its exact
    // metadata shape and normalization.
    for template in [
        EnvironmentTemplate::Backend,
        EnvironmentTemplate::CloudLocal,
        EnvironmentTemplate::Manager,
    ] {
        let context = TestContext::new();
        context.create_environment(template, &[("component_version", "v1.2.3")]);

        let metadata =
            fs::read_to_string(context.work.join(".metadata")).expect("read fixture metadata");
        let normalized = context.normalize(&metadata);
        let expected = format!(
            "template={}\ninstall_root=<TEST_ROOT>/xdg-data/oqtopus/{}/releases\nenvironment_name=characterization\nenvironment_root=<TEST_ROOT>/work\ncreated_at=2000-01-02T03:04:05Z\ncomponent_version=v1.2.3\n",
            template.name(),
            template.name(),
        );

        assert_eq!(normalized, expected);
    }
}
