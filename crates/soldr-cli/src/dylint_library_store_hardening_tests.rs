//! RED -> GREEN regression tests for #5832 (`ADV5-01`, `ADV5-04`, `ADV5-05`,
//! `ADV5-06`, `ADV5-07`, `ST-13`, `ST-14`, `ST-19`).

use super::*;
use std::time::Duration;

fn write_test_lint(root: &Path, pkg: &str, body: &str) {
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        format!(
            "[package]\nname = {pkg:?}\nversion = \"0.1.0\"\nedition = \"2021\"\n\
             [lib]\ncrate-type = [\"cdylib\"]\n"
        ),
    )
    .unwrap();
    std::fs::write(root.join("src/lib.rs"), body).unwrap();
}

/// ADV5-01 RED -> GREEN: if an external process unlinks `.locks/<key>.lock`
/// while a holder holds it and a waiter is blocked on it, the waiter MUST
/// detect the `(st_dev, st_ino)` mismatch and re-acquire the live path inode
/// so a third contender cannot split-brain onto a fresh inode simultaneously.
#[test]
fn adv5_01_lock_key_detects_unlinked_inode_and_prevents_split_brain() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let store = tmp.path().join("nightly-host-deadbeef00000001");
    std::fs::create_dir_all(&store).unwrap();

    let holder = gc::lock_key(&store).unwrap();
    let lock_path = holder.lock_path().to_path_buf();
    assert!(lock_path.is_file());

    let store_for_waiter = store.clone();
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (acquired_tx, acquired_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();

    let waiter = std::thread::spawn(move || {
        started_tx.send(()).unwrap();
        let guard = gc::lock_key(&store_for_waiter).unwrap();
        acquired_tx.send(()).unwrap();
        release_rx.recv().unwrap();
        drop(guard);
    });

    started_rx.recv().unwrap();
    std::thread::sleep(Duration::from_millis(100));

    // Simulate an external GC unlinking the live lockfile while waiter blocks
    // on the old inode (on Unix this unlinks the path while holder's fd stays live).
    if std::fs::remove_file(&lock_path).is_ok() {
        drop(holder);
        acquired_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("waiter must re-acquire the live inode after unlink");

        // Split-brain check: a third contender opening `.locks/<key>.lock`
        // MUST see the lock as busy, NOT acquire a parallel lock!
        assert!(
            gc::try_lock_key(&store).unwrap().is_none(),
            "ADV5-01: third contender must NOT acquire split-brain lock while waiter holds live inode"
        );
        release_tx.send(()).unwrap();
        waiter.join().unwrap();
        assert!(
            gc::try_lock_key(&store).unwrap().is_some(),
            "lock must become available once waiter drops"
        );
    } else {
        drop(holder);
        acquired_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        release_tx.send(()).unwrap();
        waiter.join().unwrap();
    }
}

/// ADV5-01: `gc::prune` must NEVER unlink `.locks/<key>.lock` even when
/// evicting an expired closure store.
#[test]
fn adv5_01_gc_prune_preserves_lockfile_inode() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let root = tmp.path().canonicalize().unwrap().join("store");
    let key = root.join("nightly-host-0000000000000001");
    let target = tmp.path().join("target");
    if link_libraries_dir(&target, &key).is_err() {
        return;
    }
    let lock = gc::lock_key(&key).unwrap();
    let lock_path = lock.lock_path().to_path_buf();
    gc::register_link(&target, &key, &lock).unwrap();
    drop(lock);
    kernal_api::fs::set_file_mtime(
        &key.join(".last-used"),
        kernal_api::fs::FileTime::from_unix_time(100, 0),
    )
    .unwrap();
    crate::platform::fs::links::remove(&target.join("dylint/libraries")).unwrap();

    let removed = gc::prune(&root, 0, false).unwrap().unwrap();
    assert_eq!(removed, vec![key]);
    assert!(
        lock_path.is_file(),
        "ADV5-01: gc::prune must never unlink live .locks/<key>.lock"
    );
}

