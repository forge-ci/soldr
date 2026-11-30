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
//! Package ecosystems ([`ecosystems`]): named endpoints (`/pypi/simple/`,
//! `/npm/`, `/goproxy/`, `/rustup/`, `/crates/`, `/gh/`) with index-body
//! rewriting, and `index-digest` verifiers fed by the indexes the proxy
//! serves. 404/410 answers are cached for a route's `negative_ttl_secs`; a
//! mutable body is served up to `max_stale_secs` past its TTL while the
//! upstream is unreachable. `stats.json` carries per-route bytes served,
//! fetched from upstream and saved (served from the store).
//!
//! Verified catalogue archives can populate the shared extracted-tree store.

use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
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
use ecosystems::{Expect, Sha512};
use routes::{IndexKind, Mode, Route, Routes, Verifier};
use store::blob_path;

#[path = "proxy/actions_cache.rs"]
mod actions_cache;
#[path = "proxy/archive_indexes.rs"]
mod archive_indexes;
#[path = "proxy/ecosystems.rs"]
pub mod ecosystems;
#[path = "proxy/index_response.rs"]
mod index_response;
#[path = "proxy/oci.rs"]
mod oci;
#[path = "proxy/policy.rs"]
pub mod policy;
#[path = "proxy/quota.rs"]
pub mod quota;
#[path = "proxy/routes.rs"]
pub mod routes;
#[path = "proxy/stats.rs"]
mod stats;
use index_response::{serve_cached_index, serve_index};
pub use stats::{ProxyStats, RouteBytes};
#[path = "proxy/store.rs"]
pub mod store;
#[path = "proxy/tree_worker.rs"]
mod tree_worker;

const MAX_HEAD_BYTES: usize = 16 * 1024;
/// Largest mutable-route body (an index or manifest) held in memory.
const MAX_MUTABLE_BYTES: usize = 64 << 20;

#[derive(Clone)]
enum VerifiedBlob {
    Stored(String),
    Temporary(Arc<tempfile::NamedTempFile>),
}

type Fetch = Arc<OnceCell<Result<VerifiedBlob, u16>>>;

struct Inner {
    store: PathBuf,
    upstream: Option<String>,
    routes: Routes,
    client: Client,
    actions_client: Option<Client>,
    inflight: Mutex<HashMap<(String, String), Fetch>>,
    stats: Arc<ProxyStats>,
    tree_root: Option<PathBuf>,
    trees: Option<tree_worker::TreeWorker>,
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
        for dir in std::iter::once(std::borrow::Cow::Borrowed(store.as_path())).chain(
            routes
                .quotas
                .tiers
                .keys()
                .map(|tier| policy::tier_store(&store, Some(tier))),
        ) {
            std::fs::create_dir_all(dir.join("blobs"))?;
            std::fs::create_dir_all(dir.join("tmp"))?;
        }
        let client = asset_http_client("soldr proxy upstream")
            .map_err(|error| io::Error::other(error.to_string()))?;
        let upstream = upstream.map(|base| base.trim_end_matches('/').to_owned());
        let listener = TcpListener::bind(listen).await?;
        let stats = Arc::new(ProxyStats::default());
        let tree_root = crate::fetch::extract_cache::root(store.join("trees"));
        let trees = tree_root.as_ref().and_then(|root| {
            match tree_worker::TreeWorker::start(root.clone(), store.clone(), Arc::clone(&stats)) {
                Ok(worker) => Some(worker),
                Err(error) => {
                    eprintln!("soldr proxy: could not start background extraction: {error}");
                    stats.tree_extract_failed.fetch_add(1, Ordering::Relaxed);
                    None
                }
            }
        });
        Ok(Self {
            listener,
            inner: Arc::new(Inner {
                actions_client: actions_cache::enabled(&store)
                    .then(|| {
                        crate::fetch::stream_download::asset_http_client_no_redirect(
                            "Actions results",
                        )
                    })
                    .transpose()
                    .map_err(io::Error::other)?,
                store,
                upstream,
                routes,
                client,
                inflight: Mutex::new(HashMap::new()),
                stats,
                tree_root,
                trees,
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
        let mut gc = tokio::time::interval(std::time::Duration::from_secs(
            self.inner.routes.quotas.interval_secs,
        ));
        gc.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut sweep: Option<tokio::task::JoinHandle<()>> = None;
        loop {
            let (socket, _) = tokio::select! {
                result = self.listener.accept() => result?,
                _ = gc.tick(), if !self.inner.routes.quotas.tiers.is_empty() => {
                    if sweep.as_ref().is_none_or(tokio::task::JoinHandle::is_finished) {
                        let inner = Arc::clone(&self.inner);
                        sweep = Some(tokio::task::spawn_blocking(move || {
                            if let Err(error) = quota::gc(&inner.store, &inner.routes.quotas) {
                                eprintln!("soldr proxy WARN: quota GC failed: {error}");
                            }
                        }));
                    }
                    continue;
                }
            };
            let inner = Arc::clone(&self.inner);
            tokio::spawn(async move {
                let _ = handle(&inner, socket).await;
                inner.stats.persist(&inner.store);
            });
        }
    }
}

struct Head {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Head {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }
}

async fn read_head(socket: &mut (impl AsyncReadExt + Unpin)) -> io::Result<Head> {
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
    let split = buffer
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .unwrap();
    let headers = String::from_utf8_lossy(&buffer[..split]);
    let mut lines = headers.split("\r\n");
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
        body: buffer[split + 4..].to_vec(),
    })
}

async fn respond_status(socket: &mut (impl AsyncWriteExt + Unpin), status: u16) -> io::Result<()> {
    let head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        reason(status)
    );
    socket.write_all(head.as_bytes()).await?;
    socket.shutdown().await
}

