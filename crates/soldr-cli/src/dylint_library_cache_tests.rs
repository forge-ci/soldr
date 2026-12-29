use super::*;

#[test]
fn compile_requests_choose_source_for_lints_and_target_for_registry_dependencies() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let source = tmp.path().join("checkout");
    let target = tmp.path().join("store/channel");
    for (manifest, expected, building, remap) in [
        (source.join("dylints/one"), source.clone(), "1", "auto"),
        (tmp.path().join("registry/dep"), target.clone(), "1", "auto"),
        (
            tmp.path().join("checkout-other/lint"),
            target.clone(),
            "1",
            "auto",
        ),
        (source.join("dylints/one"), target.clone(), "0", "auto"),
        (source.join("dylints/one"), target.clone(), "1", "off"),
    ] {
        let mut env = vec![
            SessionEnvVar {
                key: BUILDING_LIBRARIES.into(),
                value: building.into(),
            },
            SessionEnvVar {
                key: SOURCE_ROOT.into(),
                value: source.to_string_lossy().into_owned(),
            },
            SessionEnvVar {
                key: "CARGO_MANIFEST_DIR".into(),
                value: manifest.to_string_lossy().into_owned(),
            },
            SessionEnvVar {
                key: "ZCCACHE_PATH_REMAP".into(),
                value: remap.into(),
            },
            SessionEnvVar {
                key: "ZCCACHE_WORKTREE_ROOT".into(),
                value: target.to_string_lossy().into_owned(),
            },
        ];
        apply_compile_root(&mut env);
        assert_eq!(Path::new(&env[4].value), expected);
    }
}

#[test]
fn disabled_path_remapping_keeps_the_callers_root() {
    let mut command = Command::new("fixture");
    command
        .env_key(crate::core::EnvKey::ZccachePathRemap, "off")
        .env_key(crate::core::EnvKey::ZccacheWorktreeRoot, "caller-root");
    apply_target_remap(
        &mut command,
        &["build".into(), "--target-dir=other-root".into()],
    );
    assert!(command
        .get_envs()
        .any(|(name, value)| name == "ZCCACHE_WORKTREE_ROOT"
            && value == Some(std::ffi::OsStr::new("caller-root"))));
}

#[test]
fn library_target_args_and_remap_use_the_physical_store() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let store = tmp.path().join("store/nightly-host-key");
    let target = tmp.path().join("checkout/target");
    std::fs::create_dir_all(&store).unwrap();
    crate::dylint_library_store::link_libraries_dir(&target, &store).unwrap();
    let linked = target.join("dylint/libraries/nightly-host");
    let store = store.join("nightly-host");
    let args = vec![
        "build".into(),
        "--release".into(),
        "--target-dir".into(),
        linked.to_string_lossy().into_owned(),
    ];
    let args = canonical_target_args(&args);
    let store = store.canonicalize().unwrap();
    assert_eq!(Path::new(&args[3]), store);
    let mut command = Command::new("fixture");
    command
        .current_dir(tmp.path())
        .env_key(crate::core::EnvKey::ZccachePathRemap, "auto");
    apply_target_remap(&mut command, &args);
    assert!(command
        .get_envs()
        .any(|(name, value)| name == "ZCCACHE_WORKTREE_ROOT" && value == Some(store.as_os_str())));
    let equals =
        canonical_target_args(&["build".into(), format!("--target-dir={}", linked.display())]);
    assert_eq!(equals[1], format!("--target-dir={}", store.display()));
}

#[test]
fn managed_dylint_binary_uses_one_registry_home_and_host_binary_keeps_caller_home() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = SoldrPaths::with_root(tmp.path().join("soldr"));
    let mut command = Command::new("fixture");
    command.env_key(crate::core::EnvKey::CargoHome, tmp.path().join("caller"));
    apply_homes(
        &mut command,
        &crate::fetch::managed_rustup_home(&paths).join("toolchains/nightly/bin/cargo"),
        &paths,
        None,
    );
    assert!(command.get_envs().any(|(name, value)| name == "CARGO_HOME"
        && value == Some(crate::fetch::managed_cargo_home(&paths).as_os_str())));
    let mut host = Command::new("fixture");
    host.env_key(crate::core::EnvKey::CargoHome, tmp.path().join("caller"));
    apply_homes(&mut host, &tmp.path().join("host/bin/cargo"), &paths, None);
    assert!(host.get_envs().any(|(name, value)| name == "CARGO_HOME"
        && value == Some(tmp.path().join("caller").as_os_str())));
}

