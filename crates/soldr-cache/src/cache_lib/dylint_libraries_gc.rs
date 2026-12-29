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

/// Default number of newest unlocked inner `<lint-crate>-<16-hex>` variant
/// directories retained per lint crate inside each surviving closure
/// (soldr#5243).
pub const DEFAULT_KEEP_VARIANTS_PER_CRATE: usize = 2;

/// Default number of newest live inner `<lint-crate>-<16-hex>` symlink aliases
/// retained per lint crate inside each surviving closure (soldr#5243).
pub const DEFAULT_KEEP_SYMLINKS_PER_CRATE: usize = 16;

/// Prefix for same-closure temporary directories created while retiring a
/// duplicate real variant directory into a canonical symlink (soldr#5243).
pub const RETIRING_VARIANT_PREFIX: &str = ".retiring-";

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

impl DylintLibrariesGcReport {
    fn merge(&mut self, other: &Self) {
        self.candidates = self.candidates.saturating_add(other.candidates);
        self.removed = self.removed.saturating_add(other.removed);
        self.retained = self.retained.saturating_add(other.retained);
        self.failed = self.failed.saturating_add(other.failed);
        self.orphan_locks_removed = self
            .orphan_locks_removed
            .saturating_add(other.orphan_locks_removed);
        self.bytes_reclaimed = self.bytes_reclaimed.saturating_add(other.bytes_reclaimed);
    }
}

/// Result of pruning inner `<lint-crate>-<16-hex>` variants inside one
/// surviving closure directory (soldr#5243).
#[derive(Debug, Default)]
pub struct InnerVariantPruneResult {
    pub removed_paths: Vec<PathBuf>,
    pub report: DylintLibrariesGcReport,
}

#[derive(Debug)]
struct LibraryEntry {
    name: String,
    path: PathBuf,
    age: Duration,
}

#[derive(Debug)]
struct InnerVariantDir {
    path: PathBuf,
    age: Duration,
}

#[derive(Debug)]
struct InnerVariantLink {
    path: PathBuf,
    age: Duration,
    broken: bool,
}

pub fn store_root(paths: &SoldrPaths) -> PathBuf {
    paths.root.join("dylint").join("libraries")
}

/// Sweep with [`DEFAULT_MAX_AGE`] (7 days), [`DEFAULT_KEEP_PER_PREFIX`] (4),
/// and [`DEFAULT_KEEP_VARIANTS_PER_CRATE`] (2).
pub fn sweep_default(paths: &SoldrPaths, now: SystemTime) -> DylintLibrariesGcReport {
    sweep(paths, now, DEFAULT_MAX_AGE, DEFAULT_KEEP_PER_PREFIX)
}

/// Evict unused Dylint library trees older than `max_age` or beyond the newest
/// `keep_per_prefix` unlocked entries per toolchain/triple prefix, evict excess
/// or stale inner `<lint-crate>-<16-hex>` variants inside surviving closures,
/// then prune orphan `.locks/*.lock` files.
pub fn sweep(
    paths: &SoldrPaths,
    now: SystemTime,
    max_age: Duration,
    keep_per_prefix: usize,
) -> DylintLibrariesGcReport {
    sweep_with_variant_limits(
        paths,
        now,
        max_age,
        keep_per_prefix,
        max_age,
        DEFAULT_KEEP_VARIANTS_PER_CRATE.min(keep_per_prefix),
    )
}

/// Like [`sweep`], with explicit inner-variant TTL and per-crate retention cap.
pub fn sweep_with_variant_limits(
    paths: &SoldrPaths,
    now: SystemTime,
    max_age: Duration,
    keep_per_prefix: usize,
    variant_max_age: Duration,
    keep_variants_per_crate: usize,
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
    let mut surviving_closures = Vec::new();
    for (_, mut entries) in groups {
        // Newest first (smallest age first), tie-breaking deterministically by path.
        entries.sort_by(|a, b| a.age.cmp(&b.age).then_with(|| a.path.cmp(&b.path)));
        surviving_closures.extend(evict_group(
            &root,
            entries,
            max_age,
            keep_per_prefix,
            &mut report,
        ));
    }
    for closure in surviving_closures {
        let inner = prune_closure_inner_variants(
            &root,
            &closure.path,
            now,
            variant_max_age,
            keep_variants_per_crate,
            false,
        );
        report.merge(&inner.report);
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
            .entry(prefix)
            .or_default()
            .push(LibraryEntry { name, path, age });
    }
    (groups, report)
}

