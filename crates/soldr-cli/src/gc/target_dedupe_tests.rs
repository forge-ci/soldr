use super::*;
use std::time::{Duration, SystemTime};

#[test]
fn classify_accepts_only_immutable_artifacts() {
    let c = |p: &str| classify_target_path(Path::new(p));
    assert_eq!(c("debug/deps/libfoo-abc.rlib"), Some(ArtifactClass::Deps));
    assert_eq!(c("debug/deps/libfoo-abc.rmeta"), Some(ArtifactClass::Deps));
    assert_eq!(
        c("x86_64-unknown-linux-gnu/release/deps/libfoo-abc.rlib"),
        Some(ArtifactClass::Deps)
    );
    assert_eq!(
        c("debug/build/foo-abc/out/gen.rs"),
        Some(ArtifactClass::BuildOut)
    );
    assert_eq!(
        c("aarch64-apple-darwin/debug/build/foo-abc/out/sub/lib.a"),
        Some(ArtifactClass::BuildOut)
    );
    // In-place-written or workspace-specific files are never touched.
    assert_eq!(c("debug/deps/foo-abc.d"), None);
    assert_eq!(c("debug/deps/foo-abc"), None);
    assert_eq!(c("debug/build/foo-abc/build-script-build"), None);
    assert_eq!(c("debug/build/foo-abc/output"), None);
    assert_eq!(c("debug/incremental/foo/x.rlib"), None);
    assert_eq!(c("debug/.fingerprint/foo/x.rlib"), None);
    assert_eq!(c("debug/libfoo.rlib"), None);
    assert_eq!(c("debug/deps/.hidden.rlib"), None);
}

#[test]
fn bs01_classify_accepts_build_dir_new_layout_and_lint_targets_out() {
    let c = |p: &str| classify_target_path(Path::new(p));
    // Cargo build-dir-new-layout: target/<profile>/build/<pkg>/<hash>/out/**
    assert_eq!(
        c("debug/build/libsqlite3-sys/9d3801841d6f2bfe/out/libsqlite3.a"),
        Some(ArtifactClass::BuildOut)
    );
    assert_eq!(
        c("aarch64-apple-darwin/debug/build/libsqlite3-sys/9d3801841d6f2bfe/out/sub/sqlite3.lib"),
        Some(ArtifactClass::BuildOut)
    );
    // Nested lint-targets/<lane>/...
    assert_eq!(
        c("lint-targets/clippy-x86_64/debug/build/zstd-sys/1650689f/out/libzstd.a"),
        Some(ArtifactClass::BuildOut)
    );
    assert_eq!(
        c("lint-targets/clippy-x86_64/x86_64-pc-windows-msvc/debug/build/zstd-sys/1650689f/out/zstd.lib"),
        Some(ArtifactClass::BuildOut)
    );
    // Non-out build-dir-new-layout dirs must remain excluded.
    assert_eq!(
        c("debug/build/libsqlite3-sys/9d3801841d6f2bfe/run/root-output"),
        None
    );
    assert_eq!(
        c("debug/build/libsqlite3-sys/9d3801841d6f2bfe/fingerprint/run-build-script"),
        None
    );
    assert_eq!(c("debug/build/out/9d3801841d6f2bfe/foo.a"), None);
}

fn write_old(path: &Path, bytes: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
    let old = SystemTime::now() - Duration::from_secs(10 * 86_400);
    kernal_api::fs::set_file_mtime(path, kernal_api::fs::FileTime::from_system_time(old)).unwrap();
}

fn opts(store: &Path) -> DedupeOptions {
    DedupeOptions {
        store: store.to_path_buf(),
        min_age_secs: 3600,
        min_size: 16,
        mode: DedupeMode::Apply,
    }
}

fn ino(path: &Path) -> u64 {
    identity(&std::fs::metadata(path).unwrap()).map_or(0, |id| id.index)
}

/// Hosts without inode identity (Windows) report `supported: false`.
fn host_supported() -> bool {
    identity(&std::fs::metadata(std::env::temp_dir()).unwrap()).is_some()
}

