//! forge-ci/soldr#4316: `soldr proxy serve`, the read-through download cache
//! that `SOLDR_DOWNLOAD_MIRROR` clients (#4315) point at.
//!
//! Wire format is the mirror client's: `GET <base>/<host>/<path>?<query>` is
//! fetched from `https://<host>/<path>?<query>` (or `<upstream>/<host>/...`
//! when an upstream base is configured, which tests and chained proxies use).
//! Only the mirrored hosts of `download_mirror` are served.
//!
//! Storage is content-addressed (`<store>/blobs/<aa>/<sha256>`). An object is
//! stored only when the client names its sha256 (`x-soldr-sha256`, sent by
//! soldr only to the mirror) and the upstream bytes hash to it; the blob is
//! written to a temp file in the store and renamed into place. A mismatch is
//! answered 502, counted as `verify_failed` and leaves nothing behind.
//! Requests without a digest, or with `Range`, are streamed and never stored.
//! Concurrent misses for one digest share a single upstream fetch. Hits are
//! served with `sendfile(2)` on Linux and a buffered copy elsewhere.
//!
//! Routes ([`routes`]) refine that: on an immutable route a verified fetch
//! records URL -> digest, so a later request with no digest is served from
//! the store, and a route verifier (`.sha256` sidecar, digest in path) lets
//! the proxy verify and store objects no client named. Mutable routes
//! (channel manifests, indexes) are cached by URL and revalidated with
//! `If-None-Match`/`If-Modified-Since` once their TTL lapses. Offline
//! maintenance lives in [`store`]. Counters are persisted to
//! `<store>/stats.json` after each request.
//!
//! Deferred: peer sharing (#4323) and extracted trees (#4322).

use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use kernal_api::hash::Sha256Hasher;
use kernal_api::http::Client;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::OnceCell;

use super::{is_mirrored_host, MIRROR_SHA256_HEADER};
use crate::fetch::stream_download::{
    asset_http_client, get_request, next_asset_chunk, safe_asset_url,
};
use crate::platform::sync::Mutex;
use routes::{Mode, Route, Routes, Verifier};
use store::blob_path;

#[path = "proxy/routes.rs"]
pub mod routes;
#[path = "proxy/store.rs"]
pub mod store;

const MAX_HEAD_BYTES: usize = 16 * 1024;
/// Largest mutable-route body (an index or manifest) held in memory.
const MAX_MUTABLE_BYTES: usize = 64 << 20;

/// Counters for one running proxy.
#[derive(Debug, Default)]
pub struct ProxyStats {
    /// Requests served from the blob store.
    pub hits: AtomicU64,
    /// Upstream GETs issued by the proxy.
    pub upstream_fetches: AtomicU64,
    /// Upstream bodies rejected because they did not match the digest.
    pub verify_failed: AtomicU64,
    /// Requests streamed without storing (no digest, or a range).
    pub passthrough: AtomicU64,
    /// Digest-less requests answered through the URL -> digest index.
    pub index_hits: AtomicU64,
    /// Mutable-route requests served from the store within their TTL or
    /// after a 304 revalidation.
    pub mutable_hits: AtomicU64,
    /// Mutable-route conditional requests sent upstream.
    pub revalidations: AtomicU64,
}

impl ProxyStats {
    fn to_json(&self) -> String {
        let load = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        serde_json::json!({
            "hits": load(&self.hits),
            "upstream_fetches": load(&self.upstream_fetches),
            "verify_failed": load(&self.verify_failed),
            "passthrough": load(&self.passthrough),
            "index_hits": load(&self.index_hits),
            "mutable_hits": load(&self.mutable_hits),
            "revalidations": load(&self.revalidations),
        })
        .to_string()
    }
}

type Fetch = Arc<OnceCell<Result<(), u16>>>;

struct Inner {
    store: PathBuf,
    upstream: Option<String>,
    routes: Routes,
    client: Client,
    inflight: Mutex<HashMap<String, Fetch>>,
    stats: Arc<ProxyStats>,
}

/// A bound, not yet serving, proxy.
pub struct Proxy {
    listener: TcpListener,
    inner: Arc<Inner>,
}

impl Proxy {
    /// Bind `listen`, creating `store`, with routes from
    /// `<store>/routes.toml` or the built-ins. `upstream` replaces `https://`
    /// as the origin base (`<upstream>/<host>/<path>`).
    pub async fn bind(
        listen: SocketAddr,
        store: PathBuf,
        upstream: Option<String>,
    ) -> io::Result<Self> {
        let routes = Routes::load(None, &store).map_err(io::Error::other)?;
        Self::bind_with_routes(listen, store, upstream, routes).await
    }

