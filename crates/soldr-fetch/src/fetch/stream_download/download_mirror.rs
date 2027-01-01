//! forge-ci/soldr#4315: `SOLDR_DOWNLOAD_MIRROR`, a node-local download cache.
//!
//! Semantics match setup-soldr's `src/lib/download-mirror.ts`
//! (forge-ci/setup-soldr#719): an `https://<host>/<path>?<query>` URL on a
//! mirrored host is fetched as `<mirror>/<host>/<path>?<query>`. Plain http is
//! accepted only for loopback, private, link-local, `*.internal` and `*.local`
//! hosts. Integrity does not depend on the mirror: every caller still verifies
//! its sha256. A failed mirror request (transport error, 404 or 5xx) falls
//! back to the origin once unless `SOLDR_DOWNLOAD_MIRROR_STRICT` is on.
//! Requests carrying credentials, and anything but GET/HEAD, go direct.
//!
//! Applied in `PendingRequest::send`, soldr-fetch's sole HTTP boundary, so
//! every download (catalogue documents and parts, release assets, rustup-init,
//! reld, quickinstall, binstall) is covered without a per-feature hook.

use std::{net::IpAddr, time::Duration};

use crate::core::SoldrError;

pub(crate) const MIRROR_ENV_VAR: &str = "SOLDR_DOWNLOAD_MIRROR";
pub(crate) const MIRROR_STRICT_ENV_VAR: &str = "SOLDR_DOWNLOAD_MIRROR_STRICT";
/// The expected sha256 of a mirrored GET, sent only to the mirror so that
/// `soldr proxy` (#4316) can verify and store the object.
pub const MIRROR_SHA256_HEADER: &str = "x-soldr-sha256";

/// Exact hosts whose downloads are mirrored. `*.github.io` (catalogue
/// origins) is matched separately in [`is_mirrored_host`].
const MIRRORED_HOSTS: &[&str] = &[
    "github.com",
    "codeload.github.com",
    "media.githubusercontent.com",
    "objects.githubusercontent.com",
    "raw.githubusercontent.com",
    "release-assets.githubusercontent.com",
    "static.crates.io",
    "static.rust-lang.org",
];

/// Whether downloads from `host` go through the mirror.
pub fn is_mirrored_host(host: &str) -> bool {
    MIRRORED_HOSTS.contains(&host) || host.ends_with(".github.io")
}

fn is_private_host(host: &url::Host<&str>) -> bool {
    match host {
        url::Host::Domain(name) => {
            let name = name.to_ascii_lowercase();
            name == "localhost"
                || [".localhost", ".internal", ".local"]
                    .iter()
                    .any(|suffix| name.ends_with(suffix))
        }
        url::Host::Ipv4(ip) => is_private_ip(IpAddr::V4(*ip)),
        url::Host::Ipv6(ip) => is_private_ip(IpAddr::V6(*ip)),
    }
}

fn is_private_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => {
            let first = v6.segments()[0];
            v6.is_loopback() || (first & 0xfe00) == 0xfc00 || (first & 0xffc0) == 0xfe80
        }
    }
}

/// Validate a mirror value; `Ok(None)` when unset or blank.
pub(crate) fn parse_mirror(raw: &str) -> Result<Option<String>, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    let url =
        url::Url::parse(raw).map_err(|_| format!("invalid {MIRROR_ENV_VAR} value: not a URL"))?;
    if url.scheme() != "https" && url.scheme() != "http" {
        return Err(format!(
            "invalid {MIRROR_ENV_VAR} value: only http(s) is supported"
        ));
    }
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(format!(
            "invalid {MIRROR_ENV_VAR} value: credentials, query and fragment are not allowed"
        ));
    }
    let Some(host) = url.host() else {
        return Err(format!("invalid {MIRROR_ENV_VAR} value: no host"));
    };
    if url.scheme() == "http" && !is_private_host(&host) {
        return Err(format!(
            "{MIRROR_ENV_VAR}: plain http is allowed only for loopback, private, link-local, \
             *.internal or *.local hosts (got {host})"
        ));
    }
    Ok(Some(raw.trim_end_matches('/').to_owned()))
}

