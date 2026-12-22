use super::*;
use kernal_api::fs::TemporaryDirectory;

fn fixed_now() -> i64 {
    1_700_000_000
}

/// Create a directory symlink, or return false when the platform/session
/// cannot make one. Windows needs Developer Mode or elevation, so the
/// symlink tests self-skip rather than failing on an unprivileged box.
fn try_symlink_dir(src: &std::path::Path, dst: &std::path::Path) -> bool {
    crate::platform::fs::links::create(&src.to_string_lossy(), dst, true).is_ok()
}

#[test]
fn directory_size_does_not_follow_a_symlink_cycle() {
    // Before #1662 the per-entry check used `DirEntry::metadata`, which
    // follows the link, so `is_symlink()` never fired and this recursed
    // until the stack blew.
    let root = TemporaryDirectory::new().expect("tempdir");
    let inner = root.path().join("inner");
    std::fs::create_dir_all(&inner).expect("mkdir");
    std::fs::write(inner.join("real.bin"), b"0123456789").expect("write");

    if !try_symlink_dir(root.path(), &inner.join("loop")) {
        eprintln!("skipping: cannot create directory symlinks here");
        return;
    }

    // The assertion is that this terminates at all; the size must also
    // count only the one real file, not the cycle's repeats.
    assert_eq!(directory_size(root.path()), 10);
}

#[test]
fn directory_size_ignores_a_symlink_pointing_outside_the_tree() {
    let root = TemporaryDirectory::new().expect("tempdir");
    let outside = TemporaryDirectory::new().expect("tempdir");
    std::fs::write(outside.path().join("huge.bin"), vec![0u8; 4096]).expect("write");
    std::fs::write(root.path().join("small.bin"), b"abc").expect("write");

    if !try_symlink_dir(outside.path(), &root.path().join("escape")) {
        eprintln!("skipping: cannot create directory symlinks here");
        return;
    }

    // Only `small.bin`. Counting the linked-in tree would make an
    // unrelated directory look like it belonged to this target.
    assert_eq!(directory_size(root.path()), 3);
}

#[test]
fn directory_size_and_files_is_symlink_safe() {
    let root = TemporaryDirectory::new().expect("tempdir");
    let inner = root.path().join("inner");
    std::fs::create_dir_all(&inner).expect("mkdir");
    std::fs::write(inner.join("a.bin"), b"12345").expect("write");

    if !try_symlink_dir(root.path(), &inner.join("loop")) {
        eprintln!("skipping: cannot create directory symlinks here");
        return;
    }

    let (bytes, files) = directory_size_and_files(root.path());
    assert_eq!((bytes, files), (5, 1));
}

#[test]
fn upsert_is_idempotent_and_updates_timestamp() {
    let registry = TargetRegistry::open_in_memory().unwrap();
    let path = PathBuf::from("/tmp/repo/target");
    registry.upsert_with_time(&path, 100).unwrap();
    registry.upsert_with_time(&path, 200).unwrap();
    registry.upsert_with_time(&path, 200).unwrap();

    let row = registry.get(&path).unwrap().unwrap();
    assert_eq!(row.last_used, 200);
    assert_eq!(registry.len().unwrap(), 1);
}

#[test]
fn list_returns_all_rows_sorted() {
    let registry = TargetRegistry::open_in_memory().unwrap();
    registry
        .upsert_with_time(Path::new("/a/target"), 300)
        .unwrap();
    registry
        .upsert_with_time(Path::new("/b/target"), 100)
        .unwrap();
    registry
        .upsert_with_time(Path::new("/c/target"), 200)
        .unwrap();

    let rows = registry.list().unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0].path, PathBuf::from("/b/target"));
    assert_eq!(rows[1].path, PathBuf::from("/c/target"));
    assert_eq!(rows[2].path, PathBuf::from("/a/target"));
}

#[test]
fn remove_deletes_row() {
    let registry = TargetRegistry::open_in_memory().unwrap();
    let path = PathBuf::from("/tmp/repo/target");
    registry.upsert_with_time(&path, 100).unwrap();
    assert!(registry.remove(&path).unwrap());
    assert!(!registry.remove(&path).unwrap());
    assert_eq!(registry.len().unwrap(), 0);
}

