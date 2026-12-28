//! Unit coverage split from `binaries.rs` for the soldr#2493 1,000-line
//! production-source ceiling.

use super::*;
use crate::{EnvVarGuard, TEST_PROCESS_ENV_LOCK};

#[test]
fn managed_wrapper_shim_has_compiler_identity() {
    let root = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let paths = SoldrPaths::with_root(root.path().join("soldr"));

    let wrapper = rustc_wrapper_shim_binary(&paths).expect("materialize wrapper shim");

    assert!(wrapper.is_file(), "missing {}", wrapper.display());
    assert_eq!(
        wrapper.file_stem().and_then(std::ffi::OsStr::to_str),
        Some("rustc")
    );
    assert_eq!(
        wrapper.parent(),
        Some(paths.versioned_shims_dir().as_path())
    );
}

#[test]
fn dylint_wrapper_shim_has_dedicated_identity() {
    let root = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let paths = SoldrPaths::with_root(root.path().join("soldr"));
    let wrapper = dylint_wrapper_shim_binary(&paths).expect("materialize Dylint wrapper");

    assert!(wrapper.is_file(), "missing {}", wrapper.display());
    assert_eq!(
        wrapper.file_stem().and_then(std::ffi::OsStr::to_str),
        Some("soldr-dylint")
    );
    assert_eq!(
        wrapper.parent(),
        Some(paths.versioned_shims_dir().as_path())
    );
}

#[test]
fn native_compiler_shim_is_version_scoped() {
    let root = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let paths = SoldrPaths::with_root(root.path().join("soldr"));
    let wrapper = zccache_soldr_shim_binary_at(&paths).expect("materialize native compiler shim");

    assert!(wrapper.is_file(), "missing {}", wrapper.display());
    assert_eq!(
        wrapper.file_stem().and_then(std::ffi::OsStr::to_str),
        Some("zccache-soldr")
    );
    assert!(
        wrapper.starts_with(paths.versioned_shims_dir().join("images")),
        "native shim must live in the versioned, image-addressed tree: {}",
        wrapper.display()
    );
}

#[test]
fn native_compiler_shim_images_cannot_overwrite_each_other() {
    let root = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let paths = SoldrPaths::with_root(root.path().join("soldr"));
    let first = root.path().join("soldr-image-a");
    let second = root.path().join("soldr-image-b");
    std::fs::write(&first, b"first independently linked soldr image").expect("first image");
    std::fs::write(&second, b"second independently linked soldr image").expect("second image");

    let first_target = zccache_soldr_shim_target(&paths, &first).expect("first target");
    let second_target = zccache_soldr_shim_target(&paths, &second).expect("second target");

    assert_ne!(first_target, second_target);
    assert!(first_target.starts_with(paths.versioned_shims_dir().join("images")));
    assert!(second_target.starts_with(paths.versioned_shims_dir().join("images")));
}

#[test]
fn relocated_runtime_alias_is_materialized_beside_current_exe() {
    let source = std::path::Path::new("/opt/package/bin/soldr");
    let current = std::path::Path::new("/tmp/runtime/hash/soldr");
    let (current_target, source_target) =
        runtime_alias_targets(source, current, "soldr-daemon").expect("alias targets");
    assert_eq!(
        current_target,
        std::path::Path::new("/tmp/runtime/hash/soldr-daemon")
    );
    assert_eq!(
        source_target.as_deref(),
        Some(std::path::Path::new("/opt/package/bin/soldr-daemon"))
    );
}

#[test]
fn ancestor_search_canonicalizes_the_user_home_boundary() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let home = temp.path().join("home");
    let nested = home.join("nested");
    std::fs::create_dir_all(home.join(".cargo")).expect("create global toolchain directory");
    std::fs::create_dir_all(&nested).expect("create nested directory");

    let alternate_home_spelling = nested.join("..");
    assert!(
        find_ancestor_dir_bounded(&alternate_home_spelling, ".cargo", Some(&home)).is_none(),
        "the user home's global toolchain directory is not repository-local"
    );

    let project = nested.join("project");
    let project_tools = project.join(".cargo");
    std::fs::create_dir_all(&project_tools).expect("create project-local toolchain directory");
    let canonical_project_tools =
        std::fs::canonicalize(&project_tools).expect("canonicalize project tool directory");
    assert_eq!(
        find_ancestor_dir_bounded(&project, ".cargo", Some(&home)).as_deref(),
        Some(canonical_project_tools.as_path()),
    );
}

/// A start directory outside the user's home that shares an ancestor with it
/// (a temp dir beside an isolated test home, under the caller's real home)
/// must not walk past that shared ancestor into a global `.rustup`.
#[test]
fn ancestor_search_stops_at_any_ancestor_of_the_user_home() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    std::fs::create_dir_all(temp.path().join(".rustup")).expect("global rustup home");
    let home = temp.path().join("private/home");
    let fixture = temp.path().join("private/tmp/fixture");
    std::fs::create_dir_all(&home).expect("home");
    std::fs::create_dir_all(&fixture).expect("fixture");

    assert!(find_ancestor_dir_bounded(&fixture, ".rustup", Some(&home)).is_none());
}

#[test]
fn parse_tool_spec_defaults_to_latest_version() {
    let (tool, version) = parse_tool_spec("maturin");
    assert_eq!(tool, "maturin");
    assert!(matches!(version, VersionSpec::Latest));
}

