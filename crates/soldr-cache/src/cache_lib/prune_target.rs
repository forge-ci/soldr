//! Cargo `target/` artifact pruner: keep only the newest build per
//! `(parent_dir, prefix)` bucket inside `target/<profile>/{deps,
//! .fingerprint, incremental, build}/`.
//!
//! Implements the first slice of issue #316 — a manual subcommand,
//! `soldr cache prune-target <path>`. Auto pre/post-compile pruning via
//! `RUSTC_WRAPPER` hooks is deferred.
//!
//! ## Algorithm
//!
//! 1. Walk top-level entries in `target/<profile>/{deps, .fingerprint,
//!    incremental, build}/`.
//! 2. For each entry, look for a trailing `-[A-Za-z0-9]{13,}` suffix.
//!    Entries that don't match are left untouched.
//! 3. Strip the suffix to recover the prefix.
//! 4. Bucket by `(parent_dir, prefix)`. The same prefix appearing in
//!    `deps/`, `.fingerprint/`, `incremental/`, and `build/` is handled
//!    in independent buckets, because cargo tolerates orphans in any
//!    one of these.
//! 5. Within each bucket: sort by mtime descending, keep `[0]`, mark the
//!    rest for deletion.
//! 6. If `target/.cargo-lock` or any `target/<profile>/.cargo-lock` is
//!    present, refuse to run — that signals an active build.

use super::path_safety::is_link_or_reparse;
use super::target_lease::TargetGcLease;
use super::target_registry::RegistryError;
use std::{
    collections::HashMap,
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

/// What this entry will be done to during this run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PruneAction {
    Keep,
    Delete,
}

/// One artifact entry discovered by the scan.
#[derive(Debug, Clone)]
pub struct PruneTargetEntry {
    /// Absolute path to the matched entry (file or directory).
    pub path: PathBuf,
    /// Recovered prefix (everything before the trailing `-<hash>`).
    pub prefix: String,
    /// The 13+char alphanumeric suffix.
    pub hash: String,
    /// Recursive on-disk size of the entry. Directories are summed.
    pub size_bytes: u64,
    /// Last-modified time in unix seconds. Falls back to 0 when
    /// metadata is unavailable.
    pub mtime_unix: i64,
    /// What this entry will be done to during this run.
    pub action: PruneAction,
}

/// Provenance of the recency timestamp used to rank a hash family.
/// Recorded on each [`PruneTargetReport`] so consumers can tell when
/// the keep decision used cargo's authoritative
/// `.fingerprint/<prefix>-<hash>/invoked.timestamp` vs. a fallback to
/// the entry's own mtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecencySource {
    /// Recency came from `.fingerprint/<prefix>-<hash>/invoked.timestamp`,
    /// cargo's authoritative per-artifact "last invoked" record.
    FingerprintInvokedTimestamp,
    /// Recency came from the entry's own filesystem mtime — used when
    /// the matching `invoked.timestamp` file is missing or unreadable.
    EntryMtime,
}

impl RecencySource {
    pub fn as_str(self) -> &'static str {
        match self {
            RecencySource::FingerprintInvokedTimestamp => "fingerprint_invoked_timestamp",
            RecencySource::EntryMtime => "entry_mtime",
        }
    }
}

/// Options that drive [`prune_target`].
#[derive(Debug, Clone)]
pub struct PruneTargetOptions {
    /// Path to the cargo `target/` directory to scan.
    pub target_dir: PathBuf,
    /// When `true`, no entries are deleted. The returned report still
    /// describes the plan.
    pub dry_run: bool,
    /// When `true`, switch from the per-`(parent_dir, prefix)` bucket
    /// strategy (issue #336 — drop orphan siblings inside each subdir)
    /// to the aggressive per-`prefix` strategy (issue #316 — keep only
    /// the **newest hash family** per logical artifact name, deleting
    /// every other hash's files across `deps/`, `.fingerprint/`,
    /// `incremental/`, and `build/`).
    ///
    /// The aggressive mode is what shrinks a heavily-rebuilt target/
    /// from 16+ GB to ~2 GB on real workloads (issue #316). It is
    /// destructive but bounded: the winning hash is the one with the
    /// freshest mtime, and the active-`.cargo-lock` guard still
    /// applies.
    pub keep_latest: bool,
}

