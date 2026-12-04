//! HTTPS transport and Git smart-HTTP ref discovery shared by commands that read remote
//! repositories.
//!
//! Requests trust the operating system's certificate store and honor the proxy variables curl
//! reads, so networks with a private CA or an egress proxy work as they did with curl.
//!
//! Each operation returns its own error type: [`FetchError`] for one HTTPS download,
//! [`ProxyError`] for an unusable proxy variable, and [`ListTagsError`] and
//! [`ResolveBranchError`] for ref discovery. Proxy errors name the variable, never its value,
//! because the value may carry credentials.

use std::env;
use std::io::{self, Read};
use std::str::Utf8Error;

use percent_encoding::percent_decode_str;
use ureq::http::Uri;
use ureq::http::uri::InvalidUri;
use ureq::tls::{RootCerts, TlsConfig};
use ureq::{Agent, Proxy, ProxyProtocol};

const GITHUB_BASE_URL: &str = "https://github.com";

/// A failed HTTPS download.
#[derive(Debug, thiserror::Error)]
pub(crate) enum FetchError {
    /// The proxy variable selected for HTTPS cannot be used.
    #[error("failed to configure the proxy for {url}")]
    Proxy {
        url: String,
        #[source]
        cause: ProxyError,
    },
    /// The request did not produce a response: DNS, connection, TLS, proxy, or protocol failure.
    #[error("request to {url} failed")]
    Request {
        url: String,
        #[source]
        cause: Box<ureq::Error>,
    },
    /// The server answered with an unsuccessful HTTP status.
    #[error("{url} returned HTTP status {status}")]
    Status { url: String, status: u16 },
    /// The response body could not be read to the end.
    #[error("failed to read the response body from {url}")]
    ReadBody {
        url: String,
        #[source]
        cause: io::Error,
    },
    /// A test fixture stood in for the request and could not answer it.
    #[cfg(feature = "test-hooks")]
    #[error("the HTTP test fixture for {url} failed")]
    Fixture {
        url: String,
        #[source]
        cause: Box<crate::test_hooks::FixtureError>,
    },
}

/// A proxy variable that cannot be turned into a proxy configuration.
///
/// `variable` is the name of the variable that was selected, such as `https_proxy`. The value is
/// deliberately not kept, since it may contain credentials.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ProxyError {
    #[error("{variable} is not a valid proxy URL")]
    InvalidUrl {
        variable: &'static str,
        #[source]
        cause: InvalidUri,
    },
    #[error("{variable} names an unsupported proxy protocol")]
    UnsupportedProtocol {
        variable: &'static str,
        #[source]
        cause: Box<ureq::Error>,
    },
    #[error("{variable} does not name a proxy host")]
    MissingHost { variable: &'static str },
    #[error("the credentials in {variable} are not valid UTF-8 after percent-decoding")]
    CredentialsNotUtf8 {
        variable: &'static str,
        #[source]
        cause: Utf8Error,
    },
    #[error("the proxy settings from {variable} were rejected")]
    Rejected {
        variable: &'static str,
        #[source]
        cause: Box<ureq::Error>,
    },
    /// HTTP Basic authentication joins the fields with ':', so the username cannot hold one.
    #[error("the proxy username in {variable} contains ':', which HTTP proxies cannot accept")]
    UsernameColon { variable: &'static str },
    /// SOCKS5 sends each field after a one-byte length and forbids empty fields (RFC 1929).
    #[error("the SOCKS5 username and password in {variable} must each be 1 to 255 bytes")]
    SocksCredentialLength { variable: &'static str },
}

/// A failure to list the tags a repository advertises.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ListTagsError {
    #[error("failed to fetch the refs of {repository}")]
    FetchRefs {
        repository: String,
        #[source]
        cause: FetchError,
    },
    #[error("{repository} advertises no tags")]
    NoTags { repository: String },
}

/// A failure to resolve a branch of a repository to its commit.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ResolveBranchError {
    #[error("failed to fetch the refs of {repository}")]
    FetchRefs {
        repository: String,
        branch: String,
        #[source]
        cause: FetchError,
    },
    #[error("{repository} has no branch '{branch}'")]
    NotFound { repository: String, branch: String },
}

pub(crate) fn remote_refs_url(repository: &str) -> String {
    format!("{GITHUB_BASE_URL}/{repository}.git/info/refs?service=git-upload-pack")
}

