//! Tailnet archive transport. Only the public, verified blob namespace is shared.
use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::Duration;

use crate::platform::host::facts::{os, HostOs};
use crate::platform::ipc::connect::open_pipe_with_retry;
use crate::platform::sync::Mutex;
use kernal_api::hash::Sha256Hasher;
use kernal_api::rt::tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use kernal_api::rt::tokio::net::{TcpListener, TcpStream};
use kernal_api::rt::tokio::time::{timeout, Instant};
use serde::Deserialize;

use super::{
    blob_path, is_sha256_hex, quota, read_head, reason, respond_status, store, Inner, Proxy,
};

const CACHE_TAG: &str = "tag:soldr-cache";
const CANARY_TAG: &str = "tag:soldr-canary";
const CONTROL_DEADLINE: Duration = Duration::from_secs(2);
const STALL: Duration = Duration::from_secs(10);
const PROBE: Duration = Duration::from_millis(150);
const DERP_MAX: u64 = 1 << 20;
const QUARANTINE: Duration = Duration::from_secs(600);
const PREFIX: &str = "/peer/v1/blob/sha256/";
const EXPLICIT_PROBE_DEADLINE: Duration = Duration::from_secs(10);

pub struct PeerOptions {
    pub listen: SocketAddr,
    pub localapi: PathBuf,
    pub socks5: Option<SocketAddrV4>,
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
        let userspace = options.socks5.is_some();
        if userspace && ip != IpAddr::V4(Ipv4Addr::LOCALHOST) {
            return Err(io::Error::other(
                "userspace peer listener requires 127.0.0.1",
            ));
        }
        if !userspace && !fixture && !is_tailnet_ip(ip) {
            return Err(io::Error::other("peer listener requires a Tailscale IP"));
        }
        let status: Status = localapi(&options.localapi, "status").await?;
        let assigned = if userspace {
            status.tailscale_ips.iter().copied().any(is_tailnet_ip)
        } else {
            status.tailscale_ips.contains(&ip)
        };
        if !assigned {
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

/// Resolve the listener address for a running Tailscale daemon.
pub async fn peer_listen_addr(
    localapi_path: &Path,
    port: u16,
    userspace: bool,
) -> io::Result<SocketAddr> {
    let status: Status = localapi(localapi_path, "status").await?;
    let ip = status
        .tailscale_ips
        .into_iter()
        .filter(|ip| is_tailnet_ip(*ip))
        .min_by_key(IpAddr::is_ipv6)
        .ok_or_else(|| io::Error::other("tailscaled has no assigned tailnet IP"))?;
    Ok(SocketAddr::new(
        if userspace {
            Ipv4Addr::LOCALHOST.into()
        } else {
            ip
        },
        port,
    ))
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
        // Userspace tailscaled associates its forwarded loopback connection's
        // source address and port with the remote peer in LocalAPI WhoIs.
        let forwarded = (options.socks5.is_some() || cfg!(test)) && caller.ip().is_loopback();
        if !is_tailnet_ip(caller.ip()) && !forwarded {
            return respond_status(&mut socket, 403).await;
        }
        // Read the request before WhoIs. The netstack publishes its mapping
        // before the remote client can send data, after connecting locally.
        let request = timeout(CONTROL_DEADLINE, read_head(&mut socket)).await??;
        let whois =
            localapi::<WhoIs>(&options.localapi, &format!("whois?addr={caller}&proto=tcp")).await;
        if !whois.is_ok_and(|who| {
            allowed(
                who.node.tags.as_deref().unwrap_or_default(),
                options.allow_canary,
            )
        }) {
            return respond_status(&mut socket, 403).await;
        }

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
        let Ok(mut file) = kernal_api::rt::tokio::fs::File::open(&path).await else {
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
            kernal_api::rt::tokio::io::copy(&mut file.take(body_length), &mut socket).await?;
            store::touch(&path);
        }
        socket.shutdown().await
    }
}

async fn metadata(inner: &Inner, socket: &mut TcpStream, request: &super::Head) -> io::Result<()> {
    let _lease = quota::lease(&inner.store).await?;
    let root = inner.store.clone();
    let hot = request.target == "/peer/v1/hot";
    let body = kernal_api::rt::tokio::task::spawn_blocking(move || {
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
        first_byte: &kernal_api::rt::tokio::sync::Notify,
    ) -> Option<(kernal_api::fs::TemporaryFile, u64, bool)> {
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
        let mut probes = kernal_api::rt::tokio::task::JoinSet::new();
        let port = self.options.listen.port();
        #[cfg(test)]
        let port = self.fixture_dial_port.unwrap_or(port);
        for (derp, ip) in candidates.into_iter().take(3) {
            let endpoint = PeerEndpoint {
                addr: SocketAddr::new(ip, port),
                socks5: self.options.socks5,
            };
            let target = format!("{PREFIX}{digest}");
            probes.spawn(async move {
                let (_, head) = timeout(PROBE, request(endpoint, "HEAD", &target))
                    .await
                    .ok()?
                    .ok()?;
                let length = response_length(&head)?;
                let limit = if derp {
                    DERP_MAX.min(max_bytes)
                } else {
                    max_bytes
                };
                (length <= limit).then_some((endpoint, target, length, limit))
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
        for (endpoint, target, length, limit) in available {
            match download(endpoint, &target, digest, dir, length, limit, first_byte).await {
                Ok(Some(blob)) => return Some(blob),
                Ok(None) => {
                    self.quarantined
                        .lock()
                        .insert(endpoint.addr.ip(), Instant::now() + QUARANTINE);
                    inner.stats.peer_mismatches.fetch_add(1, Ordering::Relaxed);
                }
                Err(_) => {}
            }
        }
        None
    }
}

#[derive(Clone, Copy)]
struct PeerEndpoint {
    addr: SocketAddr,
    socks5: Option<SocketAddrV4>,
}

async fn connect(endpoint: PeerEndpoint) -> io::Result<TcpStream> {
    let Some(socks5) = endpoint.socks5 else {
        return TcpStream::connect(endpoint.addr).await;
    };
    if !socks5.ip().is_loopback() {
        return Err(io::Error::other(
            "tailnet SOCKS5 listener must be on loopback",
        ));
    }
    let mut stream = TcpStream::connect(socks5).await?;
    stream.write_all(&[5, 1, 0]).await?;
    let mut greeting = [0; 2];
    stream.read_exact(&mut greeting).await?;
    if greeting != [5, 0] {
        return Err(io::Error::other(
            "tailnet SOCKS5 refused no-auth negotiation",
        ));
    }
    let mut packet = vec![5, 1, 0];
    match endpoint.addr.ip() {
        IpAddr::V4(ip) => {
            packet.push(1);
            packet.extend(ip.octets());
        }
        IpAddr::V6(ip) => {
            packet.push(4);
            packet.extend(ip.octets());
        }
    }
    packet.extend(endpoint.addr.port().to_be_bytes());
    stream.write_all(&packet).await?;
    let mut reply = [0; 4];
    stream.read_exact(&mut reply).await?;
    if reply[..3] != [5, 0, 0] {
        return Err(io::Error::other("tailnet SOCKS5 connection failed"));
    }
    let size = match reply[3] {
        1 => 4,
        3 => usize::from(stream.read_u8().await?),
        4 => 16,
        _ => return Err(io::Error::other("invalid tailnet SOCKS5 address type")),
    };
    let mut address = [0; 257];
    stream.read_exact(&mut address[..size + 2]).await?;
    Ok(stream)
}

/// Probe a peer's version endpoint and report the path in the LocalAPI netmap.
pub async fn peer_probe(
    localapi_path: &Path,
    socks5: Option<SocketAddrV4>,
    addr: SocketAddr,
) -> io::Result<&'static str> {
    if !is_tailnet_ip(addr.ip()) {
        return Err(io::Error::other("peer probe requires a tailnet IP"));
    }
    let (_, head) = timeout(
        EXPLICIT_PROBE_DEADLINE,
        request(PeerEndpoint { addr, socks5 }, "HEAD", "/peer/version"),
    )
    .await??;
    if head.target != "200" {
        return Err(io::Error::other(format!(
            "peer probe returned HTTP {}",
            head.target
        )));
    }
    let status: Status = localapi(localapi_path, "status").await?;
    Ok(status
        .peer
        .unwrap_or_default()
        .into_values()
        .find(|peer| peer.tailscale_ips.contains(&addr.ip()))
        .map_or("unknown", |peer| {
            if peer.cur_addr.is_empty() {
                "DERP"
            } else {
                "direct"
            }
        }))
}

async fn request(
    endpoint: PeerEndpoint,
    method: &str,
    target: &str,
) -> io::Result<(TcpStream, super::Head)> {
    let mut socket = connect(endpoint).await?;
    let addr = endpoint.addr;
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
    endpoint: PeerEndpoint,
    target: &str,
    digest: &str,
    dir: &Path,
    expected_length: u64,
    limit: u64,
    first_byte: &kernal_api::rt::tokio::sync::Notify,
) -> io::Result<Option<(kernal_api::fs::TemporaryFile, u64, bool)>> {
    let (mut socket, head) = timeout(STALL, request(endpoint, "GET", target)).await??;
    if response_length(&head) != Some(expected_length)
        || expected_length > limit
        || head.body.len() as u64 > expected_length
    {
        return Err(io::Error::other("unexpected peer body length"));
    }
    let (temp, publish) = match kernal_api::fs::TemporaryFile::new_in(dir) {
        Ok(temp) => (temp, true),
        Err(_) => (kernal_api::fs::TemporaryFile::new()?, false),
    };
    let mut hasher = Sha256Hasher::new();
    let mut spool = kernal_api::rt::tokio::fs::File::from_std(temp.reopen()?);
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

impl Proxy {
    /// Enable a separate, tag-authenticated peer listener.
    pub async fn with_peer_listener(mut self, options: PeerOptions) -> io::Result<Self> {
        let (listener, peer) = Peer::bind(options).await?;
        let inner = std::sync::Arc::get_mut(&mut self.inner)
            .ok_or_else(|| io::Error::other("proxy already shared"))?;
        inner.peer = Some(peer);
        self.peer_listener = Some(listener);
        Ok(self)
    }
}

/// Serve one accepted peer connection in the background.
pub(super) fn spawn_serve(
    inner: &std::sync::Arc<Inner>,
    (socket, caller): (TcpStream, SocketAddr),
) {
    let inner = std::sync::Arc::clone(inner);
    kernal_api::rt::tokio::spawn(async move {
        if let Some(peer) = &inner.peer {
            let _ = peer.serve(&inner, socket, caller).await;
        }
    });
}

#[cfg(test)]
mod socks5_tests {
    use super::*;

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn userspace_peer_connects_through_socks5() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let socks5 = match listener.local_addr().unwrap() {
            SocketAddr::V4(addr) => addr,
            SocketAddr::V6(_) => panic!("expected IPv4 loopback"),
        };
        let server = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut greeting = [0; 3];
            stream.read_exact(&mut greeting).await.unwrap();
            assert_eq!(greeting, [5, 1, 0]);
            stream.write_all(&[5, 0]).await.unwrap();
            let mut request = [0; 10];
            stream.read_exact(&mut request).await.unwrap();
            assert_eq!(request, [5, 1, 0, 1, 100, 101, 102, 103, 0x1e, 0xc6]);
            stream
                .write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 0, 42])
                .await
                .unwrap();
        };
        let client = async {
            let mut stream = connect(PeerEndpoint {
                addr: "100.101.102.103:7878".parse().unwrap(),
                socks5: Some(socks5),
            })
            .await
            .unwrap();
            assert_eq!(stream.read_u8().await.unwrap(), 42);
        };
        timeout(CONTROL_DEADLINE, async {
            kernal_api::rt::tokio::join!(server, client)
        })
        .await
        .unwrap();
    }
}
