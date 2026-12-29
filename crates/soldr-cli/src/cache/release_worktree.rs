//! `soldr cache release-worktree` / `soldr cache sweep-trash` — the
//! soldr-side fix for the Windows file-lock race documented in #710.
//!
//! On POSIX, deleting a directory with open file handles inside it
//! "just works" (`unlink(2)` survives via delete-on-close semantics).
//! On Windows, the OS refuses `unlink`/`rmdir` while any handle is
//! open, and long-lived caching daemons (zccache, rust-analyzer) hold
//! handles into the worktree's `target/` for seconds-to-minutes after
//! the build exits.
//!
//! This module implements **Tier 1 + Tier 2** of the three-tier design
//! in #710:
//!
//! 1. **Tier 1: inline recursive delete.** Try `remove_dir_all`. On
//!    POSIX this always succeeds, so the trash fallback is dead code
//!    there. On Windows it succeeds when no handles are open (the
//!    cold-teardown case).
//! 2. **Tier 2: rename-to-trash, same volume.** On Windows EACCES /
//!    EBUSY, `MoveFile` the worktree root to a per-volume trash dir
//!    (`~/.soldr/trash-<volume>/<timestamp>-<pid>/`). Per-volume is
//!    mandatory — cross-volume rename degrades to copy-delete and
//!    loses atomicity. Returns immediately; the user runs
//!    `soldr cache sweep-trash` (or future auto-GC hook) to reclaim
//!    the bytes once handles are released.
//! 3. **Tier 3: daemon-IPC release-handles** is deferred; it needs
//!    cooperation from zccache (out of repo). See #710 for the design.
//!
//! Per-volume trash is reusable from any caller that needs the same
//! escape hatch (the `clud-pr` skill being the first known user).

use crate::core::{SoldrError, SoldrPaths};
use crate::platform::fs::volume::{self, FsTopology};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TRASH_SEQ: AtomicU64 = AtomicU64::new(0);

pub use crate::cache_lib::trash_gc::sweep_trash;

/// Outcome of one `release-worktree` invocation, both for direct human
/// output and the `--json` form consumed by the `clud-pr` skill.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ReleaseOutcome {
    /// Tier 1 succeeded — the path no longer exists on disk.
    Removed { path: PathBuf },
    /// Tier 2 succeeded — the path was moved out of the way; the
    /// `trash_path` is where it lives now and is owned by the user's
    /// soldr trash directory.
    MovedToTrash {
        original: PathBuf,
        trash_path: PathBuf,
        tier1_error: String,
    },
    /// Both tiers failed. `tier1_error` and `tier2_error` are the OS
    /// error strings so the caller can decide whether to retry,
    /// surface a daemon-side fix prompt, or escalate.
    Failed {
        path: PathBuf,
        tier1_error: String,
        tier2_error: String,
    },
}

impl ReleaseOutcome {
    pub fn is_success(&self) -> bool {
        matches!(
            self,
            ReleaseOutcome::Removed { .. } | ReleaseOutcome::MovedToTrash { .. }
        )
    }
}

/// Public entry point. Resolves the path, runs Tier 1, then Tier 2 if
/// Tier 1 failed. Trash dir layout is `~/.soldr/trash-<volume>/<id>/`
/// where `<volume>` is the drive letter on Windows (`C`, `D`) or the
/// device id stringified on Unix, and `<id>` is `<unix_nanos>-<pid>`
/// (sortable + unique without pulling in a uuid crate).
pub fn release_worktree(paths: &SoldrPaths, target: &Path) -> Result<ReleaseOutcome, SoldrError> {
    let canonical_or_self = std::fs::canonicalize(target).unwrap_or_else(|_| target.to_path_buf());

    // Tier 1.
    match std::fs::remove_dir_all(&canonical_or_self) {
        Ok(()) => Ok(ReleaseOutcome::Removed {
            path: canonical_or_self,
        }),
        Err(err) if is_busy_or_permission_error(&err) => {
            // Fall through to Tier 2.
            let tier1_error = err.to_string();
            tier2_rename_to_trash(paths, &canonical_or_self, tier1_error)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            // Already gone — treat as success, no work needed.
            Ok(ReleaseOutcome::Removed {
                path: canonical_or_self,
            })
        }
        Err(err) => {
            // Some other error (read-only fs, broken symlink, etc.) —
            // don't try Tier 2, it'd just fail too. Surface.
            Err(SoldrError::Other(format!(
                "release-worktree: tier-1 remove_dir_all({}) failed: {err}",
                canonical_or_self.display()
            )))
        }
    }
}