/// The configured mirror, validated. An invalid value is an error, never a
/// silent direct download.
pub(crate) fn configured_mirror() -> Result<Option<String>, String> {
    parse_mirror(
        &soldr_core::core::EnvKey::SoldrDownloadMirror
            .var()
            .unwrap_or_default(),
    )
}

pub(crate) fn store_read_through() -> bool {
    crate::core::flag("SOLDR_STORE_READ_THROUGH")
}

fn stored_blob(response: &Response) -> bool {
    response.header("x-soldr-cache") == Some(b"HIT")
        || response.header("x-soldr-blob-stored") == Some(b"1")
}

pub(crate) fn strict() -> bool {
    crate::core::flag(MIRROR_STRICT_ENV_VAR)
}

/// `<mirror>/<host>/<path>?<query>` for a mirrored https URL, else `None`.
pub(crate) fn mirror_url(url: &str, mirror: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    if parsed.scheme() != "https"
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.port().is_some()
    {
        return None;
    }
    let host = parsed.host_str()?;
    if !is_mirrored_host(host) {
        return None;
    }
    let query = parsed.query().map(|q| format!("?{q}")).unwrap_or_default();
    Some(format!(
        "{}/{host}{}{query}",
        mirror.trim_end_matches('/'),
        parsed.path()
    ))
}

/// Mirror status codes that fall back to the origin (issue #4315: 404, 5xx).
pub(crate) fn status_falls_back(status: u16) -> bool {
    status == 404 || status >= 500
}

/// Human-readable effective mirror for `soldr toolchain catalogue`.
pub fn effective_mirror_report() -> String {
    match configured_mirror() {
        Ok(Some(mirror)) if strict() => format!("{mirror} (strict)"),
        Ok(Some(mirror)) => mirror,
        Ok(None) => "none".into(),
        Err(error) => format!("invalid: {error}"),
    }
}

use super::{request_failure, safe_asset_url, Method, PendingRequest, Response};

kernal_api::rt::tokio::task_local! {
    // A proxy must resolve its own catalogue at the origin, even when
    // its process also has a client-side mirror configured.
    static DIRECT_ONLY: ();
}

#[path = "proxy.rs"]
pub mod proxy;

impl PendingRequest {
    /// Tell a `SOLDR_DOWNLOAD_MIRROR` proxy the expected sha256 so it can
    /// verify and cache the object (#4316). Never sent to the origin.
    pub(crate) fn mirror_sha256(mut self, sha256: &str) -> Self {
        self.mirror_sha256 = Some(sha256.to_owned());
        self
    }

    pub(in crate::fetch) async fn send(self) -> std::io::Result<Response> {
        self.send_with_mirror(None)
            .await
            .map(|(response, _)| response)
    }

    async fn send_with_mirror(
        mut self,
        header_budget: Option<Duration>,
    ) -> std::io::Result<(Response, bool)> {
        let body = std::mem::replace(&mut self.body, Ok(Vec::new()))?;
        let Some(target) = self.mirror_target()? else {
            return self
                .execute(&self.url, &body)
                .await
                .map(|response| (response, false));
        };
        self.send_via_mirror(&target, &body, strict(), header_budget)
            .await
    }

