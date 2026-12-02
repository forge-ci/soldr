//! Tailnet archive transport. Only the public, verified blob namespace is shared.
use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::Duration;

use crate::platform::host::facts::{os, HostOs};
use crate::platform::ipc::connect::open_pipe_with_retry;
use crate::platform::sync::Mutex;
use kernal_api::hash::Sha256Hasher;
use serde::Deserialize;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{timeout, Instant};

use super::{blob_path, is_sha256_hex, quota, read_head, reason, respond_status, store, Inner};

const CACHE_TAG: &str = "tag:soldr-cache";
const CANARY_TAG: &str = "tag:soldr-canary";
const CONTROL_DEADLINE: Duration = Duration::from_secs(2);
const STALL: Duration = Duration::from_secs(10);
const PROBE: Duration = Duration::from_millis(150);
const DERP_MAX: u64 = 1 << 20;
const QUARANTINE: Duration = Duration::from_secs(600);
const PREFIX: &str = "/peer/v1/blob/sha256/";

pub struct PeerOptions {
    pub listen: SocketAddr,
    pub localapi: PathBuf,
    pub allow_canary: bool,
    pub hedge_ms: u64,
}

pub(super) struct Peer {
    options: PeerOptions,
    quarantined: Mutex<HashMap<IpAddr, Instant>>,
    #[cfg(test)]
    fixture_dial_port: Option<u16>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Status {
    #[serde(rename = "TailscaleIPs")]
    tailscale_ips: Vec<IpAddr>,
    #[serde(default)]
    peer: Option<HashMap<String, PeerStatus>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct PeerStatus {
    #[serde(default)]
    online: Option<bool>,
    #[serde(rename = "TailscaleIPs")]
    tailscale_ips: Vec<IpAddr>,
    #[serde(default)]
    tags: Option<Vec<String>>,
    #[serde(default)]
    cur_addr: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct WhoIs {
    node: Node,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Node {
    #[serde(default)]
    tags: Option<Vec<String>>,
}

pub(super) fn is_tailnet_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => u32::from(ip) >> 22 == u32::from_be_bytes([100, 64, 0, 0]) >> 22,
        IpAddr::V6(ip) => ip.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0],
    }
}

impl Peer {
    pub async fn bind(options: PeerOptions) -> io::Result<(TcpListener, Self)> {
        if os() == HostOs::Windows {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Tailscale LocalAPI requires a Unix socket",
            ));
        }
        let ip = options.listen.ip();
        #[cfg(test)]
        let fixture = ip.is_loopback();
        #[cfg(not(test))]
        let fixture = false;
        if !fixture && !is_tailnet_ip(ip) {
            return Err(io::Error::other("peer listener requires a Tailscale IP"));
        }
        let status: Status = localapi(&options.localapi, "status").await?;
        if !status.tailscale_ips.contains(&ip) {
            return Err(io::Error::other(
                "peer listener IP is not assigned by tailscaled",
            ));
        }
        let listener = TcpListener::bind(options.listen).await?;
        Ok((
            listener,
            Self {
                options,
                quarantined: Mutex::new(HashMap::new()),
                #[cfg(test)]
                fixture_dial_port: None,
            },
        ))
    }
}

async fn localapi<T: serde::de::DeserializeOwned>(path: &Path, endpoint: &str) -> io::Result<T> {
    timeout(CONTROL_DEADLINE, async {
        let mut socket = open_pipe_with_retry(path).await?.stream;
        socket.write_all(format!(
            "GET /localapi/v0/{endpoint} HTTP/1.0\r\nHost: local-tailscaled.sock\r\nSec-Tailscale: localapi\r\nConnection: close\r\n\r\n"
        ).as_bytes()).await?;
        let head = read_head(&mut socket).await?;
        if head.target != "200" || head.header("transfer-encoding").is_some() {
            return Err(io::Error::other("Tailscale LocalAPI request failed"));
        }
        let mut body = head.body;
        let limit = 8 * 1024 * 1024;
        socket.take(limit as u64 + 1).read_to_end(&mut body).await?;
        if body.len() > limit {
            return Err(io::Error::other("Tailscale LocalAPI response too large"));
        }
        serde_json::from_slice(&body).map_err(io::Error::other)
    })
    .await?
}

fn allowed(tags: &[String], allow_canary: bool) -> bool {
    tags.iter()
        .any(|tag| tag == CACHE_TAG || (allow_canary && tag == CANARY_TAG))
}