#[test]
fn explicitly_selected_registry_home_is_preserved() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = SoldrPaths::with_root(tmp.path().join("soldr"));
    let caller = tmp.path().join("private-registry");
    let binary = crate::fetch::managed_rustup_home(&paths).join("toolchains/nightly/bin/cargo");
    let mut command = Command::new("fixture");
    command.env_key(crate::core::EnvKey::CargoHome, &caller);
    apply_homes(&mut command, &binary, &paths, Some(caller.as_os_str()));
    assert!(command
        .get_envs()
        .any(|(name, value)| name == "CARGO_HOME" && value == Some(caller.as_os_str())));
}

/// LINT-04 (soldr#5767): lint libraries inside one closure store must share
/// ONE `ZCCACHE_WORKTREE_ROOT` (the closure store root) so registry crates like
/// `cfg_if` and `toml_writer` do not split `ContextInstanceKey` per library.
#[test]
fn lint_04_closure_libraries_share_single_zccache_worktree_root() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let store = tmp
        .path()
        .join("store/nightly-2026-11-13-x86_64-unknown-linux-gnu-3c5d9e34cdf3cebd");
    std::fs::create_dir_all(store.join(".soldr-libraries")).unwrap();
    let lib_a = store.join("ban_tmp_literal");
    let lib_b = store.join("ban_unbounded_sync");
    std::fs::create_dir_all(&lib_a).unwrap();
    std::fs::create_dir_all(&lib_b).unwrap();
    let expected_root = store.canonicalize().unwrap();

    for target_dir in [&lib_a, &lib_b] {
        let args = vec![
            "build".into(),
            "--release".into(),
            "--target-dir".into(),
            target_dir.to_string_lossy().into_owned(),
        ];
        let mut command = Command::new("fixture");
        command
            .current_dir(tmp.path())
            .env_key(crate::core::EnvKey::ZccachePathRemap, "auto");
        apply_target_remap(&mut command, &args);
        let root = command
            .get_envs()
            .find_map(|(k, v)| (k == "ZCCACHE_WORKTREE_ROOT").then_some(v))
            .flatten()
            .map(std::path::PathBuf::from)
            .expect("ZCCACHE_WORKTREE_ROOT must be set");
        assert_eq!(
            root.canonicalize().unwrap(),
            expected_root,
            "all libraries in one closure store must share the closure store as ZCCACHE_WORKTREE_ROOT"
        );
    }
}

/// ADV5-07 RED -> GREEN: a directory literally named `"shared"` outside a
/// closure store (no `.soldr-libraries` in parent) must NOT be stripped to its
/// parent, and `apply_compile_root` must canonicalize symlinked worktree roots
/// so `CARGO_MANIFEST_DIR` matches across symlinks.
#[test]
fn adv5_07_non_store_shared_dir_preserved_and_symlinked_worktree_remaps() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let plain_shared = tmp.path().join("workspace/shared");
    std::fs::create_dir_all(&plain_shared).unwrap();
    assert_eq!(
        shared_closure_worktree_root(&plain_shared),
        plain_shared,
        "ADV5-07: arbitrary 'shared' directory outside a closure store must not be stripped"
    );

    let real_ws = tmp.path().join("real-worktree");
    let lint_dir = real_ws.join("dylints/demo");
    std::fs::create_dir_all(&lint_dir).unwrap();
    let symlink_ws = tmp.path().join("symlink-worktree");
    if crate::platform::fs::links::create(&real_ws.to_string_lossy(), &symlink_ws, true).is_err() {
        return;
    }
    let canon_ws = real_ws.canonicalize().unwrap();
    let canon_lint = lint_dir.canonicalize().unwrap();
    let mut env = vec![
        SessionEnvVar {
            key: BUILDING_LIBRARIES.into(),
            value: "1".into(),
        },
        SessionEnvVar {
            key: SOURCE_ROOT.into(),
            value: symlink_ws.to_string_lossy().into_owned(),
        },
        SessionEnvVar {
            key: "CARGO_MANIFEST_DIR".into(),
            value: canon_lint.to_string_lossy().into_owned(),
        },
        SessionEnvVar {
            key: "ZCCACHE_PATH_REMAP".into(),
            value: "auto".into(),
        },
        SessionEnvVar {
            key: "ZCCACHE_WORKTREE_ROOT".into(),
            value: tmp.path().join("store").to_string_lossy().into_owned(),
        },
    ];
    apply_compile_root(&mut env);
    assert_eq!(
        Path::new(&env[4].value),
        canon_ws.as_path(),
        "ADV5-07: symlinked SOURCE_ROOT must match canonicalized CARGO_MANIFEST_DIR"
    );
}
