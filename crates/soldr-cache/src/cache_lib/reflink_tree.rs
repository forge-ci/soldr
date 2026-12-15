//! Race-free immutable directory publication and parallel copy-on-write
//! tree materialization (soldr#4707).
//!
//! Sealed bases under `~/.soldr/cache/snapshots/bases/<key_id>/` and
//! `~/.soldr/cache/cook/unpacked/<sha256>/` are published once into a unique
//! per-process `.staging-*` directory and atomically renamed into place.
//! Sibling-won-race returns `Ok(PublishOutcome::AlreadyExisted)` without ever
//! deleting a live base (avoiding the #4685 race).
//!
//! Tree materialization walks all entries including hidden directories/files
//! (`.staged-v2`, `.cowhash-*`, `.fingerprint`), clones files in parallel with
//! copy-on-write reflinks falling back to regular copies (never hardlinks,
//! obeying #4382), restores writable permissions (`0644`/`0755`), and stamps
//! exact nanosecond mtimes.

use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use rayon::prelude::*;

/// Whether [`publish_immutable_dir`] published a fresh directory or observed
/// that an immutable base already existed (either before staging or because a
/// concurrent sibling won the rename race).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublishOutcome {
    Published,
    AlreadyExisted,
}

/// Options controlling [`materialize_tree_reflink_or_copy`].
#[derive(Debug, Clone, Copy, Default)]
pub struct MaterializeOptions {
    /// Leave already-existing destination files untouched (additive hydrate).
    pub skip_existing: bool,
}

/// Summary counters returned by [`materialize_tree_reflink_or_copy`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct MaterializeReport {
    pub files_materialized: u64,
    pub files_reflinked: u64,
    pub files_copied: u64,
    pub files_skipped: u64,
    pub dirs_created: u64,
}

/// Populate a unique `.staging-*` directory inside `parent` and atomically
/// publish it at `parent.join(final_name)`.
///
/// If `final_dir` already exists before staging or is published concurrently
/// by a sibling process/thread, returns `Ok((final_dir, PublishOutcome::AlreadyExisted))`
/// and drops only this caller's private staging directory. Never calls
/// `remove_dir_all` on `final_dir`.
pub fn publish_immutable_dir<F>(
    parent: &Path,
    final_name: &str,
    populate: F,
) -> io::Result<(PathBuf, PublishOutcome)>
where
    F: FnOnce(&Path) -> io::Result<()>,
{
    validate_single_dir_name(final_name)?;
    std::fs::create_dir_all(parent)?;
    let final_dir = parent.join(final_name);
    if final_dir.is_dir() {
        return Ok((final_dir, PublishOutcome::AlreadyExisted));
    }

    let staged = kernal_api::fs::TemporaryDirectory::in_directory(parent, ".staging-")?;
    populate(staged.path())?;
    soldr_platform::fs::permissions::restore_mode(staged.path(), Some(0o755))?;

    match kernal_api::platform::fs::replacement::rename_generation(staged.path(), &final_dir) {
        Ok(()) => {
            let _ = staged.persist();
            Ok((final_dir, PublishOutcome::Published))
        }
        Err(_) if final_dir.is_dir() => {
            drop(staged);
            Ok((final_dir, PublishOutcome::AlreadyExisted))
        }
        Err(error) => Err(error),
    }
}