/// ADV5-04 RED -> GREEN: `ExclusiveKeyLock::downgrade_shared` transitions
/// directly to `SharedKeyLock` so exclusive contenders stay blocked while
/// shared readers may enter concurrently.
#[test]
fn adv5_04_downgrade_shared_blocks_exclusive_and_allows_concurrent_readers() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let store = tmp.path().join("nightly-host-downgrade00000001");
    std::fs::create_dir_all(&store).unwrap();

    let exclusive = gc::lock_key(&store).unwrap();
    assert!(gc::try_lock_key_shared(&store).unwrap().is_none());

    let shared = exclusive.downgrade_shared().unwrap();
    assert!(
        gc::try_lock_key(&store).unwrap().is_none(),
        "exclusive contender must remain excluded after downgrade_shared"
    );
    let second_reader = gc::try_lock_key_shared(&store).unwrap();
    assert!(
        second_reader.is_some(),
        "concurrent shared reader must be permitted after downgrade_shared"
    );
    drop(second_reader);
    drop(shared);
    assert!(gc::try_lock_key(&store).unwrap().is_some());
}

/// ADV5-04 RED -> GREEN: concurrent nested `cargo build` children under a
/// parent holding `exclusive-store` must still serialize via `.nested-build.lock`
/// instead of racing on `<store>/shared`.
#[test]
fn adv5_04_concurrent_nested_builds_under_parent_exclusive_store_serialize() {
    let _env_guard = crate::TEST_PROCESS_ENV_LOCK.lock();
    let _clear_marker = crate::EnvVarGuard::remove(crate::core::EnvKey::DylintBuildingLibraries);

    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = crate::core::SoldrPaths::with_root(tmp.path().join("soldr"));
    let store = paths
        .root
        .join("dylint/libraries/nightly-2026-11-13-x86_64-unknown-linux-gnu-5832583258325832");
    let wt = tmp.path().join("wt");
    let lint_a = wt.join("dylints/nested_a");
    write_test_lint(&lint_a, "nested_a", "// a\n");
    let target = wt.join("target");
    if link_libraries_dir(&target, &store).is_err() {
        return;
    }
    let store_lock = gc::lock_key(&store).unwrap();
    seed::record_libraries(&store, &[PathBuf::from("dylints/nested_a")], &store_lock).unwrap();

    let lease = LibraryStoreKeyLease {
        mode: KeyLeaseMode::Publisher {
            lock: store_lock,
            pending_stamps: Vec::new(),
        },
        libraries: 1,
        store: store.clone(),
    };
    let mut parent_cmd = std::process::Command::new("cargo");
    let handoff = LeaseHandoff::start(lease, &mut parent_cmd);
    let signal = parent_cmd
        .get_envs()
        .find(|(k, _)| *k == crate::core::EnvKey::SoldrDylintLibraryHandoff.name())
        .and_then(|(_, v)| v)
        .map(PathBuf::from)
        .unwrap();
    let _handoff_env =
        crate::EnvVarGuard::set(crate::core::EnvKey::SoldrDylintLibraryHandoff, &signal);

    let args = vec![
        "build".into(),
        "--release".into(),
        "--manifest-path".into(),
        lint_a.join("Cargo.toml").to_string_lossy().into_owned(),
        "--target-dir".into(),
        target
            .join("dylint/libraries/nested_a-1111111111111111")
            .to_string_lossy()
            .into_owned(),
    ];
    let (_, guard_1) = prepare_nested_library_build(&paths, &args, true)
        .expect("first nested build must acquire nested-build sub-lock");

    let paths_2 = crate::core::SoldrPaths::with_root(tmp.path().join("soldr"));
    let args_2 = args.clone();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let waiter = std::thread::spawn(move || {
        ready_tx.send(()).unwrap();
        let start = std::time::Instant::now();
        let (_, guard_2) = prepare_nested_library_build(&paths_2, &args_2, true)
            .expect("second nested build must proceed once first drops");
        drop(guard_2);
        start.elapsed()
    });
    ready_rx.recv().unwrap();
    std::thread::sleep(Duration::from_millis(200));
    assert!(
        !waiter.is_finished(),
        "ADV5-04: concurrent nested build under parent exclusive-store must wait on sub-lock"
    );
    drop(guard_1);
    let waited = waiter.join().unwrap();
    assert!(waited >= Duration::from_millis(120), "waited {waited:?}");
    drop(handoff);
}

