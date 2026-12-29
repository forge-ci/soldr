//! Build-safe daemon retirement of old `<soldr-root>/v<X.Y.Z>` directories
//! (soldr#4746).
//!
//! Every soldr release materializes its own `<root>/v<X.Y.Z>/` directory (shims
//! and versioned runtime assets). During daemon maintenance, retired version
//! directories older than [`DEFAULT_MAX_AGE`] (3 days) are reclaimed while
//! unconditionally protecting:
//! - the currently running version (`MANAGED_SHIM_VERSION`) and any newer version,
//! - the single newest previous version (rollback slot),
//! - any version containing the running executable, a live OS process image
//!   holder, a caller-supplied live generation owner executable, a recent
//!   `last-used` running-image-ledger stamp, or a held lock file,
//! - any version directory modified within `max_age`.

use crate::cache_lib::cargo_lock;
use crate::cache_lib::path_safety::{is_link_or_reparse, validate_owned_directory};
use crate::cache_lib::target_registry::directory_size;
use crate::core::SoldrPaths;
use kernal_api::platform::fs::{try_lock_exclusive_owned, OwnedFileLock};
use std::fs::{self, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Default TTL before an eligible retired `<root>/v<X.Y.Z>` directory is
/// removed (72h / 3 days, matching the shared staleness gate).
pub const DEFAULT_MAX_AGE: Duration = crate::cache_lib::gc_policy::STALENESS_GATE;

/// Ledger file refreshed beside a running daemon/tool image (`self_relocate.rs`).
const LAST_USED_FILENAME: &str = "last-used";

/// Parsed `major.minor.patch` version for comparing `v<X.Y.Z>` directories
/// without requiring an external semver dependency in `soldr-cache`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RetiredVersionsGcReport {
    pub candidates: usize,
    pub removed: usize,
    pub retained: usize,
    pub failed: usize,
    pub bytes_reclaimed: u64,
}

/// Parse `"0.9.66"` (optionally followed by `+build`) into a [`Version`].
pub fn parse_version(raw: &str) -> Option<Version> {
    let base = raw.split_once('+').map_or(raw, |(b, _)| b);
    let mut parts = base.split('.');
    let major = parse_numeric_part(parts.next()?)?;
    let minor = parse_numeric_part(parts.next()?)?;
    let patch = parse_numeric_part(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }
    Some(Version {
        major,
        minor,
        patch,
    })
}

fn parse_numeric_part(part: &str) -> Option<u64> {
    if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    part.parse::<u64>().ok()
}

/// Parse `<root>` directory names `v<major>.<minor>.<patch>` or dev
/// `v<major>.<minor>.<patch>-<64-hex>` (matching `stale_versions.rs`).
pub fn parse_version_dir(name: &str) -> Option<Version> {
    let rest = name.strip_prefix('v')?;
    let base = match rest.rsplit_once('-') {
        Some((base, hash)) if hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()) => {
            base
        }
        _ => rest,
    };
    parse_version(base)
}

/// Sweep retired `<root>/v<X.Y.Z>` directories using [`DEFAULT_MAX_AGE`] (3 days)
/// and `MANAGED_SHIM_VERSION`.
pub fn sweep_default(
    paths: &SoldrPaths,
    now: SystemTime,
    protected_paths: &[PathBuf],
) -> RetiredVersionsGcReport {
    sweep_with_protected(
        paths,
        crate::core::MANAGED_SHIM_VERSION,
        now,
        DEFAULT_MAX_AGE,
        protected_paths,
    )
}

/// Sweep retired `<root>/v<X.Y.Z>` directories without additional caller-supplied
/// protected executable paths.
pub fn sweep(
    paths: &SoldrPaths,
    current_version: &str,
    now: SystemTime,
    max_age: Duration,
) -> RetiredVersionsGcReport {
    sweep_with_protected(paths, current_version, now, max_age, &[])
}

