//! Tests for [`super`] (soldr#4030).

use super::*;

#[test]
fn standalone_closure_fingerprint_ignores_source_but_tracks_dependency_inputs() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let root = temp.path();
    let library = root.join("one");
    std::fs::create_dir_all(library.join("src")).unwrap();
    let manifest = library.join(KEY_FILES[0]);
    std::fs::write(
        &manifest,
        "[package]\nname = \"one\"\nversion = \"0.1.0\"\n[workspace]\n",
    )
    .unwrap();
    std::fs::write(
        manifest.with_extension("lock"),
        "version = 3\n[[package]]\nname = \"one\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let libraries = vec![library.clone()];
    let before = closure_fingerprint(root, &libraries).unwrap();
    std::fs::write(library.join("src/lib.rs"), "// changed\n").unwrap();
    assert_eq!(Some(before.clone()), closure_fingerprint(root, &libraries));
    std::fs::write(
        &manifest,
        "[package]\nname = \"one\"\nversion = \"0.2.0\"\n[workspace]\n",
    )
    .unwrap();
    assert_ne!(Some(before), closure_fingerprint(root, &libraries));
    std::fs::create_dir_all(root.join(".cargo")).unwrap();
    std::fs::write(
        root.join(".cargo/config.toml"),
        "include = ['extra.toml']\n",
    )
    .unwrap();
    assert_eq!(None, closure_fingerprint(root, &libraries));
}

fn package(root: &Path, name: &str, version: &str, dependencies: &str) {
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("Cargo.toml"), format!(
        "[package]\nname = {name:?}\nversion = {version:?}\nedition = \"2021\"\n[dependencies]\n{dependencies}\n"
    )).unwrap();
    std::fs::write(root.join("src/lib.rs"), "// fixture\n").unwrap();
}

fn workspace(root: &Path) {
    std::fs::create_dir_all(root).unwrap();
    std::fs::write(root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"dylints/one\", \"lint-dep\", \"other\", \"leaf\"]\nresolver = \"2\"\n[workspace.metadata.dylint]\nlibraries = [{ path = \"dylints/*\" }]\n"
    ).unwrap();
    package(
        &root.join("dylints/one"),
        "one",
        "0.1.0",
        "lint-dep = { path = \"../../lint-dep\" }",
    );
    package(&root.join("lint-dep"), "lint-dep", "0.1.0", "");
    package(
        &root.join("other"),
        "other",
        "0.1.0",
        "leaf = { path = \"../leaf\" }",
    );
    package(&root.join("leaf"), "leaf", "0.1.0", "");
}

#[test]
fn two_worktrees_with_the_same_lints_share_one_store_dir() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let (a, b) = (tmp.path().join("wt a"), tmp.path().join("wt b"));
    workspace(&a);
    workspace(&b);
    let store = tmp.path().join("store");
    let dir_a = store_dir(&store, &a, "nightly-2026-11-13").unwrap();
    assert_eq!(
        Some(dir_a.clone()),
        store_dir(&store, &b, "nightly-2026-11-13")
    );
    assert!(dir_a.starts_with(&store));

    // A lint source edit rebuilds in place; it is not a new store entry.
    std::fs::write(b.join("dylints/one/src/lib.rs"), "// v2\n").unwrap();
    assert_eq!(
        Some(dir_a.clone()),
        store_dir(&store, &b, "nightly-2026-11-13")
    );
    // A dependency or toolchain change is.
    assert_ne!(
        Some(dir_a.clone()),
        store_dir(&store, &b, "nightly-2026-09-01")
    );
    // v2 replaces raw lockfile bytes with resolved dependency identities.
    package(&b.join("lint-dep"), "lint-dep", "0.2.0", "");
    assert_ne!(Some(dir_a), store_dir(&store, &b, "nightly-2026-11-13"));
}

#[test]
fn no_declared_libraries_means_no_store() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    std::fs::write(tmp.path().join("Cargo.toml"), "[workspace]\n").unwrap();
    assert_eq!(
        None,
        store_dir(&tmp.path().join("s"), tmp.path(), "nightly-2026-11-13")
    );
}

#[test]
fn pre_existing_per_worktree_dir_is_discarded_not_adopted_into_store() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let target = tmp.path().join("target");
    let local = target.join("dylint/libraries/tc/release");
    std::fs::create_dir_all(&local).unwrap();
    std::fs::write(local.join("libforeign.so"), "foreign").unwrap();
    let store = tmp.path().join("store/tc-key");

    if link_libraries_dir(&target, &store).is_err() {
        return; // host cannot create directory links (unprivileged Windows)
    }

    assert!(
        !store.join("tc/release/libforeign.so").exists(),
        "soldr#4938: pre-existing local dir must not be adopted into keyed store"
    );
    let link = target.join("dylint/libraries");
    assert!(crate::platform::fs::links::is_link_or_reparse(
        &std::fs::symlink_metadata(&link).unwrap()
    ));
    // Idempotent.
    link_libraries_dir(&target, &store).unwrap();
}

#[test]
fn a_redundant_copy_is_dropped_when_the_store_is_populated() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let store = tmp.path().join("store/tc-key");
    std::fs::create_dir_all(&store).unwrap();
    std::fs::write(store.join("shared"), "x").unwrap();
    let target = tmp.path().join("target");
    std::fs::create_dir_all(target.join("dylint/libraries/dup")).unwrap();

    if link_libraries_dir(&target, &store).is_err() {
        return;
    }

    let link = target.join("dylint/libraries");
    assert!(link.join("shared").is_file());
    assert!(!store.join("dup").exists());
}

#[test]
fn unrelated_leaf_lockfile_change_keeps_key() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let root = tmp.path().join("workspace");
    workspace(&root);
    let store = tmp.path().join("store");
    let before = store_dir(&store, &root, "nightly").unwrap();
    let lock = std::fs::read(root.join("Cargo.lock")).unwrap();
    package(&root.join("leaf"), "leaf", "0.2.0", "");
    assert_eq!(Some(before), store_dir(&store, &root, "nightly"));
    assert_ne!(lock, std::fs::read(root.join("Cargo.lock")).unwrap());
}

#[test]
fn transitive_lint_dependency_change_changes_key() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let root = tmp.path().join("workspace");
    workspace(&root);
    let store = tmp.path().join("store");
    let before = store_dir(&store, &root, "nightly").unwrap();
    package(&root.join("lint-dep"), "lint-dep", "0.2.0", "");
    assert_ne!(Some(before), store_dir(&store, &root, "nightly"));
}

#[test]
fn target_aware_sharing_links_host_and_each_triple() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let root = tmp.path().join("workspace");
    workspace(&root);
    let paths = crate::core::SoldrPaths::with_root(tmp.path().join("soldr"));
    let target = root.join("target");
    let args = [
        "dylint",
        "--",
        "--target",
        "aarch64-unknown-linux-gnu",
        "--target=x86_64-unknown-linux-musl",
    ]
    .map(str::to_string);
    share_library_build(&paths, &root, Some(&target), "nightly", &args);
    let store = paths.root.join("dylint/libraries").canonicalize().unwrap();
    let host_store = store_dir(&store, &root, "nightly").unwrap();
    assert_eq!(
        target.join("dylint/libraries").canonicalize().unwrap(),
        host_store
    );
    // Dylint lint libraries are host-native compiler plugins, so cross-target
    // link directories all share the single host-triple library store
    // (soldr#4519 P0.0 S3).
    for triple in ["aarch64-unknown-linux-gnu", "x86_64-unknown-linux-musl"] {
        assert_eq!(
            target
                .join(triple)
                .join("dylint/libraries")
                .canonicalize()
                .unwrap(),
            host_store
        );
    }
}