/// ST-13 RED -> GREEN: `CargoLockGuard` must remain held continuously across
/// `promote_real_variant_dir` (never dropped inside `matches!(probe(..), Ok(Idle(_)))`).
#[test]
fn st_13_cargo_lock_guard_stays_held_across_variant_promotion() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let parent = tmp.path().canonicalize().unwrap();
    let variant = parent.join("demo_lint-1111111111111111");
    let canonical = parent.join(SHARED_TARGET_DIR);
    std::fs::create_dir_all(variant.join("release")).unwrap();
    std::fs::write(variant.join("release/.cargo-lock"), []).unwrap();

    let lock_file_observed_active = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let observed = lock_file_observed_active.clone();
    let variant_check = variant.clone();
    let canonical_check = canonical.clone();
    swap::STEP_HOOK.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move || {
            for dir in [&variant_check, &canonical_check] {
                if dir.is_dir()
                    && matches!(
                        crate::cache_lib::cargo_lock::probe(dir),
                        Ok(crate::cache_lib::cargo_lock::CargoLockProbe::Active(_))
                    )
                {
                    observed.store(true, std::sync::atomic::Ordering::SeqCst);
                }
            }
        }));
    });

    let key_lock = gc::lock_key(&parent).unwrap();
    let promoted = migrate_real_variant_dir(
        &parent,
        &variant,
        &canonical,
        "demo_lint-1111111111111111",
        SHARED_TARGET_DIR,
        freshness::StoreWriteProof::Exclusive(&key_lock),
    );
    swap::STEP_HOOK.with(|slot| *slot.borrow_mut() = None);
    if promoted.is_none() {
        return; // unprivileged host cannot create directory symlinks
    }
    assert!(
        lock_file_observed_active.load(std::sync::atomic::Ordering::SeqCst),
        "ST-13: CargoLockGuard must remain held throughout variant promotion swap"
    );
}

/// ADV5-05 RED -> GREEN: dropping `LibraryStoreKeyLease` without calling
/// `commit_freshness(&BuildSucceededWitness)` must NEVER write
/// `.soldr-source-digest-*`, even when a compiled `.so` is present on disk.
#[test]
fn adv5_05_failed_build_drop_never_commits_freshness_without_witness() {
    let _env_guard = crate::TEST_PROCESS_ENV_LOCK.lock();
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = crate::core::SoldrPaths::with_root(tmp.path().join("soldr"));

    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(ws.join("dylints/fail_lint/src")).unwrap();
    std::fs::write(
        ws.join("Cargo.toml"),
        "[workspace]\nmembers = [\"dylints/fail_lint\"]\nresolver = \"2\"\n\
         [workspace.metadata.dylint]\nlibraries = [{ path = \"dylints/*\" }]\n",
    )
    .unwrap();
    write_test_lint(&ws.join("dylints/fail_lint"), "fail_lint", "// v1\n");

    let target = tmp.path().join("target");
    let args = vec!["dylint".into(), "--all".into()];
    let Some(lease) = share_library_build(&paths, &ws, Some(&target), "nightly-2026-11-13", &args)
    else {
        return;
    };
    let store = lease.store().to_path_buf();
    let shared_release = store.join("shared/release");
    std::fs::create_dir_all(&shared_release).unwrap();
    let valid_cdylib = soldr_core::test_util::synthetic_elf_cdylib(true, b"partial-build");
    let host = crate::pyo3_detect::host_triple();
    std::fs::write(shared_release.join("libfail_lint.so"), &valid_cdylib).unwrap();
    std::fs::write(
        shared_release.join(format!("libfail_lint@nightly-2026-11-13-{host}.so")),
        &valid_cdylib,
    )
    .unwrap();

    // Simulate failed/aborted/killed build: drop lease without BuildSucceededWitness.
    drop(lease);
    assert!(
        !store.join("shared/.soldr-source-digest-fail_lint").exists(),
        "ADV5-05: dropping LibraryStoreKeyLease without BuildSucceededWitness must NEVER stamp freshness"
    );

    // Also verify plain unsuffixed `.so` alone (without `@<toolchain>` suffix)
    // does NOT commit store-level freshness even with a witness.
    std::fs::remove_file(shared_release.join(format!("libfail_lint@nightly-2026-11-13-{host}.so")))
        .unwrap();
    let mut lease_2 =
        share_library_build(&paths, &ws, Some(&target), "nightly-2026-11-13", &args).unwrap();
    std::fs::write(shared_release.join("libfail_lint.so"), &valid_cdylib).unwrap();
    let witness = freshness::BuildSucceededWitness::for_test();
    assert_eq!(
        lease_2.commit_freshness(&witness),
        0,
        "ADV5-05: plain unsuffixed .so must not satisfy store-level suffixed freshness stamp"
    );
    drop(lease_2);
}