impl PruneTargetOptions {
    pub fn new(target_dir: PathBuf) -> Self {
        Self {
            target_dir,
            dry_run: true,
            keep_latest: false,
        }
    }
}

/// Aggregated scan + delete result.
#[derive(Debug, Clone, Default)]
pub struct PruneTargetReport {
    /// Number of hash-suffixed entries the scan considered.
    pub scanned: usize,
    /// Number of entries kept (newest of each bucket).
    pub kept: usize,
    /// Number of entries deleted (or that would be deleted in a
    /// dry-run).
    pub deleted: usize,
    /// Bytes reclaimed by the actual or planned deletions.
    pub reclaimed_bytes: u64,
    /// Every classified entry, in the order they were scanned.
    pub entries: Vec<PruneTargetEntry>,
    /// How many of the keep decisions used cargo's authoritative
    /// `.fingerprint/<prefix>-<hash>/invoked.timestamp` mtime (the
    /// same signal cargo's own `-Zgc` consults). The remainder fell
    /// back to the entry's own filesystem mtime.
    pub keep_decisions_from_fingerprint: usize,
    pub keep_decisions_from_mtime: usize,
    /// True when the pass stopped early because a cooperative abort callback
    /// triggered (e.g. a build acquired the target, the pass time budget
    /// expired, or daemon shutdown was requested).
    pub aborted: bool,
}

/// Scan a cargo `target/` directory and prune stale per-prefix
/// artifacts, keeping only the newest build of each bucket.
///
/// Idempotent: a second run on the same directory is a no-op (every
/// remaining bucket has a single entry, so nothing is deletable).
pub fn prune_target(opts: &PruneTargetOptions) -> Result<PruneTargetReport, RegistryError> {
    prune_target_until(opts, &|| false)
}

/// Like [`prune_target`], but checks `should_stop` cooperatively between scan
/// directories and entry deletions so background passes can honor time budgets
/// or daemon shutdown cleanly.
pub fn prune_target_until(
    opts: &PruneTargetOptions,
    should_stop: &dyn Fn() -> bool,
) -> Result<PruneTargetReport, RegistryError> {
    validate_target_dir(&opts.target_dir)?;
    let cargo_locks = match super::cargo_lock::probe(&opts.target_dir).map_err(RegistryError::Io)? {
        super::cargo_lock::CargoLockProbe::Idle(guard) => guard,
        super::cargo_lock::CargoLockProbe::Active(lock) => {
            return Err(RegistryError::Io(std::io::Error::other(format!(
                "active cargo lock at {}; refusing to prune",
                lock.display()
            ))));
        }
    };
    prune_target_locked_inner(opts, &cargo_locks.deletion_proof(), should_stop)
}

/// Like [`prune_target_until`], for callers that already hold a
/// [`TargetGcLease`] (which owns both the per-target lock and Cargo's
/// `.cargo-lock` guards). Aborts cleanly between entries if `should_stop` fires
/// or if a build begins waiting on `lease`.
pub fn prune_target_with_lease(
    opts: &PruneTargetOptions,
    lease: &TargetGcLease,
    should_stop: &dyn Fn() -> bool,
) -> Result<PruneTargetReport, RegistryError> {
    validate_target_dir(&opts.target_dir)?;
    prune_target_locked_inner(opts, &lease.deletion_proof(), &|| {
        should_stop() || lease.build_is_waiting()
    })
}

/// Like [`prune_target_until`], for callers that already hold Cargo's
/// per-target [`.cargo-lock` guard](super::cargo_lock::CargoLockGuard)
/// (such as disk-pressure reclamation in `gc/pressure.rs`, which must not
/// re-probe its own exclusive lock).
pub fn prune_target_with_cargo_lock(
    opts: &PruneTargetOptions,
    cargo_lock: &super::cargo_lock::CargoLockGuard,
    should_stop: &dyn Fn() -> bool,
) -> Result<PruneTargetReport, RegistryError> {
    validate_target_dir(&opts.target_dir)?;
    prune_target_locked_inner(opts, &cargo_lock.deletion_proof(), should_stop)
}