#[test]
fn closure_fingerprint_ignores_target_specific_env_vars() {
    let _guard = crate::TEST_PROCESS_ENV_LOCK.lock();
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let root = tmp.path();
    let library = root.join("one");
    std::fs::create_dir_all(library.join("src")).unwrap();
    let manifest = library.join(KEY_FILES[0]);
    std::fs::write(
        &manifest,
        "[package]\nname = \"one\"\nversion = \"0.1.0\"\n[workspace]\n",
    )
    .unwrap();
    std::fs::write(
        manifest.with_extension("lock"),
        "version = 3\n[[package]]\nname = \"one\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let libraries = vec![library];
    let before = closure_fingerprint(root, &libraries).expect("fingerprint");

    let _linker = crate::EnvVarGuard::set(
        crate::core::EnvFamily::CargoTargetLinker.with_segment("AARCH64_UNKNOWN_LINUX_GNU"),
        "/bin/ld",
    );
    let _rustflags = crate::EnvVarGuard::set(
        crate::core::EnvKey::CargoEncodedRustflags,
        "-Ctarget-feature=+crt-static",
    );
    let _target = crate::EnvVarGuard::set(
        crate::core::EnvKey::CargoBuildTarget,
        "aarch64-unknown-linux-gnu",
    );
    let after = closure_fingerprint(root, &libraries).expect("fingerprint");

    assert_eq!(before, after);
}

#[test]
fn config_targets_are_used_unless_cli_overrides_them() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    std::fs::create_dir_all(tmp.path().join(".cargo")).unwrap();
    std::fs::write(
        tmp.path().join(".cargo/config.toml"),
        "[build]\ntarget = [\"aarch64-unknown-linux-gnu\", \"x86_64-unknown-linux-musl\"]\n",
    )
    .unwrap();
    assert_eq!(
        invocation_targets(tmp.path(), &[]).unwrap(),
        ["aarch64-unknown-linux-gnu", "x86_64-unknown-linux-musl"]
    );
    assert_eq!(
        invocation_targets(tmp.path(), &["--target=wasm32-unknown-unknown".into()]).unwrap(),
        ["wasm32-unknown-unknown"]
    );
}

#[test]
fn gc_keeps_newest_and_protects_live_links() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let root = tmp.path().canonicalize().unwrap().join("store");
    for index in 0..6 {
        let key = root.join(format!("key-{index}"));
        let target = tmp.path().join(format!("target-{index}"));
        link_libraries_dir(&target, &key).unwrap();
        gc::register_link(&target, &key).unwrap();
        kernal_api::fs::set_file_mtime(
            &key.join(".last-used"),
            kernal_api::fs::FileTime::from_unix_time(100 + index, 0),
        )
        .unwrap();
        if index != 0 {
            crate::platform::fs::links::remove(&target.join("dylint/libraries")).unwrap();
        }
    }
    let preview = gc::prune(&root, 2, true).unwrap().unwrap();
    assert_eq!(preview.len(), 3);
    assert!(preview.iter().all(|p| p.exists()));
    assert_eq!(gc::prune(&root, 2, false).unwrap().unwrap(), preview);
    for index in [0, 4, 5] {
        assert!(root.join(format!("key-{index}")).exists());
    }
    assert!(tmp.path().join("target-0/dylint/libraries").is_dir());
    assert_eq!(gc::run(&["gc".into(), "--help".into()]).unwrap(), 0);
}

#[test]
fn standalone_lint_workspace_is_resolved() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let root = tmp.path().join("workspace");
    workspace(&root);
    std::fs::write(root.join("Cargo.toml"), "[workspace]\nmembers = [\"other\", \"leaf\"]\nexclude = [\"dylints/one\", \"lint-dep\"]\n[workspace.metadata.dylint]\nlibraries = [{ path = \"dylints/*\" }]\n").unwrap();
    let manifest = root.join("dylints/one/Cargo.toml");
    let mut text = std::fs::read_to_string(&manifest).unwrap();
    text.push_str("\n[workspace]\n");
    std::fs::write(manifest, text).unwrap();
    assert!(store_dir(&tmp.path().join("store"), &root, "nightly").is_some());
}

#[test]
fn gc_reclaims_retargeted_and_deleted_targets_but_preserves_legacy_entries() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let root = tmp.path().canonicalize().unwrap().join("store");
    let target = tmp.path().join("target");
    for name in ["old", "new"] {
        let key = root.join(name);
        link_libraries_dir(&target, &key).unwrap();
        gc::register_link(&target, &key).unwrap();
        // Older than the recent-use grace, which would otherwise keep it.
        kernal_api::fs::set_file_mtime(
            &key.join(".last-used"),
            kernal_api::fs::FileTime::from_unix_time(100, 0),
        )
        .unwrap();
    }
    std::fs::create_dir_all(root.join("legacy")).unwrap();
    assert_eq!(
        gc::prune(&root, 0, false).unwrap().unwrap(),
        [root.join("old")]
    );
    assert!(root.join("new").is_dir());
    crate::platform::fs::links::remove(&target.join("dylint/libraries")).unwrap();
    assert_eq!(
        gc::prune(&root, 0, false).unwrap().unwrap(),
        [root.join("new")]
    );
    assert!(root.join("legacy").is_dir());
}

/// A worker whose checkout roots a subtree, or who exports the repo into a
/// different directory layout, still has the same lint libraries at a
/// different depth. The store key must ignore that leading path: the build
/// tree depends on the dependency graph, not on where the checkout sits.
#[test]
fn a_subtree_checkout_at_a_different_depth_shares_the_same_store_dir() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let flat = tmp.path().join("flat");
    workspace(&flat);

    // The same workspace rooted one level deeper: every member path gains a
    // "sub/" prefix and the declared library glob moves with it.
    let nested = tmp.path().join("subtree/repo");
    std::fs::create_dir_all(&nested).unwrap();
    workspace(&nested.join("sub"));
    std::fs::write(
        nested.join("Cargo.toml"),
        "[workspace]\nmembers = [\"sub/dylints/one\", \"sub/lint-dep\", \"sub/other\", \"sub/leaf\"]\nresolver = \"2\"\n[workspace.metadata.dylint]\nlibraries = [{ path = \"sub/dylints/*\" }]\n",
    )
    .unwrap();

    let store = tmp.path().join("store");
    assert_eq!(
        store_dir(&store, &flat, "nightly-2026-11-13"),
        store_dir(&store, &nested, "nightly-2026-11-13"),
        "the same lint set at a different checkout depth must reuse one build tree"
    );
}

/// soldr#4318: holding one key's lock never blocks linking a different key.
#[test]
fn per_key_lock_lets_different_keys_proceed() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let root = tmp.path().canonicalize().unwrap().join("store");
    let held = gc::lock_key(&root.join("key-a")).unwrap();
    let begun = std::time::Instant::now();
    let other = root.join("key-b");
    let _lock = gc::lock_key(&other).unwrap();
    let target = tmp.path().join("target-b");
    link_libraries_dir(&target, &other).unwrap();
    gc::register_link(&target, &other).unwrap();
    assert!(begun.elapsed() < std::time::Duration::from_secs(5));
    drop(held);
}