impl Peer {
    pub(super) async fn serve(
        &self,
        inner: &Inner,
        mut socket: TcpStream,
        caller: SocketAddr,
    ) -> io::Result<()> {
        let options = &self.options;
        if !is_tailnet_ip(caller.ip()) && !(cfg!(test) && caller.ip().is_loopback()) {
            return respond_status(&mut socket, 403).await;
        }
        let whois = localapi::<WhoIs>(&options.localapi, &format!("whois?addr={caller}")).await;
        if !whois.is_ok_and(|who| {
            allowed(
                who.node.tags.as_deref().unwrap_or_default(),
                options.allow_canary,
            )
        }) {
            return respond_status(&mut socket, 403).await;
        }

        let request = timeout(CONTROL_DEADLINE, read_head(&mut socket)).await??;
        if !matches!(request.method.as_str(), "GET" | "HEAD") {
            return respond_status(&mut socket, 405).await;
        }
        let head_only = request.method == "HEAD";
        if request.target == "/peer/version" {
            let body = br#"{"versions":[1],"features":["sha256","range","summary","hot"]}"#;
            write_head(&mut socket, 200, body.len() as u64, "").await?;
            if !head_only {
                socket.write_all(body).await?;
            }
            return socket.shutdown().await;
        }

        if matches!(request.target.as_str(), "/peer/v1/summary" | "/peer/v1/hot") {
            return metadata(inner, &mut socket, &request).await;
        }

        let Some(digest) = request
            .target
            .strip_prefix(PREFIX)
            .filter(|d| is_sha256_hex(d))
        else {
            return respond_status(&mut socket, 404).await;
        };
        let _lease = quota::lease(&inner.store).await?;
        let path = blob_path(&inner.store, digest);
        let Ok(mut file) = tokio::fs::File::open(&path).await else {
            return respond_status(&mut socket, 404).await;
        };
        let metadata = file.metadata().await?;
        if !metadata.is_file() {
            return respond_status(&mut socket, 404).await;
        }
        let length = metadata.len();
        let mut body_length = length;
        if let Some(range) = request.header("range") {
            let Some((start, end)) = super::actions_cache::parse_range(range, length) else {
                write_head(
                    &mut socket,
                    416,
                    0,
                    &format!("Content-Range: bytes */{length}\r\n"),
                )
                .await?;
                return socket.shutdown().await;
            };
            file.seek(io::SeekFrom::Start(start)).await?;
            body_length = end - start + 1;
            write_head(
                &mut socket,
                206,
                body_length,
                &format!("Content-Range: bytes {start}-{end}/{length}\r\n"),
            )
            .await?;
        } else {
            write_head(&mut socket, 200, length, "").await?;
        }
        if !head_only {
            tokio::io::copy(&mut file.take(body_length), &mut socket).await?;
            store::touch(&path);
        }
        socket.shutdown().await
    }
}