#[test]
fn rustup_resolution_failure_appends_ci_guidance() {
    let error = rustup_resolution_failure(
        "rustc",
        b"error: toolchain '1.94.1-x86_64-pc-windows-msvc' is not installed",
    );

    let rendered = error.to_string();
    assert!(rendered.contains("failed to resolve rustc via rustup: error: toolchain '1.94.1-x86_64-pc-windows-msvc' is not installed"));
    assert!(rendered.contains("pins Rust in rust-toolchain.toml"));
    assert!(rendered.contains("generic stable toolchain"));
    assert!(rendered.contains("RUSTUP_TOOLCHAIN"));
    assert!(rendered.contains("setup-soldr action path"));
    assert!(rendered.contains("soldr bootstrap"));
    assert!(rendered.contains("SOLDR_NO_BOOTSTRAP"));
}

#[test]
fn channel_scoped_lookup_uses_the_installer_watchdog_not_generic_silence() {
    if crate::platform::host::facts::os() != crate::platform::host::facts::HostOs::Linux {
        return;
    }
    let _lock = TEST_PROCESS_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let root = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let manager = root.path().join("fake-manager");
    let resolved = root.path().join("delayed-rustc");
    std::fs::write(&resolved, b"stub compiler").expect("resolved file");
    std::fs::write(
        &manager,
        format!(
            "#!/bin/sh\nsleep 2\nprintf '%s\\n' '{}'\n",
            resolved.display()
        ),
    )
    .expect("fake manager script");
    crate::platform::fs::permissions::make_executable(&manager).expect("make manager executable");

    let _manager = EnvVarGuard::set(crate::core::EnvKey::SoldrTestRustupBin, &manager);
    let _timeout = EnvVarGuard::set(crate::core::EnvKey::SoldrCommandOutputTimeoutSecs, "1");
    let _cache = EnvVarGuard::set(crate::core::EnvKey::SoldrToolchainBinCache, "off");
    let result = resolve_toolchain_binary_with_optional_channel(
        "rustc",
        Some("nightly-manager-lock-test"),
        None,
    );
    assert_eq!(
        result.expect("lookup must survive two seconds of manager-lock silence"),
        resolved
    );
}

#[test]
fn known_subcommand_registry_recognizes_phase_two_tools() {
    for sub in ["nextest", "deny", "audit", "llvm-cov"] {
        let spec = crate::fetch::lookup_by_cargo_subcommand(sub)
            .unwrap_or_else(|| panic!("missing registry entry for cargo {sub}"));
        assert_eq!(spec.cargo_subcommand, Some(sub));
        assert!(spec.crate_name.starts_with("cargo-"));
    }
}

#[test]
fn known_subcommand_registry_recognizes_phase_three_tools() {
    for sub in ["udeps", "semver-checks", "expand", "watch"] {
        let spec = crate::fetch::lookup_by_cargo_subcommand(sub)
            .unwrap_or_else(|| panic!("missing registry entry for cargo {sub}"));
        assert_eq!(spec.cargo_subcommand, Some(sub));
        assert!(spec.crate_name.starts_with("cargo-"));
    }
}

#[test]
fn top_level_tools_are_not_cargo_subcommands() {
    for crate_name in [
        "cross",
        "mdbook",
        "cbindgen",
        "wasm-pack",
        "trunk",
        "sccache",
    ] {
        let spec = crate::fetch::lookup_by_crate(crate_name)
            .unwrap_or_else(|| panic!("missing registry entry for {crate_name}"));
        assert_eq!(spec.cargo_subcommand, None);
    }
}

#[test]
fn soldr_itself_is_registered_for_self_trampoline() {
    let spec = crate::fetch::lookup_by_crate("soldr")
        .expect("soldr should be registered in known_tools for --as trampoline");
    assert_eq!(spec.binary_name, "soldr");
    assert_eq!(spec.repo, Some(("zackees", "soldr")));
    assert_eq!(spec.cargo_subcommand, None);
}

// -----------------------------------------------------------------
// Channel-scoped rustup-which disk cache (nested dylint re-entry
// overhead reduction). These use the `_in` variants with an
// injected `cache_root` tempdir so they never touch the real
// `~/.soldr/cache`.
// -----------------------------------------------------------------

fn test_scope(home: &Path, host: &str) -> ToolchainBinCacheScope {
    ToolchainBinCacheScope {
        rustup_home: home.to_path_buf(),
        host_triple: TargetTriple::from_triple(host).expect("valid test triple"),
    }
}

#[test]
fn sanitize_toolchain_for_path_replaces_unsafe_characters() {
    assert_eq!(
        sanitize_toolchain_for_path("nightly-2026-01-18"),
        "nightly-2026-01-18"
    );
    assert_eq!(
        sanitize_toolchain_for_path("weird/../channel:name"),
        "weird___channel_name"
    );
}

#[test]
fn disk_cache_lookup_returns_none_when_uncached() {
    let root = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let scope = test_scope(root.path(), "x86_64-unknown-linux-gnu");
    assert!(disk_cache_lookup_in(root.path(), &scope, "nightly-2026-01-18", "rustc").is_none());
}

