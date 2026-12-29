//! Bounded-memory response-body downloads for release and toolchain assets.
//!
//! Metadata requests retain short response-wide deadlines; archive payloads use
//! this module so each chunk resets the idle watchdog while stalled or
//! truncated transfers remain retryable. Large, `Range`-capable responses use
//! N-way segmented downloads transparently and fall back to the unread
//! single-stream response on any failure. Concurrency is bounded by two
//! non-borrowing pools (Bulk with pending-permit preemption, Quick FIFO).
//!
//! See `docs/STREAM_DOWNLOAD.md` for full architectural rationale (protocol
//! inheritance, clocks, pool QoS, cross-origin `Authorization` stripping, and
//! retry composition).
//!
//! | Env var | Default | Meaning |
//! |---|---|---|
//! | `SOLDR_SEGMENTED_DOWNLOAD` | enabled | `off`/`0`/`false`/`no` forces single-stream |
//! | `SOLDR_SEGMENTED_DOWNLOAD_N` | `16` | Parallel segments, clamped to `[2, 16]` |
//! | `SOLDR_DOWNLOAD_CONNECT_TIMEOUT_SECS` | `10` | Per-hop connect/TTFB timeout (seconds) |
//! | `SOLDR_DOWNLOAD_STALL_TIMEOUT_SECS` | `30` | Idle stall watchdog (seconds) |
//! | `SOLDR_DOWNLOAD_SEGMENT_RETRIES` | `3` | Per-segment retries, clamped to `[0, 10]` |
//! | `SOLDR_DOWNLOAD_TIMEOUT_SECS` | unset | Optional whole-operation deadline (seconds) |
//! | `SOLDR_DOWNLOAD_MAX_SOCKETS` | `16` | Bulk pool cap (`0` = uncapped) |
//! | `SOLDR_DOWNLOAD_QUICK_POOL` | `4` | Quick pool cap (`0` = uncapped) |
//! | `SOLDR_DOWNLOAD_QUICK_THRESHOLD_BYTES` | `4194304` | Quick / segmentation cutoff (4 MiB) |
//! | `SOLDR_TOOLCHAIN_AUTH_TOKEN` | unset | Optional same-origin Bearer token |

pub mod download_mirror;
pub(crate) use download_mirror::send_asset_request;
pub(super) use download_mirror::send_asset_request_with_source;
pub(crate) mod forge_http;
mod forge_pairing;
pub use forge_pairing::ForgePairingClient;

use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use crate::core::SoldrError;
use kernal_api::hash::Sha256Hasher;
use kernal_api::http::{Chunk, Client, Limits, Method, Protocol, Request, Response};
use kernal_api::rt::tokio;

pub(crate) const ASSET_IDLE_TIMEOUT: Duration = Duration::from_secs(120);
pub(crate) const ASSET_HEADER_TIMEOUT: Duration = Duration::from_secs(120);
pub(crate) const CONTROL_HEADER_TIMEOUT: Duration = Duration::from_secs(120);
/// Bounded JSON control requests to the Forge peer authorization service.
#[derive(Clone)]
pub struct ForgeSignalClient(Client);

impl ForgeSignalClient {
    /// First-party relay and GitHub device authorization origin.
    pub const ORIGIN: &str = "https://signal.forge-ci.com";

    /// Construct a client pinned to the Forge origin, with no redirects.
    pub fn new() -> std::io::Result<Self> {
        super::net_guard::ensure_network_allowed("Forge remote peer authorization")
            .map_err(std::io::Error::other)?;
        Client::new(Limits {
            max_body_bytes: 4096,
            total_timeout: Duration::from_secs(12),
            read_timeout: Duration::from_secs(12),
            ..Limits::default()
        })
        .map(Self)
    }