async fn metadata(inner: &Inner, socket: &mut TcpStream, request: &super::Head) -> io::Result<()> {
    let _lease = quota::lease(&inner.store).await?;
    let root = inner.store.clone();
    let hot = request.target == "/peer/v1/hot";
    let body = tokio::task::spawn_blocking(move || {
        let mut entries = store::entries(&root, "blobs");
        if hot {
            entries.sort_unstable_by_key(|entry| std::cmp::Reverse(entry.used));
            let entries: Vec<_> = entries
                .iter()
                .take(64)
                .map(|entry| serde_json::json!({"sha256": entry.name, "bytes": entry.bytes}))
                .collect();
            return serde_json::to_vec(&entries);
        }
        // Ten bits per entry and seven probes give about 1% false positives.
        let bytes = entries
            .len()
            .saturating_mul(10)
            .div_ceil(8)
            .clamp(1, 1 << 20);
        let mut bits = vec![0u8; bytes];
        for entry in entries {
            for index in bloom_indices(&entry.name, bytes * 8) {
                bits[index / 8] |= 1 << (index % 8);
            }
        }
        serde_json::to_vec(&bits)
    })
    .await
    .map_err(io::Error::other)?
    .map_err(io::Error::other)?;
    let etag = format!(r#""{}""#, store::sha256_hex(&body));
    let headers = format!("ETag: {etag}\r\nContent-Type: application/json\r\n");
    if request.header("if-none-match") == Some(&etag) {
        write_head(socket, 304, 0, &headers).await?;
    } else {
        write_head(socket, 200, body.len() as u64, &headers).await?;
        if request.method == "GET" {
            socket.write_all(&body).await?;
        }
    }
    socket.shutdown().await
}

fn bloom_indices(digest: &str, bits: usize) -> impl Iterator<Item = usize> {
    let first = u64::from_str_radix(&digest[..16], 16).unwrap_or_default();
    let step = u64::from_str_radix(&digest[16..32], 16).unwrap_or_default() | 1;
    (0..7).map(move |index| (first.wrapping_add(step.wrapping_mul(index)) % bits as u64) as usize)
}

async fn write_head(
    socket: &mut TcpStream,
    status: u16,
    length: u64,
    extra: &str,
) -> io::Result<()> {
    socket.write_all(format!(
        "HTTP/1.1 {status} {}\r\nContent-Length: {length}\r\nAccept-Ranges: bytes\r\n{extra}Connection: close\r\n\r\n",
        reason(status)
    ).as_bytes()).await
}

impl Peer {
    #[cfg(test)]
    pub(super) fn set_fixture_dial_port(&mut self, port: u16) {
        self.fixture_dial_port = Some(port);
    }

    pub fn hedge_delay(&self) -> Duration {
        Duration::from_millis(self.options.hedge_ms)
    }

    pub async fn fetch(
        &self,
        inner: &Inner,
        digest: &str,
        dir: &Path,
        max_bytes: u64,
        first_byte: &tokio::sync::Notify,
    ) -> Option<(tempfile::NamedTempFile, u64, bool)> {
        let status: Status = localapi(&self.options.localapi, "status").await.ok()?;
        let mut candidates = Vec::new();
        {
            let mut quarantine = self.quarantined.lock();
            let now = Instant::now();
            quarantine.retain(|_, until| *until > now);
            for peer in status.peer.unwrap_or_default().into_values() {
                if peer.online == Some(false)
                    || !allowed(
                        peer.tags.as_deref().unwrap_or_default(),
                        self.options.allow_canary,
                    )
                {
                    continue;
                }
                if let Some(ip) = peer.tailscale_ips.into_iter().find(|ip| {
                    (is_tailnet_ip(*ip) || (cfg!(test) && ip.is_loopback()))
                        && !status.tailscale_ips.contains(ip)
                        && !quarantine.contains_key(ip)
                }) {
                    candidates.push((peer.cur_addr.is_empty(), ip));
                }
            }
        }
        candidates.sort_unstable();
        let mut probes = tokio::task::JoinSet::new();
        let port = self.options.listen.port();
        #[cfg(test)]
        let port = self.fixture_dial_port.unwrap_or(port);
        for (derp, ip) in candidates.into_iter().take(3) {
            let addr = SocketAddr::new(ip, port);
            let target = format!("{PREFIX}{digest}");
            probes.spawn(async move {
                let (_, head) = timeout(PROBE, request(addr, "HEAD", &target))
                    .await
                    .ok()?
                    .ok()?;
                let length = response_length(&head)?;
                let limit = if derp {
                    DERP_MAX.min(max_bytes)
                } else {
                    max_bytes
                };
                (length <= limit).then_some((addr, target, length, limit))
            });
        }
        let mut available = Vec::new();
        while let Some(result) = probes.join_next().await {
            if let Ok(Some(candidate)) = result {
                available.push(candidate);
            }
        }
        // Prefer direct paths, then try probes in completion order within each path class.
        available.sort_by_key(|candidate| candidate.3 != max_bytes);
        for (addr, target, length, limit) in available {
            match download(addr, &target, digest, dir, length, limit, first_byte).await {
                Ok(Some(blob)) => return Some(blob),
                Ok(None) => {
                    self.quarantined
                        .lock()
                        .insert(addr.ip(), Instant::now() + QUARANTINE);
                    inner.stats.peer_mismatches.fetch_add(1, Ordering::Relaxed);
                }
                Err(_) => {}
            }
        }
        None
    }
}

async fn request(
    addr: SocketAddr,
    method: &str,
    target: &str,
) -> io::Result<(TcpStream, super::Head)> {
    let mut socket = TcpStream::connect(addr).await?;
    socket
        .write_all(
            format!("{method} {target} HTTP/1.0\r\nHost: {addr}\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .await?;
    let head = read_head(&mut socket).await?;
    Ok((socket, head))
}

fn response_length(head: &super::Head) -> Option<u64> {
    if head.target != "200" || head.header("transfer-encoding").is_some() {
        return None;
    }
    head.header("content-length")?.parse().ok()
}

// None reports a digest mismatch. Transport and local spool errors do not
// quarantine an otherwise healthy peer.
async fn download(
    addr: SocketAddr,
    target: &str,
    digest: &str,
    dir: &Path,
    expected_length: u64,
    limit: u64,
    first_byte: &tokio::sync::Notify,
) -> io::Result<Option<(tempfile::NamedTempFile, u64, bool)>> {
    let (mut socket, head) = timeout(STALL, request(addr, "GET", target)).await??;
    if response_length(&head) != Some(expected_length)
        || expected_length > limit
        || head.body.len() as u64 > expected_length
    {
        return Err(io::Error::other("unexpected peer body length"));
    }
    let (temp, publish) = match tempfile::NamedTempFile::new_in(dir) {
        Ok(temp) => (temp, true),
        Err(_) => (tempfile::NamedTempFile::new()?, false),
    };
    let mut hasher = Sha256Hasher::new();
    let mut spool = tokio::fs::File::from_std(temp.reopen()?);
    if !head.body.is_empty() {
        first_byte.notify_one();
    }
    spool.write_all(&head.body).await?;
    hasher.update(&head.body);
    let mut remaining = expected_length - head.body.len() as u64;
    let mut buffer = vec![0u8; 64 * 1024];
    while remaining != 0 {
        let count = remaining.min(buffer.len() as u64) as usize;
        let count = timeout(STALL, socket.read(&mut buffer[..count])).await??;
        if count == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        first_byte.notify_one();
        hasher.update(&buffer[..count]);
        spool.write_all(&buffer[..count]).await?;
        remaining -= count as u64;
    }
    spool.flush().await?;
    if hasher.finalize().to_hex() != digest {
        return Ok(None);
    }
    Ok(Some((temp, expected_length, publish)))
}
