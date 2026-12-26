//! Garbage collection for `<soldr-root>/verdicts/` (soldr#4703).
//!
//! `verdicts/` stores `records/<key>.json`, `spool/<key>.json`, and
//! `seen.jsonl`. Without maintenance GC, `records/` and `spool/` can grow to
//! hundreds of megabytes on busy workstations/CI hosts.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::core::SoldrPaths;

/// Maximum retained size of `seen.jsonl` (matches `verdict::store::MAX_SEEN_BYTES`).
const MAX_SEEN_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VerdictGcReport {
    pub removed: u64,
    pub bytes_reclaimed: u64,
    pub failed: u64,
}

#[derive(Debug)]
struct VerdictEntry {
    path: PathBuf,
    mtime: SystemTime,
    bytes: u64,
}

fn collect_entries(dir: &Path) -> Vec<VerdictEntry> {
    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut entries = Vec::new();
    for entry in read_dir.flatten() {
        let path = entry.path();
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        entries.push(VerdictEntry {
            path,
            mtime,
            bytes: meta.len(),
        });
    }
    // Newest first so keep_newest preserves the freshest verdicts.
    entries.sort_by_key(|entry| std::cmp::Reverse(entry.mtime));
    entries
}

fn sweep_subdir(
    dir: &Path,
    now: SystemTime,
    max_age: Duration,
    size_cap: Option<u64>,
    keep_newest: usize,
    should_stop: &dyn Fn() -> bool,
    report: &mut VerdictGcReport,
) {
    if should_stop() {
        return;
    }
    let entries = collect_entries(dir);
    let mut kept_bytes: u64 = 0;
    for (idx, entry) in entries.into_iter().enumerate() {
        if should_stop() {
            return;
        }
        let too_old = now
            .duration_since(entry.mtime)
            .is_ok_and(|age| age >= max_age);
        let over_count = idx >= keep_newest;
        let over_size = size_cap.is_some_and(|cap| kept_bytes.saturating_add(entry.bytes) > cap);
        if too_old || over_count || over_size {
            match std::fs::remove_file(&entry.path) {
                Ok(()) => {
                    report.removed = report.removed.saturating_add(1);
                    report.bytes_reclaimed = report.bytes_reclaimed.saturating_add(entry.bytes);
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => {
                    report.failed = report.failed.saturating_add(1);
                }
            }
        } else {
            kept_bytes = kept_bytes.saturating_add(entry.bytes);
        }
    }
}

/// Sweep `<paths.root>/verdicts/` (`records/`, `spool/`, and oversized `seen.jsonl`).
pub fn sweep(
    paths: &SoldrPaths,
    now: SystemTime,
    max_age: Duration,
    size_cap: Option<u64>,
    keep_newest: u32,
) -> VerdictGcReport {
    sweep_yielding(paths, now, max_age, size_cap, keep_newest, &|| false)
}

/// Sweep `<paths.root>/verdicts/`, stopping cooperatively between entries when
/// `should_stop` returns `true` (soldr#5398).
pub fn sweep_yielding(
    paths: &SoldrPaths,
    now: SystemTime,
    max_age: Duration,
    size_cap: Option<u64>,
    keep_newest: u32,
    should_stop: &dyn Fn() -> bool,
) -> VerdictGcReport {
    let mut report = VerdictGcReport::default();
    if should_stop() {
        return report;
    }
    let root = paths.root.join("verdicts");
    if !root.is_dir() {
        return report;
    }
    let keep = keep_newest as usize;
    sweep_subdir(
        &root.join("records"),
        now,
        max_age,
        size_cap,
        keep,
        should_stop,
        &mut report,
    );
    sweep_subdir(
        &root.join("spool"),
        now,
        max_age,
        size_cap,
        keep,
        should_stop,
        &mut report,
    );
    if should_stop() {
        return report;
    }
    let seen = root.join("seen.jsonl");
    if let Ok(meta) = std::fs::metadata(&seen) {
        if meta.len() > MAX_SEEN_BYTES {
            match std::fs::remove_file(&seen) {
                Ok(()) => {
                    report.removed = report.removed.saturating_add(1);
                    report.bytes_reclaimed = report.bytes_reclaimed.saturating_add(meta.len());
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => report.failed = report.failed.saturating_add(1),
            }
        }
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sweep_enforces_keep_newest_and_size_cap_on_records_and_spool() {
        let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let paths = SoldrPaths::with_root(dir.path().to_path_buf());
        let records = paths.root.join("verdicts").join("records");
        let spool = paths.root.join("verdicts").join("spool");
        std::fs::create_dir_all(&records).expect("records dir");
        std::fs::create_dir_all(&spool).expect("spool dir");

        let now = SystemTime::now();
        for i in 0..5u64 {
            let file = records.join(format!("k{i}.json"));
            std::fs::write(&file, vec![b'x'; 100]).expect("write record");
            let ts = zccache::core::mtime::FileTime::from_system_time(
                now - Duration::from_secs((10 - i) * 60),
            );
            zccache::core::mtime::stamp_mtime(&file, ts).expect("stamp record");
        }
        for i in 0..4u64 {
            let file = spool.join(format!("s{i}.json"));
            std::fs::write(&file, vec![b'y'; 100]).expect("write spool");
            let ts = zccache::core::mtime::FileTime::from_system_time(
                now - Duration::from_secs((10 - i) * 60),
            );
            zccache::core::mtime::stamp_mtime(&file, ts).expect("stamp spool");
        }

        let report = sweep(&paths, now, Duration::from_secs(24 * 3600), Some(250), 3);
        // Size cap 250 allows 2 files of 100 bytes each in records (removes 3)
        // and 2 files of 100 bytes each in spool (removes 2).
        assert_eq!(report.removed, 5);
        assert_eq!(report.bytes_reclaimed, 500);
        assert_eq!(report.failed, 0);
        assert!(records.join("k4.json").exists());
        assert!(records.join("k3.json").exists());
        assert!(!records.join("k0.json").exists());
    }
}