/// soldr#4318: contention on the same key waits for the holder instead of
/// erroring (which used to trigger the full local rebuild fallback).
#[test]
fn same_key_contention_waits_instead_of_failing() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let root = tmp.path().canonicalize().unwrap().join("store");
    let key = root.join("key-a");
    let held = gc::lock_key(&key).unwrap();
    let waiter_key = key.clone();
    let waiter = std::thread::spawn(move || {
        let begun = std::time::Instant::now();
        gc::lock_key(&waiter_key).map(|_| begun.elapsed())
    });
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert!(!waiter.is_finished(), "same-key linker must wait");
    drop(held);
    let waited = waiter
        .join()
        .unwrap()
        .expect("waiter acquires after release");
    assert!(waited >= std::time::Duration::from_millis(250));
}

/// soldr#4318: prune skips when the store-wide lock is busy, and never
/// deletes a key whose lock a linker holds.
#[test]
fn prune_skips_when_busy_and_spares_keys_being_linked() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let root = tmp.path().canonicalize().unwrap().join("store");
    let target = tmp.path().join("target");
    let key = root.join("key-a");
    link_libraries_dir(&target, &key).unwrap();
    gc::register_link(&target, &key).unwrap();
    kernal_api::fs::set_file_mtime(
        &key.join(".last-used"),
        kernal_api::fs::FileTime::from_unix_time(100, 0),
    )
    .unwrap();
    crate::platform::fs::links::remove(&target.join("dylint/libraries")).unwrap();

    let store_lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(root.join(".lock"))
        .unwrap();
    kernal_api::fs_try_lock_exclusive(&store_lock).unwrap();
    let begun = std::time::Instant::now();
    assert_eq!(gc::prune(&root, 0, false).unwrap(), None);
    assert!(begun.elapsed() < std::time::Duration::from_secs(5));
    drop(store_lock);

    let key_lock = gc::lock_key(&key).unwrap();
    assert_eq!(gc::prune(&root, 0, false).unwrap(), Some(Vec::new()));
    assert!(key.is_dir(), "a key being linked must survive prune");
    drop(key_lock);
    assert_eq!(gc::prune(&root, 0, false).unwrap(), Some(vec![key.clone()]));
    assert!(!key.exists());
}

/// soldr#4488: the normal Soldr Dylint entry point (`share_library_build`
/// without `--no-build`) retains its per-key lock across the full build,
/// post-build copy, and load lifecycle so a second contender on the same key
/// waits until release while an unrelated key proceeds immediately.
#[test]
fn share_library_build_holds_per_key_lease_for_publication_and_loading() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let root_a = tmp.path().join("ws-a");
    let root_b = tmp.path().join("ws-b");
    let root_other = tmp.path().join("ws-other");
    workspace(&root_a);
    workspace(&root_b);
    workspace(&root_other);
    package(&root_other.join("lint-dep"), "lint-dep", "0.2.0", "");

    let paths = crate::core::SoldrPaths::with_root(tmp.path().join("soldr"));
    let target_a = tmp.path().join("target-a");
    let target_b = tmp.path().join("target-b");
    let target_other = tmp.path().join("target-other");
    let args = vec!["dylint".to_string(), "--all".to_string()];

    let Some(lease_a) = share_library_build(&paths, &root_a, Some(&target_a), "nightly", &args)
    else {
        return; // host cannot create directory links (unprivileged Windows)
    };
    let store_a = lease_a.store().to_path_buf();

    // Unrelated key proceeds without blocking on `lease_a`.
    let started_other = std::time::Instant::now();
    let lease_other =
        share_library_build(&paths, &root_other, Some(&target_other), "nightly", &args)
            .expect("unrelated key acquires independently");
    assert_ne!(lease_other.store(), store_a.as_path());
    assert!(started_other.elapsed() < std::time::Duration::from_secs(5));
    drop(lease_other);

    // Same-key contender waits until `lease_a` drops.
    let paths_b = crate::core::SoldrPaths::with_root(tmp.path().join("soldr"));
    let args_b = args.clone();
    let waiter = std::thread::spawn(move || {
        let begun = std::time::Instant::now();
        let lease_b = share_library_build(&paths_b, &root_b, Some(&target_b), "nightly", &args_b)
            .expect("second contender acquires after release");
        assert_eq!(lease_b.store(), store_a.as_path());
        begun.elapsed()
    });
    std::thread::sleep(std::time::Duration::from_millis(250));
    assert!(
        !waiter.is_finished(),
        "same-key Dylint invocation must wait while another holds the publication/load lease"
    );
    drop(lease_a);
    let waited = waiter.join().unwrap();
    assert!(waited >= std::time::Duration::from_millis(200));
}

/// soldr#4488: `--no-build` Dylint runs only load libraries and therefore hold
/// a shared per-key lease: two readers run concurrently while a publisher or
/// `gc::prune` is still excluded until readers finish.
#[test]
fn no_build_dylint_runs_share_per_key_reader_lease() {
    assert!(dylint_args_skip_library_build(&[
        "dylint".into(),
        "--no-build".into(),
        "--".into(),
        "--workspace".into(),
    ]));
    assert!(!dylint_args_skip_library_build(&[
        "dylint".into(),
        "--all".into(),
        "--".into(),
        "--no-build".into(),
    ]));

    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let root_a = tmp.path().join("ws-a");
    let root_b = tmp.path().join("ws-b");
    workspace(&root_a);
    workspace(&root_b);
    let paths = crate::core::SoldrPaths::with_root(tmp.path().join("soldr"));
    let target_a = tmp.path().join("target-a");
    let target_b = tmp.path().join("target-b");
    let args = vec![
        "dylint".to_string(),
        "--all".to_string(),
        "--no-build".to_string(),
    ];

    let Some(lease_a) = share_library_build(&paths, &root_a, Some(&target_a), "nightly", &args)
    else {
        return; // host cannot create directory links
    };
    let store = lease_a.store().to_path_buf();

    // A second shared reader on the same key acquires immediately without waiting.
    let shared_b = gc::lock_key_shared(&store).expect("second reader acquires shared lock");
    // An exclusive publisher must wait until both readers drop.
    let store_pub = store.clone();
    let publisher = std::thread::spawn(move || {
        let begun = std::time::Instant::now();
        let _pub_lock = gc::lock_key(&store_pub).expect("publisher acquires after readers");
        begun.elapsed()
    });
    std::thread::sleep(std::time::Duration::from_millis(200));
    assert!(!publisher.is_finished(), "publisher must wait for readers");
    drop(lease_a);
    drop(shared_b);
    let waited = publisher.join().unwrap();
    assert!(waited >= std::time::Duration::from_millis(150));

    // Confirm second workspace can also acquire a `--no-build` lease cleanly.
    let lease_b = share_library_build(&paths, &root_b, Some(&target_b), "nightly", &args)
        .expect("second workspace acquires shared lease");
    assert_eq!(lease_b.store(), store.as_path());
}

#[test]
fn relinking_never_leaves_the_link_path_missing() {
    // soldr#4400: remove-then-create left `<target>/dylint/libraries` absent,
    // and a concurrent cargo-dylint failed with ENOENT.
    if !crate::platform::fs::links::REPLACE_IS_ATOMIC {
        return;
    }
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let target = root.join("target");
    let stores = [root.join("store/a"), root.join("store/b")];
    link_libraries_dir(&target, &stores[0]).unwrap();
    let link = target.join("dylint/libraries");
    let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let watcher = {
        let (link, done) = (link.clone(), done.clone());
        std::thread::spawn(move || {
            let mut missing = 0usize;
            while !done.load(std::sync::atomic::Ordering::Relaxed) {
                if std::fs::symlink_metadata(&link).is_err() {
                    missing += 1;
                }
            }
            missing
        })
    };
    for round in 0..2000 {
        link_libraries_dir(&target, &stores[(round + 1) % 2]).unwrap();
    }
    done.store(true, std::sync::atomic::Ordering::Relaxed);
    assert_eq!(watcher.join().unwrap(), 0, "link path disappeared");
    assert_eq!(link.canonicalize().unwrap(), stores[0]);
}