#[test]
fn disk_cache_round_trips_a_resolved_path() {
    let root = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    // The disk cache only trusts entries whose target file still
    // exists, so materialize a real file to point at.
    let resolved = root.path().join("rustc-real");
    std::fs::write(&resolved, b"stub").expect("write stub binary");
    let scope = test_scope(root.path(), "x86_64-unknown-linux-gnu");

    disk_cache_store_in(
        root.path(),
        &scope,
        "nightly-2026-01-18",
        "rustc",
        &resolved,
    );
    let looked_up = disk_cache_lookup_in(root.path(), &scope, "nightly-2026-01-18", "rustc")
        .expect("cache hit after store");
    assert_eq!(looked_up, resolved);

    let cache_file =
        toolchain_bin_disk_cache_path_in(root.path(), &scope, "nightly-2026-01-18", "rustc");
    assert!(cache_file.is_file());
    assert!(cache_file.starts_with(root.path().join("toolchain-bins").join("v2")));
}

#[test]
fn disk_cache_ignores_stale_entry_whose_target_is_gone() {
    let root = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let resolved = root.path().join("rustc-real");
    std::fs::write(&resolved, b"stub").expect("write stub binary");
    let scope = test_scope(root.path(), "x86_64-unknown-linux-gnu");
    disk_cache_store_in(
        root.path(),
        &scope,
        "nightly-2026-01-18",
        "rustc",
        &resolved,
    );

    std::fs::remove_file(&resolved).expect("remove target to simulate staleness");

    assert!(
        disk_cache_lookup_in(root.path(), &scope, "nightly-2026-01-18", "rustc").is_none(),
        "a cache entry pointing at a missing file must not be trusted"
    );
}

#[test]
fn toolchain_bin_memo_revalidates_and_evicts_stale_paths() {
    let root = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let scope = test_scope(root.path(), "x86_64-unknown-linux-gnu");
    let path = root.path().join("compiler");
    std::fs::write(&path, b"stub").expect("write binary");
    assert!(toolchain_bin_memo_lookup(&scope, "memo-test-channel", "rustc").is_none());
    toolchain_bin_memo_store(&scope, "memo-test-channel", "rustc", path.clone());
    assert_eq!(
        toolchain_bin_memo_lookup(&scope, "memo-test-channel", "rustc"),
        Some(path.clone())
    );
    std::fs::remove_file(path).expect("remove memoized binary");
    assert!(toolchain_bin_memo_lookup(&scope, "memo-test-channel", "rustc").is_none());
}

#[test]
fn toolchain_bin_cache_scope_separates_homes_and_hosts() {
    let root = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let home_a = root.path().join("home-a");
    let home_b = root.path().join("home-b");
    let a = test_scope(&home_a, "x86_64-unknown-linux-gnu");
    let b = test_scope(&home_b, "x86_64-unknown-linux-gnu");
    let c = test_scope(&home_a, "aarch64-unknown-linux-gnu");
    assert_ne!(a.stable_key(), b.stable_key());
    assert_ne!(a.stable_key(), c.stable_key());
}

#[test]
fn toolchain_bin_cache_scope_absolutizes_relative_homes_per_cwd() {
    let root = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let cwd_a = root.path().join("checkout-a");
    let cwd_b = root.path().join("checkout-b");
    std::fs::create_dir_all(&cwd_a).expect("cwd a");
    std::fs::create_dir_all(&cwd_b).expect("cwd b");
    let relative = PathBuf::from(".rustup");
    let a = ToolchainBinCacheScope::from_home(
        relative.clone(),
        TargetTriple::X86_64_UNKNOWN_LINUX_GNU,
        &cwd_a,
    )
    .expect("scope a");
    let b =
        ToolchainBinCacheScope::from_home(relative, TargetTriple::X86_64_UNKNOWN_LINUX_GNU, &cwd_b)
            .expect("scope b");
    assert!(a.rustup_home.is_absolute());
    assert!(b.rustup_home.is_absolute());
    assert_ne!(a.stable_key(), b.stable_key());
}

#[test]
fn toolchain_bin_cache_disabled_only_on_off_value() {
    let _lock = crate::TEST_PROCESS_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _restore = crate::EnvVarGuard::restore_on_drop(crate::core::EnvKey::SoldrToolchainBinCache);

    crate::core::EnvKey::SoldrToolchainBinCache.set_var("off");
    assert!(toolchain_bin_cache_disabled());

    crate::core::EnvKey::SoldrToolchainBinCache.set_var("OFF");
    assert!(
        toolchain_bin_cache_disabled(),
        "gate must be case-insensitive"
    );

    crate::core::EnvKey::SoldrToolchainBinCache.set_var("on");
    assert!(!toolchain_bin_cache_disabled());

    crate::core::EnvKey::SoldrToolchainBinCache.remove_var();
    assert!(
        !toolchain_bin_cache_disabled(),
        "unset must default to enabled"
    );
}

// soldr#1799: `home_origin` is the discriminant telemetry records and CI
// asserts on, so its classification is pinned here rather than left to be
// re-derived from the branch it replaced.

#[test]
fn a_binary_inside_the_managed_cargo_home_is_managed() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let paths = SoldrPaths::with_root(temp.path().to_path_buf());
    let managed = crate::fetch::managed_cargo_home(&paths);
    let binary = managed.join("bin").join("cargo");
    std::fs::create_dir_all(binary.parent().expect("parent")).expect("mkdir");
    std::fs::write(&binary, b"").expect("write");

    assert_eq!(home_origin_for_binary(&binary, &paths), HomeOrigin::Managed);
}

