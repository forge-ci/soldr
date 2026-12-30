//! Strong domain types for attestation base snapshots and `delta-layer-1`
//! (soldr#4498, soldr#5835).
//!
//! Separates operator request policy ([`RequestedSnapshotBackend`]) from
//! realized on-disk storage format ([`RealizedSnapshotBackend`]), validates
//! snapshot identifiers ([`SnapshotKeyId`]) and digests ([`Sha256Hex`]) at
//! construction/deserialization boundaries so `bases_dir.join(key_id)` can
//! never traverse outside the store, and enforces depth-1 flat deltas via
//! [`FlatDeltaDepth`].

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io;
use std::path::PathBuf;

use clap::ValueEnum;
use kernal_api::hash::Sha256Hasher;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
pub use soldr_cache::cache_lib::snapshot_store::{InvalidSnapshotKeyId, SnapshotKeyId};
pub use soldr_core::core::Sha256Hex;

pub const SNAPSHOT_STORE_ENV: &str = "SOLDR_ATTEST_SNAPSHOT_STORE";
pub const DELTA_LAYER_MARKER: &str = ".soldr-delta-layer.json";
pub const DEFAULT_MAX_DELTA_BYTES: u64 = 4 * 1024 * 1024 * 1024; // 4 GiB
const KEY_DOMAIN: &str = "soldr-attest-snapshot-key-v1";
const COMPAT_DOMAIN: &str = "soldr-attest-snapshot-compat-v1";

/// Operator-requested storage backend policy for materializing a base layer
/// or `delta-layer-1` checkout.
///
/// Deliberately distinct from [`RealizedSnapshotBackend`]: `Auto` is a request
/// policy that resolves to a concrete realized format and can never be stored
/// in SQLite or `.soldr-delta-layer.json` (ST-08, ADV1-14).
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestedSnapshotBackend {
    Auto,
    Btrfs,
    Reflink,
    Copy,
}

impl RequestedSnapshotBackend {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Btrfs => "btrfs",
            Self::Reflink => "reflink",
            Self::Copy => "copy",
        }
    }
}

/// Validation error returned when a persisted backend string is unrecognized
/// or carries a request-only policy such as `"auto"`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidStoredBackend {
    pub raw: String,
}

impl fmt::Display for InvalidStoredBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "invalid stored snapshot backend {:?}: expected one of \"btrfs\", \"reflink\", or \"copy\"",
            self.raw
        )
    }
}

impl std::error::Error for InvalidStoredBackend {}

/// Concrete on-disk storage format of a materialized base snapshot or
/// `delta-layer-1` target directory.
///
/// Has no `Auto` variant and fails closed in [`Self::parse_stored`] so
/// corrupt/unknown SQLite rows can never silently downgrade a read-only Btrfs
/// subvolume into `Copy` during GC (ST-08, ADV1-14).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RealizedSnapshotBackend {
    Btrfs,
    Reflink,
    Copy,
}

impl RealizedSnapshotBackend {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Btrfs => "btrfs",
            Self::Reflink => "reflink",
            Self::Copy => "copy",
        }
    }

    /// Parse a persisted backend identifier, failing closed on any unknown
    /// value (including `"auto"` or mixed case).
    pub fn parse_stored(value: &str) -> Result<Self, InvalidStoredBackend> {
        match value {
            "btrfs" => Ok(Self::Btrfs),
            "reflink" => Ok(Self::Reflink),
            "copy" => Ok(Self::Copy),
            _ => Err(InvalidStoredBackend {
                raw: value.to_owned(),
            }),
        }
    }
}

impl std::str::FromStr for RealizedSnapshotBackend {
    type Err = InvalidStoredBackend;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse_stored(value)
    }
}

impl TryFrom<&str> for RealizedSnapshotBackend {
    type Error = InvalidStoredBackend;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Self::parse_stored(value)
    }
}

impl fmt::Display for RealizedSnapshotBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Flat `delta-layer-1` depth invariant: deltas never stack (`depth == 1`).
///
/// Serializes as integer `1` and rejects any other integer (`0`, `2..=255`)
/// during deserialization (ST-09).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FlatDeltaDepth;

impl FlatDeltaDepth {
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        1
    }
}

impl PartialEq<u8> for FlatDeltaDepth {
    fn eq(&self, other: &u8) -> bool {
        *other == 1
    }
}

impl fmt::Display for FlatDeltaDepth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("1")
    }
}

impl Serialize for FlatDeltaDepth {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u8(1)
    }
}

impl<'de> Deserialize<'de> for FlatDeltaDepth {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let depth = u8::deserialize(deserializer)?;
        if depth == 1 {
            Ok(Self)
        } else {
            Err(serde::de::Error::custom(format!(
                "invalid delta-layer depth {depth}: deltas never stack (expected 1)"
            )))
        }
    }
}

/// Canonical content-addressing key for an attestation base snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotKey {
    pub repo: String,
    pub tree_hash: String,
    pub toolchain_hash: Sha256Hex,
    pub target_triple: soldr_core::core::TargetSpec,
    pub feature_set: BTreeSet<String>,
    pub lockfile_hash: Sha256Hex,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dylint_driver_abi: Option<String>,
    #[serde(default)]
    pub codegen_env: BTreeMap<String, String>,
}

impl SnapshotKey {
    #[must_use]
    pub fn normalized_repo(&self) -> String {
        self.repo.trim().to_ascii_lowercase()
    }