/// Sweep retired `<root>/v<X.Y.Z>` directories while protecting any directory
/// containing a path in `protected_paths` (e.g., live daemon generation owners).
pub fn sweep_with_protected(
    paths: &SoldrPaths,
    current_version: &str,
    now: SystemTime,
    max_age: Duration,
    protected_paths: &[PathBuf],
) -> RetiredVersionsGcReport {
    let Some(current) = parse_version(current_version) else {
        return RetiredVersionsGcReport::default();
    };
    let root_meta = match fs::symlink_metadata(&paths.root) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return RetiredVersionsGcReport::default();
        }
        Err(_) => {
            return RetiredVersionsGcReport {
                retained: 1,
                failed: 1,
                ..RetiredVersionsGcReport::default()
            };
        }
    };
    if !root_meta.is_dir()
        || is_link_or_reparse(&root_meta)
        || validate_owned_directory(&paths.root, &paths.root).is_err()
    {
        return RetiredVersionsGcReport {
            retained: 1,
            failed: 1,
            ..RetiredVersionsGcReport::default()
        };
    }

    let (mut version_dirs, mut report) = collect_version_dirs(&paths.root);
    if version_dirs.is_empty() {
        return report;
    }

    // Keep the running version (and anything newer) plus the single newest
    // previous rollback version.
    let previous = version_dirs
        .iter()
        .map(|(_, v)| *v)
        .filter(|v| *v < current)
        .max();

    // Canonicalize protected paths once (including our own running exe).
    let mut canonical_protected: Vec<PathBuf> = protected_paths
        .iter()
        .map(|p| fs::canonicalize(p).unwrap_or_else(|_| p.clone()))
        .collect();
    if let Ok(exe) = std::env::current_exe() {
        canonical_protected.push(fs::canonicalize(&exe).unwrap_or(exe));
    }

    version_dirs.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));

    for (path, version) in version_dirs {
        if version >= current || Some(version) == previous {
            continue;
        }
        evict_retired_dir(
            &paths.root,
            &path,
            now,
            max_age,
            &canonical_protected,
            &mut report,
        );
    }

    report
}

fn collect_version_dirs(root: &Path) -> (Vec<(PathBuf, Version)>, RetiredVersionsGcReport) {
    let mut report = RetiredVersionsGcReport::default();
    let Ok(entries) = fs::read_dir(root) else {
        report.retained += 1;
        report.failed += 1;
        return (Vec::new(), report);
    };
    let mut version_dirs = Vec::new();
    for entry in entries {
        let Ok(entry) = entry else {
            report.failed += 1;
            continue;
        };
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let Some(version) = parse_version_dir(&name) else {
            continue;
        };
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
        version_dirs.push((path, version));
    }
    (version_dirs, report)
}

fn evict_retired_dir(
    root: &Path,
    path: &Path,
    now: SystemTime,
    max_age: Duration,
    canonical_protected: &[PathBuf],
    report: &mut RetiredVersionsGcReport,
) {
    if validate_owned_directory(root, path).is_err() {
        report.retained += 1;
        report.failed += 1;
        return;
    }
    if is_path_protected(path, canonical_protected)
        || !crate::platform::process::inspect::holders_under(path).is_empty()
    {
        report.retained += 1;
        return;
    }
    let Ok(scan) = inspect_version_tree(path) else {
        report.retained += 1;
        report.failed += 1;
        return;
    };
    let age = now.duration_since(scan.latest_activity).unwrap_or_default();
    if age < max_age {
        return;
    }
    report.candidates += 1;
    let _locks = match try_lock_all(&scan.lock_files) {
        Ok(Some(locks)) => locks,
        Ok(None) => {
            report.retained += 1;
            return;
        }
        Err(_) => {
            report.retained += 1;
            report.failed += 1;
            return;
        }
    };
    let bytes = directory_size(path);
    match super::artifact_lease::remove_dir_all_exclusive(path) {
        Ok(()) => {
            report.removed += 1;
            report.bytes_reclaimed = report.bytes_reclaimed.saturating_add(bytes);
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(_) => {
            report.retained += 1;
            report.failed += 1;
        }
    }
}

fn is_path_protected(candidate: &Path, canonical_protected: &[PathBuf]) -> bool {
    let canonical_candidate =
        fs::canonicalize(candidate).unwrap_or_else(|_| candidate.to_path_buf());
    canonical_protected
        .iter()
        .any(|protected| protected.starts_with(&canonical_candidate))
}

struct TreeInspection {
    latest_activity: SystemTime,
    lock_files: Vec<PathBuf>,
}

/// Inspect a candidate version directory in one non-symlink-following pass:
/// collect the newest mtime (plus any `last-used` running-image-ledger
/// timestamp) and all lock files that must be non-blockingly locked before
/// removal.
fn inspect_version_tree(root: &Path) -> io::Result<TreeInspection> {
    let root_meta = fs::symlink_metadata(root)?;
    if is_link_or_reparse(&root_meta) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("linked version dir retained: {}", root.display()),
        ));
    }
    let mut latest_activity = root_meta.modified()?;
    let mut lock_files = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            let meta = fs::symlink_metadata(&path)?;
            if let Ok(mtime) = meta.modified() {
                latest_activity = latest_activity.max(mtime);
            }
            if is_link_or_reparse(&meta) {
                continue;
            }
            if meta.is_dir() {
                pending.push(path);
                continue;
            }
            if !meta.is_file() {
                continue;
            }
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                if name == LAST_USED_FILENAME {
                    if let Some(ledger_time) = read_last_used_ledger(&path) {
                        latest_activity = latest_activity.max(ledger_time);
                    }
                } else if is_lock_filename(name) {
                    lock_files.push(path);
                }
            }
        }
    }
    lock_files.sort();
    Ok(TreeInspection {
        latest_activity,
        lock_files,
    })
}