#[test]
fn a_binary_inside_the_managed_rustup_home_is_managed() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let paths = SoldrPaths::with_root(temp.path().to_path_buf());
    let managed = crate::fetch::managed_rustup_home(&paths);
    let binary = managed
        .join("toolchains")
        .join("nightly")
        .join("bin")
        .join("rustc");
    std::fs::create_dir_all(binary.parent().expect("parent")).expect("mkdir");
    std::fs::write(&binary, b"").expect("write");

    assert_eq!(home_origin_for_binary(&binary, &paths), HomeOrigin::Managed);
}

#[test]
fn a_host_binary_never_reports_managed() {
    // The regression that made this a named concept: a host-resolved
    // cargo/rustfmt executing under soldr's default-less managed
    // RUSTUP_HOME. rustup then reports no default toolchain (#1768), and
    // more insidiously the home flip changes which rustc is used, so warm
    // builds recompile the world with nothing appearing to fail.
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let paths = SoldrPaths::with_root(temp.path().to_path_buf());
    let host = temp.path().join("host-toolchain").join("bin").join("cargo");
    std::fs::create_dir_all(host.parent().expect("parent")).expect("mkdir");
    std::fs::write(&host, b"").expect("write");

    assert_eq!(
        home_origin_for_binary(&host, &paths),
        HomeOrigin::Caller,
        "a binary outside the managed homes must keep the caller's context"
    );
}

#[test]
fn home_origin_strings_are_stable() {
    // CI assertions and log consumers key on these exact spellings.
    assert_eq!(HomeOrigin::Caller.as_str(), "caller");
    assert_eq!(HomeOrigin::Managed.as_str(), "managed");
    assert_eq!(HomeOrigin::RepoLocal.as_str(), "repo-local");
    assert_eq!(HomeOrigin::Dylint.as_str(), "dylint");
}

/// soldr#3567: the toolchain-binary cache must key on the home its
/// `rustup which` runs under. It keyed on the caller's `~/.rustup` while the
/// lookup ran under the managed home, so a path resolved before the managed
/// home existed kept answering for the Dylint nightly provisioned there.
#[test]
fn toolchain_bin_cache_scope_keys_on_the_home_the_lookup_runs_under() {
    let _lock = TEST_PROCESS_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let root = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let managed = root.path().join("rustup");
    std::fs::create_dir_all(&managed).expect("managed rustup home");
    let _root = EnvVarGuard::set(crate::core::EnvKey::SoldrCacheDir, root.path());
    // soldr#4850: the managed home is host-anchored, not `<root>/rustup`.
    let _managed = EnvVarGuard::set(crate::core::EnvKey::SoldrRustupHome, &managed);
    let _home = EnvVarGuard::remove(crate::core::EnvKey::RustupHome);

    let mut lookup = std::process::Command::new("rustup");
    apply_implicit_toolchain_homes(&mut lookup);
    let lookup_home = lookup
        .get_envs()
        .find_map(|(name, value)| (name == crate::core::RUSTUP_HOME_ENV_VAR).then_some(value))
        .flatten()
        .map(PathBuf::from)
        .expect("the lookup runs under the managed home");

    let scope = ToolchainBinCacheScope::current().expect("cache scope");
    assert_eq!(
        scope.rustup_home,
        std::fs::canonicalize(&lookup_home).expect("canonical managed home")
    );
}

// soldr#1799: repo-local is a third origin, not a flavour of caller.

#[test]
fn a_repo_local_rustup_reports_repo_local_not_caller() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let paths = SoldrPaths::with_root(temp.path().join("soldr-root"));
    let repo = temp.path().join("repo");
    let binary = repo
        .join(".rustup")
        .join("toolchains")
        .join("1.94.1")
        .join("bin")
        .join("cargo");
    std::fs::create_dir_all(binary.parent().expect("parent")).expect("mkdir");
    std::fs::write(&binary, b"").expect("write");
    let nested = repo.join("crates").join("inner");
    std::fs::create_dir_all(&nested).expect("nested");

    assert_eq!(
        home_origin_for_binary_from(&binary, &paths, Some(&nested)),
        HomeOrigin::RepoLocal,
        "an ancestor .rustup is neither the caller's homes nor soldr's managed ones"
    );
}

#[test]
fn a_repo_local_cargo_home_is_also_repo_local() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let paths = SoldrPaths::with_root(temp.path().join("soldr-root"));
    let repo = temp.path().join("repo");
    let binary = repo.join(".cargo").join("bin").join("cargo");
    std::fs::create_dir_all(binary.parent().expect("parent")).expect("mkdir");
    std::fs::write(&binary, b"").expect("write");

    assert_eq!(
        home_origin_for_binary_from(&binary, &paths, Some(&repo)),
        HomeOrigin::RepoLocal
    );
}

