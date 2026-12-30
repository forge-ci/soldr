//! Regression for #4184: sanitized library builds retain the managed route.
use super::*;

#[test]
fn dylint_library_child_keeps_wrapper_route_and_store_remap_after_sanitizing() {
    let _lock = crate::TEST_PROCESS_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _native = crate::EnvVarGuard::set(crate::core::EnvKey::SoldrNativeCache, "0");
    let _library = crate::EnvVarGuard::set(crate::core::EnvKey::DylintBuildingLibraries, "1");
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = SoldrPaths::with_root(tmp.path().join("soldr"));
    let target = tmp.path().join("store/toolchain");
    std::fs::create_dir_all(&target).unwrap();
    let mut command = std::process::Command::new("fixture");
    command
        .args(["build", "--release", "--target-dir"])
        .arg(&target);
    let runtime = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let wrapper = crate::zccache::RustcWrapperPlan::ManagedZccache(Box::new(
            crate::zccache::ManagedZccacheWrapperPlan {
                session: crate::build_cache_session::BuildCacheSession {
                    cache_dir: tmp.path().join("cache"),
                    session_id: "fixture".into(),
                    session_log_path: tmp.path().join("log"),
                    journal_path: tmp.path().join("journal"),
                    fresh_units: Default::default(),
                    final_stats: Default::default(),
                    session_stats_path: tmp.path().join("stats"),
                },
                child_env: crate::zccache::ZccacheChildEnv {
                    path_remap: Some("auto"),
                    worktree_root: Some(tmp.path().join("checkout")),
                    materialization_mode: None,
                    frontend_jobs: None,
                },
                wrapper_path: tmp.path().join("shims/rustc"),
                daemon_path: tmp.path().join("soldr-daemon"),
                broker_service_name: "soldr-daemon-library-fixture".into(),
            },
        ));
        let prefetch =
            cache_plan::CargoCachePlanPrefetch::Pending(kernal_api::rt::tokio::spawn(async {
                Ok(wrapper)
            }));
        finalize_child_cache_plan(
            &mut command,
            prefetch,
            true,
            None,
            crate::dylint_library_cache::DylintCacheScope {
                active: true,
                dependency_cook: false,
            },
            &paths,
            &mut crate::startup_profile::WrapperProfile::new(),
        )
        .await
        .unwrap();
    });
    // These are exactly the variables dylint_internal 6.2 sanitizes, plus
    // RUSTFLAGS removed by cargo-dylint before building metadata entries.
    for name in [
        crate::core::EnvKey::Cargo,
        crate::core::EnvKey::Rustc,
        crate::core::EnvKey::RustupToolchain,
        crate::core::EnvKey::Rustflags,
    ] {
        use crate::core::CommandEnvExt as _;
        command.env_remove_key(name);
    }
    let get = |key: &str| {
        command
            .get_envs()
            .find_map(|(name, value)| (name == key).then_some(value))
            .flatten()
    };
    let expected = paths
        .versioned_shims_dir()
        .join(format!("soldr-dylint{}", std::env::consts::EXE_SUFFIX));
    assert_eq!(get("RUSTC_WRAPPER"), Some(expected.as_os_str()));
    assert_eq!(
        get(crate::wrapper_identity::EFFECTIVE_WRAPPER_ENV),
        Some(expected.as_os_str())
    );
    assert_eq!(
        get("SOLDR_BROKER_SERVICE"),
        Some(std::ffi::OsStr::new("soldr-daemon-library-fixture"))
    );
    assert_eq!(get("SOLDR_CACHE_ENABLED"), Some(std::ffi::OsStr::new("1")));
    assert_eq!(get("ZCCACHE_WORKTREE_ROOT"), Some(target.as_os_str()));
}