fn read_last_used_ledger(path: &Path) -> Option<SystemTime> {
    let raw = fs::read_to_string(path).ok()?;
    let secs = raw.trim().parse::<u64>().ok()?;
    Some(UNIX_EPOCH + Duration::from_secs(secs))
}

fn is_lock_filename(name: &str) -> bool {
    name == ".lock"
        || cargo_lock::is_cargo_lock_file_name(std::ffi::OsStr::new(name)).is_some()
        || name.ends_with(".lock")
}

fn try_lock_all(lock_files: &[PathBuf]) -> io::Result<Option<Vec<OwnedFileLock>>> {
    let mut guards = Vec::with_capacity(lock_files.len());
    for path in lock_files {
        let file = match OpenOptions::new().read(true).write(true).open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) if cargo_lock::lock_is_held(&error) => return Ok(None),
            Err(error) => return Err(error),
        };
        match try_lock_exclusive_owned(file) {
            Ok(guard) => guards.push(guard),
            Err(error) if cargo_lock::lock_is_held(&error) => return Ok(None),
            Err(error) => return Err(error),
        }
    }
    Ok(Some(guards))
}

#[cfg(test)]
mod tests {
    use super::*;
    use kernal_api::fs::{set_file_mtime, FileTime};

    const DAY: Duration = Duration::from_secs(24 * 60 * 60);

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

    fn make_version_dir(root: &Path, name: &str, payload: &[u8], when: SystemTime) -> PathBuf {
        let dir = root.join(name);
        fs::create_dir_all(dir.join("shims")).unwrap();
        fs::write(dir.join("shims").join("rustc"), payload).unwrap();
        age_tree(&dir, when);
        dir
    }

    #[test]
    fn parses_valid_and_rejects_non_version_dir_names() {
        assert_eq!(
            parse_version_dir("v0.9.66"),
            Some(Version {
                major: 0,
                minor: 9,
                patch: 66
            })
        );
        let dev = format!("v0.9.66-{}", "a".repeat(64));
        assert_eq!(
            parse_version_dir(&dev),
            Some(Version {
                major: 0,
                minor: 9,
                patch: 66
            })
        );
        assert_eq!(parse_version_dir("v0.9.66-beta"), None);
        assert_eq!(parse_version_dir("verdicts"), None);
        assert_eq!(parse_version_dir("bin"), None);
        assert_eq!(parse_version_dir("cache"), None);
        assert_eq!(parse_version_dir("v0.9"), None);
    }

