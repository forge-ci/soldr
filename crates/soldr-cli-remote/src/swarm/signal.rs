//! Signal's cache tracker protocol. Only metadata crosses this HTTPS boundary.
//! The caller checks the dial address against local policy and consumes each
//! nonce once per connection, after verifying both authenticated endpoint IDs.
use std::io::{self, Read};
use std::net::SocketAddr;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use kernal_api::crypto::ed25519;
use kernal_api::encoding::base64_decode;
use kernal_api::http::{Client, Limits, Method, Request};
use kernal_api::p2p::PeerId;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::cache_dag::CacheBlock;

const BASE: &str = "https://signal.forge-ci.com/v1/cache";
const MAX_TTL: u64 = 90;
const MAX_TRANSFERS: usize = 4;

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid Signal cache response")
}

fn denied() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "Signal cache authorization denied",
    )
}

fn decode<const N: usize>(value: &str) -> io::Result<[u8; N]> {
    base64_decode(value)
        .map_err(|_| invalid())?
        .try_into()
        .map_err(|_| invalid())
}

fn payload_size(block: &CacheBlock) -> io::Result<u64> {
    block
        .manifest
        .chunks
        .iter()
        .try_fold(0_u64, |n, c| n.checked_add(c.wire_len))
        .filter(|n| *n > 0 && *n <= i64::MAX as u64)
        .ok_or_else(invalid)
}

// Deliberately omit Debug on all types carrying credentials or nonce material.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Lease {
    lease_id: String,
    pub nonce_b64: String,
    transfer_code: String,
    block_id: String,
    requester_ephemeral_pk: String,
    authorized_seeders: Vec<String>,
    pub expires_at: u64,
    pub max_bytes: u64,
    signature_b64: String,
}

impl Lease {
    // forge-ci/signal.forge-ci.com proto/src/cache_tracker.rs
    fn signing_bytes(&self) -> Vec<u8> {
        format!(
            "forge-cache-lease-v1\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}",
            self.lease_id,
            self.nonce_b64,
            self.transfer_code,
            self.block_id,
            self.requester_ephemeral_pk,
            self.authorized_seeders.join(","),
            self.expires_at,
            self.max_bytes
        )
        .into_bytes()
    }
    pub fn verify(
        &self,
        key: &[u8; 32],
        seed: PeerId,
        requester: PeerId,
        block: &CacheBlock,
        now: u64,
    ) -> io::Result<()> {
        if self.expires_at <= now
            || self.expires_at > now.saturating_add(MAX_TTL)
            || self.max_bytes != payload_size(block)?
            || self.block_id != block.block_id
            || self.requester_ephemeral_pk != requester.to_string()
            || self.authorized_seeders != [seed.to_string()]
            || !valid_id(&self.lease_id, "cl-", 24)
            || !valid_id(&self.transfer_code, "c-", 20)
            || decode::<32>(&self.nonce_b64).is_err()
        {
            return Err(denied());
        }
        ed25519::verify_strict(
            key,
            &self.signing_bytes(),
            &decode(&self.signature_b64).map_err(|_| denied())?,
        )
        .map_err(|_| denied())
    }
}

fn valid_id(id: &str, prefix: &str, len: usize) -> bool {
    id.strip_prefix(prefix)
        .is_some_and(|s| s.len() == len && s.bytes().all(|b| b.is_ascii_hexdigit()))
}

pub struct Candidate {
    pub id: PeerId,
    pub addr: SocketAddr,
    pub lease: Lease,
}

#[derive(Deserialize)]
struct Query {
    blocks: Vec<Hit>,
}

#[derive(Deserialize)]
struct Hit {
    block_id: String,
    chunks_merkle_root: String,
    peers: Vec<Hint>,
}

#[derive(Deserialize)]
struct Hint {
    peer_id: String,
    #[serde(default)]
    direct_addrs: Vec<SocketAddr>,
    expires_at: u64,
}

#[derive(Clone)]
pub struct Tracker {
    http: Client,
    authorization: String,
}

impl Tracker {
    pub fn new(token_file: &Path) -> io::Result<Self> {
        let mut token = String::new();
        std::fs::File::open(token_file)?
            .take(16385)
            .read_to_string(&mut token)?;
        if token.len() > 16384
            || token.trim().is_empty()
            || !token.trim().bytes().all(|b| b.is_ascii_graphic())
        {
            return Err(denied());
        }
        let http = Client::new(Limits {
            max_redirects: 0,
            max_body_bytes: 512 * 1024,
            connect_timeout: Duration::from_secs(2),
            total_timeout: Duration::from_secs(4),
            ..Limits::default()
        })?;
        Ok(Self {
            http,
            authorization: format!("Bearer {}", token.trim()),
        })
    }