fn finalize_fixture_command(
    tmp: &Path,
    paths: &SoldrPaths,
    checkout: &Path,
    args: &[&str],
    dylint: crate::dylint_library_cache::DylintCacheScope,
) -> std::process::Command {
    let runtime = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut command = std::process::Command::new("fixture");
    command.args(args);
    runtime.block_on(async {
        let wrapper = crate::zccache::RustcWrapperPlan::ManagedZccache(Box::new(
            crate::zccache::ManagedZccacheWrapperPlan {
                session: crate::build_cache_session::BuildCacheSession {
                    cache_dir: tmp.join("cache"),
                    session_id: "fixture".into(),
                    session_log_path: tmp.join("log"),
                    journal_path: tmp.join("journal"),
                    fresh_units: Default::default(),
                    final_stats: Default::default(),
                    session_stats_path: tmp.join("stats"),
                },
                child_env: crate::zccache::ZccacheChildEnv {
                    path_remap: Some("auto"),
                    worktree_root: Some(checkout.to_path_buf()),
                    materialization_mode: None,
                    frontend_jobs: None,
                },
                wrapper_path: tmp.join("shims/rustc"),
                daemon_path: tmp.join("soldr-daemon"),
                broker_service_name: "soldr-daemon-library-fixture".into(),
            },
        ));
        let prefetch =
            cache_plan::CargoCachePlanPrefetch::Pending(kernal_api::rt::tokio::spawn(async {
                Ok(wrapper)
            }));
        finalize_child_cache_plan(
            &mut command,
            prefetch,
            true,
            None,
            dylint,
            paths,
            &mut crate::startup_profile::WrapperProfile::new(),
        )
        .await
        .unwrap();
    });
    command
}

/// soldr#5202: `cargo-dylint` 6.6 dropped `DYLINT_BUILDING_LIBRARIES=1` from
/// its nested `cargo build --release --target-dir <dir>` invocation while
/// keeping Soldr's active Dylint scope (`SOLDR_DYLINT_TOOLCHAIN`). Timeout
/// retry suppression, zccache target remap, and `DYLINT_BUILDING_LIBRARIES=1`
/// propagation must all still fire for nested `build`, while non-`build`
/// subcommands (`check`) remain unaffected.
#[test]
fn cargo_dylint_6_6_active_scope_activates_consumers_without_marker_env() {
    let _lock = crate::TEST_PROCESS_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _retry = crate::EnvVarGuard::remove(crate::core::EnvKey::SoldrNoCargoTimeoutRetry);
    let _native = crate::EnvVarGuard::set(crate::core::EnvKey::SoldrNativeCache, "0");
    let _no_marker = crate::EnvVarGuard::remove(crate::core::EnvKey::DylintBuildingLibraries);
    let _scope = crate::EnvVarGuard::set(
        crate::core::EnvKey::SoldrDylintToolchain,
        "nightly-2026-11-13-x86_64-unknown-linux-gnu",
    );
    let _prepared = crate::EnvVarGuard::set(
        crate::core::EnvKey::SoldrDylintPreparedIdentity,
        "nightly-2026-11-13-x86_64-unknown-linux-gnu:1.99.0-nightly:deadbeef",
    );

    let build_args = ["build".to_string(), "--release".to_string()];
    let check_args = ["check".to_string(), "--workspace".to_string()];
    assert!(
        crate::dylint_library_cache::is_nested_library_build_with_scope(&build_args, true),
        "shared predicate must fire for nested build in Dylint scope"
    );
    assert!(
        !crate::dylint_library_cache::is_nested_library_build_with_scope(&check_args, true),
        "shared predicate must stay false for cargo check in Dylint scope"
    );

    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = SoldrPaths::with_root(tmp.path().join("soldr"));
    let target = tmp.path().join("store/ban_dirs_home_dir");
    std::fs::create_dir_all(&target).unwrap();
    let checkout = tmp.path().join("checkout");
    let target_str = target.to_string_lossy().into_owned();

    let get = |cmd: &std::process::Command, key: &str| {
        cmd.get_envs()
            .find_map(|(name, value)| (name == key).then_some(value))
            .flatten()
            .map(std::ffi::OsStr::to_os_string)
    };
    let active_scope = crate::dylint_library_cache::DylintCacheScope {
        active: true,
        dependency_cook: false,
    };
    let build_cmd = finalize_fixture_command(
        tmp.path(),
        &paths,
        &checkout,
        &["build", "--release", "--target-dir", &target_str],
        active_scope,
    );
    assert_eq!(
        get(&build_cmd, "ZCCACHE_WORKTREE_ROOT").as_deref(),
        Some(target.as_os_str()),
        "nested build in Dylint scope must remap ZCCACHE_WORKTREE_ROOT to the library target"
    );
    assert_eq!(
        get(&build_cmd, crate::dylint_library_cache::BUILDING_LIBRARIES).as_deref(),
        Some(std::ffi::OsStr::new("1")),
        "nested build in Dylint scope must propagate DYLINT_BUILDING_LIBRARIES=1 to rustc wrapper"
    );

    let check_cmd = finalize_fixture_command(
        tmp.path(),
        &paths,
        &checkout,
        &["check", "--target-dir", &target_str],
        active_scope,
    );
    assert_eq!(
        get(&check_cmd, "ZCCACHE_WORKTREE_ROOT").as_deref(),
        Some(checkout.as_os_str()),
        "cargo check in Dylint scope must keep checkout worktree root"
    );
    assert_eq!(
        get(&check_cmd, crate::dylint_library_cache::BUILDING_LIBRARIES),
        None,
        "cargo check in Dylint scope must not set DYLINT_BUILDING_LIBRARIES=1"
    );
}

