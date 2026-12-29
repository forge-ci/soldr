//! Low-level dep-info parsing, completed-fingerprint checks, symlink-safe tree
//! walking, and streaming/reflink staging helpers for sibling worktree seeding
//! (`forge-ci/soldr#5830`, `ADV3-01`, `ADV3-02`, `Adv-2-04`, `ADV3-07`..`ADV3-11`).

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::Ordering;

use crate::core::SoldrError;

use super::types::{
    lexically_normalize_path, normalize_path, remove_dangling_or_reject_symlink, FileSnapshotId,
    LeakScanPolicy, PathLeakMatcher, ReflinkAttempt, RewriteSyntax, TargetRewrite,
    VolumeReflinkLatch,
};
use super::AtomicSeedCounters;

/// Parsed Makefile-style Cargo `.d` dep-info file with `\\\n` continuations
/// resolved (`ADV3-01`, `ADV3-08`).
#[derive(Debug, Clone, Default)]
pub(crate) struct ParsedDepInfo {
    /// LHS output target paths emitted by Cargo/rustc.
    pub(crate) targets: Vec<PathBuf>,
    /// RHS source dependency paths.
    pub(crate) sources: Vec<PathBuf>,
}

/// Join Makefile `\\\r?\n` line continuations before parsing `.d` rules (`ADV3-08`).
pub(crate) fn join_makefile_continuations(content: &str) -> Vec<String> {
    let mut logical_lines = Vec::new();
    let mut current = String::new();
    for raw_line in content.lines() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if let Some(prefix) = line.strip_suffix('\\') {
            current.push_str(prefix);
            current.push(' ');
        } else {
            current.push_str(line);
            logical_lines.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        logical_lines.push(current);
    }
    logical_lines
}

pub(crate) fn parse_dep_info_full(dep_info_path: &Path) -> Result<ParsedDepInfo, SoldrError> {
    let content = fs::read_to_string(dep_info_path)?;
    Ok(parse_dep_info_str(&content))
}

pub(crate) fn parse_dep_info_str(content: &str) -> ParsedDepInfo {
    let mut out = ParsedDepInfo::default();
    for line in join_makefile_continuations(content) {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((lhs, rhs)) = split_dep_info_rule(trimmed) else {
            continue;
        };
        for token in split_escaped_paths(lhs) {
            if !token.is_empty() {
                out.targets.push(PathBuf::from(token));
            }
        }
        for token in split_escaped_paths(rhs) {
            if !token.is_empty() {
                out.sources.push(PathBuf::from(token));
            }
        }
    }
    out
}

fn split_dep_info_rule(line: &str) -> Option<(&str, &str)> {
    let bytes = line.as_bytes();
    for i in 0..bytes.len() {
        if bytes[i] == b':' {
            let after = bytes.get(i + 1).copied();
            if matches!(after, None | Some(b' ') | Some(b'\t')) {
                return Some((&line[..i], &line[i + 1..]));
            }
        }
    }
    None
}