    pub async fn bind_with_routes(
        listen: SocketAddr,
        store: PathBuf,
        upstream: Option<String>,
        routes: Routes,
    ) -> io::Result<Self> {
        std::fs::create_dir_all(store.join("blobs"))?;
        std::fs::create_dir_all(store.join("tmp"))?;
        let client = asset_http_client("soldr proxy upstream")
            .map_err(|error| io::Error::other(error.to_string()))?;
        let upstream = upstream.map(|base| base.trim_end_matches('/').to_owned());
        Ok(Self {
            listener: TcpListener::bind(listen).await?,
            inner: Arc::new(Inner {
                store,
                upstream,
                routes,
                client,
                inflight: Mutex::new(HashMap::new()),
                stats: Arc::default(),
            }),
        })
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    pub fn stats(&self) -> Arc<ProxyStats> {
        Arc::clone(&self.inner.stats)
    }

    /// Serve forever; one request per connection.
    pub async fn serve(self) -> io::Result<()> {
        loop {
            let (socket, _) = self.listener.accept().await?;
            let inner = Arc::clone(&self.inner);
            tokio::spawn(async move {
                let _ = handle(&inner, socket).await;
                let _ = store::write_atomic(
                    &inner.store,
                    &inner.store.join("stats.json"),
                    inner.stats.to_json().as_bytes(),
                );
            });
        }
    }
}

struct Head {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
}

impl Head {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }
}

async fn read_head(socket: &mut TcpStream) -> io::Result<Head> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    while !buffer.windows(4).any(|window| window == b"\r\n\r\n") {
        let read = socket.read(&mut chunk).await?;
        if read == 0 || buffer.len() + read > MAX_HEAD_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "bad request head",
            ));
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
    let text = String::from_utf8_lossy(&buffer);
    let mut lines = text.split("\r\n");
    let mut request_line = lines.next().unwrap_or_default().split(' ');
    let method = request_line.next().unwrap_or_default().to_owned();
    let target = request_line.next().unwrap_or_default().to_owned();
    let headers = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(key, value)| (key.trim().to_ascii_lowercase(), value.trim().to_owned()))
        .collect();
    Ok(Head {
        method,
        target,
        headers,
    })
}

async fn respond_status(socket: &mut TcpStream, status: u16) -> io::Result<()> {
    let head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        reason(status)
    );
    socket.write_all(head.as_bytes()).await?;
    socket.shutdown().await
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        304 => "Not Modified",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        502 => "Bad Gateway",
        _ => "Status",
    }
}

fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// `(<host>, <path+query>)` for an origin-form `/<host>/<rest>` target.
fn split_target(target: &str) -> Option<(&str, &str)> {
    let rest = target.strip_prefix('/')?;
    let slash = rest.find('/')?;
    let (host, path) = rest.split_at(slash);
    (is_mirrored_host(host) && !path.contains("/../")).then_some((host, path))
}

async fn handle(inner: &Inner, mut socket: TcpStream) -> io::Result<()> {
    let head = read_head(&mut socket).await?;
    let head_only = match head.method.as_str() {
        "GET" => false,
        "HEAD" => true,
        _ => return respond_status(&mut socket, 405).await,
    };
    // Credentials are never relayed or cached; soldr clients send them direct.
    if head.header("authorization").is_some() || head.header("cookie").is_some() {
        return respond_status(&mut socket, 403).await;
    }
    let Some((host, path)) = split_target(&head.target) else {
        return respond_status(&mut socket, 400).await;
    };
    let url = match &inner.upstream {
        Some(base) => format!("{base}/{host}{path}"),
        None => format!("https://{host}{path}"),
    };
    let digest = head
        .header(MIRROR_SHA256_HEADER)
        .map(str::to_ascii_lowercase)
        .filter(|digest| is_sha256_hex(digest));
    let range = head.header("range");
    let route = inner.routes.matching(host, path);
    let immutable = route.is_some_and(|route| route.mode == Mode::Immutable);
    match (digest, range, route) {
        (_, Some(range), _) => stream_only(inner, &mut socket, &url, Some(range), head_only).await,
        (Some(digest), None, _) => {
            serve_digest(inner, &mut socket, &url, &digest, immutable, head_only).await
        }
        (None, None, Some(route)) if route.mode == Mode::Mutable => {
            serve_mutable(inner, &mut socket, &url, route, head_only).await
        }
        (None, None, Some(route)) => {
            if let Some(digest) = store::index_lookup(&inner.store, &url) {
                inner.stats.index_hits.fetch_add(1, Ordering::Relaxed);
                return serve_digest(inner, &mut socket, &url, &digest, true, head_only).await;
            }
            match route_digest(inner, route, &url, path).await {
                Some(digest) => {
                    serve_digest(inner, &mut socket, &url, &digest, true, head_only).await
                }
                None => stream_only(inner, &mut socket, &url, None, head_only).await,
            }
        }
        (None, None, None) => stream_only(inner, &mut socket, &url, None, head_only).await,
    }
}