/// True if the error is one that Tier 2 (rename-to-trash) might
/// recover from — file-in-use, sharing violation, or "permission
/// denied" that's really a Windows handle-held condition.
fn is_busy_or_permission_error(err: &std::io::Error) -> bool {
    use std::io::ErrorKind;
    matches!(
        err.kind(),
        ErrorKind::PermissionDenied | ErrorKind::Other | ErrorKind::ResourceBusy
    )
}

fn tier2_rename_to_trash(
    paths: &SoldrPaths,
    target: &Path,
    tier1_error: String,
) -> Result<ReleaseOutcome, SoldrError> {
    let root_topo = volume::topology(&paths.root);
    let target_topo = volume::topology(target);
    tier2_rename_to_trash_with_hooks(
        &paths.root,
        target,
        tier1_error,
        &root_topo,
        &target_topo,
        |src, dst| std::fs::rename(src, dst),
    )
}

/// Choose a Tier-2 trash root that lives in the same rename domain as `target`
/// (ADV1-04, soldr#5828).
///
/// When `paths_root` and `target` share a `rename(2)` domain (`same_rename_domain`,
/// i.e. same `SpacePoolId` and same `DeviceId`), reuse `paths_root/trash-<volume>`.
/// When `target` lives on a sibling btrfs subvolume (same `SpacePoolId`, distinct
/// `DeviceId`) or a different mount, placing the trash directory under `paths_root`
/// guarantees `EXDEV`, so place a sibling `.soldr-trash-<volume>` directory inside
/// `target.parent()` instead so `rename(2)` stays atomic and O(1).
fn plan_tier2_trash_root(
    paths_root: &Path,
    target: &Path,
    root_topo: &FsTopology,
    target_topo: &FsTopology,
    volume_tag: &str,
) -> PathBuf {
    if root_topo.same_rename_domain(target_topo) {
        paths_root.join(format!("trash-{volume_tag}"))
    } else if let Some(parent) = target.parent() {
        parent.join(format!(".soldr-trash-{volume_tag}"))
    } else {
        paths_root.join(format!("trash-{volume_tag}"))
    }
}

fn sibling_trash_root(target: &Path, volume_tag: &str) -> Option<PathBuf> {
    target
        .parent()
        .map(|parent| parent.join(format!(".soldr-trash-{volume_tag}")))
}

