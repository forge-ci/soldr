//! forge-ci/soldr#4316: the `soldr proxy` store layout and its offline
//! maintenance (`stats`, `verify`, `gc`).
//!
//! ```text
//! <store>/blobs/<aa>/<sha256>          verified, content-addressed objects
//! <store>/index/<aa>/<sha256(url)>     URL -> digest (immutable routes only)
//! <store>/mutable/<aa>/<sha256(url)>   last body of a mutable route
//! <store>/mutable/<aa>/<key>.meta      `etag\nlast-modified\nfetched_ms`
//! <store>/tmp/                         in-flight writes
//! ```
//!
//! A blob's mtime is its last use: every hit touches it, so `gc` evicts the
//! least recently used blobs first until the store fits the quota.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use kernal_api::hash::Sha256Hasher;

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256Hasher::new();
    hasher.update(bytes);
    hasher.finalize().to_hex()
}

fn sharded(store: &Path, kind: &str, key: &str) -> PathBuf {
    store.join(kind).join(&key[..2]).join(key)
}

pub fn blob_path(store: &Path, digest: &str) -> PathBuf {
    sharded(store, "blobs", digest)
}

fn url_key(url: &str) -> String {
    sha256_hex(url.as_bytes())
}

/// Mark `blob` as just used (LRU clock). Failures only weaken gc ordering.
pub fn touch(blob: &Path) {
    if let Ok(file) = fs::File::options().write(true).open(blob) {
        let _ = file.set_modified(SystemTime::now());
    }
}

/// Write `bytes` to `path` via a temp file in `<store>/tmp` and a rename.
pub fn write_atomic(store: &Path, path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut temp = tempfile::NamedTempFile::new_in(store.join("tmp"))?;
    io::Write::write_all(&mut temp, bytes)?;
    temp.as_file().sync_all()?;
    temp.persist(path).map_err(|error| error.error)?;
    Ok(())
}

/// Record that `url` (on an immutable route) has content `digest`.
pub fn index_record(store: &Path, url: &str, digest: &str) -> io::Result<()> {
    write_atomic(
        store,
        &sharded(store, "index", &url_key(url)),
        digest.as_bytes(),
    )
}

/// The recorded digest for `url`, when its blob is still present.
pub fn index_lookup(store: &Path, url: &str) -> Option<String> {
    let digest = fs::read_to_string(sharded(store, "index", &url_key(url))).ok()?;
    let digest = digest.trim().to_owned();
    (digest.len() == 64 && blob_path(store, &digest).is_file()).then_some(digest)
}

/// Cached state of one mutable URL.
pub struct MutableEntry {
    pub body: PathBuf,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub fetched_ms: u128,
}

pub fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis())
}

fn mutable_paths(store: &Path, url: &str) -> (PathBuf, PathBuf) {
    let body = sharded(store, "mutable", &url_key(url));
    let meta = body.with_extension("meta");
    (body, meta)
}

pub fn mutable_load(store: &Path, url: &str) -> Option<MutableEntry> {
    let (body, meta) = mutable_paths(store, url);
    let text = fs::read_to_string(meta).ok()?;
    let mut lines = text.lines();
    let field = |value: Option<&str>| value.filter(|v| !v.is_empty()).map(str::to_owned);
    let etag = field(lines.next());
    let last_modified = field(lines.next());
    let fetched_ms = lines.next()?.parse().ok()?;
    body.is_file().then_some(MutableEntry {
        body,
        etag,
        last_modified,
        fetched_ms,
    })
}

pub fn mutable_store(
    store: &Path,
    url: &str,
    body: Option<&[u8]>,
    etag: Option<&str>,
    last_modified: Option<&str>,
) -> io::Result<()> {
    let (body_path, meta) = mutable_paths(store, url);
    if let Some(bytes) = body {
        write_atomic(store, &body_path, bytes)?;
    }
    let text = format!(
        "{}\n{}\n{}\n",
        etag.unwrap_or_default(),
        last_modified.unwrap_or_default(),
        now_ms()
    );
    write_atomic(store, &meta, text.as_bytes())
}

struct Blob {
    path: PathBuf,
    name: String,
    bytes: u64,
    used: SystemTime,
}

fn files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            files(&path, out);
        } else {
            out.push(path);
        }
    }
}

fn blobs(store: &Path) -> Vec<Blob> {
    let mut paths = Vec::new();
    files(&store.join("blobs"), &mut paths);
    paths
        .into_iter()
        .filter_map(|path| {
            let metadata = fs::metadata(&path).ok()?;
            Some(Blob {
                name: path.file_name()?.to_string_lossy().into_owned(),
                bytes: metadata.len(),
                used: metadata.modified().unwrap_or(UNIX_EPOCH),
                path,
            })
        })
        .collect()
}

fn count(store: &Path, kind: &str) -> usize {
    let mut paths = Vec::new();
    files(&store.join(kind), &mut paths);
    paths.len()
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct StoreReport {
    pub blobs: usize,
    pub blob_bytes: u64,
    pub index_entries: usize,
    pub mutable_files: usize,
}

pub fn stats(store: &Path) -> StoreReport {
    let blobs = blobs(store);
    StoreReport {
        blobs: blobs.len(),
        blob_bytes: blobs.iter().map(|blob| blob.bytes).sum(),
        index_entries: count(store, "index"),
        mutable_files: count(store, "mutable"),
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct VerifyReport {
    pub checked: usize,
    pub removed: Vec<String>,
}

/// Re-hash every blob; delete those whose bytes no longer match their name.
pub fn verify(store: &Path) -> io::Result<VerifyReport> {
    let mut report = VerifyReport::default();
    for blob in blobs(store) {
        report.checked += 1;
        let mut file = fs::File::open(&blob.path)?;
        let mut hasher = Sha256Hasher::new();
        let mut buffer = vec![0u8; 1 << 16];
        loop {
            let read = io::Read::read(&mut file, &mut buffer)?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
        }
        if hasher.finalize().to_hex() != blob.name {
            fs::remove_file(&blob.path)?;
            report.removed.push(blob.name);
        }
    }
    Ok(report)
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct GcReport {
    pub evicted: Vec<String>,
    pub freed_bytes: u64,
    pub kept_bytes: u64,
}

/// Evict least recently used blobs until they total at most `max_bytes`.
/// Stale temp files are removed too.
pub fn gc(store: &Path, max_bytes: u64) -> io::Result<GcReport> {
    let mut temps = Vec::new();
    files(&store.join("tmp"), &mut temps);
    let hour_ago = SystemTime::now() - std::time::Duration::from_secs(3600);
    for temp in temps {
        if fs::metadata(&temp)
            .and_then(|m| m.modified())
            .is_ok_and(|t| t < hour_ago)
        {
            let _ = fs::remove_file(temp);
        }
    }
    let mut blobs = blobs(store);
    blobs.sort_by_key(|blob| blob.used);
    let mut report = GcReport {
        kept_bytes: blobs.iter().map(|blob| blob.bytes).sum(),
        ..GcReport::default()
    };
    for blob in blobs {
        if report.kept_bytes <= max_bytes {
            break;
        }
        fs::remove_file(&blob.path)?;
        report.kept_bytes -= blob.bytes;
        report.freed_bytes += blob.bytes;
        report.evicted.push(blob.name);
    }
    Ok(report)
}

#[cfg(test)]
#[path = "store_tests.rs"]
mod tests;