#[test]
fn gc_keeps_recently_used_keys_whose_link_moved_away() {
    // soldr#4400: a run reading key-N keeps reading it after another run
    // relinks the shared target dir, so no backlink protects it any more.
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let root = tmp.path().canonicalize().unwrap().join("store");
    let now = kernal_api::fs::FileTime::now().unix_seconds();
    for (index, used) in [(0, 100), (1, now - 2), (2, now - 1)] {
        let key = root.join(format!("key-{index}"));
        let target = tmp.path().join(format!("target-{index}"));
        link_libraries_dir(&target, &key).unwrap();
        gc::register_link(&target, &key).unwrap();
        kernal_api::fs::set_file_mtime(
            &key.join(".last-used"),
            kernal_api::fs::FileTime::from_unix_time(used, 0),
        )
        .unwrap();
        crate::platform::fs::links::remove(&target.join("dylint/libraries")).unwrap();
    }
    assert_eq!(
        gc::prune(&root, 0, false).unwrap().unwrap(),
        [root.join("key-0")]
    );
    assert!(root.join("key-1").is_dir() && root.join("key-2").is_dir());
}

#[test]
fn closure_cache_is_shared_through_the_store_root_not_the_target_dir() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let root = temp.path().join("ws");
    let library = root.join("dylints/one");
    std::fs::create_dir_all(library.join("src")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = []\nexclude = [\"dylints/one\"]\n[workspace.metadata.dylint]\nlibraries = [{ path = \"dylints/*\" }]\n",
    )
    .unwrap();
    let manifest = library.join(KEY_FILES[0]);
    std::fs::write(
        &manifest,
        "[package]\nname = \"one\"\nversion = \"0.1.0\"\n[workspace]\n",
    )
    .unwrap();
    std::fs::write(
        manifest.with_extension("lock"),
        "version = 3\n[[package]]\nname = \"one\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let libraries = crate::dylint_libraries::library_directories(&root).unwrap();
    let fingerprint = closure_fingerprint(&root, &libraries).expect("fingerprint");
    let store_root = temp.path().join("store");
    let cache_dir = store_root.join(CLOSURE_CACHE_DIR);
    std::fs::create_dir_all(&cache_dir).unwrap();
    // A sentinel closure proves the hit path never ran `cargo metadata`.
    std::fs::write(
        cache_dir.join(format!("{fingerprint}.json")),
        serde_json::json!({"fingerprint": fingerprint, "closure": "sentinel"}).to_string(),
    )
    .unwrap();
    let inputs = StoreInputs::resolve_cached(&root, &store_root).expect("inputs");
    assert_eq!(inputs.closure, "sentinel");
}

#[test]
fn two_worktrees_produce_identical_closure_fingerprint() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let setup = |name: &str| {
        let root = temp.path().join(name);
        let library = root.join("dylints/one");
        std::fs::create_dir_all(library.join("src")).unwrap();
        std::fs::create_dir_all(root.join(".cargo")).unwrap();
        std::fs::write(
            root.join(".cargo/config.toml"),
            "[net]\ngit-fetch-with-cli = true\n",
        )
        .unwrap();
        std::fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = []\nexclude = [\"dylints/one\"]\n[workspace.metadata.dylint]\nlibraries = [{ path = \"dylints/*\" }]\n",
        )
        .unwrap();
        let manifest = library.join(KEY_FILES[0]);
        std::fs::write(
            &manifest,
            "[package]\nname = \"one\"\nversion = \"0.1.0\"\n[workspace]\n",
        )
        .unwrap();
        std::fs::write(
            manifest.with_extension("lock"),
            "version = 3\n[[package]]\nname = \"one\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        (root, vec![library])
    };
    let (root_a, libs_a) = setup("worktree-alpha");
    let (root_b, libs_b) = setup("worktree-beta");
    let fp_a = closure_fingerprint(&root_a, &libs_a).expect("fp_a");
    let fp_b = closure_fingerprint(&root_b, &libs_b).expect("fp_b");
    assert_eq!(
        fp_a, fp_b,
        "identical standalone lint workspaces at different checkout paths must share .closures-v2"
    );
}

/// soldr#5243: `soldr dylint store gc` (`gc::prune`) must also report and
/// remove excess inner `<lint-crate>-<16-hex>` variants inside live closures
/// while honoring `--dry-run`.
#[test]
fn gc_prune_evicts_excess_inner_variants_and_honors_dry_run() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let root = tmp.path().canonicalize().unwrap().join("store");
    let target = tmp.path().join("target");
    let key = root.join("nightly-2026-11-13-x86_64-unknown-linux-gnu-909fca1f8b245539");
    if link_libraries_dir(&target, &key).is_err() {
        return; // host cannot create directory links (unprivileged Windows)
    }
    gc::register_link(&target, &key).unwrap();
    let now = kernal_api::fs::FileTime::now().unix_seconds();
    let mut variants = Vec::new();
    for i in 0..4i64 {
        let dir = key.join(format!("ban_dirs_home_dir-{i:016x}"));
        std::fs::create_dir_all(dir.join("release")).unwrap();
        let file = dir.join("release/libban_dirs_home_dir.so");
        std::fs::write(&file, b"payload").unwrap();
        let stamp = kernal_api::fs::FileTime::from_unix_time(now - (i + 1) * 3600, 0);
        kernal_api::fs::set_file_mtime(&file, stamp).unwrap();
        kernal_api::fs::set_file_mtime(&dir.join("release"), stamp).unwrap();
        kernal_api::fs::set_file_mtime(&dir, stamp).unwrap();
        variants.push(dir);
    }

    let preview = gc::prune(&root, 4, true).unwrap().unwrap();
    assert_eq!(
        preview.len(),
        2,
        "dry-run must report 2 excess variants: {preview:?}"
    );
    assert!(
        variants.iter().all(|p| p.is_dir()),
        "dry-run must not delete any variant"
    );

    let removed = gc::prune(&root, 4, false).unwrap().unwrap();
    assert_eq!(
        removed, preview,
        "real run must remove the previewed variants"
    );
    assert!(key.is_dir(), "live parent closure must survive");
    assert!(variants[0].is_dir() && variants[1].is_dir());
    assert!(!variants[2].exists() && !variants[3].exists());
}