fn evict_group(
    root: &Path,
    entries: Vec<LibraryEntry>,
    max_age: Duration,
    keep_per_prefix: usize,
    report: &mut DylintLibrariesGcReport,
) -> Vec<LibraryEntry> {
    let may_exceed_cap = entries.len() > keep_per_prefix;
    let mut unlocked_kept = 0usize;
    let mut surviving = Vec::new();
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
            surviving.push(entry);
            continue;
        }
        // Entries scheduled for full-closure eviction are either removed or
        // skipped due to active locks/errors; do not re-walk them for inner
        // variant eviction in the same pass.
        evict_entry(root, &entry, report);
    }
    surviving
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
    let cargo_locks = match cargo_lock::probe(&entry.path) {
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
    match crate::cache_lib::artifact_lease::remove_dir_all_with_lease(
        &entry.path,
        &cargo_locks.deletion_proof(),
    ) {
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

/// Extract `<lint-crate>` from an inner `cargo-dylint` 6.6+ library variant
/// directory name of the form `<lint-crate>-<16-hex>` (soldr#5243).
pub fn variant_crate_name(name: &str) -> Option<&str> {
    if name.starts_with('.') {
        return None;
    }
    let (crate_name, suffix) = name.rsplit_once('-')?;
    if !crate_name.is_empty()
        && !crate_name.contains(['/', '\\'])
        && suffix.len() == 16
        && suffix.bytes().all(|b| b.is_ascii_hexdigit())
    {
        Some(crate_name)
    } else {
        None
    }
}

/// Prune excess or stale inner `<lint-crate>-<16-hex>` build trees and broken
/// or excess variant symlinks inside one surviving closure directory
/// (soldr#5243).
///
/// Validates that `closure_dir` is a real directory directly owned under
/// `root`, acquires a non-blocking exclusive try-lock on the parent closure's
/// `.locks/<closure>.lock` *before* scanning or selecting candidates (leaving
/// the parent lock file intact), and probes `.cargo-lock` inside each
/// candidate real variant directory.
pub fn prune_closure_inner_variants(
    root: &Path,
    closure_dir: &Path,
    now: SystemTime,
    variant_max_age: Duration,
    keep_variants_per_crate: usize,
    dry_run: bool,
) -> InnerVariantPruneResult {
    let mut result = InnerVariantPruneResult::default();
    if !validate_closure_dir(root, closure_dir) {
        result.report.retained += 1;
        result.report.failed += 1;
        return result;
    }
    let Some(closure_name) = closure_dir.file_name().and_then(|n| n.to_str()) else {
        return result;
    };
    // Cheap one-level check so closures with zero `<crate>-<16-hex>` entries
    // return without touching `.locks/<closure>.lock`.
    if !closure_has_any_variant_entry(closure_dir) {
        return result;
    }

    let lock_path = key_lock_path(root, closure_name);
    let _parent_lock = match try_acquire_key_lock(root, &lock_path) {
        Ok(KeyLockOutcome::Acquired(guard)) => guard,
        Ok(KeyLockOutcome::Busy) => {
            result.report.retained += 1;
            return result;
        }
        Err(_) => {
            result.report.retained += 1;
            result.report.failed += 1;
            return result;
        }
    };

    let mut retiring_links = Vec::new();
    let (dir_groups, link_groups, retiring_dirs) =
        scan_inner_variants(closure_dir, now, &mut result.report, &mut retiring_links);
    let (mut dir_candidates, link_candidates) = select_inner_variant_candidates(
        dir_groups,
        link_groups,
        variant_max_age,
        keep_variants_per_crate,
        &mut result.report,
    );
    dir_candidates.extend(retiring_dirs);

    for path in dir_candidates {
        evict_inner_variant_dir(path, dry_run, &mut result);
    }
    for path in link_candidates.into_iter().chain(retiring_links) {
        evict_inner_variant_link(path, dry_run, &mut result);
    }
    result
}

fn validate_closure_dir(root: &Path, closure_dir: &Path) -> bool {
    let Ok(root_meta) = fs::symlink_metadata(root) else {
        return false;
    };
    if !root_meta.is_dir() || is_link_or_reparse(&root_meta) {
        return false;
    }
    let Ok(meta) = fs::symlink_metadata(closure_dir) else {
        return false;
    };
    if !meta.is_dir() || is_link_or_reparse(&meta) {
        return false;
    }
    let Ok(canonical_root) = root.canonicalize() else {
        return false;
    };
    let Ok(canonical_closure) = closure_dir.canonicalize() else {
        return false;
    };
    if canonical_closure.parent() != Some(canonical_root.as_path()) {
        return false;
    }
    validate_owned_directory(root, closure_dir)
        .or_else(|_| validate_owned_directory(&canonical_root, closure_dir))
        .is_ok()
}

fn closure_has_any_variant_entry(closure_dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(closure_dir) else {
        return true;
    };
    entries.flatten().any(|entry| {
        entry.file_name().to_str().is_some_and(|name| {
            variant_crate_name(name).is_some() || name.starts_with(RETIRING_VARIANT_PREFIX)
        })
    })
}

type InnerVariantScan = (
    BTreeMap<String, Vec<InnerVariantDir>>,
    BTreeMap<String, Vec<InnerVariantLink>>,
    Vec<PathBuf>,
);

fn scan_inner_variants(
    closure_dir: &Path,
    now: SystemTime,
    report: &mut DylintLibrariesGcReport,
    retiring_links: &mut Vec<PathBuf>,
) -> InnerVariantScan {
    let Ok(entries) = fs::read_dir(closure_dir) else {
        report.retained += 1;
        report.failed += 1;
        return (BTreeMap::new(), BTreeMap::new(), Vec::new());
    };
    let mut dir_groups: BTreeMap<String, Vec<InnerVariantDir>> = BTreeMap::new();
    let mut link_groups: BTreeMap<String, Vec<InnerVariantLink>> = BTreeMap::new();
    let mut retiring_dirs: Vec<PathBuf> = Vec::new();
    for entry in entries {
        let Ok(entry) = entry else {
            report.failed += 1;
            continue;
        };
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let path = entry.path();
        if name.starts_with(RETIRING_VARIANT_PREFIX) {
            let Ok(meta) = fs::symlink_metadata(&path) else {
                report.failed += 1;
                continue;
            };
            // Interrupted before exchange: unlink the staged entry, not its target.
            if is_link_or_reparse(&meta) {
                retiring_links.push(path);
            } else if meta.is_dir() {
                retiring_dirs.push(path);
            }
            continue;
        }
        let Some(crate_name) = variant_crate_name(&name) else {
            continue;
        };
        let Ok(meta) = fs::symlink_metadata(&path) else {
            report.failed += 1;
            continue;
        };
        if is_link_or_reparse(&meta) {
            let broken = fs::metadata(&path).map_or(true, |target| !target.is_dir());
            let age = meta
                .modified()
                .ok()
                .and_then(|m| now.duration_since(m).ok())
                .unwrap_or_default();
            link_groups
                .entry(crate_name.to_string())
                .or_default()
                .push(InnerVariantLink { path, age, broken });
            continue;
        }
        if !meta.is_dir() {
            continue;
        }
        let Ok(latest) = latest_tree_mtime(&path) else {
            report.retained += 1;
            report.failed += 1;
            continue;
        };
        let age = now.duration_since(latest).unwrap_or_default();
        dir_groups
            .entry(crate_name.to_string())
            .or_default()
            .push(InnerVariantDir { path, age });
    }
    retiring_dirs.sort();
    (dir_groups, link_groups, retiring_dirs)
}

fn select_inner_variant_candidates(
    dir_groups: BTreeMap<String, Vec<InnerVariantDir>>,
    link_groups: BTreeMap<String, Vec<InnerVariantLink>>,
    variant_max_age: Duration,
    keep_variants_per_crate: usize,
    report: &mut DylintLibrariesGcReport,
) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let mut dir_candidates = Vec::new();
    for (_, mut dirs) in dir_groups {
        dirs.sort_by(|a, b| a.age.cmp(&b.age).then_with(|| a.path.cmp(&b.path)));
        let may_exceed_cap = dirs.len() > keep_variants_per_crate;
        let mut unlocked_kept = 0usize;
        for dir in dirs {
            let over_ttl = dir.age >= variant_max_age;
            if !over_ttl && unlocked_kept < keep_variants_per_crate {
                if may_exceed_cap
                    && !matches!(cargo_lock::probe(&dir.path), Ok(CargoLockProbe::Idle(_)))
                {
                    report.retained += 1;
                    continue;
                }
                unlocked_kept += 1;
                continue;
            }
            dir_candidates.push(dir.path);
        }
    }

    let mut link_candidates = Vec::new();
    for (_, links) in link_groups {
        let mut live = Vec::new();
        for link in links {
            if link.broken {
                link_candidates.push(link.path);
            } else {
                live.push(link);
            }
        }
        live.sort_by(|a, b| a.age.cmp(&b.age).then_with(|| a.path.cmp(&b.path)));
        for link in live.into_iter().skip(DEFAULT_KEEP_SYMLINKS_PER_CRATE) {
            link_candidates.push(link.path);
        }
    }
    (dir_candidates, link_candidates)
}

fn evict_inner_variant_dir(path: PathBuf, dry_run: bool, result: &mut InnerVariantPruneResult) {
    result.report.candidates += 1;
    let is_real_dir = match fs::symlink_metadata(&path) {
        Ok(meta) => meta.is_dir() && !is_link_or_reparse(&meta),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return,
        Err(_) => {
            result.report.retained += 1;
            result.report.failed += 1;
            return;
        }
    };
    if !is_real_dir {
        result.report.retained += 1;
        return;
    }
    let cargo_locks = match cargo_lock::probe(&path) {
        Ok(CargoLockProbe::Idle(guard)) => guard,
        Ok(CargoLockProbe::Active(_)) => {
            result.report.retained += 1;
            return;
        }
        Err(_) => {
            result.report.retained += 1;
            result.report.failed += 1;
            return;
        }
    };
    let bytes = directory_size(&path);
    if dry_run {
        result.removed_paths.push(path);
        result.report.removed += 1;
        result.report.bytes_reclaimed = result.report.bytes_reclaimed.saturating_add(bytes);
        return;
    }
    match crate::cache_lib::artifact_lease::remove_dir_all_with_lease(
        &path,
        &cargo_locks.deletion_proof(),
    ) {
        Ok(()) => {
            result.removed_paths.push(path);
            result.report.removed += 1;
            result.report.bytes_reclaimed = result.report.bytes_reclaimed.saturating_add(bytes);
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(_) => {
            result.report.retained += 1;
            result.report.failed += 1;
        }
    }
}

fn evict_inner_variant_link(path: PathBuf, dry_run: bool, result: &mut InnerVariantPruneResult) {
    result.report.candidates += 1;
    let is_link = match fs::symlink_metadata(&path) {
        Ok(meta) => is_link_or_reparse(&meta),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return,
        Err(_) => {
            result.report.retained += 1;
            result.report.failed += 1;
            return;
        }
    };
    if !is_link {
        result.report.retained += 1;
        return;
    }
    if dry_run {
        result.removed_paths.push(path);
        result.report.removed += 1;
        return;
    }
    match crate::platform::fs::links::remove(&path) {
        Ok(()) => {
            result.removed_paths.push(path);
            result.report.removed += 1;
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(_) => {
            result.report.retained += 1;
            result.report.failed += 1;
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
#[path = "dylint_libraries_gc_tests.rs"]
mod tests;
