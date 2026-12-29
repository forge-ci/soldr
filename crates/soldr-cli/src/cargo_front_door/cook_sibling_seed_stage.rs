//! Path-leak scanning, target prefix rewriting, staging, and lock helpers
//! for sibling worktree seeding (`cook_sibling_seed`).

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use crate::core::SoldrError;

use super::cook_sibling_seed::{SiblingSeedReport, UnitCandidate};

/// Precomputed Boyer-Moore-Horspool subslice matcher for fast path-leak scans
/// across multi-GiB binary artifacts without extra crate dependencies (MAT-05).
pub(super) struct SubsliceFinder<'a> {
    needle: &'a [u8],
    skip: [usize; 256],
}

impl<'a> SubsliceFinder<'a> {
    pub(super) fn new(needle: &'a [u8]) -> Self {
        let len = needle.len();
        let mut skip = [len; 256];
        if len > 1 {
            for (idx, &byte) in needle[..len - 1].iter().enumerate() {
                skip[usize::from(byte)] = len - 1 - idx;
            }
        }
        Self { needle, skip }
    }

    pub(super) fn find_from(&self, haystack: &[u8], start: usize) -> Option<usize> {
        let n = self.needle.len();
        if n == 0 {
            return None;
        }
        let limit = haystack.len().checked_sub(n)?;
        if start > limit {
            return None;
        }
        let last = self.needle[n - 1];
        let prefix = &self.needle[..n - 1];
        let mut i = start;
        while i <= limit {
            let b = haystack[i + n - 1];
            if b == last && &haystack[i..i + n - 1] == prefix {
                return Some(i);
            }
            i += self.skip[usize::from(b)];
        }
        None
    }

    pub(super) fn is_empty(&self) -> bool {
        self.needle.is_empty()
    }

    pub(super) fn contains_in(&self, haystack: &[u8]) -> bool {
        self.find_from(haystack, 0).is_some()
    }
}

/// Target path prefix rewriter that handles both canonical (`sibling_target_norm`)
/// and raw (`opts.sibling_target`) spellings when symlinks differ (MAT-06).
pub(super) struct TargetRewrite<'a> {
    norm_from: &'a str,
    norm_to: &'a str,
    raw_from: Option<&'a str>,
}

impl<'a> TargetRewrite<'a> {
    pub(super) fn new(norm_from: &'a str, norm_to: &'a str, raw_from: &'a str) -> Self {
        let raw_from = (!raw_from.is_empty() && raw_from != norm_from).then_some(raw_from);
        Self {
            norm_from,
            norm_to,
            raw_from,
        }
    }

    pub(super) fn rewrite_text(&self, text: &str, json_escaped: bool) -> Option<String> {
        let mut updated: Option<String> = None;
        let apply = |acc: &mut Option<String>, from: &str, to: &str| {
            if from.is_empty() || from == to {
                return;
            }
            let current = acc.as_deref().unwrap_or(text);
            if current.contains(from) {
                *acc = Some(current.replace(from, to));
            }
        };
        apply(&mut updated, self.norm_from, self.norm_to);
        if let Some(raw) = self.raw_from {
            apply(&mut updated, raw, self.norm_to);
        }
        if json_escaped {
            if self.norm_from.contains('\\') {
                let from_esc = self.norm_from.replace('\\', "\\\\");
                let to_esc = self.norm_to.replace('\\', "\\\\");
                apply(&mut updated, &from_esc, &to_esc);
            }
            if let Some(raw) = self.raw_from {
                if raw.contains('\\') {
                    let from_esc = raw.replace('\\', "\\\\");
                    let to_esc = self.norm_to.replace('\\', "\\\\");
                    apply(&mut updated, &from_esc, &to_esc);
                }
            }
        }
        updated
    }
}

/// Thread-safe file counters for parallel unit staging (MAT-05).
#[derive(Default)]
pub(super) struct AtomicSeedCounters {
    pub(super) files_materialized: AtomicU64,
    pub(super) files_reflinked: AtomicU64,
    pub(super) files_copied: AtomicU64,
}

