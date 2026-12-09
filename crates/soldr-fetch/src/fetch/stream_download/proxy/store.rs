//! forge-ci/soldr#4316: the `soldr proxy` store layout and its offline
//! maintenance (`stats`, `verify`, `gc`).
//!
//! ```text
//! <store>/blobs/<aa>/<sha256>          verified, content-addressed objects
//! <store>/index/<aa>/<sha256(url)>     URL -> digest (immutable routes only)
//! <store>/mutable/<aa>/<sha256(url)>   last body of a mutable route
//! <store>/mutable/<aa>/<key>.meta      `etag\nlast-modified\nfetched_ms`
//! <store>/expect/<aa>/<sha256(key)>    digest an index recorded for `<host><path>`
//! <store>/negative/<aa>/<sha256(url)>  `<status>\n<fetched_ms>` for a 404/410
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

// Actions blobs require a job-scoped grant. The generic digest route only
// resolves the public blob namespace.
pub(super) fn actions_blob_path(store: &Path, digest: &str) -> PathBuf {
    sharded(store, "actions-blobs", digest)
}

/// Commit an already verified Actions blob, replacing any damaged local copy.
pub(super) fn replace_actions_blob(
    store: &Path,
    temp: kernal_api::fs::TemporaryFile,
    digest: &str,
) -> io::Result<()> {
    let path = actions_blob_path(store, digest);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    persist(temp, &path)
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
    let mut temp = kernal_api::fs::TemporaryFile::new_in(store.join("tmp"))?;
    io::Write::write_all(&mut temp, bytes)?;
    persist(temp, path)
}

pub(super) async fn write_atomic_async(
    store: &Path,
    path: PathBuf,
    bytes: Vec<u8>,
) -> io::Result<()> {
    let store = store.to_path_buf();
    kernal_api::rt::tokio::task::spawn_blocking(move || write_atomic(&store, &path, &bytes)).await?
}

/// Close the write handle before the atomic rename, then record the final path.
pub(super) fn persist(temp: kernal_api::fs::TemporaryFile, path: &Path) -> io::Result<()> {
    soldr_platform::durability::sync_before_publish(temp.as_file())?;
    temp.into_temp_path()
        .persist(path)
        .map_err(|error| error.error)?;
    soldr_platform::durability::record_published(path);
    Ok(())
}

pub(super) async fn persist_async(
    temp: kernal_api::fs::TemporaryFile,
    path: PathBuf,
) -> io::Result<()> {
    kernal_api::rt::tokio::task::spawn_blocking(move || persist(temp, &path)).await?
}

/// Continue spooling a verified download outside a store that stopped accepting writes.
pub(super) fn move_spool(
    temp: &kernal_api::fs::TemporaryFile,
    written: u64,
    chunk: &[u8],
) -> io::Result<kernal_api::fs::TemporaryFile> {
    let mut fallback = kernal_api::fs::TemporaryFile::new()?;
    io::copy(&mut io::Read::take(temp.reopen()?, written), &mut fallback)?;
    io::Write::write_all(&mut fallback, chunk)?;
    Ok(fallback)
}

/// Record that `url` (on an immutable route) has content `digest`.
pub fn index_record(store: &Path, url: &str, digest: &str) -> io::Result<()> {
    write_atomic(
        store,
        &sharded(store, "index", &url_key(url)),
        digest.as_bytes(),
    )
}

pub(super) async fn index_record_async(store: &Path, url: &str, digest: &str) -> io::Result<()> {
    write_atomic_async(
        store,
        sharded(store, "index", &url_key(url)),
        digest.as_bytes().to_vec(),
    )
    .await
}

/// The recorded digest for `url`, when its blob is still present.
pub fn index_lookup(store: &Path, url: &str) -> Option<String> {
    let digest = fs::read_to_string(sharded(store, "index", &url_key(url))).ok()?;
    let digest = digest.trim().to_owned();
    (super::is_sha256_hex(&digest) && blob_path(store, &digest).is_file()).then_some(digest)
}

/// Record the digest an index lists for `key` (`<host><path>`): `sha256 <hex>`
/// or `sha512 <base64>`.
pub fn expect_record(store: &Path, key: &str, digest: &str) -> io::Result<()> {
    write_atomic(
        store,
        &sharded(store, "expect", &url_key(key)),
        digest.as_bytes(),
    )
}