pub(crate) fn split_escaped_paths(segment: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut chars = segment.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            if let Some(&next) = chars.peek() {
                if next == ' ' {
                    cur.push(chars.next().unwrap());
                    continue;
                }
            }
            cur.push(ch);
        } else if ch.is_whitespace() {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
        } else {
            cur.push(ch);
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Verify that every absolute LHS output recorded in a `.d` file exists as a
/// regular file on disk, rejecting pipelined/in-progress sibling units where
/// `.d`/`.rmeta` exist before `.rlib` finishes (`ADV3-01`).
pub(crate) fn all_dep_info_targets_exist(targets: &[PathBuf]) -> bool {
    for target in targets {
        if !target.is_absolute() {
            continue;
        }
        match fs::symlink_metadata(target) {
            Ok(meta) if meta.file_type().is_file() => {}
            _ => return false,
        }
    }
    true
}

/// Verify a fingerprint directory is a real (non-symlink) directory containing
/// at least one completed fingerprint metadata/hash file (not empty and not
/// merely `invoked.timestamp` / `dep-*` created at unit start, `ADV3-01`).
pub(crate) fn is_completed_fingerprint_dir(fp_dir: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(fp_dir) else {
        return false;
    };
    if !meta.file_type().is_dir() || meta.file_type().is_symlink() {
        return false;
    }
    let Ok(entries) = fs::read_dir(fp_dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_file() {
            continue;
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str != "invoked.timestamp" && !name_str.starts_with("dep-") {
            return true;
        }
    }
    false
}

/// Extract legacy `build/<unit_dir>` directories actually referenced by `.d`
/// RHS sources under `<src_profile>/build/` (`ADV3-07`).
pub(crate) fn referenced_legacy_build_dirs(
    src_profile: &Path,
    sources: &[PathBuf],
) -> Vec<PathBuf> {
    let build_root = src_profile.join("build");
    let Ok(meta) = fs::symlink_metadata(&build_root) else {
        return Vec::new();
    };
    if !meta.file_type().is_dir() || meta.file_type().is_symlink() {
        return Vec::new();
    }
    let build_root_norm = normalize_path(&build_root);
    let build_root_raw = lexically_normalize_path(&build_root);
    let mut dirs = BTreeSet::new();
    for src in sources {
        let norm = normalize_path(src);
        let rel = norm
            .strip_prefix(&build_root_norm)
            .ok()
            .or_else(|| src.strip_prefix(&build_root_raw).ok());
        if let Some(rel) = rel {
            if let Some(Component::Normal(first)) = rel.components().next() {
                let candidate = build_root.join(first);
                if fs::symlink_metadata(&candidate)
                    .is_ok_and(|m| m.file_type().is_dir() && !m.file_type().is_symlink())
                {
                    dirs.insert(candidate);
                }
            }
        }
    }
    dirs.into_iter().collect()
}

/// Classified entry returned by tolerant tree walking (`ADV3-10`).
#[derive(Debug, Clone)]
pub(crate) enum WalkedEntry {
    RegularFile(PathBuf),
    /// Relative symlink verified to stay strictly within `preserve_symlinks_within`.
    SafeRelSymlink {
        path: PathBuf,
        target: PathBuf,
    },
    /// Absolute or escaping symlink inside the walked tree (must reject unit).
    UnsafeSymlink(PathBuf),
}

/// Walk regular files and symlinks under `root` using `symlink_metadata`,
/// tolerating transient `NotFound` from a live sibling (`ADV3-10`).
///
/// When `preserve_symlinks_within` is `Some(bound_dir)`, relative symlinks whose
/// lexically normalized target stays inside `bound_dir` are returned as
/// [`WalkedEntry::SafeRelSymlink`]; absolute or escaping symlinks are returned
/// as [`WalkedEntry::UnsafeSymlink`].
pub(crate) fn walk_tree_entries_tolerant(
    root: &Path,
    preserve_symlinks_within: Option<&Path>,
) -> io::Result<Vec<WalkedEntry>> {
    let root_meta = fs::symlink_metadata(root)?;
    if !root_meta.file_type().is_dir() || root_meta.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("refusing non-directory or symlink root {}", root.display()),
        ));
    }
    let bound_norm = preserve_symlinks_within.map(lexically_normalize_path);
    let mut out = Vec::new();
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
            let path = entry.path();
            let meta = match fs::symlink_metadata(&path) {
                Ok(meta) => meta,
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => return Err(err),
            };
            let ft = meta.file_type();
            if ft.is_symlink() {
                if let Some(bound) = bound_norm.as_deref() {
                    match fs::read_link(&path) {
                        Ok(target) => {
                            if is_safe_relative_symlink_within(&path, &target, bound) {
                                out.push(WalkedEntry::SafeRelSymlink { path, target });
                            } else {
                                out.push(WalkedEntry::UnsafeSymlink(path));
                            }
                        }
                        Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                        Err(err) => return Err(err),
                    }
                } else {
                    out.push(WalkedEntry::UnsafeSymlink(path));
                }
            } else if ft.is_dir() {
                dirs.push(path);
            } else if ft.is_file() {
                out.push(WalkedEntry::RegularFile(path));
            }
        }
    }
    out.sort_by(|a, b| entry_path(a).cmp(entry_path(b)));
    Ok(out)
}

fn entry_path(entry: &WalkedEntry) -> &Path {
    match entry {
        WalkedEntry::RegularFile(p)
        | WalkedEntry::SafeRelSymlink { path: p, .. }
        | WalkedEntry::UnsafeSymlink(p) => p,
    }
}

