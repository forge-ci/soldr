//! Build-safe LRU/TTL eviction for `<soldr-root>/dylint/libraries/*` (soldr#4746).
//!
//! Layout created by `dylint_library_store`:
//! - `<root>/dylint/libraries/<channel>-<triple>-<key>/` (built lint library trees)
//! - `<root>/dylint/libraries/.locks/<name>.lock` (per-key advisory lock files;
//!   exclusive for publishers, shared for `--no-build` readers)
//! - `<root>/dylint/libraries/.closures-v2/` (dependency closure cache)
//!
//! Every eviction takes a non-blocking exclusive try-lock on the per-key lock
//! file (when `.locks` or the lock file exists) AND probes any Cargo
//! `.cargo-lock` inside the library tree. Active/locked directories are always
//! skipped without waiting, so this collector is safe to run during active
//! builds without holding the host-wide root maintenance lease.

use crate::cache_lib::cargo_lock::{self, CargoLockProbe};
use crate::cache_lib::path_safety::{is_link_or_reparse, validate_owned_directory};
use crate::cache_lib::target_registry::directory_size;
use crate::core::SoldrPaths;
use kernal_api::platform::fs::{try_lock_exclusive_owned, OwnedFileLock};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Default TTL for unused Dylint library build trees (7 days).
pub const DEFAULT_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// Default number of newest unlocked library trees retained per
/// toolchain/triple prefix.
pub const DEFAULT_KEEP_PER_PREFIX: usize = 4;

const LOCKS_DIR: &str = ".locks";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DylintLibrariesGcReport {
    pub candidates: usize,
    pub removed: usize,
    pub retained: usize,
    pub failed: usize,
    pub orphan_locks_removed: usize,
    pub bytes_reclaimed: u64,
}

#[derive(Debug)]
struct LibraryEntry {
    name: String,
    path: PathBuf,
    prefix: String,
    age: Duration,
}

pub fn store_root(paths: &SoldrPaths) -> PathBuf {
    paths.root.join("dylint").join("libraries")
}

/// Sweep with [`DEFAULT_MAX_AGE`] (7 days) and [`DEFAULT_KEEP_PER_PREFIX`] (4).
pub fn sweep_default(paths: &SoldrPaths, now: SystemTime) -> DylintLibrariesGcReport {
    sweep(paths, now, DEFAULT_MAX_AGE, DEFAULT_KEEP_PER_PREFIX)
}

/// Evict unused Dylint library trees older than `max_age` or beyond the newest
/// `keep_per_prefix` unlocked entries per toolchain/triple prefix, then prune
/// orphan `.locks/*.lock` files.
pub fn sweep(
    paths: &SoldrPaths,
    now: SystemTime,
    max_age: Duration,
    keep_per_prefix: usize,
) -> DylintLibrariesGcReport {
    let root = store_root(paths);
    let root_meta = match fs::symlink_metadata(&root) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return DylintLibrariesGcReport::default();
        }
        Err(_) => {
            return DylintLibrariesGcReport {
                retained: 1,
                failed: 1,
                ..DylintLibrariesGcReport::default()
            };
        }
    };
    if !root_meta.is_dir()
        || is_link_or_reparse(&root_meta)
        || validate_owned_directory(&paths.root, &root).is_err()
    {
        return DylintLibrariesGcReport {
            retained: 1,
            failed: 1,
            ..DylintLibrariesGcReport::default()
        };
    }

    let (groups, mut report) = scan_groups(&root, now);
    for (_, mut entries) in groups {
        // Newest first (smallest age first), tie-breaking deterministically by path.
        entries.sort_by(|a, b| a.age.cmp(&b.age).then_with(|| a.path.cmp(&b.path)));
        evict_group(&root, entries, max_age, keep_per_prefix, &mut report);
    }
    sweep_orphan_locks(&root, &mut report);
    report
}

