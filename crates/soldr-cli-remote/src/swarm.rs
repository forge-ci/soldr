//! Explicit, fail-open peer acceleration for a *locally pinned* DAG manifest.
//! Network peers can supply bytes only. They never choose the block, trust
//! tier, fallback URL, destination, or network allowlist.
use crate::core::NormalizedPath;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::{self, Read, Write};
use std::net::IpAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use kernal_api::p2p::{Connection, Endpoint, RelayMode, SecretKey};
use kernal_api::rt::{
    futures_util::{stream::FuturesUnordered, StreamExt},
    tokio::{self, time::timeout},
};
use serde::{Deserialize, Serialize};
use soldr_fetch::fetch::RangeOrigin;

use crate::cache_dag::{CacheBlock, ChunkRef, ChunkStore, DagStore};

mod pair;
use pair::PairSide;
mod signal;
mod wire;

const MAX_PIECE: usize = 4 << 20;
const PROBE: Duration = Duration::from_millis(750);
const STALL: Duration = Duration::from_secs(3);

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Locality {
    Lan,
    Zone,
    Region,
    Unknown,
    Origin,
}
impl Locality {
    // A small initial preference, never a hard routing rule.
    pub(crate) fn cost(self, elapsed_ms: u64) -> u64 {
        elapsed_ms.saturating_add(match self {
            Self::Lan => 0,
            Self::Zone => 2,
            Self::Region => 5,
            Self::Unknown => 10,
            Self::Origin => 8,
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Plan {
    block: CacheBlock,
    origin: Option<String>,
    output: Option<NormalizedPath>,
    token_file: Option<NormalizedPath>,
    #[serde(default)]
    allowed: BTreeMap<IpAddr, Locality>,
    seed: Option<Seed>,
    pair_side: Option<PairSide>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Seed {
    ip: IpAddr,
    bytes_per_second: u64,
    seconds: u64,
    signer_hex: String,
}

#[derive(Default, Serialize)]
pub struct Report {
    local_pieces: usize,
    peer_bytes: u64,
    origin_bytes: u64,
    rejected_pieces: usize,
    reassigned: usize,
    paired_origin_pieces: usize,
    paired_rescues: usize,
    first_verified_ms: Option<u128>,
    restore_ms: u128,
}

fn validate(block: &CacheBlock, pin: &str) -> io::Result<()> {
    if block.block_id != pin
        || block.manifest.chunks.len() > 65536
        || !(1..=MAX_PIECE).contains(&block.manifest.chunk_size)
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    for (i, p) in block.manifest.chunks.iter().enumerate() {
        if p.index as usize != i
            || p.wire_len == 0
            || p.wire_len > block.manifest.chunk_size as u64
            || (i + 1 < block.manifest.chunks.len()
                && p.wire_len != block.manifest.chunk_size as u64)
            || p.raw_len != p.wire_len
            || p.raw_blake3 != p.blake3
            || crate::attestation_v2::decode_hex_fixed::<32>(&p.blake3).is_none()
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
    }
    block.verify(None).map_err(io::Error::other)
}

fn read_plan(path: &Path, pin: &str) -> io::Result<Plan> {
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take((16 << 20) + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > 16 << 20 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let plan: Plan = serde_json::from_slice(&bytes).map_err(|_| io::ErrorKind::InvalidData)?;
    validate(&plan.block, pin)?;
    Ok(plan)
}

fn valid(data: &[u8], piece: &ChunkRef) -> bool {
    data.len() as u64 == piece.wire_len && zccache::hash::hash_bytes(data).to_hex() == piece.blake3
}

fn read_verified(store: &ChunkStore, piece: &ChunkRef) -> io::Result<Vec<u8>> {
    let file = std::fs::File::open(store.normalized_chunk_path(&piece.blake3))?;
    let mut data = Vec::new();
    file.take(piece.wire_len + 1).read_to_end(&mut data)?;
    if !valid(&data, piece) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(data)
}

fn commit(store: &ChunkStore, piece: &ChunkRef, data: &[u8]) -> io::Result<()> {
    // Caller verified before staging. Replace a damaged local entry atomically.
    let path = store.normalized_chunk_path(&piece.blake3);
    let dir = path.as_path().parent().ok_or(io::ErrorKind::InvalidInput)?;
    std::fs::create_dir_all(dir)?;
    let mut tmp = kernal_api::fs::TemporaryFile::new_in(dir)?;
    tmp.write_all(data)?;
    tmp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

#[derive(Clone)]
enum Source {
    Peer(Connection),
    Origin(Arc<RangeOrigin>),
}
struct Lane {
    source: Source,
    locality: Locality,
    ms: u64,
    busy: bool,
    failed: bool,
    bytes: u64,
}
impl Source {
    async fn read(&self, p: &ChunkRef, stride: usize) -> io::Result<Vec<u8>> {
        match self {
            Source::Peer(c) => wire::fetch(c, p.index, p.wire_len as usize).await,
            Source::Origin(origin) => {
                origin
                    .read(u64::from(p.index) * stride as u64, p.wire_len)
                    .await
            }
        }
    }
}

/// Origin-backed streams reward completing the prefix, even when peers have
/// different inventories. Limit speculation relative to the oldest hole.
#[derive(Default)]
struct Sequential<'a> {
    missing: BTreeMap<u32, &'a ChunkRef>,
    active: BTreeSet<u32>,
    side: Option<PairSide>,
}

impl<'a> Sequential<'a> {
    fn queue(&mut self, piece: &'a ChunkRef) {
        self.finish(piece);
        self.missing.insert(piece.index, piece);
    }

    fn next(&self) -> Option<&'a ChunkRef> {
        let (&index, &piece) = self.missing.first_key_value()?;
        if self
            .active
            .first()
            .is_some_and(|&first| index.saturating_sub(first) >= 8)
        {
            return None;
        }
        Some(piece)
    }

    fn start(&mut self, piece: &ChunkRef) {
        self.missing.remove(&piece.index);
        self.active.insert(piece.index);
    }

    fn finish(&mut self, piece: &ChunkRef) {
        self.active.remove(&piece.index);
    }
}

fn peer_budget(lanes: &[Lane]) -> Duration {
    // On fast origins abandon a straggler early and give the gap back to
    // the next free source. Without an origin allow intentionally paced peers.
    lanes
        .iter()
        .find(|l| l.locality == Locality::Origin && l.bytes > 0 && !l.failed)
        .map_or(Duration::from_secs(30), |l| {
            Duration::from_millis((l.ms * 3).clamp(150, 3000))
        })
}

fn missing_pieces<'a>(
    store: &ChunkStore,
    block: &'a CacheBlock,
    report: &mut Report,
) -> Sequential<'a> {
    let mut seen = HashSet::new();
    let mut work = Sequential::default();
    for piece in &block.manifest.chunks {
        if !seen.insert(&piece.blake3) {
            continue;
        }
        if read_verified(store, piece).is_ok() {
            report.local_pieces += 1;
        } else {
            work.queue(piece);
        }
    }
    work
}

async fn restore(
    mut work: Sequential<'_>,
    store: &ChunkStore,
    block: &CacheBlock,
    lanes: &mut Vec<Lane>,
    peers: impl std::future::Future<Output = Vec<Lane>>,
    report: &mut Report,
) -> io::Result<()> {
    let start = Instant::now();
    tokio::pin!(peers);
    let mut discovering = true;
    let mut pending = FuturesUnordered::new();
    let mut unavailable = HashSet::new();
    let stride = block.manifest.chunk_size;
    while !work.missing.is_empty() || !pending.is_empty() {
        while pending.len() < 4 {
            let Some((index, piece)) = work.assign(lanes, &unavailable, discovering) else {
                break;
            };
            let budget = peer_budget(lanes);
            let lane = &mut lanes[index];
            let paired_peer = work.side.is_some() && lane.locality != Locality::Origin;
            work.start(piece);
            lane.busy = true;
            let source = lane.source.clone();
            let origin = lane.locality == Locality::Origin;
            pending.push(async move {
                let before = Instant::now();
                let limit = if origin {
                    Duration::from_secs(30)
                } else if paired_peer {
                    budget.min(Duration::from_secs(3))
                } else {
                    budget
                };
                let result =
                    timeout(limit, source.read_available(piece, stride, paired_peer)).await;
                (index, piece, before.elapsed(), result)
            });
        }
        // Keep origin moving even when the tracker is absent or slow.
        let event = tokio::select! {
            extra = &mut peers, if discovering => {
                lanes.extend(extra);
                discovering = false;
                continue;
            }
            next = pending.next(), if !pending.is_empty() => next,
            else => None,
        };
        let Some((index, piece, elapsed, result)) = event else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "no verified source for missing cache pieces",
            ));
        };
        let lane = &mut lanes[index];
        lane.busy = false;
        match result {
            Ok(Ok(data)) if valid(&data, piece) => {
                commit(store, piece, &data)?;
                work.finish(piece);
                report
                    .first_verified_ms
                    .get_or_insert(start.elapsed().as_millis());
                let ms = elapsed.as_millis() as u64;
                lane.ms = if lane.bytes == 0 {
                    ms
                } else {
                    (lane.ms * 3 + ms) / 4
                };
                lane.bytes += piece.wire_len;
                report.record_piece(lane.locality, work.side, piece);
            }
            Ok(Ok(data)) if data.is_empty() && lane.locality != Locality::Origin => {
                unavailable.insert((index, piece.index));
                report.reassigned += 1;
                work.queue(piece);
            }
            failed => {
                if matches!(failed,Ok(Ok(ref data)) if !data.is_empty() && data.len() as u64==piece.wire_len)
                {
                    report.rejected_pieces += 1;
                }
                report.reassigned += 1;
                lane.failed = true;
                work.queue(piece);
            }
        }
    }
    report.restore_ms = start.elapsed().as_millis();
    Ok(())
}