async fn stream_only(
    inner: &Inner,
    socket: &mut TcpStream,
    url: &str,
    range: Option<&str>,
    head_only: bool,
) -> io::Result<()> {
    inner.stats.passthrough.fetch_add(1, Ordering::Relaxed);
    passthrough(inner, socket, url, range, head_only).await
}

/// The digest a route's verifier vouches for, if any.
async fn route_digest(inner: &Inner, route: &Route, url: &str, path: &str) -> Option<String> {
    match route.verifier {
        Verifier::None => None,
        Verifier::DigestInPath => routes::digest_in_path(path),
        Verifier::Sha256Sidecar => {
            if path
                .split('?')
                .next()
                .unwrap_or_default()
                .ends_with(".sha256")
            {
                return None;
            }
            let sidecar = format!("{url}.sha256");
            inner.stats.upstream_fetches.fetch_add(1, Ordering::Relaxed);
            let mut response = upstream_get(inner, &sidecar, &[]).await.ok()?;
            if response.status() != 200 {
                return None;
            }
            let body = read_body(&mut response, 4096).await.ok()?;
            routes::parse_sidecar(&body)
        }
    }
}

async fn read_body(response: &mut kernal_api::http::Response, limit: usize) -> io::Result<Vec<u8>> {
    let mut body = Vec::new();
    while let Some(chunk) = next_asset_chunk(response).await? {
        body.extend_from_slice(chunk.as_ref());
        if body.len() > limit {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "body too large"));
        }
    }
    Ok(body)
}

fn header_str<'a>(response: &'a kernal_api::http::Response, name: &str) -> Option<&'a str> {
    response
        .header(name)
        .and_then(|value| std::str::from_utf8(value).ok())
}

/// A mutable route: serve the cached body within its TTL, else revalidate.
async fn serve_mutable(
    inner: &Inner,
    socket: &mut TcpStream,
    url: &str,
    route: &Route,
    head_only: bool,
) -> io::Result<()> {
    let cached = store::mutable_load(&inner.store, url);
    let ttl_ms = u128::from(route.ttl_secs) * 1000;
    if let Some(entry) = &cached {
        if store::now_ms().saturating_sub(entry.fetched_ms) < ttl_ms {
            inner.stats.mutable_hits.fetch_add(1, Ordering::Relaxed);
            return serve_file(socket, &entry.body, head_only).await;
        }
    }
    let mut conditional = Vec::new();
    if let Some(entry) = &cached {
        inner.stats.revalidations.fetch_add(1, Ordering::Relaxed);
        if let Some(etag) = &entry.etag {
            conditional.push(("if-none-match", etag.as_str()));
        }
        if let Some(modified) = &entry.last_modified {
            conditional.push(("if-modified-since", modified.as_str()));
        }
    }
    inner.stats.upstream_fetches.fetch_add(1, Ordering::Relaxed);
    let Ok(mut response) = upstream_get(inner, url, &conditional).await else {
        return respond_status(socket, 502).await;
    };
    let etag = header_str(&response, "etag").map(str::to_owned);
    let modified = header_str(&response, "last-modified").map(str::to_owned);
    match (response.status(), &cached) {
        (304, Some(entry)) => {
            // Keep the cached validators when the 304 omits them.
            let etag = etag.as_deref().or(entry.etag.as_deref());
            let modified = modified.as_deref().or(entry.last_modified.as_deref());
            store::mutable_store(&inner.store, url, None, etag, modified)?;
            inner.stats.mutable_hits.fetch_add(1, Ordering::Relaxed);
            serve_file(socket, &entry.body, head_only).await
        }
        (200, _) => {
            let Ok(body) = read_body(&mut response, MAX_MUTABLE_BYTES).await else {
                return respond_status(socket, 502).await;
            };
            store::mutable_store(
                &inner.store,
                url,
                Some(&body),
                etag.as_deref(),
                modified.as_deref(),
            )?;
            let entry = store::mutable_load(&inner.store, url)
                .ok_or_else(|| io::Error::other("mutable entry vanished"))?;
            serve_file(socket, &entry.body, head_only).await
        }
        (404, _) => respond_status(socket, 404).await,
        _ => respond_status(socket, 502).await,
    }
}