    async fn request(&self, path: &str, body: Option<Value>) -> io::Result<Vec<u8>> {
        let url = format!("{BASE}/{path}");
        let method = if body.is_some() {
            Method::Post
        } else {
            Method::Get
        };
        let data = body.map(|v| v.to_string()).unwrap_or_default();
        let response = self
            .http
            .execute(Request {
                method,
                url: &url,
                headers: &[
                    ("Authorization", &self.authorization),
                    ("Content-Type", "application/json"),
                ],
                body: data.as_bytes(),
            })
            .await?;
        match response.status() {
            200..=299 => response.into_bytes().await,
            401 | 403 => Err(denied()),
            status => Err(io::Error::other(format!("Signal cache HTTP {status}"))),
        }
    }

    pub async fn key(&self) -> io::Result<[u8; 32]> {
        #[derive(Deserialize)]
        struct Key {
            public_key_b64: String,
        }
        let key: Key = serde_json::from_slice(&self.request("verifying-key", None).await?)
            .map_err(|_| invalid())?;
        decode(&key.public_key_b64)
    }

    pub async fn announce(
        &self,
        block: &CacheBlock,
        peer: PeerId,
        address: SocketAddr,
        expires_at: u64,
    ) -> io::Result<()> {
        let header = &block.header;
        let attestation = block
            .attestations
            .iter()
            .find(|a| a.verify_for_block(&block.block_id).is_ok())
            .ok_or_else(denied)?;
        let body = json!({
            "repo":header.repo,"block_id":block.block_id,"parent_block_ids":header.parent_block_ids,
            "compat_key": header.compat_key, "git_commit":header.git_commit, "chunks_merkle_root":header.chunks_merkle_root,
            "attestation_v2_sha256":attestation.attestation_v2_sha256,"trust_tier":"developer_signed",
            "peer":{"peer_id":peer.to_string(),"direct_addrs":[address],"expires_at":expires_at}
        });
        self.request("announce", Some(body)).await.map(|_| ())
    }

    pub async fn discover(
        &self,
        block: &CacheBlock,
        requester: PeerId,
    ) -> io::Result<Vec<Candidate>> {
        let header = &block.header;
        let body = json!({"repo":header.repo,"compat_key":header.compat_key,"git_ancestors":[header.git_commit],"min_trust_tier":"developer_signed"});
        let query: Query = serde_json::from_slice(&self.request("query", Some(body)).await?)
            .map_err(|_| invalid())?;
        let mut candidates: Vec<Candidate> = Vec::new();
        let max_bytes = payload_size(block)?;
        let peers = query
            .blocks
            .into_iter()
            .filter(|hit| {
                hit.block_id == block.block_id
                    && hit.chunks_merkle_root == header.chunks_merkle_root
            })
            .flat_map(|hit| hit.peers);
        for hint in peers {
            let (Ok(id), Some(&addr)) = (hint.peer_id.parse::<PeerId>(), hint.direct_addrs.first())
            else {
                continue;
            };
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(io::Error::other)?
                .as_secs();
            let ttl = hint.expires_at.saturating_sub(now).min(MAX_TTL);
            if ttl < 5 || id == requester || candidates.iter().any(|c| c.id == id) {
                continue;
            }
            let body = json!({"account_id":header.repo,"block_id":block.block_id,"requester_ephemeral_pk":requester.to_string(),
                "authorized_seeders":[id.to_string()],"ttl_seconds":ttl,"max_bytes":max_bytes});
            let data = match self.request("transfer/lease", Some(body)).await {
                Ok(bytes) => bytes,
                Err(e) if e.kind() == io::ErrorKind::PermissionDenied || candidates.is_empty() => {
                    return Err(e);
                }
                Err(_) => break,
            };
            let lease = serde_json::from_slice(&data).map_err(|_| invalid())?;
            candidates.push(Candidate { id, addr, lease });
            if candidates.len() >= MAX_TRANSFERS {
                break;
            }
        }
        Ok(candidates)
    }

    pub async fn complete(&self, lease: &Lease, bytes: u64, duration_ms: u64) -> io::Result<()> {
        if !valid_id(&lease.lease_id, "cl-", 24) {
            return Err(invalid());
        }
        let path = format!("transfer/lease/{}/complete", lease.lease_id);
        let body =
            json!({"path_kind":"direct","bytes_transferred":bytes,"duration_ms":duration_ms});
        self.request(&path, Some(body)).await.map(|_| ())
    }
}

#[cfg(test)]
pub fn signed_lease(
    signer: &crate::attestation_v2::AttestationSigner,
    seed: PeerId,
    requester: PeerId,
    block: &CacheBlock,
    now: u64,
) -> Lease {
    use kernal_api::encoding::base64_encode;
    let mut lease = Lease {
        lease_id: "cl-0123456789abcdef01234567".into(),
        nonce_b64: base64_encode(&kernal_api::p2p::SecretKey::generate().to_bytes()),
        transfer_code: "c-0123456789abcdef0123".into(),
        block_id: block.block_id.clone(),
        requester_ephemeral_pk: requester.to_string(),
        authorized_seeders: vec![seed.to_string()],
        expires_at: now + 60,
        max_bytes: payload_size(block).unwrap(),
        signature_b64: String::new(),
    };
    lease.signature_b64 = base64_encode(&signer.sign_raw(&lease.signing_bytes()));
    lease
}