fn reason(status: u16) -> &'static str {
    kernal_api::http::status_reason(status).unwrap_or("Status")
}

fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_proxied_host(host: &str) -> bool {
    is_mirrored_host(host) || ecosystems::ECOSYSTEM_HOSTS.contains(&host)
}

/// `(<host>, <path+query>)` for a named endpoint or an origin-form
/// `/<host>/<rest>` target, and whether it was a named endpoint.
fn split_target(target: &str) -> Option<(String, String, bool)> {
    let (host, path, named) = match ecosystems::resolve_named(target) {
        Some((host, path)) => (host.to_owned(), path, true),
        None => {
            let rest = target.strip_prefix('/')?;
            let slash = rest.find('/')?;
            let (host, path) = rest.split_at(slash);
            (host.to_owned(), path.to_owned(), false)
        }
    };
    (is_proxied_host(&host) && !path.contains("/../")).then_some((host, path, named))
}

/// One parsed client request.
struct Req<'a> {
    url: String,
    host: String,
    path: String,
    route: Option<&'a Route>,
    cache: std::borrow::Cow<'a, Path>,
    /// Reached through a named endpoint: index bodies are rewritten.
    named: bool,
    /// The client's `Host`, the base rewritten index URLs point at.
    proxy_host: String,
    /// The client's `Accept`, relayed upstream: PyPI and npm pick the index
    /// format (HTML or JSON, full or abbreviated packument) from it.
    accept: Option<String>,
    head_only: bool,
    cache_available: bool,
}

impl Req<'_> {
    /// The mutable-store key: one body per URL and `Accept` (nginx keys the
    /// same way), so each index format is cached separately.
    fn mutable_key(&self) -> String {
        match &self.accept {
            Some(accept) => format!("{}|accept={accept}", self.url),
            None => self.url.clone(),
        }
    }

    fn accept_header(&self) -> Vec<(&'static str, &str)> {
        self.accept
            .as_deref()
            .map(|accept| ("accept", accept))
            .into_iter()
            .collect()
    }

    fn tier(&self) -> &str {
        self.route
            .and_then(|route| route.tier.as_deref())
            .unwrap_or(policy::DEFAULT_TIER)
    }

    fn label(&self) -> &str {
        self.route.map_or("-", |route| route.prefix.as_str())
    }
}

fn origin_url(inner: &Inner, host: &str, path: &str) -> String {
    match &inner.upstream {
        Some(base) => format!("{base}/{host}{path}"),
        None => format!("https://{host}{path}"),
    }
}