async fn serve_digest(
    inner: &Inner,
    socket: &mut TcpStream,
    url: &str,
    digest: &str,
    index: bool,
    head_only: bool,
) -> io::Result<()> {
    let blob = blob_path(&inner.store, digest);
    if blob.is_file() {
        inner.stats.hits.fetch_add(1, Ordering::Relaxed);
        store::touch(&blob);
        if index {
            let _ = store::index_record(&inner.store, url, digest);
        }
        return serve_file(socket, &blob, head_only).await;
    }
    let cell = Arc::clone(inner.inflight.lock().entry(digest.to_owned()).or_default());
    let outcome = *cell
        .get_or_init(|| fetch_and_store(inner, url, digest))
        .await;
    {
        let mut inflight = inner.inflight.lock();
        if inflight
            .get(digest)
            .is_some_and(|entry| Arc::ptr_eq(entry, &cell))
        {
            inflight.remove(digest);
        }
    }
    match outcome {
        Ok(()) => {
            if index {
                let _ = store::index_record(&inner.store, url, digest);
            }
            serve_file(socket, &blob, head_only).await
        }
        Err(status) => respond_status(socket, status).await,
    }
}

/// One upstream GET into a temp file; renamed to the blob only on a match.
async fn fetch_and_store(inner: &Inner, url: &str, digest: &str) -> Result<(), u16> {
    if blob_path(&inner.store, digest).is_file() {
        return Ok(());
    }
    inner.stats.upstream_fetches.fetch_add(1, Ordering::Relaxed);
    let mut response = upstream_get(inner, url, &[]).await.map_err(|_| 502u16)?;
    match response.status() {
        200 => {}
        404 => return Err(404),
        _ => return Err(502),
    }
    let mut temp = tempfile::NamedTempFile::new_in(inner.store.join("tmp")).map_err(|_| 502u16)?;
    let mut hasher = Sha256Hasher::new();
    while let Some(chunk) = next_asset_chunk(&mut response).await.map_err(|_| 502u16)? {
        hasher.update(chunk.as_ref());
        io::Write::write_all(&mut temp, chunk.as_ref()).map_err(|_| 502u16)?;
    }
    if hasher.finalize().to_hex() != digest {
        inner.stats.verify_failed.fetch_add(1, Ordering::Relaxed);
        eprintln!(
            "soldr proxy: {} failed sha256 verification; not stored",
            safe_asset_url(url)
        );
        return Err(502);
    }
    temp.as_file().sync_all().map_err(|_| 502u16)?;
    let blob = blob_path(&inner.store, digest);
    std::fs::create_dir_all(blob.parent().unwrap_or(&inner.store)).map_err(|_| 502u16)?;
    temp.persist(&blob).map_err(|_| 502u16)?;
    Ok(())
}

async fn upstream_get(
    inner: &Inner,
    url: &str,
    extra: &[(&'static str, &str)],
) -> io::Result<kernal_api::http::Response> {
    let mut request = get_request(&inner.client, url).header("accept-encoding", "identity");
    for (name, value) in extra {
        request = request.header(name, (*value).to_owned());
    }
    // Straight to the origin: never re-enter `SOLDR_DOWNLOAD_MIRROR` (which
    // may name this proxy).
    request.execute(url, &[]).await
}

/// Relay an upstream response without storing it.
async fn passthrough(
    inner: &Inner,
    socket: &mut TcpStream,
    url: &str,
    range: Option<&str>,
    head_only: bool,
) -> io::Result<()> {
    inner.stats.upstream_fetches.fetch_add(1, Ordering::Relaxed);
    let extra: Vec<(&'static str, &str)> =
        range.map(|range| ("range", range)).into_iter().collect();
    let Ok(mut response) = upstream_get(inner, url, &extra).await else {
        return respond_status(socket, 502).await;
    };
    let status = response.status();
    let mut head = format!(
        "HTTP/1.1 {status} {}\r\nConnection: close\r\n",
        reason(status)
    );
    if let Some(length) = response.content_length() {
        head.push_str(&format!("Content-Length: {length}\r\n"));
    }
    for name in ["content-range", "accept-ranges", "etag", "last-modified"] {
        if let Some(value) = response
            .header(name)
            .and_then(|v| std::str::from_utf8(v).ok())
        {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
    }
    head.push_str("\r\n");
    socket.write_all(head.as_bytes()).await?;
    if !head_only {
        while let Some(chunk) = next_asset_chunk(&mut response).await? {
            socket.write_all(chunk.as_ref()).await?;
        }
    }
    socket.shutdown().await
}

async fn serve_file(socket: &mut TcpStream, blob: &Path, head_only: bool) -> io::Result<()> {
    let file = std::fs::File::open(blob)?;
    let length = file.metadata()?.len();
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {length}\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n"
    );
    socket.write_all(head.as_bytes()).await?;
    if !head_only {
        send_body(socket, file, length).await?;
    }
    socket.shutdown().await
}

/// `sendfile(2)` where the host has it, a buffered copy elsewhere.
async fn send_body(socket: &mut TcpStream, file: std::fs::File, length: u64) -> io::Result<()> {
    if crate::platform::fs::sendfile::send_file(socket, &file, length).await? {
        return Ok(());
    }
    let mut file = tokio::fs::File::from_std(file);
    tokio::io::copy(&mut file, socket).await.map(|_| ())
}