/// Materialize all regular files and directories from `src` into `dst` using
/// parallel copy-on-write reflinks with regular-copy fallback.
///
/// Preserves hidden files/directories (`.staged-v2`, `.cowhash-*`,
/// `.fingerprint`), restores writable permissions (`| 0o200` so `0644`/`0755`
/// stay writable and `+x` is preserved), preserves exact nanosecond mtimes via
/// `zccache::core::mtime::stamp_mtime`, never creates hardlinks, and never
/// performs per-file `fsync`.
pub fn materialize_tree_reflink_or_copy(
    src: &Path,
    dst: &Path,
    opts: MaterializeOptions,
) -> io::Result<MaterializeReport> {
    if !src.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("materialize source directory missing: {}", src.display()),
        ));
    }

    let mut rel_dirs: Vec<PathBuf> = Vec::new();
    let mut files: Vec<(PathBuf, PathBuf)> = Vec::new();

    for entry in kernal_api::fs::DirectoryWalk::new(src.to_path_buf())
        .parallelism(kernal_api::fs::DirectoryWalkParallelism::Sequential)
        .walk()
    {
        let entry = entry.map_err(|error| io::Error::other(error.to_string()))?;
        let is_dir = entry.is_directory();
        let is_file = entry.is_file();
        let path = entry.into_path();
        let Ok(rel) = path.strip_prefix(src).map(Path::to_path_buf) else {
            continue;
        };
        if rel.as_os_str().is_empty() {
            continue;
        }
        if is_dir {
            rel_dirs.push(rel);
        } else if is_file {
            files.push((path, rel));
        }
    }

    let mut dirs_created: u64 = 0;
    if !dst.is_dir() {
        std::fs::create_dir_all(dst)?;
        dirs_created = dirs_created.saturating_add(1);
    }
    rel_dirs.sort();
    for rel_dir in &rel_dirs {
        let target_dir = dst.join(rel_dir);
        if !target_dir.is_dir() {
            std::fs::create_dir_all(&target_dir)?;
            dirs_created = dirs_created.saturating_add(1);
        }
    }

    let files_materialized = AtomicU64::new(0);
    let files_reflinked = AtomicU64::new(0);
    let files_copied = AtomicU64::new(0);
    let files_skipped = AtomicU64::new(0);
    // Once a filesystem reports that reflink is unsupported (e.g. ext4/tmpfs
    // EOPNOTSUPP), stop paying a wasted open+create+ioctl+unlink per file.
    let reflink_supported = AtomicBool::new(true);

    files
        .par_iter()
        .try_for_each(|(src_file, rel)| -> io::Result<()> {
            let target = dst.join(rel);
            if opts.skip_existing && target.exists() {
                files_skipped.fetch_add(1, Ordering::Relaxed);
                return Ok(());
            }
            if !opts.skip_existing && target.symlink_metadata().is_ok() {
                let _ = std::fs::remove_file(&target);
            }

            let meta = std::fs::metadata(src_file)?;
            let src_mode = soldr_platform::fs::permissions::mode(src_file);
            let src_mtime = meta
                .modified()
                .ok()
                .map(zccache::core::mtime::FileTime::from_system_time);

            let did_reflink = if reflink_supported.load(Ordering::Relaxed) {
                match soldr_platform::fs::reflink::reflink_file(src_file, &target) {
                    Ok(()) => {
                        files_reflinked.fetch_add(1, Ordering::Relaxed);
                        true
                    }
                    Err(_) => {
                        reflink_supported.store(false, Ordering::Relaxed);
                        false
                    }
                }
            } else {
                false
            };
            if !did_reflink {
                std::fs::copy(src_file, &target)?;
                files_copied.fetch_add(1, Ordering::Relaxed);
            }

            let writable_mode = src_mode.map(|bits| (bits & 0o777) | 0o200);
            soldr_platform::fs::permissions::restore_mode(&target, writable_mode)?;
            if let Some(mtime) = src_mtime {
                zccache::core::mtime::stamp_mtime(&target, mtime)?;
            }
            files_materialized.fetch_add(1, Ordering::Relaxed);
            Ok(())
        })?;

    Ok(MaterializeReport {
        files_materialized: files_materialized.load(Ordering::Relaxed),
        files_reflinked: files_reflinked.load(Ordering::Relaxed),
        files_copied: files_copied.load(Ordering::Relaxed),
        files_skipped: files_skipped.load(Ordering::Relaxed),
        dirs_created,
    })
}