pub(crate) fn fetch_remote_tags(repository: &str) -> Result<Vec<String>, ListTagsError> {
    let advertisement =
        fetch_url(&remote_refs_url(repository)).map_err(|cause| ListTagsError::FetchRefs {
            repository: repository.to_owned(),
            cause,
        })?;
    advertised_tags(repository, &advertisement)
}

/// Returns the sorted, deduplicated tag names in `advertisement`; finding none is an error.
fn advertised_tags(repository: &str, advertisement: &[u8]) -> Result<Vec<String>, ListTagsError> {
    let mut tags = parse_remote_refs(advertisement)
        .into_iter()
        .filter_map(|(_, reference)| reference.strip_prefix("refs/tags/").map(str::to_owned))
        // Git advertises an annotated tag twice: once as the tag object and once as `<tag>^{}`,
        // the commit it points at. Keep only the tag name itself.
        .filter(|tag| !tag.ends_with("^{}"))
        .collect::<Vec<_>>();
    tags.sort();
    tags.dedup();
    if tags.is_empty() {
        return Err(ListTagsError::NoTags {
            repository: repository.to_owned(),
        });
    }
    Ok(tags)
}

pub(crate) fn resolve_branch_commit(
    repository: &str,
    branch: &str,
) -> Result<String, ResolveBranchError> {
    let advertisement =
        fetch_url(&remote_refs_url(repository)).map_err(|cause| ResolveBranchError::FetchRefs {
            repository: repository.to_owned(),
            branch: branch.to_owned(),
            cause,
        })?;
    branch_commit(repository, branch, &advertisement)
}

/// Returns the commit `advertisement` lists for `branch`.
fn branch_commit(
    repository: &str,
    branch: &str,
    advertisement: &[u8],
) -> Result<String, ResolveBranchError> {
    let expected = format!("refs/heads/{branch}");
    parse_remote_refs(advertisement)
        .into_iter()
        .find_map(|(sha, reference)| (reference == expected).then_some(sha))
        .ok_or_else(|| ResolveBranchError::NotFound {
            repository: repository.to_owned(),
            branch: branch.to_owned(),
        })
}

pub(crate) fn fetch_url(url: &str) -> Result<Vec<u8>, FetchError> {
    #[cfg(feature = "test-hooks")]
    if let Some(fixture) = crate::test_hooks::http_fixture(url) {
        return fixture.map_err(|cause| FetchError::Fixture {
            url: url.to_owned(),
            cause: Box::new(cause),
        });
    }
    let agent = agent().map_err(|cause| FetchError::Proxy {
        url: url.to_owned(),
        cause,
    })?;
    fetch_with(&agent, url)
}

/// Downloads `url` through `agent`, which turns an unsuccessful status into an error.
fn fetch_with(agent: &Agent, url: &str) -> Result<Vec<u8>, FetchError> {
    let mut response = agent.get(url).call().map_err(|cause| match cause {
        ureq::Error::StatusCode(status) => FetchError::Status {
            url: url.to_owned(),
            status,
        },
        cause => FetchError::Request {
            url: url.to_owned(),
            cause: Box::new(cause),
        },
    })?;
    let mut body = Vec::new();
    response
        .body_mut()
        .as_reader()
        .read_to_end(&mut body)
        .map_err(|cause| FetchError::ReadBody {
            url: url.to_owned(),
            cause,
        })?;
    Ok(body)
}

fn agent() -> Result<Agent, ProxyError> {
    let proxy = https_proxy(|name| env::var(name).ok())?;
    Ok(Agent::config_builder()
        .tls_config(
            TlsConfig::builder()
                .root_certs(RootCerts::PlatformVerifier)
                .build(),
        )
        .proxy(proxy)
        .build()
        .new_agent())
}

