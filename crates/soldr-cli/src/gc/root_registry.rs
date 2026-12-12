//! Host-level registry of private soldr roots (soldr#4828).
//!
//! A root selected with `SOLDR_CACHE_DIR=<dir>` is a complete soldr state
//! root (its own `cache/`, `rustup/`, `bin/`, `v<X.Y.Z>/` shims, ...), and
//! nothing used to record that it exists: once its creator moved on, no GC
//! pass could find it. Every cargo front-door build in a private root now
//! leaves one small record under the *default* root, `~/.soldr/roots/`, so
//! the orphan-root pass ([`super::orphan_roots`]) can find and reclaim it.
//!
//! One JSON file per root (keyed by a hash of the root path) instead of a
//! shared database: writers never contend, a torn write loses one record
//! rather than the registry, and the file's mtime doubles as the `last_used`
//! stamp. Refreshes are rate-limited like the toolchain store's use stamps.
//!
//! Scoped roots (`SOLDR_SCOPE`, soldr#4308) are never registered: a scope must
//! never write under `~/.soldr`, and `~/.soldr/scopes/*` is discovered by
//! listing that directory instead. A host whose `~/.soldr` does not exist is
//! not given one by this bookkeeping either.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::core::SoldrPaths;

/// Directory under the default root that holds one record per private root.
pub(super) const ROOTS_DIR_NAME: &str = "roots";
/// How often a front-door invocation rewrites its root's record.
const LAST_USED_REFRESH: Duration = Duration::from_secs(60 * 60);

/// One registered private root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct RootRecord {
    /// Absolute path of the private root.
    pub(super) path: PathBuf,
    /// First registration, Unix milliseconds.
    pub(super) created_ms: u64,
    /// The process that first registered the root.
    pub(super) creator_pid: u32,
    /// Working directory of that process, for the operator's benefit.
    pub(super) cwd: Option<PathBuf>,
    /// Last front-door use, Unix milliseconds (refreshed at most hourly).
    pub(super) last_used_ms: u64,
}

/// `<default root>/roots`.
pub(super) fn registry_dir(default_root: &Path) -> PathBuf {
    default_root.join(ROOTS_DIR_NAME)
}

/// Stable record file name for `root`: FNV-1a of the path bytes.
fn record_file_name(root: &Path) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in root.as_os_str().as_encoded_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{hash:016x}.json")
}

pub(super) fn unix_ms(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// Front-door hook: record that the active root was used, when it is a
/// private (non-default, unscoped) root. Best effort and cheap: one `stat`
/// while the record is fresh.
pub(crate) fn note_root_use(paths: &SoldrPaths) {
    if crate::core::current_scope().is_some() {
        return;
    }
    let Ok(default_root) = crate::core::default_root() else {
        return;
    };
    note_root_use_in(&default_root, &paths.root, SystemTime::now());
}

/// [`note_root_use`] with explicit inputs (tests).
pub(super) fn note_root_use_in(default_root: &Path, root: &Path, now: SystemTime) {
    if !default_root.is_dir() {
        return;
    }
    let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let default_canonical =
        std::fs::canonicalize(default_root).unwrap_or_else(|_| default_root.to_path_buf());
    if root == default_canonical || root.starts_with(&default_canonical) {
        return;
    }
    let dir = registry_dir(default_root);
    let file = dir.join(record_file_name(&root));
    let fresh = std::fs::metadata(&file)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|modified| now.duration_since(modified).ok())
        .is_some_and(|age| age < LAST_USED_REFRESH);
    if fresh {
        return;
    }
    let previous = read_record(&file).filter(|record| record.path == root);
    let record = RootRecord {
        path: root,
        created_ms: previous.as_ref().map_or(unix_ms(now), |r| r.created_ms),
        creator_pid: previous
            .as_ref()
            .map_or(std::process::id(), |r| r.creator_pid),
        cwd: previous
            .and_then(|r| r.cwd)
            .or_else(|| std::env::current_dir().ok()),
        last_used_ms: unix_ms(now),
    };
    let _ = write_record(&dir, &file, &record);
}

fn write_record(dir: &Path, file: &Path, record: &RootRecord) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let bytes = serde_json::to_vec_pretty(record).map_err(std::io::Error::other)?;
    let tmp = dir.join(format!(
        ".{}.{}.tmp",
        file.file_name().unwrap_or_default().to_string_lossy(),
        std::process::id()
    ));
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, file).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

fn read_record(file: &Path) -> Option<RootRecord> {
    serde_json::from_slice(&std::fs::read(file).ok()?).ok()
}

/// Every readable record, paired with its record file.
pub(super) fn list_records(default_root: &Path) -> Vec<(PathBuf, RootRecord)> {
    let Ok(entries) = std::fs::read_dir(registry_dir(default_root)) else {
        return Vec::new();
    };
    let files: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .collect();
    files
        .into_iter()
        .filter_map(|file| read_record(&file).map(|record| (file, record)))
        .collect()
}

/// Drop the record for a reclaimed (or vanished) root.
pub(super) fn forget(record_file: &Path) {
    let _ = std::fs::remove_file(record_file);
}
