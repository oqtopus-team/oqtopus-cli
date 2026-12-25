//! Remote and locally installed component version discovery.

use std::cmp::Ordering;
use std::fs;
use std::path::{Path, PathBuf};

use crate::metadata::{ReadMetadataError, metadata_get, read_metadata};
use crate::remote::{ListTagsError, fetch_remote_tags, remote_refs_url};

/// A failure of the `versions` command to discover a component's versions.
#[derive(Debug, thiserror::Error)]
pub(crate) enum VersionsError {
    /// The current directory's `.metadata` exists but cannot be decoded.
    #[error("{cause}")]
    ReadMetadata {
        #[source]
        cause: ReadMetadataError,
    },
    /// The repository's tags could not be listed, including when it advertises none.
    #[error("failed to query GitHub tags API: {url}")]
    ListTags {
        repository: String,
        url: String,
        #[source]
        cause: Box<ListTagsError>,
    },
    /// The repository advertises tags, but none of them is a stable release.
    #[error("no stable versions found for {component}.")]
    NoStableVersions {
        component: &'static str,
        repository: String,
    },
}

#[derive(Clone, Copy)]
pub(crate) enum VersionsKind {
    Backend,
    CloudLocal,
    Manager,
}

pub(crate) struct VersionEntry {
    pub(crate) tag: String,
    pub(crate) current: bool,
    pub(crate) installed: bool,
    pub(crate) remote: bool,
}

pub(crate) struct VersionList {
    pub(crate) component: &'static str,
    pub(crate) entries: Vec<VersionEntry>,
}

pub(crate) enum VersionsOutput {
    Usage(VersionsKind),
    List(VersionList),
}

pub(crate) struct VersionsOutcome {
    pub(crate) output: VersionsOutput,
    exit_code: i32,
}

impl VersionsOutcome {
    pub(crate) fn exit_code(&self) -> i32 {
        self.exit_code
    }
}

pub(crate) fn usage(kind: VersionsKind, exit_code: i32) -> VersionsOutcome {
    VersionsOutcome {
        output: VersionsOutput::Usage(kind),
        exit_code,
    }
}

pub(crate) fn list_versions(
    component: &'static str,
    repository: &str,
    binding_key: &str,
    environment: Option<OptionalEnvironment>,
) -> Result<VersionsOutcome, VersionsError> {
    let advertised_tags =
        fetch_remote_tags(repository).map_err(|cause| VersionsError::ListTags {
            repository: repository.to_owned(),
            url: remote_refs_url(repository),
            cause: Box::new(cause),
        })?;
    version_list(
        component,
        repository,
        binding_key,
        advertised_tags,
        environment,
    )
}

/// Merges the tags a repository advertises with the environment's binding and installed versions.
fn version_list(
    component: &'static str,
    repository: &str,
    binding_key: &str,
    advertised_tags: Vec<String>,
    environment: Option<OptionalEnvironment>,
) -> Result<VersionsOutcome, VersionsError> {
    let remote_tags: Vec<_> = advertised_tags
        .into_iter()
        .filter(|tag| parse_stable(tag).is_some())
        .collect();
    if remote_tags.is_empty() {
        return Err(VersionsError::NoStableVersions {
            component,
            repository: repository.to_owned(),
        });
    }

    let current = environment
        .as_ref()
        .and_then(|environment| metadata_get(&environment.metadata, binding_key))
        .filter(|version| !version.is_empty())
        .map(str::to_owned);
    let installed = environment.as_ref().map_or_else(Vec::new, |environment| {
        installed_versions(&environment.install_root, component)
    });

    let mut tags = remote_tags.clone();
    if let Some(current) = &current {
        push_unique(&mut tags, current);
    }
    for version in &installed {
        push_unique(&mut tags, version);
    }
    tags.sort_by(|left, right| compare_tags(left, right).reverse());

    let entries = tags
        .into_iter()
        .map(|tag| VersionEntry {
            current: current.as_deref() == Some(tag.as_str()),
            // A branch checkout lives in the environment rather than the shared install root, so
            // `installed_versions` never finds it. Reaching this list at all means it is bound.
            installed: tag.starts_with("branch:") || installed.contains(&tag),
            remote: remote_tags.contains(&tag),
            tag,
        })
        .collect();

    Ok(VersionsOutcome {
        output: VersionsOutput::List(VersionList { component, entries }),
        exit_code: 0,
    })
}

/// Lists the release versions of `component` under the shared install root.
///
/// Absence by contract: an install root that cannot be read, and an entry that cannot be read or
/// whose name is not UTF-8, contribute no versions. The installed markers only annotate the remote
/// listing, so they never fail the command.
fn installed_versions(install_root: &Path, component: &str) -> Vec<String> {
    let prefix = format!("{component}-");
    let Ok(entries) = fs::read_dir(install_root) else {
        return Vec::new();
    };

    entries
        .filter_map(Result::ok)
        .filter(|entry| entry.path().is_dir())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter_map(|name| name.strip_prefix(&prefix).map(str::to_owned))
        .filter(|version| version.starts_with('v'))
        .collect()
}