    #[test]
    fn keeps_current_previous_recent_and_non_version_dirs_while_evicting_stale_retired() {
        let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let paths = SoldrPaths::with_root(tmp.path().join("owned"));
        let now = SystemTime::UNIX_EPOCH + 100 * DAY;

        let old_stale = make_version_dir(&paths.root, "v0.9.60", &[b'0'; 1024], now - 5 * DAY);
        let old_recent = make_version_dir(&paths.root, "v0.9.62", &[b'2'; 512], now - 1 * DAY);
        let previous = make_version_dir(&paths.root, "v0.9.65", &[b'5'; 512], now - 20 * DAY);
        let current = make_version_dir(&paths.root, "v0.9.66", &[b'6'; 512], now - 20 * DAY);
        let newer = make_version_dir(&paths.root, "v0.9.67", &[b'7'; 512], now - 20 * DAY);

        // Non-version dirs must never be touched even if very old.
        for name in ["verdicts", "bin", "cache"] {
            let dir = paths.root.join(name);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("sentinel"), b"keep").unwrap();
            age_tree(&dir, now - 90 * DAY);
        }

        let report = sweep(&paths, "0.9.66", now, DEFAULT_MAX_AGE);
        assert_eq!(report.removed, 1, "{report:?}");
        assert_eq!(report.failed, 0, "{report:?}");
        assert!(report.bytes_reclaimed >= 1024, "{report:?}");
        assert!(!old_stale.exists(), "stale >3d retired version evicted");
        assert!(old_recent.is_dir(), "recent <3d retired version kept");
        assert!(previous.is_dir(), "single newest previous version kept");
        assert!(current.is_dir(), "current version kept");
        assert!(newer.is_dir(), "newer version kept");
        for name in ["verdicts", "bin", "cache"] {
            assert!(
                paths.root.join(name).join("sentinel").is_file(),
                "{name} must be untouched"
            );
        }
    }

    #[test]
    fn held_lock_recent_ledger_and_protected_exe_all_prevent_eviction() {
        let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let paths = SoldrPaths::with_root(tmp.path().join("owned"));
        let now = SystemTime::UNIX_EPOCH + 100 * DAY;

        // Current & previous anchors.
        make_version_dir(&paths.root, "v0.9.65", b"prev", now - 10 * DAY);
        make_version_dir(&paths.root, "v0.9.66", b"curr", now - 10 * DAY);

        // 1. Stale version with a held lock file inside it.
        let locked_dir = make_version_dir(&paths.root, "v0.9.50", b"locked", now - 10 * DAY);
        let lock_path = locked_dir.join(".lock");
        fs::write(&lock_path, b"").unwrap();
        age_tree(&locked_dir, now - 10 * DAY);
        let lock_file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap();
        let _guard = try_lock_exclusive_owned(lock_file).unwrap();

        // 2. Stale version with a fresh `last-used` running-image-ledger entry.
        let ledger_dir = make_version_dir(&paths.root, "v0.9.51", b"ledger", now - 10 * DAY);
        let recent_secs = (now - DAY).duration_since(UNIX_EPOCH).unwrap().as_secs();
        fs::write(ledger_dir.join(LAST_USED_FILENAME), recent_secs.to_string()).unwrap();
        age_tree(&ledger_dir, now - 10 * DAY);

        // 3. Stale version containing a live generation owner executable.
        let owner_dir = make_version_dir(&paths.root, "v0.9.52", b"owner", now - 10 * DAY);
        let owner_exe = owner_dir.join("shims").join("rustc");

        // 4. Stale version with an unlocked lock file & stale ledger -> evicted.
        let evict_dir = make_version_dir(&paths.root, "v0.9.53", &[b'e'; 2048], now - 10 * DAY);
        let stale_secs = (now - 10 * DAY)
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        fs::write(evict_dir.join(LAST_USED_FILENAME), stale_secs.to_string()).unwrap();
        fs::write(evict_dir.join(".lock"), b"").unwrap();
        age_tree(&evict_dir, now - 10 * DAY);

        let report = sweep_with_protected(&paths, "0.9.66", now, DEFAULT_MAX_AGE, &[owner_exe]);
        assert_eq!(report.removed, 1, "{report:?}");
        assert_eq!(report.failed, 0, "{report:?}");
        assert!(report.bytes_reclaimed >= 2048, "{report:?}");
        assert!(locked_dir.is_dir(), "locked retired version must survive");
        assert!(
            ledger_dir.is_dir(),
            "recent last-used ledger must protect retired version"
        );
        assert!(
            owner_dir.is_dir(),
            "live generation owner exe must protect retired version"
        );
        assert!(
            !evict_dir.exists(),
            "unlocked stale retired version evicted"
        );
    }
}