#[test]
fn managed_still_wins_over_a_surrounding_repo_local_dir() {
    // Precedence matters: the homes-application branch keys on Managed,
    // so a managed binary that happens to sit under some ancestor
    // `.cargo` must not be reclassified out of it.
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let root = temp.path().join("repo").join(".cargo").join("soldr-root");
    let paths = SoldrPaths::with_root(root.clone());
    let binary = crate::fetch::managed_rustup_home(&paths)
        .join("toolchains")
        .join("1.94.1")
        .join("bin")
        .join("cargo");
    std::fs::create_dir_all(binary.parent().expect("parent")).expect("mkdir");
    std::fs::write(&binary, b"").expect("write");

    assert_eq!(
        home_origin_for_binary_from(&binary, &paths, Some(&root)),
        HomeOrigin::Managed,
        "managed must keep precedence or apply_resolved_toolchain_homes changes behaviour"
    );
}

#[test]
fn repo_local_still_runs_under_the_callers_homes() {
    // The whole point of keeping this a reporting-only distinction: the
    // homes decision is `== Managed`, so RepoLocal must behave exactly
    // like Caller there. If this ever flips, a repo-local toolchain would
    // start executing under soldr's managed homes -- the #1768 regression.
    assert_ne!(HomeOrigin::RepoLocal, HomeOrigin::Managed);
}

#[test]
fn managed_toolchain_keeps_its_library_path_and_the_callers_entries() {
    if crate::platform::host::facts::os() != crate::platform::host::facts::HostOs::Linux {
        return;
    }
    let _lock = TEST_PROCESS_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let paths = SoldrPaths::with_root(temp.path().join("soldr-root"));
    let toolchain = crate::fetch::managed_rustup_home(&paths)
        .join("toolchains")
        .join("1.94.1");
    let binary = toolchain.join("bin").join("cargo");
    let library_dir = toolchain.join("lib");
    std::fs::create_dir_all(binary.parent().expect("binary parent")).expect("bin dir");
    std::fs::create_dir_all(&library_dir).expect("lib dir");
    std::fs::write(&binary, b"").expect("binary");

    let nix_library_dir = temp.path().join("nix-libs");
    let caller_library_dir = temp.path().join("caller-libs");
    let _nix_library_path = EnvVarGuard::set(
        crate::core::EnvKey::NixLdLibraryPath,
        std::env::join_paths([nix_library_dir.as_path()]).expect("path"),
    );
    let mut command = std::process::Command::new("cargo");
    command.env_key(
        crate::core::EnvKey::LdLibraryPath,
        std::env::join_paths([caller_library_dir.as_path()]).expect("path"),
    );
    apply_managed_toolchain_library_path_if_available(&mut command, &binary, &paths);

    let loader_path = command
        .get_envs()
        .find_map(|(key, value)| (key == "LD_LIBRARY_PATH").then_some(value))
        .flatten()
        .expect("managed command loader path");
    assert_eq!(
        std::env::split_paths(loader_path).collect::<Vec<_>>(),
        vec![
            library_dir.clone(),
            nix_library_dir,
            caller_library_dir.clone()
        ],
    );

    crate::core::EnvKey::NixLdLibraryPath.set_var("");
    let mut command = std::process::Command::new("cargo");
    command.env_key(
        crate::core::EnvKey::LdLibraryPath,
        std::env::join_paths([caller_library_dir.as_path()]).expect("path"),
    );
    apply_managed_toolchain_library_path_if_available(&mut command, &binary, &paths);
    let loader_path = command
        .get_envs()
        .find_map(|(key, value)| (key == "LD_LIBRARY_PATH").then_some(value))
        .flatten()
        .expect("managed command loader path");
    assert_eq!(
        std::env::split_paths(loader_path).collect::<Vec<_>>(),
        vec![library_dir.clone(), caller_library_dir.clone()],
        "an empty NIX_LD_LIBRARY_PATH must not add an empty loader-path entry",
    );

    crate::core::EnvKey::NixLdLibraryPath.remove_var();
    let mut command = std::process::Command::new("cargo");
    command.env_key(
        crate::core::EnvKey::LdLibraryPath,
        std::env::join_paths([caller_library_dir.as_path()]).expect("path"),
    );
    apply_managed_toolchain_library_path_if_available(&mut command, &binary, &paths);
    let loader_path = command
        .get_envs()
        .find_map(|(key, value)| (key == "LD_LIBRARY_PATH").then_some(value))
        .flatten()
        .expect("managed command loader path");
    assert_eq!(
        std::env::split_paths(loader_path).collect::<Vec<_>>(),
        vec![library_dir, caller_library_dir],
        "an absent NIX_LD_LIBRARY_PATH must not add an empty loader-path entry",
    );
}

#[test]
fn caller_toolchain_does_not_receive_managed_library_path() {
    if crate::platform::host::facts::os() != crate::platform::host::facts::HostOs::Linux {
        return;
    }
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let paths = SoldrPaths::with_root(temp.path().join("soldr-root"));
    let binary = temp.path().join("caller").join("bin").join("cargo");
    std::fs::create_dir_all(binary.parent().expect("binary parent")).expect("bin dir");
    std::fs::write(&binary, b"").expect("binary");

    let mut command = std::process::Command::new("cargo");
    apply_managed_toolchain_library_path_if_available(&mut command, &binary, &paths);

    assert!(
        command.get_envs().all(|(key, _)| key != "LD_LIBRARY_PATH"),
        "caller-owned toolchains must not inherit a managed loader path"
    );
}