pub fn expect_lookup(store: &Path, key: &str) -> Option<String> {
    fs::read_to_string(sharded(store, "expect", &url_key(key)))
        .ok()
        .map(|text| text.trim().to_owned())
}

/// Remember that `url` answered `status` (404 or 410).
pub fn negative_record(store: &Path, url: &str, status: u16) -> io::Result<()> {
    let text = format!("{status}\n{}\n", now_ms());
    write_atomic(
        store,
        &sharded(store, "negative", &url_key(url)),
        text.as_bytes(),
    )
}

/// The cached negative status for `url` while younger than `ttl_secs`.
pub fn negative_lookup(store: &Path, url: &str, ttl_secs: u64) -> Option<u16> {
    let text = fs::read_to_string(sharded(store, "negative", &url_key(url))).ok()?;
    let mut lines = text.lines();
    let status = lines.next()?.parse().ok()?;
    let fetched: u128 = lines.next()?.parse().ok()?;
    (now_ms().saturating_sub(fetched) < u128::from(ttl_secs) * 1000).then_some(status)
}

/// Cached state of one mutable URL.
pub struct MutableEntry {
    pub body: PathBuf,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub fetched_ms: u128,
    pub content_type: Option<String>,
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
    let content_type = field(lines.next());
    body.is_file().then_some(MutableEntry {
        body,
        etag,
        last_modified,
        fetched_ms,
        content_type,
    })
}

/// Validators and content type saved beside a mutable body.
#[derive(Default)]
pub struct MutableMeta {
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub content_type: Option<String>,
}

pub fn mutable_store(
    store: &Path,
    url: &str,
    body: Option<&[u8]>,
    meta_fields: &MutableMeta,
) -> io::Result<()> {
    let (body_path, meta) = mutable_paths(store, url);
    if let Some(bytes) = body {
        write_atomic(store, &body_path, bytes)?;
    }
    let text = format!(
        "{}\n{}\n{}\n{}\n",
        meta_fields.etag.as_deref().unwrap_or_default(),
        meta_fields.last_modified.as_deref().unwrap_or_default(),
        now_ms(),
        meta_fields.content_type.as_deref().unwrap_or_default(),
    );
    write_atomic(store, &meta, text.as_bytes())
}

pub(in crate::fetch) struct Blob {
    pub path: PathBuf,
    pub name: String,
    pub bytes: u64,
    pub used: SystemTime,
}

pub(super) fn files(dir: &Path, out: &mut Vec<PathBuf>) {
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
    let mut blobs = entries(store, "blobs");
    blobs.extend(entries(store, "actions-blobs"));
    blobs
}