/// Selects the proxy for HTTPS requests from the variables curl reads, in curl's order.
///
/// Every URL this CLI fetches, including redirect targets, is HTTPS, so `http_proxy` never
/// applies. Empty variables count as unset, and an unparsable proxy fails the request rather
/// than silently connecting directly.
fn https_proxy(var: impl Fn(&str) -> Option<String>) -> Result<Option<Proxy>, ProxyError> {
    let set = |name: &str| var(name).filter(|value| !value.is_empty());
    let Some((variable, spec)) = ["https_proxy", "HTTPS_PROXY", "all_proxy", "ALL_PROXY"]
        .into_iter()
        .find_map(|name| set(name).map(|value| (name, value)))
    else {
        return Ok(None);
    };
    let no_proxy = set("no_proxy")
        .or_else(|| set("NO_PROXY"))
        .unwrap_or_default();

    let with_scheme = if spec.contains("://") {
        spec
    } else {
        format!("http://{spec}")
    };
    let uri = with_scheme
        .parse::<Uri>()
        .map_err(|cause| ProxyError::InvalidUrl { variable, cause })?;
    let protocol =
        ProxyProtocol::try_from(uri.scheme_str().unwrap_or("http")).map_err(|cause| {
            ProxyError::UnsupportedProtocol {
                variable,
                cause: Box::new(cause),
            }
        })?;
    let authority = uri
        .authority()
        .ok_or(ProxyError::MissingHost { variable })?;
    // curl defaults every proxy protocol to 1080; ureq defaults HTTP(S) to 80/443.
    let mut builder = Proxy::builder(protocol)
        .host(authority.host())
        .port(authority.port_u16().unwrap_or(1080));
    // ureq's builder takes decoded credentials and encodes them itself, so decode the URL
    // userinfo here. Split before decoding; a literal '+' stays '+' as required for URI
    // userinfo.
    if let Some((userinfo, _)) = authority.as_str().rsplit_once('@') {
        let (username, password) = userinfo
            .split_once(':')
            .map_or((userinfo, None), |(username, password)| {
                (username, Some(password))
            });
        let username = percent_decode_str(username)
            .decode_utf8()
            .map_err(|cause| ProxyError::CredentialsNotUtf8 { variable, cause })?;
        // HTTP Basic joins both fields with ':', so a ':' in the username cannot be
        // represented. SOCKS5 transmits the fields separately and accepts it.
        if matches!(protocol, ProxyProtocol::Http | ProxyProtocol::Https) && username.contains(':')
        {
            return Err(ProxyError::UsernameColon { variable });
        }
        let password = password
            .map(|password| percent_decode_str(password).decode_utf8())
            .transpose()
            .map_err(|cause| ProxyError::CredentialsNotUtf8 { variable, cause })?;
        // RFC 1929 sends each SOCKS5 field after a one-byte length and forbids empty
        // fields, and ureq sends a missing password as empty. Such settings could never
        // authenticate, so reject them here instead of at the first connection.
        if matches!(protocol, ProxyProtocol::Socks5 | ProxyProtocol::Socks5h) {
            let valid = |field: &str| (1..=255).contains(&field.len());
            if !valid(&username) || !password.as_deref().is_some_and(valid) {
                return Err(ProxyError::SocksCredentialLength { variable });
            }
        }
        builder = builder.username(&username);
        if let Some(password) = password {
            builder = builder.password(&password);
        }
    }
    // curl trims each entry and treats `example.com` and `.example.com` alike, matching the
    // domain and every subdomain. ureq matches a bare name exactly and a dotted one as a suffix
    // only, so each entry is registered in both forms.
    for entry in no_proxy
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
    {
        if entry == "*" {
            builder = builder.no_proxy(entry);
            continue;
        }
        let domain = entry.trim_start_matches('.');
        builder = builder.no_proxy(domain).no_proxy(&format!(".{domain}"));
    }
    builder
        .build()
        .map(Some)
        .map_err(|cause| ProxyError::Rejected {
            variable,
            cause: Box::new(cause),
        })
}

/// Extracts `(sha, reference)` pairs from a git smart-HTTP advertisement.
///
/// The advertisement is scanned for `<40 hex digits> refs/...` rather than decoded as pkt-lines.
/// Only the ref names matter here, and scanning tolerates the framing variations that appear
/// around the first ref: a pkt-line length prefix, the `service=git-upload-pack` header, and the
/// NUL-separated capability list. A 40-digit hexadecimal prefix is specific enough that no other
/// part of the advertisement matches it.
fn parse_remote_refs(advertisement: &[u8]) -> Vec<(String, String)> {
    let mut refs = Vec::new();
    let marker = b" refs/";

    for marker_start in find_all(advertisement, marker) {
        // A SHA-1 object name is 40 hexadecimal digits, and it ends where the marker's space
        // begins.
        if marker_start < 40
            || !advertisement[marker_start - 40..marker_start]
                .iter()
                .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
        {
            continue;
        }
        // Skip the marker's leading space; the reference itself starts at `refs/`.
        let reference_start = marker_start + 1;
        // A ref name ends at the next separator: a newline between entries, or the NUL that
        // introduces the capability list on the first one.
        let reference_end = advertisement[reference_start..]
            .iter()
            .position(|byte| byte.is_ascii_whitespace() || byte.is_ascii_control())
            .map_or(advertisement.len(), |offset| reference_start + offset);
        let Ok(reference) = std::str::from_utf8(&advertisement[reference_start..reference_end])
        else {
            continue;
        };
        let Ok(sha) = std::str::from_utf8(&advertisement[marker_start - 40..marker_start]) else {
            continue;
        };
        refs.push((sha.to_owned(), reference.to_owned()));
    }

    refs
}

