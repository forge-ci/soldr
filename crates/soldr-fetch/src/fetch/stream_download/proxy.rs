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
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use kernal_api::{hash::Sha256Hasher, http::Client};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use super::{is_mirrored_host, MIRROR_SHA256_HEADER};
use crate::fetch::stream_download::{
    asset_http_client, asset_http_client_no_redirect, get_request, next_asset_chunk,
    safe_asset_url, MAX_REDIRECT_HOPS,
};
use crate::platform::sync::Mutex;
use download::{passthrough, relay_private_redirect, revalidate_index, signed_url, upstream_get};
use ecosystems::Expect;
use routes::{IndexKind, Mode, Route, Routes, Verifier};

#[path = "proxy/actions_cache.rs"]
mod actions_cache;
#[path = "proxy/archive_indexes.rs"]
mod archive_indexes;
#[path = "proxy/download.rs"]
mod download;
#[path = "proxy/ecosystems.rs"]
pub mod ecosystems;
#[path = "proxy/go_sum.rs"]
mod go_sum;
#[path = "proxy/host.rs"]
mod host;
pub use host::HostOptions;
#[path = "proxy/index_response.rs"]
mod index_response;
#[path = "proxy/oci.rs"]
mod oci;
pub use oci::hosts::containerd_hosts_toml;
#[path = "proxy/peer.rs"]
mod peer;
pub use peer::{peer_listen_addr, peer_probe, PeerOptions};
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
#[path = "proxy/verified.rs"]
mod verified;
use store::blob_path;
use verified::{send_body, serve_digest, Fetch};

const MAX_HEAD_BYTES: usize = 16 * 1024;
/// Largest mutable-route body (an index or manifest) held in memory.
const MAX_MUTABLE_BYTES: usize = 64 << 20;

struct Inner {
    store: PathBuf,
    upstream: Option<String>,
    routes: Routes,
    client: Client,
    download_client: Client,
    actions_client: Option<Client>,
    inflight: Mutex<HashMap<(String, String), Fetch>>,
    stats: Arc<ProxyStats>,
    stats_persister: stats::StatsPersister,
    go_sums: go_sum::GoSums,
    tree_root: Option<PathBuf>,
    trees: Option<tree_worker::TreeWorker>,
    peer: Option<peer::Peer>,
}