/// soldr#5243: nested `cargo build --target-dir <target>/dylint/libraries/<crate>-<16-hex>`
/// across distinct worktrees sharing a closure must alias every new variant to
/// one canonical `<closure>/<crate>` directory via relative symlinks, without
/// requiring `DYLINT_BUILDING_LIBRARIES=1` (`cargo-dylint` 6.6 compatibility),
/// while leaving pre-existing real variant directories and unrelated targets
/// untouched.
#[test]
fn nested_library_build_aliases_worktree_variants_to_single_canonical_dir() {
    let _env_guard = crate::TEST_PROCESS_ENV_LOCK.lock();
    let _clear_marker = crate::EnvVarGuard::remove(crate::core::EnvKey::DylintBuildingLibraries);

    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = crate::core::SoldrPaths::with_root(tmp.path().join("soldr"));
    let store = paths
        .root
        .join("dylint/libraries/nightly-2026-11-13-x86_64-unknown-linux-gnu-909fca1f8b245539");
    let target_a = tmp.path().join("wt-a/target");
    let target_b = tmp.path().join("wt-b/target");
    if link_libraries_dir(&target_a, &store).is_err() {
        return; // host cannot create directory links (unprivileged Windows)
    }
    link_libraries_dir(&target_b, &store).unwrap();
    seed::record_libraries(&store, &[PathBuf::from("dylints/ban_dirs_home_dir")]).unwrap();

    let canonical_store = store.canonicalize().unwrap();
    let expected_canonical = canonical_store.join(SHARED_TARGET_DIR);

    // Worktree A (`--target-dir <path>`): creates canonical dir + relative link.
    let args_a = vec![
        "build".to_string(),
        "--release".to_string(),
        "--target-dir".to_string(),
        target_a
            .join("dylint/libraries/ban_dirs_home_dir-4fe92a2a2dca99d8")
            .to_string_lossy()
            .into_owned(),
    ];
    let rewritten_a = prepare_nested_library_target_args(&paths, &args_a, true)
        .expect("worktree A variant must alias to canonical dir");
    assert_eq!(
        rewritten_a[3],
        expected_canonical.to_string_lossy(),
        "worktree A --target-dir must rewrite to canonical dir"
    );
    let link_a = canonical_store.join("ban_dirs_home_dir-4fe92a2a2dca99d8");
    assert!(crate::platform::fs::links::is_link_or_reparse(
        &std::fs::symlink_metadata(&link_a).unwrap()
    ));
    assert_eq!(
        std::fs::read_link(&link_a).unwrap(),
        Path::new(SHARED_TARGET_DIR),
        "alias must use a relative link inside the closure"
    );

    // Worktree B (`--target-dir=<path>`): aliases to the SAME canonical dir.
    let args_b = vec![
        "build".to_string(),
        "--release".to_string(),
        format!(
            "--target-dir={}",
            target_b
                .join("dylint/libraries/ban_dirs_home_dir-5b16690db33d06de")
                .display()
        ),
    ];
    let rewritten_b = prepare_nested_library_target_args(&paths, &args_b, true)
        .expect("worktree B variant must alias to same canonical dir");
    assert_eq!(
        rewritten_b[2],
        format!("--target-dir={}", expected_canonical.display())
    );
    let link_b = canonical_store.join("ban_dirs_home_dir-5b16690db33d06de");
    assert_eq!(link_b.canonicalize().unwrap(), expected_canonical);

    // Idempotent re-run on worktree A keeps returning the canonical dir.
    let rewritten_a_again = prepare_nested_library_target_args(&paths, &args_a, true)
        .expect("re-run on already-linked variant must stay canonical");
    assert_eq!(rewritten_a_again, rewritten_a);

    // Hyphenated crate name (`my-lint-<16-hex>` -> `shared`).
    let args_hyphen = vec![
        "build".to_string(),
        "--target-dir".to_string(),
        target_a
            .join("dylint/libraries/my-lint-0123456789abcdef")
            .to_string_lossy()
            .into_owned(),
    ];
    let rewritten_hyphen = prepare_nested_library_target_args(&paths, &args_hyphen, true)
        .expect("hyphenated crate name must alias cleanly");
    assert_eq!(rewritten_hyphen[2], expected_canonical.to_string_lossy());
}

/// soldr#5243: non-closure target dirs, non-build subcommands, calls outside an
/// active Dylint scope, and escaping symlinked canonical dirs must be rejected.
#[test]
fn nested_library_build_rejects_unrelated_targets_and_escaping_canonical_links() {
    let _env_guard = crate::TEST_PROCESS_ENV_LOCK.lock();
    let _clear_marker = crate::EnvVarGuard::remove(crate::core::EnvKey::DylintBuildingLibraries);

    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = crate::core::SoldrPaths::with_root(tmp.path().join("soldr"));
    let store = paths
        .root
        .join("dylint/libraries/nightly-2026-11-13-x86_64-unknown-linux-gnu-909fca1f8b245539");
    let target_a = tmp.path().join("wt-a/target");
    if link_libraries_dir(&target_a, &store).is_err() {
        return; // host cannot create directory links (unprivileged Windows)
    }
    seed::record_libraries(&store, &[PathBuf::from("dylints/ban_dirs_home_dir")]).unwrap();
    let canonical_store = store.canonicalize().unwrap();

    // Non-closure `--target-dir`, non-build subcommands, and non-Dylint scope.
    let external_parent = tmp.path().join("other-target");
    std::fs::create_dir_all(&external_parent).unwrap();
    let args_external = vec![
        "build".to_string(),
        "--target-dir".to_string(),
        external_parent
            .join("ban_dirs_home_dir-1111111111111111")
            .to_string_lossy()
            .into_owned(),
    ];
    assert_eq!(
        prepare_nested_library_target_args(&paths, &args_external, true),
        None
    );
    let args_check = vec![
        "check".to_string(),
        "--target-dir".to_string(),
        target_a
            .join("dylint/libraries/ban_dirs_home_dir-4fe92a2a2dca99d8")
            .to_string_lossy()
            .into_owned(),
    ];
    let args_new = vec![
        "build".to_string(),
        "--target-dir".to_string(),
        target_a
            .join("dylint/libraries/ban_dirs_home_dir-4fe92a2a2dca99d8")
            .to_string_lossy()
            .into_owned(),
    ];
    assert_eq!(
        prepare_nested_library_target_args(&paths, &args_check, true),
        None,
        "non-build subcommands must not alias --target-dir"
    );
    assert_eq!(
        prepare_nested_library_target_args(&paths, &args_new, false),
        None,
        "outside Dylint scope must not alias --target-dir"
    );

    // A symlinked canonical `<closure>/shared` pointing outside the closure must be rejected.
    let outside = tmp.path().join("outside-canonical");
    std::fs::create_dir_all(&outside).unwrap();
    let sentinel = outside.join("sentinel.txt");
    std::fs::write(&sentinel, b"keep").unwrap();
    let linked_canonical = canonical_store.join(SHARED_TARGET_DIR);
    if crate::platform::fs::links::create(&outside.to_string_lossy(), &linked_canonical, true)
        .is_ok()
    {
        let args_escaped = vec![
            "build".to_string(),
            "--target-dir".to_string(),
            target_a
                .join("dylint/libraries/escaped_lint-2222222222222222")
                .to_string_lossy()
                .into_owned(),
        ];
        assert_eq!(
            prepare_nested_library_target_args(&paths, &args_escaped, true),
            None,
            "escaping symlinked canonical dir must be rejected"
        );
        assert!(
            std::fs::symlink_metadata(canonical_store.join("escaped_lint-2222222222222222"))
                .is_err(),
            "no alias link may be created toward an escaping symlinked canonical dir"
        );
        assert!(sentinel.is_file(), "external target must never be touched");
    }
}