struct Discovery {
    tracker: signal::Tracker,
    endpoint: Endpoint,
    key: [u8; 32],
}

impl Discovery {
    async fn open(file: &Path) -> io::Result<Self> {
        let tracker = signal::Tracker::new(file)?;
        let key = tracker.key().await?;
        let endpoint = Endpoint::bind(SecretKey::generate(), None, RelayMode::Default).await?;
        Ok(Self {
            tracker,
            key,
            endpoint,
        })
    }

    async fn release(
        &self,
        block: &CacheBlock,
        announced: Option<std::net::SocketAddr>,
        leases: &[signal::Lease],
        lanes: &[Lane],
        report: &Report,
    ) {
        // A missing acknowledgement also expires automatically. Never delay a
        // completed foreground job to wait for a remote cleanup operation.
        let _ = timeout(Duration::from_millis(150), async {
            let withdraw = async {
                if let Some(addr) = announced {
                    let _ = self
                        .tracker
                        .announce(block, self.endpoint.id(), addr, 0)
                        .await;
                }
            };
            let finish = async {
                let offset = lanes.len().saturating_sub(leases.len());
                let mut requests = FuturesUnordered::new();
                for (lease, lane) in leases.iter().zip(lanes.iter().skip(offset)) {
                    requests.push(self.tracker.complete(
                        lease,
                        lane.bytes,
                        report.restore_ms as u64,
                    ));
                }
                while requests.next().await.is_some() {}
            };
            tokio::join!(withdraw, finish);
        })
        .await;
    }

