//! Self-healing multi-peer chunked cache download, peer failover, Byzantine
//! isolation, chunk-level resume, and Ed25519 `NonceLease` verification
//! (soldr#5034).

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::time::{Duration, Instant};

use kernal_api::crypto::ed25519;
use serde::{Deserialize, Serialize};

use crate::attestation_v2::{decode_hex_fixed, AttestationSigner};
use crate::cache_dag::{CacheBlock, ChunkStore};

pub const NONCE_LEASE_DOMAIN: &[u8] = b"soldr-signal-nonce-lease-v1\0";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NonceLease {
    pub lease_id: String,
    pub nonce_hex: String,
    pub transfer_code: String,
    pub block_id: String,
    pub authorized_seeders: Vec<String>,
    pub expires_at_unix_ms: u64,
    pub max_bytes: u64,
    pub signal_public_key_hex: String,
    pub signal_signature_hex: String,
}

impl NonceLease {
    fn signing_payload(&self) -> Vec<u8> {
        let mut msg = Vec::with_capacity(256);
        msg.extend_from_slice(NONCE_LEASE_DOMAIN);
        for part in [
            self.lease_id.as_str(),
            self.nonce_hex.as_str(),
            self.transfer_code.as_str(),
            self.block_id.as_str(),
        ] {
            msg.extend_from_slice(part.as_bytes());
            msg.push(0);
        }
        for seeder in &self.authorized_seeders {
            msg.extend_from_slice(seeder.as_bytes());
            msg.push(0x1f);
        }
        msg.extend_from_slice(&self.expires_at_unix_ms.to_le_bytes());
        msg.extend_from_slice(&self.max_bytes.to_le_bytes());
        msg
    }

    pub fn sign(mut lease: Self, signer: &AttestationSigner) -> Self {
        lease.signal_public_key_hex = signer.public_key_hex();
        let sig = signer.sign_raw(&lease.signing_payload());
        lease.signal_signature_hex = crate::core::hex_lower(&sig);
        lease
    }

    pub fn verify(&self, pinned_signal_pubkey_hex: &str, now_unix_ms: u64) -> Result<(), String> {
        if now_unix_ms > self.expires_at_unix_ms {
            return Err(format!(
                "nonce lease {} expired at {} (now={now_unix_ms})",
                self.lease_id, self.expires_at_unix_ms
            ));
        }
        if !self
            .signal_public_key_hex
            .eq_ignore_ascii_case(pinned_signal_pubkey_hex)
        {
            return Err("nonce lease signer key does not match pinned signal key".to_owned());
        }
        let pubkey = decode_hex_fixed::<32>(pinned_signal_pubkey_hex)
            .ok_or_else(|| "invalid pinned signal public key".to_owned())?;
        let sig = decode_hex_fixed::<64>(&self.signal_signature_hex)
            .ok_or_else(|| "invalid lease signature hex".to_owned())?;
        ed25519::verify_strict(&pubkey, &self.signing_payload(), &sig)
            .map_err(|_| "nonce lease Ed25519 signature verification failed".to_owned())
    }
}

/// Single-use nonce replay guard enforced by seeders (soldr#5034).
#[derive(Debug, Default)]
pub struct LeaseReplayGuard {
    consumed_nonces: BTreeSet<String>,
}