pub(super) fn unit_contains_sibling_workspace_path(
    candidate: &UnitCandidate,
    ws_finder: &SubsliceFinder<'_>,
    target_bytes: &[u8],
) -> Result<bool, SoldrError> {
    if ws_finder.needle.is_empty() {
        return Ok(false);
    }

    for file in &candidate.dep_files {
        let bytes = fs::read(file)?;
        if file == &candidate.dep_info_path {
            // Dep-info files may reference sibling_target/build/<unit>/out/...
            // which we rewrite; reject only if they contain a non-target sibling ws path.
            if contains_non_target_workspace_bytes_with_finder(&bytes, ws_finder, target_bytes) {
                return Ok(true);
            }
            continue;
        }
        // Binary artifacts (.rlib, .rmeta, .so, .dll, etc.) must NEVER contain
        // the sibling checkout path at all.
        if ws_finder.contains_in(&bytes) {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
pub(super) fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    SubsliceFinder::new(needle).contains_in(haystack)
}

pub(super) fn contains_non_target_workspace_bytes_with_finder(
    haystack: &[u8],
    ws_finder: &SubsliceFinder<'_>,
    target: &[u8],
) -> bool {
    if ws_finder.needle.is_empty() || ws_finder.needle.len() > haystack.len() {
        return false;
    }
    let mut i = 0;
    while let Some(pos) = ws_finder.find_from(haystack, i) {
        let is_target = !target.is_empty()
            && pos + target.len() <= haystack.len()
            && &haystack[pos..pos + target.len()] == target;
        if !is_target {
            return true;
        }
        i = pos + target.len();
    }
    false
}

#[cfg(test)]
pub(super) fn contains_non_target_workspace_bytes(
    haystack: &[u8],
    ws: &[u8],
    target: &[u8],
) -> bool {
    let finder = SubsliceFinder::new(ws);
    contains_non_target_workspace_bytes_with_finder(haystack, &finder, target)
}

#[expect(
    clippy::too_many_arguments,
    reason = "sibling seed staging threads candidate, paths, lock, and commit callback"
)]
pub(super) fn stage_and_commit_unit<F>(
    candidate: &UnitCandidate,
    src_profile: &Path,
    dst_profile: &Path,
    unit_stage: &Path,
    target_rewrite: &TargetRewrite<'_>,
    reflink_supported: &AtomicBool,
    report: &mut SiblingSeedReport,
    before_unit_commit: &F,
) -> Result<bool, SoldrError>
where
    F: Fn(&str) -> Result<(), SoldrError>,
{
    fs::create_dir_all(unit_stage)?;
    let mut staged_moves: BTreeMap<PathBuf, PathBuf> = BTreeMap::new();
    let mut staged_fp_dir: Option<(PathBuf, PathBuf)> = None;
    let counters = AtomicSeedCounters::default();

    // 1. Stage deps/ files
    for src_file in &candidate.dep_files {
        let rel = src_file
            .strip_prefix(src_profile)
            .map_err(|e| SoldrError::Other(e.to_string()))?;
        let staged_path = unit_stage.join(rel);
        let final_path = dst_profile.join(rel);
        let rewrite = src_file == &candidate.dep_info_path;
        if !stage_single_file(
            src_file,
            &staged_path,
            rewrite,
            false,
            target_rewrite,
            reflink_supported,
            &counters,
        )? {
            let _ = crate::cache_lib::artifact_lease::remove_dir_all_exclusive(unit_stage);
            return Ok(false);
        }
        staged_moves.insert(staged_path, final_path);
    }

    // 2. Stage build/<unit_id>/ files if present
    if let Some(src_build_dir) = &candidate.build_dir {
        if !stage_legacy_build_dir(
            src_build_dir,
            src_profile,
            dst_profile,
            unit_stage,
            target_rewrite,
            reflink_supported,
            &counters,
            &mut staged_moves,
        )? {
            let _ = crate::cache_lib::artifact_lease::remove_dir_all_exclusive(unit_stage);
            return Ok(false);
        }
    }

    // 3. Stage .fingerprint/<unit_id>/ directory (committed LAST for crash safety)
    if let Some(src_fp_dir) = &candidate.fingerprint_dir {
        match stage_legacy_fingerprint_dir(
            src_fp_dir,
            src_profile,
            dst_profile,
            unit_stage,
            target_rewrite,
            reflink_supported,
            &counters,
        )? {
            Some(fp_pair) => staged_fp_dir = Some(fp_pair),
            None => {
                let _ = crate::cache_lib::artifact_lease::remove_dir_all_exclusive(unit_stage);
                return Ok(false);
            }
        }
    }

    // Hook fires AFTER staging and BEFORE moving any file into dest_profile.
    // Dropping `shared_stage` on error leaves dest_profile completely untouched for this unit.
    before_unit_commit(&candidate.unit_id)?;

    for (src, dst) in staged_moves {
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::rename(&src, &dst)?;
    }
    if let Some((src_dir, dst_dir)) = staged_fp_dir {
        if let Some(parent) = dst_dir.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::rename(&src_dir, &dst_dir)?;
    }
    report.files_materialized += counters.files_materialized.load(Ordering::Relaxed);
    report.files_reflinked += counters.files_reflinked.load(Ordering::Relaxed);
    report.files_copied += counters.files_copied.load(Ordering::Relaxed);
    Ok(true)
}