/// soldr#5243 + LINT-04 (#5767): idle pre-existing real `<closure>/<crate>-<16-hex>/`
/// directories are promoted to `<closure>/shared/` (scrubbing stale
/// `run-build-script-*` fingerprints) when absent, or retired in place when
/// `<closure>/shared/` already exists, and replaced by relative symlinks.
#[test]
fn nested_library_build_promotes_and_retires_idle_real_variants() {
    let _env_guard = crate::TEST_PROCESS_ENV_LOCK.lock();
    let _clear_marker = crate::EnvVarGuard::remove(crate::core::EnvKey::DylintBuildingLibraries);

    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = crate::core::SoldrPaths::with_root(tmp.path().join("soldr"));
    let store = paths
        .root
        .join("dylint/libraries/nightly-2026-11-13-x86_64-unknown-linux-gnu-909fca1f8b245539");
    let target_a = tmp.path().join("wt-a/target");
    if link_libraries_dir(&target_a, &store).is_err() {
        return; // host cannot create directory links (unprivileged Windows)
    }
    seed::record_libraries(&store, &[PathBuf::from("dylints/ban_dirs_home_dir")]).unwrap();
    let canonical_store = store.canonicalize().unwrap();
    let canonical_dir = canonical_store.join(SHARED_TARGET_DIR);

    // Case A: promote idle real variant when canonical dir does not exist yet.
    let v1 = canonical_store.join("ban_dirs_home_dir-1111111111111111");
    let fp = v1.join("release/.fingerprint/dep");
    std::fs::create_dir_all(&fp).unwrap();
    std::fs::write(fp.join("run-build-script-build-script-build"), b"old-path").unwrap();
    std::fs::write(fp.join("build-script-build-script-build"), b"compiled").unwrap();
    std::fs::write(v1.join("release/libban_dirs_home_dir.so"), b"v1-so").unwrap();

    let args_v1 = vec![
        "build".to_string(),
        "--release".to_string(),
        "--target-dir".to_string(),
        target_a
            .join("dylint/libraries/ban_dirs_home_dir-1111111111111111")
            .to_string_lossy()
            .into_owned(),
    ];
    let rewritten_v1 = prepare_nested_library_target_args(&paths, &args_v1, true)
        .expect("idle real variant must promote to canonical dir");
    assert_eq!(rewritten_v1[3], canonical_dir.to_string_lossy());
    assert!(canonical_dir.is_dir());
    assert_eq!(
        std::fs::read(canonical_dir.join("release/libban_dirs_home_dir.so")).unwrap(),
        b"v1-so"
    );
    assert!(
        !canonical_dir
            .join("release/.fingerprint/dep/run-build-script-build-script-build")
            .exists(),
        "promoted dir must scrub run-build-script-* fingerprints"
    );
    assert!(
        canonical_dir
            .join("release/.fingerprint/dep/build-script-build-script-build")
            .is_file(),
        "compiled build-script executable fingerprint must remain"
    );
    assert_eq!(
        std::fs::read_link(&v1).unwrap(),
        Path::new(SHARED_TARGET_DIR)
    );

    // Case B: retire idle duplicate real variant when canonical dir already exists.
    let v2 = canonical_store.join("ban_dirs_home_dir-2222222222222222");
    std::fs::create_dir_all(v2.join("release")).unwrap();
    std::fs::write(v2.join("release/libban_dirs_home_dir.so"), b"v2-dup").unwrap();

    let args_v2 = vec![
        "build".to_string(),
        "--target-dir".to_string(),
        target_a
            .join("dylint/libraries/ban_dirs_home_dir-2222222222222222")
            .to_string_lossy()
            .into_owned(),
    ];
    let rewritten_v2 = prepare_nested_library_target_args(&paths, &args_v2, true)
        .expect("idle duplicate real variant must retire into canonical alias");
    assert_eq!(rewritten_v2[2], canonical_dir.to_string_lossy());
    assert_eq!(
        std::fs::read_link(&v2).unwrap(),
        Path::new(SHARED_TARGET_DIR)
    );
    assert_eq!(
        std::fs::read(canonical_dir.join("release/libban_dirs_home_dir.so")).unwrap(),
        b"v1-so",
        "existing canonical dir contents must remain intact"
    );
    let leftover_retiring = std::fs::read_dir(&canonical_store)
        .unwrap()
        .flatten()
        .any(|e| e.file_name().to_string_lossy().starts_with(".retiring-"));
    assert!(
        !leftover_retiring,
        "retired duplicate directory must be removed"
    );
}

/// soldr#5243 follow-up: an active real variant holding `.cargo-lock` is not
/// migrated, while a broken or internal-only symlink at `<closure>/<crate>` is
/// unlinked (link-only) and replaced with a real canonical directory.
#[test]
fn nested_library_build_skips_active_variant_and_self_heals_internal_canonical_links() {
    let _env_guard = crate::TEST_PROCESS_ENV_LOCK.lock();
    let _clear_marker = crate::EnvVarGuard::remove(crate::core::EnvKey::DylintBuildingLibraries);

    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = crate::core::SoldrPaths::with_root(tmp.path().join("soldr"));
    let store = paths
        .root
        .join("dylint/libraries/nightly-2026-11-13-x86_64-unknown-linux-gnu-909fca1f8b245539");
    let target_a = tmp.path().join("wt-a/target");
    if link_libraries_dir(&target_a, &store).is_err() {
        return; // host cannot create directory links (unprivileged Windows)
    }
    seed::record_libraries(&store, &[PathBuf::from("dylints/active_lint")]).unwrap();
    let canonical_store = store.canonicalize().unwrap();

    // Active real variant holding release/.cargo-lock must be left untouched.
    let active_dir = canonical_store.join("active_lint-3333333333333333");
    std::fs::create_dir_all(active_dir.join("release")).unwrap();
    let lock_path = active_dir.join("release/.cargo-lock");
    std::fs::write(&lock_path, b"").unwrap();
    let lock_file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock_path)
        .unwrap();
    let _cargo_guard = kernal_api::platform::fs::try_lock_exclusive_owned(lock_file).unwrap();
    let args_active = vec![
        "build".to_string(),
        "--target-dir".to_string(),
        target_a
            .join("dylint/libraries/active_lint-3333333333333333")
            .to_string_lossy()
            .into_owned(),
    ];
    assert_eq!(
        prepare_nested_library_target_args(&paths, &args_active, true),
        None,
        "cargo-locked real variant must not be migrated"
    );
    assert!(!crate::platform::fs::links::is_link_or_reparse(
        &std::fs::symlink_metadata(&active_dir).unwrap()
    ));

    // Broken internal symlink at `<closure>/shared` self-heals into a real canonical dir.
    let broken_canonical = canonical_store.join(SHARED_TARGET_DIR);
    crate::platform::fs::links::create("missing_internal", &broken_canonical, true).unwrap();
    let args_healed = vec![
        "build".to_string(),
        "--target-dir".to_string(),
        target_a
            .join("dylint/libraries/healed_lint-4444444444444444")
            .to_string_lossy()
            .into_owned(),
    ];
    let rewritten_healed = prepare_nested_library_target_args(&paths, &args_healed, true)
        .expect("broken internal canonical symlink must self-heal");
    assert_eq!(rewritten_healed[2], broken_canonical.to_string_lossy());
    let healed_meta = std::fs::symlink_metadata(&broken_canonical).unwrap();
    assert!(healed_meta.is_dir() && !crate::platform::fs::links::is_link_or_reparse(&healed_meta));
    assert_eq!(
        std::fs::read_link(canonical_store.join("healed_lint-4444444444444444")).unwrap(),
        Path::new(SHARED_TARGET_DIR)
    );

    // Live internal-only symlink at `<closure>/shared` is unlinked without deleting its target.
    std::fs::remove_dir(&broken_canonical).unwrap();
    let internal_target = canonical_store.join("donor_dir");
    std::fs::create_dir_all(&internal_target).unwrap();
    std::fs::write(internal_target.join("keep.txt"), b"intact").unwrap();
    let internal_canonical = canonical_store.join(SHARED_TARGET_DIR);
    crate::platform::fs::links::create("donor_dir", &internal_canonical, true).unwrap();
    let args_internal = vec![
        "build".to_string(),
        "--target-dir".to_string(),
        target_a
            .join("dylint/libraries/internal_lint-5555555555555555")
            .to_string_lossy()
            .into_owned(),
    ];
    let rewritten_internal = prepare_nested_library_target_args(&paths, &args_internal, true)
        .expect("internal canonical symlink must self-heal into real dir");
    assert_eq!(rewritten_internal[2], internal_canonical.to_string_lossy());
    assert!(internal_target.join("keep.txt").is_file());
    let internal_meta = std::fs::symlink_metadata(&internal_canonical).unwrap();
    assert!(
        internal_meta.is_dir() && !crate::platform::fs::links::is_link_or_reparse(&internal_meta)
    );
}

