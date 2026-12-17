//! Native `init` command and environment template extraction.
//!
//! Every failure after argument parsing is an [`InitError`] that names what failed and keeps the
//! path, template, branch, or URL it concerns.

use std::env;
use std::fs;
use std::io;
use std::num::TryFromIntError;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, SystemTimeError, UNIX_EPOCH};

use crate::archive::{
    DirectoryLinksError, ExtractError, extract_github_archive, validate_directory_symlinks,
};
use crate::error::Error;
use crate::remote::{FetchError, fetch_url};

const DEFAULT_TEMPLATE_BRANCH: &str = "main";

#[derive(Clone, Copy)]
pub(crate) enum EnvironmentTemplate {
    Backend,
    CloudLocal,
    Manager,
}

impl EnvironmentTemplate {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Backend => "backend",
            Self::CloudLocal => "cloud-local",
            Self::Manager => "manager",
        }
    }
}

pub(crate) enum InitOutput {
    Usage,
    Created {
        template: EnvironmentTemplate,
        root: PathBuf,
    },
}

pub(crate) struct InitOutcome {
    pub(crate) output: InitOutput,
    exit_code: i32,
}

impl InitOutcome {
    pub(crate) fn exit_code(&self) -> i32 {
        self.exit_code
    }
}

/// A failure to create an environment with `oqtopus init`.
///
/// [`InitError::InvalidEnvironmentName`] explains the naming rule on further lines, which
/// `Error::hint()` returns; its message is only the first line.
#[derive(Debug, thiserror::Error)]
pub(crate) enum InitError {
    /// The environment name does not match `^[a-z0-9][a-z0-9_.-]*$`.
    #[error("invalid env_name '{name}'.")]
    InvalidEnvironmentName { name: String },
    /// The environment directory already exists.
    #[error("target directory already exists: {}", target.display())]
    TargetExists { target: PathBuf },
    /// `--template` names a template the CLI does not provide.
    #[error("template '{template}' is not implemented.")]
    UnknownTemplate { template: String },
    #[error("failed to create environment directory: {cause}")]
    CreateEnvironmentDirectory {
        path: PathBuf,
        #[source]
        cause: io::Error,
    },
    #[error("failed to resolve environment directory: {cause}")]
    ResolveEnvironmentDirectory {
        path: PathBuf,
        #[source]
        cause: io::Error,
    },
    /// The template archive of the branch could not be downloaded.
    #[error("failed to download {template} template archive (branch '{branch}' may not exist).")]
    DownloadTemplate {
        template: &'static str,
        branch: String,
        url: String,
        #[source]
        cause: FetchError,
    },
    #[error("failed to create temporary directory: {cause}")]
    CreateTemporaryDirectory {
        #[source]
        cause: io::Error,
    },
    #[error("failed to extract {template} template archive.")]
    ExtractTemplate {
        template: &'static str,
        url: String,
        #[source]
        cause: ExtractError,
    },
    /// The downloaded archive has no `templates/<template>` directory.
    #[error("templates/{template} was not found in the downloaded archive.")]
    TemplateNotFound { template: &'static str, url: String },
    /// A symbolic link of the template leaves the template directory.
    #[error("unsafe symbolic link in {template} template.")]
    UnsafeTemplateLink {
        template: &'static str,
        #[source]
        cause: DirectoryLinksError,
    },
    /// An entry of the template could not be copied into the environment; `path` is the entry
    /// being read or written when the copy failed.
    #[error("failed to copy {template} template: {cause}")]
    CopyTemplate {
        template: &'static str,
        path: PathBuf,
        #[source]
        cause: io::Error,
    },
    #[error("failed to read backend environment template: {cause}")]
    ReadBackendEnvironment {
        path: PathBuf,
        #[source]
        cause: io::Error,
    },
    #[error("failed to render backend environment template: {cause}")]
    RenderBackendEnvironment {
        path: PathBuf,
        #[source]
        cause: io::Error,
    },
    #[error("failed to create runtime directories: {cause}")]
    CreateRuntimeDirectory {
        path: PathBuf,
        #[source]
        cause: io::Error,
    },
    /// Neither `XDG_DATA_HOME` nor `HOME` locates the install root.
    #[error("HOME is not set.")]
    HomeNotSet,
    #[error("failed to read system time: {cause}")]
    ReadSystemTime {
        #[source]
        cause: SystemTimeError,
    },
    #[error("system time is outside the supported range.")]
    SystemTimeOutOfRange {
        seconds: u64,
        #[source]
        cause: TryFromIntError,
    },
    #[error("failed to convert system time to UTC.")]
    ConvertSystemTime { seconds: u64 },
    #[error("failed to write environment metadata: {cause}")]
    WriteMetadata {
        path: PathBuf,
        #[source]
        cause: io::Error,
    },
}

pub(crate) fn init(args: &[String]) -> Result<InitOutcome, Error> {
    if args
        .first()
        .is_some_and(|arg| matches!(arg.as_str(), "help" | "--help"))
    {
        return Ok(usage(0));
    }
    let Some(environment_name) = args.first() else {
        return Ok(usage(1));
    };
    if environment_name.is_empty() {
        return Ok(usage(1));
    }

    let mut template = None;
    let mut branch = DEFAULT_TEMPLATE_BRANCH;
    let mut index = 1;
    while index < args.len() {
        match args[index].as_str() {
            "--template" if index + 1 < args.len() => {
                template = Some(args[index + 1].as_str());
                index += 2;
            }
            "--branch" if index + 1 < args.len() => {
                branch = &args[index + 1];
                index += 2;
            }
            _ => return Ok(usage(1)),
        }
    }
    let Some(template_name) = template.filter(|template| !template.is_empty()) else {
        return Ok(usage(1));
    };

    validate_environment_name(environment_name)?;
    let target = Path::new(environment_name);
    if target.exists() {
        return Err(InitError::TargetExists {
            target: target.to_owned(),
        }
        .into());
    }
    let template = match template_name {
        "backend" => EnvironmentTemplate::Backend,
        "cloud-local" => EnvironmentTemplate::CloudLocal,
        "manager" => EnvironmentTemplate::Manager,
        _ => {
            return Err(InitError::UnknownTemplate {
                template: template_name.to_owned(),
            }
            .into());
        }
    };

    create_environment(target, environment_name, template, branch).map_err(Error::from)
}

fn usage(exit_code: i32) -> InitOutcome {
    InitOutcome {
        output: InitOutput::Usage,
        exit_code,
    }
}

fn validate_environment_name(name: &str) -> Result<(), InitError> {
    let mut bytes = name.bytes();
    let valid = bytes
        .next()
        .is_some_and(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        && bytes.all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'.' | b'_' | b'-')
        });
    if valid {
        Ok(())
    } else {
        Err(InitError::InvalidEnvironmentName {
            name: name.to_owned(),
        })
    }
}

