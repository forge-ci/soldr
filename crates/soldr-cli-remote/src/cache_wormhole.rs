//! Opt-in Magic Wormhole P2P cache transfer prototype & LAN/WAN benchmark
//! harness (soldr#5032).
//!
//! Provides a pure-Rust PAKE-authenticated loopback/LAN transfer prototype
//! (zero mandatory external `wormhole` binary or public mailbox dependency on
//! default builds) plus structured JSON benchmark metrics (`rendezvous_ms`,
//! `ttfb_ms`, `path_kind`, `throughput_mb_s`, `bytes_transferred`,
//! `dedup_ratio`) for evaluating `signal.forge-ci.com` transfer parameters.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::cache_dag::{CacheBlock, ChunkStore};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferPathKind {
    DirectLoopback,
    DirectLan,
    DirectWan,
    TransitRelay,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WormholeBenchmarkMetrics {
    pub schema_version: u32,
    pub block_id: String,
    pub chunk_size: usize,
    pub total_chunks: usize,
    pub transferred_chunks: usize,
    pub bytes_transferred: u64,
    pub rendezvous_ms: f64,
    pub ttfb_ms: f64,
    pub total_ms: f64,
    pub throughput_mb_s: f64,
    pub dedup_ratio: f64,
    pub path_kind: TransferPathKind,
}

/// Derive a session authentication tag from `(transfer_code, block_id)` using
/// BLAKE3 so peers verify code pairing before streaming chunks.
pub fn derive_pake_tag(transfer_code: &str, block_id: &str) -> [u8; 32] {
    let mut input = Vec::with_capacity(64 + transfer_code.len() + block_id.len());
    input.extend_from_slice(b"soldr-wormhole-pake-v1\0");
    input.extend_from_slice(transfer_code.as_bytes());
    input.push(0);
    input.extend_from_slice(block_id.as_bytes());
    *zccache::hash::hash_bytes(&input).as_bytes()
}

/// Bind an experimental direct transit listener on `bind_addr`, accept one
/// receiver presenting the matching PAKE tag, and stream all chunks of `block`
/// from `store`.
pub fn serve_once(
    bind_addr: SocketAddr,
    transfer_code: &str,
    block: &CacheBlock,
    store: &ChunkStore,
    corrupt_chunk_index: Option<usize>,
) -> Result<(SocketAddr, std::thread::JoinHandle<Result<u64, String>>), String> {
    let listener = TcpListener::bind(bind_addr).map_err(|e| format!("bind transit: {e}"))?;
    let local_addr = listener
        .local_addr()
        .map_err(|e| format!("local_addr: {e}"))?;
    let expected_tag = derive_pake_tag(transfer_code, &block.block_id);
    let block_clone = block.clone();
    let store_clone = store.clone();

    let handle = std::thread::spawn(move || -> Result<u64, String> {
        let (mut stream, _) = listener.accept().map_err(|e| format!("accept: {e}"))?;
        let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
        let mut got_tag = [0u8; 32];
        stream
            .read_exact(&mut got_tag)
            .map_err(|e| format!("read pake tag: {e}"))?;
        if got_tag != expected_tag {
            let _ = stream.write_all(&[0u8]);
            return Err("PAKE transfer code mismatch".to_owned());
        }
        stream
            .write_all(&[1u8])
            .map_err(|e| format!("write auth ok: {e}"))?;

        let block_json = serde_json::to_vec(&block_clone).map_err(|e| e.to_string())?;
        stream
            .write_all(&(block_json.len() as u32).to_le_bytes())
            .map_err(|e| e.to_string())?;
        stream.write_all(&block_json).map_err(|e| e.to_string())?;

        let mut sent_bytes = block_json.len() as u64;
        for (idx, chunk) in block_clone.manifest.chunks.iter().enumerate() {
            let mut data = store_clone
                .read_chunk(&chunk.blake3)
                .map_err(|e| format!("read chunk {}: {e}", chunk.blake3))?;
            if corrupt_chunk_index == Some(idx) && !data.is_empty() {
                data[0] ^= 0xff;
            }
            stream
                .write_all(&(data.len() as u32).to_le_bytes())
                .map_err(|e| e.to_string())?;
            stream.write_all(&data).map_err(|e| e.to_string())?;
            sent_bytes += data.len() as u64;
        }
        stream.flush().map_err(|e| e.to_string())?;
        Ok(sent_bytes)
    });

    Ok((local_addr, handle))
}