fn push_unique(tags: &mut Vec<String>, tag: &str) {
    if !tags.iter().any(|candidate| candidate == tag) {
        tags.push(tag.to_owned());
    }
}

/// Orders tags from oldest to newest, so callers displaying newest first reverse this.
///
/// Branch checkouts sort above every release, releases sort by version, and anything that is not a
/// recognizable release sorts below them. Ties within a group fall back to byte order, which keeps
/// the listing stable for tags this ordering cannot otherwise distinguish.
fn compare_tags(left: &str, right: &str) -> Ordering {
    let left_branch = left.starts_with("branch:");
    let right_branch = right.starts_with("branch:");
    left_branch
        .cmp(&right_branch)
        .then_with(|| match (parse_stable(left), parse_stable(right)) {
            (Some(left), Some(right)) => compare_version_parts(left, right),
            (Some(_), None) => Ordering::Greater,
            (None, Some(_)) => Ordering::Less,
            (None, None) => Ordering::Equal,
        })
        .then_with(|| left.cmp(right))
}

fn parse_stable(tag: &str) -> Option<[&str; 3]> {
    let mut parts = tag.strip_prefix('v')?.split('.');
    let version = [parts.next()?, parts.next()?, parts.next()?];
    if parts.next().is_some()
        || version
            .iter()
            .any(|part| part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()))
    {
        return None;
    }
    Some(version)
}

pub(crate) fn latest_stable(tags: &[String]) -> Option<String> {
    tags.iter()
        .filter(|tag| parse_stable(tag).is_some())
        .max_by(|left, right| compare_tags(left, right))
        .cloned()
}

fn compare_version_parts(left: [&str; 3], right: [&str; 3]) -> Ordering {
    left.into_iter()
        .zip(right)
        .map(|(left, right)| compare_decimal(left, right))
        .find(|ordering| *ordering != Ordering::Equal)
        .unwrap_or(Ordering::Equal)
}

/// Compares two digit strings numerically without parsing them into an integer.
///
/// Once leading zeros are gone, the longer number is the larger one and equal lengths compare
/// correctly byte by byte. A tag with more digits than any integer type holds therefore orders
/// correctly instead of overflowing.
fn compare_decimal(left: &str, right: &str) -> Ordering {
    let left = left.trim_start_matches('0');
    let right = right.trim_start_matches('0');
    left.len().cmp(&right.len()).then_with(|| left.cmp(right))
}

pub(crate) struct OptionalEnvironment {
    metadata: String,
    install_root: PathBuf,
}

impl OptionalEnvironment {
    /// Loads context only when every field used by the legacy `try_load_*_env` helper is valid.
    ///
    /// A directory that is not this template's environment simply supplies no context, so the
    /// command still lists the remote versions. Metadata that cannot be decoded is reported
    /// instead: `versions` must not silently drop the markers of an environment it cannot read.
    pub(crate) fn load(
        template_name: &str,
        require_name: bool,
    ) -> Result<Option<Self>, VersionsError> {
        let Some(metadata) = read_context_metadata(Path::new(".metadata"))? else {
            return Ok(None);
        };
        Ok(Self::from_metadata(metadata, template_name, require_name))
    }

    /// Applies the legacy field requirements; an unmet one means this directory supplies nothing.
    fn from_metadata(metadata: String, template_name: &str, require_name: bool) -> Option<Self> {
        if metadata_get(&metadata, "template")? != template_name {
            return None;
        }
        let root = metadata_get(&metadata, "environment_root")
            .or_else(|| metadata_get(&metadata, "env_root"))?;
        if require_name
            && metadata_get(&metadata, "environment_name")
                .or_else(|| metadata_get(&metadata, "env_name"))
                .is_none()
        {
            return None;
        }
        let install_root = PathBuf::from(metadata_get(&metadata, "install_root")?);
        let current = fs::canonicalize(".").ok()?;
        if root != current.to_string_lossy() {
            return None;
        }

        Some(Self {
            metadata,
            install_root,
        })
    }
}

