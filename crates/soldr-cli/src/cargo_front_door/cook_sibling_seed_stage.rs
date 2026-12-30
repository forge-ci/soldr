//! Legacy layout unit staging and commit helpers for sibling worktree seeding
//! (`cook_sibling_seed`, forge-ci/soldr#4636, #5830).

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::Path;
use std::sync::atomic::Ordering;

use crate::core::{NormalizedPath, SoldrError};

use super::cook_sibling_seed::io_ops::{
    scan_and_stage_file, stage_relative_symlink, walk_tree_entries_tolerant, FileTransferPolicy,
    StageFileOutcome, WalkedEntry,
};
use super::cook_sibling_seed::types::{
    LeakScanPolicy, PathLeakMatcher, RewriteSyntax, SeedProfileLockGuard, TargetRewrite,
    UnitCommitResult, VolumeReflinkLatch,
};
use super::cook_sibling_seed::{
    AtomicSeedCounters, LegacyUnitOutcome, SiblingSeedReport, UnitCandidate,
};

fn abort_unit_stage(unit_stage: &Path, outcome: LegacyUnitOutcome) -> LegacyUnitOutcome {
    let _ = crate::cache_lib::artifact_lease::remove_dir_all_exclusive(unit_stage);
    outcome
}

#[expect(
    clippy::too_many_arguments,
    reason = "legacy unit staging threads lock guard, candidate, paths, matchers, latch, and commit hook"
)]
pub(super) fn stage_and_commit_unit<F>(
    lock: &SeedProfileLockGuard,
    candidate: &UnitCandidate,
    src_profile: &Path,
    unit_stage: &Path,
    leak_matcher: &PathLeakMatcher,
    target_rewrite: &TargetRewrite,
    reflink_latch: &VolumeReflinkLatch,
    report: &mut SiblingSeedReport,
    before_unit_commit: &F,
) -> Result<LegacyUnitOutcome, SoldrError>
where
    F: Fn(&str) -> Result<(), SoldrError>,
{
    fs::create_dir_all(unit_stage)?;
    let unit_stage_norm = NormalizedPath::new(unit_stage);
    let dst_profile_norm = NormalizedPath::new(lock.dst_profile());
    let mut staged_moves: BTreeMap<NormalizedPath, NormalizedPath> = BTreeMap::new();
    let counters = AtomicSeedCounters::default();

    // 1. Stage + scan deps/ files FIRST (so output mtimes <= fingerprint mtime, ADV3-01).
    for src_file in &candidate.dep_files {
        let rel = src_file
            .strip_prefix(src_profile)
            .map_err(|e| SoldrError::Io(io::Error::other(e.to_string())))?;
        let staged_path = unit_stage_norm.join(rel);
        let final_path = dst_profile_norm.join(rel);
        let policy = if src_file == &candidate.dep_info_path {
            FileTransferPolicy::RewriteText {
                leak_policy: LeakScanPolicy::AllowTargetPrefixPlain,
                syntax: RewriteSyntax::DepInfo,
            }
        } else {
            FileTransferPolicy::DirectKernelTransfer {
                leak_policy: LeakScanPolicy::ForbidAll,
            }
        };
        match scan_and_stage_file(
            src_file,
            staged_path.as_path(),
            policy,
            leak_matcher,
            target_rewrite,
            reflink_latch,
            &counters,
        )? {
            StageFileOutcome::Staged => {
                staged_moves.insert(staged_path, final_path);
            }
            StageFileOutcome::PathLeak => {
                return Ok(abort_unit_stage(unit_stage, LegacyUnitOutcome::PathLeak));
            }
            StageFileOutcome::Vanished => {
                return Ok(abort_unit_stage(unit_stage, LegacyUnitOutcome::Vanished));
            }
        }
    }

    // 2. Stage + scan referenced build/<dir>/ directories (ADV3-07, ADV3-10).
    for src_build_dir in &candidate.build_dirs {
        match stage_legacy_build_dir(
            src_build_dir,
            src_profile,
            &dst_profile_norm,
            &unit_stage_norm,
            leak_matcher,
            target_rewrite,
            reflink_latch,
            &counters,
            &mut staged_moves,
        )? {
            StageFileOutcome::Staged => {}
            StageFileOutcome::PathLeak => {
                return Ok(abort_unit_stage(unit_stage, LegacyUnitOutcome::PathLeak));
            }
            StageFileOutcome::Vanished => {
                return Ok(abort_unit_stage(unit_stage, LegacyUnitOutcome::Vanished));
            }
        }
    }

    // 3. Stage + scan .fingerprint/<unit_id>/ LAST (ADV3-01, ADV3-07).
    let (staged_fp_dir, final_fp_dir) = match stage_legacy_fingerprint_dir(
        &candidate.fingerprint_dir,
        src_profile,
        &dst_profile_norm,
        &unit_stage_norm,
        leak_matcher,
        target_rewrite,
        reflink_latch,
        &counters,
    )? {
        LegacyFpStage::Staged(pair) => pair,
        LegacyFpStage::PathLeak => {
            return Ok(abort_unit_stage(unit_stage, LegacyUnitOutcome::PathLeak));
        }
        LegacyFpStage::Vanished => {
            return Ok(abort_unit_stage(unit_stage, LegacyUnitOutcome::Vanished));
        }
    };

    // Hook fires AFTER staging and BEFORE moving any file into dest_profile.
    before_unit_commit(&candidate.unit_id)?;

    match lock.commit_unit_moves(
        &staged_moves,
        Some((staged_fp_dir.as_path(), final_fp_dir.as_path())),
    )? {
        UnitCommitResult::Committed => {
            report.files_materialized += counters.files_materialized.load(Ordering::Relaxed);
            report.files_reflinked += counters.files_reflinked.load(Ordering::Relaxed);
            report.files_copied += counters.files_copied.load(Ordering::Relaxed);
            Ok(LegacyUnitOutcome::Seeded)
        }
        UnitCommitResult::AlreadyExists => Ok(abort_unit_stage(
            unit_stage,
            LegacyUnitOutcome::AlreadyExists,
        )),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "legacy build-dir staging threads dirs, matchers, latch, and staged moves"
)]
fn stage_legacy_build_dir(
    src_build_dir: &Path,
    src_profile: &Path,
    dst_profile: &NormalizedPath,
    unit_stage: &NormalizedPath,
    leak_matcher: &PathLeakMatcher,
    target_rewrite: &TargetRewrite,
    reflink_latch: &VolumeReflinkLatch,
    counters: &AtomicSeedCounters,
    staged_moves: &mut BTreeMap<NormalizedPath, NormalizedPath>,
) -> Result<StageFileOutcome, SoldrError> {
    let out_dir = NormalizedPath::new(src_build_dir).join("out");
    let entries = match walk_tree_entries_tolerant(src_build_dir, Some(out_dir.as_path())) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(StageFileOutcome::Vanished),
        Err(err) => return Err(err.into()),
    };
    for entry in entries {
        match entry {
            WalkedEntry::UnsafeSymlink(_) => return Ok(StageFileOutcome::PathLeak),
            WalkedEntry::SafeRelSymlink { path, target } => {
                let rel = path
                    .strip_prefix(src_profile)
                    .map_err(|e| SoldrError::Io(io::Error::other(e.to_string())))?;
                let staged_path = unit_stage.join(rel);
                if stage_relative_symlink(&target, staged_path.as_path(), counters)? {
                    staged_moves.insert(staged_path, dst_profile.join(rel));
                }
            }
            WalkedEntry::RegularFile(src_file) => {
                let rel = src_file
                    .strip_prefix(src_profile)
                    .map_err(|e| SoldrError::Io(io::Error::other(e.to_string())))?;
                let staged_path = unit_stage.join(rel);
                let final_path = dst_profile.join(rel);
                let name = src_file.file_name().and_then(|n| n.to_str()).unwrap_or("");
                let policy = if matches!(name, "root-output" | "output" | "stdout" | "stderr") {
                    FileTransferPolicy::RewriteText {
                        leak_policy: LeakScanPolicy::AllowTargetPrefixPlain,
                        syntax: RewriteSyntax::PlainText,
                    }
                } else {
                    FileTransferPolicy::DirectKernelTransfer {
                        leak_policy: LeakScanPolicy::ForbidAll,
                    }
                };
                let outcome = scan_and_stage_file(
                    &src_file,
                    staged_path.as_path(),
                    policy,
                    leak_matcher,
                    target_rewrite,
                    reflink_latch,
                    counters,
                )?;
                if outcome != StageFileOutcome::Staged {
                    return Ok(outcome);
                }
                staged_moves.insert(staged_path, final_path);
            }
        }
    }
    Ok(StageFileOutcome::Staged)
}