/// Check that a symlink at `link_path` pointing to `link_target` is relative
/// and resolves lexically inside `bound_dir` (and is not a symlink chain outside).
pub(crate) fn is_safe_relative_symlink_within(
    link_path: &Path,
    link_target: &Path,
    bound_dir_lex: &Path,
) -> bool {
    if link_target.is_absolute() || link_target.as_os_str().is_empty() {
        return false;
    }
    let Some(parent) = link_path.parent() else {
        return false;
    };
    let resolved = lexically_normalize_path(&parent.join(link_target));
    resolved.starts_with(bound_dir_lex)
}

/// Create a relative symlink in staging (`ADV3-10`).
pub(crate) fn stage_relative_symlink(
    link_target: &Path,
    dst: &Path,
    counters: &AtomicSeedCounters,
) -> Result<bool, SoldrError> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    remove_dangling_or_reject_symlink(dst)?;
    let Some(target_str) = link_target.to_str() else {
        return Ok(false);
    };
    match crate::platform::fs::links::create(target_str, dst, false) {
        Ok(()) => {
            counters.files_materialized.fetch_add(1, Ordering::Relaxed);
            Ok(true)
        }
        Err(_) => Ok(false),
    }
}

/// Outcome of scanning and staging one file (`ADV3-02`, `Adv-2-04`, `ADV3-11`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StageFileOutcome {
    Staged,
    PathLeak,
    Vanished,
}

/// Transfer + scan + rewrite policy for one file (`ST-11`, `ADV3-02`, `Adv-2-04`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FileTransferPolicy {
    /// Binary / non-rewritable file: NEVER preload into heap RAM; clone (reflink)
    /// or kernel-copy (`fs::copy` / `copy_file_range`) into private staging `dst`
    /// FIRST, then stream-scan the private staged file (`ADV3-02`, `Adv-2-04`,
    /// `ADV3-11`) and verify snapshot stability against live-sibling drift!
    DirectKernelTransfer { leak_policy: LeakScanPolicy },
    /// Small text metadata file (`.d`, `fingerprint/*.json`, `root-output`,
    /// `stdout`, `stderr`, `output`): read text, scan, rewrite target prefix
    /// with boundary + syntax safety, write staged output, verify stability.
    RewriteText {
        leak_policy: LeakScanPolicy,
        syntax: RewriteSyntax,
    },
}

/// Stage `src` into private staging `dst` with:
/// - Zero TOCTOU on btrfs reflinks (scan private staged clone, not live sibling; `ADV3-02`),
/// - Zero heap binary buffering on ext4 (`fs::copy` / `copy_file_range` + 256 KiB streaming scan; `Adv-2-04`, `ADV3-11`),
/// - Snapshot stability verification before & after transfer (`ADV3-01`, `ADV3-02`),
/// - Classified reflink error latch (`ST-02`, `ADV3-15`, `ADV3-16`).
pub(crate) fn scan_and_stage_file(
    src: &Path,
    dst: &Path,
    policy: FileTransferPolicy,
    leak_matcher: &PathLeakMatcher,
    target_rewrite: &TargetRewrite,
    reflink_latch: &VolumeReflinkLatch,
    counters: &AtomicSeedCounters,
) -> Result<StageFileOutcome, SoldrError> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    remove_dangling_or_reject_symlink(dst)?;

    let before_snap = match FileSnapshotId::capture(src) {
        Ok(snap) => snap,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(StageFileOutcome::Vanished),
        Err(err) => return Err(err.into()),
    };
    let src_mode = soldr_platform::fs::permissions::mode(src);
    let src_mtime = before_snap
        .mtime
        .map(zccache::core::mtime::FileTime::from_system_time);

    let stage_outcome = match policy {
        FileTransferPolicy::RewriteText {
            leak_policy,
            syntax,
        } => stage_rewrite_text_file(
            src,
            dst,
            before_snap,
            leak_policy,
            syntax,
            leak_matcher,
            target_rewrite,
            reflink_latch,
            counters,
        )?,
        FileTransferPolicy::DirectKernelTransfer { leak_policy } => stage_direct_kernel_file(
            src,
            dst,
            before_snap,
            leak_policy,
            leak_matcher,
            reflink_latch,
            counters,
        )?,
    };
    if stage_outcome != StageFileOutcome::Staged {
        return Ok(stage_outcome);
    }

    let writable_mode = src_mode.map(|bits| (bits & 0o777) | 0o200);
    soldr_platform::fs::permissions::restore_mode(dst, writable_mode)?;
    if let Some(mtime) = src_mtime {
        zccache::core::mtime::stamp_mtime(dst, mtime)?;
    }
    counters.files_materialized.fetch_add(1, Ordering::Relaxed);
    Ok(StageFileOutcome::Staged)
}