fn tier2_rename_to_trash_with_hooks<R>(
    paths_root: &Path,
    target: &Path,
    tier1_error: String,
    root_topo: &FsTopology,
    target_topo: &FsTopology,
    mut rename_fn: R,
) -> Result<ReleaseOutcome, SoldrError>
where
    R: FnMut(&Path, &Path) -> std::io::Result<()>,
{
    let volume = target_topo
        .space_pool()
        .map(|pool| pool.to_volume_key())
        .unwrap_or_else(|| volume_tag_for_path(target));
    let trash_root = plan_tier2_trash_root(paths_root, target, root_topo, target_topo, &volume);
    std::fs::create_dir_all(&trash_root).map_err(|err| {
        SoldrError::Other(format!(
            "release-worktree: could not create trash root {}: {err}",
            trash_root.display()
        ))
    })?;
    let entry_name = unique_trash_subdir_name();
    let trash_target = trash_root.join(&entry_name);

    match rename_fn(target, &trash_target) {
        Ok(()) => Ok(ReleaseOutcome::MovedToTrash {
            original: target.to_path_buf(),
            trash_path: trash_target,
            tier1_error,
        }),
        Err(err) if err.kind() == std::io::ErrorKind::CrossesDevices => {
            // Best-effort cleanup of an empty cross-domain trash root we just
            // created, then retry once inside `target.parent()` (same subvol/mount)
            // without ever degrading to recursive copy.
            let _ = std::fs::remove_dir(&trash_root);
            if let Some(fallback_root) = sibling_trash_root(target, &volume) {
                if fallback_root != trash_root && std::fs::create_dir_all(&fallback_root).is_ok() {
                    let fallback_target = fallback_root.join(&entry_name);
                    match rename_fn(target, &fallback_target) {
                        Ok(()) => {
                            return Ok(ReleaseOutcome::MovedToTrash {
                                original: target.to_path_buf(),
                                trash_path: fallback_target,
                                tier1_error,
                            });
                        }
                        Err(fallback_err) => {
                            let _ = std::fs::remove_dir(&fallback_root);
                            return Ok(ReleaseOutcome::Failed {
                                path: target.to_path_buf(),
                                tier1_error,
                                tier2_error: fallback_err.to_string(),
                            });
                        }
                    }
                }
            }
            Ok(ReleaseOutcome::Failed {
                path: target.to_path_buf(),
                tier1_error,
                tier2_error: err.to_string(),
            })
        }
        Err(err) => Ok(ReleaseOutcome::Failed {
            path: target.to_path_buf(),
            tier1_error,
            tier2_error: err.to_string(),
        }),
    }
}

/// Per-volume tag for the trash directory name. On Windows: the uppercase
/// drive letter (`C`, `D`). On Linux: the reboot-stable `SpacePoolId` key
/// (`fsid-<hex>` or numeric `st_dev`). Fall back to `default` when neither is
/// available.
fn volume_tag_for_path(path: &Path) -> String {
    volume::identity(path).unwrap_or_else(|| "default".to_string())
}

/// `<unix_nanos>-<pid>-<seq>` — sortable and unique across processes and
/// consecutive same-nanosecond calls without pulling in a uuid crate.
fn unique_trash_subdir_name() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    let seq = TRASH_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{nanos}-{pid}-{seq}")
}

pub fn run_cache_release_worktree_command(target: PathBuf, json: bool) -> Result<(), SoldrError> {
    let paths = SoldrPaths::new()?;
    let outcome = release_worktree(&paths, &target)?;
    if json {
        super::print_json(&outcome)?;
    } else {
        match &outcome {
            ReleaseOutcome::Removed { path } => {
                println!("released (tier 1: removed) {}", path.display());
            }
            ReleaseOutcome::MovedToTrash {
                original,
                trash_path,
                tier1_error,
            } => {
                println!(
                    "released (tier 2: moved to trash) {} -> {}",
                    original.display(),
                    trash_path.display()
                );
                eprintln!("  tier-1 error was: {tier1_error}");
                eprintln!("  run `soldr cache sweep-trash` later to reclaim the bytes");
            }
            ReleaseOutcome::Failed {
                path,
                tier1_error,
                tier2_error,
            } => {
                eprintln!("failed to release {}", path.display());
                eprintln!("  tier-1 error: {tier1_error}");
                eprintln!("  tier-2 error: {tier2_error}");
                return Err(SoldrError::Other(format!(
                    "release-worktree: both tiers failed for {}",
                    path.display()
                )));
            }
        }
    }
    if !outcome.is_success() {
        return Err(SoldrError::Other(
            "release-worktree: did not succeed".to_string(),
        ));
    }
    Ok(())
}

