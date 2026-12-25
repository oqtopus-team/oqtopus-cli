//! Validation shared by commands that operate inside an OQTOPUS environment.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::metadata::{ReadMetadataError, metadata_get, migrate_metadata_keys, read_metadata};

/// Failure to validate the current directory as an environment for one template.
#[derive(Debug, thiserror::Error)]
pub(crate) enum EnvironmentError {
    /// The current directory has no regular `.metadata` file.
    ///
    /// `error::Error::hint` adds the line naming the expected template.
    #[error(".metadata not found.")]
    MetadataNotFound { template: &'static str },
    /// The file type of `.metadata` could not be checked.
    ///
    /// The CLI reports the same message and hint as for a missing file.
    #[error(".metadata not found.")]
    InspectMetadata {
        template: &'static str,
        #[source]
        cause: io::Error,
    },
    /// `.metadata` exists but is not UTF-8 text.
    #[error(transparent)]
    InvalidMetadata(ReadMetadataError),
    /// `.metadata` exists but could not be read; reported as a missing `template`.
    #[error("invalid .metadata: missing template.")]
    UnreadableMetadata {
        #[source]
        cause: ReadMetadataError,
    },
    /// A required key is absent from `.metadata`.
    #[error("invalid .metadata: missing {key}.")]
    MissingKey { key: &'static str },
    /// `.metadata` belongs to an environment of another template.
    #[error(
        "invalid environment template. Found template='{found}', but 'oqtopus {expected}' requires template='{expected}'."
    )]
    TemplateMismatch {
        expected: &'static str,
        found: String,
    },
    /// The current directory could not be resolved to compare with `environment_root`.
    #[error("failed to resolve current directory: {cause}")]
    ResolveCurrentDirectory {
        #[source]
        cause: io::Error,
    },
    /// The environment was moved or the command runs from another directory.
    ///
    /// `error::Error::hint` adds both directories.
    #[error("Current directory does not match environment_root.")]
    RootMismatch {
        environment_root: String,
        current: PathBuf,
    },
}

/// A directory validated as an environment for one template.
pub(crate) struct Environment {
    pub(crate) metadata: String,
    pub(crate) root: PathBuf,
    pub(crate) install_root: PathBuf,
}

/// An [`Environment`] whose `environment_name` was required during validation.
///
/// Only [`validate_named_environment`] constructs this, so a caller cannot read the name of an
/// environment that was never checked for one.
pub(crate) struct NamedEnvironment {
    pub(crate) environment: Environment,
    pub(crate) name: String,
}

/// Validates that the current directory is an environment for `template_name`.
pub(crate) fn validate_environment(
    template_name: &'static str,
) -> Result<Environment, EnvironmentError> {
    let metadata = validated_metadata(Path::new("."), template_name)?;
    let install_root = metadata.require("install_root")?;

    Ok(metadata.into_environment(install_root))
}

/// Validates the current directory and additionally requires `environment_name`.
///
/// The name is looked up before `install_root` so that metadata missing both reports the same
/// field as the legacy CLI.
pub(crate) fn validate_named_environment(
    template_name: &'static str,
) -> Result<NamedEnvironment, EnvironmentError> {
    let metadata = validated_metadata(Path::new("."), template_name)?;
    let name = metadata.require_compat("environment_name", "env_name")?;
    let install_root = metadata.require("install_root")?;

    Ok(NamedEnvironment {
        environment: metadata.into_environment(install_root),
        name,
    })
}

/// Metadata of a directory whose template and `environment_root` have been validated.
struct ValidatedMetadata {
    contents: String,
    root: PathBuf,
}

impl ValidatedMetadata {
    fn require(&self, key: &'static str) -> Result<String, EnvironmentError> {
        metadata_get(&self.contents, key)
            .map(str::to_owned)
            .ok_or(EnvironmentError::MissingKey { key })
    }

    /// Reads `key`, falling back to a pre-migration spelling for metadata that could not be
    /// rewritten in place.
    fn require_compat(
        &self,
        key: &'static str,
        legacy_key: &str,
    ) -> Result<String, EnvironmentError> {
        metadata_get(&self.contents, key)
            .or_else(|| metadata_get(&self.contents, legacy_key))
            .map(str::to_owned)
            .ok_or(EnvironmentError::MissingKey { key })
    }

