//! Component installation, removal, update, and backend runtime builds.
//!
//! Every operation reports failure as an [`OperationError`] that names the component, version,
//! branch, URL, or path involved and keeps the lower-level error as its cause.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::archive::{ExtractError, extract_github_archive};
use crate::environment::Environment;
use crate::metadata::{UpdateMetadataError, set_metadata_value, unset_metadata_value};
use crate::process::{self, ChildError, ensure_command};
use crate::progress::{ProgressError, Reporter};
use crate::remote::{
    FetchError, ListTagsError, ResolveBranchError, fetch_remote_tags, fetch_url, remote_refs_url,
    resolve_branch_commit,
};
use crate::versions::latest_stable;

/// A failure to install, remove, update, or build a component.
#[derive(Debug, thiserror::Error)]
pub(crate) enum OperationError {
    /// No component of the domain has this name.
    #[error("unknown component: {name}")]
    UnknownComponent { name: String },
    /// The version was `branch:` without a branch name.
    #[error("invalid branch version format: branch: (expected branch:<branch>)")]
    EmptyBranch { component: &'static str },
    /// A program the operation runs is not on `PATH`.
    #[error(transparent)]
    RequireCommand(ChildError),
    /// Progress could not be written.
    #[error(transparent)]
    Progress(ProgressError),
    /// The tags of the component's repository could not be listed.
    #[error("failed to query GitHub tags API: {url}")]
    ListTags {
        repository: &'static str,
        url: String,
        #[source]
        cause: Box<ListTagsError>,
    },
    /// The repository has tags, but none is a stable release.
    #[error("could not resolve a latest stable version from GitHub tags for {repository}.")]
    NoStableRelease { repository: &'static str },
    /// The shared install root could not be created.
    #[error("failed to create install root: {cause}")]
    CreateInstallRoot {
        path: PathBuf,
        #[source]
        cause: io::Error,
    },
    /// A release directory left by an interrupted install could not be removed.
    #[error("failed to remove incomplete installation {}: {cause}", path.display())]
    RemoveIncomplete {
        path: PathBuf,
        #[source]
        cause: io::Error,
    },
    /// The release archive could not be downloaded.
    #[error("failed to download {component} {version} from {url}.")]
    DownloadRelease {
        component: &'static str,
        version: String,
        url: String,
        #[source]
        cause: Box<FetchError>,
    },
    /// The downloaded release archive could not be extracted.
    #[error("failed to extract {component} {version}.")]
    ExtractRelease {
        component: &'static str,
        version: String,
        path: PathBuf,
        #[source]
        cause: Box<ExtractError>,
    },
    /// The previous checkout of a branch could not be removed.
    #[error("failed to remove existing branch installation {}: {cause}", path.display())]
    RemoveBranch {
        path: PathBuf,
        #[source]
        cause: io::Error,
    },
    /// The branch could not be resolved to a commit.
    #[error("failed to resolve branch '{branch}' for {component}.")]
    ResolveBranch {
        component: &'static str,
        branch: String,
        #[source]
        cause: Box<ResolveBranchError>,
    },
    /// The archive of the branch commit could not be downloaded.
    #[error("failed to download {component} from branch '{branch}'.")]
    DownloadBranch {
        component: &'static str,
        branch: String,
        url: String,
        #[source]
        cause: Box<FetchError>,
    },
    /// The downloaded archive of the branch commit could not be extracted.
    #[error("failed to download {component} from branch '{branch}'.")]
    ExtractBranch {
        component: &'static str,
        branch: String,
        path: PathBuf,
        #[source]
        cause: Box<ExtractError>,
    },
    /// One project of the engine has no `pyproject.toml`.
    #[error("engine {version} is missing {project}/pyproject.toml.")]
    MissingEngineProject {
        version: String,
        project: &'static str,
        path: PathBuf,
    },
    /// The cloud component has no `pyproject.toml`.
    #[error("cloud {version} is missing pyproject.toml.")]
    MissingCloudProject { version: String, path: PathBuf },
    /// `uv sync` did not synchronize one project of the engine.
    #[error("failed to synchronize engine {version} project '{project}' with uv.")]
    SyncEngineProject {
        version: String,
        project: &'static str,
        #[source]
        cause: SyncError,
    },
    /// `uv sync` did not synchronize a single-project component.
    #[error("failed to synchronize {component} {version} with uv.")]
    Sync {
        component: &'static str,
        version: String,
        #[source]
        cause: SyncError,
    },
    /// The installed version could not be bound in `.metadata`.
    #[error("failed to update .metadata: {cause}")]
    SetBinding {
        key: &'static str,
        version: String,
        #[source]
        cause: UpdateMetadataError,
    },
    /// The binding of a removed branch checkout could not be removed from `.metadata`.
    #[error("failed to update .metadata: {cause}")]
    UnsetBinding {
        key: &'static str,
        #[source]
        cause: UpdateMetadataError,
    },
    /// The branch checkout to remove does not exist.
    #[error("branch install not found: {}", path.display())]
    BranchNotFound { path: PathBuf },
    /// The release to remove does not exist in the install root.
    #[error("installed release not found: {}", path.display())]
    ReleaseNotFound { path: PathBuf },
    /// The installed component could not be removed.
    #[error("failed to remove {}: {cause}", path.display())]
    Remove {
        path: PathBuf,
        #[source]
        cause: io::Error,
    },
    /// The engine has no `sse_runtime/Dockerfile`.
    #[error("sse_runtime Dockerfile not found: {}", path.display())]
    DockerfileNotFound { path: PathBuf },
    /// `config/.env` could not be read; reported as a missing image setting.
    #[error("SSE_CONTAINER_IMAGE is missing from config/.env.")]
    ReadConfig {
        path: PathBuf,
        #[source]
        cause: io::Error,
    },
    /// `config/.env` does not set `SSE_CONTAINER_IMAGE`.
    #[error("SSE_CONTAINER_IMAGE is missing from config/.env.")]
    MissingImage { path: PathBuf },
    /// `docker build` did not build the sse_runtime image.
    #[error("failed to build sse_runtime Docker image.")]
    BuildImage {
        image: String,
        #[source]
        cause: ChildError,
    },
}

const ENGINE_PROJECTS: [&str; 4] = ["core", "combiner", "estimator", "mitigator"];

#[derive(Clone, Copy)]
pub(crate) enum OperationKind {
    BackendInstall,
    BackendBuild,
    BackendUninstall,
    BackendUpdate,
    CloudLocalInstall,
    CloudLocalUninstall,
    CloudLocalUpdate,
    ManagerInstall,
    ManagerUninstall,
    ManagerUpdate,
}

pub(crate) struct OperationOutcome {
    pub(crate) usage: Option<OperationKind>,
    exit_code: i32,
}

impl OperationOutcome {
    pub(crate) fn exit_code(&self) -> i32 {
        self.exit_code
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum ComponentKind {
    Engine,
    BackendPython,
    CloudPython,
    Static,
    Manager,
}

#[derive(Clone, Copy)]
pub(crate) struct Component {
    pub(crate) name: &'static str,
    pub(crate) repository: &'static str,
    pub(crate) binding_key: &'static str,
    pub(crate) kind: ComponentKind,
}

/// Installs an explicitly requested version, which may name a branch instead of a release.
///
/// The `update` commands deliberately call [`install_release`] directly rather than going through
/// here: update means "move to the latest release", so it never accepts or preserves a branch.
pub(crate) fn install_version<W: Write>(
    environment: &Environment,
    component: Component,
    version: Option<&str>,
    skip_sse_build: bool,
    reporter: &mut Reporter<'_, W>,
) -> Result<(), OperationError> {
    let version = version.filter(|version| !version.is_empty());
    if let Some(branch) = version.and_then(|version| version.strip_prefix("branch:")) {
        if branch.is_empty() {
            return Err(OperationError::EmptyBranch {
                component: component.name,
            });
        }
        install_branch(environment, component, branch, skip_sse_build, reporter)
    } else {
        install_release(environment, component, version, skip_sse_build, reporter)
    }
}

pub(crate) fn install_release<W: Write>(
    environment: &Environment,
    component: Component,
    requested_version: Option<&str>,
    skip_sse_build: bool,
    reporter: &mut Reporter<'_, W>,
) -> Result<(), OperationError> {
    ensure_command("uv").map_err(OperationError::RequireCommand)?;
    let version = match requested_version.filter(|version| !version.is_empty()) {
        Some(version) => version.to_owned(),
        None => resolve_latest(component.repository)?,
    };
    fs::create_dir_all(&environment.install_root).map_err(|cause| {
        OperationError::CreateInstallRoot {
            path: environment.install_root.clone(),
            cause,
        }
    })?;
    let target = environment
        .install_root
        .join(format!("{}-{version}", component.name));

    if component_complete(component.kind, &target) {
        reporter
            .line(format!(
                "{} {version} is already installed; reusing {}",
                component.name,
                target.display()
            ))
            .map_err(OperationError::Progress)?;
    } else {
        if path_exists(&target) {
            reporter
                .line(format!(
                    "Removing incomplete installation: {}",
                    target.display()
                ))
                .map_err(OperationError::Progress)?;
            remove_path(&target).map_err(|cause| OperationError::RemoveIncomplete {
                path: target.clone(),
                cause,
            })?;
        }
        reporter
            .line(format!("Installing {} {version}", component.name))
            .map_err(OperationError::Progress)?;
        let archive = download_release(component, &version)?;
        extract_release(component, &version, &archive, &target)?;
        sync_component(component, &version, &target, reporter)?;
    }
    finish_install(
        environment,
        component,
        &version,
        &target,
        skip_sse_build,
        format!("Skipping sse_runtime Docker image build for engine {version}."),
        reporter,
    )
}

fn install_branch<W: Write>(
    environment: &Environment,
    component: Component,
    branch: &str,
    skip_sse_build: bool,
    reporter: &mut Reporter<'_, W>,
) -> Result<(), OperationError> {
    ensure_command("uv").map_err(OperationError::RequireCommand)?;
    let target = environment.root.join(component.name);
    if path_exists(&target) {
        reporter
            .line(format!(
                "Removing existing branch installation: {}",
                target.display()
            ))
            .map_err(OperationError::Progress)?;
        remove_path(&target).map_err(|cause| OperationError::RemoveBranch {
            path: target.clone(),
            cause,
        })?;
    }
    reporter
        .line(format!(
            "Downloading {} from branch '{branch}'",
            component.name
        ))
        .map_err(OperationError::Progress)?;
    let sha = resolve_branch_commit(component.repository, branch).map_err(|cause| {
        OperationError::ResolveBranch {
            component: component.name,
            branch: branch.to_owned(),
            cause: Box::new(cause),
        }
    })?;
    let archive = download_branch(component, branch, &sha)?;
    extract_branch(component, branch, &archive, &target)?;
    let version = format!("branch:{branch}");
    sync_component(component, &version, &target, reporter)?;
    finish_install(
        environment,
        component,
        &version,
        &target,
        skip_sse_build,
        format!("Skipping sse_runtime Docker image build for engine branch '{branch}'."),
        reporter,
    )
}

fn finish_install<W: Write>(
    environment: &Environment,
    component: Component,
    version: &str,
    target: &Path,
    skip_sse_build: bool,
    skip_build_message: String,
    reporter: &mut Reporter<'_, W>,
) -> Result<(), OperationError> {
    if component.kind == ComponentKind::Engine {
        if skip_sse_build {
            reporter
                .line(skip_build_message)
                .map_err(OperationError::Progress)?;
        } else {
            build_sse_runtime(environment, target, reporter)?;
        }
    }
    set_metadata_value(
        &environment.root.join(".metadata"),
        component.binding_key,
        version,
    )
    .map_err(|cause| OperationError::SetBinding {
        key: component.binding_key,
        version: version.to_owned(),
        cause,
    })?;
    reporter
        .line(format!("Bound {}={version}", component.binding_key))
        .map_err(OperationError::Progress)
}

/// Removes one installed component, and for a branch checkout its metadata binding as well.
///
/// The asymmetry is deliberate and matches the legacy CLI. Releases live in a shared install root
/// and several environments may be bound to the same one, so removing a release here says nothing
/// about what this environment should point at. A branch checkout belongs to this environment
/// alone, so removing it leaves the binding naming a directory that no longer exists.
pub(crate) fn uninstall<W: Write>(
    environment: &Environment,
    component: Component,
    version: &str,
    reporter: &mut Reporter<'_, W>,
) -> Result<(), OperationError> {
    let branch = version.starts_with("branch:");
    let target = if branch {
        environment.root.join(component.name)
    } else {
        environment
            .install_root
            .join(format!("{}-{version}", component.name))
    };
    if !target.is_dir() {
        return Err(if branch {
            OperationError::BranchNotFound { path: target }
        } else {
            OperationError::ReleaseNotFound { path: target }
        });
    }
    remove_path(&target).map_err(|cause| OperationError::Remove {
        path: target.clone(),
        cause,
    })?;
    if branch {
        unset_metadata_value(&environment.root.join(".metadata"), component.binding_key).map_err(
            |cause| OperationError::UnsetBinding {
                key: component.binding_key,
                cause,
            },
        )?;
    }
    reporter
        .line(format!("Removed {}", target.display()))
        .map_err(OperationError::Progress)
}

fn resolve_latest(repository: &'static str) -> Result<String, OperationError> {
    let tags = fetch_remote_tags(repository).map_err(|cause| OperationError::ListTags {
        repository,
        url: remote_refs_url(repository),
        cause: Box::new(cause),
    })?;
    latest_stable(&tags).ok_or(OperationError::NoStableRelease { repository })
}

fn download_release(component: Component, version: &str) -> Result<Vec<u8>, OperationError> {
    let url = format!(
        "https://github.com/{}/archive/refs/tags/{version}.tar.gz",
        component.repository
    );
    fetch_url(&url).map_err(|cause| OperationError::DownloadRelease {
        component: component.name,
        version: version.to_owned(),
        url,
        cause: Box::new(cause),
    })
}

fn extract_release(
    component: Component,
    version: &str,
    archive: &[u8],
    target: &Path,
) -> Result<(), OperationError> {
    extract_github_archive(archive, target).map_err(|cause| OperationError::ExtractRelease {
        component: component.name,
        version: version.to_owned(),
        path: target.to_owned(),
        cause: Box::new(cause),
    })
}

/// Downloads the source archive of commit `sha`, resolved from `branch`.
fn download_branch(
    component: Component,
    branch: &str,
    sha: &str,
) -> Result<Vec<u8>, OperationError> {
    let url = format!(
        "https://github.com/{}/archive/{sha}.tar.gz",
        component.repository
    );
    fetch_url(&url).map_err(|cause| OperationError::DownloadBranch {
        component: component.name,
        branch: branch.to_owned(),
        url,
        cause: Box::new(cause),
    })
}

fn extract_branch(
    component: Component,
    branch: &str,
    archive: &[u8],
    target: &Path,
) -> Result<(), OperationError> {
    extract_github_archive(archive, target).map_err(|cause| OperationError::ExtractBranch {
        component: component.name,
        branch: branch.to_owned(),
        path: target.to_owned(),
        cause: Box::new(cause),
    })
}

fn sync_component<W: Write>(
    component: Component,
    version: &str,
    target: &Path,
    reporter: &mut Reporter<'_, W>,
) -> Result<(), OperationError> {
    match component.kind {
        ComponentKind::Engine => {
            for project in ENGINE_PROJECTS {
                let project_dir = target.join(project);
                let pyproject = project_dir.join("pyproject.toml");
                if !pyproject.is_file() {
                    return Err(OperationError::MissingEngineProject {
                        version: version.to_owned(),
                        project,
                        path: pyproject,
                    });
                }
                run_uv(&project_dir, reporter).map_err(|cause| {
                    OperationError::SyncEngineProject {
                        version: version.to_owned(),
                        project,
                        cause,
                    }
                })?;
            }
        }
        ComponentKind::CloudPython => {
            let pyproject = target.join("pyproject.toml");
            if !pyproject.is_file() {
                return Err(OperationError::MissingCloudProject {
                    version: version.to_owned(),
                    path: pyproject,
                });
            }
            run_uv(target, reporter).map_err(|cause| sync_error(component, version, cause))?;
        }
        ComponentKind::BackendPython | ComponentKind::Manager => {
            run_uv(target, reporter).map_err(|cause| sync_error(component, version, cause))?;
        }
        ComponentKind::Static => {}
    }
    Ok(())
}

fn sync_error(component: Component, version: &str, cause: SyncError) -> OperationError {
    OperationError::Sync {
        component: component.name,
        version: version.to_owned(),
        cause,
    }
}

/// Why `uv sync` did not synchronize a project.
#[derive(Debug, thiserror::Error)]
pub(crate) enum SyncError {
    #[error("failed to flush progress before running uv")]
    Progress {
        #[source]
        cause: ProgressError,
    },
    #[error("failed to run uv sync")]
    Uv {
        #[source]
        cause: ChildError,
    },
}

/// Flushes progress, then runs `uv sync` for one project with the inherited standard streams.
fn run_uv<W: Write>(target: &Path, reporter: &mut Reporter<'_, W>) -> Result<(), SyncError> {
    reporter
        .flush()
        .map_err(|cause| SyncError::Progress { cause })?;
    process::run(
        "uv sync",
        Command::new("uv")
            .args(["sync", "--frozen", "--no-dev", "--project"])
            .arg(target),
    )
    .map_err(|cause| SyncError::Uv { cause })
}

pub(crate) fn build_sse_runtime<W: Write>(
    environment: &Environment,
    engine: &Path,
    reporter: &mut Reporter<'_, W>,
) -> Result<(), OperationError> {
    ensure_command("docker").map_err(OperationError::RequireCommand)?;
    let runtime = engine.join("sse_runtime");
    let dockerfile = runtime.join("Dockerfile");
    if !dockerfile.is_file() {
        return Err(OperationError::DockerfileNotFound { path: dockerfile });
    }
    let config = environment.root.join("config/.env");
    let image = load_config_value(&config, "SSE_CONTAINER_IMAGE")
        .map_err(|cause| OperationError::ReadConfig {
            path: config.clone(),
            cause,
        })?
        .ok_or(OperationError::MissingImage { path: config })?;
    // Match `id -u` and `id -g` without adding an external command dependency.
    // SAFETY: both calls take no arguments, always succeed, and return a plain integer.
    let uid = unsafe { libc::getuid() };
    // SAFETY: as above.
    let gid = unsafe { libc::getgid() };
    reporter
        .line(format!("Building sse_runtime Docker image as {image}"))
        .map_err(OperationError::Progress)?;
    // docker inherits the stream: nothing written before it may appear after its output.
    reporter.flush().map_err(OperationError::Progress)?;
    process::run(
        "docker build",
        Command::new("docker").arg("build").arg(&runtime).args([
            "-t",
            &image,
            "--build-arg",
            &format!("UID={uid}"),
            "--build-arg",
            &format!("GID={gid}"),
        ]),
    )
    .map_err(|cause| OperationError::BuildImage {
        image: image.clone(),
        cause,
    })?;
    reporter
        .line(format!("Built sse_runtime Docker image: {image}"))
        .map_err(OperationError::Progress)
}

/// Reads one `KEY=value` setting from an environment's `config/.env`.
///
/// Deliberately matches the legacy reader rather than a general dotenv parser: leading whitespace
/// only marks a line as blank, it is never stripped from the key, so an indented assignment does
/// not match. The value keeps everything after the first '=' with one layer of surrounding quotes
/// removed. A file that cannot be read as UTF-8 text is an error; a readable file without the key
/// gives `None`.
fn load_config_value(path: &Path, key: &str) -> io::Result<Option<String>> {
    let contents = fs::read_to_string(path)?;
    Ok(contents.lines().find_map(|line| {
        let trimmed = line.trim_start();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            return None;
        }
        let (candidate, value) = line.split_once('=')?;
        if candidate != key {
            return None;
        }
        let value = value.strip_prefix(['\'', '"']).unwrap_or(value);
        let value = value.strip_suffix(['\'', '"']).unwrap_or(value);
        Some(value.to_owned())
    }))
}

/// Reports whether an existing directory holds a finished installation.
///
/// An interrupted install leaves a downloaded but unsynchronized tree behind, so the marker is the
/// product of the synchronization step: the virtual environment `uv sync` creates, one per project
/// for the multi-project engine. A static component runs no synchronization step, so extracting it
/// is all there is to complete.
pub(crate) fn component_complete(kind: ComponentKind, target: &Path) -> bool {
    match kind {
        ComponentKind::Engine => ENGINE_PROJECTS
            .iter()
            .all(|project| target.join(project).join(".venv").is_dir()),
        ComponentKind::Static => target.is_dir(),
        ComponentKind::BackendPython | ComponentKind::CloudPython | ComponentKind::Manager => {
            target.join(".venv").is_dir()
        }
    }
}

pub(crate) fn find_component(
    components: &'static [Component],
    name: &str,
) -> Result<Component, OperationError> {
    components
        .iter()
        .copied()
        .find(|component| component.name == name)
        .ok_or_else(|| OperationError::UnknownComponent {
            name: name.to_owned(),
        })
}

fn path_exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

fn remove_path(path: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() || metadata.is_file() {
        fs::remove_file(path)
    } else {
        fs::remove_dir_all(path)
    }
}

pub(crate) fn success() -> OperationOutcome {
    OperationOutcome {
        usage: None,
        exit_code: 0,
    }
}

pub(crate) fn usage(kind: OperationKind, exit_code: i32) -> OperationOutcome {
    OperationOutcome {
        usage: Some(kind),
        exit_code,
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error as _;
    use std::fs;
    use std::path::Path;

    use super::*;
    use crate::error::Error;
    use crate::remote::FetchError;
    use crate::text::write_error;

    /// The bytes `write_error` produces for `error`.
    fn written(error: &Error) -> String {
        let mut out = Vec::new();
        write_error(&mut out, error).expect("write to a vector");
        String::from_utf8(out).expect("reports are UTF-8")
    }

    const ENGINE: Component = Component {
        name: "engine",
        repository: "oqtopus-team/oqtopus-engine",
        binding_key: "engine_version",
        kind: ComponentKind::Engine,
    };

    fn environment(root: &Path) -> Environment {
        Environment {
            metadata: String::new(),
            root: root.to_owned(),
            install_root: root.join("installs"),
        }
    }

    fn values(path: &Path, key: &str) -> Option<String> {
        load_config_value(path, key).expect("read config fixture")
    }

    #[test]
    fn config_values_match_the_legacy_env_reader() {
        let directory = tempfile::tempdir().expect("create config fixture");
        let path = directory.path().join(".env");
        fs::write(
            &path,
            "# ignored\nEMPTY=\nDOUBLE=\"image:1\"\nSINGLE='image:2'\nSEPARATORS=a=b=c\n   INDENTED=no\n",
        )
        .expect("write config fixture");

        assert_eq!(values(&path, "EMPTY").as_deref(), Some(""));
        assert_eq!(values(&path, "DOUBLE").as_deref(), Some("image:1"));
        assert_eq!(values(&path, "SINGLE").as_deref(), Some("image:2"));
        assert_eq!(values(&path, "SEPARATORS").as_deref(), Some("a=b=c"));
        assert_eq!(values(&path, "INDENTED"), None);
    }

    #[test]
    fn an_unreadable_config_is_an_error_not_a_missing_key() {
        let directory = tempfile::tempdir().unwrap();

        let error = load_config_value(&directory.path().join(".env"), "SSE_CONTAINER_IMAGE")
            .expect_err("a missing file cannot be read");

        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn a_branch_download_failure_keeps_the_fetch_error() {
        // A space makes the URL unparsable, so the request fails before any connection.
        let error = download_branch(ENGINE, "main", "not a sha").expect_err("invalid URL");

        assert!(matches!(
            &error,
            OperationError::DownloadBranch { component: "engine", branch, url, .. }
                if branch == "main" && url.ends_with("/archive/not a sha.tar.gz")
        ));
        let cause = error.source().expect("cause is exposed through source()");
        assert!(cause.downcast_ref::<Box<FetchError>>().is_some());
        assert_eq!(
            error.to_string(),
            "failed to download engine from branch 'main'."
        );
    }

    #[test]
    fn a_branch_extraction_failure_is_a_distinct_variant() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("engine");

        let error = extract_branch(ENGINE, "main", b"not a gzip archive", &target)
            .expect_err("bad archive");

        assert!(matches!(
            &error,
            OperationError::ExtractBranch { component: "engine", branch, path, .. }
                if branch == "main" && *path == target
        ));
        let cause = error.source().expect("cause is exposed through source()");
        assert!(matches!(
            cause.downcast_ref::<Box<ExtractError>>().map(Box::as_ref),
            Some(ExtractError::ReadArchive { .. })
        ));
        // The text is the same as for a download failure until causes are rendered.
        assert_eq!(
            error.to_string(),
            "failed to download engine from branch 'main'."
        );
    }

    #[test]
    fn release_download_and_extraction_failures_are_distinct_variants() {
        let directory = tempfile::tempdir().unwrap();

        let download = download_release(ENGINE, "bad version").expect_err("invalid URL");
        let extract = extract_release(ENGINE, "v1.0.0", b"not a gzip archive", directory.path())
            .expect_err("bad archive");

        assert!(matches!(
            &download,
            OperationError::DownloadRelease { component: "engine", version, .. }
                if version == "bad version"
        ));
        assert!(
            download
                .source()
                .unwrap()
                .downcast_ref::<Box<FetchError>>()
                .is_some()
        );
        assert!(matches!(
            &extract,
            OperationError::ExtractRelease { component: "engine", version, .. } if version == "v1.0.0"
        ));
        assert!(
            extract
                .source()
                .unwrap()
                .downcast_ref::<Box<ExtractError>>()
                .is_some()
        );
        assert_eq!(extract.to_string(), "failed to extract engine v1.0.0.");
    }

    #[test]
    fn an_unknown_component_names_it() {
        static COMPONENTS: [Component; 1] = [ENGINE];

        let error = find_component(&COMPONENTS, "tranqu")
            .err()
            .expect("unknown");

        assert!(matches!(
            &error,
            OperationError::UnknownComponent { name } if name == "tranqu"
        ));
        assert_eq!(error.to_string(), "unknown component: tranqu");
    }

    #[test]
    fn an_empty_branch_is_rejected_before_anything_runs() {
        let directory = tempfile::tempdir().unwrap();
        let mut out = Vec::new();

        let error = install_version(
            &environment(directory.path()),
            ENGINE,
            Some("branch:"),
            false,
            &mut Reporter::new(&mut out),
        )
        .expect_err("empty branch");

        assert!(matches!(
            error,
            OperationError::EmptyBranch {
                component: "engine"
            }
        ));
        assert!(out.is_empty());
    }

    #[test]
    fn uninstalling_a_missing_install_names_its_kind() {
        let directory = tempfile::tempdir().unwrap();
        let environment = environment(directory.path());
        let mut out = Vec::new();

        let branch = uninstall(
            &environment,
            ENGINE,
            "branch:main",
            &mut Reporter::new(&mut out),
        )
        .expect_err("no branch checkout");
        let release = uninstall(&environment, ENGINE, "v1.0.0", &mut Reporter::new(&mut out))
            .expect_err("no release");

        assert!(matches!(
            &branch,
            OperationError::BranchNotFound { path } if *path == directory.path().join("engine")
        ));
        assert!(matches!(
            &release,
            OperationError::ReleaseNotFound { path }
                if *path == directory.path().join("installs/engine-v1.0.0")
        ));
        assert!(out.is_empty());
    }

    #[test]
    fn a_failed_binding_removal_keeps_the_metadata_error() {
        let directory = tempfile::tempdir().unwrap();
        fs::create_dir(directory.path().join("engine")).unwrap();
        let mut out = Vec::new();

        // No `.metadata` exists, so the binding cannot be removed after the checkout is.
        let error = uninstall(
            &environment(directory.path()),
            ENGINE,
            "branch:main",
            &mut Reporter::new(&mut out),
        )
        .expect_err("metadata is missing");

        assert!(matches!(
            &error,
            OperationError::UnsetBinding {
                key: "engine_version",
                cause: UpdateMetadataError::Read { .. }
            }
        ));
        let cause = error.source().expect("cause is exposed through source()");
        assert!(cause.downcast_ref::<UpdateMetadataError>().is_some());
        assert_eq!(
            error.to_string(),
            format!("failed to update .metadata: {cause}")
        );
        assert!(!directory.path().join("engine").exists());
    }

    #[test]
    fn an_operation_error_writes_its_message() {
        let error = OperationError::ReleaseNotFound {
            path: "/srv/installs/engine-v1.0.0".into(),
        };
        let message = error.to_string();

        let error = Error::from(error);
        assert!(matches!(error, Error::Operation(_)));
        assert!(error.hint().is_empty());
        assert_eq!(written(&error), format!("Error: {message}\n"));
        assert_eq!(
            message,
            "installed release not found: /srv/installs/engine-v1.0.0"
        );
    }
}
