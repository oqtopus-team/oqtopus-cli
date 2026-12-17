//! Line-oriented environment metadata and compatibility migrations.

use std::ffi::{CString, OsStr};
use std::fs;
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

/// Failure to read an environment's metadata file as text.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ReadMetadataError {
    /// The file exists but its bytes are not UTF-8.
    ///
    /// Metadata is a UTF-8 text format. Every command that reads it rejects an undecodable file
    /// with this variant instead of interpreting it lossily or silently treating it as absent.
    #[error("invalid .metadata: file is not valid UTF-8.")]
    InvalidUtf8 {
        path: PathBuf,
        #[source]
        cause: io::Error,
    },
    /// The file could not be read for any other reason.
    #[error("failed to read {}: {cause}", path.display())]
    Read {
        path: PathBuf,
        #[source]
        cause: io::Error,
    },
}

/// Failure to rewrite one binding in an environment's metadata file.
///
/// The message is only the cause's text: the caller names what it was updating.
#[derive(Debug, thiserror::Error)]
pub(crate) enum UpdateMetadataError {
    /// The current contents could not be read as UTF-8 text.
    #[error("{cause}")]
    Read {
        path: PathBuf,
        #[source]
        cause: io::Error,
    },
    /// The updated contents could not replace the file.
    #[error("{cause}")]
    Replace {
        path: PathBuf,
        #[source]
        cause: io::Error,
    },
}

/// Reads the metadata file at `path`, rejecting contents that are not UTF-8.
pub(crate) fn read_metadata(path: &Path) -> Result<String, ReadMetadataError> {
    fs::read_to_string(path).map_err(|cause| {
        let path = path.to_owned();
        if cause.kind() == io::ErrorKind::InvalidData {
            ReadMetadataError::InvalidUtf8 { path, cause }
        } else {
            ReadMetadataError::Read { path, cause }
        }
    })
}

/// Returns the first value for `key` from the environment's line-oriented metadata format.
pub(crate) fn metadata_get<'a>(contents: &'a str, key: &str) -> Option<&'a str> {
    // Split only once because metadata values may themselves contain '='.
    contents.lines().find_map(|line| {
        let (candidate, value) = line.split_once('=')?;
        (candidate == key).then_some(value)
    })
}

fn metadata_set(contents: &str, key: &str, value: &str) -> String {
    // Preserve ordering and unknown lines so migrating one key does not rewrite metadata owned by
    // other components.
    let mut found = false;
    let mut updated = String::new();

    for line in contents.split_inclusive('\n') {
        let text = metadata_line_text(line);
        if text
            .split_once('=')
            .is_some_and(|(candidate, _)| candidate == key)
        {
            updated.push_str(key);
            updated.push('=');
            updated.push_str(value);
            if line.ends_with("\r\n") {
                updated.push_str("\r\n");
            } else {
                updated.push('\n');
            }
            found = true;
        } else {
            updated.push_str(line);
        }
    }

    if !found {
        let ending = appended_line_ending(contents);
        if !contents.is_empty() && !contents.ends_with('\n') {
            updated.push_str(ending);
        }
        updated.push_str(key);
        updated.push('=');
        updated.push_str(value);
        updated.push_str(ending);
    }

    updated
}

/// Line ending for a binding appended to `contents`, following its last terminated line.
///
/// An appended binding must not leave a CRLF file with mixed line endings, and a file with no
/// terminated line at all has nothing to follow, so it gets the format's default.
fn appended_line_ending(contents: &str) -> &'static str {
    match contents.rfind('\n') {
        Some(index) if contents[..index].ends_with('\r') => "\r\n",
        _ => "\n",
    }
}

fn metadata_unset(contents: &str, key: &str) -> String {
    let mut updated = String::new();

    for line in contents.split_inclusive('\n') {
        let text = metadata_line_text(line);
        if !text
            .split_once('=')
            .is_some_and(|(candidate, _)| candidate == key)
        {
            updated.push_str(line);
        }
    }

    updated
}