/// soldr#3359: a binary inside a rustup toolchain maps to that toolchain's
/// own `lib` directory (the entry rustup's proxy prepends); anything else maps
/// to nothing.
#[test]
fn rustup_toolchain_library_dir_is_the_callers_own_toolchain_lib() {
    let root = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let toolchain = root
        .path()
        .join(".rustup")
        .join("toolchains")
        .join("stable-aarch64-apple-darwin");
    std::fs::create_dir_all(toolchain.join("bin")).unwrap();
    let rustc = toolchain.join("bin").join("rustc");

    assert_eq!(rustup_toolchain_library_dir(&rustc), None, "no lib dir yet");
    std::fs::create_dir_all(toolchain.join("lib")).unwrap();
    assert_eq!(
        rustup_toolchain_library_dir(&rustc),
        Some(toolchain.join("lib"))
    );

    let cargo_home_proxy = root.path().join(".cargo").join("bin").join("cargo");
    assert_eq!(rustup_toolchain_library_dir(&cargo_home_proxy), None);
    let loose = root.path().join("bin").join("rustc");
    assert_eq!(rustup_toolchain_library_dir(&loose), None);
}

#[test]
fn prepend_loader_library_path_keeps_existing_entries_after_the_toolchain() {
    let mut command = std::process::Command::new("unused");
    let existing =
        std::env::join_paths([PathBuf::from("/first"), PathBuf::from("/second")]).expect("join");
    command.env_key(crate::core::EnvKey::SoldrTestLoaderPath, &existing);

    prepend_loader_library_path(
        &mut command,
        crate::core::EnvKey::SoldrTestLoaderPath,
        PathBuf::from("/toolchain/lib"),
    );

    let value = command
        .get_envs()
        .find(|(key, _)| *key == "SOLDR_TEST_LOADER_PATH")
        .and_then(|(_, value)| value)
        .expect("variable set");
    assert_eq!(
        std::env::split_paths(value).collect::<Vec<_>>(),
        vec![
            PathBuf::from("/toolchain/lib"),
            PathBuf::from("/first"),
            PathBuf::from("/second")
        ]
    );
}

struct CargoHomeFixture {
    _temp: kernal_api::fs::TemporaryDirectory,
    _env: Vec<EnvVarGuard>,
    _lock: std::sync::MutexGuard<'static, ()>,
    home: PathBuf,
    managed: PathBuf,
    host: PathBuf,
}

impl CargoHomeFixture {
    fn new() -> Self {
        let lock = TEST_PROCESS_ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let home = temp.path().join("home");
        let state = home.join(".soldr");
        let paths = SoldrPaths::with_root(state.clone());
        let managed =
            crate::fetch::managed_rustup_home(&paths).join("toolchains/1.98.1-test/bin/cargo");
        let host = home.join(".rustup/toolchains/1.98.1-test/bin/cargo");
        for binary in [&managed, &host] {
            std::fs::create_dir_all(binary.parent().expect("bin dir")).expect("mkdir");
            std::fs::write(binary, []).expect("stub binary");
        }
        std::fs::create_dir_all(crate::fetch::managed_cargo_home(&paths)).expect("managed home");
        std::fs::create_dir_all(home.join(".cargo/bin")).expect("host Cargo bin");
        let env = vec![
            EnvVarGuard::set(crate::core::EnvKey::Home, &home),
            EnvVarGuard::set(crate::core::EnvKey::Userprofile, &home),
            EnvVarGuard::set(crate::core::EnvKey::SoldrCacheDir, &state),
            EnvVarGuard::remove(crate::core::EnvKey::CargoHome),
            EnvVarGuard::remove(crate::core::EnvKey::RustupHome),
            EnvVarGuard::remove(crate::core::EnvKey::SoldrScope),
        ];
        Self {
            _temp: temp,
            _env: env,
            _lock: lock,
            home,
            managed,
            host,
        }
    }

    fn checkout(&self, name: &str) -> PathBuf {
        let dir = self.home.join(name);
        std::fs::create_dir_all(&dir).expect("create workspace");
        dir
    }

    fn command_home(binary: &Path, checkout: &Path) -> Option<PathBuf> {
        let mut command = std::process::Command::new(binary);
        command.current_dir(checkout);
        apply_resolved_toolchain_homes(&mut command, binary);
        command
            .get_envs()
            .find(|(name, _)| *name == crate::core::CARGO_HOME_ENV_VAR)
            .map_or_else(
                || crate::core::EnvKey::CargoHome.get_os().map(PathBuf::from),
                |(_, value)| value.map(PathBuf::from),
            )
    }
}

#[test]
fn managed_toolchain_uses_host_cargo_home() {
    let fixture = CargoHomeFixture::new();
    assert_eq!(
        CargoHomeFixture::command_home(&fixture.managed, &fixture.home),
        Some(fixture.home.join(".cargo")),
    );
}

#[test]
fn host_rustup_toolchain_uses_same_cargo_home() {
    let fixture = CargoHomeFixture::new();
    let checkout = fixture.checkout("workspace");
    let host = CargoHomeFixture::command_home(&fixture.host, &checkout);
    assert_eq!(host, Some(fixture.home.join(".cargo")));
    assert_eq!(
        CargoHomeFixture::command_home(&fixture.managed, &checkout),
        host,
    );
}