#[test]
fn remove_many_batches_deletes_and_counts_hits() {
    let registry = TargetRegistry::open_in_memory().unwrap();
    let a = PathBuf::from("/tmp/a/target");
    let b = PathBuf::from("/tmp/b/target");
    let c = PathBuf::from("/tmp/c/target");
    let ghost = PathBuf::from("/tmp/ghost/target");
    registry.upsert_with_time(&a, 10).unwrap();
    registry.upsert_with_time(&b, 20).unwrap();
    registry.upsert_with_time(&c, 30).unwrap();

    let removed = registry
        .remove_many(&[a.clone(), ghost.clone(), b.clone()])
        .unwrap();
    assert_eq!(removed, 2);
    assert!(registry.get(&a).unwrap().is_none());
    assert!(registry.get(&b).unwrap().is_none());
    assert!(registry.get(&c).unwrap().is_some());
    assert!(registry.get(&ghost).unwrap().is_none());
}

#[test]
fn remove_many_on_empty_input_is_a_noop() {
    let registry = TargetRegistry::open_in_memory().unwrap();
    let path = PathBuf::from("/tmp/keep/target");
    registry.upsert_with_time(&path, 5).unwrap();
    assert_eq!(registry.remove_many(&[]).unwrap(), 0);
    assert!(registry.get(&path).unwrap().is_some());
}

#[test]
fn open_persists_to_disk() {
    let dir = TemporaryDirectory::new().unwrap();
    let db_path = dir.path().join("targets.sqlite3");
    {
        let registry = TargetRegistry::open(&db_path).unwrap();
        registry
            .upsert_with_time(Path::new("/tmp/persisted/target"), 555)
            .unwrap();
    }
    let registry = TargetRegistry::open(&db_path).unwrap();
    let row = registry
        .get(Path::new("/tmp/persisted/target"))
        .unwrap()
        .unwrap();
    assert_eq!(row.last_used, 555);
}

#[test]
fn open_in_memory_uses_isolated_sqlite_backend() {
    let first = TargetRegistry::open_in_memory().unwrap();
    let second = TargetRegistry::open_in_memory().unwrap();
    first
        .upsert_with_time(Path::new("/tmp/first/target"), 10)
        .unwrap();

    assert_eq!(first.len().unwrap(), 1);
    assert!(second.is_empty().unwrap());
}

#[test]
fn human_size_formats_units() {
    assert_eq!(human_size(0), "0 B");
    assert_eq!(human_size(512), "512 B");
    assert_eq!(human_size(1024), "1.0 KB");
    assert_eq!(human_size(1024 * 1024), "1.0 MB");
    assert_eq!(human_size(2u64 * 1024 * 1024 * 1024), "2.0 GB");
}

#[test]
fn human_age_formats_days_and_hours() {
    assert_eq!(human_age(0), "0h0m");
    assert_eq!(human_age(3600), "1h0m");
    assert_eq!(human_age(86_400), "1d0h");
    assert_eq!(human_age(86_400 * 3 + 3600 * 4), "3d4h");
}

#[test]
fn directory_size_sums_files() {
    let dir = TemporaryDirectory::new().unwrap();
    std::fs::write(dir.path().join("a.txt"), b"hello").unwrap();
    std::fs::write(dir.path().join("b.bin"), vec![0u8; 1024]).unwrap();
    let nested = dir.path().join("sub");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::write(nested.join("c.bin"), vec![0u8; 256]).unwrap();
    assert_eq!(directory_size(dir.path()), 5 + 1024 + 256);
}

#[test]
fn resolve_target_dir_picks_the_nearest_of_nested_targets() {
    // #1671: the walk runs inner -> outer and used to keep overwriting,
    // so it returned the OUTERMOST match. GC would then treat the
    // enclosing repository as the target directory.
    let path = PathBuf::from("/home/user/target/repo/target/debug/deps/foo-abcdef");
    let target = resolve_target_dir_from_descendant(&path).unwrap();
    assert_eq!(target, PathBuf::from("/home/user/target/repo/target"));
}