fn metadata_line_text(line: &str) -> &str {
    if let Some(line) = line.strip_suffix("\r\n") {
        line
    } else {
        line.strip_suffix('\n').unwrap_or(line)
    }
}

fn migrate_key(contents: String, old_key: &str, new_key: &str) -> String {
    let Some(value) = metadata_get(&contents, old_key).map(str::to_owned) else {
        return contents;
    };

    let contents = metadata_set(&contents, new_key, &value);
    metadata_unset(&contents, old_key)
}

/// Atomically replaces `path` with newly created, owner-writable contents.
fn replace_file(path: &Path, contents: &str) -> io::Result<()> {
    // Create and sync a randomly named sibling before rename so readers never observe partially
    // migrated metadata and a stale file cannot block a later process that reuses the same PID.
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .unwrap_or_else(|| OsStr::new("oqtopus"))
        .to_string_lossy();
    let mut temporary = tempfile::Builder::new()
        .prefix(&format!(".{file_name}.tmp."))
        .tempfile_in(parent)?;

    temporary.write_all(contents.as_bytes())?;
    temporary.as_file().sync_all()?;
    temporary.persist(path).map_err(|error| error.error)?;
    Ok(())
}

/// Checks write access using the process's real user and group IDs.
///
/// This matches Bash's `[[ -w path ]]` for ordinary invocations where real and effective IDs
/// coincide. Invocations with differing real and effective IDs are outside this check's contract.
fn is_writable(path: &Path) -> bool {
    let Ok(path) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };

    // SAFETY: `path` is a valid, NUL-terminated C string and remains alive for the call.
    unsafe { libc::access(path.as_ptr(), libc::W_OK) == 0 }
}

/// Migrates legacy metadata keys when `path` can be safely rewritten.
///
/// Migration is opportunistic: callers remain usable for read-only environments and should report
/// metadata validation errors rather than failing solely because the compatibility rewrite failed.
pub(crate) fn migrate_metadata_keys(path: &Path) {
    if !is_writable(path) {
        return;
    }

    // Ignored by contract: an unreadable file is left for the caller's validation to report.
    let Ok(contents) = fs::read_to_string(path) else {
        return;
    };
    let migrated = migrate_key(contents.clone(), "env_root", "environment_root");
    let migrated = migrate_key(migrated, "env_name", "environment_name");

    if migrated != contents {
        // Ignored by contract: readers fall back to the pre-migration keys.
        let _ = replace_file(path, &migrated);
    }
}

/// Sets one environment binding while preserving unknown metadata and line order.
pub(crate) fn set_metadata_value(
    path: &Path,
    key: &str,
    value: &str,
) -> Result<(), UpdateMetadataError> {
    update_metadata(path, |contents| metadata_set(contents, key, value))
}

/// Removes one environment binding while preserving every other metadata line.
pub(crate) fn unset_metadata_value(path: &Path, key: &str) -> Result<(), UpdateMetadataError> {
    update_metadata(path, |contents| metadata_unset(contents, key))
}

fn update_metadata(
    path: &Path,
    update: impl FnOnce(&str) -> String,
) -> Result<(), UpdateMetadataError> {
    let contents = fs::read_to_string(path).map_err(|cause| UpdateMetadataError::Read {
        path: path.to_owned(),
        cause,
    })?;
    replace_file(path, &update(&contents)).map_err(|cause| UpdateMetadataError::Replace {
        path: path.to_owned(),
        cause,
    })
}

#[cfg(test)]
mod tests {
    use std::error::Error as _;
    use std::fs;
    use std::io;

    use super::{
        ReadMetadataError, UpdateMetadataError, metadata_set, metadata_unset, read_metadata,
        set_metadata_value, unset_metadata_value,
    };

    fn io_kind(error: &dyn std::error::Error) -> Option<io::ErrorKind> {
        error
            .source()
            .and_then(|cause| cause.downcast_ref::<io::Error>())
            .map(io::Error::kind)
    }