fn scan_groups(
    root: &Path,
    now: SystemTime,
) -> (BTreeMap<String, Vec<LibraryEntry>>, DylintLibrariesGcReport) {
    let mut report = DylintLibrariesGcReport::default();
    let Ok(entries) = fs::read_dir(root) else {
        report.retained += 1;
        report.failed += 1;
        return (BTreeMap::new(), report);
    };
    let locks_dir = root.join(LOCKS_DIR);
    let mut groups: BTreeMap<String, Vec<LibraryEntry>> = BTreeMap::new();
    for entry in entries {
        let Ok(entry) = entry else {
            report.failed += 1;
            continue;
        };
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        // Skip hidden metadata entries (`.locks`, `.closures-v2`, `.lock`, etc.).
        if name.starts_with('.') {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            report.failed += 1;
            continue;
        };
        if !meta.is_dir() {
            continue;
        }
        if is_link_or_reparse(&meta) {
            report.retained += 1;
            continue;
        }
        let Ok(mut latest) = latest_tree_mtime(&path) else {
            report.retained += 1;
            report.failed += 1;
            continue;
        };
        // Include the per-key lockfile mtime so a recently locked/loaded shared
        // library is not considered stale.
        let lock_path = locks_dir.join(format!("{name}.lock"));
        if let Ok(lock_meta) = fs::symlink_metadata(&lock_path) {
            if lock_meta.is_file() && !is_link_or_reparse(&lock_meta) {
                if let Ok(lock_mtime) = lock_meta.modified() {
                    latest = latest.max(lock_mtime);
                }
            }
        }
        let age = now.duration_since(latest).unwrap_or_default();
        let prefix = toolchain_triple_prefix(&name).to_string();
        groups
            .entry(prefix.clone())
            .or_default()
            .push(LibraryEntry {
                name,
                path,
                prefix,
                age,
            });
    }
    (groups, report)
}

fn evict_group(
    root: &Path,
    entries: Vec<LibraryEntry>,
    max_age: Duration,
    keep_per_prefix: usize,
    report: &mut DylintLibrariesGcReport,
) {
    let may_exceed_cap = entries.len() > keep_per_prefix;
    let mut unlocked_kept = 0usize;
    for entry in entries {
        let over_ttl = entry.age >= max_age;
        if !over_ttl && unlocked_kept < keep_per_prefix {
            if may_exceed_cap && is_entry_locked(root, &entry) {
                // Locked entries stay protected without consuming one of the
                // `keep_per_prefix` unlocked slots.
                report.retained += 1;
                continue;
            }
            unlocked_kept += 1;
            continue;
        }
        evict_entry(root, &entry, report);
    }
}