async fn tree_hit(inner: &Inner, socket: &mut TcpStream, head: &Head) -> io::Result<()> {
    let Some(key) = head.target.strip_prefix("/_soldr/tree-hit/") else {
        return respond_status(socket, 400).await;
    };
    if !is_sha256_hex(key)
        || key.bytes().any(|byte| byte.is_ascii_uppercase())
        || !head.body.is_empty()
        || head.header("transfer-encoding").is_some()
        || head
            .headers
            .iter()
            .filter(|(name, _)| name == "content-length")
            .any(|(_, value)| value != "0")
    {
        return respond_status(socket, 400).await;
    }
    if !inner
        .tree_root
        .as_ref()
        .is_some_and(|root| root.join("v1").join(key).join("stamp.json").is_file())
    {
        return respond_status(socket, 404).await;
    }
    inner.stats.tree_hits.fetch_add(1, Ordering::Relaxed);
    respond_status(socket, 204).await
}

async fn handle(inner: &Inner, mut socket: TcpStream) -> io::Result<()> {
    let head = read_head(&mut socket).await?;
    if inner.actions_client.is_some() && actions_cache::is_target(&head.target) {
        return actions_cache::handle(inner, &mut socket, head).await;
    }
    let head_only = match head.method.as_str() {
        "GET" => false,
        "HEAD" => true,
        "POST" if head.target.starts_with("/_soldr/tree-hit") => false,
        _ => return respond_status(&mut socket, 405).await,
    };
    if oci::is_target(&head.target) {
        let _lease = quota::lease(&inner.store).await?;
        return oci::handle(inner, &mut socket, &head).await;
    }
    // Credentials are never relayed or cached on download routes.
    if head.header("authorization").is_some() || head.header("cookie").is_some() {
        return respond_status(&mut socket, 403).await;
    }
    if head.method == "POST" {
        return tree_hit(inner, &mut socket, &head).await;
    }
    let Some((host, path, named)) = split_target(&head.target) else {
        return respond_status(&mut socket, 400).await;
    };
    let route = inner.routes.matching(&host, &path);
    let req = Req {
        url: origin_url(inner, &host, &path),
        route,
        cache: policy::tier_store(&inner.store, route.and_then(|route| route.tier.as_deref())),
        proxy_host: head.header("host").unwrap_or("localhost").to_owned(),
        accept: head.header("accept").map(str::to_owned),
        host,
        path,
        named,
        head_only,
        cache_available: true,
    };
    let digest = head
        .header(MIRROR_SHA256_HEADER)
        .map(str::to_ascii_lowercase)
        .filter(|digest| is_sha256_hex(digest));
    serve_download(inner, &mut socket, req, digest, head.header("range")).await
}

async fn serve_download(
    inner: &Inner,
    socket: &mut TcpStream,
    mut req: Req<'_>,
    digest: Option<String>,
    range: Option<&str>,
) -> io::Result<()> {
    // The Go client verifies module contents against its own trust policy.
    if req.host == "proxy.golang.org" {
        return stream_only(inner, socket, &req, range).await;
    }
    // The lease protects all cache files used by this request, including a
    // stale mutable body during revalidation and a blob being streamed.
    let lease = quota::lease(&req.cache).await;
    req.cache_available = lease.is_ok();
    // A PyPI index hash takes precedence over URL records and client hints.
    if req.host == "files.pythonhosted.org"
        && range.is_none()
        && req
            .route
            .is_some_and(|route| route.verifier == Verifier::IndexDigest)
    {
        if let Some(expect) = index_digest(inner, &req).await {
            return serve_digest(inner, socket, &req, &expect, false).await;
        }
    }
    if let Some(route) = req
        .route
        .filter(|route| req.cache_available && route.negative_ttl_secs > 0)
    {
        if let Some(status) = store::negative_lookup(&req.cache, &req.url, route.negative_ttl_secs)
        {
            inner.stats.negative_hits.fetch_add(1, Ordering::Relaxed);
            inner.stats.request(req.label(), true);
            return respond_status(socket, status).await;
        }
    }
    let immutable = req.route.is_some_and(|route| route.mode == Mode::Immutable);
    match (digest, range, req.route) {
        (_, Some(range), _) => stream_only(inner, socket, &req, Some(range)).await,
        (Some(digest), None, _) => {
            serve_digest(inner, socket, &req, &Expect::Sha256(digest), immutable).await
        }
        (None, None, Some(route)) if route.mode == Mode::Mutable => {
            serve_mutable(inner, socket, &req, route).await
        }
        (None, None, Some(route)) => {
            if let Some(digest) = req
                .cache_available
                .then(|| store::index_lookup(&req.cache, &req.url))
                .flatten()
            {
                inner.stats.index_hits.fetch_add(1, Ordering::Relaxed);
                let expect = Expect::Sha256(digest);
                return serve_digest(inner, socket, &req, &expect, true).await;
            }
            match route_digest(inner, route, &req).await {
                Some(expect) => serve_digest(inner, socket, &req, &expect, true).await,
                None => stream_only(inner, socket, &req, None).await,
            }
        }
        (None, None, None) => stream_only(inner, socket, &req, None).await,
    }
}