/// ADV5-06 RED -> GREEN: compiler ABI commit, `CARGO_PROFILE_RELEASE_RUSTFLAGS`,
/// `{ workspace = true }` path dependencies, and symlinked source target bytes
/// must all participate in store keys / freshness digests, and broken symlinks
/// must fail closed (invalidating stale markers instead of skipping).
#[test]
fn adv5_06_abi_rustflags_workspace_path_deps_and_symlinks_invalidate_freshness() {
    let _env_guard = crate::TEST_PROCESS_ENV_LOCK.lock();
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let ws = tmp.path().join("ws");
    let dep_dir = ws.join("crates/shared_helper");
    let lint_dir = ws.join("dylints/my_lint");
    std::fs::create_dir_all(dep_dir.join("src")).unwrap();
    std::fs::create_dir_all(lint_dir.join("src")).unwrap();
    std::fs::write(
        ws.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/shared_helper\", \"dylints/my_lint\"]\nresolver = \"2\"\n\
         [workspace.dependencies]\nshared_helper = { path = \"crates/shared_helper\" }\n\
         [workspace.metadata.dylint]\nlibraries = [{ path = \"dylints/*\" }]\n",
    )
    .unwrap();
    std::fs::write(
        dep_dir.join("Cargo.toml"),
        "[package]\nname = \"shared_helper\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(dep_dir.join("src/lib.rs"), "pub fn helper() -> u32 { 1 }\n").unwrap();
    std::fs::write(
        lint_dir.join("Cargo.toml"),
        "[package]\nname = \"my_lint\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
         [lib]\ncrate-type = [\"cdylib\"]\n\
         [dependencies]\nshared_helper = { workspace = true }\n",
    )
    .unwrap();
    std::fs::write(lint_dir.join("src/lib.rs"), "pub fn lint() {}\n").unwrap();

    let target_dir = tmp.path().join("store/my_lint");
    std::fs::create_dir_all(target_dir.join("release")).unwrap();
    let lock = gc::lock_key(&target_dir).unwrap();
    let proof = freshness::StoreWriteProof::Exclusive(&lock);
    let witness = freshness::BuildSucceededWitness::for_test();
    let args = vec![
        "build".into(),
        "--release".into(),
        "--manifest-path".into(),
        lint_dir.join("Cargo.toml").to_string_lossy().into_owned(),
    ];

    // Baseline stamp.
    let (outcome_1, stamp_1) = freshness::reconcile_nested_build(&target_dir, &args, proof);
    assert_eq!(outcome_1, freshness::ReconcileOutcome::Invalidated);
    let valid_cdylib = soldr_core::test_util::synthetic_elf_cdylib(true, b"v1");
    std::fs::write(target_dir.join("release/libmy_lint.so"), &valid_cdylib).unwrap();
    assert!(stamp_1.unwrap().commit_with_proof(&witness, proof));
    assert_eq!(
        freshness::reconcile_nested_build(&target_dir, &args, proof).0,
        freshness::ReconcileOutcome::Fresh
    );

    // 1. Editing `{ workspace = true }` path dependency invalidates freshness.
    std::fs::write(dep_dir.join("src/lib.rs"), "pub fn helper() -> u32 { 2 }\n").unwrap();
    let (outcome_ws, stamp_ws) = freshness::reconcile_nested_build(&target_dir, &args, proof);
    assert_eq!(
        outcome_ws,
        freshness::ReconcileOutcome::Invalidated,
        "ADV5-06: workspace = true path dep edit must invalidate freshness"
    );
    std::fs::write(target_dir.join("release/libmy_lint.so"), &valid_cdylib).unwrap();
    assert!(stamp_ws.unwrap().commit_with_proof(&witness, proof));

    // 2. Changing `CARGO_PROFILE_RELEASE_RUSTFLAGS` or `--features` changes freshness digest.
    let id_base = freshness::compute_source_identity_with_extra_env(&lint_dir, &args, None, &[])
        .expect("baseline identity");
    let id_rf = freshness::compute_source_identity_with_extra_env(
        &lint_dir,
        &args,
        None,
        &[(
            "CARGO_PROFILE_RELEASE_RUSTFLAGS".to_owned(),
            "-C debuginfo=2".to_owned(),
        )],
    )
    .expect("rustflags identity");
    assert_ne!(
        id_base.digest, id_rf.digest,
        "ADV5-06: CARGO_PROFILE_RELEASE_RUSTFLAGS change must invalidate freshness"
    );
    let mut feat_args = args.clone();
    feat_args.push("--features=strict".to_owned());
    let id_feat =
        freshness::compute_source_identity_with_extra_env(&lint_dir, &feat_args, None, &[])
            .expect("feature identity");
    assert_ne!(
        id_base.digest, id_feat.digest,
        "ADV5-06: feature flag change must invalidate freshness"
    );

    // 3. Changing compiler ABI commit changes BOTH store directory key and freshness digest.
    let store_root = tmp.path().join("stores");
    let inputs = StoreInputs::resolve(&ws).unwrap();
    let host = crate::pyo3_detect::host_triple();
    let abi_a = CompilerAbiIdentity {
        channel_segment: "nightly-2099-01-01".to_owned(),
        release: Some("1.99.0-nightly".to_owned()),
        commit: Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned()),
    };
    let abi_b = CompilerAbiIdentity {
        channel_segment: "nightly-2099-01-01".to_owned(),
        release: Some("1.99.0-nightly".to_owned()),
        commit: Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_owned()),
    };
    let dir_a = inputs
        .store_dir_with_abi(&store_root, &abi_a, host)
        .unwrap();
    let dir_b = inputs
        .store_dir_with_abi(&store_root, &abi_b, host)
        .unwrap();
    assert_ne!(
        dir_a, dir_b,
        "ADV5-06: distinct compiler ABI commits must produce distinct store keys"
    );
    let id_abi_a =
        freshness::compute_source_identity_with_extra_env(&lint_dir, &args, Some(&abi_a), &[])
            .unwrap();
    let id_abi_b =
        freshness::compute_source_identity_with_extra_env(&lint_dir, &args, Some(&abi_b), &[])
            .unwrap();
    assert_ne!(
        id_abi_a.digest, id_abi_b.digest,
        "ADV5-06: distinct compiler ABI commits must produce distinct freshness digests"
    );

    // 4. Broken symlink inside crate fails closed (invalidates marker, no stamp).
    let broken_link = lint_dir.join("src/broken_link.rs");
    if crate::platform::fs::links::create("nonexistent_target.rs", &broken_link, false).is_ok() {
        std::fs::write(target_dir.join(".soldr-source-digest-my_lint"), "stale").unwrap();
        let (outcome_broken, stamp_broken) =
            freshness::reconcile_nested_build(&target_dir, &args, proof);
        assert_eq!(
            outcome_broken,
            freshness::ReconcileOutcome::Invalidated,
            "ADV5-06: broken symlink must fail closed with Invalidated"
        );
        assert!(stamp_broken.is_none());
        assert!(!target_dir.join(".soldr-source-digest-my_lint").exists());
    }
}