fn create_environment(
    target: &Path,
    environment_name: &str,
    template: EnvironmentTemplate,
    branch: &str,
) -> Result<InitOutcome, InitError> {
    fs::create_dir_all(target).map_err(|cause| InitError::CreateEnvironmentDirectory {
        path: target.to_owned(),
        cause,
    })?;
    let root =
        fs::canonicalize(target).map_err(|cause| InitError::ResolveEnvironmentDirectory {
            path: target.to_owned(),
            cause,
        })?;

    download_template(&root, template, branch)?;
    if matches!(template, EnvironmentTemplate::Backend) {
        render_backend_environment(environment_name, &root.join("config/.env"))?;
    }
    create_runtime_directories(&root, template)?;

    let install_root = install_root(template)?;
    let created_at = created_at()?;
    let metadata = format!(
        "template={}\ninstall_root={}\nenvironment_name={environment_name}\nenvironment_root={}\ncreated_at={created_at}\n",
        template.name(),
        install_root.display(),
        root.display(),
    );
    let metadata_path = root.join(".metadata");
    fs::write(&metadata_path, metadata).map_err(|cause| InitError::WriteMetadata {
        path: metadata_path,
        cause,
    })?;

    Ok(InitOutcome {
        output: InitOutput::Created { template, root },
        exit_code: 0,
    })
}