#[test]
fn identical_deps_across_worktrees_share_storage() {
    if !host_supported() {
        return;
    }
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let payload = vec![7u8; 64 * 1024];
    let a = tmp.path().join("wt-a/target");
    let b = tmp.path().join("wt-b/target");
    let rel = "debug/deps/libdep-1234.rlib";
    write_old(&a.join(rel), &payload);
    write_old(&b.join(rel), &payload);
    // Workspace-specific file with identical bytes must stay separate.
    write_old(&a.join("debug/deps/dep-1234.d"), &payload);
    write_old(&b.join("debug/deps/dep-1234.d"), &payload);
    let b_mtime = std::fs::metadata(b.join(rel)).unwrap().modified().unwrap();
    let store = tmp.path().join("store");

    let report = dedupe_targets(&[a.clone(), b.clone()], &opts(&store));

    assert!(report.supported);
    assert_eq!(report.targets_scanned, 2);
    let shared = report.files_hardlinked + report.files_reflinked;
    if shared == 0 {
        // No reflink on this volume (ext4): fast-exit after upfront probe
        // with 0 BLAKE3 hashes and 0 `cow/` directories created (Adv-2-02).
        assert_eq!(report.files_hashed, 0, "{report:?}");
        assert!(
            !store.join("cow").exists(),
            "ext4 must not create cow/ dirs"
        );
        assert_ne!(ino(&a.join(rel)), ino(&b.join(rel)));
        return;
    }
    assert_eq!(report.files_added_to_store, 1, "{report:?}");
    assert_eq!(shared, 1, "{report:?}");
    assert_eq!(report.bytes_saved, payload.len() as u64);
    assert_eq!(std::fs::read(b.join(rel)).unwrap(), payload);
    // A reflinked dependency keeps its mtime, or cargo would see every
    // dependent as stale and rebuild it.
    assert_eq!(
        std::fs::metadata(b.join(rel)).unwrap().modified().unwrap(),
        b_mtime
    );
    assert_eq!(report.files_hardlinked, 0, "{report:?}");
    assert_ne!(
        ino(&a.join("debug/deps/dep-1234.d")),
        ino(&b.join("debug/deps/dep-1234.d"))
    );

    // A second pass reuses the blob. Reflinked files have separate inodes,
    // so the pass can clone a still-eligible file against the existing blob.
    let again = dedupe_targets(&[a.clone(), b.clone()], &opts(&store));
    assert_eq!(again.files_added_to_store, 0, "{again:?}");
    assert_eq!(std::fs::read(a.join(rel)).unwrap(), payload);
    assert_eq!(std::fs::read(b.join(rel)).unwrap(), payload);
}

#[test]
fn build_script_out_is_never_hardlinked() {
    if !host_supported() {
        return;
    }
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let payload = vec![3u8; 32 * 1024];
    let a = tmp.path().join("wt-a/target");
    let b = tmp.path().join("wt-b/target");
    let rel = "debug/build/sys-abcd/out/bindings.rs";
    write_old(&a.join(rel), &payload);
    write_old(&b.join(rel), &payload);

    let report = dedupe_targets(&[a.clone(), b.clone()], &opts(&tmp.path().join("store")));

    assert_eq!(report.files_hardlinked, 0, "{report:?}");
    assert_ne!(ino(&a.join(rel)), ino(&b.join(rel)));
    // An in-place rewrite of one worktree's OUT_DIR file never leaks.
    std::fs::write(a.join(rel), b"changed").unwrap();
    assert_eq!(std::fs::read(b.join(rel)).unwrap(), payload);
}

#[test]
fn young_small_and_active_targets_are_skipped() {
    if !host_supported() {
        return;
    }
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let a = tmp.path().join("wt-a/target");
    let b = tmp.path().join("wt-b/target");
    let rel = "debug/deps/libdep-1.rlib";
    write_old(&a.join(rel), &[1u8; 4096]);
    std::fs::create_dir_all(b.join("debug/deps")).unwrap();
    std::fs::write(b.join(rel), [1u8; 4096]).unwrap(); // fresh mtime
    write_old(&a.join("debug/deps/libtiny-1.rlib"), b"tiny");
    write_old(&b.join("debug/deps/libtiny-1.rlib"), b"tiny");

    let report = dedupe_targets(&[a.clone(), b.clone()], &opts(&tmp.path().join("store")));
    assert_eq!(report.bytes_saved, 0, "{report:?}");
    assert_ne!(ino(&a.join(rel)), ino(&b.join(rel)));

    // A live cargo build (held .cargo-lock) skips the whole target.
    let c = tmp.path().join("wt-c/target");
    write_old(&c.join(rel), &[1u8; 4096]);
    let lock_path = c.join("debug/.cargo-lock");
    let lock = std::fs::File::create(&lock_path).unwrap();
    lock.lock().unwrap();
    let report = dedupe_targets(&[a, c.clone()], &opts(&tmp.path().join("store")));
    assert_eq!(report.targets_skipped_active, 1, "{report:?}");
    drop(lock);
}