    async fn lanes(
        &self,
        block: &CacheBlock,
        allowed: &BTreeMap<IpAddr, Locality>,
    ) -> Vec<(Lane, signal::Lease)> {
        let requester = self.endpoint.id();
        let Ok(peers) = self.tracker.discover(block, requester, allowed).await else {
            return Vec::new();
        };
        let mut attempts = FuturesUnordered::new();
        for peer in peers {
            let Some(&locality) = allowed.get(&peer.addr.ip()) else {
                continue;
            };
            if locality == Locality::Origin
                || peer
                    .lease
                    .verify(&self.key, peer.id, requester, block, now())
                    .is_err()
            {
                continue;
            }
            attempts.push(async move {
                let start = Instant::now();
                let connected = timeout(
                    PROBE,
                    wire::connect(&self.endpoint, peer.id, peer.addr, &peer.lease),
                )
                .await
                .ok()
                .and_then(Result::ok);
                let Some(connection) = connected else {
                    let _ = self.tracker.complete(&peer.lease, 0, 0).await;
                    return None;
                };
                let lane = Lane {
                    source: Source::Peer(connection),
                    locality,
                    ms: start.elapsed().as_millis() as u64,
                    busy: false,
                    failed: false,
                    bytes: 0,
                };
                Some((lane, peer.lease))
            });
        }
        let mut result = Vec::new();
        while let Some(attempt) = attempts.next().await {
            if let Some(lane) = attempt {
                result.push(lane);
            }
        }
        result
    }

    async fn seed(
        &self,
        block: &CacheBlock,
        chunks: &ChunkStore,
        seed: &Seed,
        announced: &mut Option<std::net::SocketAddr>,
    ) {
        if !(5..=90).contains(&seed.seconds)
            || !(262144..=125_000_000).contains(&seed.bytes_per_second)
            || !block.attestations.iter().any(|a| {
                a.public_key_hex == seed.signer_hex && a.verify_for_block(&block.block_id).is_ok()
            })
        {
            return;
        }
        let Some(socket) = self
            .endpoint
            .bound_sockets()
            .into_iter()
            .find(|s| s.is_ipv4() == seed.ip.is_ipv4())
        else {
            return;
        };
        let addr = (seed.ip, socket.port()).into();
        self.endpoint.set_alpns(&[wire::ALPN]);
        let id = self.endpoint.id();
        if self
            .tracker
            .announce(block, id, addr, now() + seed.seconds)
            .await
            .is_err()
        {
            return;
        }
        *announced = Some(addr);
        let seeder = wire::Seeder {
            endpoint: self.endpoint.clone(),
            key: self.key,
            block: Arc::new(block.clone()),
            chunks: chunks.clone(),
            bytes_per_second: seed.bytes_per_second,
        };
        let _ = timeout(Duration::from_secs(seed.seconds), seeder.serve()).await;
    }
}

