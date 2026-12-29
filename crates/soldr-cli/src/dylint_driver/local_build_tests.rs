use super::*;
use crate::core::EnvKey;
use std::ffi::OsStr;

fn fixture_tools(root: &Path) {
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    for tool in ["cargo", "rustc"] {
        std::fs::write(
            bin.join(format!("{tool}{}", std::env::consts::EXE_SUFFIX)),
            [],
        )
        .unwrap();
    }
}

#[test]
fn driver_command_ignores_stable_overrides() {
    let plan = DylintToolchainPlan::identity(
        "nightly-2026-08-15".into(),
        "nightly".into(),
        "fixture".into(),
    );
    let qualified = qualified_driver_channel(&plan).unwrap();
    let cwd = std::env::current_dir().unwrap();
    if cwd.join("driver-command-fixture").is_file() {
        check_driver_command(&cwd, &plan, &qualified);
        return;
    }

    // Re-enter this test in a child so the resolver sees real overrides
    // without changing process-global state in the test harness.
    for key in [EnvKey::RustupHome, EnvKey::SoldrRustupHome] {
        let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let root = temp.path();
        let home = root.join("rustup");
        let stable = root.join("stable");
        fixture_tools(&stable);
        if key == EnvKey::RustupHome {
            fixture_tools(&home.join("toolchains").join(&qualified));
        } else {
            let lower = root.join("lower");
            let source = lower.join("toolchains").join(&plan.channel);
            fixture_tools(&source);
            std::fs::write(source.join(crate::core::scope::LOWER_TOOLCHAIN_STAMP), []).unwrap();
            crate::core::scope::mount_lower_toolchains(root, &home, &lower).unwrap();
        }
        std::fs::write(root.join("driver-command-fixture"), []).unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .current_dir(root)
            .args([
                "--exact",
                "dylint_driver::local_build::tests::driver_command_ignores_stable_overrides",
                "--nocapture",
            ])
            .env_remove_key(EnvKey::SoldrScope)
            .env_remove_key(EnvKey::RustupHome)
            .env_remove_key(EnvKey::SoldrRustupHome)
            .env_key(key, &home)
            .env_key(EnvKey::RustupToolchain, "stable")
            .env_key(
                EnvKey::SoldrRealCargo,
                path_toolchain_binary(&stable, "cargo").unwrap(),
            )
            .env_key(
                EnvKey::SoldrRealRustc,
                path_toolchain_binary(&stable, "rustc").unwrap(),
            )
            .env_remove_key(EnvKey::SoldrTestCargoBin)
            .env_remove_key(EnvKey::SoldrTestRustcBin);
        let output =
            crate::core::command_output_with_timeout(&mut child, "driver command fixture").unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{output:?}"
        );
    }
}

fn check_driver_command(cwd: &Path, plan: &DylintToolchainPlan, qualified: &str) {
    let home = crate::dylint_rustup_home::dylint_rustup_home().unwrap();
    assert_eq!(
        home.canonicalize().unwrap(),
        cwd.join("rustup").canonicalize().unwrap()
    );
    let name = if cwd.join("lower").exists() {
        &plan.channel
    } else {
        qualified
    };
    let root = home.join("toolchains").join(name);
    let cargo = path_toolchain_binary(&root, "cargo").unwrap();
    let rustc = path_toolchain_binary(&root, "rustc").unwrap();
    let command = driver_build_command(&home, plan, qualified, cwd).unwrap();
    let env: std::collections::HashMap<_, _> = command.get_envs().collect();
    assert_eq!(
        (command.get_program(), env[OsStr::new(EnvKey::Rustc.name())]),
        (cargo.as_os_str(), Some(rustc.as_os_str()))
    );
    assert_eq!(
        env[OsStr::new(EnvKey::RustupHome.name())],
        Some(home.as_os_str())
    );
    assert_eq!(
        env[OsStr::new(EnvKey::RustupToolchain.name())],
        Some(OsStr::new(qualified))
    );
    if crate::platform::host::facts::os() != crate::platform::host::facts::HostOs::Windows {
        let rpath = format!("-Wl,-rpath,{}", root.join("lib").display());
        assert!([EnvKey::Rustflags, EnvKey::CargoEncodedRustflags]
            .iter()
            .any(|key| {
                env.get(OsStr::new(key.name()))
                    .copied()
                    .flatten()
                    .is_some_and(|flags| flags.to_string_lossy().contains(&rpath))
            }));
    }
    for (tool, key) in [
        ("cargo", EnvKey::SoldrRealCargo),
        ("rustc", EnvKey::SoldrRealRustc),
    ] {
        assert_eq!(env[OsStr::new(key.name())], None);
        assert_eq!(
            crate::resolve_toolchain_binary_for_channel(tool, Some(qualified))
                .unwrap()
                .as_os_str(),
            key.get_os().unwrap()
        );
    }
}