fn download_template(
    target: &Path,
    template: EnvironmentTemplate,
    branch: &str,
) -> Result<(), InitError> {
    let url =
        format!("https://github.com/oqtopus-team/oqtopus-cli/archive/refs/heads/{branch}.tar.gz");
    let archive = fetch_url(&url).map_err(|cause| InitError::DownloadTemplate {
        template: template.name(),
        branch: branch.to_owned(),
        url: url.clone(),
        cause,
    })?;
    let temporary =
        tempfile::tempdir().map_err(|cause| InitError::CreateTemporaryDirectory { cause })?;
    extract_github_archive(&archive, temporary.path()).map_err(|cause| {
        InitError::ExtractTemplate {
            template: template.name(),
            url: url.clone(),
            cause,
        }
    })?;
    let source = find_template_directory(temporary.path(), template.name()).ok_or_else(|| {
        InitError::TemplateNotFound {
            template: template.name(),
            url,
        }
    })?;
    validate_directory_symlinks(&source).map_err(|cause| InitError::UnsafeTemplateLink {
        template: template.name(),
        cause,
    })?;
    copy_directory_contents(&source, target).map_err(|(path, cause)| InitError::CopyTemplate {
        template: template.name(),
        path,
        cause,
    })
}

/// Searches the extracted archive for the `templates/<name>` directory.
///
/// The path is searched for rather than constructed because GitHub names an archive's top-level
/// directory after the branch, and a branch name may itself contain a slash. Entries are visited
/// in sorted order so a malformed archive containing several matches resolves the same way twice.
///
/// The tree was just extracted into a private temporary directory, so a directory or entry that
/// cannot be read there is reported as the template not being found rather than as its own error.
fn find_template_directory(root: &Path, template_name: &str) -> Option<PathBuf> {
    let suffix = Path::new("templates").join(template_name);
    let mut pending = vec![root.to_owned()];
    while let Some(directory) = pending.pop() {
        let mut entries: Vec<_> = fs::read_dir(&directory)
            .ok()?
            .filter_map(Result::ok)
            .collect();
        entries.sort_by_key(fs::DirEntry::file_name);
        for entry in entries {
            let path = entry.path();
            if !entry.file_type().ok()?.is_dir() {
                continue;
            }
            if path.ends_with(&suffix) {
                return Some(path);
            }
            pending.push(path);
        }
    }
    None
}

/// Copies the entries of `source` into `target`, returning the path being read or written with
/// the error of the first copy that fails.
fn copy_directory_contents(source: &Path, target: &Path) -> Result<(), (PathBuf, io::Error)> {
    let at = |path: &Path| {
        let path = path.to_owned();
        move |cause| (path, cause)
    };
    for entry in fs::read_dir(source).map_err(at(source))? {
        let entry = entry.map_err(at(source))?;
        let source_path = entry.path();
        let target_path = target.join(entry.file_name());
        let file_type = entry.file_type().map_err(at(&source_path))?;
        if file_type.is_dir() {
            fs::create_dir_all(&target_path).map_err(at(&target_path))?;
            copy_directory_contents(&source_path, &target_path)?;
        } else if file_type.is_symlink() {
            let link = fs::read_link(&source_path).map_err(at(&source_path))?;
            std::os::unix::fs::symlink(link, &target_path).map_err(at(&target_path))?;
        } else if file_type.is_file() {
            fs::copy(&source_path, &target_path).map_err(at(&target_path))?;
        }
    }
    Ok(())
}

fn render_backend_environment(environment_name: &str, path: &Path) -> Result<(), InitError> {
    if !path.is_file() {
        return Ok(());
    }
    let contents = fs::read_to_string(path).map_err(|cause| InitError::ReadBackendEnvironment {
        path: path.to_owned(),
        cause,
    })?;
    let rendered = contents.replace("{{ env_name }}", environment_name);
    fs::write(path, rendered).map_err(|cause| InitError::RenderBackendEnvironment {
        path: path.to_owned(),
        cause,
    })
}

fn create_runtime_directories(root: &Path, template: EnvironmentTemplate) -> Result<(), InitError> {
    let directories: &[&str] = match template {
        EnvironmentTemplate::Backend => &[
            "pids",
            "sse_work",
            "logs/core",
            "logs/sse_engine",
            "logs/mitigator",
            "logs/estimator",
            "logs/combiner",
            "logs/tranqu",
            "logs/gateway",
        ],
        EnvironmentTemplate::CloudLocal => &[
            "pids",
            "logs/db",
            "logs/user",
            "logs/provider",
            "logs/admin",
            "logs/user_signup",
            "logs/worker",
        ],
        EnvironmentTemplate::Manager => &["pids", "logs"],
    };
    for directory in directories {
        let path = root.join(directory);
        fs::create_dir_all(&path)
            .map_err(|cause| InitError::CreateRuntimeDirectory { path, cause })?;
    }
    Ok(())
}