    /// Exchange typed JSON for a single authorization operation.
    pub async fn post<Payload: serde::Serialize, Reply: serde::de::DeserializeOwned>(
        &self,
        operation: &str,
        request: &Payload,
    ) -> std::io::Result<Reply> {
        if !matches!(operation, "start" | "poll" | "check") {
            return Err(std::io::Error::other(
                "invalid Forge authorization operation",
            ));
        }
        let url = format!("{}/v1/remote/{operation}", Self::ORIGIN);
        let body = serde_json::to_vec(request).map_err(std::io::Error::other)?;
        let response = self
            .0
            .execute(Request {
                method: Method::Post,
                url: &url,
                headers: &[("content-type", "application/json")],
                body: &body,
            })
            .await?;
        if !(200..300).contains(&response.status()) {
            return Err(std::io::Error::other(format!(
                "Forge peer authorization {operation}: HTTP {}",
                response.status()
            )));
        }
        serde_json::from_slice(&response.into_bytes().await?).map_err(std::io::Error::other)
    }
}

/// Limit catalogue and asset redirects to five hops.
pub(crate) const MAX_REDIRECT_HOPS: u8 = 5;

/// A final circuit breaker for an otherwise-progressing asset download.
///
/// An idle watchdog alone would permit a server to trickle bytes forever. The
/// caller retries this transient failure from a freshly-created temporary file;
/// partial files are never exposed as completed artifacts.
pub(crate) const ASSET_SAFETY_TIMEOUT: Duration = Duration::from_secs(6 * 60 * 60);

/// Transport compatibility policy for a remote asset host.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) enum AssetProtocol {
    /// Let the client negotiate the best available HTTP version.
    #[default]
    Negotiated,
    /// Retain the HTTP/1-only compatibility mode required by selected SDK CDNs.
    Http1Only,
}

/// Construct the HTTP client for bounded control-plane requests.
pub(crate) fn control_http_client(purpose: &str) -> Result<Client, SoldrError> {
    super::net_guard::ensure_network_allowed(purpose)?;
    Client::new(Limits {
        max_redirects: MAX_REDIRECT_HOPS,
        max_body_bytes: 64 * 1024 * 1024,
        total_timeout: CONTROL_HEADER_TIMEOUT,
        read_timeout: CONTROL_HEADER_TIMEOUT,
        ..Limits::default()
    })
    .map_err(|error| SoldrError::Network(error.to_string()))
}

/// An HTTP connection after the signal server accepts the WebSocket upgrade.
pub type SignalWebSocketTransport = Box<dyn SignalWebSocketIo + Send + Unpin>;

/// Async I/O for an upgraded signal connection.
pub trait SignalWebSocketIo:
    tokio::io::AsyncRead + tokio::io::AsyncWrite + std::fmt::Debug
{
}

impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + std::fmt::Debug> SignalWebSocketIo for T {}

/// Open a direct HTTP/1.1 WebSocket connection to the signal server.
pub async fn open_signal_websocket(
    url: url::Url,
    key: &str,
    accept: &str,
) -> Result<SignalWebSocketTransport, SoldrError> {
    super::net_guard::ensure_network_allowed("signal WebSocket upgrade")?;
    let stream = Client::open_websocket(url.as_str(), key, accept, Limits::default())
        .await
        .map_err(|error| {
            let detail = if error.kind() == std::io::ErrorKind::InvalidData {
                "invalid signal WebSocket upgrade response".into()
            } else {
                error.to_string()
            };
            SoldrError::Network(detail)
        })?;
    Ok(Box::new(stream))
}

/// Construct an HTTP client for streamed asset requests.
pub(crate) fn asset_http_client(purpose: &str) -> Result<Client, SoldrError> {
    asset_http_client_with_protocol(purpose, AssetProtocol::Negotiated)
}

/// Multipart catalogue URLs are bound to an exact publication path.
pub(crate) fn asset_http_client_no_redirect(purpose: &str) -> Result<Client, SoldrError> {
    asset_client(
        purpose,
        AssetProtocol::Negotiated,
        0,
        Limits::default().connect_timeout,
    )
}

pub(crate) fn asset_http_client_with_protocol(
    purpose: &str,
    protocol: AssetProtocol,
) -> Result<Client, SoldrError> {
    asset_client(
        purpose,
        protocol,
        MAX_REDIRECT_HOPS,
        Limits::default().connect_timeout,
    )
}