pub fn run_cache_sweep_trash_command(json: bool) -> Result<(), SoldrError> {
    let paths = SoldrPaths::new()?;
    let report = sweep_trash(&paths)?;
    if json {
        super::print_json(&report)?;
    } else {
        println!(
            "sweep-trash: removed={} retained={}",
            report.removed, report.retained
        );
        if report.retained > 0 {
            // soldr#2199: the count alone cannot distinguish "the daemon is
            // busy, try later" from "a running binary lives in here and no
            // amount of retrying will help". Print the OS errors -- they are
            // the whole diagnosis, and they were previously discarded.
            eprintln!(
                "  ({} entries retained; re-run `sweep-trash` once whatever holds them exits)",
                report.retained
            );
            for reason in &report.reasons {
                eprintln!("    {reason}");
            }
            if report.retained as usize > report.reasons.len() {
                eprintln!(
                    "    ... and {} more",
                    report.retained as usize - report.reasons.len()
                );
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use kernal_api::fs::TemporaryDirectory;

    fn paths_for_root(root: &Path) -> SoldrPaths {
        SoldrPaths::with_root(root.to_path_buf())
    }

    #[test]
    fn unique_trash_subdir_names_differ_across_consecutive_calls() {
        let a = unique_trash_subdir_name();
        // Sleep 1ns of busy work to defeat same-nanosecond collisions
        // on low-res clocks (Windows often resolves to 100ns).
        for _ in 0..1000 {
            std::hint::black_box(());
        }
        let b = unique_trash_subdir_name();
        assert_ne!(a, b, "expected unique names: a={a} b={b}");
    }

    #[test]
    fn release_worktree_tier1_removes_empty_dir() {
        let scratch = TemporaryDirectory::new().unwrap();
        let soldr_root = TemporaryDirectory::new().unwrap();
        let target = scratch.path().join("doomed");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("a.txt"), b"contents").unwrap();
        let paths = paths_for_root(soldr_root.path());

        let outcome = release_worktree(&paths, &target).unwrap();
        assert!(matches!(outcome, ReleaseOutcome::Removed { .. }));
        assert!(!target.exists());
    }

    #[test]
    fn release_worktree_tier1_treats_missing_path_as_success() {
        let scratch = TemporaryDirectory::new().unwrap();
        let soldr_root = TemporaryDirectory::new().unwrap();
        let target = scratch.path().join("never-existed");
        let paths = paths_for_root(soldr_root.path());

        let outcome = release_worktree(&paths, &target).unwrap();
        assert!(matches!(outcome, ReleaseOutcome::Removed { .. }));
    }

    #[test]
    fn sweep_trash_returns_zero_on_empty_root() {
        let soldr_root = TemporaryDirectory::new().unwrap();
        let paths = paths_for_root(soldr_root.path());
        let report = sweep_trash(&paths).unwrap();
        assert_eq!(report.removed, 0);
        assert_eq!(report.retained, 0);
    }

    #[test]
    fn sweep_trash_removes_per_volume_bucket_entries() {
        let soldr_root = TemporaryDirectory::new().unwrap();
        let bucket = soldr_root.path().join("trash-X");
        let entry_a = bucket.join("100-1");
        let entry_b = bucket.join("200-2");
        std::fs::create_dir_all(&entry_a).unwrap();
        std::fs::create_dir_all(&entry_b).unwrap();
        std::fs::write(entry_a.join("file.txt"), b"x").unwrap();
        std::fs::write(entry_b.join("file.txt"), b"y").unwrap();
        // Decoy directory that doesn't match `trash-*` should be untouched.
        let decoy = soldr_root.path().join("cache");
        std::fs::create_dir_all(&decoy).unwrap();
        std::fs::write(decoy.join("keep.txt"), b"keep").unwrap();

        let paths = paths_for_root(soldr_root.path());
        let report = sweep_trash(&paths).unwrap();
        assert_eq!(report.removed, 2);
        assert_eq!(report.retained, 0);
        assert!(!entry_a.exists());
        assert!(!entry_b.exists());
        assert!(decoy.join("keep.txt").exists());
    }

    #[test]
    fn volume_tag_for_windows_drive_letter_uppercases() {
        if crate::platform::host::facts::os() != crate::platform::host::facts::HostOs::Windows {
            return;
        }
        let p = Path::new(r"c:\Users\someone");
        let tag = volume_tag_for_path(p);
        // canonicalize will fail for a non-existent path; we fall back
        // to the input, so tag should still pick up "C".
        assert_eq!(tag, "C", "tag={tag}");
    }

    #[test]
    fn volume_tag_for_unix_returns_space_pool_key() {
        if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
            return;
        }
        let scratch = TemporaryDirectory::new().unwrap();
        let tag = volume_tag_for_path(scratch.path());
        assert!(
            tag.starts_with("fsid-") || tag.parse::<u64>().is_ok(),
            "expected fsid-<hex> or numeric device id, got {tag}"
        );
    }

    #[test]
    fn btrfs_cross_subvolume_tier2_plans_sibling_trash_root_avoiding_exdev() {
        use crate::platform::fs::volume::{DeviceId, SpacePoolId};
        let shared_pool = SpacePoolId::FsId(0xdead_beef_0000_0001);
        let root_topo = FsTopology::CheckpointingBtrfs {
            pool: shared_pool.clone(),
            dev: DeviceId::new(40),
        };
        let worktree_topo = FsTopology::CheckpointingBtrfs {
            pool: shared_pool.clone(),
            dev: DeviceId::new(41),
        };
        let same_subvol_topo = FsTopology::CheckpointingBtrfs {
            pool: shared_pool,
            dev: DeviceId::new(40),
        };

        let soldr_root = Path::new("/home/user/.soldr");
        let target = Path::new("/work/wt1/target");
        let tag = "fsid-deadbeef00000001";

        assert_eq!(
            plan_tier2_trash_root(soldr_root, target, &root_topo, &same_subvol_topo, tag),
            soldr_root.join(format!("trash-{tag}")),
            "same subvolume uses paths.root/trash-<tag>"
        );
        assert_eq!(
            plan_tier2_trash_root(soldr_root, target, &root_topo, &worktree_topo, tag),
            Path::new("/work/wt1").join(format!(".soldr-trash-{tag}")),
            "sibling btrfs subvolume must stage trash on target's own subvolume to avoid EXDEV"
        );
    }

    #[test]
    fn tier2_recovers_from_runtime_exdev_by_renaming_into_sibling_trash() {
        use crate::platform::fs::volume::{DeviceId, SpacePoolId};
        let scratch = TemporaryDirectory::new().unwrap();
        let soldr_root = scratch.path().join("soldr");
        let work_parent = scratch.path().join("work");
        let target = work_parent.join("target");
        std::fs::create_dir_all(&soldr_root).unwrap();
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("artifact.o"), b"obj").unwrap();

        // Simulate same_rename_domain initially returning true (e.g., bind mount
        // sharing dev/pool), while the kernel returns EXDEV on rename into soldr_root.
        let topo = FsTopology::NonCheckpointing {
            magic: 0xEF53,
            pool: SpacePoolId::FsId(0x1234),
            dev: DeviceId::new(7),
        };
        let outcome = tier2_rename_to_trash_with_hooks(
            &soldr_root,
            &target,
            "busy".into(),
            &topo,
            &topo,
            |src, dst| {
                if dst.starts_with(&soldr_root) {
                    Err(std::io::Error::from(std::io::ErrorKind::CrossesDevices))
                } else {
                    std::fs::rename(src, dst)
                }
            },
        )
        .unwrap();

        match outcome {
            ReleaseOutcome::MovedToTrash {
                original,
                trash_path,
                ..
            } => {
                assert_eq!(original, target);
                assert!(
                    trash_path.starts_with(&work_parent),
                    "EXDEV fallback must place trash under target's parent: {}",
                    trash_path.display()
                );
                assert!(trash_path.join("artifact.o").is_file());
                assert!(!target.exists());
            }
            other @ ReleaseOutcome::Removed { .. } | other @ ReleaseOutcome::Failed { .. } => {
                panic!("expected MovedToTrash after EXDEV fallback, got {other:?}")
            }
        }
    }

    #[test]
    fn release_outcome_is_success_for_removed_and_moved() {
        assert!(ReleaseOutcome::Removed {
            path: PathBuf::from("/x"),
        }
        .is_success());
        assert!(ReleaseOutcome::MovedToTrash {
            original: PathBuf::from("/x"),
            trash_path: PathBuf::from("/y"),
            tier1_error: "busy".to_string(),
        }
        .is_success());
        assert!(!ReleaseOutcome::Failed {
            path: PathBuf::from("/x"),
            tier1_error: "busy".to_string(),
            tier2_error: "busy".to_string(),
        }
        .is_success());
    }
}