/// Non-build Cargo invocations inheriting `DYLINT_BUILDING_LIBRARIES=1` must
/// never be treated as nested lint-library builds.
#[test]
fn non_build_with_marker_skips_library_build_hooks() {
    let _lock = crate::TEST_PROCESS_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _retry = crate::EnvVarGuard::remove(crate::core::EnvKey::SoldrNoCargoTimeoutRetry);
    let _native = crate::EnvVarGuard::set(crate::core::EnvKey::SoldrNativeCache, "0");
    let _marker = crate::EnvVarGuard::set(crate::core::EnvKey::DylintBuildingLibraries, "1");

    let metadata_args = ["metadata".to_string(), "--format-version=1".to_string()];
    let check_args = ["check".to_string(), "--workspace".to_string()];
    assert!(
        !crate::dylint_library_cache::is_nested_library_build_with_scope(&metadata_args, true),
        "cargo metadata must never match library-build predicate even with DYLINT_BUILDING_LIBRARIES=1"
    );
    assert!(
        !crate::dylint_library_cache::is_nested_library_build_with_scope(&check_args, true),
        "cargo check must never match library-build predicate even with DYLINT_BUILDING_LIBRARIES=1"
    );

    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = SoldrPaths::with_root(tmp.path().join("soldr"));
    let checkout = tmp.path().join("checkout");
    let metadata_cmd = finalize_fixture_command(
        tmp.path(),
        &paths,
        &checkout,
        &["metadata", "--format-version=1"],
        crate::dylint_library_cache::DylintCacheScope {
            active: true,
            dependency_cook: false,
        },
    );
    let worktree_root = metadata_cmd
        .get_envs()
        .find_map(|(name, value)| (name == "ZCCACHE_WORKTREE_ROOT").then_some(value))
        .flatten();
    assert_eq!(worktree_root, Some(checkout.as_os_str()));
}

/// `soldr dylint cook` dependency-cook builds run inside an active Dylint
/// toolchain scope with subcommand `build`, but must keep `DYLINT_*` scrubbed
/// and never remap `ZCCACHE_WORKTREE_ROOT` as a lint-library build.
#[test]
fn dylint_dependency_cook_skips_library_build_hooks() {
    let _lock = crate::TEST_PROCESS_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _native = crate::EnvVarGuard::set(crate::core::EnvKey::SoldrNativeCache, "0");
    let _marker = crate::EnvVarGuard::set(crate::core::EnvKey::DylintBuildingLibraries, "1");

    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = SoldrPaths::with_root(tmp.path().join("soldr"));
    let target = tmp.path().join("cook-target");
    std::fs::create_dir_all(&target).unwrap();
    let checkout = tmp.path().join("checkout");
    let target_str = target.to_string_lossy().into_owned();
    let get = |cmd: &std::process::Command, key: &str| {
        cmd.get_envs()
            .find_map(|(name, value)| (name == key).then_some(value))
            .flatten()
            .map(std::ffi::OsStr::to_os_string)
    };

    let cook_cmd = finalize_fixture_command(
        tmp.path(),
        &paths,
        &checkout,
        &["build", "--target-dir", &target_str],
        crate::dylint_library_cache::DylintCacheScope {
            active: true,
            dependency_cook: true,
        },
    );
    assert_eq!(
        get(&cook_cmd, "ZCCACHE_WORKTREE_ROOT").as_deref(),
        Some(checkout.as_os_str()),
        "dylint dependency-cook build must keep checkout worktree root"
    );
    assert_eq!(
        get(&cook_cmd, crate::dylint_library_cache::BUILDING_LIBRARIES),
        None,
        "dylint dependency-cook build must not re-inject DYLINT_BUILDING_LIBRARIES=1"
    );

    let plan = crate::dylint_toolchain::DylintToolchainPlan::identity(
        "nightly-2026-11-13-x86_64-unknown-linux-gnu".to_string(),
        "1.99.0-nightly".to_string(),
        "deadbeef".to_string(),
    );
    let build_args = vec!["build".to_string(), "--target-dir".to_string(), target_str];
    let child_cook = build_child_cargo_command(&ChildCargoSpec {
        fresh_units: Default::default(),
        args: &build_args,
        cargo: Path::new("cargo"),
        rustc: Path::new("rustc"),
        trust_inherited_soldr_env: false,
        build_like_cargo: true,
        test_admission: TestAdmission::Disabled,
        explicit_toolchain: None,
        dylint_plan: Some(&plan),
        dylint_dependency_cook: true,
        transitive_env_overrides: &[],
    })
    .unwrap()
    .command;
    assert_eq!(
        get(&child_cook, crate::dylint_library_cache::BUILDING_LIBRARIES),
        None,
        "build_child_cargo_command must keep DYLINT_BUILDING_LIBRARIES scrubbed for dependency cook"
    );
}

