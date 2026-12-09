//! Explicit-only performance proof for #4707 (Git-DAG Snapshot MVP):
//! 1. Proves Plane 2 sealed-base reflink hydration (`hydrate_via_unpacked_reflink`)
//!    is significantly faster than repeated `.tar.zst` zstd+tar re-extraction
//!    (`extract_skip_existing`) across fresh worktrees.
//! 2. Proves Plane 1 parallel `materialize_tree_reflink_or_copy` is faster than
//!    serial `std::fs::copy` traversal across a multi-crate staged-v2 store.
//!
//! Run explicitly with:
//! `soldr cargo test -p soldr-cli --test perf snapshot_plane_perf -- --ignored --nocapture`

use std::fs;
use std::path::Path;
use std::time::Instant;

use soldr_cli::cache_lib::cook_archive::{
    ensure_unpacked_cook_base, extract_skip_existing, hydrate_via_unpacked_reflink,
    pack_cook_archive_at_level,
};
use soldr_cli::cache_lib::reflink_tree::{materialize_tree_reflink_or_copy, MaterializeOptions};

fn seed_realistic_tree(root: &Path, subdirs: usize, files_per_dir: usize, file_bytes: usize) {
    let mut payload = vec![0u8; file_bytes];
    for (i, b) in payload.iter_mut().enumerate() {
        // Semi-compressible deterministic bytes resembling object/rlib files.
        *b = ((i * 31 + (i >> 8) * 17) & 0xff) as u8;
    }
    for d in 0..subdirs {
        let dir = root.join(format!("deps/crate-{d:03}"));
        fs::create_dir_all(&dir).expect("mkdir");
        for f in 0..files_per_dir {
            let file = dir.join(format!("artifact-{d:03}-{f:03}.rlib"));
            payload[0] = (d & 0xff) as u8;
            payload[1] = (f & 0xff) as u8;
            fs::write(&file, &payload).expect("write artifact");
        }
    }
}

fn serial_copy_tree(src: &Path, dst: &Path) -> u64 {
    let mut count = 0u64;
    let mut stack = vec![(src.to_path_buf(), dst.to_path_buf())];
    while let Some((s, d)) = stack.pop() {
        fs::create_dir_all(&d).expect("mkdir");
        for entry in fs::read_dir(&s).expect("read_dir") {
            let entry = entry.expect("entry");
            let sp = entry.path();
            let dp = d.join(entry.file_name());
            if entry.file_type().expect("ft").is_dir() {
                stack.push((sp, dp));
            } else {
                let meta = fs::metadata(&sp).expect("meta");
                let mode = soldr_platform::fs::permissions::mode(&sp);
                fs::copy(&sp, &dp).expect("serial copy");
                soldr_platform::fs::permissions::restore_mode(&dp, mode).expect("mode");
                if let Ok(mtime) = meta.modified() {
                    let ft = zccache::core::mtime::FileTime::from_system_time(mtime);
                    zccache::core::mtime::stamp_mtime(&dp, ft).expect("mtime");
                }
                count += 1;
            }
        }
    }
    count
}

#[test]
#[ignore = "perf: explicit execution only"]
fn cook_hydrate_sealed_reflink_beats_repeated_tar_zst_extraction() {
    let root = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let src_debug = root.path().join("source/debug");
    // 20 dirs * 16 files * 128 KiB = 320 files (~40 MiB uncompressed).
    seed_realistic_tree(&src_debug, 20, 16, 128 * 1024);

    let cook_dir = root.path().join("cook");
    let packed = pack_cook_archive_at_level(&src_debug, &cook_dir, 3).expect("pack");

    // Warm sealed base once (as the first worktree does).
    ensure_unpacked_cook_base(&packed.path, &cook_dir, &packed.sha256).expect("warm base");

    const WORKTREES: usize = 3;

    // Baseline: repeated `.tar.zst` zstd+tar re-extraction into 3 fresh worktrees.
    let old_start = Instant::now();
    for i in 0..WORKTREES {
        let dst = root.path().join(format!("old-wt-{i}/target"));
        fs::create_dir_all(&dst).expect("mkdir");
        let rep = extract_skip_existing(&packed.path, &dst).expect("old extract");
        assert_eq!(rep.files_written, 320);
    }
    let old_ms = old_start.elapsed().as_secs_f64() * 1000.0;

    // New: sealed-base parallel reflink/copy hydration into 3 fresh worktrees.
    let new_start = Instant::now();
    for i in 0..WORKTREES {
        let dst = root.path().join(format!("new-wt-{i}/target"));
        fs::create_dir_all(&dst).expect("mkdir");
        let (_, rep) = hydrate_via_unpacked_reflink(&packed.path, &cook_dir, &packed.sha256, &dst)
            .expect("new hydrate");
        assert_eq!(rep.files_written, 320);
    }
    let new_ms = new_start.elapsed().as_secs_f64() * 1000.0;
    let speedup = old_ms / new_ms.max(0.001);

    eprintln!(
        "[perf #4707] Plane 2 cook_hydrate (3 worktrees x 320 files / 40 MiB): \
         old tar.zst re-extract = {old_ms:.2} ms, new sealed-base reflink = {new_ms:.2} ms \
         ({speedup:.2}x faster)"
    );
    assert!(
        new_ms < old_ms,
        "sealed-base reflink hydration ({new_ms:.2} ms) must beat repeated tar.zst extraction ({old_ms:.2} ms)"
    );
}

#[test]
#[ignore = "perf: explicit execution only"]
fn snapshot_parallel_reflink_beats_serial_copy_tree() {
    let root = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let src = root.path().join("sealed-base/zccache/artifacts/.staged-v2");
    // 25 dirs * 16 files * 128 KiB = 400 files (~50 MiB).
    seed_realistic_tree(&src, 25, 16, 128 * 1024);

    let serial_dst = root.path().join("serial-store");
    let serial_start = Instant::now();
    let serial_count = serial_copy_tree(&src, &serial_dst);
    let serial_ms = serial_start.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(serial_count, 400);

    let parallel_dst = root.path().join("parallel-store");
    let parallel_start = Instant::now();
    let report = materialize_tree_reflink_or_copy(
        &src,
        &parallel_dst,
        MaterializeOptions {
            skip_existing: false,
        },
    )
    .expect("parallel materialize");
    let parallel_ms = parallel_start.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(report.files_materialized, 400);

    let speedup = serial_ms / parallel_ms.max(0.001);
    eprintln!(
        "[perf #4707] Plane 1 snapshot materialize (400 files / 50 MiB, reflinked={}, copied={}): \
         serial copy = {serial_ms:.2} ms, parallel reflink/copy = {parallel_ms:.2} ms \
         ({speedup:.2}x faster)",
        report.files_reflinked, report.files_copied
    );
    assert!(
        parallel_ms < serial_ms,
        "parallel reflink/copy ({parallel_ms:.2} ms) must beat serial copy ({serial_ms:.2} ms)"
    );
}