    async fn send_via_mirror(
        mut self,
        target: &str,
        body: &[u8],
        strict: bool,
        header_budget: Option<Duration>,
    ) -> std::io::Result<(Response, bool)> {
        if let Some(sha256) = self.mirror_sha256.take() {
            self.headers.push((MIRROR_SHA256_HEADER, sha256));
        }
        // forge-ci/soldr#4315: one mirror attempt, then the origin once.
        // Reserve half the asset header budget for fallback. The outer timeout
        // still covers both attempts; strict mirrors have no fallback to reserve for.
        let attempt = self.execute(target, body);
        let result = match header_budget {
            Some(total) if !strict => kernal_api::rt::tokio::time::timeout(total / 2, attempt)
                .await
                .unwrap_or_else(|_| {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "mirror headers timed out",
                    ))
                }),
            _ => attempt.await,
        };
        let failure = match result {
            Ok(response) if !status_falls_back(response.status()) => return Ok((response, true)),
            Ok(response) if strict => return Ok((response, true)),
            Err(error) if strict => {
                return Err(std::io::Error::new(
                    error.kind(),
                    StrictMirrorError {
                        mirror: safe_asset_url(target),
                        source: error,
                    },
                ))
            }
            Ok(response) => format!("HTTP {}", response.status()),
            Err(error) => error.to_string(),
        };
        eprintln!(
            "soldr: {}: {} failed ({failure}); falling back to {} once",
            MIRROR_ENV_VAR,
            safe_asset_url(target),
            safe_asset_url(&self.url),
        );
        self.headers
            .retain(|(name, _)| !name.eq_ignore_ascii_case(MIRROR_SHA256_HEADER));
        self.execute(&self.url, body)
            .await
            .map(|response| (response, false))
    }

    /// The mirror URL for this request, or `None` to go direct. Only
    /// credential-free GET/HEAD requests are mirrored.
    pub(crate) fn mirror_target(&self) -> std::io::Result<Option<String>> {
        if DIRECT_ONLY.try_with(|_| ()).is_ok()
            || !matches!(self.method, Method::Get | Method::Head)
            || self
                .headers
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case("authorization"))
        {
            return Ok(None);
        }
        let mirror = configured_mirror()
            .map_err(|message| std::io::Error::new(std::io::ErrorKind::InvalidInput, message))?;
        Ok(mirror.and_then(|mirror| mirror_url(&self.url, &mirror)))
    }
}

pub(crate) async fn send_asset_request(
    request: PendingRequest,
    url: &str,
    header_timeout: Duration,
) -> Result<Response, SoldrError> {
    send_asset_request_with_source(request, url, header_timeout)
        .await
        .map(|(response, _)| response)
}

/// A mirror that is the only permitted source did not answer.
#[derive(Debug)]
pub(super) struct StrictMirrorError {
    /// The mirror URL, without credentials or a query.
    pub(super) mirror: String,
    source: std::io::Error,
}

impl std::fmt::Display for StrictMirrorError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self { mirror, source } = self;
        write!(formatter, "{MIRROR_ENV_VAR} {mirror} (strict): {source}")
    }
}

impl std::error::Error for StrictMirrorError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