fn validate_target_dir(target_dir: &Path) -> Result<(), RegistryError> {
    let metadata = fs::symlink_metadata(target_dir).map_err(RegistryError::Io)?;
    if !metadata.is_dir() || is_link_or_reparse(&metadata) {
        return Err(RegistryError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "prune-target requires a real directory: {}",
                target_dir.display()
            ),
        )));
    }
    Ok(())
}

#[expect(clippy::too_many_lines, reason = "baseline, zackees/ci.yml#229")]
fn prune_target_locked_inner(
    opts: &PruneTargetOptions,
    proof: &super::artifact_lease::DeletionLeaseProof<'_>,
    should_stop: &dyn Fn() -> bool,
) -> Result<PruneTargetReport, RegistryError> {
    let target_dir = &opts.target_dir;
    if should_stop() {
        return Ok(PruneTargetReport {
            aborted: true,
            ..PruneTargetReport::default()
        });
    }

    let scan_dirs = collect_scan_dirs(target_dir);
    let mut entries: Vec<PruneTargetEntry> = Vec::new();

    for parent in &scan_dirs {
        if should_stop() {
            return Ok(PruneTargetReport {
                scanned: entries.len(),
                aborted: true,
                ..PruneTargetReport::default()
            });
        }
        let is_incremental = parent.file_name() == Some(OsStr::new(INCREMENTAL_SUBDIR));
        let read_dir = match fs::read_dir(parent) {
            Ok(it) => it,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(RegistryError::Io(err)),
        };
        for dirent in read_dir {
            let dirent = match dirent {
                Ok(d) => d,
                Err(err) => return Err(RegistryError::Io(err)),
            };
            let path = dirent.path();
            let name = match path.file_name().and_then(|n| n.to_str()) {
                Some(n) => n.to_string(),
                None => continue,
            };
            if crate::cache_lib::cargo_lock::is_cargo_lock_file_name(OsStr::new(&name)).is_some() {
                // Defensive: collect_scan_dirs already filters by parent,
                // but skip explicitly so we never even consider the lock.
                continue;
            }
            let Some((prefix, hash)) = split_hash_suffix(&name) else {
                continue;
            };
            let file_metadata = match fs::symlink_metadata(&path) {
                Ok(m) => m,
                Err(_) => continue,
            };
            if is_link_or_reparse(&file_metadata) {
                // Never traverse or delete symlinks / directory junctions.
                continue;
            }
            let size_bytes = entry_size_bytes(&path, &file_metadata);
            let mut mtime_unix = entry_mtime_unix(&file_metadata);
            if is_incremental && file_metadata.is_dir() {
                mtime_unix = mtime_unix.max(freshest_child_mtime_unix(&path));
            }
            let entry = PruneTargetEntry {
                path,
                prefix: prefix.to_string(),
                hash: hash.to_string(),
                size_bytes,
                mtime_unix,
                action: PruneAction::Keep,
            };
            entries.push(entry);
        }
    }

    let mut fingerprint_decisions = 0usize;
    let mut mtime_decisions = 0usize;

    if opts.keep_latest {
        classify_per_prefix(
            &mut entries,
            target_dir,
            &mut fingerprint_decisions,
            &mut mtime_decisions,
        );
    } else {
        classify_per_parent_prefix(
            &mut entries,
            target_dir,
            &mut fingerprint_decisions,
            &mut mtime_decisions,
        );
    }

    let mut report = PruneTargetReport {
        scanned: entries.len(),
        keep_decisions_from_fingerprint: fingerprint_decisions,
        keep_decisions_from_mtime: mtime_decisions,
        ..PruneTargetReport::default()
    };

    if opts.dry_run {
        for entry in &entries {
            match entry.action {
                PruneAction::Keep => report.kept += 1,
                PruneAction::Delete => {
                    report.deleted += 1;
                    report.reclaimed_bytes =
                        report.reclaimed_bytes.saturating_add(entry.size_bytes);
                }
            }
        }
    } else {
        for entry in &mut entries {
            if entry.action != PruneAction::Delete {
                report.kept += 1;
                continue;
            }
            if should_stop() {
                report.aborted = true;
                entry.action = PruneAction::Keep;
                report.kept += 1;
                continue;
            }
            delete_entry(&entry.path, proof).map_err(RegistryError::Io)?;
            report.deleted += 1;
            report.reclaimed_bytes = report.reclaimed_bytes.saturating_add(entry.size_bytes);
        }
    }
    report.entries = entries;
    Ok(report)
}