pub(super) fn asset_client(
    purpose: &str,
    protocol: AssetProtocol,
    max_redirects: u8,
    connect_timeout: Duration,
) -> Result<Client, SoldrError> {
    super::net_guard::ensure_network_allowed(purpose)?;
    let protocol = match protocol {
        AssetProtocol::Negotiated => Protocol::Auto,
        AssetProtocol::Http1Only => Protocol::Http1Only,
    };
    Client::with_protocol(
        Limits {
            max_redirects,
            max_body_bytes: u64::MAX,
            connect_timeout,
            // Keep the existing header/idle/safety watchdogs authoritative.
            read_timeout: ASSET_SAFETY_TIMEOUT + ASSET_IDLE_TIMEOUT,
            total_timeout: ASSET_SAFETY_TIMEOUT + ASSET_HEADER_TIMEOUT + ASSET_IDLE_TIMEOUT,
            ..Limits::default()
        },
        protocol,
    )
    .map_err(|error| SoldrError::Network(error.to_string()))
}

async fn read_forge_body(
    mut response: Response,
    limit: usize,
    size_error: &str,
    map_error: impl Fn(std::io::Error) -> std::io::Error,
) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response.next_chunk().await.map_err(&map_error)? {
        let chunk = chunk.as_ref();
        if chunk.len() > limit - bytes.len() {
            return Err(std::io::Error::other(size_error.to_owned()));
        }
        bytes.extend_from_slice(chunk);
    }
    Ok(bytes)
}

/// Own the URL and application headers until the fetch boundary sends the request.
pub(crate) struct PendingRequest {
    client: Client,
    method: Method,
    url: String,
    headers: Vec<(&'static str, String)>,
    body: std::io::Result<Vec<u8>>,
    mirror_sha256: Option<String>,
}

impl PendingRequest {
    fn new(client: &Client, method: Method, url: &str) -> Self {
        Self {
            client: client.clone(),
            method,
            url: url.to_owned(),
            headers: vec![("user-agent", format!("soldr/{}", crate::core::version()))],
            body: Ok(Vec::new()),
            mirror_sha256: None,
        }
    }

    pub(crate) fn header(mut self, name: &'static str, value: impl Into<String>) -> Self {
        self.headers.push((name, value.into()));
        self
    }

    pub(crate) fn bearer_auth(self, token: &str) -> Self {
        self.header("authorization", format!("Bearer {token}"))
    }

    /// The one raw request site; `download_mirror` picks the URL.
    async fn execute(&self, url: &str, body: &[u8]) -> std::io::Result<Response> {
        let headers: Vec<_> = self
            .headers
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect();
        self.client
            .execute(Request {
                method: self.method,
                url,
                headers: &headers,
                body,
            })
            .await
    }
}

pub(crate) fn get_request(client: &Client, url: &str) -> PendingRequest {
    PendingRequest::new(client, Method::Get, url)
}

/// Probe a PyPI release through soldr-fetch's sole HTTP boundary.
pub async fn pypi_has_version(pkg: &str, version: &str) -> bool {
    let url = format!("https://pypi.org/pypi/{pkg}/{version}/json");
    let Ok(client) = control_http_client("PyPI release availability") else {
        return false;
    };
    get_request(&client, &url)
        .send()
        .await
        .map(|response| (200..300).contains(&response.status()))
        .unwrap_or(false)
}

/// Build a HEAD request through the fetch boundary.
pub(crate) fn head_request(client: &Client, url: &str) -> PendingRequest {
    PendingRequest::new(client, Method::Head, url)
}

/// Build a POST request through the fetch boundary.
pub(crate) fn post_request(client: &Client, url: &str) -> PendingRequest {
    PendingRequest::new(client, Method::Post, url)
}

/// Attach a serialized JSON request body through the fetch boundary.
pub(crate) fn with_json_body<T: serde::Serialize>(
    request: PendingRequest,
    body: &T,
) -> PendingRequest {
    let mut request = request.header("content-type", "application/json");
    request.body = serde_json::to_vec(body).map_err(std::io::Error::other);
    request
}

#[derive(Debug)]
pub(crate) struct DownloadedAsset {
    pub(crate) file: kernal_api::fs::TemporaryFile,
    pub(crate) sha256: String,
    pub(crate) bytes: u64,
    pub(crate) shared: bool,
}

impl DownloadedAsset {
    pub(crate) fn path(&self) -> &Path {
        self.file.path()
    }

