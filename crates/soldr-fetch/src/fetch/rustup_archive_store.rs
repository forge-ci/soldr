//! A bounded store of verified toolchain archives (soldr#4854).
//!
//! rustup empties `<RUSTUP_HOME>/downloads/` after a successful install, so
//! a pre-fetched archive (soldr#4853) is used once and every fresh home
//! downloads it again. This store keeps a second copy, named by its sha256,
//! outside any rustup home. The pre-fetch asks it first and downloads only
//! on a miss.
//!
//! - Files are always **copied** between the store and a home, never
//!   hardlinked: rustup deletes what it finds in `downloads/`, and the
//!   store's file must survive that.
//! - An entry is re-hashed when it is restored. One that no longer matches
//!   its name is deleted and treated as a miss.
//! - Channel manifests for immutable channels (a dated nightly or beta, a
//!   version) are kept beside the archives, so a plan can be made without
//!   the network.
//! - The store is bounded by bytes. Eviction removes the oldest files
//!   first, by modification time: the time an archive entered the store.

use std::io::Read;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

/// Default bound: room for a few full toolchains with their targets.
pub const DEFAULT_MAX_BYTES: u64 = 4 * 1024 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct ArchiveStore {
    dir: PathBuf,
    max_bytes: u64,
}

fn sha256_of(path: &Path) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 1 << 20];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

/// Copy `source` to `destination` through `<destination>.partial`, so a
/// reader never sees a short file.
pub(crate) fn copy_atomic(source: &Path, destination: &Path) -> std::io::Result<u64> {
    if let Some(parent) = destination.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let partial = destination.with_extension("partial");
    let copied = std::fs::copy(source, &partial)
        .and_then(|bytes| std::fs::rename(&partial, destination).map(|()| bytes));
    if copied.is_err() {
        let _ = std::fs::remove_file(&partial);
    }
    copied
}

impl ArchiveStore {
    /// A store at `dir` holding at most `max_bytes` of archives.
    pub fn new(dir: PathBuf, max_bytes: u64) -> Self {
        Self { dir, max_bytes }
    }

    fn archive_path(&self, sha256: &str) -> PathBuf {
        self.dir.join("archives").join(sha256.to_ascii_lowercase())
    }

    fn manifest_path(&self, channel: &str) -> PathBuf {
        self.dir.join("manifests").join(format!("{channel}.toml"))
    }

    /// Copy the archive named `sha256` to `destination`. `Ok(None)` is a
    /// miss, including an entry whose content no longer hashes to its name
    /// (which is deleted).
    pub fn restore(&self, sha256: &str, destination: &Path) -> std::io::Result<Option<u64>> {
        let entry = self.archive_path(sha256);
        if !entry.is_file() {
            return Ok(None);
        }
        if !sha256_of(&entry)?.eq_ignore_ascii_case(sha256) {
            std::fs::remove_file(&entry)?;
            return Ok(None);
        }
        copy_atomic(&entry, destination).map(Some)
    }

    /// Keep a copy of `source`, which the caller has verified hashes to
    /// `sha256`.
    pub fn insert(&self, sha256: &str, source: &Path) -> std::io::Result<()> {
        let entry = self.archive_path(sha256);
        if entry.is_file() {
            return Ok(());
        }
        copy_atomic(source, &entry).map(|_| ())
    }

    /// Whether `channel` always names the same manifest: everything but the
    /// moving `stable`, `beta` and `nightly`.
    pub fn channel_is_immutable(channel: &str) -> bool {
        !matches!(channel, "stable" | "beta" | "nightly")
    }

    /// The manifest kept for an immutable `channel`, if any.
    pub fn manifest(&self, channel: &str) -> Option<String> {
        Self::channel_is_immutable(channel)
            .then(|| std::fs::read_to_string(self.manifest_path(channel)).ok())
            .flatten()
    }

    /// Keep `text`, a manifest already checked against its sidecar, for an
    /// immutable `channel`. A moving channel is not kept.
    pub fn save_manifest(&self, channel: &str, text: &str) -> std::io::Result<()> {
        if !Self::channel_is_immutable(channel) {
            return Ok(());
        }
        let path = self.manifest_path(channel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let partial = path.with_extension("partial");
        std::fs::write(&partial, text)?;
        std::fs::rename(&partial, &path)
    }

    /// Delete the oldest archives until the store is within its bound.
    /// Returns the bytes freed.
    pub fn evict(&self) -> u64 {
        let mut entries: Vec<(std::time::SystemTime, u64, PathBuf)> =
            std::fs::read_dir(self.dir.join("archives"))
                .into_iter()
                .flatten()
                .filter_map(Result::ok)
                .filter_map(|entry| {
                    let metadata = entry.metadata().ok()?;
                    metadata
                        .is_file()
                        .then(|| Some((metadata.modified().ok()?, metadata.len(), entry.path())))?
                })
                .collect();
        entries.sort();
        let mut total: u64 = entries.iter().map(|(_, bytes, _)| bytes).sum();
        let mut freed = 0;
        for (_, bytes, path) in entries {
            if total <= self.max_bytes {
                break;
            }
            if std::fs::remove_file(&path).is_ok() {
                total -= bytes;
                freed += bytes;
            }
        }
        freed
    }
}

#[cfg(test)]
#[path = "rustup_archive_store_tests.rs"]
mod tests;