async fn stream_only(
    inner: &Inner,
    socket: &mut TcpStream,
    req: &Req<'_>,
    range: Option<&str>,
) -> io::Result<()> {
    inner.stats.passthrough.fetch_add(1, Ordering::Relaxed);
    inner.stats.request(req.label(), false);
    passthrough(inner, socket, req, range).await
}

/// The digest a route's verifier vouches for, if any.
async fn route_digest(inner: &Inner, route: &Route, req: &Req<'_>) -> Option<Expect> {
    match route.verifier {
        Verifier::None => None,
        Verifier::DigestInPath => routes::digest_in_path(&req.path).map(Expect::Sha256),
        Verifier::Sha256Sidecar => {
            if req
                .path
                .split('?')
                .next()
                .unwrap_or_default()
                .ends_with(".sha256")
            {
                return None;
            }
            let sidecar = format!("{}.sha256", req.url);
            inner.stats.upstream_fetches.fetch_add(1, Ordering::Relaxed);
            let mut response = upstream_get(inner, &sidecar, &[]).await.ok()?;
            if response.status() != 200 {
                return None;
            }
            let body = read_body(&mut response, 4096).await.ok()?;
            routes::parse_sidecar(&body).map(Expect::Sha256)
        }
        Verifier::IndexDigest => index_digest(inner, req).await,
    }
}

/// The digest an index recorded for this artifact; on a miss, fetch the
/// artifact's index when its location follows from the URL.
async fn index_digest(inner: &Inner, req: &Req<'_>) -> Option<Expect> {
    let key =
        archive_indexes::expect_key(&req.host, req.path.split('?').next().unwrap_or_default());
    let lookup = || store::expect_lookup(&inner.store, &key).and_then(|t| Expect::decode(&t));
    if let Some(expect) = lookup() {
        return Some(expect);
    }
    let (host, path, kind) = ecosystems::index_for(&req.host, &req.path)?;
    let url = origin_url(inner, host, &path);
    inner.stats.upstream_fetches.fetch_add(1, Ordering::Relaxed);
    let mut response = upstream_get(inner, &url, &[]).await.ok()?;
    if response.status() != 200 {
        return None;
    }
    let body = read_body(&mut response, MAX_MUTABLE_BYTES).await.ok()?;
    inner.stats.account(
        req.label(),
        RouteBytes {
            upstream: body.len() as u64,
            ..RouteBytes::default()
        },
    );
    let entries = ecosystems::parse_index_at(kind, host, &path, &body);
    let mut matched = None;
    for (artifact, expect) in entries {
        let _ = store::expect_record(&inner.store, &artifact, &expect.encode());
        if artifact == key {
            matched = Some(expect);
        }
    }
    matched
}