    #[test]
    fn reading_metadata_that_is_not_utf8_is_its_own_failure() {
        let directory = tempfile::tempdir().expect("create temporary directory");
        let path = directory.path().join(".metadata");
        fs::write(&path, b"unknown=\xff\n").expect("write metadata");

        let result = read_metadata(&path);

        assert!(matches!(
            &result,
            Err(ReadMetadataError::InvalidUtf8 { path: failed, .. }) if *failed == path
        ));
        let error = result.expect_err("invalid UTF-8 was decoded");
        assert_eq!(io_kind(&error), Some(io::ErrorKind::InvalidData));
    }

    #[test]
    fn other_read_failures_keep_the_path_and_cause() {
        let directory = tempfile::tempdir().expect("create temporary directory");

        let result = read_metadata(directory.path());

        assert!(matches!(
            &result,
            Err(ReadMetadataError::Read { path, .. }) if path == directory.path()
        ));
        assert!(io_kind(&result.expect_err("a directory was read")).is_some());
    }

    #[test]
    fn updating_missing_metadata_reports_the_read_and_its_cause() {
        let directory = tempfile::tempdir().expect("create temporary directory");
        let path = directory.path().join(".metadata");

        let set = set_metadata_value(&path, "engine_version", "v1.2.3");
        let unset = unset_metadata_value(&path, "engine_version");

        for result in [set, unset] {
            assert!(matches!(
                &result,
                Err(UpdateMetadataError::Read { path: failed, .. }) if *failed == path
            ));
            let error = result.expect_err("missing metadata was updated");
            assert_eq!(io_kind(&error), Some(io::ErrorKind::NotFound));
            // The caller names the update; the message is the cause's text alone.
            assert_eq!(
                error.to_string(),
                error.source().map(ToString::to_string).unwrap_or_default()
            );
        }
    }

    #[test]
    fn updating_metadata_preserves_other_lines() {
        let directory = tempfile::tempdir().expect("create temporary directory");
        let path = directory.path().join(".metadata");
        fs::write(&path, "template=backend\r\nunknown=東京\r\n").expect("write metadata");

        set_metadata_value(&path, "engine_version", "v1.2.3").expect("set binding");
        unset_metadata_value(&path, "unknown").expect("unset binding");

        assert_eq!(
            fs::read_to_string(&path).expect("read metadata"),
            "template=backend\r\nengine_version=v1.2.3\r\n"
        );
    }

    #[test]
    fn binding_updates_preserve_utf8_unknown_lines_and_line_endings() {
        let contents = "template=backend\r\nunknown=東京\r\nengine_version=old\r\n";
        let updated = metadata_set(contents, "engine_version", "v1.2.3");
        assert_eq!(
            updated,
            "template=backend\r\nunknown=東京\r\nengine_version=v1.2.3\r\n"
        );
        assert_eq!(
            metadata_unset(&updated, "engine_version"),
            "template=backend\r\nunknown=東京\r\n"
        );
    }

    #[test]
    fn setting_a_binding_in_empty_metadata_does_not_add_a_blank_line() {
        assert_eq!(
            metadata_set("", "engine_version", "v1.2.3"),
            "engine_version=v1.2.3\n"
        );
    }

    #[test]
    fn appending_a_binding_separates_an_unterminated_unknown_line() {
        assert_eq!(
            metadata_set("unknown=café", "engine_version", "v1.2.3"),
            "unknown=café\nengine_version=v1.2.3\n"
        );
    }

    #[test]
    fn appending_a_binding_follows_crlf_line_endings() {
        assert_eq!(
            metadata_set("template=backend\r\n", "engine_version", "v1.2.3"),
            "template=backend\r\nengine_version=v1.2.3\r\n"
        );
        assert_eq!(
            metadata_set("template=backend\r\nunknown=1", "engine_version", "v1.2.3"),
            "template=backend\r\nunknown=1\r\nengine_version=v1.2.3\r\n"
        );
    }
}
