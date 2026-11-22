//! Exercises the installer against local release fixtures.

use std::fs::{self, File, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use flate2::Compression;
use flate2::write::GzEncoder;

const V1: &str = "v1.1.0";
/// The newest v1 tag; `v1.9.0` sorts after it as text, so picking this one
/// proves the comparison is numeric.
const LATEST_V1: &str = "v1.10.0";
const V2: &str = "v2.0.0";
const V2_BETA: &str = "v2.0.0-beta.1";
const TARGET: &str = "x86_64-unknown-linux-musl";
const BIN_DIR: &str = "~/custom bin";
const TAGS: &[&str] = &[
    V1,
    "v1.9.0",
    LATEST_V1,
    V2_BETA,
    V2,
    "v2.0.0^{}",
    "v2.1.0-rc.1",
];

struct Fixture {
    root: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let tools = root.path().join("tools");
        fs::create_dir(&tools).unwrap();
        for (name, script) in [
            (
                "uname",
                r#"#!/bin/sh
case "$1" in
  -s) printf 'Linux\n' ;;
  -m) printf '%s\n' "${FAKE_UNAME_M:-x86_64}" ;;
  *) exit 2 ;;
esac
"#,
            ),
            (
                "curl",
                r#"#!/bin/sh
set -eu
[ "$1" = -fsSL ] && [ "$3" = -o ] && [ "$#" -eq 4 ] || exit 2
base=https://github.com/oqtopus-team/oqtopus-cli
case "$2" in
  "$base.git/info/refs?service=git-upload-pack") fixture=refs ;;
  "$base"/archive/refs/tags/*) fixture=archive/${2##*/} ;;
  "$base"/releases/download/*) fixture=releases/${2#"$base"/releases/download/} ;;
  *) printf 'Unexpected URL: %s\n' "$2" >&2; exit 2 ;;
esac
[ -f "$fixture" ] || { printf 'curl: (22) 404: %s\n' "$2" >&2; exit 22; }
cp "$fixture" "$4"
"#,
            ),
        ] {
            write_executable(&tools.join(name), script);
        }

        fs::write(root.path().join("refs"), refs(TAGS)).unwrap();
        fs::create_dir(root.path().join("archive")).unwrap();
        write_archive(
            &root.path().join(format!("archive/{V1}.tar.gz")),
            "oqtopus-cli-1.1.0/bin/oqtopus",
            "uninstalled",
        );
        for version in [V2_BETA, V2] {
            write_release(root.path(), version);
        }
        Self { root }
    }

    fn install(&self, args: &[&str]) -> Output {
        self.installer(args).output().unwrap()
    }

    fn installer(&self, args: &[&str]) -> Command {
        let root = self.root.path();
        let mut command = Command::new("sh");
        command
            .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/scripts/install.sh"))
            .args(["--bin-dir", BIN_DIR])
            .args(args)
            .current_dir(root)
            .env_clear()
            .env("HOME", root)
            .env("TMPDIR", root)
            .env("LC_ALL", "C")
            .env("PATH", format!("{}/tools:/usr/bin:/bin", root.display()));
        command
    }

    fn bin_dir(&self) -> PathBuf {
        self.root.path().join("custom bin")
    }

    fn binary(&self) -> PathBuf {
        self.bin_dir().join("oqtopus")
    }
}

fn write_executable(path: &Path, script: &str) {
    fs::write(path, script).unwrap();
    fs::set_permissions(path, Permissions::from_mode(0o755)).unwrap();
}

/// Builds a smart-HTTP ref advertisement listing `main` and the given tags.
fn refs(tags: &[&str]) -> Vec<u8> {
    let mut lines = vec![format!("{} refs/heads/main\0fixture\n", "a".repeat(40))];
    for (index, tag) in tags.iter().enumerate() {
        lines.push(format!("{:040x} refs/tags/{tag}\n", index + 1));
    }
    let mut refs = b"001e# service=git-upload-pack\n0000".to_vec();
    for line in lines {
        refs.extend_from_slice(format!("{:04x}{line}", line.len() + 4).as_bytes());
    }
    refs.extend_from_slice(b"0000");
    refs
}

/// Publishes `<version>`'s release archive for [`TARGET`] and its `SHA256SUMS`.
fn write_release(root: &Path, version: &str) {
    let dir = root.join("releases").join(version);
    fs::create_dir_all(&dir).unwrap();
    let package = format!("oqtopus-{version}-{TARGET}");
    let archive = dir.join(format!("{package}.tar.gz"));
    write_archive(&archive, &format!("{package}/oqtopus"), version);
    let checksum = Command::new("sh")
        .args([
            "-c",
            r#"if command -v sha256sum >/dev/null; then sha256sum "$1"; else shasum -a 256 "$1"; fi"#,
            "checksum",
        ])
        .arg(&archive)
        .env("PATH", "/usr/bin:/bin")
        .output()
        .unwrap();
    assert_success(&checksum);
    let digest = String::from_utf8(checksum.stdout).unwrap();
    let digest = digest.split_whitespace().next().unwrap();
    fs::write(
        dir.join("SHA256SUMS"),
        format!("{digest}  {package}.tar.gz\n"),
    )
    .unwrap();
}

fn write_archive(path: &Path, member: &str, version: &str) {
    let contents = format!(
        "#!/bin/sh\nCLI_VERSION={version}\ncase \"$1\" in\n  version) printf '%s\\n' \"$CLI_VERSION\" ;;\n  completion) printf 'completion for %s\\n' \"$2\" ;;\nesac\n"
    );
    let encoder = GzEncoder::new(File::create(path).unwrap(), Compression::default());
    let mut archive = tar::Builder::new(encoder);
    let mut header = tar::Header::new_ustar();
    header.set_mode(0o644);
    header.set_size(contents.len() as u64);
    archive
        .append_data(&mut header, member, contents.as_bytes())
        .unwrap();
    archive.into_inner().unwrap().finish().unwrap();
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn installs_the_latest_stable_tag_then_switches_versions() {
    let fixture = Fixture::new();
    // The default resolves to the newest stable tag, skipping prereleases, so
    // it takes the prebuilt-binary route; explicit tags roll back to the v1
    // script and forward to a v2 prerelease.
    for (args, version) in [
        (&[][..], V2),
        (&["--version", V1], V1),
        (&["--version", V2_BETA], V2_BETA),
    ] {
        assert_success(&fixture.install(args));
        let installed = Command::new(fixture.binary())
            .arg("version")
            .output()
            .unwrap();
        assert_success(&installed);
        assert_eq!(installed.stdout, format!("{version}\n").as_bytes());
    }
    let completion = fixture
        .root
        .path()
        .join(".config/fish/completions/oqtopus.fish");
    assert_eq!(
        fs::read_to_string(completion).unwrap(),
        "completion for fish\n"
    );
}

#[test]
fn checksum_mismatch_preserves_the_installed_executable() {
    let fixture = Fixture::new();
    assert_success(&fixture.install(&["--version", V1]));
    let binary = fixture.binary();
    let original = fs::read(&binary).unwrap();
    fs::write(
        fixture
            .root
            .path()
            .join(format!("releases/{V2}/SHA256SUMS")),
        format!("{:064}  oqtopus-{V2}-{TARGET}.tar.gz\n", 0),
    )
    .unwrap();

    let output = fixture.install(&["--version", V2]);
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("checksum mismatch"));
    assert_eq!(fs::read(binary).unwrap(), original);
}

#[test]
fn rejects_a_directory_at_the_executable_path() {
    let fixture = Fixture::new();
    let binary = fixture.binary();
    fs::create_dir_all(&binary).unwrap();
    for version in [V1, V2] {
        let output = fixture.install(&["--version", version]);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(output.stdout.is_empty(), "{output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("target executable path is a directory"),
            "{stderr}"
        );
        assert!(stderr.contains(binary.to_str().unwrap()), "{stderr}");
        assert_eq!(fs::read_dir(&binary).unwrap().count(), 0);
    }
}

#[test]
fn rejects_an_architecture_without_a_release_binary() {
    let fixture = Fixture::new();
    let output = fixture
        .installer(&["--version", V2])
        .env("FAKE_UNAME_M", "riscv64")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        stderr.lines().last(),
        Some("Error: no prebuilt binary is published for Linux riscv64."),
        "{stderr}"
    );
    assert!(!fixture.binary().exists());
}

#[test]
fn suggests_the_latest_v1_when_the_default_version_has_no_binary() {
    let fixture = Fixture::new();
    let output = fixture
        .installer(&[])
        .env("FAKE_UNAME_M", "armv7l")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        stderr.lines().last(),
        Some(
            "Error: no prebuilt binary is published for Linux armv7l. \
             Install the v1 shell-script CLI with --version v1.10.0."
        ),
        "{stderr}"
    );
    assert!(!fixture.binary().exists());
}

#[test]
fn a_signal_before_the_rename_preserves_the_installed_executable() {
    // The fake chmod runs on the staged executable just before it is renamed
    // over the target, and delivers the signal from there. Ctrl-C reaches the
    // whole process group; a plain kill reaches only the installer, whose PID
    // is the staging file's suffix, so the installer itself must stop.
    let signals = [
        ("Ctrl-C to the process group", "kill -INT 0", 130),
        ("SIGTERM to the installer", r#"kill -TERM "${2##*.}""#, 143),
    ];
    for version in [V1, V2] {
        for (case, kill, code) in signals {
            let fixture = Fixture::new();
            assert_success(&fixture.install(&["--version", V2_BETA]));
            let original = fs::read(fixture.binary()).unwrap();

            let interrupt = fixture.root.path().join("interrupt");
            fs::create_dir(&interrupt).unwrap();
            write_executable(
                &interrupt.join("chmod"),
                &format!("#!/bin/sh\n{kill}\nexec /bin/chmod \"$@\"\n"),
            );
            let output = fixture
                .installer(&["--version", version])
                .env(
                    "PATH",
                    format!(
                        "{}:{}/tools:/usr/bin:/bin",
                        interrupt.display(),
                        fixture.root.path().display()
                    ),
                )
                .process_group(0)
                .output()
                .unwrap();

            assert_eq!(
                output.status.code(),
                Some(code),
                "{version}, {case}: {output:?}"
            );
            assert!(output.stdout.is_empty(), "{version}, {case}: {output:?}");
            let entries: Vec<_> = fs::read_dir(fixture.bin_dir())
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect();
            assert_eq!(entries, ["oqtopus"], "{version}, {case}");
            assert_eq!(
                fs::read(fixture.binary()).unwrap(),
                original,
                "{version}, {case}"
            );
            assert!(
                !fs::read_dir(fixture.root.path()).unwrap().any(|entry| entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with("oqtopus-install.")),
                "{version}, {case}: temporary directory left behind"
            );
        }
    }
}