fn install_root(template: EnvironmentTemplate) -> Result<PathBuf, InitError> {
    let base = env::var_os("XDG_DATA_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")))
        .ok_or(InitError::HomeNotSet)?;
    Ok(base.join("oqtopus").join(template.name()).join("releases"))
}

/// Returns the creation timestamp stamped into a new environment's metadata.
///
/// Snapshots would otherwise differ on every run, so characterization tests pin the value.
fn created_at() -> Result<String, InitError> {
    #[cfg(feature = "test-hooks")]
    if let Some(value) = crate::test_hooks::created_at() {
        return Ok(value);
    }

    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|cause| InitError::ReadSystemTime { cause })?
        .as_secs();
    let timestamp: libc::time_t = seconds
        .try_into()
        .map_err(|cause| InitError::SystemTimeOutOfRange { seconds, cause })?;
    let mut broken_down = std::mem::MaybeUninit::<libc::tm>::uninit();
    // SAFETY: `timestamp` and `broken_down` are valid for the duration of the call. A successful
    // `gmtime_r` initializes the complete `tm` value before it is assumed initialized.
    if unsafe { libc::gmtime_r(&timestamp, broken_down.as_mut_ptr()) }.is_null() {
        return Err(InitError::ConvertSystemTime { seconds });
    }
    // SAFETY: the successful `gmtime_r` call above initialized `broken_down`.
    let broken_down = unsafe { broken_down.assume_init() };
    Ok(format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        broken_down.tm_year + 1900,
        broken_down.tm_mon + 1,
        broken_down.tm_mday,
        broken_down.tm_hour,
        broken_down.tm_min,
        broken_down.tm_sec,
    ))
}

#[cfg(test)]
mod tests {
    use std::error::Error as _;

    use super::*;
    use crate::error::legacy;
    use crate::text::write_error;

    fn written(error: &Error) -> String {
        let mut out = Vec::new();
        write_error(&mut out, error).unwrap();
        String::from_utf8(out).unwrap()
    }

    fn io_kind(error: &(dyn std::error::Error + 'static)) -> Option<io::ErrorKind> {
        error
            .source()
            .and_then(|source| source.downcast_ref::<io::Error>())
            .map(io::Error::kind)
    }

    #[test]
    fn valid_environment_names_are_accepted() {
        for name in ["a", "0", "demo", "a.b_c-d", "9lives"] {
            assert!(validate_environment_name(name).is_ok(), "{name}");
        }
    }

    #[test]
    fn an_invalid_environment_name_reports_the_rule_as_hint_lines() {
        for name in ["", "-lead", ".lead", "_lead", "UPPER", "a b", "a/b", "é"] {
            let error = validate_environment_name(name).expect_err(name);
            assert!(
                matches!(&error, InitError::InvalidEnvironmentName { name: rejected } if rejected == name)
            );
        }

        let error = Error::from(validate_environment_name("Bad_Name").unwrap_err());
        assert_eq!(error.to_string(), "invalid env_name 'Bad_Name'.");
        assert_eq!(error.hint().len(), 2);
        let direct = written(&error);
        assert_eq!(
            direct,
            "Error: invalid env_name 'Bad_Name'.\n\
             env_name must match: ^[a-z0-9][a-z0-9_.-]*$\n\
             Use lowercase letters, digits, '.', '_' or '-', and start with a letter or digit.\n"
        );
        assert_eq!(written(&Error::from(legacy(error))), direct);
    }

    #[test]
    fn other_init_errors_have_no_hint_lines() {
        let error = Error::from(InitError::TargetExists {
            target: "demo".into(),
        });
        assert!(error.hint().is_empty());
        assert_eq!(
            written(&error),
            "Error: target directory already exists: demo\n"
        );
        let error = Error::from(InitError::UnknownTemplate {
            template: "unknown".to_owned(),
        });
        assert!(error.hint().is_empty());
        assert_eq!(
            written(&error),
            "Error: template 'unknown' is not implemented.\n"
        );
    }

    #[test]
    fn an_uncreatable_environment_directory_keeps_its_path_and_cause() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("file");
        fs::write(&file, "").unwrap();
        let target = file.join("demo");

        let error = create_environment(&target, "demo", EnvironmentTemplate::Manager, "main")
            .err()
            .expect("a directory cannot be created below a file");

        assert!(
            matches!(&error, InitError::CreateEnvironmentDirectory { path, .. } if *path == target)
        );
        assert!(io_kind(&error).is_some());
        let cause = error.source().unwrap().to_string();
        assert_eq!(
            error.to_string(),
            format!("failed to create environment directory: {cause}")
        );
    }