    pub(crate) fn sha256(&self) -> &str {
        &self.sha256
    }

    pub(crate) fn bytes(&self) -> u64 {
        self.bytes
    }
}

pub(crate) async fn stream_response_to_temp_file(
    response: Response,
    url: &str,
    idle_timeout: Duration,
) -> Result<DownloadedAsset, SoldrError> {
    stream_response_to_temp_file_with_safety_timeout(
        response,
        url,
        idle_timeout,
        ASSET_SAFETY_TIMEOUT,
    )
    .await
}

/// Drain one already-logical catalogue part.  Catalogue parts are immutable
/// content-addressed objects, not byte ranges of an asset, so segmenting them
/// again creates nested Range fanout.  Keep this separate from the legacy
/// archive path: direct release downloads retain their Range behaviour.
pub(crate) async fn stream_catalogue_part_to_temp_file(
    response: Response,
    url: &str,
    idle_timeout: Duration,
) -> Result<DownloadedAsset, SoldrError> {
    let safe_url = safe_asset_url(url);
    if !(200..300).contains(&response.status()) {
        let retry_after = response
            .header("retry-after")
            .and_then(|value| std::str::from_utf8(value).ok())
            .map(|value| format!(" Retry-After: {value}"))
            .unwrap_or_default();
        return Err(SoldrError::Network(format!(
            "catalogue part download {safe_url} failed: HTTP {}{retry_after}",
            response.status(),
        )));
    }
    stream_response_to_temp_file_inner_direct(
        response,
        &safe_url,
        idle_timeout,
        ASSET_SAFETY_TIMEOUT,
        bulk_pool(),
    )
    .await
}

/// Drain exactly one catalogue-part response into a caller-owned unverified
/// file.  This is deliberately a single-stream primitive: multipart retry
/// code may append one validated Range tail, but must never re-enter the
/// segmented asset downloader.  On an interrupted read the bytes already
/// written remain in `file`; callers decide whether their validated resume
/// state permits keeping or deleting that prefix.
pub(crate) async fn stream_catalogue_part_into_file(
    mut response: Response,
    url: &str,
    file: &mut std::fs::File,
) -> Result<u64, SoldrError> {
    let safe_url = safe_asset_url(url);
    if !(200..300).contains(&response.status()) {
        let retry_after = response
            .header("retry-after")
            .and_then(|value| std::str::from_utf8(value).ok())
            .and_then(|value| value.trim().parse::<u64>().ok())
            .map(|seconds| format!(" Retry-After: {seconds}"))
            .unwrap_or_default();
        return Err(SoldrError::Network(format!(
            "catalogue part download {safe_url} failed: HTTP {}{retry_after}",
            response.status(),
        )));
    }
    let mut permit = bulk_pool().acquire().await;
    permit.mark_streaming();
    let started = tokio::time::Instant::now();
    let mut written = 0u64;
    loop {
        let remaining = ASSET_SAFETY_TIMEOUT.saturating_sub(started.elapsed());
        let wait = ASSET_IDLE_TIMEOUT.min(remaining);
        let chunk = tokio::time::timeout(wait, response.next_chunk())
            .await
            .map_err(|_| stalled_download_error(&safe_url, written, ASSET_IDLE_TIMEOUT))?
            .map_err(|error| interrupted_download_error(&safe_url, written, error))?;
        let Some(chunk) = chunk else { break };
        let chunk = chunk.as_ref();
        file.write_all(chunk)?;
        written = written.saturating_add(chunk.len() as u64);
    }
    file.flush()?;
    Ok(written)
}

/// One body chunk under the asset idle watchdog, for `soldr proxy` (#4316).
pub(crate) async fn next_asset_chunk(r: &mut Response) -> std::io::Result<Option<Chunk>> {
    let next = tokio::time::timeout(ASSET_IDLE_TIMEOUT, r.next_chunk()).await;
    next.map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "body stalled"))?
}