    fn into_environment(self, install_root: String) -> Environment {
        Environment {
            metadata: self.contents,
            root: self.root,
            install_root: PathBuf::from(install_root),
        }
    }
}

/// Validates the metadata of `directory`, which the commands always pass as the current directory.
fn validated_metadata(
    directory: &Path,
    template_name: &'static str,
) -> Result<ValidatedMetadata, EnvironmentError> {
    let path = &directory.join(".metadata");
    let file_metadata = fs::metadata(path).map_err(|cause| {
        if cause.kind() == io::ErrorKind::NotFound {
            EnvironmentError::MetadataNotFound {
                template: template_name,
            }
        } else {
            EnvironmentError::InspectMetadata {
                template: template_name,
                cause,
            }
        }
    })?;
    if !file_metadata.is_file() {
        return Err(EnvironmentError::MetadataNotFound {
            template: template_name,
        });
    }

    migrate_metadata_keys(path);
    // Retain the legacy missing-key diagnostic for ordinary read failures, while rejecting an
    // unsupported byte encoding explicitly instead of changing its contents through lossy decode.
    let contents = read_metadata(path).map_err(|error| match error {
        ReadMetadataError::InvalidUtf8 { .. } => EnvironmentError::InvalidMetadata(error),
        ReadMetadataError::Read { .. } => EnvironmentError::UnreadableMetadata { cause: error },
    })?;

    let template = metadata_get(&contents, "template")
        .ok_or(EnvironmentError::MissingKey { key: "template" })?;
    if template != template_name {
        return Err(EnvironmentError::TemplateMismatch {
            expected: template_name,
            found: template.to_owned(),
        });
    }

    let root = metadata_get(&contents, "environment_root")
        .or_else(|| metadata_get(&contents, "env_root"))
        .ok_or(EnvironmentError::MissingKey {
            key: "environment_root",
        })?
        .to_owned();
    let current = fs::canonicalize(directory)
        .map_err(|cause| EnvironmentError::ResolveCurrentDirectory { cause })?;
    if root != current.to_string_lossy() {
        return Err(EnvironmentError::RootMismatch {
            environment_root: root,
            current,
        });
    }

    Ok(ValidatedMetadata {
        contents,
        root: PathBuf::from(root),
    })
}

#[cfg(test)]
mod tests {
    use std::error::Error as _;
    use std::fs;
    use std::io;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::Path;

    use super::{EnvironmentError, validated_metadata};
    use crate::metadata::ReadMetadataError;

    fn directory() -> tempfile::TempDir {
        tempfile::tempdir().expect("create temporary environment")
    }

    fn root(directory: &Path) -> String {
        fs::canonicalize(directory)
            .expect("resolve temporary environment")
            .to_string_lossy()
            .into_owned()
    }

    fn write_metadata(directory: &Path, contents: impl AsRef<[u8]>) {
        fs::write(directory.join(".metadata"), contents).expect("write metadata");
    }

    fn io_cause(error: &EnvironmentError) -> Option<io::ErrorKind> {
        let mut source = error.source();
        while let Some(cause) = source {
            if let Some(cause) = cause.downcast_ref::<io::Error>() {
                return Some(cause.kind());
            }
            source = cause.source();
        }
        None
    }

    #[test]
    fn a_directory_without_metadata_reports_the_expected_template() {
        let directory = directory();

        let result = validated_metadata(directory.path(), "backend");

        assert!(matches!(
            result,
            Err(EnvironmentError::MetadataNotFound {
                template: "backend"
            })
        ));
    }

    #[test]
    fn a_non_regular_metadata_file_is_treated_as_missing() {
        let directory = directory();
        fs::create_dir(directory.path().join(".metadata")).expect("create metadata directory");

        assert!(matches!(
            validated_metadata(directory.path(), "backend"),
            Err(EnvironmentError::MetadataNotFound {
                template: "backend"
            })
        ));
    }