/// Reads the metadata at `path`, or `None` when the file supplies no context.
fn read_context_metadata(path: &Path) -> Result<Option<String>, VersionsError> {
    if !path.is_file() {
        return Ok(None);
    }
    match read_metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(cause @ ReadMetadataError::InvalidUtf8 { .. }) => {
            Err(VersionsError::ReadMetadata { cause })
        }
        // Ignored by contract: an unreadable file supplies no context, like an absent one.
        Err(ReadMetadataError::Read { .. }) => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error as _;
    use std::fs;

    use super::*;
    use crate::error::Error;
    use crate::text::write_error;

    /// The bytes `write_error` produces for `error`.
    fn written(error: &Error) -> String {
        let mut out = Vec::new();
        write_error(&mut out, error).expect("write to a vector");
        String::from_utf8(out).expect("reports are UTF-8")
    }

    fn tags(tags: &[&str]) -> Vec<String> {
        tags.iter().map(|tag| (*tag).to_owned()).collect()
    }

    #[test]
    fn a_repository_without_stable_tags_is_reported_with_its_component() {
        let result = version_list(
            "engine",
            "oqtopus-team/oqtopus-engine",
            "engine_version",
            tags(&["v2.0.0-rc.1", "nightly"]),
            None,
        );

        let Err(error) = result else {
            panic!("no stable tag must fail");
        };
        assert!(matches!(
            &error,
            VersionsError::NoStableVersions {
                component: "engine",
                repository,
            } if repository == "oqtopus-team/oqtopus-engine"
        ));
        assert_eq!(
            written(&Error::from(error)),
            "Error: no stable versions found for engine.\n"
        );
    }

    #[test]
    fn stable_tags_are_listed_newest_first_without_an_environment() {
        let Ok(outcome) = version_list(
            "engine",
            "oqtopus-team/oqtopus-engine",
            "engine_version",
            tags(&["v1.0.0", "v2.0.0-rc.1", "v1.10.0"]),
            None,
        ) else {
            panic!("stable tags must list");
        };

        assert_eq!(outcome.exit_code(), 0);
        let VersionsOutput::List(list) = outcome.output else {
            panic!("a listing is not usage");
        };
        let listed: Vec<_> = list
            .entries
            .iter()
            .map(|entry| {
                (
                    entry.tag.as_str(),
                    entry.current,
                    entry.installed,
                    entry.remote,
                )
            })
            .collect();
        assert_eq!(
            listed,
            [
                ("v1.10.0", false, false, true),
                ("v1.0.0", false, false, true),
            ]
        );
    }

    #[test]
    fn a_tag_listing_failure_keeps_the_repository_url_and_cause() {
        let repository = "oqtopus-team/oqtopus-engine";
        let error = VersionsError::ListTags {
            repository: repository.to_owned(),
            url: remote_refs_url(repository),
            cause: Box::new(ListTagsError::NoTags {
                repository: repository.to_owned(),
            }),
        };

        assert!(matches!(
            error
                .source()
                .and_then(|source| source.downcast_ref::<Box<ListTagsError>>())
                .map(Box::as_ref),
            Some(ListTagsError::NoTags { .. })
        ));
        let error = Error::from(error);
        assert!(error.hint().is_empty());
        assert_eq!(
            error.to_string(),
            "failed to query GitHub tags API: \
             https://github.com/oqtopus-team/oqtopus-engine.git/info/refs?service=git-upload-pack"
        );
    }

    #[test]
    fn undecodable_metadata_is_reported_with_its_read_error() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(".metadata");
        fs::write(&path, b"template=backend\n\xff\n").unwrap();

        let result = read_context_metadata(&path);

        let Err(error) = result else {
            panic!("invalid UTF-8 must fail");
        };
        assert!(matches!(
            &error,
            VersionsError::ReadMetadata {
                cause: ReadMetadataError::InvalidUtf8 { path: failed, .. },
            } if *failed == path
        ));
        assert!(matches!(
            error
                .source()
                .and_then(|source| source.downcast_ref::<ReadMetadataError>()),
            Some(ReadMetadataError::InvalidUtf8 { .. })
        ));
        assert_eq!(
            written(&Error::from(error)),
            "Error: invalid .metadata: file is not valid UTF-8.\n"
        );
    }

    #[test]
    fn absent_metadata_supplies_no_context() {
        let directory = tempfile::tempdir().unwrap();

        assert!(matches!(
            read_context_metadata(&directory.path().join(".metadata")),
            Ok(None)
        ));
        // A directory named `.metadata` is not a metadata file either.
        assert!(matches!(read_context_metadata(directory.path()), Ok(None)));
    }

    #[test]
    fn orders_branches_then_semver_without_integer_overflow() {
        let mut tags = [
            "v2.0.0",
            "v10.0.0",
            "branch:develop",
            "v999999999999999999999999.0.0",
            "custom",
        ];
        tags.sort_by(|left, right| compare_tags(left, right).reverse());

        assert_eq!(
            tags,
            [
                "branch:develop",
                "v999999999999999999999999.0.0",
                "v10.0.0",
                "v2.0.0",
                "custom",
            ]
        );
    }
}