/// Security regression: promoting an idle real variant scrubs real
/// `run-build-script-*` entries without following symlinks inside `.fingerprint`
/// or deleting external link targets.
#[test]
fn scrub_promoted_fingerprints_never_follows_symlinks() {
    let _env_guard = crate::TEST_PROCESS_ENV_LOCK.lock();
    let _clear_marker = crate::EnvVarGuard::remove(crate::core::EnvKey::DylintBuildingLibraries);

    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = crate::core::SoldrPaths::with_root(tmp.path().join("soldr"));
    let store = paths
        .root
        .join("dylint/libraries/nightly-2026-11-13-x86_64-unknown-linux-gnu-909fca1f8b245539");
    let target_a = tmp.path().join("wt-a/target");
    if link_libraries_dir(&target_a, &store).is_err() {
        return; // host cannot create directory links (unprivileged Windows)
    }
    seed::record_libraries(&store, &[PathBuf::from("dylints/safe_scrub")]).unwrap();
    let canonical_store = store.canonicalize().unwrap();

    let external_dir = tmp.path().join("external-sentinel");
    std::fs::create_dir_all(&external_dir).unwrap();
    std::fs::write(external_dir.join("keep.txt"), b"must-survive").unwrap();
    let external_pkg = tmp.path().join("external-pkg");
    std::fs::create_dir_all(&external_pkg).unwrap();
    std::fs::write(external_pkg.join("run-build-script-ext"), b"must-survive").unwrap();

    let variant_dir = canonical_store.join("safe_scrub-6666666666666666");
    let real_pkg = variant_dir.join("release/.fingerprint/demo-111");
    std::fs::create_dir_all(&real_pkg).unwrap();
    std::fs::write(real_pkg.join("run-build-script-local"), b"stale").unwrap();
    crate::platform::fs::links::create(
        &external_dir.to_string_lossy(),
        &real_pkg.join("run-build-script-link"),
        true,
    )
    .unwrap();
    crate::platform::fs::links::create(
        &external_pkg.to_string_lossy(),
        &variant_dir.join("release/.fingerprint/pkg-link"),
        true,
    )
    .unwrap();

    let args_scrub = vec![
        "build".to_string(),
        "--target-dir".to_string(),
        target_a
            .join("dylint/libraries/safe_scrub-6666666666666666")
            .to_string_lossy()
            .into_owned(),
    ];
    let rewritten = prepare_nested_library_target_args(&paths, &args_scrub, true)
        .expect("idle real variant must promote cleanly");
    let canonical_dir = canonical_store.join(SHARED_TARGET_DIR);
    assert_eq!(rewritten[2], canonical_dir.to_string_lossy());
    assert!(
        !canonical_dir
            .join("release/.fingerprint/demo-111/run-build-script-local")
            .exists(),
        "real run-build-script-* entry must be scrubbed"
    );
    assert!(
        std::fs::symlink_metadata(
            canonical_dir.join("release/.fingerprint/demo-111/run-build-script-link")
        )
        .is_err(),
        "symlinked run-build-script-* entry itself must be unlinked"
    );
    assert!(
        external_dir.join("keep.txt").is_file(),
        "external target of symlinked run-build-script-* must remain intact"
    );
    assert!(
        external_pkg.join("run-build-script-ext").is_file(),
        "symlinked package directory under .fingerprint must not be traversed"
    );
}

/// soldr#5286: a reader without the key lock must find the variant entry at
/// every step of a promotion and of a duplicate retirement.
#[test]
fn variant_entry_stays_a_directory_at_every_migration_step() {
    let probe = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let a = probe.path().join("a");
    let b = probe.path().join("b");
    std::fs::create_dir_all(&a).unwrap();
    std::fs::create_dir_all(&b).unwrap();
    match crate::platform::fs::links::exchange(&a, &b) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::Unsupported => return,
        Err(error) => panic!("exchange probe failed: {error}"),
    }
    let _env_guard = crate::TEST_PROCESS_ENV_LOCK.lock();
    let _clear_marker = crate::EnvVarGuard::remove(crate::core::EnvKey::DylintBuildingLibraries);

    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = crate::core::SoldrPaths::with_root(tmp.path().join("soldr"));
    let store = paths
        .root
        .join("dylint/libraries/nightly-2026-11-13-x86_64-unknown-linux-gnu-909fca1f8b245539");
    link_libraries_dir(&tmp.path().join("wt/target"), &store).unwrap();
    seed::record_libraries(&store, &[PathBuf::from("dylints/ban_dirs_home_dir")]).unwrap();
    let store = store.canonicalize().unwrap();

    for (case, hash) in [
        ("promote", "1111111111111111"),
        ("retire", "2222222222222222"),
    ] {
        let variant = store.join(format!("ban_dirs_home_dir-{hash}"));
        std::fs::create_dir_all(variant.join("release")).unwrap();
        let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        swap::STEP_HOOK.with(|hook| {
            let (seen, variant) = (seen.clone(), variant.clone());
            *hook.borrow_mut() = Some(Box::new(move || {
                seen.borrow_mut().push(variant.join("release").is_dir());
            }));
        });
        let args = vec![
            "build".to_string(),
            "--target-dir".to_string(),
            variant.to_string_lossy().into_owned(),
        ];
        let rewritten = prepare_nested_library_target_args(&paths, &args, true);
        swap::STEP_HOOK.with(|hook| *hook.borrow_mut() = None);

        assert!(rewritten.is_some(), "{case}: variant must migrate");
        let seen = seen.borrow();
        assert!(!seen.is_empty(), "{case}: hook never ran");
        assert!(
            seen.iter().all(|present| *present),
            "{case}: variant entry was missing between steps: {seen:?}"
        );
    }
}

/// soldr#5286: the link staged at the canonical path by a promotion that died
/// before its exchange must not block later promotions.
#[test]
fn a_leftover_staged_self_link_is_replaced() {
    if !crate::platform::fs::links::REPLACE_IS_ATOMIC {
        return; // no atomic swap on this host
    }
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let parent = tmp.path().canonicalize().unwrap();
    let canonical = parent.join("ban_dirs_home_dir");
    crate::platform::fs::links::create("ban_dirs_home_dir", &canonical, true).unwrap();

    assert!(sanitize_canonical_dir(&parent, &canonical));
    assert!(std::fs::symlink_metadata(&canonical).is_err());
}