    #[test]
    fn a_failed_download_keeps_the_fetch_error_and_hides_it_from_the_message() {
        let url = "https://github.com/oqtopus-team/oqtopus-cli/archive/refs/heads/nope.tar.gz";
        let error = InitError::DownloadTemplate {
            template: EnvironmentTemplate::Backend.name(),
            branch: "nope".to_owned(),
            url: url.to_owned(),
            cause: FetchError::Status {
                url: url.to_owned(),
                status: 404,
            },
        };

        assert_eq!(
            error.to_string(),
            "failed to download backend template archive (branch 'nope' may not exist)."
        );
        assert!(matches!(
            error
                .source()
                .and_then(|source| source.downcast_ref::<FetchError>()),
            Some(FetchError::Status { status: 404, .. })
        ));
        assert!(Error::from(error).hint().is_empty());
    }

    #[test]
    fn a_failed_extraction_keeps_the_archive_error() {
        let directory = tempfile::tempdir().unwrap();
        let cause = extract_github_archive(b"not a gzip archive", directory.path())
            .expect_err("garbage is not an archive");
        let error = InitError::ExtractTemplate {
            template: EnvironmentTemplate::CloudLocal.name(),
            url: "https://example.invalid/archive.tar.gz".to_owned(),
            cause,
        };

        assert_eq!(
            error.to_string(),
            "failed to extract cloud-local template archive."
        );
        assert!(matches!(
            error
                .source()
                .and_then(|source| source.downcast_ref::<ExtractError>()),
            Some(ExtractError::ReadArchive { .. })
        ));
    }

    #[test]
    fn an_escaping_template_link_keeps_the_link_error() {
        let directory = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink("../outside", directory.path().join("escape")).unwrap();
        let cause = validate_directory_symlinks(directory.path()).expect_err("link escapes");
        let error = InitError::UnsafeTemplateLink {
            template: EnvironmentTemplate::Backend.name(),
            cause,
        };

        assert_eq!(
            error.to_string(),
            "unsafe symbolic link in backend template."
        );
        assert!(matches!(
            error
                .source()
                .and_then(|source| source.downcast_ref::<DirectoryLinksError>()),
            Some(DirectoryLinksError::UnsafeSymlink { .. })
        ));
    }

    #[test]
    fn a_failed_copy_names_the_entry_being_written() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("file"), "contents").unwrap();
        let target = directory.path().join("missing");

        let (path, cause) =
            copy_directory_contents(&source, &target).expect_err("the target does not exist");

        assert_eq!(path, target.join("file"));
        assert_eq!(cause.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn an_unreadable_backend_environment_keeps_its_path_and_cause() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(".env");
        fs::write(&path, b"\xff").unwrap();

        let error = render_backend_environment("demo", &path).expect_err("not UTF-8");

        assert!(
            matches!(&error, InitError::ReadBackendEnvironment { path: failed, .. } if *failed == path)
        );
        assert_eq!(io_kind(&error), Some(io::ErrorKind::InvalidData));
    }

    #[test]
    fn an_uncreatable_runtime_directory_keeps_its_path_and_cause() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("file");
        fs::write(&root, "").unwrap();

        let error = create_runtime_directories(&root, EnvironmentTemplate::Manager)
            .expect_err("a directory cannot be created below a file");

        assert!(
            matches!(&error, InitError::CreateRuntimeDirectory { path, .. } if *path == root.join("pids"))
        );
        assert!(io_kind(&error).is_some());
        let cause = error.source().unwrap().to_string();
        assert_eq!(
            error.to_string(),
            format!("failed to create runtime directories: {cause}")
        );
    }

    #[test]
    fn an_out_of_range_timestamp_keeps_the_conversion_error() {
        let seconds = u64::MAX;
        let cause = libc::time_t::try_from(seconds).unwrap_err();
        let error = InitError::SystemTimeOutOfRange { seconds, cause };

        assert_eq!(
            error.to_string(),
            "system time is outside the supported range."
        );
        assert!(
            error
                .source()
                .is_some_and(|source| source.is::<TryFromIntError>())
        );
    }
}