pub(crate) fn safe_asset_url(raw: &str) -> String {
    let Ok(mut url) = url::Url::parse(raw) else {
        return "[invalid asset URL]".into();
    };
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_query(None);
    url.set_fragment(None);
    url.to_string()
}

/// Stream an archive response to a temporary file, incrementally hashing every
/// chunk while enforcing independent idle-progress and total-safety deadlines.
///
/// Before doing so, tries N-way Range segmentation (see module docs) using
/// only the headers of the already-sent `response` — no extra probe request.
/// `response`'s body is never touched unless/until segmentation is skipped
/// or fails, so the single-stream path below is always exactly as safe as
/// it was before this feature existed.
pub(crate) async fn stream_response_to_temp_file_with_safety_timeout(
    response: Response,
    url: &str,
    idle_timeout: Duration,
    safety_timeout: Duration,
) -> Result<DownloadedAsset, SoldrError> {
    stream_response_to_temp_file_inner(
        response,
        url,
        idle_timeout,
        safety_timeout,
        bulk_pool(),
        quick_pool(),
    )
    .await
}

/// Test-only entry point that plumbs a caller-supplied pool through instead
/// of the process-wide singletons for both bulk and quick roles, so pool-
/// bounding and preemption behavior can be exercised deterministically
/// without depending on (or polluting) global state shared with every
/// other test in the binary.
#[cfg(test)]
pub(crate) async fn stream_response_to_temp_file_with_pool(
    response: Response,
    url: &str,
    idle_timeout: Duration,
    safety_timeout: Duration,
    pool: Arc<SocketPool>,
) -> Result<DownloadedAsset, SoldrError> {
    stream_response_to_temp_file_inner(
        response,
        url,
        idle_timeout,
        safety_timeout,
        Arc::clone(&pool),
        pool,
    )
    .await
}

/// Test-only entry point that injects an explicit [`SegmentedDownloadConfig`]
/// so stall and global-timeout tests can use sub-second durations without
/// mutating process env vars or serializing on `TEST_PROCESS_ENV_LOCK`.
#[cfg(test)]
pub(crate) async fn stream_response_to_temp_file_with_config(
    response: Response,
    url: &str,
    idle_timeout: Duration,
    safety_timeout: Duration,
    config: SegmentedDownloadConfig,
) -> Result<DownloadedAsset, SoldrError> {
    stream_response_to_temp_file_inner_with_config(
        response,
        url,
        idle_timeout,
        safety_timeout,
        (bulk_pool(), quick_pool()),
        config,
        0,
    )
    .await
}

async fn stream_response_to_temp_file_inner(
    response: Response,
    url: &str,
    idle_timeout: Duration,
    safety_timeout: Duration,
    bulk: Arc<SocketPool>,
    quick: Arc<SocketPool>,
) -> Result<DownloadedAsset, SoldrError> {
    let threshold = parse_quick_threshold();
    let config = SegmentedDownloadConfig::from_env();
    stream_response_to_temp_file_inner_with_config(
        response,
        url,
        idle_timeout,
        safety_timeout,
        (bulk, quick),
        config,
        threshold,
    )
    .await
}