/// ADV5-07 RED -> GREEN: absolute-path toolchains and custom target JSON paths
/// never escape `store_root` or `target_dir`.
#[test]
fn adv5_07_absolute_channel_and_custom_target_json_never_escape() {
    let store_root = Path::new("/var/cache/soldr/dylint/libraries");
    let seg = normalize_store_channel_segment("/opt/my-nightly", "x86_64-unknown-linux-gnu");
    assert!(
        seg.starts_with("path-") && !seg.contains('/') && !seg.contains('\\'),
        "absolute toolchain must normalize to safe hashed segment, got `{seg}`"
    );
    let joined = store_root.join(format!("{seg}-x86_64-unknown-linux-gnu-0123456789abcdef"));
    assert_eq!(joined.parent(), Some(store_root));

    assert_eq!(
        CargoTargetOutputName::parse("/abs/path/to/custom-board.json"),
        Some(CargoTargetOutputName::CustomJsonStem("custom-board".into()))
    );
    assert_eq!(
        CargoTargetOutputName::parse("targets/my-target.json"),
        Some(CargoTargetOutputName::CustomJsonStem("my-target".into()))
    );
    assert_eq!(
        CargoTargetOutputName::parse("aarch64-unknown-linux-gnu"),
        Some(CargoTargetOutputName::Triple(
            "aarch64-unknown-linux-gnu".into()
        ))
    );
    assert_eq!(CargoTargetOutputName::parse("/etc/passwd"), None);
    assert_eq!(CargoTargetOutputName::parse("../escape"), None);
}