#[test]
fn dry_run_reports_accurately_without_touching_files_or_phantom_savings() {
    if !host_supported() {
        return;
    }
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let a = tmp.path().join("wt-a/target");
    let b = tmp.path().join("wt-b/target");
    let rel = "debug/deps/libdep-9.rmeta";
    write_old(&a.join(rel), &[5u8; 8192]);
    write_old(&b.join(rel), &[5u8; 8192]);
    let store = tmp.path().join("store");
    let mut o = opts(&store);
    o.mode = DedupeMode::DryRun;

    // Real probe: on reflink-capable volumes reports 8192; on ext4/non-reflink
    // reports 0 phantom savings and 0 files hashed (ST-15, Adv-2-02).
    let real_cap = imp::probe_reflink_pair(&store, &a);
    let report = dedupe_targets(&[a.clone(), b.clone()], &o);
    assert!(report.dry_run);
    assert!(!store.exists(), "dry-run must never create store");
    assert_ne!(ino(&a.join(rel)), ino(&b.join(rel)));
    match real_cap {
        imp::ReflinkDomainCap::Supported => {
            assert_eq!(report.bytes_saved, 8192, "{report:?}");
            assert_eq!(report.files_reflinked, 1, "{report:?}");
        }
        imp::ReflinkDomainCap::Unsupported => {
            assert_eq!(
                report.bytes_saved, 0,
                "no phantom savings on ext4: {report:?}"
            );
            assert_eq!(report.files_reflinked, 0, "{report:?}");
            assert_eq!(report.files_hashed, 0, "{report:?}");
        }
    }

    // Deterministic simulated reflink-capable domain (including Btrfs
    // cross-subvolume) in DryRun: verifies both Deps and BuildOut report
    // exact savings without creating store.
    let build_rel = "debug/build/sys-abcd/out/gen.rs";
    write_old(&a.join(build_rel), &[6u8; 4096]);
    write_old(&b.join(build_rel), &[6u8; 4096]);
    let mut sim_supported = DedupeReport {
        dry_run: true,
        ..DedupeReport::default()
    };
    imp::run_with_probe(&[a.clone(), b.clone()], &o, &mut sim_supported, |_, _| {
        imp::ReflinkDomainCap::Supported
    });
    assert_eq!(sim_supported.bytes_saved, 8192 + 4096, "{sim_supported:?}");
    assert_eq!(sim_supported.files_reflinked, 2, "{sim_supported:?}");
    assert!(!store.exists());

    // Deterministic simulated non-reflink / cross-device domain in DryRun:
    // BOTH Deps and BuildOut must report 0 phantom savings and 0 hashes.
    let mut sim_unsupported = DedupeReport {
        dry_run: true,
        ..DedupeReport::default()
    };
    imp::run_with_probe(&[a, b], &o, &mut sim_unsupported, |_, _| {
        imp::ReflinkDomainCap::Unsupported
    });
    assert_eq!(sim_unsupported.bytes_saved, 0, "{sim_unsupported:?}");
    assert_eq!(sim_unsupported.files_reflinked, 0, "{sim_unsupported:?}");
    assert_eq!(sim_unsupported.files_hashed, 0, "{sim_unsupported:?}");
    assert!(!store.exists());
}

#[test]
fn non_reflink_apply_fast_exits_with_zero_hashes_and_zero_cow_dirs() {
    if !host_supported() {
        return;
    }
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let a = tmp.path().join("wt-a/target");
    let b = tmp.path().join("wt-b/target");
    write_old(&a.join("debug/deps/libfoo-1.rlib"), &[1u8; 16 * 1024]);
    write_old(&b.join("debug/deps/libfoo-1.rlib"), &[1u8; 16 * 1024]);
    write_old(&a.join("debug/build/foo-1/out/lib.a"), &[2u8; 16 * 1024]);
    write_old(&b.join("debug/build/foo-1/out/lib.a"), &[2u8; 16 * 1024]);
    let store = tmp.path().join("store");

    let mut report = DedupeReport::default();
    imp::run_with_probe(&[a, b], &opts(&store), &mut report, |_, _| {
        imp::ReflinkDomainCap::Unsupported
    });

    assert!(report.supported);
    assert_eq!(report.targets_scanned, 2);
    assert_eq!(report.files_examined, 0, "{report:?}");
    assert_eq!(report.files_hashed, 0, "{report:?}");
    assert_eq!(report.bytes_saved, 0, "{report:?}");
    assert!(
        !store.join("cow").exists(),
        "must not create cow/ dirs on ext4"
    );
    assert!(!store.exists(), "must not create empty store dir on ext4");
}

#[test]
fn shared_extent_stamp_is_structured_and_reboot_stable() {
    let stamp = imp::SharedExtentStamp {
        ino: 4242,
        len: 8192,
        mtime_nanos: 1_700_000_000_123_456_789,
    };
    let encoded = stamp.encode();
    assert_eq!(imp::SharedExtentStamp::parse(&encoded), Some(stamp));
    // Legacy v1 stamp with arbitrary st_dev parses cleanly and matches same
    // (ino, len, mtime_nanos) even if btrfs assigns a new st_dev on reboot.
    let legacy = "9999 4242 8192 1700000000123456789";
    assert_eq!(imp::SharedExtentStamp::parse(legacy), Some(stamp));
    assert_eq!(imp::SharedExtentStamp::parse("corrupt"), None);
}