#[test]
fn cargo_home_is_independent_of_checkout() {
    let fixture = CargoHomeFixture::new();
    for (index, name) in ["a/zccache", "b/zccache-preprune", "a/lokr", "a/kernal-api"]
        .into_iter()
        .enumerate()
    {
        let checkout = fixture.checkout(name);
        if index % 2 == 0 {
            std::fs::create_dir_all(checkout.join(".cargo")).expect("project config dir");
        }
        assert_eq!(
            CargoHomeFixture::command_home(&fixture.managed, &checkout),
            Some(fixture.home.join(".cargo")),
            "{name}",
        );
    }
}

#[test]
fn explicit_cargo_home_wins() {
    let fixture = CargoHomeFixture::new();
    let custom = fixture.checkout("custom");
    let _explicit = EnvVarGuard::set(crate::core::EnvKey::CargoHome, &custom);
    for binary in [&fixture.managed, &fixture.host] {
        assert_eq!(
            CargoHomeFixture::command_home(binary, &fixture.home),
            Some(custom.clone()),
        );
    }
    let _empty = EnvVarGuard::set(crate::core::EnvKey::CargoHome, "");
    assert_eq!(
        CargoHomeFixture::command_home(&fixture.managed, &fixture.home),
        Some(PathBuf::new()),
    );
    let relative = PathBuf::from("relative-cargo");
    let _relative = EnvVarGuard::set(crate::core::EnvKey::CargoHome, &relative);
    assert_eq!(
        CargoHomeFixture::command_home(&fixture.managed, &fixture.home),
        Some(relative),
    );
}

#[test]
fn scoped_build_uses_its_own_cargo_home_unless_explicit() {
    let fixture = CargoHomeFixture::new();
    let checkout = fixture.checkout("workspace");
    for scope in ["tenant-a", "tenant-b"] {
        let _scope = EnvVarGuard::set(crate::core::EnvKey::SoldrScope, scope);
        assert_eq!(
            CargoHomeFixture::command_home(&fixture.host, &checkout),
            Some(fixture.home.join(".soldr/scopes").join(scope).join("cargo")),
        );
    }
    let _scope = EnvVarGuard::set(crate::core::EnvKey::SoldrScope, "tenant-a");
    let custom = fixture.checkout("explicit");
    let _explicit = EnvVarGuard::set(crate::core::EnvKey::CargoHome, &custom);
    assert_eq!(
        CargoHomeFixture::command_home(&fixture.host, &checkout),
        Some(custom),
    );
}

#[test]
fn headless_build_with_a_soldr_root_keeps_a_cargo_home() {
    if crate::platform::host::facts::os() != crate::platform::host::facts::HostOs::Linux {
        return;
    }
    let fixture = CargoHomeFixture::new();
    let _home = EnvVarGuard::remove(crate::core::EnvKey::Home);
    assert_eq!(
        build_cargo_home(None),
        Some((fixture.home.join(".soldr/cargo"), "managed")),
    );
}

#[test]
fn child_cargo_home_override_and_removal_are_preserved() {
    let fixture = CargoHomeFixture::new();
    let mut command = std::process::Command::new(&fixture.managed);
    command
        .current_dir(&fixture.home)
        .env_key(crate::core::EnvKey::CargoHome, "child");
    apply_resolved_toolchain_homes(&mut command, &fixture.managed);
    let cargo_home = |command: &std::process::Command| {
        command
            .get_envs()
            .find(|(name, _)| *name == "CARGO_HOME")
            .map(|(_, value)| value.map(std::ffi::OsStr::to_os_string))
    };
    assert_eq!(cargo_home(&command), Some(Some("child".into())));
    command.env_remove_key(crate::core::EnvKey::CargoHome);
    apply_resolved_toolchain_homes(&mut command, &fixture.managed);
    assert_eq!(cargo_home(&command), Some(None));
}

#[test]
fn project_local_dot_cargo_still_respected() {
    let fixture = CargoHomeFixture::new();
    let checkout = fixture.checkout("project");
    let config = checkout.join(".cargo");
    std::fs::create_dir_all(&config).expect("project config dir");
    std::fs::write(
        config.join("config.toml"),
        "[alias]
xtask = 'run'
",
    )
    .expect("config");
    assert_eq!(
        build_cargo_home(Some(&checkout)),
        Some((fixture.home.join(".cargo"), "host")),
    );

    std::fs::create_dir_all(config.join("bin")).expect("project Cargo bin");
    let project_home = std::fs::canonicalize(config).expect("project Cargo home");
    assert_eq!(
        build_cargo_home(Some(&checkout)),
        Some((project_home.clone(), "project")),
    );
    assert_eq!(
        CargoHomeFixture::command_home(&fixture.managed, &checkout),
        Some(project_home),
    );
}

#[test]
fn worker_env_and_interactive_env_agree() {
    let fixture = CargoHomeFixture::new();
    let checkout = fixture.checkout("project");
    let _interactive = EnvVarGuard::remove(crate::core::EnvKey::SoldrForgeWorkerBuild);
    let interactive = CargoHomeFixture::command_home(&fixture.host, &checkout);
    let _worker = EnvVarGuard::set(crate::core::EnvKey::SoldrForgeWorkerBuild, "1");
    assert_eq!(
        CargoHomeFixture::command_home(&fixture.managed, &checkout),
        interactive,
    );
}