    /// Deterministic validated [`SnapshotKeyId`] (SHA-256) over the full key
    /// including `tree_hash`.
    pub fn key_id(&self) -> io::Result<SnapshotKeyId> {
        let canonical = serde_json::to_vec(&serde_json::json!({
            "repo": self.normalized_repo(),
            "tree_hash": self.tree_hash,
            "toolchain_hash": self.toolchain_hash,
            "target_triple": self.target_triple,
            "feature_set": self.feature_set,
            "lockfile_hash": self.lockfile_hash,
            "dylint_driver_abi": self.dylint_driver_abi,
            "codegen_env": self.codegen_env,
        }))
        .map_err(io::Error::other)?;
        let mut buf = Vec::with_capacity(KEY_DOMAIN.len() + 1 + canonical.len());
        buf.extend_from_slice(KEY_DOMAIN.as_bytes());
        buf.push(0);
        buf.extend_from_slice(&canonical);
        let digest = Sha256Hex::from_bytes(*Sha256Hasher::digest(&buf).as_bytes());
        Ok(SnapshotKeyId::from_sha256(digest))
    }

    /// Deterministic SHA-256 over compatibility dimensions (excluding
    /// `tree_hash`). Descendant commits can only share a base snapshot with an
    /// identical `compat_key`.
    pub fn compat_key(&self) -> io::Result<Sha256Hex> {
        let canonical = serde_json::to_vec(&serde_json::json!({
            "repo": self.normalized_repo(),
            "toolchain_hash": self.toolchain_hash,
            "target_triple": self.target_triple,
            "feature_set": self.feature_set,
            "lockfile_hash": self.lockfile_hash,
            "dylint_driver_abi": self.dylint_driver_abi,
            "codegen_env": self.codegen_env,
        }))
        .map_err(io::Error::other)?;
        let mut buf = Vec::with_capacity(COMPAT_DOMAIN.len() + 1 + canonical.len());
        buf.extend_from_slice(COMPAT_DOMAIN.as_bytes());
        buf.push(0);
        buf.extend_from_slice(&canonical);
        Ok(Sha256Hex::from_bytes(
            *Sha256Hasher::digest(&buf).as_bytes(),
        ))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestEntry {
    pub size: u64,
    pub sha256: Sha256Hex,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotRecord {
    pub key_id: SnapshotKeyId,
    pub compat_key: Sha256Hex,
    pub repo: String,
    pub branch: String,
    pub tree_hash: String,
    pub toolchain_hash: Sha256Hex,
    pub target_triple: soldr_core::core::TargetSpec,
    pub lockfile_hash: Sha256Hex,
    pub created_unix_ms: u64,
    pub last_used_unix_ms: u64,
    pub total_bytes: u64,
    pub file_count: u64,
    pub backend: RealizedSnapshotBackend,
    pub path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<SnapshotKeyId>,
}

/// Marker stored inside a checked-out CI job target dir recording its flat
/// `delta-layer-1` binding (depth is always 1; deltas never stack).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeltaLayerMarker {
    pub schema_version: u32,
    pub depth: FlatDeltaDepth,
    pub base_snapshot_key: SnapshotKeyId,
    pub base_compat_key: Sha256Hex,
    pub base_tree_hash: String,
    pub base_repo: String,
    pub base_branch: String,
    pub base_file_count: u64,
    pub base_total_bytes: u64,
    pub max_delta_bytes: u64,
    pub backend: RealizedSnapshotBackend,
    pub base_manifest: BTreeMap<String, ManifestEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MatchKind {
    ExactHead,
    NearestAncestor { distance: usize },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedSnapshot {
    pub match_kind: MatchKind,
    pub record: SnapshotRecord,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeltaStatus {
    pub depth: FlatDeltaDepth,
    pub base_snapshot_key: SnapshotKeyId,
    pub base_tree_hash: String,
    pub reused_files: u64,
    pub reused_bytes: u64,
    pub delta_files: u64,
    pub delta_bytes: u64,
    pub deleted_files: u64,
    pub warm_start_hit_rate: f64,
    pub max_delta_bytes: u64,
    pub delta_exceeds_threshold: bool,
    pub superseded_by: Option<SnapshotKeyId>,
    pub needs_rebase: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GcReport {
    pub evicted_superseded: Vec<SnapshotKeyId>,
    pub evicted_lru: Vec<SnapshotKeyId>,
    pub reclaimed_bytes: u64,
    pub remaining_snapshots: usize,
    pub remaining_bytes: u64,
}

/// Policy for file-by-file tree materialization.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TreeCopyPolicy {
    ReflinkOrCopy,
    CopyOnly,
}

/// Exact materialization fidelity reported by `copy_tree_with_policy`
/// (ADV1-11, ST-09).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TreeMaterializeOutcome {
    AllReflinked { files: u64 },
    PartialReflink { reflinked: u64, copied: u64 },
    AllCopied { files: u64 },
    EmptyTree,
}

/// Probed on-disk kind of a snapshot or delta tree root before deletion
/// (ADV1-07, ADV1-10).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ClassifiedTreeRoot {
    Absent,
    SingleFile,
    PlainDirectory,
    BtrfsSubvolume,
}

/// Sealed proof that a victim snapshot's on-disk tree no longer exists,
/// required before deleting its SQLite catalog row in GC (ST-08, ADV1-10).
#[derive(Debug, Clone)]
pub(super) struct TreeDeletedProof {
    key_id: SnapshotKeyId,
}

impl TreeDeletedProof {
    pub(super) fn mint_after_verified_absence(key_id: SnapshotKeyId) -> Self {
        Self { key_id }
    }

    #[must_use]
    pub(super) fn key_id(&self) -> &SnapshotKeyId {
        &self.key_id
    }
}