fn evict_entry(root: &Path, entry: &LibraryEntry, report: &mut DylintLibrariesGcReport) {
    report.candidates += 1;
    let lock_path = key_lock_path(root, &entry.name);
    let key_lock = match try_acquire_key_lock(root, &lock_path) {
        Ok(KeyLockOutcome::Acquired(guard)) => guard,
        Ok(KeyLockOutcome::Busy) => {
            report.retained += 1;
            return;
        }
        Err(_) => {
            report.retained += 1;
            report.failed += 1;
            return;
        }
    };
    let _cargo_locks = match cargo_lock::probe(&entry.path) {
        Ok(CargoLockProbe::Idle(guard)) => guard,
        Ok(CargoLockProbe::Active(_)) => {
            report.retained += 1;
            return;
        }
        Err(_) => {
            report.retained += 1;
            report.failed += 1;
            return;
        }
    };
    let bytes = directory_size(&entry.path);
    match fs::remove_dir_all(&entry.path) {
        Ok(()) => {
            report.removed += 1;
            report.bytes_reclaimed = report.bytes_reclaimed.saturating_add(bytes);
            if let Some(guard) = key_lock {
                let _ = remove_locked_file(&lock_path, guard);
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(_) => {
            report.retained += 1;
            report.failed += 1;
        }
    }
}

fn is_entry_locked(root: &Path, entry: &LibraryEntry) -> bool {
    let lock_path = key_lock_path(root, &entry.name);
    if lock_path.exists() {
        match try_lock_existing_file(&lock_path) {
            Ok(Some(_guard)) => {}
            Ok(None) | Err(_) => return true,
        }
    }
    !matches!(cargo_lock::probe(&entry.path), Ok(CargoLockProbe::Idle(_)))
}

enum KeyLockOutcome {
    Acquired(Option<OwnedFileLock>),
    Busy,
}

fn key_lock_path(root: &Path, name: &str) -> PathBuf {
    root.join(LOCKS_DIR).join(format!("{name}.lock"))
}

fn try_acquire_key_lock(root: &Path, lock_path: &Path) -> io::Result<KeyLockOutcome> {
    let locks_dir = root.join(LOCKS_DIR);
    let lock_exists = fs::symlink_metadata(lock_path).is_ok();
    let locks_dir_ready = fs::symlink_metadata(&locks_dir)
        .is_ok_and(|meta| meta.is_dir() && !is_link_or_reparse(&meta));
    if !lock_exists && !locks_dir_ready {
        return Ok(KeyLockOutcome::Acquired(None));
    }
    if lock_exists {
        let meta = fs::symlink_metadata(lock_path)?;
        if !meta.is_file() || is_link_or_reparse(&meta) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid dylint key lock file",
            ));
        }
    }
    let file = match OpenOptions::new()
        .create(locks_dir_ready)
        .read(true)
        .write(true)
        .truncate(false)
        .open(lock_path)
    {
        Ok(file) => file,
        Err(error) if cargo_lock::lock_is_held(&error) => return Ok(KeyLockOutcome::Busy),
        Err(error) => return Err(error),
    };
    match try_lock_exclusive_owned(file) {
        Ok(guard) => Ok(KeyLockOutcome::Acquired(Some(guard))),
        Err(error) if cargo_lock::lock_is_held(&error) => Ok(KeyLockOutcome::Busy),
        Err(error) => Err(error),
    }
}