#[test]
fn driver_build_workspace_prefers_canonical_work_root_and_falls_back_deterministically() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = SoldrPaths::with_root(temp.path().join("soldr"));
    let canonical = temp.path().join("opt-forge-work");
    std::fs::create_dir_all(&canonical).unwrap();

    let canonical_ws = resolve_driver_build_workspace(
        &paths,
        Some(&canonical),
        "nightly-2026-11-13-x86_64-unknown-linux-gnu",
        "6.6.0",
    )
    .expect("canonical workspace");
    assert_eq!(
        canonical_ws.kind,
        DriverBuildWorkspaceKind::CanonicalForgeWork
    );
    assert_eq!(
        canonical_ws.root,
        canonical
            .join("soldr-dylint-driver-build")
            .join("v6.6.0-nightly-2026-11-13-x86_64-unknown-linux-gnu")
    );

    let managed_ws = resolve_driver_build_workspace(
        &paths,
        Some(&temp.path().join("missing-canonical-root")),
        "nightly-2026-11-13-x86_64-unknown-linux-gnu",
        "6.6.0",
    )
    .expect("managed workspace fallback");
    assert_eq!(managed_ws.kind, DriverBuildWorkspaceKind::SoldrManaged);
    assert_eq!(
        managed_ws.root,
        paths
            .root
            .join("dylint")
            .join("driver-build")
            .join("v6.6.0-nightly-2026-11-13-x86_64-unknown-linux-gnu")
    );
    // Repeated resolution produces the exact same deterministic path (no random tempdir).
    let repeat_ws = resolve_driver_build_workspace(
        &paths,
        None,
        "nightly-2026-11-13-x86_64-unknown-linux-gnu",
        "6.6.0",
    )
    .expect("deterministic repeat");
    assert_eq!(managed_ws, repeat_ws);
}

#[test]
fn driver_build_workspace_rejects_traversal_segments() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = SoldrPaths::with_root(temp.path().join("soldr"));
    assert!(resolve_driver_build_workspace(&paths, None, "../escape", "6.6.0").is_err());
    assert!(resolve_driver_build_workspace(&paths, None, "nightly-2026-11-13", "6.6/0").is_err());
}

#[test]
fn shared_driver_cache_hits_on_matching_sha256_and_rejects_corruption() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = SoldrPaths::with_root(temp.path().join("soldr"));
    let node_cache = temp.path().join("forge-node");
    let plan = DylintToolchainPlan::identity(
        "nightly-2026-11-13".into(),
        "1.97.0-nightly".into(),
        "deadbeef1234".into(),
    );
    let marker = local_driver_build_marker(&plan, "6.6.0", "x86_64-unknown-linux-gnu");
    let key = driver_cache_key(&marker);
    assert_eq!(
        key.len(),
        64,
        "driver cache key should be a sha256 hex digest"
    );

    // Changing compiler commit changes the cache key.
    let mut other_marker = marker.clone();
    other_marker.compiler_commit = "cafebabe5678".into();
    assert_ne!(driver_cache_key(&other_marker), key);

    let cache_dir = shared_driver_cache_dir(&paths, Some(&node_cache), &key);
    assert_eq!(
        probe_shared_driver_cache(&cache_dir, &marker),
        SharedDriverCacheOutcome::Miss
    );

    let fake_driver = temp.path().join("built-driver");
    std::fs::write(&fake_driver, b"driver-elf-bytes-v1").unwrap();
    let sha = publish_shared_driver_cache(&cache_dir, &marker, &fake_driver).expect("publish");
    assert_eq!(
        probe_shared_driver_cache(&cache_dir, &marker),
        SharedDriverCacheOutcome::Hit {
            binary: cache_dir.join(SHARED_DRIVER_CACHE_PAYLOAD_NAME),
            sha256: sha.clone(),
        }
    );
    // Different marker misses even in the same directory.
    assert_eq!(
        probe_shared_driver_cache(&cache_dir, &other_marker),
        SharedDriverCacheOutcome::Miss
    );

    // Tampering with payload bytes fails closed as Corrupt.
    std::fs::write(
        cache_dir.join(SHARED_DRIVER_CACHE_PAYLOAD_NAME),
        b"corrupted-bytes",
    )
    .unwrap();
    assert!(matches!(
        probe_shared_driver_cache(&cache_dir, &marker),
        SharedDriverCacheOutcome::Corrupt { expected, actual }
            if expected == sha && actual != sha
    ));
}

/// ADV5-08 RED -> GREEN: concurrent `publish_shared_driver_cache` +
/// `probe_shared_driver_cache` threads must serialize via `.publish.lock` and
/// unique nonced temp files, never observing `SharedDriverCacheOutcome::Corrupt`.
#[test]
fn adv5_08_concurrent_shared_driver_cache_publish_and_probe_never_tear() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let cache_dir = temp.path().join("shared-cache");
    let plan = DylintToolchainPlan::identity(
        "nightly-2026-11-13".into(),
        "1.97.0-nightly".into(),
        "feedface1234".into(),
    );
    let marker = local_driver_build_marker(&plan, "6.6.0", "x86_64-unknown-linux-gnu");
    let bin_a = temp.path().join("bin-a");
    let bin_b = temp.path().join("bin-b");
    std::fs::write(&bin_a, vec![0xAAu8; 64 * 1024]).unwrap();
    std::fs::write(&bin_b, vec![0xBBu8; 64 * 1024]).unwrap();

    let mut handles = Vec::new();
    for worker in 0..4 {
        let dir = cache_dir.clone();
        let m = marker.clone();
        let src = if worker % 2 == 0 {
            bin_a.clone()
        } else {
            bin_b.clone()
        };
        handles.push(std::thread::spawn(move || {
            for _ in 0..15 {
                publish_shared_driver_cache(&dir, &m, &src).expect("locked publish must succeed");
                match probe_shared_driver_cache(&dir, &m) {
                    SharedDriverCacheOutcome::Hit { .. } => {}
                    other @ SharedDriverCacheOutcome::Miss
                    | other @ SharedDriverCacheOutcome::Corrupt { .. } => {
                        panic!("ADV5-08: concurrent probe observed torn state: {other:?}")
                    }
                }
            }
        }));
    }
    for handle in handles {
        handle.join().unwrap();
    }
    assert!(cache_dir.join(SHARED_DRIVER_CACHE_LOCK_NAME).is_file());
}
