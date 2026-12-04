//! Environment overrides that let the characterization suite replace network access and
//! wall-clock time with fixed fixtures.
//!
//! This module, and every call into it, is compiled only with the `test-hooks` feature, so a
//! release binary contains no `OQTOPUS_TEST_*` handling. Even in a test build the overrides stay
//! inert unless `OQTOPUS_TEST_MODE` is set. Callers ask a question through one of the public
//! functions and never read `OQTOPUS_TEST_*` variables themselves.

use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::PathBuf;

/// Returns the value of the test override `name`; unset unless `OQTOPUS_TEST_MODE` is set.
fn var_os(name: &str) -> Option<OsString> {
    std::env::var_os("OQTOPUS_TEST_MODE")?;
    std::env::var_os(name)
}

/// Returns the UTF-8 value of the test override `name`; a non-UTF-8 value is ignored.
fn var(name: &str) -> Option<String> {
    var_os(name)?.into_string().ok()
}

/// A fixture that cannot answer an HTTP request.
#[derive(Debug, thiserror::Error)]
pub(crate) enum FixtureError {
    #[error("the request for {url} does not match the expected URL {expected}")]
    UnexpectedUrl { url: String, expected: String },
    #[error("failed to read the HTTP fixture manifest {}", path.display())]
    ReadManifest {
        path: PathBuf,
        #[source]
        cause: io::Error,
    },
    #[error("the HTTP fixture manifest {} has no entry for {url}", manifest.display())]
    NotInManifest { manifest: PathBuf, url: String },
    #[error("failed to read the HTTP fixture {}", path.display())]
    ReadResponse {
        path: PathBuf,
        #[source]
        cause: io::Error,
    },
}

/// Answers an HTTP request from a fixture, or returns `None` to use the real transport.
///
/// Two hooks exist because commands differ in how many requests they make. The manifest maps
/// several URLs to several responses, for commands that resolve a ref and then download an
/// archive. The single-response hook answers every request with the same bytes, optionally
/// asserting the URL, which is what a one-request command needs.
pub(crate) fn http_fixture(url: &str) -> Option<Result<Vec<u8>, FixtureError>> {
    if let Some(path) = var_os("OQTOPUS_TEST_HTTP_FIXTURE_MANIFEST") {
        return Some(from_manifest(PathBuf::from(path), url));
    }
    let path = var_os("OQTOPUS_TEST_HTTP_RESPONSE_FILE")?;
    if let Some(expected) = var("OQTOPUS_TEST_EXPECTED_HTTP_URL")
        && expected != url
    {
        return Some(Err(FixtureError::UnexpectedUrl {
            url: url.to_owned(),
            expected,
        }));
    }
    Some(read_response(PathBuf::from(path)))
}

fn from_manifest(manifest: PathBuf, url: &str) -> Result<Vec<u8>, FixtureError> {
    let entries = match fs::read_to_string(&manifest) {
        Ok(entries) => entries,
        Err(cause) => {
            return Err(FixtureError::ReadManifest {
                path: manifest,
                cause,
            });
        }
    };
    let fixture = entries.lines().find_map(|line| {
        let (candidate, fixture) = line.split_once('\t')?;
        (candidate == url).then_some(fixture)
    });
    match fixture {
        Some(fixture) => read_response(PathBuf::from(fixture)),
        None => Err(FixtureError::NotInManifest {
            manifest,
            url: url.to_owned(),
        }),
    }
}

fn read_response(path: PathBuf) -> Result<Vec<u8>, FixtureError> {
    fs::read(&path).map_err(|cause| FixtureError::ReadResponse { path, cause })
}

/// Returns the pinned creation timestamp, so snapshots do not differ on every run.
pub(crate) fn created_at() -> Option<String> {
    var("OQTOPUS_TEST_CREATED_AT")
}

#[cfg(test)]
mod tests {
    use std::error::Error as _;

    use super::*;

    #[test]
    fn a_manifest_entry_is_answered_from_its_fixture() {
        let directory = tempfile::tempdir().unwrap();
        let response = directory.path().join("response");
        fs::write(&response, b"refs").unwrap();
        let manifest = directory.path().join("manifest");
        fs::write(
            &manifest,
            format!("https://example.test/refs\t{}\n", response.display()),
        )
        .unwrap();

        assert_eq!(
            from_manifest(manifest, "https://example.test/refs").unwrap(),
            b"refs"
        );
    }

    #[test]
    fn an_unreadable_manifest_keeps_the_io_error() {
        let directory = tempfile::tempdir().unwrap();
        let error =
            from_manifest(directory.path().join("missing"), "https://example.test/").unwrap_err();

        assert!(matches!(error, FixtureError::ReadManifest { .. }));
        assert!(error.source().unwrap().is::<io::Error>());
    }

    #[test]
    fn a_url_missing_from_the_manifest_is_reported() {
        let directory = tempfile::tempdir().unwrap();
        let manifest = directory.path().join("manifest");
        fs::write(&manifest, "https://example.test/other\tresponse\n").unwrap();

        assert!(matches!(
            from_manifest(manifest, "https://example.test/refs"),
            Err(FixtureError::NotInManifest { url, .. }) if url == "https://example.test/refs"
        ));
    }

    #[test]
    fn an_unreadable_fixture_keeps_the_io_error() {
        let directory = tempfile::tempdir().unwrap();
        let manifest = directory.path().join("manifest");
        let missing = directory.path().join("missing");
        fs::write(
            &manifest,
            format!("https://example.test/refs\t{}\n", missing.display()),
        )
        .unwrap();

        let error = from_manifest(manifest, "https://example.test/refs").unwrap_err();
        assert!(matches!(&error, FixtureError::ReadResponse { path, .. } if *path == missing));
        assert!(error.source().unwrap().is::<io::Error>());
    }
}