#[test]
fn swap_error_preserves_real_io_failures_distinct_from_unsupported_reflink() {
    assert!(matches!(
        imp::SwapError::from_reflink_io(std::io::Error::from(std::io::ErrorKind::Unsupported)),
        imp::SwapError::Unsupported
    ));
    assert!(matches!(
        imp::SwapError::from_reflink_io(std::io::Error::from(std::io::ErrorKind::CrossesDevices)),
        imp::SwapError::Unsupported
    ));
    assert!(matches!(
        imp::SwapError::from_reflink_io(std::io::Error::from(std::io::ErrorKind::PermissionDenied)),
        imp::SwapError::Io(_)
    ));
}

/// soldr#4333: rustc rewrites an existing `.rmeta`/`.rlib` when it rebuilds
/// the unit. A dedupe pass used to hardlink both worktrees' copies to one
/// read-only store inode, so the next rebuild failed with EACCES.
#[test]
fn deduped_deps_stay_writable_for_a_forced_rebuild() {
    if !host_supported() {
        return;
    }
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let payload = vec![4u8; 16 * 1024];
    let a = tmp.path().join("wt-a/target");
    let b = tmp.path().join("wt-b/target");
    let rel = "debug/deps/libiroh_relay-1.rmeta";
    write_old(&a.join(rel), &payload);
    write_old(&b.join(rel), &payload);

    dedupe_targets(&[a.clone(), b.clone()], &opts(&tmp.path().join("store")));

    for target in [&a, &b] {
        let meta = std::fs::metadata(target.join(rel)).unwrap();
        assert!(!meta.permissions().readonly(), "{target:?} made read-only");
        assert_eq!(link_count(&meta), 1, "{target:?} shares an inode");
    }
    // The rebuild opens the existing output for writing, in place.
    std::fs::write(b.join(rel), b"rebuilt in wt-b").unwrap();
    assert_eq!(std::fs::read(a.join(rel)).unwrap(), payload);
}

/// A target an older soldr already hardlinked to the read-only `hard/` store
/// is detached into a private writable copy with its mtime kept; the store
/// blob's own mode is never changed, and the orphaned blob is pruned.
#[test]
fn legacy_readonly_hardlinked_deps_are_detached() {
    if !host_supported() {
        return;
    }
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let store = tmp.path().join("store");
    let a = tmp.path().join("wt-a/target");
    let rel = "debug/deps/libdep-7.rlib";
    let payload = vec![8u8; 8192];
    write_old(&a.join(rel), &payload);
    // Also add an unrelated single-link dep: on ext4 it must NOT be hashed.
    write_old(&a.join("debug/deps/libother-8.rlib"), &[9u8; 8192]);
    let mtime = std::fs::metadata(a.join(rel)).unwrap().modified().unwrap();
    let hex = {
        let mut h = kernal_api::hash::Blake3Hasher::new();
        h.update(&payload);
        h.finalize().to_hex()
    };
    let blob = store.join("hard").join(&hex[..2]).join(&hex);
    std::fs::create_dir_all(blob.parent().unwrap()).unwrap();
    let mut ro = std::fs::metadata(a.join(rel)).unwrap().permissions();
    ro.set_readonly(true);
    std::fs::set_permissions(a.join(rel), ro).unwrap();
    std::fs::hard_link(a.join(rel), &blob).unwrap();
    assert!(std::fs::write(a.join(rel), b"x").is_err() || is_root());

    let report = dedupe_targets(std::slice::from_ref(&a), &opts(&store));

    assert_eq!(report.files_unshared, 1, "{report:?}");
    let meta = std::fs::metadata(a.join(rel)).unwrap();
    assert!(!meta.permissions().readonly());
    assert_eq!(link_count(&meta), 1);
    assert_eq!(meta.modified().unwrap(), mtime);
    assert_eq!(std::fs::read(a.join(rel)).unwrap(), payload);
    assert_eq!(report.blobs_pruned, 1, "{report:?}");
    std::fs::write(a.join(rel), b"rebuilt").unwrap();
}

fn is_root() -> bool {
    crate::core::EnvKey::User.var().is_ok_and(|u| u == "root")
}

#[test]
fn orphaned_hardlink_blobs_are_pruned() {
    if !host_supported() {
        return;
    }
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let store = tmp.path().join("store");
    // A legacy blob nothing links to any more.
    write_old(&store.join("hard/ab/abcdef"), &[9u8; 8192]);

    let second = dedupe_targets(&[], &opts(&store));
    assert_eq!(second.blobs_pruned, 1, "{second:?}");
}