/// A bound, not yet serving, proxy.
pub struct Proxy {
    listener: TcpListener,
    host_mode: Option<host::HostMode>,
    flush_guard: soldr_platform::durability::FlushGuard,
    inner: Arc<Inner>,
    peer_listener: Option<TcpListener>,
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
        Self::bind_inner(listen, store, upstream, routes, None, None).await
    }

    pub async fn bind_host(
        listen: SocketAddr,
        store: PathBuf,
        upstream: Option<String>,
        routes: Routes,
        options: HostOptions,
    ) -> io::Result<Self> {
        if upstream
            .as_deref()
            .is_some_and(|base| !base.starts_with("https://"))
        {
            return Err(io::Error::other(
                "host mode requires a verified HTTPS upstream override",
            ));
        }
        let resolver = options.upstream_resolver;
        let host = host::HostMode::new(&routes.hosts, options).await?;
        Self::bind_inner(listen, store, upstream, routes, Some(host), resolver).await
    }

    async fn bind_inner(
        listen: SocketAddr,
        store: PathBuf,
        upstream: Option<String>,
        routes: Routes,
        host_mode: Option<host::HostMode>,
        upstream_resolver: Option<SocketAddr>,
    ) -> io::Result<Self> {
        for dir in std::iter::once(std::borrow::Cow::Borrowed(store.as_path())).chain(
            routes
                .quotas
                .tiers
                .keys()
                .map(|tier| policy::tier_store(&store, Some(tier))),
        ) {
            for child in ["blobs", "tmp"] {
                if let Err(error) = std::fs::create_dir_all(dir.join(child)) {
                    if host_mode.is_none() {
                        return Err(error);
                    }
                    eprintln!("soldr proxy: cache unavailable: {error}");
                }
            }
        }
        let client = match upstream_resolver {
            Some(server) => host::upstream_client(server, MAX_REDIRECT_HOPS)?,
            None => asset_http_client("soldr proxy upstream").map_err(io::Error::other)?,
        };
        let download_client = match upstream_resolver {
            Some(server) => host::upstream_client(server, 0)?,
            None => {
                asset_http_client_no_redirect("soldr proxy downloads").map_err(io::Error::other)?
            }
        };
        let upstream = upstream.map(|base| base.trim_end_matches('/').to_owned());
        let listener = TcpListener::bind(listen).await?;
        let stats = Arc::new(ProxyStats::default());
        let stats_persister = stats::StatsPersister::start(store.clone(), Arc::clone(&stats));
        let tree_root = crate::fetch::extract_cache::root(store.join("trees"));
        let trees = tree_root.as_ref().and_then(|root| {
            match tree_worker::TreeWorker::start(
                root.clone(),
                Arc::clone(&stats),
                stats_persister.clone(),
            ) {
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
            host_mode,
            peer_listener: None,
            flush_guard: soldr_platform::durability::FlushGuard::default(),
            inner: Arc::new(Inner {
                actions_client: actions_cache::enabled(&store)
                    .then(|| {
                        crate::fetch::stream_download::asset_http_client_no_redirect(
                            "Actions results",
                        )
                    })
                    .transpose()
                    .map_err(io::Error::other)?,
                go_sums: go_sum::GoSums::load(&store.join("go.sum"))?,
                store,
                upstream,
                routes,
                client,
                download_client,
                inflight: Mutex::new(HashMap::new()),
                stats,
                stats_persister,
                tree_root,
                trees,
                peer: None,
            }),
        })
    }

    /// Enable a separate, tag-authenticated peer listener.
    pub async fn with_peer_listener(mut self, options: PeerOptions) -> io::Result<Self> {
        let (listener, peer) = peer::Peer::bind(options).await?;
        let inner = Arc::get_mut(&mut self.inner)
            .ok_or_else(|| io::Error::other("proxy already shared"))?;
        inner.peer = Some(peer);
        self.peer_listener = Some(listener);
        Ok(self)
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    pub fn stats(&self) -> Arc<ProxyStats> {
        Arc::clone(&self.inner.stats)
    }

    /// Serve forever; one request per connection.
    pub async fn serve(self) -> io::Result<()> {
        self.serve_until(std::future::pending()).await
    }

    /// Stop accepting connections, finish active requests, then persist stats
    /// and drain deferred cache writes before returning.
    pub async fn serve_until(
        self,
        shutdown: impl std::future::Future<Output = ()>,
    ) -> io::Result<()> {
        let mut shutdown = std::pin::pin!(shutdown);
        let mut requests = tokio::task::JoinSet::new();
        let mut gc = tokio::time::interval(std::time::Duration::from_secs(
            self.inner.routes.quotas.interval_secs,
        ));
        gc.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut sweep: Option<tokio::task::JoinHandle<()>> = None;
        let accept_result = loop {
            let (socket, source, tls) = tokio::select! {
                _ = &mut shutdown => break Ok(()),
                _ = requests.join_next(), if !requests.is_empty() => continue,
                result = self.listener.accept() => {
                    let (socket, peer) = match result {
                        Ok(accepted) => accepted,
                        Err(error) => break Err(error),
                    };
                    (socket, peer.ip(), true)
                },
                result = accept_apt(self.host_mode.as_ref().and_then(|mode| mode.apt.as_ref())) => {
                    let (socket, peer) = match result {
                        Ok(accepted) => accepted,
                        Err(error) => break Err(error),
                    };
                    (socket, peer.ip(), false)
                },
                result = accept_apt(self.peer_listener.as_ref()) => {
                    let (socket, caller) = result?;
                    let inner = Arc::clone(&self.inner);
                    tokio::spawn(async move {
                        if let Some(peer) = &inner.peer {
                            let _ = peer.serve(&inner, socket, caller).await;
                        }
                    });
                    continue;
                },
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
            let host = self.host_mode.as_ref().map(host::HostMode::context);
            requests.spawn(async move {
                let private = AtomicBool::new(false);
                let _ = match host {
                    Some(host) => host.handle(&inner, socket, source, tls, &private).await,
                    None => handle(&inner, socket, &private).await,
                };
                if !private.into_inner() {
                    inner.stats_persister.schedule();
                }
            });
        };
        drop(self.listener);
        drop(self.host_mode);
        let request_drain = tokio::time::timeout(soldr_platform::durability::FLUSH_BUDGET, async {
            while requests.join_next().await.is_some() {}
        })
        .await;
        if request_drain.is_err() {
            requests.shutdown().await;
        }
        let stats_drain = tokio::time::timeout(
            soldr_platform::durability::FLUSH_BUDGET,
            self.inner.stats_persister.shutdown(),
        )
        .await;
        let flush = self.flush_guard.shutdown().await;
        accept_result?;
        request_drain?;
        stats_drain??;
        flush
    }
}

async fn accept_apt(listener: Option<&TcpListener>) -> io::Result<(TcpStream, SocketAddr)> {
    match listener {
        Some(listener) => listener.accept().await,
        None => std::future::pending().await,
    }
}

trait DownloadSocket: AsyncWriteExt + AsyncReadExt + Unpin + Send {
    fn plain(&self) -> Option<&TcpStream> {
        None
    }
}

impl DownloadSocket for TcpStream {
    fn plain(&self) -> Option<&TcpStream> {
        Some(self)
    }
}

impl DownloadSocket for tokio_rustls::server::TlsStream<TcpStream> {}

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
#[derive(Clone)]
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
    bypass_headers: Vec<(&'static str, String)>,
    private: &'a AtomicBool,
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

async fn handle(inner: &Inner, mut socket: TcpStream, private: &AtomicBool) -> io::Result<()> {
    let head = read_head(&mut socket).await?;
    if inner.actions_client.is_some() && actions_cache::is_target(&head.target) {
        return actions_cache::handle(inner, &mut socket, head).await;
    }
    match head.method.as_str() {
        "GET" | "HEAD" => {}
        "POST" if head.target.starts_with("/_soldr/tree-hit") => {}
        _ => return respond_status(&mut socket, 405).await,
    }
    if oci::is_target(&head.target) {
        let _lease = quota::lease(&inner.store).await?;
        return oci::handle(inner, &mut socket, &head).await;
    }
    if head.method == "POST" {
        if head.header("authorization").is_some() || head.header("cookie").is_some() {
            return respond_status(&mut socket, 403).await;
        }
        return tree_hit(inner, &mut socket, &head).await;
    }
    let Some(target) = split_target(&head.target) else {
        return respond_status(&mut socket, 400).await;
    };
    handle_download(inner, &mut socket, &head, target, false, private).await
}

async fn handle_download(
    inner: &Inner,
    socket: &mut impl DownloadSocket,
    head: &Head,
    (host, path, named): (String, String, bool),
    host_mode: bool,
    private: &AtomicBool,
) -> io::Result<()> {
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
        head_only: head.method == "HEAD",
        cache_available: true,
        bypass_headers: ["authorization", "cookie"]
            .into_iter()
            .filter_map(|key| head.header(key).map(|value| (key, value.to_owned())))
            .collect(),
        private,
    };
    if !req.bypass_headers.is_empty() || url::Url::parse(&req.url).is_ok_and(|url| signed_url(&url))
    {
        private.store(true, Ordering::Relaxed);
    }
    if host_mode && !matches!(head.method.as_str(), "GET" | "HEAD") {
        inner.stats.passthrough.fetch_add(1, Ordering::Relaxed);
        inner.stats.request(req.label(), false, "method");
        return download::relay_method(inner, socket, &req, head).await;
    }
    if private.load(Ordering::Relaxed) {
        return stream_only(inner, socket, &req, head.header("range")).await;
    }
    // Host-mode requests do not authenticate a caller-supplied digest.
    let digest = (!host_mode)
        .then(|| head.header(MIRROR_SHA256_HEADER))
        .flatten()
        .map(str::to_ascii_lowercase)
        .filter(|digest| is_sha256_hex(digest));
    serve_download(inner, socket, req, digest, head.header("range")).await
}

async fn serve_download(
    inner: &Inner,
    socket: &mut impl DownloadSocket,
    mut req: Req<'_>,
    digest: Option<String>,
    range: Option<&str>,
) -> io::Result<()> {
    // The lease protects all cache files used by this request, including a
    // stale mutable body during revalidation and a blob being streamed.
    let lease = quota::lease(&req.cache).await;
    req.cache_available = lease.is_ok();
    if req.host == "proxy.golang.org" {
        if let Some(pin) = inner.go_sums.get(&req.path) {
            return serve_digest(
                inner,
                socket,
                &req,
                &Expect::GoH1 {
                    digest: pin.to_owned(),
                    module_file: req
                        .path
                        .split('?')
                        .next()
                        .is_some_and(|path| path.ends_with(".mod")),
                },
                false,
                false,
            )
            .await;
        }
        let path = req.path.split('?').next().unwrap_or_default();
        if range.is_none() && (path.ends_with("/@v/list") || path.ends_with("/@latest")) {
            if let Some(route) = req.route.filter(|route| route.mode == Mode::Mutable) {
                return serve_mutable(inner, socket, &req, route).await;
            }
        }
        return stream_only(inner, socket, &req, range).await;
    }

    // A PyPI index hash takes precedence over URL records and client hints.
    if req.host == "files.pythonhosted.org"
        && range.is_none()
        && req
            .route
            .is_some_and(|route| route.verifier == Verifier::IndexDigest)
    {
        if let Some(expect) = index_digest(inner, &req).await {
            return serve_digest(inner, socket, &req, &expect, false, true).await;
        }
    }
    if let Some(route) = req
        .route
        .filter(|route| req.cache_available && route.negative_ttl_secs > 0)
    {
        if let Some(status) = store::negative_lookup(&req.cache, &req.url, route.negative_ttl_secs)
        {
            inner.stats.negative_hits.fetch_add(1, Ordering::Relaxed);
            inner.stats.request(req.label(), true, "negative");
            return respond_status(socket, status).await;
        }
    }
    let immutable = req.route.is_some_and(|route| route.mode == Mode::Immutable);
    match (digest, range, req.route) {
        (_, Some(range), _) => stream_only(inner, socket, &req, Some(range)).await,
        (Some(digest), None, _) => {
            serve_digest(
                inner,
                socket,
                &req,
                &Expect::Sha256(digest),
                immutable,
                false,
            )
            .await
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
                return serve_digest(inner, socket, &req, &expect, true, false).await;
            }
            match route_digest(inner, route, &req).await {
                Some(expect) => {
                    let peer_authority = route.verifier != Verifier::DigestInPath;
                    serve_digest(inner, socket, &req, &expect, true, peer_authority).await
                }
                None => stream_only(inner, socket, &req, None).await,
            }
        }
        (None, None, None) => stream_only(inner, socket, &req, None).await,
    }
}

async fn stream_only(
    inner: &Inner,
    socket: &mut impl DownloadSocket,
    req: &Req<'_>,
    range: Option<&str>,
) -> io::Result<()> {
    inner.stats.passthrough.fetch_add(1, Ordering::Relaxed);
    let reason = if req.private.load(Ordering::Relaxed) {
        "credentials"
    } else if range.is_some() {
        "range"
    } else {
        "stream"
    };
    inner.stats.request(req.label(), false, reason);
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
            let (mut response, signed) = upstream_get(inner, &sidecar, &[]).await.ok()?;
            if signed || response.status() != 200 {
                return None;
            }
            let body = read_body(&mut response, 4096).await.ok()?;
            inner.stats.account(
                req.label(),
                RouteBytes {
                    upstream: body.len() as u64,
                    ..RouteBytes::default()
                },
            );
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
    let (mut response, signed) = upstream_get(inner, &url, &[]).await.ok()?;
    if signed || response.status() != 200 {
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
    let store_dir = inner.store.clone();
    tokio::task::spawn_blocking(move || {
        let entries = ecosystems::parse_index_at(kind, host, &path, &body);
        let mut matched = None;
        for (artifact, expect) in entries {
            let _ = store::expect_record(&store_dir, &artifact, &expect.encode());
            if artifact == key {
                matched = Some(expect);
            }
        }
        matched
    })
    .await
    .ok()
    .flatten()
}

fn record_index(store_dir: &Path, kind: IndexKind, host: &str, path: &str, body: &[u8]) -> bool {
    ecosystems::parse_index_at(kind, host, path, body)
        .into_iter()
        .all(|(key, expect)| store::expect_record(store_dir, &key, &expect.encode()).is_ok())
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
async fn note_status(req: &Req<'_>, status: u16) {
    if matches!(status, 404 | 410) && req.route.is_some_and(|r| r.negative_ttl_secs > 0) {
        let cache = req.cache.to_path_buf();
        let url = req.url.clone();
        let _ =
            tokio::task::spawn_blocking(move || store::negative_record(&cache, &url, status)).await;
    }
}

/// A mutable route: serve the cached body within its TTL, else revalidate;
/// serve it up to `max_stale_secs` longer while the upstream fails.
async fn serve_mutable(
    inner: &Inner,
    socket: &mut impl DownloadSocket,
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
        inner.stats.request(req.label(), true, "fresh");
        return serve_cached_index(inner, socket, req, route, entry, body).await;
    }
    let response = match revalidate_index(inner, req, cached.as_ref().map(|(entry, _)| entry)).await
    {
        Ok((response, true)) => {
            return relay_private_redirect(inner, socket, req, response).await;
        }
        other => other.map(|(response, _)| response),
    };
    let status = response.as_ref().map_or(502, |response| response.status());
    if status >= 500 || response.is_err() {
        let stale_ms = ttl_ms + u128::from(route.max_stale_secs) * 1000;
        if let Some((entry, body)) = cached.filter(|(entry, _)| age(entry) < stale_ms) {
            store::touch(&entry.body);
            inner.stats.stale_served.fetch_add(1, Ordering::Relaxed);
            inner.stats.request(req.label(), true, "stale");
            return serve_cached_index(inner, socket, req, route, entry, body).await;
        }
        inner.stats.request(req.label(), false, "upstream_error");
        return respond_status(socket, 502).await;
    }
    let revalidated = status == 304 && cached.is_some();
    inner.stats.request(
        req.label(),
        revalidated,
        if revalidated {
            "revalidated"
        } else {
            "upstream"
        },
    );
    let mut response = response?;
    let etag = header_str(&response, "etag").map(str::to_owned);
    let modified = header_str(&response, "last-modified").map(str::to_owned);
    let content_type = header_str(&response, "content-type").map(str::to_owned);
    match (status, cached) {
        (304, Some((entry, body))) => {
            // Keep the cached validators when the 304 omits them.
            let meta = store::MutableMeta {
                etag: etag.or(entry.etag),
                last_modified: modified.or(entry.last_modified),
                content_type: entry.content_type,
            };
            let meta = refresh_index_metadata(req.cache.to_path_buf(), key, meta).await?;
            store::touch(&entry.body);
            inner.stats.mutable_hits.fetch_add(1, Ordering::Relaxed);
            serve_index(
                inner,
                socket,
                req,
                route.index,
                body,
                meta.content_type.as_deref(),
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
                etag,
                last_modified: modified,
                content_type,
            };
            serve_new_index(inner, socket, req, route, key, body, meta).await
        }
        (404 | 410, _) => {
            note_status(req, status).await;
            respond_status(socket, status).await
        }
        _ => respond_status(socket, 502).await,
    }
}

async fn refresh_index_metadata(
    cache: PathBuf,
    key: String,
    meta: store::MutableMeta,
) -> io::Result<store::MutableMeta> {
    tokio::task::spawn_blocking(move || {
        let _ = store::mutable_store(&cache, &key, None, &meta);
        meta
    })
    .await
    .map_err(io::Error::other)
}

async fn serve_new_index(
    inner: &Inner,
    socket: &mut impl DownloadSocket,
    req: &Req<'_>,
    route: &Route,
    key: String,
    body: Vec<u8>,
    meta: store::MutableMeta,
) -> io::Result<()> {
    if let Some(&max_bytes) = inner.routes.quotas.tiers.get(req.tier()) {
        quota::warn_overage(req.tier(), body.len() as u64, max_bytes);
    }
    let store_dir = inner.store.clone();
    let cache = req.cache.to_path_buf();
    let publish = req.cache_available;
    let host = req.host.clone();
    let path = req.path.clone();
    let index = route.index;
    let (rewrite, body, meta) = tokio::task::spawn_blocking(move || {
        let rewrite = index.filter(|kind| record_index(&store_dir, *kind, &host, &path, &body));
        if publish && rewrite == index {
            let _ = store::mutable_store(&cache, &key, Some(&body), &meta);
        }
        (rewrite, body, meta)
    })
    .await?;
    serve_index(
        inner,
        socket,
        req,
        rewrite,
        body,
        meta.content_type.as_deref(),
        false,
    )
    .await
}

#[cfg(test)]
#[path = "proxy/peer_tests.rs"]
mod peer_tests;