    #[test]
    fn a_metadata_inspection_failure_keeps_its_io_cause() {
        let directory = directory();
        symlink(".metadata", directory.path().join(".metadata")).expect("create symlink loop");

        let Err(error) = validated_metadata(directory.path(), "backend") else {
            panic!("metadata in a symlink loop was accepted");
        };

        assert!(matches!(
            error,
            EnvironmentError::InspectMetadata {
                template: "backend",
                ..
            }
        ));
        assert_eq!(
            error
                .source()
                .and_then(|cause| cause.downcast_ref::<io::Error>())
                .and_then(io::Error::raw_os_error),
            Some(libc::ELOOP)
        );
    }

    #[test]
    fn metadata_that_is_not_utf8_is_rejected_with_its_cause() {
        let directory = directory();
        write_metadata(directory.path(), b"template=backend\nunknown=\xff\n");

        let Err(error) = validated_metadata(directory.path(), "backend") else {
            panic!("invalid UTF-8 metadata was accepted");
        };

        assert!(matches!(
            error,
            EnvironmentError::InvalidMetadata(ReadMetadataError::InvalidUtf8 { .. })
        ));
        assert_eq!(io_cause(&error), Some(io::ErrorKind::InvalidData));
    }

    #[test]
    fn unreadable_metadata_reads_as_missing_template_and_keeps_its_cause() {
        // SAFETY: `geteuid` has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            // Permission bits do not stop root from reading the file.
            return;
        }
        let directory = directory();
        write_metadata(directory.path(), "template=backend\n");
        let path = directory.path().join(".metadata");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000))
            .expect("make metadata unreadable");

        let Err(error) = validated_metadata(directory.path(), "backend") else {
            panic!("unreadable metadata was accepted");
        };

        assert!(matches!(
            error,
            EnvironmentError::UnreadableMetadata {
                cause: ReadMetadataError::Read { .. }
            }
        ));
        assert!(
            error
                .source()
                .is_some_and(|cause| cause.is::<ReadMetadataError>())
        );
        assert_eq!(io_cause(&error), Some(io::ErrorKind::PermissionDenied));
    }

    #[test]
    fn missing_keys_are_reported_in_validation_order() {
        let directory = directory();
        write_metadata(directory.path(), "install_root=/opt\n");
        assert!(matches!(
            validated_metadata(directory.path(), "backend"),
            Err(EnvironmentError::MissingKey { key: "template" })
        ));

        write_metadata(directory.path(), "template=backend\n");
        assert!(matches!(
            validated_metadata(directory.path(), "backend"),
            Err(EnvironmentError::MissingKey {
                key: "environment_root"
            })
        ));
    }

    #[test]
    fn metadata_of_another_template_is_rejected() {
        let directory = directory();
        write_metadata(directory.path(), "template=manager\n");

        let result = validated_metadata(directory.path(), "backend");

        assert!(matches!(
            result,
            Err(EnvironmentError::TemplateMismatch { expected: "backend", ref found })
                if found == "manager"
        ));
    }

    #[test]
    fn a_moved_environment_reports_both_directories() {
        let directory = directory();
        write_metadata(
            directory.path(),
            "template=backend\nenvironment_root=/elsewhere\n",
        );

        let result = validated_metadata(directory.path(), "backend");

        assert!(matches!(
            result,
            Err(EnvironmentError::RootMismatch { ref environment_root, ref current })
                if environment_root == "/elsewhere"
                    && current.to_string_lossy() == root(directory.path())
        ));
    }

    #[test]
    fn a_matching_environment_supplies_its_metadata_and_root() {
        let directory = directory();
        let root = root(directory.path());
        let contents = format!("template=backend\nenv_root={root}\ninstall_root=/opt\n");
        write_metadata(directory.path(), &contents);

        let metadata = match validated_metadata(directory.path(), "backend") {
            Ok(metadata) => metadata,
            Err(error) => panic!("valid environment was rejected: {error}"),
        };

        assert_eq!(metadata.root, Path::new(&root));
        assert!(matches!(metadata.require("install_root"), Ok(value) if value == "/opt"));
        assert!(matches!(
            metadata.require_compat("environment_name", "env_name"),
            Err(EnvironmentError::MissingKey {
                key: "environment_name"
            })
        ));
    }
}