#[expect(
    clippy::too_many_arguments,
    reason = "legacy build-dir staging threads profile dirs, staging root, rewrite rules, and moves"
)]
fn stage_legacy_build_dir(
    src_build_dir: &Path,
    src_profile: &Path,
    dst_profile: &Path,
    unit_stage: &Path,
    target_rewrite: &TargetRewrite<'_>,
    reflink_supported: &AtomicBool,
    counters: &AtomicSeedCounters,
    staged_moves: &mut BTreeMap<PathBuf, PathBuf>,
) -> Result<bool, SoldrError> {
    let build_files = match walk_regular_files_tolerant(src_build_dir) {
        Ok(files) => files,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err.into()),
    };
    for src_file in build_files {
        let rel = src_file
            .strip_prefix(src_profile)
            .map_err(|e| SoldrError::Io(io::Error::other(e.to_string())))?;
        let staged_path = unit_stage.join(rel);
        let final_path = dst_profile.join(rel);
        let name = src_file.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let rewrite = matches!(name, "root-output" | "output");
        if !stage_single_file(
            &src_file,
            &staged_path,
            rewrite,
            false,
            target_rewrite,
            reflink_supported,
            counters,
        )? {
            return Ok(false);
        }
        staged_moves.insert(staged_path, final_path);
    }
    Ok(true)
}

fn stage_legacy_fingerprint_dir(
    src_fp_dir: &Path,
    src_profile: &Path,
    dst_profile: &Path,
    unit_stage: &Path,
    target_rewrite: &TargetRewrite<'_>,
    reflink_supported: &AtomicBool,
    counters: &AtomicSeedCounters,
) -> Result<Option<(PathBuf, PathBuf)>, SoldrError> {
    let rel_dir = src_fp_dir
        .strip_prefix(src_profile)
        .map_err(|e| SoldrError::Io(io::Error::other(e.to_string())))?;
    let staged_dir = unit_stage.join(rel_dir);
    fs::create_dir_all(&staged_dir)?;
    let fp_files = match walk_regular_files_tolerant(src_fp_dir) {
        Ok(files) => files,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    for src_file in fp_files {
        let rel = src_file
            .strip_prefix(src_profile)
            .map_err(|e| SoldrError::Io(io::Error::other(e.to_string())))?;
        let staged_path = unit_stage.join(rel);
        let is_json = src_file
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("json"));
        if !stage_single_file(
            &src_file,
            &staged_path,
            is_json,
            is_json,
            target_rewrite,
            reflink_supported,
            counters,
        )? {
            return Ok(None);
        }
    }
    Ok(Some((staged_dir, dst_profile.join(rel_dir))))
}

fn stage_single_file(
    src: &Path,
    dst: &Path,
    rewrite_target_prefix: bool,
    json_escaped: bool,
    target_rewrite: &TargetRewrite<'_>,
    reflink_supported: &AtomicBool,
    counters: &AtomicSeedCounters,
) -> Result<bool, SoldrError> {
    let bytes = if rewrite_target_prefix || !reflink_supported.load(Ordering::Relaxed) {
        match fs::read(src) {
            Ok(bytes) => Some(bytes),
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(err) => return Err(err.into()),
        }
    } else {
        None
    };
    stage_single_file_from_bytes(
        src,
        dst,
        bytes.as_deref(),
        rewrite_target_prefix,
        json_escaped,
        target_rewrite,
        reflink_supported,
        counters,
    )
}