fn find_all<'a>(haystack: &'a [u8], needle: &'a [u8]) -> impl Iterator<Item = usize> + 'a {
    haystack
        .windows(needle.len())
        .enumerate()
        .filter_map(move |(index, window)| (window == needle).then_some(index))
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;
    use base64::prelude::BASE64_STANDARD;
    use std::error::Error as _;
    use std::sync::{Arc, Mutex};
    use ureq::config::Config;
    use ureq::http::Uri;
    use ureq::unversioned::resolver::{ResolvedSocketAddrs, Resolver};
    use ureq::unversioned::transport::{
        Buffers, ConnectProxyConnector, ConnectionDetails, Connector, LazyBuffers, NextTimeout,
        Transport,
    };
    use ureq::{Agent, Error, ProxyProtocol};

    fn proxy_for(vars: &[(&str, &str)]) -> Result<Option<ureq::Proxy>, ProxyError> {
        https_proxy(|name| {
            vars.iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| (*value).to_owned())
        })
    }

    fn bypasses(proxy: &ureq::Proxy, host: &str) -> bool {
        proxy.is_no_proxy(&format!("https://{host}/").parse::<Uri>().unwrap())
    }

    #[test]
    fn proxy_selection_follows_curl_precedence_for_https() {
        assert!(proxy_for(&[]).unwrap().is_none());
        // curl never uses http_proxy for an HTTPS URL.
        assert!(
            proxy_for(&[("http_proxy", "h:1"), ("HTTP_PROXY", "h:1")])
                .unwrap()
                .is_none()
        );
        assert!(proxy_for(&[("https_proxy", "")]).unwrap().is_none());

        let host = |vars: &[(&str, &str)]| proxy_for(vars).unwrap().unwrap().host().to_owned();
        assert_eq!(
            host(&[("https_proxy", "lower"), ("HTTPS_PROXY", "upper")]),
            "lower"
        );
        assert_eq!(
            host(&[("HTTPS_PROXY", "specific"), ("all_proxy", "all")]),
            "specific"
        );
        assert_eq!(host(&[("https_proxy", ""), ("ALL_PROXY", "all")]), "all");
    }

    #[test]
    fn proxy_specification_matches_curl_defaults() {
        let proxy = proxy_for(&[("https_proxy", "user:p%40ss@proxy.example:3128")])
            .unwrap()
            .unwrap();
        assert_eq!(proxy.protocol(), ProxyProtocol::Http);
        assert_eq!(proxy.host(), "proxy.example");
        assert_eq!(proxy.port(), 3128);
        assert_eq!(proxy.username(), Some("user"));
        assert_eq!(proxy.password(), Some("p@ss"));

        let socks = proxy_for(&[("ALL_PROXY", "socks5h://gateway:1080")])
            .unwrap()
            .unwrap();
        assert_eq!(socks.protocol(), ProxyProtocol::Socks5h);
        assert_eq!(socks.port(), 1080);

        assert!(matches!(
            proxy_for(&[("https_proxy", "ftp://proxy.example")]),
            Err(ProxyError::UnsupportedProtocol {
                variable: "https_proxy",
                ..
            })
        ));
    }

    #[test]
    fn proxy_ports_follow_curl_defaults_and_explicit_settings() {
        for scheme in [
            "",
            "http://",
            "https://",
            "socks4://",
            "socks4a://",
            "socks5://",
            "socks5h://",
        ] {
            for (suffix, expected) in [("", 1080), (":3128", 3128), (":80", 80), (":443", 443)] {
                let spec = format!("{scheme}proxy.example{suffix}");
                for variable in ["https_proxy", "HTTPS_PROXY", "all_proxy", "ALL_PROXY"] {
                    let proxy = proxy_for(&[(variable, &spec)]).unwrap().unwrap();
                    assert_eq!(proxy.port(), expected, "{variable}={spec}");
                }
            }
        }
    }

    #[test]
    fn connect_authentication_uses_decoded_credentials() {
        for (userinfo, expected) in [
            ("user:p%40ss", "user:p@ss"),
            ("u%40ser:p%25ss", "u@ser:p%ss"),
            ("user:p%3ass", "user:p:ss"),
            ("user:p+ss", "user:p+ss"),
            ("user:p%2540ss", "user:p%40ss"),
            ("u%40ser", "u@ser:"),
            ("user:p%2fss", "user:p/ss"),
            ("user:p%20ss", "user:p ss"),
            ("user:p%C3%A9ss", "user:p\u{e9}ss"),
            ("user:p%3fss", "user:p?ss"),
            ("user:p%23ss", "user:p#ss"),
            ("user:p%40proxy.invalid", "user:p@proxy.invalid"),
        ] {
            let spec = format!("http://{userinfo}@proxy.example:3128");
            let proxy = proxy_for(&[("https_proxy", &spec)]).unwrap().unwrap();
            let request = Arc::new(Mutex::new(Vec::new()));
            let connector = ConnectProxyConnector::default().chain(ProxyFixture(request.clone()));
            let agent = Agent::with_parts(
                Agent::config_builder().proxy(Some(proxy)).build(),
                connector,
                ProxyFixture(request.clone()),
            );
            // A fixed 407 ends the CONNECT exchange before TLS. The real ureq connector
            // generates the authentication header; neither sockets nor DNS are involved.
            assert!(matches!(
                agent.get("https://github.com/").call(),
                Err(Error::ConnectProxyFailed(_))
            ));
            let request = String::from_utf8(request.lock().unwrap().clone()).unwrap();
            assert!(request.starts_with("CONNECT github.com:443 HTTP/1.1\r\n"));
            let credentials = request
                .lines()
                .find_map(|line| line.strip_prefix("Proxy-Authorization: Basic "))
                .expect("CONNECT must carry proxy authentication");
            assert_eq!(
                BASE64_STANDARD.decode(credentials).unwrap(),
                expected.as_bytes()
            );
        }
    }

    #[test]
    fn proxy_credentials_reject_invalid_utf8() {
        for userinfo in ["%ff:pass", "user:%ff"] {
            let spec = format!("http://{userinfo}@proxy.example:3128");
            let error = proxy_for(&[("https_proxy", &spec)]).unwrap_err();
            assert!(matches!(
                error,
                ProxyError::CredentialsNotUtf8 {
                    variable: "https_proxy",
                    ..
                }
            ));
            assert!(error.source().unwrap().is::<Utf8Error>());
        }
    }

    #[test]
    fn decoded_credentials_never_change_the_proxy_endpoint() {
        for scheme in ["http", "https", "socks5", "socks5h"] {
            for (userinfo, password) in [
                ("user:p%2fss", "p/ss"),
                ("user:p%3fss", "p?ss"),
                ("user:p%23ss", "p#ss"),
                ("user:p%20ss", "p ss"),
                ("user:p%40proxy.invalid", "p@proxy.invalid"),
                ("user:p%C3%A9ss", "p\u{e9}ss"),
                ("user:p%3Ass", "p:ss"),
                ("user:p:ss", "p:ss"),
            ] {
                let spec = format!("{scheme}://{userinfo}@proxy.example:3128");
                let proxy = proxy_for(&[("https_proxy", &spec)]).unwrap().unwrap();
                assert_eq!(proxy.host(), "proxy.example", "{spec}");
                assert_eq!(proxy.port(), 3128, "{spec}");
                assert_eq!(proxy.username(), Some("user"), "{spec}");
                assert_eq!(proxy.password(), Some(password), "{spec}");
            }
        }
    }

    #[test]
    fn socks_credentials_preserve_each_decoded_field() {
        for scheme in ["socks5", "socks5h"] {
            for (userinfo, username, password) in [
                ("u%40ser:p%40ss", "u@ser", "p@ss"),
                ("user:p%25ss", "user", "p%ss"),
                ("user:p%2540ss", "user", "p%40ss"),
                ("user:p+ss", "user", "p+ss"),
                ("u%3Aser:pass", "u:ser", "pass"),
            ] {
                let spec = format!("{scheme}://{userinfo}@proxy.example:3128");
                let proxy = proxy_for(&[("https_proxy", &spec)]).unwrap().unwrap();
                assert_eq!(proxy.username(), Some(username), "{spec}");
                assert_eq!(proxy.password(), Some(password), "{spec}");
            }
        }
    }

    #[test]
    fn socks_credentials_reject_fields_that_cannot_authenticate() {
        let long = "x".repeat(256);
        let max = "x".repeat(255);
        // A multi-byte character counts by its encoded length.
        let long_multibyte = "%C3%A9".repeat(128);
        for scheme in ["socks5", "socks5h"] {
            for userinfo in [
                "u%40ser".to_owned(),
                "u%3Aser".to_owned(),
                "user:".to_owned(),
                ":pass".to_owned(),
                format!("{long}:pass"),
                format!("user:{long}"),
                format!("user:{long_multibyte}"),
            ] {
                let spec = format!("{scheme}://{userinfo}@proxy.example:3128");
                assert!(
                    matches!(
                        proxy_for(&[("https_proxy", &spec)]),
                        Err(ProxyError::SocksCredentialLength {
                            variable: "https_proxy"
                        })
                    ),
                    "{spec}"
                );
            }
            let spec = format!("{scheme}://{max}:{max}@proxy.example:3128");
            let proxy = proxy_for(&[("https_proxy", &spec)]).unwrap().unwrap();
            assert_eq!(proxy.username(), Some(max.as_str()));
            assert_eq!(proxy.password(), Some(max.as_str()));
        }
    }

    #[test]
    fn basic_auth_rejects_a_colon_in_the_decoded_username() {
        for scheme in ["http", "https"] {
            let spec = format!("{scheme}://u%3Aser:pass@proxy.example:3128");
            assert!(matches!(
                proxy_for(&[("https_proxy", &spec)]),
                Err(ProxyError::UsernameColon {
                    variable: "https_proxy"
                })
            ));
        }
    }

    /// Supplies the proxy exchange in memory, while ureq constructs the CONNECT request.
    #[derive(Debug)]
    struct ProxyFixture(Arc<Mutex<Vec<u8>>>);

    impl Resolver for ProxyFixture {
        fn resolve(
            &self,
            uri: &Uri,
            _: &Config,
            _: NextTimeout,
        ) -> Result<ResolvedSocketAddrs, Error> {
            let mut addresses = self.empty();
            addresses.push(([127, 0, 0, 1], uri.port_u16().unwrap_or(443)).into());
            Ok(addresses)
        }
    }

    impl<In: Transport> Connector<In> for ProxyFixture {
        type Out = Box<dyn Transport>;

        fn connect(
            &self,
            details: &ConnectionDetails,
            chained: Option<In>,
        ) -> Result<Option<Self::Out>, Error> {
            if let Some(transport) = chained {
                return Ok(Some(transport.boxed()));
            }
            assert_eq!(details.uri.host(), Some("proxy.example"));
            assert_eq!(details.uri.port_u16(), Some(3128));
            Ok(Some(
                ProxyTransport {
                    request: self.0.clone(),
                    buffers: LazyBuffers::new(1024, 1024),
                }
                .boxed(),
            ))
        }
    }

    #[derive(Debug)]
    struct ProxyTransport {
        request: Arc<Mutex<Vec<u8>>>,
        buffers: LazyBuffers,
    }

    impl Transport for ProxyTransport {
        fn buffers(&mut self) -> &mut dyn Buffers {
            &mut self.buffers
        }

        fn transmit_output(&mut self, amount: usize, _: NextTimeout) -> Result<(), Error> {
            self.request
                .lock()
                .unwrap()
                .extend_from_slice(&self.buffers.output()[..amount]);
            Ok(())
        }

        fn await_input(&mut self, _: NextTimeout) -> Result<bool, Error> {
            let response =
                b"HTTP/1.1 407 Proxy Authentication Required\r\nContent-Length: 0\r\n\r\n";
            self.buffers.input_append_buf()[..response.len()].copy_from_slice(response);
            self.buffers.input_appended(response.len());
            Ok(true)
        }

        fn is_open(&mut self) -> bool {
            true
        }
    }

    #[test]
    fn no_proxy_matches_domains_like_curl() {
        let proxy = proxy_for(&[
            ("https_proxy", "proxy.example:3128"),
            ("NO_PROXY", " github.com , .internal,localhost"),
        ])
        .unwrap()
        .unwrap();
        assert!(bypasses(&proxy, "github.com"));
        assert!(bypasses(&proxy, "codeload.github.com"));
        assert!(bypasses(&proxy, "internal"));
        assert!(bypasses(&proxy, "a.b.internal"));
        assert!(bypasses(&proxy, "localhost"));
        assert!(!bypasses(&proxy, "notgithub.com"));
        assert!(!bypasses(&proxy, "objects.githubusercontent.com"));

        let lowercase_wins = proxy_for(&[
            ("https_proxy", "proxy.example"),
            ("no_proxy", "a.example"),
            ("NO_PROXY", "*"),
        ])
        .unwrap()
        .unwrap();
        assert!(!bypasses(&lowercase_wins, "github.com"));

        let all = proxy_for(&[("https_proxy", "proxy.example"), ("no_proxy", "*")])
            .unwrap()
            .unwrap();
        assert!(bypasses(&all, "github.com"));
    }

    #[test]
    fn parses_unpeeled_tag_refs() {
        let refs = b"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa refs/tags/v1.2.3\0capability\n\
bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb refs/tags/v2.0.0^{}\n\
cccccccccccccccccccccccccccccccccccccccc refs/tags/v2.0.0-rc.1\n";

        assert_eq!(
            parse_remote_refs(refs),
            [
                (
                    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned(),
                    "refs/tags/v1.2.3".to_owned()
                ),
                (
                    "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_owned(),
                    "refs/tags/v2.0.0^{}".to_owned()
                ),
                (
                    "cccccccccccccccccccccccccccccccccccccccc".to_owned(),
                    "refs/tags/v2.0.0-rc.1".to_owned()
                ),
            ]
        );
    }

    #[test]
    fn proxy_errors_name_the_selected_variable_without_its_value() {
        for variable in ["https_proxy", "HTTPS_PROXY", "all_proxy", "ALL_PROXY"] {
            for spec in [
                "ftp://user:secret@proxy.example",
                "http://user:secret%ff@proxy.example",
                "http://u%3Auser:secret@proxy.example",
                "socks5://user@proxy.example",
                "http://user:secret@proxy example",
            ] {
                let error = proxy_for(&[(variable, spec)]).unwrap_err();
                let named = match &error {
                    ProxyError::InvalidUrl { variable, .. }
                    | ProxyError::UnsupportedProtocol { variable, .. }
                    | ProxyError::MissingHost { variable }
                    | ProxyError::CredentialsNotUtf8 { variable, .. }
                    | ProxyError::Rejected { variable, .. }
                    | ProxyError::UsernameColon { variable }
                    | ProxyError::SocksCredentialLength { variable } => *variable,
                };
                assert_eq!(named, variable, "{spec}");
                let mut text = error.to_string();
                let mut cause = error.source();
                while let Some(source) = cause {
                    text.push_str(&source.to_string());
                    cause = source.source();
                }
                assert!(!text.contains("secret"), "{spec}: {text}");
                assert!(!text.contains("proxy.example"), "{spec}: {text}");
            }
        }
    }

    #[test]
    fn an_unparsable_proxy_keeps_the_uri_error() {
        let error = proxy_for(&[("all_proxy", "proxy example:3128")]).unwrap_err();
        assert!(matches!(
            error,
            ProxyError::InvalidUrl {
                variable: "all_proxy",
                ..
            }
        ));
        assert!(error.source().unwrap().is::<InvalidUri>());
    }

    #[test]
    fn an_unsupported_proxy_protocol_keeps_the_ureq_error() {
        let error = proxy_for(&[("HTTPS_PROXY", "ftp://proxy.example")]).unwrap_err();
        assert!(matches!(
            error,
            ProxyError::UnsupportedProtocol {
                variable: "HTTPS_PROXY",
                ..
            }
        ));
        assert!(matches!(
            error
                .source()
                .unwrap()
                .downcast_ref::<Box<Error>>()
                .map(|cause| &**cause),
            Some(Error::InvalidProxyUrl)
        ));
    }

    #[test]
    fn an_unusable_proxy_fails_the_fetch_with_its_cause() {
        let cause = proxy_for(&[("https_proxy", "ftp://proxy.example")]).unwrap_err();
        let error = FetchError::Proxy {
            url: "https://github.com/".to_owned(),
            cause,
        };
        assert!(matches!(
            error.source().unwrap().downcast_ref::<ProxyError>(),
            Some(ProxyError::UnsupportedProtocol {
                variable: "https_proxy",
                ..
            })
        ));
    }

    /// Fetches `url` from an agent whose only connection answers with `response`.
    fn fetch_from(response: &'static [u8], url: &str) -> Result<Vec<u8>, FetchError> {
        let agent = Agent::with_parts(
            Agent::config_builder().build(),
            ResponseFixture(response),
            ResponseFixture(response),
        );
        fetch_with(&agent, url)
    }

    #[test]
    fn fetch_returns_the_body_of_a_successful_response() {
        let body = fetch_from(
            b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nrefs",
            "http://fixture.example/refs",
        )
        .unwrap();
        assert_eq!(body, b"refs");
    }

    #[test]
    fn an_unsuccessful_status_is_its_own_variant() {
        let error = fetch_from(
            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n",
            "http://fixture.example/missing",
        )
        .unwrap_err();
        assert!(matches!(
            &error,
            FetchError::Status { url, status: 404 } if url == "http://fixture.example/missing"
        ));
    }

    #[test]
    fn a_failed_request_keeps_the_ureq_error() {
        let error =
            fetch_from(b"not an HTTP response\r\n\r\n", "http://fixture.example/").unwrap_err();
        assert!(matches!(
            &error,
            FetchError::Request { url, .. } if url == "http://fixture.example/"
        ));
        assert!(error.source().unwrap().is::<Box<Error>>());
    }

    #[test]
    fn a_truncated_body_keeps_the_read_error() {
        let error = fetch_from(
            b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nrefs",
            "http://fixture.example/refs",
        )
        .unwrap_err();
        assert!(matches!(
            &error,
            FetchError::ReadBody { url, .. } if url == "http://fixture.example/refs"
        ));
        assert!(error.source().unwrap().is::<io::Error>());
    }

    #[test]
    fn a_repository_without_tags_is_reported() {
        let refs = b"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa refs/heads/main\0capability\n";
        assert!(matches!(
            advertised_tags("org/repo", refs),
            Err(ListTagsError::NoTags { repository }) if repository == "org/repo"
        ));
    }

    #[test]
    fn tags_are_sorted_deduplicated_and_unpeeled() {
        let refs = b"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa refs/tags/v2.0.0\0capability\n\
bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb refs/tags/v2.0.0^{}\n\
cccccccccccccccccccccccccccccccccccccccc refs/tags/v1.0.0\n\
dddddddddddddddddddddddddddddddddddddddd refs/heads/main\n";
        assert_eq!(
            advertised_tags("org/repo", refs).unwrap(),
            ["v1.0.0", "v2.0.0"]
        );
    }

    #[test]
    fn a_missing_branch_is_reported() {
        let refs = b"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa refs/heads/main\0capability\n";
        assert_eq!(
            branch_commit("org/repo", "main", refs).unwrap(),
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        );
        assert!(matches!(
            branch_commit("org/repo", "develop", refs),
            Err(ResolveBranchError::NotFound { repository, branch })
                if repository == "org/repo" && branch == "develop"
        ));
    }

    #[test]
    fn a_failed_ref_fetch_keeps_the_fetch_error() {
        let error = ResolveBranchError::FetchRefs {
            repository: "org/repo".to_owned(),
            branch: "main".to_owned(),
            cause: fetch_from(
                b"HTTP/1.1 503 Unavailable\r\n\r\n",
                "http://fixture.example/",
            )
            .unwrap_err(),
        };
        assert!(matches!(
            error.source().unwrap().downcast_ref::<FetchError>(),
            Some(FetchError::Status { status: 503, .. })
        ));
    }

    /// Serves one fixed response over an in-memory connection, then reports a reset.
    #[derive(Debug)]
    struct ResponseFixture(&'static [u8]);

    impl Resolver for ResponseFixture {
        fn resolve(
            &self,
            uri: &Uri,
            _: &Config,
            _: NextTimeout,
        ) -> Result<ResolvedSocketAddrs, Error> {
            let mut addresses = self.empty();
            addresses.push(([127, 0, 0, 1], uri.port_u16().unwrap_or(80)).into());
            Ok(addresses)
        }
    }

    impl<In: Transport> Connector<In> for ResponseFixture {
        type Out = Box<dyn Transport>;

        fn connect(
            &self,
            _: &ConnectionDetails,
            _: Option<In>,
        ) -> Result<Option<Self::Out>, Error> {
            Ok(Some(
                ResponseTransport {
                    response: Some(self.0),
                    buffers: LazyBuffers::new(1024, 1024),
                }
                .boxed(),
            ))
        }
    }

    #[derive(Debug)]
    struct ResponseTransport {
        response: Option<&'static [u8]>,
        buffers: LazyBuffers,
    }

    impl Transport for ResponseTransport {
        fn buffers(&mut self) -> &mut dyn Buffers {
            &mut self.buffers
        }

        fn transmit_output(&mut self, _: usize, _: NextTimeout) -> Result<(), Error> {
            Ok(())
        }

        fn await_input(&mut self, _: NextTimeout) -> Result<bool, Error> {
            let Some(response) = self.response.take() else {
                return Err(Error::Io(io::ErrorKind::ConnectionReset.into()));
            };
            self.buffers.input_append_buf()[..response.len()].copy_from_slice(response);
            self.buffers.input_appended(response.len());
            Ok(true)
        }

        fn is_open(&mut self) -> bool {
            self.response.is_some()
        }
    }
}