/// Classic per-`(parent_dir, prefix)` bucketing (issue #336). Each
/// subdirectory's set of hash-siblings is pruned independently, so
/// the same prefix in `deps/`, `.fingerprint/`, etc. keeps its own
/// newest entry. Conservative: cargo tolerates orphans across the
/// four subdirs as long as the live entry inside each is current.
fn classify_per_parent_prefix(
    entries: &mut [PruneTargetEntry],
    target_dir: &Path,
    fingerprint_decisions: &mut usize,
    mtime_decisions: &mut usize,
) {
    let mut buckets: HashMap<(PathBuf, String), Vec<usize>> = HashMap::new();
    for (idx, entry) in entries.iter().enumerate() {
        let parent = entry
            .path
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_default();
        buckets
            .entry((parent, entry.prefix.clone()))
            .or_default()
            .push(idx);
    }
    for indices in buckets.values_mut() {
        rank_indices(
            entries,
            indices,
            target_dir,
            fingerprint_decisions,
            mtime_decisions,
        );
        let mut iter = indices.iter().copied();
        if let Some(keep) = iter.next() {
            entries[keep].action = PruneAction::Keep;
        }
        for idx in iter {
            entries[idx].action = PruneAction::Delete;
        }
    }
}

/// Profile root owning `entry` (e.g. `target/debug`,
/// `target/x86_64-pc-windows-msvc/debug`,
/// `target/dylint/target/nightly/release`, or `target/cook-123/debug`).
fn profile_root_for_entry(entry: &PruneTargetEntry) -> PathBuf {
    entry
        .path
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or_default()
}

/// Aggressive per-`(profile_root, prefix)` bucketing (issue #316 / #3809 —
/// `--keep-latest`).
///
/// Within each profile root, all entries sharing a prefix across `deps/`,
/// `.fingerprint/`, and `build/` form a single bucket so the newest **hash
/// family** wins across those three subdirs. `incremental/` entries are
/// bucketed separately per `(profile_root, prefix)` because Cargo names
/// `incremental/<crate>-<base36>` with a base36 hash while `deps/`,
/// `.fingerprint/`, and `build/` use a 16-char hex hash — keeping them in
/// separate buckets ensures the newest incremental session per crate always
/// survives.
///
/// Bucketing per `profile_root` ensures host profiles (`target/debug`,
/// `target/release`), cross-target triple dirs (`target/<triple>/<profile>`),
/// and nested roots (`target/dylint/target/...`, `target/cook-*`) never
/// clobber one another.
fn classify_per_prefix(
    entries: &mut [PruneTargetEntry],
    target_dir: &Path,
    fingerprint_decisions: &mut usize,
    mtime_decisions: &mut usize,
) {
    let mut buckets: HashMap<(PathBuf, bool, String), Vec<usize>> = HashMap::new();
    for (idx, entry) in entries.iter().enumerate() {
        let profile_root = profile_root_for_entry(entry);
        let is_incremental =
            entry.path.parent().and_then(Path::file_name) == Some(OsStr::new(INCREMENTAL_SUBDIR));
        buckets
            .entry((profile_root, is_incremental, entry.prefix.clone()))
            .or_default()
            .push(idx);
    }
    for indices in buckets.values_mut() {
        rank_indices(
            entries,
            indices,
            target_dir,
            fingerprint_decisions,
            mtime_decisions,
        );
        let winning_hash = match indices.first() {
            Some(&idx) => entries[idx].hash.clone(),
            None => continue,
        };
        for &idx in indices.iter() {
            if entries[idx].hash == winning_hash {
                entries[idx].action = PruneAction::Keep;
            } else {
                entries[idx].action = PruneAction::Delete;
            }
        }
    }
}