#[test]
fn resolve_target_dir_handles_three_levels_of_nesting() {
    let path = PathBuf::from("/t/target/a/target/b/target/debug/deps/x");
    let target = resolve_target_dir_from_descendant(&path).unwrap();
    assert_eq!(target, PathBuf::from("/t/target/a/target/b/target"));
}

#[test]
fn with_relative_env_resolves_against_cwd() {
    let tmp = TemporaryDirectory::new().unwrap();
    let deps = tmp.path().join("out/debug/deps");
    std::fs::create_dir_all(&deps).unwrap();
    std::fs::write(tmp.path().join("out/CACHEDIR.TAG"), "x").unwrap();
    let want = std::fs::canonicalize(tmp.path().join("out")).unwrap();
    let args = vec!["--out-dir".to_string(), deps.to_string_lossy().to_string()];
    let got = resolve_workspace_target_dir_with(
        &args,
        Some(std::ffi::OsStr::new("out")),
        Some(tmp.path()),
    );
    assert_eq!(got, Some(want.clone()));
    let rel = vec!["--out-dir".to_string(), "out/debug/deps".to_string()];
    let got = resolve_workspace_target_dir_with(&rel, None, Some(tmp.path()));
    assert_eq!(got, Some(want));
}

#[test]
fn with_no_env_finds_marked_non_target_name() {
    let tmp = TemporaryDirectory::new().unwrap();
    let deps = tmp.path().join("build/debug/deps");
    std::fs::create_dir_all(&deps).unwrap();
    std::fs::write(tmp.path().join("build/CACHEDIR.TAG"), "x").unwrap();
    let want = std::fs::canonicalize(tmp.path().join("build")).unwrap();
    let args = vec!["--out-dir".to_string(), deps.to_string_lossy().to_string()];
    assert_eq!(
        resolve_workspace_target_dir_with(&args, None, None),
        Some(want)
    );
}

#[test]
fn with_no_markers_and_no_target_is_none() {
    let tmp = TemporaryDirectory::new().unwrap();
    let d = tmp.path().join("a/b/c");
    std::fs::create_dir_all(&d).unwrap();
    let args = vec!["--out-dir".to_string(), d.to_string_lossy().to_string()];
    assert_eq!(resolve_workspace_target_dir_with(&args, None, None), None);
}

#[test]
fn with_target_named_dir_and_absolute_env() {
    let tmp = TemporaryDirectory::new().unwrap();
    let deps = tmp.path().join("target/debug/deps");
    std::fs::create_dir_all(&deps).unwrap();
    let args = vec!["--out-dir".to_string(), deps.to_string_lossy().to_string()];
    let want = std::fs::canonicalize(tmp.path().join("target")).unwrap();
    assert_eq!(
        resolve_workspace_target_dir_with(&args, None, None),
        Some(want)
    );
    let abs = tmp.path().join("target");
    let env = abs.as_os_str();
    let other = TemporaryDirectory::new().unwrap();
    let got = resolve_workspace_target_dir_with(&args, Some(env), Some(other.path()));
    assert_eq!(got, Some(std::fs::canonicalize(&abs).unwrap()));
}

#[test]
fn looks_like_cargo_target_requires_a_marker() {
    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let impostor = dir.path().join("target");
    std::fs::create_dir_all(&impostor).expect("mkdir");
    assert!(
        !looks_like_cargo_target(&impostor),
        "a bare directory named `target` is not a cargo target"
    );

    std::fs::create_dir_all(impostor.join("debug")).expect("mkdir");
    assert!(
        looks_like_cargo_target(&impostor),
        "a profile directory is a cargo marker"
    );
}

#[test]
fn resolve_target_dir_walks_up_to_target_boundary() {
    let path = PathBuf::from("/home/user/repo/target/debug/deps/foo-abcdef");
    let target = resolve_target_dir_from_descendant(&path).unwrap();
    assert_eq!(target, PathBuf::from("/home/user/repo/target"));
}

#[test]
fn resolve_target_dir_returns_none_when_no_target_ancestor() {
    let path = PathBuf::from("/home/user/some/other/dir");
    assert!(resolve_target_dir_from_descendant(&path).is_none());
}

