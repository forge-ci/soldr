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
//! Deferred: peer sharing (#4323), extracted trees (#4322), per-route
//! verifiers, `stats`/`verify`/`gc` subcommands and policy-driven routes.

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

const MAX_HEAD_BYTES: usize = 16 * 1024;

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
}

type Fetch = Arc<OnceCell<Result<(), u16>>>;

struct Inner {
    store: PathBuf,
    upstream: Option<String>,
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
    /// Bind `listen`, creating `store`. `upstream` replaces `https://` as the
    /// origin base (`<upstream>/<host>/<path>`).
    pub async fn bind(
        listen: SocketAddr,
        store: PathBuf,
        upstream: Option<String>,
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
    match digest {
        Some(digest) if range.is_none() => {
            serve_digest(inner, &mut socket, &url, &digest, head_only).await
        }
        _ => {
            inner.stats.passthrough.fetch_add(1, Ordering::Relaxed);
            passthrough(inner, &mut socket, &url, range, head_only).await
        }
    }
}

fn blob_path(store: &Path, digest: &str) -> PathBuf {
    store.join("blobs").join(&digest[..2]).join(digest)
}

async fn serve_digest(
    inner: &Inner,
    socket: &mut TcpStream,
    url: &str,
    digest: &str,
    head_only: bool,
) -> io::Result<()> {
    let blob = blob_path(&inner.store, digest);
    if blob.is_file() {
        inner.stats.hits.fetch_add(1, Ordering::Relaxed);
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
        Ok(()) => serve_file(socket, &blob, head_only).await,
        Err(status) => respond_status(socket, status).await,
    }
}

/// One upstream GET into a temp file; renamed to the blob only on a match.
async fn fetch_and_store(inner: &Inner, url: &str, digest: &str) -> Result<(), u16> {
    if blob_path(&inner.store, digest).is_file() {
        return Ok(());
    }
    inner.stats.upstream_fetches.fetch_add(1, Ordering::Relaxed);
    let mut response = upstream_get(inner, url, None).await.map_err(|_| 502u16)?;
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
    range: Option<&str>,
) -> io::Result<kernal_api::http::Response> {
    let mut request = get_request(&inner.client, url).header("accept-encoding", "identity");
    if let Some(range) = range {
        request = request.header("range", range.to_owned());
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
    let Ok(mut response) = upstream_get(inner, url, range).await else {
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