enum LegacyFpStage {
    Staged((NormalizedPath, NormalizedPath)),
    PathLeak,
    Vanished,
}

#[expect(
    clippy::too_many_arguments,
    reason = "legacy fingerprint staging threads profile dirs, matchers, and latch"
)]
fn stage_legacy_fingerprint_dir(
    src_fp_dir: &Path,
    src_profile: &Path,
    dst_profile: &NormalizedPath,
    unit_stage: &NormalizedPath,
    leak_matcher: &PathLeakMatcher,
    target_rewrite: &TargetRewrite,
    reflink_latch: &VolumeReflinkLatch,
    counters: &AtomicSeedCounters,
) -> Result<LegacyFpStage, SoldrError> {
    let rel_dir = src_fp_dir
        .strip_prefix(src_profile)
        .map_err(|e| SoldrError::Io(io::Error::other(e.to_string())))?;
    let staged_dir = unit_stage.join(rel_dir);
    fs::create_dir_all(staged_dir.as_path())?;
    let entries = match walk_tree_entries_tolerant(src_fp_dir, None) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(LegacyFpStage::Vanished),
        Err(err) => return Err(err.into()),
    };
    for entry in &entries {
        let src_file = match entry {
            WalkedEntry::RegularFile(path) => path.as_path(),
            WalkedEntry::SafeRelSymlink { .. } | WalkedEntry::UnsafeSymlink(_) => {
                return Ok(LegacyFpStage::PathLeak);
            }
        };
        let rel = src_file
            .strip_prefix(src_profile)
            .map_err(|e| SoldrError::Io(io::Error::other(e.to_string())))?;
        let staged_path = unit_stage.join(rel);
        let is_json = src_file
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("json"));
        let policy = if is_json {
            FileTransferPolicy::RewriteText {
                leak_policy: LeakScanPolicy::AllowTargetPrefixJson,
                syntax: RewriteSyntax::JsonString,
            }
        } else {
            FileTransferPolicy::DirectKernelTransfer {
                leak_policy: LeakScanPolicy::ForbidAll,
            }
        };
        match scan_and_stage_file(
            src_file,
            staged_path.as_path(),
            policy,
            leak_matcher,
            target_rewrite,
            reflink_latch,
            counters,
        )? {
            StageFileOutcome::Staged => {}
            StageFileOutcome::PathLeak => return Ok(LegacyFpStage::PathLeak),
            StageFileOutcome::Vanished => return Ok(LegacyFpStage::Vanished),
        }
    }
    Ok(LegacyFpStage::Staged((
        staged_dir,
        dst_profile.join(rel_dir),
    )))
}

#[cfg(test)]
pub(super) fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    super::cook_sibling_seed::types::OwnedSubsliceFinder::new(needle.to_vec()).contains_in(haystack)
}

#[cfg(test)]
pub(super) fn contains_non_target_workspace_bytes(
    haystack: &[u8],
    ws: &[u8],
    target: &[u8],
) -> bool {
    let ws_aliases = super::cook_sibling_seed::types::PathAliases {
        raw: std::path::PathBuf::from(String::from_utf8_lossy(ws).into_owned()),
        canonical: std::path::PathBuf::from(String::from_utf8_lossy(ws).into_owned()),
    };
    let target_aliases = super::cook_sibling_seed::types::PathAliases {
        raw: std::path::PathBuf::from(String::from_utf8_lossy(target).into_owned()),
        canonical: std::path::PathBuf::from(String::from_utf8_lossy(target).into_owned()),
    };
    PathLeakMatcher::new(&ws_aliases, &target_aliases)
        .contains_leak_in_bytes(haystack, LeakScanPolicy::AllowTargetPrefixPlain)
}