pub(super) fn entries(store: &Path, kind: &str) -> Vec<Blob> {
    let mut paths = Vec::new();
    files(&store.join(kind), &mut paths);
    paths
        .into_iter()
        .filter_map(|path| {
            let name = path.file_name()?.to_str()?;
            if !super::is_sha256_hex(name) {
                return None;
            }
            let metadata = fs::metadata(&path).ok()?;
            Some(Blob {
                name: name.to_owned(),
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

fn stores(root: &Path) -> impl Iterator<Item = PathBuf> {
    std::iter::once(root.to_path_buf()).chain(
        fs::read_dir(root.join("tiers"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.is_dir()),
    )
}

pub fn stats(store: &Path) -> StoreReport {
    let mut report = StoreReport::default();
    for dir in stores(store) {
        let blobs = blobs(&dir);
        report.blobs += blobs.len();
        report.blob_bytes += blobs.iter().map(|blob| blob.bytes).sum::<u64>();
        report.index_entries += count(&dir, "index");
        report.mutable_files += count(&dir, "mutable");
    }
    report
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct VerifyReport {
    pub checked: usize,
    pub removed: Vec<String>,
}

/// Re-hash every blob; delete those whose bytes no longer match their name.
pub fn verify(store: &Path) -> io::Result<VerifyReport> {
    let mut report = VerifyReport::default();
    for dir in stores(store).filter(|dir| dir.is_dir()) {
        let Some(_lease) = super::quota::try_exclusive(&dir)? else {
            eprintln!(
                "soldr proxy WARN: skipping verify while {} is in use",
                dir.display()
            );
            continue;
        };
        verify_dir(&dir, &mut report)?;
        super::actions_cache::prune_entries(&dir);
    }
    Ok(report)
}

fn verify_dir(dir: &Path, report: &mut VerifyReport) -> io::Result<()> {
    for blob in blobs(dir) {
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
    Ok(())
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct GcReport {
    pub evicted: Vec<String>,
    pub freed_bytes: u64,
    pub kept_bytes: u64,
    pub busy: bool,
}

/// Evict least recently used blobs until they total at most `max_bytes`.
/// Stale temp files and negative entries older than an hour are removed too.
pub fn gc(store: &Path, max_bytes: u64) -> io::Result<GcReport> {
    if !store.is_dir() {
        return Ok(GcReport::default());
    }
    gc_tier(store, super::policy::DEFAULT_TIER, max_bytes, false)
}

pub(super) fn gc_tier(
    store: &Path,
    tier: &str,
    max_bytes: u64,
    include_mutable: bool,
) -> io::Result<GcReport> {
    let lease = super::quota::try_exclusive(store)?;
    let mut entries = blobs(store);
    if include_mutable {
        entries.extend(self::entries(store, "mutable"));
    }
    let bytes = entries.iter().map(|blob| blob.bytes).sum();
    super::quota::warn_overage(tier, bytes, max_bytes);
    let Some(_lease) = lease else {
        return Ok(GcReport {
            kept_bytes: bytes,
            busy: true,
            ..GcReport::default()
        });
    };
    clean_old_files(store);
    let grants = super::actions_cache::live_archive_grants(store);
    let report = evict_lru(entries, max_bytes, |blob| {
        if blob
            .path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|digest| {
                grants.contains(digest) && blob.path == actions_blob_path(store, digest)
            })
        {
            return Ok(false);
        }
        fs::remove_file(&blob.path)?;
        let meta = blob.path.with_extension("meta");
        if meta.is_file() {
            fs::remove_file(meta)?;
        }
        Ok(true)
    })?;
    clean_url_records(store);
    super::actions_cache::prune_entries(store);
    Ok(report)
}

pub(in crate::fetch) fn evict_lru(
    mut entries: Vec<Blob>,
    max_bytes: u64,
    mut remove: impl FnMut(&Blob) -> io::Result<bool>,
) -> io::Result<GcReport> {
    let mut report = GcReport {
        kept_bytes: entries.iter().map(|blob| blob.bytes).sum(),
        ..GcReport::default()
    };
    entries.sort_by(|left, right| {
        left.used
            .cmp(&right.used)
            .then_with(|| left.path.cmp(&right.path))
    });
    for blob in entries {
        if report.kept_bytes <= max_bytes {
            break;
        }
        if !remove(&blob)? {
            report.busy = true;
            continue;
        }
        report.kept_bytes -= blob.bytes;
        report.freed_bytes += blob.bytes;
        report.evicted.push(blob.name);
    }
    Ok(report)
}

fn clean_url_records(store: &Path) {
    let mut paths = Vec::new();
    files(&store.join("index"), &mut paths);
    for path in paths {
        if let Ok(digest) = fs::read_to_string(&path) {
            let digest = digest.trim();
            if !super::is_sha256_hex(digest) || !blob_path(store, digest).is_file() {
                let _ = fs::remove_file(path);
            }
        }
    }
}

fn clean_old_files(store: &Path) {
    let mut temps = Vec::new();
    files(&store.join("tmp"), &mut temps);
    files(&store.join("negative"), &mut temps);
    let hour_ago = SystemTime::now() - std::time::Duration::from_secs(3600);
    for temp in temps {
        if fs::metadata(&temp)
            .and_then(|m| m.modified())
            .is_ok_and(|t| t < hour_ago)
        {
            let _ = fs::remove_file(temp);
        }
    }
}

/// Test hook: make every negative and mutable entry `by_ms` older.
#[cfg(test)]
pub fn age_entries(store: &Path, by_ms: u128) {
    let mut paths = Vec::new();
    files(&store.join("negative"), &mut paths);
    files(&store.join("mutable"), &mut paths);
    for path in paths {
        let negative = path.starts_with(store.join("negative"));
        if !negative && path.extension().is_none_or(|ext| ext != "meta") {
            continue;
        }
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let stamp_line = if negative { 1 } else { 2 };
        let lines: Vec<String> = text
            .lines()
            .enumerate()
            .map(|(at, line)| match line.parse::<u128>() {
                Ok(ms) if at == stamp_line => ms.saturating_sub(by_ms).to_string(),
                _ => line.to_owned(),
            })
            .collect();
        let _ = fs::write(&path, format!("{}\n", lines.join("\n")));
    }
}

#[cfg(test)]
#[path = "store_tests.rs"]
mod tests;