#[test]
fn extract_flag_value_handles_space_and_equals_forms() {
    let args: Vec<String> = vec![
        "--crate-name".into(),
        "foo".into(),
        "--out-dir".into(),
        "/tmp/repo/target/debug/deps".into(),
    ];
    assert_eq!(
        extract_flag_value(&args, "--out-dir"),
        Some("/tmp/repo/target/debug/deps".into())
    );

    let args2: Vec<String> = vec!["--out-dir=/tmp/repo/target/debug/deps".into()];
    assert_eq!(
        extract_flag_value(&args2, "--out-dir"),
        Some("/tmp/repo/target/debug/deps".into())
    );
}

#[test]
fn allowlist_guard_short_circuits_outside_dev_roots() {
    let dir = TemporaryDirectory::new().unwrap();
    let target_dir = dir.path().join("repo").join("target");
    std::fs::create_dir_all(&target_dir).unwrap();
    let workspace = target_dir.parent().unwrap().to_path_buf();
    // No dev_roots configured => everything is rejected.
    let outcome = evaluate_safety_guards(
        &target_dir,
        &workspace,
        &[],
        DEFAULT_STALE_AGE_SECONDS,
        fixed_now(),
    );
    assert!(matches!(outcome, GuardOutcome::Skipped(_)));
}

#[test]
fn allowlist_guard_passes_when_target_is_under_root() {
    let dir = TemporaryDirectory::new().unwrap();
    let target_dir = dir.path().join("repo").join("target");
    std::fs::create_dir_all(&target_dir).unwrap();
    let workspace = target_dir.parent().unwrap().to_path_buf();

    let outcome = evaluate_safety_guards(
        &target_dir,
        &workspace,
        &[dir.path().to_path_buf()],
        DEFAULT_STALE_AGE_SECONDS,
        fixed_now(),
    );
    assert_eq!(outcome, GuardOutcome::Eligible);
}

#[test]
fn cargo_build_lock_skips_candidate() {
    let dir = TemporaryDirectory::new().unwrap();
    let target_dir = dir.path().join("repo").join("target");
    std::fs::create_dir_all(&target_dir).unwrap();
    let workspace = target_dir.parent().unwrap().to_path_buf();
    let cargo_lock = std::fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(target_dir.join(".cargo-lock"))
        .unwrap();
    let _guard = kernal_api::platform::fs::try_lock_exclusive(&cargo_lock).unwrap();

    let outcome = evaluate_safety_guards(
        &target_dir,
        &workspace,
        &[dir.path().to_path_buf()],
        DEFAULT_STALE_AGE_SECONDS,
        fixed_now(),
    );
    match outcome {
        GuardOutcome::Skipped(reason) => assert!(reason.contains("cargo build lock")),
        _ => panic!("expected skip"),
    }
}

#[test]
fn fresh_cargo_lock_skips_candidate() {
    let dir = TemporaryDirectory::new().unwrap();
    let target_dir = dir.path().join("repo").join("target");
    std::fs::create_dir_all(&target_dir).unwrap();
    let workspace = target_dir.parent().unwrap().to_path_buf();
    // Cargo.lock that is mtime "now" — newer than the threshold.
    std::fs::write(workspace.join("Cargo.lock"), b"").unwrap();

    let outcome = evaluate_safety_guards(
        &target_dir,
        &workspace,
        &[dir.path().to_path_buf()],
        DEFAULT_STALE_AGE_SECONDS,
        current_unix_seconds().unwrap(),
    );
    match outcome {
        GuardOutcome::Skipped(reason) => assert!(reason.contains("Cargo.lock modified")),
        _ => panic!("expected skip"),
    }
}

#[test]
fn workspace_root_is_target_parent() {
    let target = PathBuf::from("/home/me/repo/target");
    assert_eq!(
        workspace_root_for_target(&target),
        PathBuf::from("/home/me/repo")
    );
}