async fn stream_response_to_temp_file_inner_with_config(
    response: Response,
    url: &str,
    idle_timeout: Duration,
    safety_timeout: Duration,
    (bulk, quick): (Arc<SocketPool>, Arc<SocketPool>),
    config: SegmentedDownloadConfig,
    threshold: u64,
) -> Result<DownloadedAsset, SoldrError> {
    let safe_url = safe_asset_url(url);
    if !(200..300).contains(&response.status()) {
        return Err(SoldrError::Network(format!(
            "asset download {safe_url} failed: HTTP {}",
            response.status()
        )));
    }

    let mut effective_safety_timeout = safety_timeout;
    if config.enabled {
        if let Some(total) = segmentable_total_len(&response, threshold) {
            match try_segmented_download(&response, url, total, config, Arc::clone(&bulk)).await {
                Ok(asset) => return Ok(asset),
                Err(SegmentedFailure::Fallback {
                    reason,
                    safety_timeout_override,
                }) => {
                    eprintln!(
                        "soldr: segmented download for {safe_url} fell back to single-stream: {reason}"
                    );
                    if let Some(bound) = safety_timeout_override {
                        effective_safety_timeout = effective_safety_timeout.min(bound);
                    }
                }
                Err(SegmentedFailure::Timeout(message)) => {
                    return Err(SoldrError::Network(message));
                }
            }
        }
    }
    let safety_timeout = effective_safety_timeout;

    // Pool routing for the single-stream drain (module docs "Two
    // connection pools"): known-small -> Quick (never segmented, no
    // preemption needed); unknown or large -> Bulk, conservative. The
    // connect phase for this response already happened in the caller's
    // own `send_asset_request` before we ever saw it, so there is no
    // PENDING/preemptible phase left for us to model -- acquire and go
    // straight to STREAMING for the duration of the drain loop below.
    let pool = match response.content_length() {
        Some(total) if total <= threshold => quick,
        _ => bulk,
    };
    stream_response_to_temp_file_inner_direct(
        response,
        &safe_url,
        idle_timeout,
        safety_timeout,
        pool,
    )
    .await
}

/// The common single-request drain.  Kept below the segmented decision so a
/// catalogue part can opt into exactly this code without ever creating a
/// nested Range request.
async fn stream_response_to_temp_file_inner_direct(
    mut response: Response,
    url: &str,
    idle_timeout: Duration,
    safety_timeout: Duration,
    pool: Arc<SocketPool>,
) -> Result<DownloadedAsset, SoldrError> {
    let mut permit = pool.acquire().await;
    permit.mark_streaming();

    let mut file = kernal_api::fs::TemporaryFile::new_in(soldr_core::core::ensure_temp_root())?;
    let mut hasher = Sha256Hasher::new();
    let mut bytes = 0_u64;
    let started = tokio::time::Instant::now();

    loop {
        if started.elapsed() >= safety_timeout {
            return Err(SoldrError::Network(format!(
                "asset download exceeded its global safety ceiling of {safety_timeout:?} after {bytes} bytes: {url}"
            )));
        }
        let remaining = safety_timeout.saturating_sub(started.elapsed());
        let wait = idle_timeout.min(remaining);
        let chunk = tokio::time::timeout(wait, response.next_chunk())
            .await
            .map_err(|_| {
                if wait == remaining {
                    SoldrError::Network(format!(
                        "asset download exceeded its global safety ceiling of {safety_timeout:?} after {bytes} bytes: {url}"
                    ))
                } else {
                    stalled_download_error(url, bytes, idle_timeout)
                }
            })?
            .map_err(|error| interrupted_download_error(url, bytes, error))?;
        let Some(chunk) = chunk else {
            break;
        };
        let chunk = chunk.as_ref();
        file.write_all(chunk)?;
        hasher.update(chunk);
        bytes = bytes.saturating_add(chunk.len() as u64);
    }
    file.flush()?;

    Ok(DownloadedAsset {
        file,
        sha256: hasher.finalize().to_hex(),
        bytes,
        shared: false,
    })
}

/// Send a small metadata/API request with the control-plane header deadline.
///
/// Routes through the Quick pool (module docs "Two connection pools") --
/// FIFO, no preemption, sized independently of Bulk so a small catalogue
/// fetch never queues behind busy segment streams.
pub(crate) async fn send_control_request(
    request: PendingRequest,
    url: &str,
) -> Result<Response, SoldrError> {
    send_control_request_with_timeout(request, url, CONTROL_HEADER_TIMEOUT).await
}

/// Send a control request with a caller's narrower operation-specific budget.
pub(crate) async fn send_control_request_with_timeout(
    request: PendingRequest,
    url: &str,
    header_timeout: Duration,
) -> Result<Response, SoldrError> {
    send_control_request_with_pool_inner(request, url, header_timeout, quick_pool()).await
}

/// Test-only entry point that plumbs a caller-supplied pool through.
#[cfg(test)]
pub(crate) async fn send_control_request_with_pool(
    request: PendingRequest,
    url: &str,
    header_timeout: Duration,
    pool: Arc<SocketPool>,
) -> Result<Response, SoldrError> {
    send_control_request_with_pool_inner(request, url, header_timeout, pool).await
}