/// Sort `indices` (offsets into `entries`) descending by the
/// authoritative recency timestamp, falling back to the entry's own
/// mtime. Within an equal timestamp the lexicographically larger hash
/// wins, so the ordering is deterministic across filesystems with
/// coarse mtime resolution.
///
/// Increments the appropriate counter for each NEWEST-entry decision
/// based on which timestamp source supplied its rank.
fn rank_indices(
    entries: &[PruneTargetEntry],
    indices: &mut Vec<usize>,
    target_dir: &Path,
    fingerprint_decisions: &mut usize,
    mtime_decisions: &mut usize,
) {
    let ranked: Vec<(usize, i64, RecencySource)> = indices
        .iter()
        .map(|&idx| {
            let entry = &entries[idx];
            let (ts, source) = entry_recency(entry, target_dir);
            (idx, ts, source)
        })
        .collect();
    let mut sorted = ranked;
    sorted.sort_by(|a, b| {
        b.1.cmp(&a.1)
            .then_with(|| entries[b.0].hash.cmp(&entries[a.0].hash))
    });
    if let Some(&(_, _, source)) = sorted.first() {
        match source {
            RecencySource::FingerprintInvokedTimestamp => *fingerprint_decisions += 1,
            RecencySource::EntryMtime => *mtime_decisions += 1,
        }
    }
    *indices = sorted.into_iter().map(|(idx, _, _)| idx).collect();
}

/// Resolve the recency timestamp for one entry. Prefers cargo's
/// authoritative `<profile_root>/.fingerprint/<crate>-<hash>/invoked.timestamp`
/// mtime inside the entry's own profile root (so triple dirs and nested
/// `dylint`/`cook-*` roots consult their own fingerprints), falling back to
/// the entry's own mtime when the fingerprint file is missing or unreadable.
///
/// Cargo names `.fingerprint/` dirs after the unadorned crate name
/// (e.g. `foo-<hash>`), but the corresponding `deps/` entries carry
/// a `lib` prefix for `rlib`/`dylib` targets (e.g.
/// `libfoo-<hash>.rlib`). We look up `<prefix>-<hash>` first; if
/// `<prefix>` starts with `lib` and that misses, we retry against
/// `<prefix without lib>-<hash>`.
pub(crate) fn entry_recency(entry: &PruneTargetEntry, _target_dir: &Path) -> (i64, RecencySource) {
    let lib_stripped = entry.prefix.strip_prefix("lib");
    let candidates: &[&str] = match lib_stripped {
        Some(stripped) => &[entry.prefix.as_str(), stripped],
        None => &[entry.prefix.as_str()],
    };
    let profile_root = profile_root_for_entry(entry);
    if !profile_root.as_os_str().is_empty() {
        let fp_dir = profile_root.join(".fingerprint");
        for candidate_prefix in candidates {
            let stem = format!("{candidate_prefix}-{}", entry.hash);
            let invoked = fp_dir.join(&stem).join("invoked.timestamp");
            if let Ok(meta) = fs::symlink_metadata(&invoked) {
                if !is_link_or_reparse(&meta) {
                    let ts = entry_mtime_unix(&meta);
                    return (ts, RecencySource::FingerprintInvokedTimestamp);
                }
            }
        }
    }
    (entry.mtime_unix, RecencySource::EntryMtime)
}

/// Standard cargo-managed subdirectories of `target/<profile>/` where
/// hash-suffixed names live. We also scan the `target/<profile>/build/`
/// directory because per-build-script output directories carry the
/// same suffix layout.
const SUBDIRS_WITH_HASH_SUFFIXES: &[&str] = &["deps", ".fingerprint", "incremental", "build"];

/// Files cargo writes that the wrapper must NEVER strip from an
/// archived `target/` snapshot. Removing any of these on the load side
/// invalidates the entire snapshot in cargo's eyes — dropping
/// `.rustc_info.json` forces a full rebuild because cargo re-probes the
/// toolchain on the next invocation.
///
/// Patterns are documentary only; the trim path enumerates them
/// explicitly rather than glob-matching. Keep this list and the
/// trim-target implementation in sync.
pub const MUST_KEEP_BIT_EXACT: &[&str] = &[
    "CACHEDIR.TAG",
    ".rustc_info.json",
    ".fingerprint/*/dep-*",
    ".fingerprint/*/output-*",
    ".fingerprint/*/invoked.timestamp",
];