#[test]
fn verbatim_and_plain_windows_paths_collapse_to_one_row() {
    // soldr#2700: `std::fs::canonicalize` hands back `\\?\C:\...` on
    // Windows while the cargo front door records `C:\...`. Before
    // normalization the registry held both, double-counting the
    // directory's size and letting a delete of one form leave the
    // other claiming the target is still live.
    let registry = TargetRegistry::open_in_memory().unwrap();
    registry
        .upsert_with_time(Path::new(r"C:\Users\dev\proj\target"), 100)
        .unwrap();
    registry
        .upsert_with_time(Path::new(r"\\?\C:\Users\dev\proj\target"), 200)
        .unwrap();

    let rows = registry.list().unwrap();
    assert_eq!(rows.len(), 1, "expected one row, got {rows:?}");
    assert_eq!(rows[0].path, PathBuf::from(r"C:\Users\dev\proj\target"));
    assert_eq!(rows[0].last_used, 200, "later touch should win");
}

#[test]
fn verbatim_path_is_readable_and_removable_through_the_plain_key() {
    // The normalization has to apply to every accessor, not just
    // upsert -- otherwise a row written one way is unreachable the
    // other way and `dropped_missing` can never clear it.
    let registry = TargetRegistry::open_in_memory().unwrap();
    registry
        .upsert_with_time(Path::new(r"\\?\C:\Users\dev\proj\target"), 55)
        .unwrap();

    let found = registry
        .get(Path::new(r"C:\Users\dev\proj\target"))
        .unwrap()
        .expect("row should be reachable via the plain form");
    assert_eq!(found.last_used, 55);
    assert!(registry
        .remove(Path::new(r"\\?\C:\Users\dev\proj\target"))
        .unwrap());
    assert!(registry.list().unwrap().is_empty());
}

#[test]
fn strip_verbatim_prefix_leaves_unc_and_plain_paths_alone() {
    // `\\?\UNC\server\share` does not become `\\server\share` by
    // dropping the prefix, so rewriting it would yield a path that
    // resolves to nothing. Leave it exactly as it came in.
    assert_eq!(
        strip_verbatim_prefix(r"\\?\UNC\server\share\target"),
        r"\\?\UNC\server\share\target"
    );
    assert_eq!(
        strip_verbatim_prefix(r"C:\plain\target"),
        r"C:\plain\target"
    );
    assert_eq!(
        strip_verbatim_prefix("/unix/style/target"),
        "/unix/style/target"
    );
    assert_eq!(strip_verbatim_prefix(r"\\?\D:\x"), r"D:\x");
}

#[test]
fn upsert_many_batches_and_concurrent_upserts_succeed_without_sqlite_busy() {
    let dir = TemporaryDirectory::new().unwrap();
    let db_path = dir.path().join("targets.sqlite3");

    // Verify batch upsert semantics first.
    let reg = TargetRegistry::open(&db_path).unwrap();
    assert_eq!(reg.upsert_many(&[]).unwrap(), 0);
    let initial = vec![
        (PathBuf::from("/tmp/batch-a/target"), 10),
        (PathBuf::from("/tmp/batch-b/target"), 20),
    ];
    assert_eq!(reg.upsert_many(&initial).unwrap(), 2);
    assert_eq!(
        reg.get(Path::new("/tmp/batch-a/target"))
            .unwrap()
            .unwrap()
            .last_used,
        10
    );
    drop(reg);

    // Concurrent multi-thread opens + batched upserts on the same WAL store
    // must all succeed without spurious SQLITE_BUSY errors.
    let threads: Vec<_> = (0..8_usize)
        .map(|worker| {
            let db_path = db_path.clone();
            std::thread::spawn(move || {
                let reg = TargetRegistry::open(&db_path).expect("concurrent open");
                let path = PathBuf::from(format!("/tmp/concurrent-{worker}/target"));
                for round in 0..10_i64 {
                    reg.upsert_many(&[(path.clone(), 1000 + round)])
                        .expect("concurrent upsert_many must not hit SQLITE_BUSY");
                }
            })
        })
        .collect();
    for handle in threads {
        handle.join().expect("worker thread must not panic");
    }

    let reg = TargetRegistry::open(&db_path).unwrap();
    for worker in 0..8_usize {
        let path = PathBuf::from(format!("/tmp/concurrent-{worker}/target"));
        assert_eq!(reg.get(&path).unwrap().unwrap().last_used, 1009);
    }
}