/// Measure total regular-file bytes under `root` (including hidden files).
pub fn dir_regular_bytes(root: &Path) -> u64 {
    if !root.is_dir() {
        return 0;
    }
    let mut total = 0u64;
    for entry in kernal_api::fs::DirectoryWalk::new(root.to_path_buf())
        .parallelism(kernal_api::fs::DirectoryWalkParallelism::Sequential)
        .walk()
    {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                kernal_api::log::tracing::debug!(
                    root = %root.display(),
                    error = %error,
                    "skipping unreadable entry while measuring directory bytes"
                );
                continue;
            }
        };
        if entry.is_file() {
            if let Ok(meta) = entry.metadata() {
                total = total.saturating_add(meta.len());
            }
        }
    }
    total
}

fn validate_single_dir_name(name: &str) -> io::Result<()> {
    let mut components = Path::new(name).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(_)), None) if !name.is_empty() && !name.starts_with('.') => Ok(()),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid immutable directory name: {name:?}"),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};
    use std::time::{Duration, UNIX_EPOCH};

    #[test]
    fn concurrent_four_thread_publish_race_succeeds_without_leftover_staging() {
        let root = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let parent = root.path().join("bases");
        let barrier = Arc::new(Barrier::new(4));
        let mut handles = Vec::new();
        for tid in 0..4 {
            let parent = parent.clone();
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                publish_immutable_dir(&parent, "shared-key-01", |staging| {
                    std::fs::create_dir_all(staging.join(".staged-v2"))?;
                    std::fs::write(staging.join("manifest.json"), b"{\"ok\":true}")?;
                    std::fs::write(
                        staging.join(".staged-v2").join("output-0"),
                        format!("payload-from-winner-compatible-{tid:02}"),
                    )?;
                    Ok(())
                })
            }));
        }

        let mut published_count = 0usize;
        let mut existed_count = 0usize;
        for handle in handles {
            let (dir, outcome) = handle.join().expect("thread join").expect("publish ok");
            assert_eq!(dir, parent.join("shared-key-01"));
            match outcome {
                PublishOutcome::Published => published_count += 1,
                PublishOutcome::AlreadyExisted => existed_count += 1,
            }
        }
        assert_eq!(published_count, 1, "exactly one thread must win publish");
        assert_eq!(
            existed_count, 3,
            "three siblings must observe AlreadyExisted"
        );

        // Zero leftover `.staging-*` directories.
        let entries: Vec<String> = std::fs::read_dir(&parent)
            .expect("read parent")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["shared-key-01"]);
        assert_eq!(
            std::fs::read(parent.join("shared-key-01/manifest.json")).expect("read manifest"),
            b"{\"ok\":true}"
        );
    }

    #[test]
    fn materialize_preserves_hidden_files_ns_mtimes_and_writable_exec_modes() {
        let root = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let src = root.path().join("base");
        let dst = root.path().join("target");
        std::fs::create_dir_all(src.join(".staged-v2/nested")).expect("mkdir");
        let exe = src.join(".staged-v2/nested/build-script-build");
        let hidden = src.join(".staged-v2/.cowhash-abcd");
        std::fs::write(&exe, b"#!/bin/sh\necho ok\n").expect("write exe");
        std::fs::write(&hidden, b"digest-bytes").expect("write hidden");

        soldr_platform::fs::permissions::restore_mode(&exe, Some(0o755)).expect("chmod exe");
        soldr_platform::fs::permissions::restore_mode(&hidden, Some(0o644)).expect("chmod hidden");

        let exact_ts = UNIX_EPOCH + Duration::new(1_700_000_123, 456_789_000);
        let exact_ft = zccache::core::mtime::FileTime::from_system_time(exact_ts);
        zccache::core::mtime::stamp_mtime(&exe, exact_ft).expect("stamp exe");
        zccache::core::mtime::stamp_mtime(&hidden, exact_ft).expect("stamp hidden");

        let report = materialize_tree_reflink_or_copy(
            &src,
            &dst,
            MaterializeOptions {
                skip_existing: true,
            },
        )
        .expect("materialize");
        assert_eq!(report.files_materialized, 2);
        assert_eq!(report.files_skipped, 0);
        assert_eq!(report.files_reflinked + report.files_copied, 2);

        let dst_exe = dst.join(".staged-v2/nested/build-script-build");
        let dst_hidden = dst.join(".staged-v2/.cowhash-abcd");
        assert!(dst_exe.is_file());
        assert_eq!(std::fs::read(&dst_hidden).expect("read"), b"digest-bytes");

        if let Some(mode) = soldr_platform::fs::permissions::mode(&dst_exe) {
            assert_eq!(
                mode & 0o777,
                0o755,
                "exec + writable mode must be preserved"
            );
        }
        if let Some(mode) = soldr_platform::fs::permissions::mode(&dst_hidden) {
            assert_eq!(
                mode & 0o777,
                0o644,
                "regular writable mode must be preserved"
            );
        }

        // Exact nanosecond mtime check.
        let dst_mtime = std::fs::metadata(&dst_exe)
            .expect("meta")
            .modified()
            .expect("mtime")
            .duration_since(UNIX_EPOCH)
            .expect("since epoch");
        assert_eq!(dst_mtime.as_secs(), 1_700_000_123);
        assert_eq!(dst_mtime.subsec_nanos(), 456_789_000);

        // Mutating dst must NOT mutate sealed src (never hardlinked).
        std::fs::write(&dst_hidden, b"mutated").expect("mutate dst");
        assert_eq!(std::fs::read(&hidden).expect("read src"), b"digest-bytes");

        // Second materialize with skip_existing leaves mutated dst alone.
        let second = materialize_tree_reflink_or_copy(
            &src,
            &dst,
            MaterializeOptions {
                skip_existing: true,
            },
        )
        .expect("second materialize");
        assert_eq!(second.files_materialized, 0);
        assert_eq!(second.files_skipped, 2);
        assert_eq!(std::fs::read(&dst_hidden).expect("read dst"), b"mutated");
    }

    // soldr#4991 (same defect class as soldr#2760): DirectoryWalk::new defaults
    // to SharedPool (1s busy timeout returning ResourceBusy). Combining the
    // default pool with `.flatten()` silently returns 0 bytes under CI load.
    #[test]
    fn every_directory_walk_in_reflink_tree_avoids_shared_pool_and_flatten() {
        let full_src = include_str!("reflink_tree.rs");
        let prod_code: String = full_src
            .split("#[cfg(test)]")
            .next()
            .expect("production source before #[cfg(test)]")
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        let walkers = prod_code.matches("DirectoryWalk::new").count();
        let explicit_parallelism = prod_code
            .matches(".parallelism(kernal_api::fs::DirectoryWalkParallelism::")
            .count();
        assert!(
            walkers > 0,
            "expected at least one DirectoryWalk in reflink_tree.rs"
        );
        assert_eq!(
            walkers, explicit_parallelism,
            "every DirectoryWalk in reflink_tree.rs must select explicit parallelism \
             (found {walkers} walkers, {explicit_parallelism} explicit parallelism calls)"
        );
        let compact: String = prod_code.chars().filter(|c| !c.is_whitespace()).collect();
        assert!(
            !compact.contains(".walk().flatten()"),
            "reflink_tree.rs must not silence DirectoryWalk errors with .walk().flatten()"
        );
    }

    #[test]
    fn dir_regular_bytes_counts_regular_and_hidden_files() {
        let root = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let nested = root.path().join(".staged-v2/nested");
        std::fs::create_dir_all(&nested).expect("mkdir");
        std::fs::write(nested.join(".cowhash-abcd"), b"12345").expect("write hidden");
        std::fs::write(root.path().join("output-0"), vec![0u8; 100]).expect("write file");
        assert_eq!(dir_regular_bytes(root.path()), 105);
        assert_eq!(dir_regular_bytes(&root.path().join("missing")), 0);
    }
}