fn try_lock_existing_file(path: &Path) -> io::Result<Option<OwnedFileLock>> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file() || is_link_or_reparse(&meta) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid lock file",
        ));
    }
    let file = match OpenOptions::new().read(true).write(true).open(path) {
        Ok(file) => file,
        Err(error) if cargo_lock::lock_is_held(&error) => return Ok(None),
        Err(error) => return Err(error),
    };
    match try_lock_exclusive_owned(file) {
        Ok(guard) => Ok(Some(guard)),
        Err(error) if cargo_lock::lock_is_held(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Remove `path` while holding its exclusive lock. On Windows an open file
/// handle cannot be unlinked until closed, so fall back to dropping the guard
/// first only there.
fn remove_locked_file(path: &Path, guard: OwnedFileLock) -> bool {
    if fs::remove_file(path).is_ok() {
        drop(guard);
        return true;
    }
    if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
        drop(guard);
        return fs::remove_file(path).is_ok();
    }
    drop(guard);
    false
}

/// Remove orphan `.locks/<name>.lock` files whose library directory no longer
/// exists, only while holding an exclusive lock on the lock file.
fn sweep_orphan_locks(root: &Path, report: &mut DylintLibrariesGcReport) {
    let locks_dir = root.join(LOCKS_DIR);
    let Ok(meta) = fs::symlink_metadata(&locks_dir) else {
        return;
    };
    if !meta.is_dir() || is_link_or_reparse(&meta) {
        return;
    }
    let Ok(entries) = fs::read_dir(&locks_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(file_name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let Some(name) = file_name.strip_suffix(".lock") else {
            continue;
        };
        if name.is_empty() || root.join(name).exists() {
            continue;
        }
        let Ok(Some(guard)) = try_lock_existing_file(&path) else {
            continue;
        };
        // Re-check under the exclusive lock in case a linker recreated the dir.
        if root.join(name).exists() {
            drop(guard);
            continue;
        }
        if remove_locked_file(&path, guard) {
            report.orphan_locks_removed += 1;
        }
    }
}

/// Extract the `<channel>-<triple>` prefix from `<channel>-<triple>-<hexkey>`.
/// Entries without a trailing hex digest are grouped together under `""` so
/// legacy layouts remain bounded by `keep_per_prefix`.
pub fn toolchain_triple_prefix(name: &str) -> &str {
    if let Some((prefix, suffix)) = name.rsplit_once('-') {
        if !prefix.is_empty() && suffix.len() >= 8 && suffix.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return prefix;
        }
    }
    ""
}

fn latest_tree_mtime(root: &Path) -> io::Result<SystemTime> {
    let root_meta = fs::symlink_metadata(root)?;
    if is_link_or_reparse(&root_meta) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("linked dylint entry retained: {}", root.display()),
        ));
    }
    let mut latest = root_meta.modified()?;
    if !root_meta.is_dir() {
        return Ok(latest);
    }
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            let meta = fs::symlink_metadata(&path)?;
            if let Ok(mtime) = meta.modified() {
                latest = latest.max(mtime);
            }
            if meta.is_dir() && !is_link_or_reparse(&meta) {
                pending.push(path);
            }
        }
    }
    Ok(latest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use kernal_api::fs::{set_file_mtime, FileTime};

    const DAY: Duration = Duration::from_secs(24 * 60 * 60);
    const HOUR: Duration = Duration::from_secs(60 * 60);

    fn age_tree(path: &Path, when: SystemTime) {
        let mut stack = vec![path.to_path_buf()];
        let mut all = Vec::new();
        while let Some(current) = stack.pop() {
            all.push(current.clone());
            if fs::symlink_metadata(&current).is_ok_and(|m| m.is_dir() && !is_link_or_reparse(&m)) {
                for entry in fs::read_dir(&current).unwrap() {
                    stack.push(entry.unwrap().path());
                }
            }
        }
        let stamp = FileTime::from_system_time(when);
        for item in all.iter().rev() {
            set_file_mtime(item, stamp).unwrap();
        }
    }

    fn make_lib(root: &Path, name: &str, payload: &[u8], when: SystemTime) -> PathBuf {
        let dir = root.join("dylint").join("libraries").join(name);
        fs::create_dir_all(dir.join("release")).unwrap();
        fs::write(dir.join("release").join("liblint.so"), payload).unwrap();
        fs::write(dir.join(".last-used"), b"").unwrap();
        age_tree(&dir, when);
        dir
    }

    fn make_lock(root: &Path, name: &str, when: SystemTime) -> PathBuf {
        let locks = root.join("dylint").join("libraries").join(LOCKS_DIR);
        fs::create_dir_all(&locks).unwrap();
        let lock = locks.join(format!("{name}.lock"));
        fs::write(&lock, b"").unwrap();
        set_file_mtime(&lock, FileTime::from_system_time(when)).unwrap();
        lock
    }

    #[test]
    fn prefix_extraction_groups_by_toolchain_and_triple() {
        assert_eq!(
            toolchain_triple_prefix("nightly-2025-09-18-x86_64-unknown-linux-gnu-0123456789abcdef"),
            "nightly-2025-09-18-x86_64-unknown-linux-gnu"
        );
        assert_eq!(
            toolchain_triple_prefix("nightly-2025-09-18-aarch64-apple-darwin-deadbeef"),
            "nightly-2025-09-18-aarch64-apple-darwin"
        );
        assert_eq!(toolchain_triple_prefix("legacy-no-hash"), "");
    }

    #[test]
    fn stale_evicted_recent_kept_and_hidden_metadata_preserved() {
        let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let paths = SoldrPaths::with_root(tmp.path().join("owned"));
        let sibling = SoldrPaths::with_root(tmp.path().join("sibling"));
        let now = SystemTime::UNIX_EPOCH + 100 * DAY;

        let stale_name = "nightly-x86_64-unknown-linux-gnu-1111111111111111";
        let fresh_name = "nightly-x86_64-unknown-linux-gnu-2222222222222222";
        let stale_dir = make_lib(&paths.root, stale_name, &[b'a'; 1024], now - 8 * DAY);
        let stale_lock = make_lock(&paths.root, stale_name, now - 8 * DAY);
        let fresh_dir = make_lib(&paths.root, fresh_name, &[b'b'; 512], now - 2 * DAY);
        let sibling_dir = make_lib(&sibling.root, stale_name, &[b's'; 256], now - 30 * DAY);

        // Hidden metadata entries must never be removed.
        let closures = store_root(&paths).join(".closures-v2");
        fs::create_dir_all(&closures).unwrap();
        fs::write(closures.join("abc.json"), b"{}").unwrap();
        age_tree(&closures, now - 30 * DAY);

        // Recent lockfile mtime keeps an otherwise old directory alive.
        let lock_fresh_name = "nightly-x86_64-unknown-linux-gnu-3333333333333333";
        let lock_fresh_dir = make_lib(&paths.root, lock_fresh_name, &[b'c'; 256], now - 10 * DAY);
        let _lock_fresh = make_lock(&paths.root, lock_fresh_name, now - 1 * DAY);

        let report = sweep_default(&paths, now);
        assert_eq!(report.removed, 1, "{report:?}");
        assert_eq!(report.failed, 0, "{report:?}");
        assert!(report.bytes_reclaimed >= 1024, "{report:?}");
        assert!(!stale_dir.exists(), "stale >7d dir should be evicted");
        assert!(!stale_lock.exists(), "evicted dir's lock should be cleaned");
        assert!(fresh_dir.is_dir(), "fresh <7d dir must be kept");
        assert!(
            lock_fresh_dir.is_dir(),
            "recent lockfile mtime must protect active library"
        );
        assert!(
            closures.join("abc.json").is_file(),
            ".closures-v2 must stay"
        );
        assert!(
            store_root(&paths).join(LOCKS_DIR).is_dir(),
            ".locks must stay"
        );
        assert!(sibling_dir.is_dir(), "sibling root must be untouched");
    }

    #[test]
    fn locked_library_is_skipped_by_key_lock_and_cargo_lock() {
        let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let paths = SoldrPaths::with_root(tmp.path().join("owned"));
        let now = SystemTime::UNIX_EPOCH + 100 * DAY;

        let key_locked_name = "nightly-x86_64-unknown-linux-gnu-aaaaaaaaaaaaaaaa";
        let shared_locked_name = "nightly-x86_64-unknown-linux-gnu-bbbbbbbbbbbbbbbb";
        let cargo_locked_name = "nightly-x86_64-unknown-linux-gnu-cccccccccccccccc";
        let unlocked_name = "nightly-x86_64-unknown-linux-gnu-dddddddddddddddd";

        let key_locked_dir = make_lib(&paths.root, key_locked_name, b"key", now - 20 * DAY);
        let key_lock_path = make_lock(&paths.root, key_locked_name, now - 20 * DAY);
        let key_file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&key_lock_path)
            .unwrap();
        let _key_guard = try_lock_exclusive_owned(key_file).unwrap();

        let shared_locked_dir =
            make_lib(&paths.root, shared_locked_name, b"shared", now - 20 * DAY);
        let shared_lock_path = make_lock(&paths.root, shared_locked_name, now - 20 * DAY);
        let shared_file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&shared_lock_path)
            .unwrap();
        let _shared_guard = kernal_api::platform::fs::try_lock_shared_owned(shared_file).unwrap();

        let cargo_locked_dir = make_lib(&paths.root, cargo_locked_name, b"cargo", now - 20 * DAY);
        let cargo_lock_file_path = cargo_locked_dir.join(".cargo-lock");
        fs::write(&cargo_lock_file_path, b"").unwrap();
        age_tree(&cargo_locked_dir, now - 20 * DAY);
        let cargo_file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&cargo_lock_file_path)
            .unwrap();
        let _cargo_guard = try_lock_exclusive_owned(cargo_file).unwrap();

        let unlocked_dir = make_lib(&paths.root, unlocked_name, b"evict", now - 20 * DAY);

        let report = sweep_default(&paths, now);
        assert_eq!(report.removed, 1, "{report:?}");
        assert_eq!(report.retained, 3, "{report:?}");
        assert_eq!(report.failed, 0, "{report:?}");
        assert!(
            key_locked_dir.is_dir(),
            "exclusive key-locked dir must stay"
        );
        assert!(
            shared_locked_dir.is_dir(),
            "shared (--no-build) key-locked dir must stay"
        );
        assert!(cargo_locked_dir.is_dir(), "cargo-locked dir must stay");
        assert!(!unlocked_dir.exists(), "unlocked stale dir must be evicted");
    }

    #[test]
    fn count_cap_keeps_newest_n_unlocked_per_prefix_plus_locked() {
        let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let paths = SoldrPaths::with_root(tmp.path().join("owned"));
        let now = SystemTime::UNIX_EPOCH + 100 * DAY;

        // 7 fresh entries for prefix A: #1 is locked, #0,#2,#3,#4 should stay (4 unlocked),
        // #5 and #6 should be evicted.
        let mut prefix_a = Vec::new();
        for i in 0..7u32 {
            let name = format!("nightly-x86_64-unknown-linux-gnu-{i:016x}");
            let dir = make_lib(&paths.root, &name, &[b'x'; 128], now - (i + 1) * HOUR);
            prefix_a.push((name, dir));
        }
        let locked_lock = make_lock(&paths.root, &prefix_a[1].0, now - 2 * HOUR);
        let lock_file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&locked_lock)
            .unwrap();
        let _guard = try_lock_exclusive_owned(lock_file).unwrap();

        // 2 fresh entries for prefix B: well under cap of 4, both must stay.
        let b0 = make_lib(
            &paths.root,
            "nightly-aarch64-apple-darwin-0000000000000001",
            b"b0",
            now - 10 * HOUR,
        );
        let b1 = make_lib(
            &paths.root,
            "nightly-aarch64-apple-darwin-0000000000000002",
            b"b1",
            now - 11 * HOUR,
        );

        let report = sweep(&paths, now, DEFAULT_MAX_AGE, DEFAULT_KEEP_PER_PREFIX);
        assert_eq!(report.removed, 2, "{report:?}");
        assert_eq!(report.failed, 0, "{report:?}");
        for idx in [0, 1, 2, 3, 4] {
            assert!(
                prefix_a[idx].1.is_dir(),
                "prefix A entry {idx} should survive"
            );
        }
        assert!(
            !prefix_a[5].1.exists(),
            "prefix A entry 5 should be evicted"
        );
        assert!(
            !prefix_a[6].1.exists(),
            "prefix A entry 6 should be evicted"
        );
        assert!(b0.is_dir() && b1.is_dir(), "prefix B entries must survive");
    }

    #[test]
    fn orphan_lock_files_are_cleaned_only_when_unlocked() {
        let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let paths = SoldrPaths::with_root(tmp.path().join("owned"));
        let now = SystemTime::UNIX_EPOCH + 100 * DAY;

        let orphan_unlocked = make_lock(&paths.root, "nightly-x86_64-deadbeef00000001", now);
        let orphan_locked = make_lock(&paths.root, "nightly-x86_64-deadbeef00000002", now);
        let active_name = "nightly-x86_64-deadbeef00000003";
        let _active_dir = make_lib(&paths.root, active_name, b"keep", now - HOUR);
        let active_lock = make_lock(&paths.root, active_name, now - HOUR);

        let locked_file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&orphan_locked)
            .unwrap();
        let _guard = try_lock_exclusive_owned(locked_file).unwrap();

        let report = sweep_default(&paths, now);
        assert_eq!(report.orphan_locks_removed, 1, "{report:?}");
        assert!(!orphan_unlocked.exists(), "unlocked orphan lock removed");
        assert!(orphan_locked.exists(), "locked orphan lock preserved");
        assert!(active_lock.exists(), "live library lock preserved");
    }
}
