//! Explicit-only performance proof for #4708 (Phase-2 Snapshot Scale):
//! Proves unified parallel `reflink_tree` freeze + writable checkout (replacing
//! `attest_snapshot.rs`'s legacy serial `copy_tree_with_mode` + `set_tree_readonly`
//! walk) is substantially faster across a 400-file / 50 MiB target tree.
//!
//! Run explicitly with:
//! `soldr cargo test -p soldr-cli --test perf snapshot_scale_perf -- --ignored --test-threads=1 --nocapture`

use std::fs;
use std::path::Path;
use std::time::Instant;

use soldr_cli::cache_lib::reflink_tree::{
    materialize_tree_reflink_or_copy, publish_immutable_dir, MaterializeOptions,
};

fn seed_target_tree(root: &Path, subdirs: usize, files_per_dir: usize, file_bytes: usize) {
    let mut payload = vec![0u8; file_bytes];
    for (i, b) in payload.iter_mut().enumerate() {
        *b = ((i * 19 + (i >> 7) * 13) & 0xff) as u8;
    }
    for d in 0..subdirs {
        let dir = root.join(format!("debug/deps/c-{d:03}"));
        fs::create_dir_all(&dir).expect("mkdir");
        for f in 0..files_per_dir {
            payload[0] = (d & 0xff) as u8;
            payload[1] = (f & 0xff) as u8;
            fs::write(dir.join(format!("lib-{d:03}-{f:03}.rlib")), &payload).expect("write");
        }
    }
}

fn legacy_serial_freeze_and_checkout(src: &Path, base_dst: &Path, checkout_dst: &Path) {
    let copy_and_chmod = |from: &Path, to: &Path, readonly: bool| {
        fs::create_dir_all(to).expect("mkdir");
        for entry in kernal_api::fs::DirectoryWalk::new(from.to_path_buf()).walk() {
            let entry = entry.expect("entry");
            if entry.depth() == 0 {
                continue;
            }
            let is_dir = entry.is_directory();
            let is_file = entry.is_file();
            let abs = entry.into_path();
            let rel = abs.strip_prefix(from).expect("strip");
            let target = to.join(rel);
            if is_dir {
                fs::create_dir_all(&target).expect("mkdir");
            } else if is_file {
                if let Some(p) = target.parent() {
                    fs::create_dir_all(p).expect("mkdir parent");
                }
                fs::copy(&abs, &target).expect("serial copy");
                let mut perms = fs::metadata(&target).expect("meta").permissions();
                perms.set_readonly(readonly);
                fs::set_permissions(&target, perms).expect("chmod");
            }
        }
    };
    copy_and_chmod(src, base_dst, true);
    copy_and_chmod(base_dst, checkout_dst, false);
}

#[test]
#[ignore = "perf: explicit execution only"]
fn unified_parallel_freeze_and_checkout_beats_legacy_serial_attest_snapshot() {
    let root = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let src = root.path().join("src-target");
    // 25 dirs * 16 files * 128 KiB = 400 files (~50 MiB).
    seed_target_tree(&src, 25, 16, 128 * 1024);

    // Baseline: legacy `attest_snapshot.rs` serial copy + chmod readonly/writable pass.
    let old_base = root.path().join("old-base");
    let old_checkout = root.path().join("old-checkout");
    let old_start = Instant::now();
    legacy_serial_freeze_and_checkout(&src, &old_base, &old_checkout);
    let old_ms = old_start.elapsed().as_secs_f64() * 1000.0;

    // New: unified `publish_immutable_dir` + parallel `materialize_tree_reflink_or_copy`
    // (no `0444` read-only pass, exact ns mtimes preserved).
    let new_bases = root.path().join("new-bases");
    let new_checkout = root.path().join("new-checkout");
    let new_start = Instant::now();
    let (published, _) = publish_immutable_dir(&new_bases, "bench-key-01", |staging| {
        materialize_tree_reflink_or_copy(
            &src,
            staging,
            MaterializeOptions {
                skip_existing: false,
            },
        )?;
        Ok(())
    })
    .expect("publish base");
    let report = materialize_tree_reflink_or_copy(
        &published,
        &new_checkout,
        MaterializeOptions {
            skip_existing: false,
        },
    )
    .expect("checkout");
    let new_ms = new_start.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(report.files_materialized, 400);

    let speedup = old_ms / new_ms.max(0.001);
    eprintln!(
        "[perf #4708] attest_snapshot freeze + writable checkout (400 files / 50 MiB, reflinked={}, copied={}): \
         old serial copy+chmod = {old_ms:.2} ms, new unified parallel reflink_tree = {new_ms:.2} ms \
         ({speedup:.2}x faster)",
        report.files_reflinked, report.files_copied
    );
    assert!(
        new_ms < old_ms,
        "unified parallel freeze+checkout ({new_ms:.2} ms) must beat legacy serial copy+chmod ({old_ms:.2} ms)"
    );
}