impl LeaseReplayGuard {
    pub fn accept(
        &mut self,
        lease: &NonceLease,
        pinned_signal_pubkey_hex: &str,
        seeder_id: &str,
        now_unix_ms: u64,
    ) -> Result<(), String> {
        lease.verify(pinned_signal_pubkey_hex, now_unix_ms)?;
        if !lease.authorized_seeders.is_empty()
            && !lease.authorized_seeders.iter().any(|s| s == seeder_id)
        {
            return Err(format!(
                "seeder {seeder_id} is not authorized by lease {}",
                lease.lease_id
            ));
        }
        if !self.consumed_nonces.insert(lease.nonce_hex.clone()) {
            return Err(format!("replayed nonce lease {}", lease.lease_id));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PeerFallbackReason {
    FirstChunkTimeout,
    TransferBudgetExceeded,
    NoHealthyPeers,
    MerkleVerificationFailed(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnomalyEvent {
    pub peer_id: String,
    pub chunk_blake3: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadSummary {
    pub block_id: String,
    pub total_chunks: usize,
    pub reused_local_chunks: usize,
    pub downloaded_chunks: usize,
    pub bytes_downloaded: u64,
    pub banned_peers: Vec<String>,
    pub anomalies: Vec<AnomalyEvent>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PeerFetchError {
    Disconnected(String),
    TimedOut,
    NotFound,
}

/// Transport-independent chunk seeder interface (implemented by direct QUIC,
/// encrypted relay fallback, or deterministic test seeders).
pub trait ChunkPeer {
    fn peer_id(&self) -> &str;
    fn has_chunk(&self, blake3: &str) -> bool;
    fn fetch_chunk(&mut self, lease: &NonceLease, blake3: &str) -> Result<Vec<u8>, PeerFetchError>;
}

#[derive(Debug, Clone)]
pub struct DownloadBudget {
    pub first_chunk_timeout: Duration,
    pub max_transfer_budget: Duration,
}

impl Default for DownloadBudget {
    fn default() -> Self {
        Self {
            first_chunk_timeout: Duration::from_secs(5),
            max_transfer_budget: Duration::from_secs(300),
        }
    }
}

fn select_next_healthy_peer(
    peers: &[Box<dyn ChunkPeer>],
    cursor: &mut usize,
    banned: &BTreeSet<String>,
    disconnected: &BTreeSet<String>,
    chunk_hash: &str,
) -> Option<usize> {
    let peer_count = peers.len();
    if peer_count == 0 {
        return None;
    }
    for offset in 0..peer_count {
        let idx = (*cursor + offset) % peer_count;
        let pid = peers[idx].peer_id();
        if banned.contains(pid) || disconnected.contains(pid) {
            continue;
        }
        if peers[idx].has_chunk(chunk_hash) {
            *cursor = (idx + 1) % peer_count;
            return Some(idx);
        }
    }
    None
}

/// Download all missing chunks of `block` into `dest_store` across `peers`:
/// - subtracts locally present CAS chunks (delta set-difference & resume);
/// - verifies every chunk against `ChunkRef.blake3` before committing to CAS;
/// - bans peers serving corrupt chunks and redistributes work to healthy peers;
/// - fails over seamlessly on mid-transfer disconnect;
/// - aborts cleanly with a typed [`PeerFallbackReason`] if budgets expire.
pub fn download_block_multi_peer(
    block: &CacheBlock,
    lease: &NonceLease,
    dest_store: &ChunkStore,
    peers: &mut [Box<dyn ChunkPeer>],
    budget: &DownloadBudget,
) -> Result<DownloadSummary, PeerFallbackReason> {
    let started = Instant::now();
    let total_chunks = block.manifest.chunks.len();
    let mut pending: VecDeque<String> = VecDeque::new();
    let mut reused_local_chunks = 0usize;

    for chunk in &block.manifest.chunks {
        if dest_store.has_chunk(&chunk.blake3) {
            reused_local_chunks += 1;
        } else {
            pending.push_back(chunk.blake3.clone());
        }
    }

    let mut banned: BTreeSet<String> = BTreeSet::new();
    let mut disconnected: BTreeSet<String> = BTreeSet::new();
    let mut anomalies: Vec<AnomalyEvent> = Vec::new();
    let mut downloaded_chunks = 0usize;
    let mut bytes_downloaded = 0u64;
    let mut got_first_chunk = reused_local_chunks > 0;
    let mut cursor = 0usize;
    let mut peer_ewma_us: HashMap<String, f64> = HashMap::new();

    while let Some(chunk_hash) = pending.pop_front() {
        if started.elapsed() > budget.max_transfer_budget {
            return Err(PeerFallbackReason::TransferBudgetExceeded);
        }
        if !got_first_chunk && started.elapsed() > budget.first_chunk_timeout {
            return Err(PeerFallbackReason::FirstChunkTimeout);
        }

        let Some(idx) =
            select_next_healthy_peer(peers, &mut cursor, &banned, &disconnected, &chunk_hash)
        else {
            return Err(PeerFallbackReason::NoHealthyPeers);
        };

        let pid = peers[idx].peer_id().to_owned();
        let t_chunk = Instant::now();
        match peers[idx].fetch_chunk(lease, &chunk_hash) {
            Ok(bytes) => {
                let elapsed_us = t_chunk.elapsed().as_micros() as f64;
                let entry = peer_ewma_us.entry(pid.clone()).or_insert(elapsed_us);
                *entry = 0.7 * *entry + 0.3 * elapsed_us;

                let actual = zccache::hash::hash_bytes(&bytes).to_hex();
                if actual != chunk_hash {
                    banned.insert(pid.clone());
                    anomalies.push(AnomalyEvent {
                        peer_id: pid,
                        chunk_blake3: chunk_hash.clone(),
                        reason: format!("byzantine_digest_mismatch:{actual}"),
                    });
                    pending.push_front(chunk_hash);
                    continue;
                }
                dest_store
                    .put_chunk(&bytes)
                    .map_err(|e| PeerFallbackReason::MerkleVerificationFailed(e.to_string()))?;
                downloaded_chunks += 1;
                bytes_downloaded += bytes.len() as u64;
                got_first_chunk = true;
            }
            Err(PeerFetchError::TimedOut) => {
                disconnected.insert(pid.clone());
                anomalies.push(AnomalyEvent {
                    peer_id: pid,
                    chunk_blake3: chunk_hash.clone(),
                    reason: "peer_timeout".to_owned(),
                });
                if !got_first_chunk && started.elapsed() >= budget.first_chunk_timeout {
                    return Err(PeerFallbackReason::FirstChunkTimeout);
                }
                pending.push_front(chunk_hash);
            }
            Err(PeerFetchError::Disconnected(reason)) => {
                disconnected.insert(pid.clone());
                anomalies.push(AnomalyEvent {
                    peer_id: pid,
                    chunk_blake3: chunk_hash.clone(),
                    reason: format!("peer_disconnected:{reason}"),
                });
                pending.push_front(chunk_hash);
            }
            Err(PeerFetchError::NotFound) => {
                anomalies.push(AnomalyEvent {
                    peer_id: pid,
                    chunk_blake3: chunk_hash.clone(),
                    reason: "chunk_not_found".to_owned(),
                });
                pending.push_back(chunk_hash);
            }
        }
    }

    block
        .verify(Some(dest_store))
        .map_err(PeerFallbackReason::MerkleVerificationFailed)?;

    Ok(DownloadSummary {
        block_id: block.block_id.clone(),
        total_chunks,
        reused_local_chunks,
        downloaded_chunks,
        bytes_downloaded,
        banned_peers: banned.into_iter().collect(),
        anomalies,
    })
}

#[cfg(test)]
#[path = "cache_peer_engine_tests.rs"]
pub(crate) mod tests;