fn record_index(inner: &Inner, kind: IndexKind, host: &str, path: &str, body: &[u8]) -> bool {
    ecosystems::parse_index_at(kind, host, path, body)
        .into_iter()
        .all(|(key, expect)| store::expect_record(&inner.store, &key, &expect.encode()).is_ok())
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

/// Remember a 404/410 so the route's `negative_ttl_secs` answers it.
fn note_status(req: &Req<'_>, status: u16) {
    if matches!(status, 404 | 410) && req.route.is_some_and(|r| r.negative_ttl_secs > 0) {
        let _ = store::negative_record(&req.cache, &req.url, status);
    }
}

/// A mutable route: serve the cached body within its TTL, else revalidate;
/// serve it up to `max_stale_secs` longer while the upstream fails.
async fn serve_mutable(
    inner: &Inner,
    socket: &mut TcpStream,
    req: &Req<'_>,
    route: &Route,
) -> io::Result<()> {
    let key = req.mutable_key();
    let cached = req
        .cache_available
        .then(|| store::mutable_load(&req.cache, &key))
        .flatten()
        .and_then(|entry| std::fs::read(&entry.body).ok().map(|body| (entry, body)));
    let ttl_ms = u128::from(route.ttl_secs) * 1000;
    let age = |entry: &store::MutableEntry| store::now_ms().saturating_sub(entry.fetched_ms);
    if cached
        .as_ref()
        .is_some_and(|(entry, _)| age(entry) < ttl_ms)
    {
        let (entry, body) = cached.expect("fresh cached entry");
        store::touch(&entry.body);
        inner.stats.mutable_hits.fetch_add(1, Ordering::Relaxed);
        inner.stats.request(req.label(), true);
        return serve_cached_index(inner, socket, req, route, entry, body).await;
    }
    let mut conditional = req.accept_header();
    if let Some((entry, _)) = &cached {
        inner.stats.revalidations.fetch_add(1, Ordering::Relaxed);
        if let Some(etag) = &entry.etag {
            conditional.push(("if-none-match", etag.as_str()));
        }
        if let Some(modified) = &entry.last_modified {
            conditional.push(("if-modified-since", modified.as_str()));
        }
    }
    inner.stats.upstream_fetches.fetch_add(1, Ordering::Relaxed);
    let response = upstream_get(inner, &req.url, &conditional).await;
    let status = response.as_ref().map_or(502, |response| response.status());
    if status >= 500 || response.is_err() {
        let stale_ms = ttl_ms + u128::from(route.max_stale_secs) * 1000;
        if let Some((entry, body)) = cached.filter(|(entry, _)| age(entry) < stale_ms) {
            store::touch(&entry.body);
            inner.stats.stale_served.fetch_add(1, Ordering::Relaxed);
            inner.stats.request(req.label(), true);
            return serve_cached_index(inner, socket, req, route, entry, body).await;
        }
        inner.stats.request(req.label(), false);
        return respond_status(socket, 502).await;
    }
    inner
        .stats
        .request(req.label(), status == 304 && cached.is_some());
    let mut response = response?;
    let etag = header_str(&response, "etag").map(str::to_owned);
    let modified = header_str(&response, "last-modified").map(str::to_owned);
    let content_type = header_str(&response, "content-type").map(str::to_owned);
    match (status, cached) {
        (304, Some((entry, body))) => {
            // Keep the cached validators when the 304 omits them.
            let meta = store::MutableMeta {
                etag: etag.as_deref().or(entry.etag.as_deref()),
                last_modified: modified.as_deref().or(entry.last_modified.as_deref()),
                content_type: entry.content_type.as_deref(),
            };
            let _ = store::mutable_store(&req.cache, &key, None, &meta);
            store::touch(&entry.body);
            inner.stats.mutable_hits.fetch_add(1, Ordering::Relaxed);
            serve_index(
                inner,
                socket,
                req,
                route.index,
                body,
                meta.content_type,
                true,
            )
            .await
        }
        (200, _) => {
            let Ok(body) = read_body(&mut response, MAX_MUTABLE_BYTES).await else {
                return respond_status(socket, 502).await;
            };
            inner.stats.account(
                req.label(),
                RouteBytes {
                    upstream: body.len() as u64,
                    ..RouteBytes::default()
                },
            );
            let meta = store::MutableMeta {
                etag: etag.as_deref(),
                last_modified: modified.as_deref(),
                content_type: content_type.as_deref(),
            };
            serve_new_index(inner, socket, req, route, &key, body, &meta).await
        }
        (404 | 410, _) => {
            note_status(req, status);
            respond_status(socket, status).await
        }
        _ => respond_status(socket, 502).await,
    }
}

async fn serve_new_index(
    inner: &Inner,
    socket: &mut TcpStream,
    req: &Req<'_>,
    route: &Route,
    key: &str,
    body: Vec<u8>,
    meta: &store::MutableMeta<'_>,
) -> io::Result<()> {
    if let Some(&max_bytes) = inner.routes.quotas.tiers.get(req.tier()) {
        quota::warn_overage(req.tier(), body.len() as u64, max_bytes);
    }
    let rewrite = route
        .index
        .filter(|kind| record_index(inner, *kind, &req.host, &req.path, &body));
    if req.cache_available && rewrite == route.index {
        let _ = store::mutable_store(&req.cache, key, Some(&body), meta);
    }
    serve_index(inner, socket, req, rewrite, body, meta.content_type, false).await
}

async fn serve_digest(
    inner: &Inner,
    socket: &mut TcpStream,
    req: &Req<'_>,
    expect: &Expect,
    index: bool,
) -> io::Result<()> {
    if let Expect::Sha256(digest) = expect {
        let blob = blob_path(&req.cache, digest);
        if let Some(file) = req.cache_available.then(|| open_blob(&blob)).flatten() {
            inner.stats.hits.fetch_add(1, Ordering::Relaxed);
            store::touch(&blob);
            if index {
                let _ = store::index_record(&req.cache, &req.url, digest);
            }
            inner.stats.request(req.label(), true);
            return serve_file(inner, socket, req, file, true).await;
        }
    }
    inner.stats.request(req.label(), false);
    let key = (req.tier().to_owned(), expect.encode());
    let cell = Arc::clone(inner.inflight.lock().entry(key.clone()).or_default());
    let outcome = cell
        .get_or_init(|| fetch_and_store(inner, req, expect))
        .await
        .clone();
    {
        let mut inflight = inner.inflight.lock();
        if inflight
            .get(&key)
            .is_some_and(|entry| Arc::ptr_eq(entry, &cell))
        {
            inflight.remove(&key);
        }
    }
    match outcome {
        Ok(VerifiedBlob::Stored(digest)) => {
            if let Some(file) = open_blob(&blob_path(&req.cache, &digest)) {
                if index {
                    let _ = store::index_record(&req.cache, &req.url, &digest);
                }
                return serve_file(inner, socket, req, file, false).await;
            }
            respond_status(socket, 502).await
        }
        Ok(VerifiedBlob::Temporary(temp)) => {
            let file = open_blob(temp.path())
                .ok_or_else(|| io::Error::other("verified temporary blob vanished"))?;
            serve_file(inner, socket, req, file, false).await
        }
        Err(status) => respond_status(socket, status).await,
    }
}

/// One upstream GET into a temp file, renamed to its sha256 blob only when
/// it matches `expect`. Returns the blob's sha256.
async fn fetch_and_store(
    inner: &Inner,
    req: &Req<'_>,
    expect: &Expect,
) -> Result<VerifiedBlob, u16> {
    inner.stats.upstream_fetches.fetch_add(1, Ordering::Relaxed);
    let mut response = upstream_get(inner, &req.url, &[])
        .await
        .map_err(|_| 502u16)?;
    match response.status() {
        200 => {}
        status @ (404 | 410) => {
            note_status(req, status);
            return Err(status);
        }
        _ => return Err(502),
    }
    let cache_temp = req
        .cache_available
        .then(|| tempfile::NamedTempFile::new_in(req.cache.join("tmp")).ok())
        .flatten();
    let mut publish = cache_temp.is_some();
    let mut temp = cache_temp
        .map_or_else(tempfile::NamedTempFile::new, Ok)
        .map_err(|_| 502u16)?;
    let mut hasher = Sha256Hasher::new();
    let mut sha512 = Sha512::default();
    let mut upstream = 0u64;
    while let Some(chunk) = next_asset_chunk(&mut response).await.map_err(|_| 502u16)? {
        hasher.update(chunk.as_ref());
        if matches!(expect, Expect::Sha512(_)) {
            sha512.update(chunk.as_ref());
        }
        if let Err(error) = io::Write::write_all(&mut temp, chunk.as_ref()) {
            if !publish {
                eprintln!("soldr proxy: verified download spool failed: {error}");
                return Err(502);
            }
            temp = store::move_spool(&temp, upstream, chunk.as_ref()).map_err(|_| 502u16)?;
            publish = false;
        }
        upstream += chunk.as_ref().len() as u64;
    }
    inner.stats.account(
        req.label(),
        RouteBytes {
            upstream,
            ..RouteBytes::default()
        },
    );
    let digest = hasher.finalize().to_hex();
    let verified = match expect {
        Expect::Sha256(expected) => *expected == digest,
        Expect::Sha512(expected) => *expected == sha512.finalize_base64(),
    };
    if !verified {
        inner.stats.verify_failed.fetch_add(1, Ordering::Relaxed);
        eprintln!(
            "soldr proxy: {} failed {} verification; not stored",
            safe_asset_url(&req.url),
            expect.encode().split(' ').next().unwrap_or_default()
        );
        return Err(502);
    }
    let blob = blob_path(&req.cache, &digest);
    if !publish
        || temp.as_file().sync_all().is_err()
        || std::fs::create_dir_all(blob.parent().unwrap_or(&req.cache)).is_err()
    {
        return Ok(VerifiedBlob::Temporary(Arc::new(temp)));
    }
    if let Some(&max_bytes) = inner.routes.quotas.tiers.get(req.tier()) {
        quota::warn_overage(req.tier(), upstream, max_bytes);
    }
    if let Err(error) = temp.persist(&blob) {
        return Ok(VerifiedBlob::Temporary(Arc::new(error.file)));
    }
    if let Some(worker) = &inner.trees {
        worker.enqueue(&req.cache, &digest);
    }
    Ok(VerifiedBlob::Stored(digest))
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
    req: &Req<'_>,
    range: Option<&str>,
) -> io::Result<()> {
    inner.stats.upstream_fetches.fetch_add(1, Ordering::Relaxed);
    let mut extra = req.accept_header();
    extra.extend(range.map(|range| ("range", range)));
    let Ok(mut response) = upstream_get(inner, &req.url, &extra).await else {
        return respond_status(socket, 502).await;
    };
    let status = response.status();
    note_status(req, status);
    let mut head = format!(
        "HTTP/1.1 {status} {}\r\nConnection: close\r\n",
        reason(status)
    );
    if let Some(length) = response.content_length() {
        head.push_str(&format!("Content-Length: {length}\r\n"));
    }
    for name in [
        "content-type",
        "content-range",
        "accept-ranges",
        "etag",
        "last-modified",
    ] {
        if let Some(value) = header_str(&response, name) {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
    }
    head.push_str("\r\n");
    socket.write_all(head.as_bytes()).await?;
    let mut relayed = 0u64;
    if !req.head_only {
        while let Some(chunk) = next_asset_chunk(&mut response).await? {
            socket.write_all(chunk.as_ref()).await?;
            relayed += chunk.as_ref().len() as u64;
        }
    }
    inner.stats.account(
        req.label(),
        RouteBytes {
            served: relayed,
            upstream: relayed,
            ..RouteBytes::default()
        },
    );
    socket.shutdown().await
}

fn open_blob(path: &Path) -> Option<(std::fs::File, u64)> {
    let file = std::fs::File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    meta.is_file().then_some((file, meta.len()))
}

async fn serve_file(
    inner: &Inner,
    socket: &mut TcpStream,
    req: &Req<'_>,
    (file, length): (std::fs::File, u64),
    from_store: bool,
) -> io::Result<()> {
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {length}\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n"
    );
    socket.write_all(head.as_bytes()).await?;
    if !req.head_only {
        send_body(socket, file, length).await?;
        inner.stats.account(
            req.label(),
            RouteBytes {
                served: length,
                saved: if from_store { length } else { 0 },
                ..RouteBytes::default()
            },
        );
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