pub(in crate::fetch) async fn send_asset_request_with_source(
    request: PendingRequest,
    url: &str,
    header_timeout: Duration,
) -> Result<(Response, bool), SoldrError> {
    let safe_url = safe_asset_url(url);
    kernal_api::rt::tokio::time::timeout(
        header_timeout,
        request.send_with_mirror(Some(header_timeout)),
    )
    .await
    .map_err(|_| {
        SoldrError::network_timeout(format!(
            "asset request timed out waiting for headers: {safe_url}"
        ))
    })?
    .map(|(response, mirrored)| {
        let shared = mirrored && store_read_through() && stored_blob(&response);
        (response, shared)
    })
    .map_err(|error| request_failure("asset", &safe_url, &error))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_scheme_matches_setup_soldr() {
        assert_eq!(
            mirror_url(
                "https://github.com/a/b/releases/download/v1/x.tgz",
                "http://10.0.0.1:3128/gh/"
            )
            .as_deref(),
            Some("http://10.0.0.1:3128/gh/github.com/a/b/releases/download/v1/x.tgz")
        );
        assert_eq!(
            mirror_url(
                "https://raw.githubusercontent.com/z/t/sha256/ab/p?x=1",
                "http://m.internal"
            )
            .as_deref(),
            Some("http://m.internal/raw.githubusercontent.com/z/t/sha256/ab/p?x=1")
        );
        assert_eq!(
            mirror_url(
                "https://media.githubusercontent.com/media/zackees/soldr-toolchain/assets/xwin-cache/1/x.tar.zst",
                "http://m.internal"
            )
            .as_deref(),
            Some("http://m.internal/media.githubusercontent.com/media/zackees/soldr-toolchain/assets/xwin-cache/1/x.tar.zst")
        );
        assert_eq!(
            mirror_url("https://api.github.com/repos/a/b", "http://m.internal"),
            None
        );
        assert_eq!(mirror_url("http://github.com/a", "http://m.internal"), None);
        assert_eq!(
            mirror_url("https://example.com/a", "http://m.internal"),
            None
        );
    }

    #[test]
    fn http_is_limited_to_private_hosts() {
        for ok in [
            "http://127.0.0.1:9",
            "http://169.254.1.2",
            "http://10.255.255.1:3128",
            "http://192.168.1.1",
            "http://172.16.0.1",
            "http://urlcache.forge.internal/gh-mirror",
            "http://box.local",
            "http://[::1]:8080",
            "https://mirror.example.com",
        ] {
            assert!(parse_mirror(ok).unwrap().is_some(), "{ok}");
        }
        for bad in [
            "http://mirror.example.com",
            "http://8.8.8.8",
            "ftp://10.0.0.1",
            "http://u:p@10.0.0.1",
            "http://10.0.0.1/?q=1",
            "not a url",
        ] {
            assert!(parse_mirror(bad).is_err(), "{bad}");
        }
        assert!(parse_mirror("http://mirror.example.com")
            .unwrap_err()
            .contains("plain http"));
        assert_eq!(parse_mirror("  ").unwrap(), None);
    }

    use crate::fetch::stream_download::{asset_http_client, get_request};
    use kernal_api::rt::tokio::{
        self,
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::TcpListener,
    };

    async fn accept_request(listener: &TcpListener, mirror: bool) -> tokio::net::TcpStream {
        let (socket, _) = listener.accept().await.unwrap();
        let mut reader = BufReader::new(socket);
        let mut headers = String::new();
        while !headers.ends_with("\r\n\r\n") {
            assert_ne!(reader.read_line(&mut headers).await.unwrap(), 0);
        }
        assert_eq!(
            headers.to_ascii_lowercase().contains(MIRROR_SHA256_HEADER),
            mirror
        );
        reader.into_inner()
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Scenario {
        Healthy,
        StalledMirror,
        Strict,
        BothStalled,
    }

    async fn check_headers(scenario: Scenario) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let client = asset_http_client("mirror fallback test").unwrap();
        let request =
            get_request(&client, &format!("{base}/origin")).mirror_sha256(&"a".repeat(64));
        let budget = Duration::from_secs(1);
        let target = format!("{base}/mirror");
        let strict = scenario == Scenario::Strict;
        let send = request.send_via_mirror(&target, &[], strict, Some(budget));
        let mut attempts = 0;
        let result = tokio::select! {
            result = tokio::time::timeout(budget, send) => result,
            () = async {
                let mut mirror = accept_request(&listener, true).await;
                attempts += 1;
                let ok = b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n";
                if scenario == Scenario::Healthy {
                    mirror.write_all(ok).await.unwrap();
                }
                // Hold the mirror connection open without sending headers.
                let mut origin = accept_request(&listener, false).await;
                attempts += 1;
                if scenario == Scenario::StalledMirror {
                    origin.write_all(ok).await.unwrap();
                }
                std::future::pending::<()>().await;
            } => unreachable!(),
        };
        assert_eq!(
            attempts,
            if strict || scenario == Scenario::Healthy {
                1
            } else {
                2
            }
        );
        if strict || scenario == Scenario::BothStalled {
            assert!(result.is_err(), "shared header deadline must expire");
        } else {
            let (response, mirrored) = result.expect("response inside shared budget").unwrap();
            assert_eq!(mirrored, scenario == Scenario::Healthy);
            assert_eq!(response.status(), 200);
        }
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn stalled_mirror_leaves_time_for_origin() {
        check_headers(Scenario::StalledMirror).await;
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn healthy_mirror_skips_origin() {
        check_headers(Scenario::Healthy).await;
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn strict_mirror_keeps_full_budget_without_origin() {
        check_headers(Scenario::Strict).await;
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn stalled_origin_remains_under_shared_deadline() {
        check_headers(Scenario::BothStalled).await;
    }

    #[test]
    fn fallback_statuses() {
        assert!(status_falls_back(404) && status_falls_back(502));
        assert!(!status_falls_back(200) && !status_falls_back(403));
    }
}