/// Files that must NEVER appear inside an archived `target/` snapshot.
/// `.cargo-lock` is a transient flock sentinel — replaying it on the
/// load side would falsely signal an in-flight build to cargo. The
/// pre-archive trim path explicitly skips these names; the existing
/// [`find_active_cargo_lock`] also refuses to prune while one is
/// present locally.
pub const NEVER_ARCHIVE: &[&str] = &crate::cache_lib::cargo_lock::CargoLockKind::ALL_FILE_NAMES;

/// Profile-relative subdirectory whose contents are rustc's incremental
/// compilation database. Excluded from CI-profile archives because
/// rustc resets the incremental session on every fresh runner and
/// the per-process cache contributes ~0% hit rate against the next
/// CI job's invocation.
pub const INCREMENTAL_SUBDIR: &str = "incremental";

fn is_real_dir(path: &Path) -> bool {
    match fs::symlink_metadata(path) {
        Ok(meta) => meta.is_dir() && !is_link_or_reparse(&meta),
        Err(_) => false,
    }
}

fn has_profile_subdirs(dir: &Path) -> bool {
    SUBDIRS_WITH_HASH_SUFFIXES
        .iter()
        .any(|sub| is_real_dir(&dir.join(sub)))
}

/// Discover profile roots directly under `root` (`<root>/<profile>`) and one
/// triple level deeper (`<root>/<triple>/<profile>`), without following any
/// symlinks or directory junctions.
fn collect_profiles_in_target_root(root: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.starts_with('.') || !is_real_dir(&path) {
            continue;
        }
        if has_profile_subdirs(&path) {
            out.push(path);
            continue;
        }
        let Ok(sub_entries) = fs::read_dir(&path) else {
            continue;
        };
        for sub_entry in sub_entries.flatten() {
            let sub_path = sub_entry.path();
            let Some(sub_name) = sub_path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if sub_name.starts_with('.') || !is_real_dir(&sub_path) {
                continue;
            }
            if has_profile_subdirs(&sub_path) {
                out.push(sub_path);
            }
        }
    }
}