/// soldr#5202: `prepared_library_toolchain_covers_manifest` must recognize a
/// nested `cargo build` inside an inherited prepared Dylint scope even when
/// `cargo-dylint` 6.6 does not export `DYLINT_BUILDING_LIBRARIES=1`.
#[test]
fn prepared_library_toolchain_covers_manifest_fires_without_building_libraries_marker() {
    let _lock = crate::TEST_PROCESS_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _no_marker = crate::EnvVarGuard::remove(crate::core::EnvKey::DylintBuildingLibraries);
    let channel = "nightly-2026-11-13-x86_64-unknown-linux-gnu";
    let release = "1.99.0-nightly";
    let commit = "deadbeefcafebabe";
    let plan = crate::dylint_toolchain::DylintToolchainPlan {
        channel: channel.into(),
        compiler_release: release.into(),
        compiler_commit: commit.into(),
        provenance: crate::dylint_toolchain::ChannelProvenance::Environment,
    };
    let _tc = crate::EnvVarGuard::set(crate::core::EnvKey::SoldrDylintToolchain, channel);
    let _rel = crate::EnvVarGuard::set(crate::core::EnvKey::SoldrDylintRustcRelease, release);
    let _rev = crate::EnvVarGuard::set(crate::core::EnvKey::SoldrDylintRustcCommitHash, commit);
    let _prep = crate::EnvVarGuard::set(
        crate::core::EnvKey::SoldrDylintPreparedIdentity,
        plan.cache_identity(),
    );

    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    std::fs::write(
        tmp.path().join("rust-toolchain.toml"),
        "[toolchain]\nchannel = \"nightly-2026-11-13\"\ncomponents = [\"rustc-dev\", \"llvm-tools-preview\"]\n",
    )
    .unwrap();
    let original_cwd = std::env::current_dir().unwrap();
    struct CwdGuard(std::path::PathBuf);
    impl Drop for CwdGuard {
        fn drop(&mut self) {
            let _ = std::env::set_current_dir(&self.0);
        }
    }
    let _cwd = CwdGuard(original_cwd);
    std::env::set_current_dir(tmp.path()).unwrap();

    let build_args = ["build".to_string(), "--release".to_string()];
    let check_args = ["check".to_string()];
    assert!(
        prepared_library_toolchain_covers_manifest(&build_args, None),
        "nested library build in inherited prepared scope must match without DYLINT_BUILDING_LIBRARIES"
    );
    assert!(
        !prepared_library_toolchain_covers_manifest(&check_args, None),
        "cargo check must not take the library-toolchain fast path"
    );
}

fn build_dylint_child_cmd(
    args: &[String],
    plan: &crate::dylint_toolchain::DylintToolchainPlan,
) -> std::process::Command {
    build_child_cargo_command(&ChildCargoSpec {
        fresh_units: Default::default(),
        args,
        cargo: Path::new("cargo"),
        rustc: Path::new("rustc"),
        trust_inherited_soldr_env: false,
        build_like_cargo: true,
        test_admission: TestAdmission::Disabled,
        explicit_toolchain: None,
        dylint_plan: Some(plan),
        dylint_dependency_cook: false,
        transitive_env_overrides: &[],
    })
    .expect("build child cargo command")
    .command
}