#[test]
fn local_gate_home_does_not_fork_cargo_home() {
    let fixture = CargoHomeFixture::new();
    let checkout = fixture.checkout("project");
    let host_home = fixture.home.join(".cargo");
    let _gate = EnvVarGuard::set(
        crate::core::EnvKey::SoldrCacheDir,
        fixture
            .home
            .join(".cache/soldr-local-gate/abcdef/home/.soldr"),
    );
    assert_eq!(
        CargoHomeFixture::command_home(&fixture.host, &checkout),
        Some(host_home.clone())
    );

    // ci/workspace_test.py supplies the caller's Cargo home when it changes
    // HOME to isolate the daemon.
    let gate_home = fixture.checkout(".cache/soldr-local-gate/abcdef/home");
    let _home = EnvVarGuard::set(crate::core::EnvKey::Home, &gate_home);
    let _profile = EnvVarGuard::set(crate::core::EnvKey::Userprofile, &gate_home);
    let _explicit = EnvVarGuard::set(crate::core::EnvKey::CargoHome, &host_home);
    assert_eq!(
        CargoHomeFixture::command_home(&fixture.host, &checkout),
        Some(host_home)
    );
}

fn registry_context(
    registry_source: &str,
    worktree: &str,
    cargo_home: &str,
    remap: Option<&str>,
) -> zccache::depgraph::context::RustcCompileContext {
    let mut argv = vec![registry_source.to_owned(), "--crate-name=dep".to_owned()];
    if let Some(remap) = remap {
        argv.push(format!("--remap-path-prefix={remap}"));
    }
    let parsed = zccache::depgraph::rustc_args::parse_rustc_args(&argv, Path::new(worktree));
    zccache::depgraph::context::RustcCompileContext::from_parsed_args(
        &parsed,
        &[("CARGO_HOME".to_owned(), cargo_home.to_owned())],
        zccache::hash::ContentHash::from_bytes([1; 32]),
    )
}

#[test]
fn registry_source_path_differs_keys_without_remap() {
    let a = registry_context("/A/registry/src/idx/foo-1.0/src/lib.rs", "/a", "/A", None);
    let b = registry_context("/B/registry/src/idx/foo-1.0/src/lib.rs", "/a", "/B", None);
    assert_ne!(a.context_key(), b.context_key());
}

#[test]
fn same_cargo_home_same_key() {
    let source = "/host/registry/src/idx/foo-1.0/src/lib.rs";
    let a = registry_context(source, "/a", "/host", Some("/a=."));
    let b = registry_context(source, "/b", "/host", Some("/b=."));
    assert_eq!(
        a.context_key_with_root(Some(Path::new("/a"))),
        b.context_key_with_root(Some(Path::new("/b"))),
    );
}

#[cfg(feature = "ui")]
#[test]
fn ui_alias_and_cli_are_materialized_from_the_same_soldr_image() {
    let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = SoldrPaths::with_root(root.path().join("soldr"));
    let ui = ui_shim_binary(&paths).unwrap();
    let cli = ui_cli_binary(&paths).unwrap();
    assert_eq!(ui.file_stem().unwrap(), "soldr-ui");
    assert_eq!(cli.file_stem().unwrap(), "soldr");
    assert_eq!(ui.parent(), cli.parent());
    assert_eq!(
        std::fs::metadata(ui).unwrap().len(),
        std::fs::metadata(cli).unwrap().len()
    );
}

// soldr#5766 (META-06): explicit_cargo_home_binary must reject rustup proxy
// binaries (where `rustup` sits alongside `rustc` in `$CARGO_HOME/bin`) so
// `resolve_toolchain_binary` falls through to `rustup which` and returns the
// real `<rustup_home>/toolchains/<ch>/bin/<tool>` executable.
#[test]
fn meta_06_explicit_cargo_home_binary_rejects_rustup_proxy() {
    let _lock = TEST_PROCESS_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
    let bin_dir = tmp.path().join("bin");
    std::fs::create_dir_all(&bin_dir).expect("mkdir bin");
    let exe_suffix = std::env::consts::EXE_SUFFIX;
    std::fs::write(bin_dir.join(format!("rustc{exe_suffix}")), "").expect("write rustc");
    std::fs::write(bin_dir.join(format!("rustup{exe_suffix}")), "").expect("write rustup");

    let _cargo_home = EnvVarGuard::set(crate::core::EnvKey::CargoHome, tmp.path());
    let _registry_home = EnvVarGuard::remove(crate::core::EnvKey::SoldrRegistryCargoHome);

    assert_eq!(
        cargo_home::explicit_cargo_home_binary("rustc"),
        None,
        "META-06: must reject $CARGO_HOME/bin/rustc when rustup proxy sits beside it"
    );

    // Without rustup in the same dir, a standalone toolchain binary is still accepted.
    let standalone = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
    let standalone_bin = standalone.path().join("bin");
    std::fs::create_dir_all(&standalone_bin).expect("mkdir bin");
    let standalone_rustc = standalone_bin.join(format!("rustc{exe_suffix}"));
    std::fs::write(&standalone_rustc, "").expect("write standalone rustc");
    let _cargo_home_standalone =
        EnvVarGuard::set(crate::core::EnvKey::CargoHome, standalone.path());
    assert_eq!(
        cargo_home::explicit_cargo_home_binary("rustc"),
        Some(standalone_rustc)
    );
}