/// Stage `src` into `dst`, reusing already-read `preloaded_bytes` to avoid a
/// second disk read on filesystems without reflink (ext4/tmpfs, MAT-05).
/// Returns `Ok(false)` if `src` vanished concurrently (`io::ErrorKind::NotFound`).
#[expect(
    clippy::too_many_arguments,
    reason = "staging helper threads source, optional preloaded bytes, rewrite rules, and counters"
)]
pub(super) fn stage_single_file_from_bytes(
    src: &Path,
    dst: &Path,
    preloaded_bytes: Option<&[u8]>,
    rewrite_target_prefix: bool,
    json_escaped: bool,
    target_rewrite: &TargetRewrite<'_>,
    reflink_supported: &AtomicBool,
    counters: &AtomicSeedCounters,
) -> Result<bool, SoldrError> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    let meta = match fs::metadata(src) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err.into()),
    };
    let src_mode = soldr_platform::fs::permissions::mode(src);
    let src_mtime = meta
        .modified()
        .ok()
        .map(zccache::core::mtime::FileTime::from_system_time);

    let mut copied_via_rewrite = false;
    if rewrite_target_prefix {
        let maybe_text = match preloaded_bytes {
            Some(bytes) => std::str::from_utf8(bytes).ok().map(str::to_owned),
            None => match fs::read_to_string(src) {
                Ok(text) => Some(text),
                Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
                Err(_) => None,
            },
        };
        if let Some(text) = maybe_text {
            if let Some(rewritten) = target_rewrite.rewrite_text(&text, json_escaped) {
                fs::write(dst, rewritten.as_bytes())?;
                counters.files_copied.fetch_add(1, Ordering::Relaxed);
                copied_via_rewrite = true;
            }
        }
    }

    if !copied_via_rewrite {
        let did_reflink = if reflink_supported.load(Ordering::Relaxed) {
            match soldr_platform::fs::reflink::reflink_file(src, dst) {
                Ok(()) => {
                    counters.files_reflinked.fetch_add(1, Ordering::Relaxed);
                    true
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
                Err(_) => {
                    reflink_supported.store(false, Ordering::Relaxed);
                    false
                }
            }
        } else {
            false
        };
        if !did_reflink {
            if let Some(bytes) = preloaded_bytes {
                fs::write(dst, bytes)?;
            } else if let Err(err) = fs::copy(src, dst) {
                if err.kind() == io::ErrorKind::NotFound {
                    return Ok(false);
                }
                return Err(err.into());
            }
            counters.files_copied.fetch_add(1, Ordering::Relaxed);
        }
    }

    let writable_mode = src_mode.map(|bits| (bits & 0o777) | 0o200);
    soldr_platform::fs::permissions::restore_mode(dst, writable_mode)?;
    if let Some(mtime) = src_mtime {
        zccache::core::mtime::stamp_mtime(dst, mtime)?;
    }
    counters.files_materialized.fetch_add(1, Ordering::Relaxed);
    Ok(true)
}

/// Walk regular files under `root`, tolerating transient `NotFound` entries
/// from a concurrently building live sibling worktree (MAT-04).
pub(super) fn walk_regular_files_tolerant(root: &Path) -> io::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                if dir == root {
                    return Err(err);
                }
                continue;
            }
            Err(err) => return Err(err),
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => return Err(err),
            };
            let ft = match entry.file_type() {
                Ok(ft) => ft,
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => return Err(err),
            };
            if ft.is_dir() {
                dirs.push(entry.path());
            } else if ft.is_file() {
                files.push(entry.path());
            }
        }
    }
    files.sort();
    Ok(files)
}

pub(super) fn cleanup_stale_staging_dirs(dst_profile: &Path) {
    let Ok(entries) = fs::read_dir(dst_profile) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name.to_string_lossy().starts_with(".soldr-seed-stage-") && entry.path().is_dir() {
            let _ = crate::cache_lib::artifact_lease::remove_dir_all_exclusive(&entry.path());
        }
    }
}

pub(super) fn acquire_seed_lock(dst_profile: &Path) -> Result<fs::File, SoldrError> {
    fs::create_dir_all(dst_profile)?;
    let lock_path = dst_profile.join(".soldr-sibling-seed.lock");
    let file = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)?;
    crate::platform::wait::lock_exclusive_for(&file, Duration::from_secs(120))
        .map_err(|err| SoldrError::Other(format!("lock {}: {err}", lock_path.display())))?;
    Ok(file)
}