/// Regression: a nested Dylint lint-library build (`cargo build --release ...`)
/// must scrub inherited target-lifecycle `CARGO_TARGET_*_RUSTFLAGS`,
/// `CARGO_TARGET_*_LINKER`, `RUSTFLAGS`, `CARGO_ENCODED_RUSTFLAGS`,
/// `CARGO_BUILD_TARGET`, and catalogue `/syslib/` C-toolchain overrides so
/// `dylint-link` -> system `cc` never receives an orphaned `--sysroot=...` +
/// `-C link-self-contained=no` (which strips rustc's `-B.../gcc-ld` while
/// keeping `-fuse-ld=lld`, failing with `collect2: fatal error: cannot find 'ld'`).
/// Meanwhile, `cargo check` inside the same Dylint scope MUST preserve those
/// target-lifecycle flags for workspace analysis.
#[test]
fn nested_dylint_library_build_scrubs_target_sysroot_rustflags_for_dylint_link() {
    let _lock = crate::TEST_PROCESS_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let target_rustflags =
        crate::core::EnvFamily::CargoTargetRustflags.target("x86_64-unknown-linux-gnu");
    let target_linker =
        crate::core::EnvFamily::CargoTargetLinker.target("x86_64-unknown-linux-gnu");
    let target_cc = crate::core::EnvFamily::Cc.with_segment("x86_64_unknown_linux_gnu");
    let _g_rf = crate::EnvVarGuard::set(
        &target_rustflags,
        "-C link-arg=-L/soldr/bin/syslib/libuuid/lib \
         -C link-arg=-L/soldr/bin/syslib/alsa/lib \
         -C link-arg=-L/soldr/bin/syslib/xcb/lib \
         -C link-arg=--sysroot=/soldr/bin/syslib/gnu-linux-toolchain/gcc-13.3.0-glibc-2.17-1/linux-x64-gnu/package/x86_64-conda-linux-gnu/sysroot \
         -C link-self-contained=no",
    );
    let _g_linker = crate::EnvVarGuard::set(
        &target_linker,
        "/soldr/bin/syslib/gnu-linux-toolchain/gcc-13.3.0-glibc-2.17-1/linux-x64-gnu/package/bin/x86_64-conda-linux-gnu-gcc",
    );
    let _g_cc = crate::EnvVarGuard::set(
        &target_cc,
        "/soldr/bin/syslib/gnu-linux-toolchain/gcc-13.3.0-glibc-2.17-1/linux-x64-gnu/package/bin/x86_64-conda-linux-gnu-gcc",
    );
    let _g_global =
        crate::EnvVarGuard::set(crate::core::EnvKey::Rustflags, "-C link-self-contained=no");
    let _g_encoded = crate::EnvVarGuard::set(
        crate::core::EnvKey::CargoEncodedRustflags,
        "-C\x1flink-self-contained=no",
    );
    let _g_build_target = crate::EnvVarGuard::set(
        crate::core::EnvKey::CargoBuildTarget,
        "x86_64-unknown-linux-gnu",
    );
    let _g_sysroot = crate::EnvVarGuard::set(
        crate::core::EnvKey::SoldrGnuLinuxSysroot,
        "/soldr/bin/syslib/gnu-linux-toolchain/sysroot",
    );

    let plan = crate::dylint_toolchain::DylintToolchainPlan::identity(
        "nightly-2026-11-13-x86_64-unknown-linux-gnu".to_string(),
        "1.99.0-nightly".to_string(),
        "deadbeef".to_string(),
    );
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let lib_target = tmp.path().join("dylint-lib-target");
    let build_args = vec![
        "build".to_string(),
        "--release".to_string(),
        "--target-dir".to_string(),
        lib_target.to_string_lossy().into_owned(),
    ];
    let build_cmd = build_dylint_child_cmd(&build_args, &plan);
    let env_entry = |cmd: &std::process::Command, key: &str| {
        cmd.get_envs()
            .find(|(name, _)| *name == std::ffi::OsStr::new(key))
            .map(|(_, value)| value.map(std::ffi::OsStr::to_os_string))
    };
    for scrubbed_key in [
        target_rustflags.name(),
        target_linker.name(),
        target_cc.name(),
        "RUSTFLAGS",
        "CARGO_ENCODED_RUSTFLAGS",
        "CARGO_BUILD_TARGET",
        "SOLDR_GNU_LINUX_SYSROOT",
    ] {
        assert_eq!(
            env_entry(&build_cmd, scrubbed_key),
            Some(None),
            "nested Dylint library build must explicitly scrub {scrubbed_key}"
        );
    }

    let check_args = vec![
        "check".to_string(),
        "--workspace".to_string(),
        "--target".to_string(),
        "x86_64-unknown-linux-gnu".to_string(),
    ];
    let check_cmd = build_dylint_child_cmd(&check_args, &plan);
    assert_ne!(env_entry(&check_cmd, target_rustflags.name()), Some(None));
    assert_ne!(env_entry(&check_cmd, target_linker.name()), Some(None));
}