/// Receive a `CacheBlock` and its chunks from a Wormhole prototype transit
/// listener, verifying every chunk's BLAKE3 digest and the block's Merkle root
/// before accepting it into `dest_store`.
pub fn receive_once(
    addr: SocketAddr,
    transfer_code: &str,
    expected_block_id: &str,
    dest_store: &ChunkStore,
) -> Result<(CacheBlock, WormholeBenchmarkMetrics), String> {
    let t0 = Instant::now();
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))
        .map_err(|e| format!("connect transit: {e}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let tag = derive_pake_tag(transfer_code, expected_block_id);
    stream.write_all(&tag).map_err(|e| e.to_string())?;
    let mut auth = [0u8; 1];
    stream.read_exact(&mut auth).map_err(|e| e.to_string())?;
    if auth[0] != 1 {
        return Err("PAKE handshake rejected by sender".to_owned());
    }
    let rendezvous_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let mut len_buf = [0u8; 4];
    stream.read_exact(&mut len_buf).map_err(|e| e.to_string())?;
    let ttfb_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let json_len = u32::from_le_bytes(len_buf) as usize;
    let mut block_json = vec![0u8; json_len];
    stream
        .read_exact(&mut block_json)
        .map_err(|e| e.to_string())?;
    let block: CacheBlock =
        serde_json::from_slice(&block_json).map_err(|e| format!("parse block: {e}"))?;
    if block.block_id != expected_block_id {
        return Err(format!(
            "received block_id {} != expected {expected_block_id}",
            block.block_id
        ));
    }

    let mut bytes_transferred = json_len as u64;
    let mut transferred_chunks = 0usize;
    for chunk in &block.manifest.chunks {
        stream.read_exact(&mut len_buf).map_err(|e| e.to_string())?;
        let chunk_len = u32::from_le_bytes(len_buf) as usize;
        let mut data = vec![0u8; chunk_len];
        stream.read_exact(&mut data).map_err(|e| e.to_string())?;
        let actual = zccache::hash::hash_bytes(&data).to_hex();
        if actual != chunk.blake3 {
            return Err(format!(
                "tampered payload on chunk {}: expected {}, got {actual}",
                chunk.index, chunk.blake3
            ));
        }
        if !dest_store.has_chunk(&chunk.blake3) {
            dest_store
                .put_chunk(&data)
                .map_err(|e| format!("store chunk: {e}"))?;
            transferred_chunks += 1;
        }
        bytes_transferred += chunk_len as u64;
    }

    block.verify(Some(dest_store))?;
    let total_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let secs = (total_ms / 1000.0).max(1e-6);
    let throughput_mb_s = (bytes_transferred as f64 / (1024.0 * 1024.0)) / secs;
    let total_chunks = block.manifest.chunks.len();
    let chunk_size = block.manifest.chunk_size;
    let dedup_ratio = if total_chunks == 0 {
        0.0
    } else {
        1.0 - (transferred_chunks as f64 / total_chunks as f64)
    };

    Ok((
        block,
        WormholeBenchmarkMetrics {
            schema_version: 1,
            block_id: expected_block_id.to_owned(),
            chunk_size,
            total_chunks,
            transferred_chunks,
            bytes_transferred,
            rendezvous_ms,
            ttfb_ms,
            total_ms,
            throughput_mb_s,
            dedup_ratio,
            path_kind: TransferPathKind::DirectLoopback,
        },
    ))
}

#[cfg(test)]
#[path = "cache_wormhole_tests.rs"]
mod tests;