/// soldr#5600: `StoreInputs::store_dir` must decline shared-store reuse when a
/// library name fails `WorkspaceRelPath::parse` instead of falling back to raw
/// lossy bytes.
#[test]
fn store_dir_declines_non_portable_library_name_instead_of_bypassing_workspace_rel_path() {
    let Some(bad_name) = crate::platform::fs::os_string_from_unix_bytes(b"lint_\xff") else {
        return;
    };
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let bad_utf8 = tmp.path().join(bad_name);
    let bad_backslash = tmp.path().join(r"lint\slash");
    for bad in [bad_utf8, bad_backslash] {
        let inputs = StoreInputs {
            libraries: vec![bad],
            closure: "closure".to_string(),
        };
        assert_eq!(
            inputs.store_dir(
                &tmp.path().join("store"),
                "nightly-2026-11-13",
                "x86_64-unknown-linux-gnu"
            ),
            None,
            "soldr#5600: invalid WorkspaceRelPath must decline shared store reuse"
        );
    }
}

/// LINT-04 (soldr#5767): distinct lint libraries in the same closure store
/// alias onto one `<store>/shared` build directory so shared registry crates
/// compile once instead of N times.
#[test]
fn lint_04_distinct_closure_libraries_alias_to_one_shared_target_dir() {
    let _env_guard = crate::TEST_PROCESS_ENV_LOCK.lock();
    let _clear_marker = crate::EnvVarGuard::remove(crate::core::EnvKey::DylintBuildingLibraries);
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = crate::core::SoldrPaths::with_root(tmp.path().join("soldr"));
    let store = paths
        .root
        .join("dylint/libraries/nightly-2026-11-13-x86_64-unknown-linux-gnu-909fca1f8b245539");
    let target = tmp.path().join("wt/target");
    if link_libraries_dir(&target, &store).is_err() {
        return;
    }
    seed::record_libraries(
        &store,
        &[
            PathBuf::from("dylints/lint_a"),
            PathBuf::from("dylints/lint_b"),
        ],
        &gc::lock_key(&store).unwrap(),
    )
    .unwrap();
    let canonical_store = store.canonicalize().unwrap();
    let expected_shared = canonical_store.join("shared");
    let args_a = vec![
        "build".into(),
        "--release".into(),
        "--target-dir".into(),
        target
            .join("dylint/libraries/lint_a-1111111111111111")
            .to_string_lossy()
            .into_owned(),
    ];
    let args_b = vec![
        "build".into(),
        "--release".into(),
        "--target-dir".into(),
        target
            .join("dylint/libraries/lint_b-2222222222222222")
            .to_string_lossy()
            .into_owned(),
    ];
    let rewritten_a = prepare_nested_library_target_args(&paths, &args_a, true).unwrap();
    let rewritten_b = prepare_nested_library_target_args(&paths, &args_b, true).unwrap();
    assert_eq!(rewritten_a[3], expected_shared.to_string_lossy());
    assert_eq!(rewritten_b[3], expected_shared.to_string_lossy());
}