#[expect(
    clippy::too_many_arguments,
    reason = "rewrite staging threads snapshot, leak matcher, target rewriter, reflink latch, and counters"
)]
fn stage_rewrite_text_file(
    src: &Path,
    dst: &Path,
    before_snap: FileSnapshotId,
    leak_policy: LeakScanPolicy,
    syntax: RewriteSyntax,
    leak_matcher: &PathLeakMatcher,
    target_rewrite: &TargetRewrite,
    reflink_latch: &VolumeReflinkLatch,
    counters: &AtomicSeedCounters,
) -> Result<StageFileOutcome, SoldrError> {
    let bytes = match fs::read(src) {
        Ok(b) => b,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Ok(StageFileOutcome::Vanished);
        }
        Err(err) => return Err(err.into()),
    };
    let after_snap = match FileSnapshotId::capture(src) {
        Ok(snap) => snap,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Ok(StageFileOutcome::Vanished);
        }
        Err(err) => return Err(err.into()),
    };
    if after_snap != before_snap {
        return Ok(StageFileOutcome::Vanished);
    }
    if leak_matcher.contains_leak_in_bytes(&bytes, leak_policy) {
        return Ok(StageFileOutcome::PathLeak);
    }
    let rewritten = std::str::from_utf8(&bytes)
        .ok()
        .and_then(|text| target_rewrite.rewrite_text(text, syntax));
    if let Some(updated) = rewritten {
        fs::write(dst, updated.as_bytes())?;
        counters.files_copied.fetch_add(1, Ordering::Relaxed);
        return Ok(StageFileOutcome::Staged);
    }
    let did_reflink = match reflink_latch.try_reflink(src, dst) {
        ReflinkAttempt::Cloned => {
            if FileSnapshotId::capture(src).ok() != Some(before_snap) {
                let _ = fs::remove_file(dst);
                return Ok(StageFileOutcome::Vanished);
            }
            counters.files_reflinked.fetch_add(1, Ordering::Relaxed);
            true
        }
        ReflinkAttempt::SourceVanished => return Ok(StageFileOutcome::Vanished),
        ReflinkAttempt::FallbackCopy => false,
    };
    if !did_reflink {
        fs::write(dst, &bytes)?;
        counters.files_copied.fetch_add(1, Ordering::Relaxed);
    }
    Ok(StageFileOutcome::Staged)
}

fn stage_direct_kernel_file(
    src: &Path,
    dst: &Path,
    before_snap: FileSnapshotId,
    leak_policy: LeakScanPolicy,
    leak_matcher: &PathLeakMatcher,
    reflink_latch: &VolumeReflinkLatch,
    counters: &AtomicSeedCounters,
) -> Result<StageFileOutcome, SoldrError> {
    let mut used_reflink = false;
    match reflink_latch.try_reflink(src, dst) {
        ReflinkAttempt::Cloned => used_reflink = true,
        ReflinkAttempt::SourceVanished => return Ok(StageFileOutcome::Vanished),
        ReflinkAttempt::FallbackCopy => {
            if let Err(err) = fs::copy(src, dst) {
                let _ = fs::remove_file(dst);
                if err.kind() == io::ErrorKind::NotFound {
                    return Ok(StageFileOutcome::Vanished);
                }
                return Err(err.into());
            }
        }
    }

    let after_snap = match FileSnapshotId::capture(src) {
        Ok(snap) => snap,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let _ = fs::remove_file(dst);
            return Ok(StageFileOutcome::Vanished);
        }
        Err(err) => {
            let _ = fs::remove_file(dst);
            return Err(err.into());
        }
    };
    if after_snap != before_snap {
        let _ = fs::remove_file(dst);
        return Ok(StageFileOutcome::Vanished);
    }

    match leak_matcher.scan_file_streaming(dst, leak_policy) {
        Ok(true) => {
            let _ = fs::remove_file(dst);
            return Ok(StageFileOutcome::PathLeak);
        }
        Ok(false) => {}
        Err(err) => {
            let _ = fs::remove_file(dst);
            return Err(err.into());
        }
    }

    if used_reflink {
        counters.files_reflinked.fetch_add(1, Ordering::Relaxed);
    } else {
        counters.files_copied.fetch_add(1, Ordering::Relaxed);
    }
    Ok(StageFileOutcome::Staged)
}