/// Security regression: broken multi-hop escaping symlinks and symlink loops
/// at `<closure>/<crate>` are strictly rejected untouched.
#[test]
fn sanitize_canonical_dir_rejects_multihop_escape_and_loops() {
    let _env_guard = crate::TEST_PROCESS_ENV_LOCK.lock();
    let _clear_marker = crate::EnvVarGuard::remove(crate::core::EnvKey::DylintBuildingLibraries);

    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = crate::core::SoldrPaths::with_root(tmp.path().join("soldr"));
    let store = paths
        .root
        .join("dylint/libraries/nightly-2026-11-13-x86_64-unknown-linux-gnu-909fca1f8b245539");
    let target_a = tmp.path().join("wt-a/target");
    if link_libraries_dir(&target_a, &store).is_err() {
        return; // host cannot create directory links (unprivileged Windows)
    }
    seed::record_libraries(&store, &[PathBuf::from("dylints/multihop_lint")]).unwrap();
    let canonical_store = store.canonicalize().unwrap();

    let external_dir = tmp.path().join("external-sentinel");
    std::fs::create_dir_all(&external_dir).unwrap();
    let hop = canonical_store.join("hop");
    crate::platform::fs::links::create(&external_dir.to_string_lossy(), &hop, true).unwrap();
    let multihop_canonical = canonical_store.join(SHARED_TARGET_DIR);
    crate::platform::fs::links::create("hop/missing", &multihop_canonical, true).unwrap();
    let args_multihop = vec![
        "build".to_string(),
        "--target-dir".to_string(),
        target_a
            .join("dylint/libraries/multihop_lint-7777777777777777")
            .to_string_lossy()
            .into_owned(),
    ];
    assert_eq!(
        prepare_nested_library_target_args(&paths, &args_multihop, true),
        None,
        "broken multi-hop escaping symlink must be rejected"
    );
    assert!(
        crate::platform::fs::links::is_link_or_reparse(
            &std::fs::symlink_metadata(&multihop_canonical).unwrap()
        ),
        "rejected multi-hop escaping symlink must remain untouched"
    );

    crate::platform::fs::links::remove(&multihop_canonical).unwrap();
    crate::platform::fs::links::create("loop_b", &canonical_store.join("loop_a"), true).unwrap();
    crate::platform::fs::links::create("loop_a", &canonical_store.join("loop_b"), true).unwrap();
    let loop_canonical = canonical_store.join(SHARED_TARGET_DIR);
    crate::platform::fs::links::create("loop_a", &loop_canonical, true).unwrap();
    let args_loop = vec![
        "build".to_string(),
        "--target-dir".to_string(),
        target_a
            .join("dylint/libraries/loop_lint-8888888888888888")
            .to_string_lossy()
            .into_owned(),
    ];
    assert_eq!(
        prepare_nested_library_target_args(&paths, &args_loop, true),
        None,
        "looping canonical symlink must be rejected"
    );
    assert!(
        crate::platform::fs::links::is_link_or_reparse(
            &std::fs::symlink_metadata(&loop_canonical).unwrap()
        ),
        "rejected looping canonical symlink must remain untouched"
    );
}

/// soldr#5296: a share that fails must not leave a link to a removed store,
/// or the local build cannot create `dylint/libraries` on any later run.
#[test]
fn a_failed_share_removes_a_dangling_libraries_link() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let root = tmp.path().join("ws");
    workspace(&root);
    let paths = crate::core::SoldrPaths::with_root(tmp.path().join("soldr"));
    let store_root = paths.root.join("dylint/libraries");
    std::fs::create_dir_all(&store_root).unwrap();
    // A file where the lock directory belongs makes the share fail.
    std::fs::write(store_root.join(".locks"), []).unwrap();
    let target = tmp.path().join("target");
    let link = target.join("dylint/libraries");
    std::fs::create_dir_all(target.join("dylint")).unwrap();
    if crate::platform::fs::links::create("removed-store", &link, true).is_err() {
        return; // host cannot create directory links (unprivileged Windows)
    }

    let args = vec!["dylint".to_string(), "--all".to_string()];
    let publisher = gc::lock_key(&link).unwrap();
    assert!(share_library_build(&paths, &root, Some(&target), "nightly", &args).is_none());
    std::fs::read_link(&link).expect("cleanup must not race an active publisher");
    drop(publisher);
    assert!(share_library_build(&paths, &root, Some(&target), "nightly", &args).is_none());
    std::fs::create_dir_all(&link).expect("the local build can create the directory");
}

/// soldr#5296: pruning is opportunistic. A key without backlinks made it fail
/// with `NotFound` on every run, which abandoned sharing.
#[test]
fn a_failed_prune_does_not_stop_sharing() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let root = tmp.path().join("ws");
    workspace(&root);
    let paths = crate::core::SoldrPaths::with_root(tmp.path().join("soldr"));
    for index in 0..(DEFAULT_STORE_KEEP as i64 + 2) {
        let key = paths.root.join(format!("dylint/libraries/key-{index}"));
        std::fs::create_dir_all(&key).unwrap();
        std::fs::write(key.join(".last-used"), []).unwrap();
        kernal_api::fs::set_file_mtime(
            &key.join(".last-used"),
            kernal_api::fs::FileTime::from_unix_time(100 + index, 0),
        )
        .unwrap();
    }
    let target = tmp.path().join("target");
    if link_libraries_dir(&tmp.path().join("probe"), &tmp.path().join("probe-store")).is_err() {
        return; // host cannot create directory links (unprivileged Windows)
    }

    let args = vec!["dylint".to_string(), "--all".to_string()];
    let lease = share_library_build(&paths, &root, Some(&target), "nightly", &args);
    assert!(lease.is_some(), "a prune error must not abandon sharing");
}

/// soldr#5656: `closure_fingerprint` must include `PKG_CONFIG_*` and
/// `SOLDR_*_SYSROOT` so changing sysroot/pkg-config state never reuses a stale
/// closure entry.
#[test]
fn closure_fingerprint_tracks_pkg_config_and_soldr_sysroot_env() {
    let _guard = crate::TEST_PROCESS_ENV_LOCK.lock();
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let root = tmp.path();
    let library = root.join("one");
    std::fs::create_dir_all(library.join("src")).unwrap();
    let manifest = library.join(KEY_FILES[0]);
    std::fs::write(
        &manifest,
        "[package]\nname = \"one\"\nversion = \"0.1.0\"\n[workspace]\n",
    )
    .unwrap();
    std::fs::write(
        manifest.with_extension("lock"),
        "version = 3\n[[package]]\nname = \"one\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let libraries = vec![library];
    let baseline = closure_fingerprint(root, &libraries).expect("baseline fingerprint");

    {
        let _pkg =
            crate::EnvVarGuard::set(crate::core::EnvKey::PkgConfigLibdir, "/conda/lib/pkgconfig");
        let with_pkg = closure_fingerprint(root, &libraries).expect("pkg-config fingerprint");
        assert_ne!(
            baseline, with_pkg,
            "soldr#5656: PKG_CONFIG_LIBDIR must change closure_fingerprint"
        );
    }
    {
        let _sysroot = crate::EnvVarGuard::set(crate::core::EnvKey::SoldrGnuLinuxSysroot, "system");
        let with_sysroot = closure_fingerprint(root, &libraries).expect("sysroot fingerprint");
        assert_ne!(
            baseline, with_sysroot,
            "soldr#5656: SOLDR_GNU_LINUX_SYSROOT must change closure_fingerprint"
        );
    }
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

/// LINT-03 (soldr#5767): bare `nightly-YYYY-MM-DD` and host-qualified
/// `nightly-YYYY-MM-DD-<host>` must hash and name the exact same single-triple
/// store directory.
#[test]
fn lint_03_bare_and_host_qualified_channel_share_single_triple_store_dir() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let root = tmp.path().join("workspace");
    workspace(&root);
    let store = tmp.path().join("store");
    let triple = "x86_64-unknown-linux-gnu";
    let bare = store_dir_for_target(&store, &root, "nightly-2026-11-13", triple).unwrap();
    let qualified = store_dir_for_target(
        &store,
        &root,
        "nightly-2026-11-13-x86_64-unknown-linux-gnu",
        triple,
    )
    .unwrap();
    assert_eq!(bare, qualified, "host-qualified channel split store key");
    let name = qualified.file_name().unwrap().to_string_lossy();
    assert!(
        !name.contains(&format!("{triple}-{triple}")),
        "double host-triple in store dir name: {name}"
    );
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