fn materialize(
    store: &ChunkStore,
    block: &CacheBlock,
    dest: &Path,
    started: Instant,
    report: &mut Report,
) -> io::Result<()> {
    let dir = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut output = kernal_api::fs::TemporaryFile::new_in(dir)?;
    for piece in &block.manifest.chunks {
        output.write_all(&read_verified(store, piece)?)?;
        report
            .first_verified_ms
            .get_or_insert_with(|| started.elapsed().as_millis());
    }
    output.persist(dest).map_err(|e| e.error)?;
    Ok(())
}

/// A supervisor supplies both the private plan and a separate, trusted block pin.
/// No tracker reply can change the URL, policy or output path.
pub async fn run(store: &DagStore, path: &Path, pin: &str) -> io::Result<Report> {
    let started = Instant::now();
    let plan = read_plan(path, pin)?;
    let block = &plan.block;
    let mut report = Report::default();
    if let Some(dest) = &plan.output {
        // A recorded block can be verified directly into the staging file.
        // No discovery, database rewrite or second digest pass on a warm hit.
        if store.get_block(pin).map_err(io::Error::other)?.is_some()
            && materialize(store.chunks(), block, dest.as_path(), started, &mut report).is_ok()
        {
            report.local_pieces = block.manifest.chunks.len();
            report.restore_ms = started.elapsed().as_millis();
            return Ok(report);
        }
    }
    report = transfer_plan(store, plan, started).await?;
    report.restore_ms = started.elapsed().as_millis();
    Ok(report)
}

async fn transfer_plan(store: &DagStore, plan: Plan, started: Instant) -> io::Result<Report> {
    let block = &plan.block;
    let mut report = Report::default();
    let mut work = missing_pieces(store.chunks(), block, &mut report);
    work.side = plan.side();
    let local = work.missing.is_empty();
    let mut lanes = Vec::new();
    let mut leases = Vec::new();
    let (publish, receive) = tokio::sync::oneshot::channel();
    let mut discovery = None;
    let mut announced = None;
    // Dropping this branch cancels startup, probes and active serving immediately.
    let result = {
        let network = async {
            if let Some(file) = &plan.token_file {
                if !local || plan.seed.is_some() {
                    discovery = timeout(PROBE, Discovery::open(file.as_path()))
                        .await
                        .ok()
                        .and_then(Result::ok);
                }
            }
            let Some(d) = &discovery else {
                return;
            };
            let lookup = async {
                let mut extra = Vec::new();
                if !local && !plan.allowed.is_empty() {
                    for (lane, lease) in
                        timeout(Duration::from_secs(2), d.lanes(block, &plan.allowed))
                            .await
                            .unwrap_or_default()
                    {
                        extra.push(lane);
                        leases.push(lease);
                    }
                }
                let _ = publish.send(extra);
            };
            let serve = async {
                if let Some(seed) = &plan.seed {
                    d.seed(block, store.chunks(), seed, &mut announced).await;
                }
            };
            tokio::join!(lookup, serve);
        };
        if !local {
            if let Some(url) = plan.origin {
                lanes.push(Lane {
                    source: Source::Origin(Arc::new(RangeOrigin::new(url)?)),
                    locality: Locality::Origin,
                    ms: 10,
                    busy: false,
                    failed: false,
                    bytes: 0,
                });
            }
        }
        let transfer = async {
            if local {
                report.local_pieces = block.manifest.chunks.len();
            } else {
                restore(
                    work,
                    store.chunks(),
                    block,
                    &mut lanes,
                    async { receive.await.unwrap_or_default() },
                    &mut report,
                )
                .await?;
            }
            store.put_block(block).map_err(io::Error::other)?;
            if let Some(dest) = &plan.output {
                materialize(store.chunks(), block, dest.as_path(), started, &mut report)?;
            }
            Ok::<_, io::Error>(())
        };
        if local && plan.output.is_none() && plan.seed.is_some() {
            let result = transfer.await;
            if result.is_ok() {
                network.await;
            }
            result
        } else {
            tokio::pin!(transfer);
            tokio::select! {result=&mut transfer=>result,()=network=>transfer.await}
        }
    };
    if let Some(d) = &discovery {
        d.release(block, announced, &leases, &lanes, &report).await;
    }
    result?;
    Ok(report)
}

#[cfg(test)]
mod tests;