/// Discover all Cargo profile roots inside `target_dir` without following
/// symlinks or Windows directory junctions (soldr#3809):
/// - host profiles: `target/<profile>`
/// - cross-target triple profiles: `target/<triple>/<profile>`
/// - soldr nested roots: `target/dylint/target/<toolchain>/<profile>` (and
///   `<triple>/<profile>`), `target/cook-*/<profile>` (and `<triple>/<profile>`).
///
/// Explicitly ignores `target/dylint/libraries` (which links into
/// `~/.soldr/dylint/libraries`) and any symlinked/junctioned directories.
pub fn collect_profile_roots(target_dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(target_dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.starts_with('.') || !is_real_dir(&path) {
            continue;
        }
        if name == "dylint" {
            let dylint_target = path.join("target");
            if is_real_dir(&dylint_target) {
                if let Ok(toolchains) = fs::read_dir(&dylint_target) {
                    for tc in toolchains.flatten() {
                        let tc_path = tc.path();
                        let Some(tc_name) = tc_path.file_name().and_then(|n| n.to_str()) else {
                            continue;
                        };
                        if tc_name.starts_with('.') || !is_real_dir(&tc_path) {
                            continue;
                        }
                        collect_profiles_in_target_root(&tc_path, &mut out);
                    }
                }
            }
            continue;
        }
        if name.starts_with("cook-") {
            if has_profile_subdirs(&path) {
                out.push(path);
            } else {
                collect_profiles_in_target_root(&path, &mut out);
            }
            continue;
        }
        if has_profile_subdirs(&path) {
            out.push(path);
            continue;
        }
        // Potential `<triple>` dir containing `<triple>/<profile>`.
        let Ok(sub_entries) = fs::read_dir(&path) else {
            continue;
        };
        for sub_entry in sub_entries.flatten() {
            let sub_path = sub_entry.path();
            let Some(sub_name) = sub_path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if sub_name.starts_with('.') || !is_real_dir(&sub_path) {
                continue;
            }
            if has_profile_subdirs(&sub_path) {
                out.push(sub_path);
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

fn collect_scan_dirs(target_dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for profile_path in collect_profile_roots(target_dir) {
        for sub in SUBDIRS_WITH_HASH_SUFFIXES {
            let candidate = profile_path.join(sub);
            if is_real_dir(&candidate) {
                out.push(candidate);
            }
        }
    }
    out
}

/// Recognize cargo's `<prefix>-<hash>` naming. The hash is 13+ chars
/// long, ASCII-alphanumeric, and is the suffix after the **last** `-`
/// in the name. Returns `(prefix, hash)` when matched, or `None`.
///
/// File extensions (e.g. `.rlib`, `.d`, `-<hash>.json`) are stripped
/// before matching so `libfoo-abc1234567890.rlib` collapses into
/// prefix `libfoo` with hash `abc1234567890`. The leading `lib` prefix
/// itself is *not* stripped — `libfoo` and `foo` live in different
/// buckets because cargo names them that way on disk.
pub fn split_hash_suffix(name: &str) -> Option<(&str, &str)> {
    let base = match name.rfind('.') {
        Some(dot) if dot > 0 => &name[..dot],
        _ => name,
    };
    let dash = base.rfind('-')?;
    if dash == 0 {
        return None;
    }
    let prefix = &base[..dash];
    let hash = &base[dash + 1..];
    if hash.len() < 13 {
        return None;
    }
    if !hash.chars().all(|c| c.is_ascii_alphanumeric()) {
        return None;
    }
    Some((prefix, hash))
}

fn entry_size_bytes(path: &Path, metadata: &fs::Metadata) -> u64 {
    if metadata.is_file() {
        return metadata.len();
    }
    if metadata.is_dir() {
        return directory_size(path);
    }
    0
}

fn directory_size(path: &Path) -> u64 {
    let mut total: u64 = 0;
    let mut stack: Vec<PathBuf> = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let read_dir = match fs::read_dir(&dir) {
            Ok(it) => it,
            Err(_) => continue,
        };
        for entry in read_dir.flatten() {
            let entry_path = entry.path();
            let Ok(metadata) = fs::symlink_metadata(&entry_path) else {
                continue;
            };
            if is_link_or_reparse(&metadata) {
                continue;
            }
            if metadata.is_dir() {
                stack.push(entry_path);
            } else if metadata.is_file() {
                total = total.saturating_add(metadata.len());
            }
        }
    }
    total
}

/// Freshest mtime across direct non-symlink children (and one level of files
/// inside session subdirs) of an `incremental/<crate>-<hash>/` directory, so
/// rustc session updates inside `s-*` directories accurately rank recency even
/// when the parent directory mtime itself did not advance.
fn freshest_child_mtime_unix(dir: &Path) -> i64 {
    let mut newest: i64 = 0;
    let Ok(entries) = fs::read_dir(dir) else {
        return newest;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if is_link_or_reparse(&meta) {
            continue;
        }
        newest = newest.max(entry_mtime_unix(&meta));
        if meta.is_dir() {
            if let Ok(inner) = fs::read_dir(&path) {
                for sub in inner.flatten() {
                    if let Ok(sub_meta) = fs::symlink_metadata(sub.path()) {
                        if !is_link_or_reparse(&sub_meta) {
                            newest = newest.max(entry_mtime_unix(&sub_meta));
                        }
                    }
                }
            }
        }
    }
    newest
}

fn entry_mtime_unix(metadata: &fs::Metadata) -> i64 {
    let modified = match metadata.modified() {
        Ok(t) => t,
        Err(_) => return 0,
    };
    match modified.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_secs() as i64,
        Err(_) => 0,
    }
}

fn delete_entry(
    path: &Path,
    proof: &super::artifact_lease::DeletionLeaseProof<'_>,
) -> Result<(), std::io::Error> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    if is_link_or_reparse(&metadata) {
        return Ok(());
    }
    if metadata.is_dir() {
        super::artifact_lease::remove_dir_all_with_lease(path, proof)
    } else {
        fs::remove_file(path)
    }
}

#[cfg(test)]
#[path = "prune_target_tests.rs"]
mod tests;