async fn send_control_request_with_pool_inner(
    request: PendingRequest,
    url: &str,
    header_timeout: Duration,
    pool: Arc<SocketPool>,
) -> Result<Response, SoldrError> {
    let safe_url = safe_asset_url(url);
    // Quick permits skip PENDING/preemption entirely -- see module docs.
    let mut permit = pool.acquire().await;
    permit.mark_streaming();
    tokio::time::timeout(header_timeout, request.send())
        .await
        .map_err(|_| {
            SoldrError::Network(format!(
                "control request timed out waiting for headers: {safe_url}"
            ))
        })?
        .map_err(|error| request_failure("control", &safe_url, &error))
    // `permit` drops once headers are back; the (small, fast) body read
    // that follows via `read_control_text` is intentionally ungated.
}

/// Read a small control-plane response through the fetch boundary.
pub(crate) async fn read_control_text(
    response: Response,
    url: &str,
    body_timeout: Duration,
) -> Result<String, SoldrError> {
    let safe_url = safe_asset_url(url);
    let bytes = tokio::time::timeout(body_timeout, response.into_bytes())
        .await
        .map_err(|_| SoldrError::Network(format!("control response body timed out: {safe_url}")))?
        .map_err(|error| request_failure("control response body", &safe_url, &error))?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

#[expect(clippy::wildcard_enum_match_arm, reason = "baseline, soldr#5136")]
fn request_failure(kind: &str, safe_url: &str, error: &std::io::Error) -> SoldrError {
    let category = match error.kind() {
        std::io::ErrorKind::TimedOut => "timed out",
        std::io::ErrorKind::ConnectionRefused => "connection failed",
        _ => "request failed",
    };
    // A strict-mode mirror failure names the (credential-free) mirror URL.
    let via = error
        .get_ref()
        .map(ToString::to_string)
        .filter(|message| message.starts_with(download_mirror::MIRROR_ENV_VAR))
        .map(|message| format!(" via {}", message.split(" (strict)").next().unwrap_or("")))
        .unwrap_or_default();
    SoldrError::Network(format!("{kind} {category}: {safe_url}{via}"))
}

fn stalled_download_error(url: &str, bytes: u64, idle_timeout: Duration) -> SoldrError {
    SoldrError::Network(format!(
        "asset download stalled after {bytes} bytes with no progress for {idle_timeout:?}: {url}"
    ))
}

fn interrupted_download_error(url: &str, bytes: u64, error: std::io::Error) -> SoldrError {
    let category = if error.kind() == std::io::ErrorKind::TimedOut {
        "timeout"
    } else {
        "transport error"
    };
    SoldrError::Network(format!(
        "asset download interrupted after {bytes} bytes ({category}): {url}"
    ))
}

// =============================================================================

pub(crate) use super::segmented_download::{
    bulk_pool, parse_quick_threshold, quick_pool, segmentable_total_len, try_segmented_download,
    SegmentedDownloadConfig, SegmentedFailure, SocketPool,
};

#[cfg(test)]
mod websocket_tests {
    use super::{open_signal_websocket, tokio};
    use kernal_api::rt::tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn websocket_upgrade_preserves_buffered_bytes() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/signal", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = BufReader::new(socket);
            let mut line = String::new();
            loop {
                line.clear();
                assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
            }
            socket
                .write_all(
                    concat!(
                        "HTTP/1.1 101 Switching Protocols\r\n",
                        "Connection: Upgrade\r\nUpgrade: websocket\r\n",
                        "Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n\r\n",
                        "frame",
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
        });
        let mut stream = open_signal_websocket(
            url::Url::parse(&url).unwrap(),
            "dGhlIHNhbXBsZSBub25jZQ==",
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=",
        )
        .await
        .unwrap();
        let mut frame = [0; 5];
        stream.read_exact(&mut frame).await.unwrap();
        assert_eq!(&frame, b"frame");
        server.await.unwrap();
    }
}
