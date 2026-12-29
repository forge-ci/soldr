//! Unit coverage for the soldr#2349 local-build fallback (tier 2 of
//! `ensure_prebuilt_driver`): the marker schema, its round-trip and
//! mismatch behavior, the skip condition, the two new env-var switches, and
//! the strict-trust-mode decision documented on
//! `refuse_local_build_under_strict_trust`.
//!
//! Deliberately does not exercise `build_and_install_driver_from_source` or
//! `ensure_local_driver_build`'s actual build path — that needs a real
//! pinned nightly toolchain, network access to crates.io, and minutes of
//! compile time, none of which belong in a unit test. What is tested here
//! is everything that does not require a toolchain: the pure marker key,
//! the on-disk marker contract, the lock's exclusivity, the two
//! env-var-driven decisions (fallback on/off, strict trust refusal), and
//! the probe verdict that decides whether tier 2 is even reachable.
//!
//! Env-var mutations use the crate's shared [`crate::TEST_PROCESS_ENV_LOCK`]
//! barrier via [`crate::EnvVarGuard`] rather than a private mutex:
//! `SOLDR_TRUST_MODE` and `SOLDR_ALLOW_DYLINT_DRIVER_BUILD` are read by
//! production code elsewhere in the crate, so a private barrier here would
//! not actually exclude those readers (`env_lock_lint.rs`'s whole point).

use super::*;
use crate::TEST_PROCESS_ENV_LOCK as ENV_LOCK;

fn sample_plan() -> DylintToolchainPlan {
    DylintToolchainPlan::identity(
        "nightly-2026-05-28-x86_64-unknown-linux-gnu".to_string(),
        "1.96.0-nightly".to_string(),
        "0123456789abcdef".to_string(),
    )
}

fn sample_marker() -> DylintDriverBuildMarker {
    local_driver_build_marker(&sample_plan(), "6.0.3", "x86_64-unknown-linux-gnu")
}

// ---------------------------------------------------------------------
// Marker round-trip + mismatch.
// ---------------------------------------------------------------------

#[test]
fn marker_round_trips_through_disk() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let marker_path = temp.path().join(DRIVER_BUILD_MARKER_NAME);
    let marker = sample_marker();

    assert!(read_driver_build_marker(&marker_path).is_none());

    write_driver_build_marker(&marker_path, &marker).expect("write marker");
    let restored = read_driver_build_marker(&marker_path).expect("marker must be readable back");
    assert_eq!(restored, marker);
}

#[test]
fn marker_write_is_atomic_replace_not_append() {
    // Writing twice must leave exactly the second marker on disk, proving
    // the temp-file + rename replaces rather than corrupts/append the
    // existing file (soldr#2349, mirroring dylint_cook.rs's
    // `replace_marker_file` contract).
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let marker_path = temp.path().join(DRIVER_BUILD_MARKER_NAME);

    let first = local_driver_build_marker(&sample_plan(), "6.0.3", "x86_64-unknown-linux-gnu");
    write_driver_build_marker(&marker_path, &first).expect("first write");

    let mut second_plan = sample_plan();
    second_plan.compiler_commit = "fedcba9876543210".to_string();
    let second = local_driver_build_marker(&second_plan, "6.0.3", "x86_64-unknown-linux-gnu");
    write_driver_build_marker(&marker_path, &second).expect("second write");

    let restored = read_driver_build_marker(&marker_path).expect("marker must be readable");
    assert_eq!(restored, second);
    assert_ne!(restored, first);
}

#[test]
fn marker_mismatches_on_nightly_change() {
    let base = local_driver_build_marker(&sample_plan(), "6.0.3", "x86_64-unknown-linux-gnu");

    let mut other_plan = sample_plan();
    other_plan.channel = "nightly-2026-06-11-x86_64-unknown-linux-gnu".to_string();
    let other = local_driver_build_marker(&other_plan, "6.0.3", "x86_64-unknown-linux-gnu");

    assert_ne!(
        base, other,
        "a different nightly channel must not satisfy the same marker"
    );
}

#[test]
fn marker_mismatches_on_cargo_dylint_version_change() {
    let plan = sample_plan();
    let base = local_driver_build_marker(&plan, "6.0.3", "x86_64-unknown-linux-gnu");
    let other = local_driver_build_marker(&plan, "6.0.4", "x86_64-unknown-linux-gnu");

    assert_ne!(
        base, other,
        "a cargo-dylint version bump must not satisfy a marker built for the old version"
    );
}

#[test]
fn marker_mismatches_on_host_triple_change() {
    let plan = sample_plan();
    let base = local_driver_build_marker(&plan, "6.0.3", "x86_64-unknown-linux-gnu");
    let other = local_driver_build_marker(&plan, "6.0.3", "aarch64-apple-darwin");

    assert_ne!(
        base, other,
        "a marker built for one host triple must not satisfy a different host"
    );
}

#[test]
fn marker_mismatches_on_schema_version_change() {
    // Not one of the four axes the task names explicitly, but the schema
    // field exists precisely to make this case fail closed too: a marker
    // written by an older/newer schema must never be misread as current.
    let mut old = sample_marker();
    old.schema_version = DRIVER_BUILD_MARKER_SCHEMA_VERSION.wrapping_add(1);
    let current = sample_marker();
    assert_ne!(old.schema_version, current.schema_version);
    assert_ne!(old, current);
}

// ---------------------------------------------------------------------
// Skip requires the binary to exist.
// ---------------------------------------------------------------------

/// `driver_build_satisfied` takes an explicit `driver_dir`, but its second
/// half (`require_prebuilt_driver`) independently re-derives its own driver
/// directory from `(paths, plan)`. In production the two always agree
/// because `ensure_local_driver_build` computes `driver_dir` with this exact
/// same formula; tests must do the same or the probe silently looks in an
/// empty, unrelated directory and every assertion below would pass for the
/// wrong reason. `sample_plan()`'s channel is already fully qualified, so
/// this needs no host-triple lookup and is deterministic on any machine.
fn sample_driver_dir(paths: &SoldrPaths, plan: &DylintToolchainPlan) -> PathBuf {
    driver_root(paths, pinned_version())
        .toolchain_dir(&qualified_driver_channel(plan).expect("qualified channel"))
}

fn pinned_version() -> crate::fetch::DylintDriverVersion {
    crate::fetch::DylintDriverVersion::pinned().expect("cargo-dylint pin parses")
}

/// gh-runner remote gate, 2026-12-19: a soldr pinning cargo-dylint 6.2.0
/// shared a home with one pinning 6.6.0, both used
/// `dylint/drivers/<nightly>-<host>/`, and each kept finding the other's
/// driver. Soldr's own root is now scoped by the typed version.
#[test]
fn soldr_owned_driver_root_is_keyed_by_the_dylint_version() {
    use crate::fetch::DylintDriverVersion;
    let _g = ENV_LOCK.lock();
    let _unset = crate::EnvVarGuard::remove(crate::core::EnvKey::DylintDriverPath);
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = SoldrPaths::with_root(temp.path().join("soldr"));
    let old = driver_root(&paths, DylintDriverVersion::new(6, 2, 0));
    let new = driver_root(&paths, DylintDriverVersion::new(6, 6, 0));
    assert_eq!(old.path(), paths.root.join("dylint/drivers/v6.2.0"));
    assert_eq!(new.path(), paths.root.join("dylint/drivers/v6.6.0"));
    let channel = "nightly-2026-11-13-x86_64-unknown-linux-gnu";
    assert_ne!(old.toolchain_dir(channel), new.toolchain_dir(channel));
}

#[test]
fn caller_driver_path_overrides_the_versioned_root() {
    let _g = ENV_LOCK.lock();
    let _unset_home = crate::EnvVarGuard::remove(crate::core::EnvKey::DylintHome);
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let chosen = temp.path().join("chosen");
    let _set = crate::EnvVarGuard::set(crate::core::EnvKey::DylintDriverPath, &chosen);
    let paths = SoldrPaths::with_root(temp.path().join("soldr"));
    let root = driver_root(&paths, pinned_version());
    assert_eq!(root.path(), chosen.as_path());
    assert_eq!(root.version(), None);
}

#[test]
fn caller_dylint_home_resolves_drivers_subdir_when_driver_path_unset() {
    let _g = ENV_LOCK.lock();
    let _unset_driver = crate::EnvVarGuard::remove(crate::core::EnvKey::DylintDriverPath);
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let home = temp.path().join("custom-home");
    let _set_home = crate::EnvVarGuard::set(crate::core::EnvKey::DylintHome, &home);
    let paths = SoldrPaths::with_root(temp.path().join("soldr"));
    let root = driver_root(&paths, pinned_version());
    assert_eq!(root.path(), home.join("drivers").as_path());
    assert_eq!(root.version(), None);
}

#[test]
fn apply_dylint_home_exports_non_deprecated_dylint_home_and_links_drivers() {
    let _g = ENV_LOCK.lock();
    let _unset_driver = crate::EnvVarGuard::remove(crate::core::EnvKey::DylintDriverPath);
    let _unset_home = crate::EnvVarGuard::remove(crate::core::EnvKey::DylintHome);
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = SoldrPaths::with_root(temp.path().join("soldr"));
    let version = pinned_version();
    let mut command = std::process::Command::new("cargo-dylint");
    apply_dylint_home_for_paths(&mut command, &paths, version);

    let envs: std::collections::HashMap<_, _> = command.get_envs().collect();
    let home_val = envs
        .get(std::ffi::OsStr::new("DYLINT_HOME"))
        .and_then(|v| *v)
        .expect("DYLINT_HOME should be exported instead of deprecated DYLINT_DRIVER_PATH");
    assert!(
        envs.get(std::ffi::OsStr::new("DYLINT_DRIVER_PATH"))
            .copied()
            .flatten()
            .is_none(),
        "DYLINT_DRIVER_PATH must not be set when DYLINT_HOME link succeeded"
    );
    let expected_home = paths
        .root
        .join("dylint")
        .join("homes")
        .join(version.directory_name());
    assert_eq!(Path::new(home_val), expected_home.as_path());
    let linked_drivers = expected_home.join("drivers");
    assert!(
        linked_drivers.is_dir(),
        "$DYLINT_HOME/drivers must resolve to an accessible directory"
    );
    let expected_storage = DylintDriverRoot::soldr_owned(&paths.root, version);
    assert_eq!(
        std::fs::canonicalize(&linked_drivers).unwrap(),
        std::fs::canonicalize(expected_storage.path()).unwrap()
    );
}

#[test]
fn apply_dylint_driver_path_bridges_caller_override_to_dylint_home() {
    let _g = ENV_LOCK.lock();
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let soldr_root = temp.path().join("soldr");
    let caller_dir = temp.path().join("forge-cache-dylint");
    std::fs::create_dir_all(&caller_dir).unwrap();
    let _cache = crate::EnvVarGuard::set(crate::core::EnvKey::SoldrCacheDir, &soldr_root);
    let _unset_home = crate::EnvVarGuard::remove(crate::core::EnvKey::DylintHome);
    let _set_driver = crate::EnvVarGuard::set(crate::core::EnvKey::DylintDriverPath, &caller_dir);

    let mut command = std::process::Command::new("cargo-dylint");
    apply_dylint_driver_path_for_channel(&mut command, None);

    let envs: std::collections::HashMap<_, _> = command.get_envs().collect();
    let home_val = envs
        .get(std::ffi::OsStr::new("DYLINT_HOME"))
        .and_then(|v| *v)
        .expect("caller DYLINT_DRIVER_PATH should bridge to DYLINT_HOME");
    assert_eq!(
        envs.get(std::ffi::OsStr::new("DYLINT_DRIVER_PATH"))
            .copied(),
        Some(None),
        "DYLINT_DRIVER_PATH must be explicitly removed from child env so cargo-dylint 6.6.0 does not warn"
    );
    let linked_drivers = Path::new(home_val).join("drivers");
    assert!(
        linked_drivers.is_dir(),
        "bridged $DYLINT_HOME/drivers must resolve to caller directory"
    );
    assert_eq!(
        std::fs::canonicalize(&linked_drivers).unwrap(),
        std::fs::canonicalize(&caller_dir).unwrap()
    );
}

/// A driver staged for a different cargo-dylint in the *legacy* unversioned
/// slot must be invisible: the probe reports "no driver binary", never
/// "driver version is 6.6.0, expected 6.2.0".
#[test]
fn a_legacy_unversioned_driver_is_not_picked_up() {
    let _g = ENV_LOCK.lock();
    let _unset = crate::EnvVarGuard::remove(crate::core::EnvKey::DylintDriverPath);
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = SoldrPaths::with_root(temp.path().join("soldr"));
    let plan = sample_plan();
    let channel = qualified_driver_channel(&plan).expect("qualified channel");
    let legacy = paths.root.join("dylint").join("drivers").join(&channel);
    std::fs::create_dir_all(&legacy).unwrap();
    std::fs::write(
        legacy.join("dylint-driver"),
        b"#!/bin/sh\necho dylint-driver 0.0.1\n",
    )
    .unwrap();
    let (verdict, error) = probe_prebuilt_driver(&plan, &paths).unwrap_err();
    assert_eq!(verdict, DriverProbeVerdict::NoUsableDriver);
    let message = error.to_string();
    assert!(
        message.contains("no driver binary at that path"),
        "{message}"
    );
    assert!(
        message.contains(&format!("v{}", pinned_version())),
        "{message}"
    );
}

#[test]
fn an_unbuildable_driver_source_is_refused_before_any_build() {
    use crate::fetch::DylintDriverVersion;
    let mut plan = sample_plan();
    plan.channel = "nightly-2026-11-13-x86_64-unknown-linux-gnu".into();
    let message = refuse_unbuildable_driver_source(&plan, DylintDriverVersion::new(6, 2, 0))
        .unwrap_err()
        .to_string();
    assert!(message.contains("rust-clippy at `master`"), "{message}");
    assert!(message.contains("Upgrade soldr"), "{message}");
    refuse_unbuildable_driver_source(&plan, DylintDriverVersion::new(6, 6, 0))
        .expect("6.6.0 checks out `main`");
}

#[test]
fn skip_is_refused_when_marker_matches_but_binary_is_absent() {
    let _g = ENV_LOCK.lock();
    let _unset = crate::EnvVarGuard::remove(crate::core::EnvKey::DylintDriverPath);
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = SoldrPaths::with_root(temp.path().join("soldr"));
    let plan = sample_plan();
    let driver_dir = sample_driver_dir(&paths, &plan);
    std::fs::create_dir_all(&driver_dir).unwrap();

    let marker = local_driver_build_marker(&plan, "6.0.3", "x86_64-unknown-linux-gnu");
    write_driver_build_marker(&driver_dir.join(DRIVER_BUILD_MARKER_NAME), &marker)
        .expect("write marker");

    // No `dylint-driver` file was ever created in `driver_dir`: a matching
    // marker alone must never be treated as a skip condition.
    assert!(
        !driver_build_satisfied(&driver_dir, &marker, &plan, &paths),
        "a matching marker next to a missing binary must not skip the build"
    );
}

#[test]
fn skip_is_refused_when_binary_exists_but_fails_the_probe() {
    // A present-but-non-functional file (e.g. left over from an
    // interrupted install, or simply not executable) must not satisfy the
    // skip either -- `require_prebuilt_driver`'s `-V` probe is what
    // ultimately gates it, not file presence alone.
    let _g = ENV_LOCK.lock();
    let _unset = crate::EnvVarGuard::remove(crate::core::EnvKey::DylintDriverPath);
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = SoldrPaths::with_root(temp.path().join("soldr"));
    let plan = sample_plan();
    let driver_dir = sample_driver_dir(&paths, &plan);
    std::fs::create_dir_all(&driver_dir).unwrap();
    std::fs::write(driver_dir.join("dylint-driver"), b"not an executable").unwrap();

    let marker = local_driver_build_marker(&plan, "6.0.3", "x86_64-unknown-linux-gnu");
    write_driver_build_marker(&driver_dir.join(DRIVER_BUILD_MARKER_NAME), &marker)
        .expect("write marker");

    assert!(
        !driver_build_satisfied(&driver_dir, &marker, &plan, &paths),
        "a present but non-executable file must not satisfy the skip condition"
    );
}

#[test]
fn skip_is_refused_when_marker_is_absent_even_if_something_is_on_disk() {
    let _g = ENV_LOCK.lock();
    let _unset = crate::EnvVarGuard::remove(crate::core::EnvKey::DylintDriverPath);
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = SoldrPaths::with_root(temp.path().join("soldr"));
    let plan = sample_plan();
    let driver_dir = sample_driver_dir(&paths, &plan);
    std::fs::create_dir_all(&driver_dir).unwrap();
    std::fs::write(driver_dir.join("dylint-driver"), b"not an executable").unwrap();

    let marker = local_driver_build_marker(&plan, "6.0.3", "x86_64-unknown-linux-gnu");

    // No marker was ever written.
    assert!(!driver_build_satisfied(&driver_dir, &marker, &plan, &paths));
}

// ---------------------------------------------------------------------
// SOLDR_DYLINT_DRIVER_FALLBACK: default-on opt-out.
// ---------------------------------------------------------------------

#[test]
fn fallback_defaults_on_when_unset() {
    let _g = ENV_LOCK.lock();
    let _unset = crate::EnvVarGuard::remove(crate::core::EnvKey::SoldrDylintDriverFallback);
    assert!(local_driver_build_fallback_enabled());
}

#[test]
fn fallback_off_spellings_disable_it() {
    let _g = ENV_LOCK.lock();
    for value in ["0", "false", "no", "off", "OFF"] {
        let _set = crate::EnvVarGuard::set(crate::core::EnvKey::SoldrDylintDriverFallback, value);
        assert!(
            !local_driver_build_fallback_enabled(),
            "{value:?} must disable the fallback"
        );
    }
}

#[test]
fn fallback_unrecognised_values_stay_on() {
    // Default-on switches keep an unrecognised value on -- only an
    // explicit off spelling turns them off (env_flag's `is_off_value`
    // contract; see the doc comment on DYLINT_DRIVER_FALLBACK_ENV_VAR).
    let _g = ENV_LOCK.lock();
    let _set = crate::EnvVarGuard::set(crate::core::EnvKey::SoldrDylintDriverFallback, "maybe");
    assert!(local_driver_build_fallback_enabled());
}

#[test]
fn fallback_on_spellings_stay_on() {
    let _g = ENV_LOCK.lock();
    for value in ["1", "true", "yes", "on"] {
        let _set = crate::EnvVarGuard::set(crate::core::EnvKey::SoldrDylintDriverFallback, value);
        assert!(
            local_driver_build_fallback_enabled(),
            "{value:?} must stay on"
        );
    }
}

// ---------------------------------------------------------------------
// The strict-trust-mode decision.
// ---------------------------------------------------------------------

#[test]
fn strict_trust_mode_refuses_the_local_build_fallback() {
    let _g = ENV_LOCK.lock();
    let _set = crate::EnvVarGuard::set(crate::core::EnvKey::SoldrTrustMode, "strict");

    let error = refuse_local_build_under_strict_trust()
        .expect_err("strict trust mode must refuse the local-build fallback");
    let message = error.to_string();
    assert!(message.contains("strict"), "unexpected error: {message}");
    assert!(
        message.contains("DYLINT_DRIVER_PATH"),
        "the refusal must point at the escape hatch: {message}"
    );
}

#[test]
fn permissive_trust_mode_permits_the_local_build_fallback() {
    let _g = ENV_LOCK.lock();
    let _set = crate::EnvVarGuard::set(crate::core::EnvKey::SoldrTrustMode, "permissive");
    refuse_local_build_under_strict_trust().expect("permissive mode must permit the fallback");
}

#[test]
fn absent_trust_mode_defaults_to_permitting_the_local_build_fallback() {
    let _g = ENV_LOCK.lock();
    let _unset = crate::EnvVarGuard::remove(crate::core::EnvKey::SoldrTrustMode);
    refuse_local_build_under_strict_trust().expect("default trust mode must permit the fallback");
}

// ---------------------------------------------------------------------
// The advisory lock is actually exclusive.
// ---------------------------------------------------------------------

#[test]
fn driver_build_lock_is_exclusive_within_the_process() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let driver_dir = temp.path().join("driver-dir");
    std::fs::create_dir_all(&driver_dir).unwrap();

    let _held = lock_driver_build(&driver_dir).expect("first lock must succeed");

    // A second, independent open + lock attempt on the same lock file must
    // contend rather than silently succeed -- otherwise two racing
    // processes could build the driver concurrently into the same
    // directory.
    let contender_path = driver_dir.join(DRIVER_BUILD_LOCK_NAME);
    let contender = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&contender_path)
        .expect("open contender handle");
    assert!(
        kernal_api::platform::fs::try_lock_exclusive(&contender).is_err(),
        "a second handle must not be able to take the lock while the first holds it"
    );

    drop(_held);

    // Once released, a fresh attempt succeeds.
    let _guard = kernal_api::platform::fs::try_lock_exclusive(&contender)
        .expect("the lock must be acquirable once released");
}

// ---------------------------------------------------------------------
// Build-recipe fidelity to upstream (pure string checks only -- no build).
// ---------------------------------------------------------------------

#[test]
fn cargo_toml_pins_the_exact_cargo_dylint_version() {
    let manifest = driver_build_cargo_toml("6.0.3");
    assert!(
        manifest.contains("dylint_driver = \"=6.0.3\""),
        "must pin dylint_driver to the exact cargo-dylint version: {manifest}"
    );
    assert!(manifest.contains(DRIVER_BUILD_PACKAGE_NAME));
}

/// soldr#4002 / gh-runner#488: an ambient stable `RUSTUP_TOOLCHAIN` must not
/// reach the driver build, or rustup's `rustc` proxy compiles `#![feature]`
/// crates on stable (E0554). Furthermore, `dylint_driver`'s `build.rs`
/// requires the host-qualified `<nightly>-<host_triple>` form in
/// `RUSTUP_TOOLCHAIN` — a bare `nightly-YYYY-MM-DD` fails its build script.
#[test]
fn driver_build_is_pinned_to_the_plan_nightly() {
    let bare_plan = DylintToolchainPlan::identity(
        "nightly-2026-05-28".to_string(),
        "1.96.0-nightly".to_string(),
        "0123456789abcdef".to_string(),
    );
    assert!(
        !is_fully_qualified_nightly(&bare_plan.channel),
        "test fixture starts from a bare nightly channel"
    );
    let qualified = qualified_driver_channel(&bare_plan).expect("qualify bare nightly");
    assert!(
        is_fully_qualified_nightly(&qualified),
        "bare nightly must be host-qualified before setting RUSTUP_TOOLCHAIN: {qualified}"
    );
    let rustc = Path::new("/toolchains/nightly-2026-05-28/bin/rustc");
    let mut command = std::process::Command::new("cargo");
    command.env_key(crate::core::EnvKey::RustupToolchain, "1.95.0");
    pin_driver_build_toolchain(&mut command, &qualified, rustc);
    let envs: std::collections::HashMap<_, _> = command.get_envs().collect();
    assert_eq!(
        envs[std::ffi::OsStr::new("RUSTUP_TOOLCHAIN")],
        Some(std::ffi::OsStr::new(&qualified))
    );
    assert_ne!(
        envs[std::ffi::OsStr::new("RUSTUP_TOOLCHAIN")],
        Some(std::ffi::OsStr::new(bare_plan.channel.as_str()))
    );
    assert_eq!(envs[std::ffi::OsStr::new("RUSTC")], Some(rustc.as_os_str()));
}

#[test]
fn main_rs_calls_the_upstream_driver_entry_point() {
    assert!(DRIVER_BUILD_MAIN_RS.contains("dylint_driver::dylint_driver(&args)"));
    assert!(DRIVER_BUILD_MAIN_RS.contains("#![feature(rustc_private)]"));
}

#[test]
fn required_components_match_upstream_driver_builder() {
    assert_eq!(
        DRIVER_BUILD_COMPONENTS,
        &["rustc-dev", "llvm-tools-preview"]
    );
}

#[test]
fn loader_wrapper_script_execs_the_real_binary_for_the_named_channel() {
    let script = local_driver_loader_wrapper_script("nightly-2026-05-28-x86_64-unknown-linux-gnu");
    assert!(script.starts_with("#!/bin/sh"));
    assert!(script.contains("nightly-2026-05-28-x86_64-unknown-linux-gnu/lib"));
    assert!(script.contains("[ -n \"${NIX_LD_LIBRARY_PATH:-}\" ]"));
    assert!(script.contains("$lib:$NIX_LD_LIBRARY_PATH${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"));
    assert!(script.contains("exec \"$dir/dylint-driver-real\" \"$@\""));
}

fn command_paths(command: &std::process::Command, key: &str) -> Vec<PathBuf> {
    let value = command
        .get_envs()
        .find(|(configured_key, _)| *configured_key == std::ffi::OsStr::new(key))
        .and_then(|(_, value)| value.map(std::ffi::OsString::from))
        .expect("driver runtime environment must configure the loader path");
    std::env::split_paths(&value).collect()
}

fn fake_rustc_for_driver_runtime(temp: &kernal_api::fs::TemporaryDirectory) -> PathBuf {
    let rustc = temp.path().join("toolchain").join("bin").join("rustc");
    std::fs::create_dir_all(rustc.parent().expect("rustc has a parent")).unwrap();
    std::fs::write(&rustc, b"").unwrap();
    rustc
}

#[test]
fn linux_driver_runtime_path_puts_toolchain_then_nix_then_inherited_loader_paths() {
    if crate::platform::host::facts::os() != crate::platform::host::facts::HostOs::Linux {
        return;
    }
    let _g = ENV_LOCK.lock();
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let plan = sample_plan();
    let rustc = fake_rustc_for_driver_runtime(&temp);
    let _rustc = crate::EnvVarGuard::set(crate::core::EnvKey::SoldrTestRustcBin, &rustc);
    let nix_paths = vec![temp.path().join("nix-a"), temp.path().join("nix-b")];
    let inherited_paths = vec![temp.path().join("loader-a"), temp.path().join("loader-b")];
    let nix_value = std::env::join_paths(&nix_paths).expect("valid Nix loader path");
    let inherited_value =
        std::env::join_paths(&inherited_paths).expect("valid inherited loader path");
    let _nix = crate::EnvVarGuard::set(crate::core::EnvKey::NixLdLibraryPath, &nix_value);
    let _inherited = crate::EnvVarGuard::set(crate::core::EnvKey::LdLibraryPath, &inherited_value);
    let mut command = std::process::Command::new("dylint-driver");

    apply_driver_runtime_environment(&mut command, &plan).expect("configure driver environment");

    assert_eq!(
        command_paths(&command, "LD_LIBRARY_PATH"),
        [
            vec![temp.path().join("toolchain").join("lib")],
            nix_paths,
            inherited_paths
        ]
        .concat()
    );
}

#[test]
fn linux_driver_runtime_path_ignores_an_empty_nix_loader_path() {
    if crate::platform::host::facts::os() != crate::platform::host::facts::HostOs::Linux {
        return;
    }
    let _g = ENV_LOCK.lock();
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let plan = sample_plan();
    let rustc = fake_rustc_for_driver_runtime(&temp);
    let _rustc = crate::EnvVarGuard::set(crate::core::EnvKey::SoldrTestRustcBin, &rustc);
    let inherited_paths = vec![temp.path().join("loader-a"), temp.path().join("loader-b")];
    let inherited_value =
        std::env::join_paths(&inherited_paths).expect("valid inherited loader path");
    let _nix = crate::EnvVarGuard::set(crate::core::EnvKey::NixLdLibraryPath, "");
    let _inherited = crate::EnvVarGuard::set(crate::core::EnvKey::LdLibraryPath, &inherited_value);
    let mut command = std::process::Command::new("dylint-driver");

    apply_driver_runtime_environment(&mut command, &plan).expect("configure driver environment");

    assert_eq!(
        command_paths(&command, "LD_LIBRARY_PATH"),
        [
            vec![temp.path().join("toolchain").join("lib")],
            inherited_paths
        ]
        .concat()
    );
}

#[test]
fn linux_driver_runtime_path_ignores_an_unset_nix_loader_path() {
    if crate::platform::host::facts::os() != crate::platform::host::facts::HostOs::Linux {
        return;
    }
    let _g = ENV_LOCK.lock();
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let plan = sample_plan();
    let rustc = fake_rustc_for_driver_runtime(&temp);
    let _rustc = crate::EnvVarGuard::set(crate::core::EnvKey::SoldrTestRustcBin, &rustc);
    let inherited_paths = vec![temp.path().join("loader-a"), temp.path().join("loader-b")];
    let inherited_value =
        std::env::join_paths(&inherited_paths).expect("valid inherited loader path");
    let _nix = crate::EnvVarGuard::remove(crate::core::EnvKey::NixLdLibraryPath);
    let _inherited = crate::EnvVarGuard::set(crate::core::EnvKey::LdLibraryPath, &inherited_value);
    let mut command = std::process::Command::new("dylint-driver");

    apply_driver_runtime_environment(&mut command, &plan).expect("configure driver environment");

    assert_eq!(
        command_paths(&command, "LD_LIBRARY_PATH"),
        [
            vec![temp.path().join("toolchain").join("lib")],
            inherited_paths
        ]
        .concat()
    );
}

// ---------------------------------------------------------------------
// soldr#2436 vs. soldr#2349: the probe verdict decides whether tier 2
// may run at all.
//
// A missing (or wrong-identity) driver is what the fetch and local-build
// tiers exist to cure. A driver that blew the bounded `-V` deadline is
// not: the binary is there and was executing, and building another one
// cannot make an unresponsive host answer -- it only turns soldr#2436's
// deliberately bounded failure into a `rustup component add` plus a full
// `rustc_private` compile before reporting the same verdict.
// ---------------------------------------------------------------------

#[test]
fn missing_driver_verdict_permits_the_local_build_fallback() {
    assert!(local_build_fallback_applies(
        DriverProbeVerdict::NoUsableDriver
    ));
}

#[test]
fn timed_out_probe_verdict_refuses_the_local_build_fallback() {
    assert!(!local_build_fallback_applies(
        DriverProbeVerdict::ProbeTimedOut
    ));
}

#[test]
fn unusable_driver_verdict_evicts_cached_driver_for_single_retry() {
    assert!(should_evict_cached_driver(
        DriverProbeVerdict::NoUsableDriver
    ));
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = SoldrPaths::with_root(temp.path().join("soldr"));
    let cached_dir = paths.bin.join("dylint-driver-6.6.0-nightly-2026-05-28");
    std::fs::create_dir_all(&cached_dir).unwrap();
    std::fs::write(cached_dir.join("dylint-driver"), b"abi-mismatch").unwrap();
    let probe_err = SoldrError::Other("version probe exited with exit status: 127".into());

    assert!(
        evict_cached_driver_if_unusable(
            &paths,
            crate::fetch::DylintDriverVersion::new(6, 6, 0),
            "nightly-2026-05-28-x86_64-unknown-linux-gnu",
            DriverProbeVerdict::NoUsableDriver,
            &probe_err,
        ),
        "eviction of a present cached driver on NoUsableDriver must signal a retry"
    );
    assert!(
        !cached_dir.exists(),
        "stale cached driver directory must be removed"
    );
    assert!(
        !evict_cached_driver_if_unusable(
            &paths,
            crate::fetch::DylintDriverVersion::new(6, 6, 0),
            "nightly-2026-05-28-x86_64-unknown-linux-gnu",
            DriverProbeVerdict::NoUsableDriver,
            &probe_err,
        ),
        "when nothing was evicted, caller must not retry"
    );
}

#[test]
fn timed_out_probe_verdict_never_evicts_cached_driver() {
    assert!(!should_evict_cached_driver(
        DriverProbeVerdict::ProbeTimedOut
    ));
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = SoldrPaths::with_root(temp.path().join("soldr"));
    let cached_dir = paths.bin.join("dylint-driver-6.6.0-nightly-2026-05-28");
    std::fs::create_dir_all(&cached_dir).unwrap();
    std::fs::write(cached_dir.join("dylint-driver"), b"slow-host").unwrap();
    let probe_err = SoldrError::Other("version probe exceeded the 10-second deadline".into());

    assert!(
        !evict_cached_driver_if_unusable(
            &paths,
            crate::fetch::DylintDriverVersion::new(6, 6, 0),
            "nightly-2026-05-28-x86_64-unknown-linux-gnu",
            DriverProbeVerdict::ProbeTimedOut,
            &probe_err,
        ),
        "a timed-out probe must not evict or retry"
    );
    assert!(
        cached_dir.exists(),
        "cached driver directory must remain intact on ProbeTimedOut"
    );
}

#[test]
fn toolchain_environment_unavailable_verdict_never_evicts_or_escalates() {
    assert!(!should_evict_cached_driver(
        DriverProbeVerdict::ToolchainEnvironmentUnavailable
    ));
    assert!(!local_build_fallback_applies(
        DriverProbeVerdict::ToolchainEnvironmentUnavailable
    ));

    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = SoldrPaths::with_root(temp.path().join("soldr"));
    let cached_dir = paths.bin.join("dylint-driver-6.6.0-nightly-2026-11-13");
    std::fs::create_dir_all(&cached_dir).unwrap();
    std::fs::write(cached_dir.join("dylint-driver"), b"healthy-driver").unwrap();
    let probe_err = SoldrError::Other(
        "failed to resolve rustc via rustup: error: 'rustc' is not installed for the toolchain"
            .into(),
    );

    assert!(
        !evict_cached_driver_if_unusable(
            &paths,
            crate::fetch::DylintDriverVersion::new(6, 6, 0),
            "nightly-2026-11-13-x86_64-unknown-linux-gnu",
            DriverProbeVerdict::ToolchainEnvironmentUnavailable,
            &probe_err,
        ),
        "missing-rustc probe error must never evict a healthy cached driver"
    );
    assert!(
        cached_dir.join("dylint-driver").is_file(),
        "healthy cached driver binary must remain intact when rustc is missing"
    );
}

#[test]
fn missing_rustc_during_driver_probe_returns_env_unavailable_and_preserves_healthy_driver() {
    if is_windows() {
        return;
    }
    let _g = ENV_LOCK.lock();
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = SoldrPaths::with_root(temp.path().join("soldr"));
    let plan = sample_plan();
    let _unset_driver = crate::EnvVarGuard::remove(crate::core::EnvKey::DylintDriverPath);
    let _unset_dylint_home = crate::EnvVarGuard::remove(crate::core::EnvKey::DylintHome);
    let _unset_rustc = crate::EnvVarGuard::remove(crate::core::EnvKey::SoldrTestRustcBin);
    let _unset_real_rustc = crate::EnvVarGuard::remove(crate::core::EnvKey::SoldrRealRustc);
    let _disable_bin_cache =
        crate::EnvVarGuard::set(crate::core::EnvKey::SoldrToolchainBinCache, "off");
    let _rustup_home =
        crate::EnvVarGuard::set(crate::core::EnvKey::RustupHome, temp.path().join("rustup"));

    let fake_rustup = temp.path().join("fake-rustup");
    std::fs::write(
        &fake_rustup,
        "#!/bin/sh\necho \"error: 'rustc' is not installed for the toolchain\" >&2\nexit 1\n",
    )
    .unwrap();
    crate::platform::fs::permissions::make_executable(&fake_rustup).unwrap();
    let _rustup_bin =
        crate::EnvVarGuard::set(crate::core::EnvKey::SoldrTestRustupBin, &fake_rustup);

    // Place a healthy driver binary in the expected driver dir AND in paths.bin.
    let driver_dir = sample_driver_dir(&paths, &plan);
    std::fs::create_dir_all(&driver_dir).unwrap();
    let driver = driver_dir.join("dylint-driver");
    std::fs::write(&driver, "#!/bin/sh\necho 'dylint-driver 6.6.0'\n").unwrap();
    crate::platform::fs::permissions::make_executable(&driver).unwrap();
    let cached_bin_dir = paths.bin.join(format!(
        "dylint-driver-{}-{}",
        pinned_version(),
        plan.channel
    ));
    std::fs::create_dir_all(&cached_bin_dir).unwrap();
    std::fs::write(cached_bin_dir.join("dylint-driver"), b"healthy-driver").unwrap();

    let (verdict, error) = probe_prebuilt_driver(&plan, &paths)
        .expect_err("missing rustc must fail runtime env setup");
    assert_eq!(
        verdict,
        DriverProbeVerdict::ToolchainEnvironmentUnavailable,
        "missing rustc must classify as ToolchainEnvironmentUnavailable, not NoUsableDriver: {error}"
    );
    assert!(
        !evict_cached_driver_if_unusable(&paths, pinned_version(), &plan.channel, verdict, &error),
        "must not evict healthy cached driver on missing rustc"
    );
    assert!(
        driver.is_file() && cached_bin_dir.join("dylint-driver").is_file(),
        "healthy driver binaries must survive a missing-rustc probe"
    );
}

#[test]
fn absent_driver_probes_as_no_usable_driver() {
    let _g = ENV_LOCK.lock();
    let _unset = crate::EnvVarGuard::remove(crate::core::EnvKey::DylintDriverPath);
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = SoldrPaths::with_root(temp.path().join("soldr"));
    let plan = sample_plan();

    let (verdict, _error) =
        probe_prebuilt_driver(&plan, &paths).expect_err("no driver exists on disk");
    assert_eq!(verdict, DriverProbeVerdict::NoUsableDriver);
    assert!(
        local_build_fallback_applies(verdict),
        "a genuinely missing driver must still reach the local-build fallback"
    );
}

/// A probe fixture: `script` installed as the plan's driver, with the
/// plan's rustc pointed at a stand-in so the probe itself -- not toolchain
/// resolution -- is what the test measures. The guards stay alive with it.
struct ProbeFixture {
    temp: kernal_api::fs::TemporaryDirectory,
    paths: SoldrPaths,
    plan: DylintToolchainPlan,
    _unset: crate::EnvVarGuard,
    _rustc: crate::EnvVarGuard,
}

fn probe_fixture(script: &str) -> ProbeFixture {
    let unset = crate::EnvVarGuard::remove(crate::core::EnvKey::DylintDriverPath);
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = SoldrPaths::with_root(temp.path().join("soldr"));
    let plan = sample_plan();
    let fake_rustc = temp.path().join("toolchain").join("bin").join("rustc");
    std::fs::create_dir_all(fake_rustc.parent().unwrap()).unwrap();
    std::fs::write(&fake_rustc, b"").unwrap();
    let rustc = crate::EnvVarGuard::set(crate::core::EnvKey::SoldrTestRustcBin, &fake_rustc);
    let driver_dir = sample_driver_dir(&paths, &plan);
    std::fs::create_dir_all(&driver_dir).unwrap();
    let driver = driver_dir.join("dylint-driver");
    std::fs::write(&driver, script).unwrap();
    crate::platform::fs::permissions::make_executable(&driver).expect("chmod fixture driver");
    ProbeFixture {
        temp,
        paths,
        plan,
        _unset: unset,
        _rustc: rustc,
    }
}

fn is_windows() -> bool {
    crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows
}

#[test]
fn probe_deadline_defaults_to_ten_seconds() {
    let _g = ENV_LOCK.lock();
    let _unset = crate::EnvVarGuard::remove(crate::core::EnvKey::SoldrDylintProbeTimeoutSecs);
    assert_eq!(probe_deadline(), std::time::Duration::from_secs(10));
}

#[test]
fn probe_deadline_honours_a_positive_override_and_ignores_the_rest() {
    let _g = ENV_LOCK.lock();
    for (value, expected) in [
        ("30", 30),
        (" 7 ", 7),
        ("0", 10),
        ("-3", 10),
        ("soon", 10),
        ("", 10),
    ] {
        let _set = crate::EnvVarGuard::set(crate::core::EnvKey::SoldrDylintProbeTimeoutSecs, value);
        assert_eq!(
            probe_deadline(),
            std::time::Duration::from_secs(expected),
            "{DYLINT_PROBE_TIMEOUT_ENV_VAR}={value:?}"
        );
    }
}

#[test]
fn hanging_driver_probes_as_timed_out_and_stays_bounded() {
    // The fixture is a `sleep` shell script, so this is Unix-only; the
    // Windows probe path is covered by the shared verdict tests above.
    if is_windows() {
        return;
    }
    let _g = ENV_LOCK.lock();
    let _deadline = crate::EnvVarGuard::set(crate::core::EnvKey::SoldrDylintProbeTimeoutSecs, "1");
    let fixture = probe_fixture("#!/bin/sh\nsleep 60\n");

    let started = std::time::Instant::now();
    let (verdict, error) = probe_prebuilt_driver(&fixture.plan, &fixture.paths)
        .expect_err("a hung driver must not probe clean");
    let elapsed = started.elapsed();

    assert_eq!(verdict, DriverProbeVerdict::ProbeTimedOut);
    assert!(
        !local_build_fallback_applies(verdict),
        "a hung probe must not escalate to a local driver build"
    );
    assert!(
        error
            .to_string()
            .contains("version probe exceeded the 1-second deadline and the 2-second retry"),
        "unexpected probe error: {error}"
    );
    // 1 s, then the 2 s retry: the hung verdict waits out both attempts...
    assert!(
        elapsed >= std::time::Duration::from_secs(3),
        "a timed-out probe must be retried before it counts as hung, took {elapsed:?}"
    );
    // ...and 30 s leaves a wide scheduler margin while still proving the
    // classification did not wait out the 60 s sleep.
    assert!(
        elapsed < std::time::Duration::from_secs(30),
        "probe classification must stay bounded, took {elapsed:?}"
    );
}

#[test]
fn slow_first_probe_is_retried_and_the_driver_is_usable() {
    // A cold page cache makes only the first `-V` slow: the fixture sleeps
    // past the 1 s deadline once, then answers at once (#4954's Dell runner).
    if is_windows() {
        return;
    }
    let _g = ENV_LOCK.lock();
    let _deadline = crate::EnvVarGuard::set(crate::core::EnvKey::SoldrDylintProbeTimeoutSecs, "1");
    let version = crate::fetch::known_tools::lookup_by_crate("cargo-dylint")
        .and_then(|spec| spec.pinned_version)
        .expect("cargo-dylint registry pin");
    let warm = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let marker = warm.path().join("warm");
    let fixture = probe_fixture(&format!(
        "#!/bin/sh\nif [ -e '{m}' ]; then echo 'dylint-driver {version}'; exit 0; fi\n: > '{m}'\nexec sleep 5\n",
        m = marker.display()
    ));

    let driver = probe_prebuilt_driver(&fixture.plan, &fixture.paths)
        .expect("the retry must find the warmed driver usable");
    assert!(driver.starts_with(fixture.temp.path()));
    assert!(marker.exists(), "the first attempt must have run");
}

// ---------------------------------------------------------------------
// Driver install never deletes before renaming (soldr#3538).
// ---------------------------------------------------------------------

/// The tier-2 install path shares the catalogue path's contract: the
/// destination must still hold its old bytes at the moment the rename
/// runs, because concurrent `soldr cargo dylint` runs in sibling worktrees
/// exec/probe the same driver directory. A delete-before-rename opens an
/// ENOENT window for them (the reported `soldr: IO error: No such file or
/// directory`); this asserts the rename-over ordering directly.
#[test]
fn driver_install_renames_over_the_destination_without_deleting_it_first() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let destination = temp.path().join("dylint-driver-real");
    let temporary = temp.path().join(".dylint-driver-real.part-test");
    std::fs::write(&destination, b"old-driver").unwrap();
    std::fs::write(&temporary, b"new-driver").unwrap();

    let mut observed_at_rename_time = Vec::new();
    replace_installed_file(&temporary, &destination, |from, to| {
        observed_at_rename_time = std::fs::read(to).unwrap_or_default();
        std::fs::rename(from, to)
    })
    .expect("rename over an existing destination must succeed on this platform");

    assert_eq!(
        observed_at_rename_time, b"old-driver",
        "the destination must survive intact until the rename replaces it (soldr#3538)"
    );
    assert_eq!(std::fs::read(&destination).unwrap(), b"new-driver");
    assert!(!temporary.exists());
}

/// Windows-style fallback: the destination is removed only after a rename
/// has actually failed while it is still in the way.
#[test]
fn replace_installed_file_falls_back_to_remove_then_rename_when_rename_refuses() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let destination = temp.path().join("dylint-driver");
    let temporary = temp.path().join(".dylint-driver.part-test");
    std::fs::write(&destination, b"old-driver").unwrap();
    std::fs::write(&temporary, b"new-driver").unwrap();

    let mut attempts = 0;
    replace_installed_file(&temporary, &destination, |from, to| {
        attempts += 1;
        if attempts == 1 {
            assert!(
                to.exists(),
                "the fallback may only fire while a destination is still in the way"
            );
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "simulated Windows destination-exists failure",
            ));
        }
        std::fs::rename(from, to)
    })
    .expect("fallback must complete the install");

    assert_eq!(attempts, 2);
    assert_eq!(std::fs::read(&destination).unwrap(), b"new-driver");
    assert!(!temporary.exists());
}

// ---------------------------------------------------------------------
// Unpublished driver pin: error under clud, warning elsewhere.
// ---------------------------------------------------------------------

#[test]
fn published_driver_nightly_passes_the_pin_check_everywhere() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _clud = crate::EnvVarGuard::set(crate::core::EnvKey::CludSessionId, "test-session");
    let plan = DylintToolchainPlan::identity(
        format!(
            "{}-x86_64-unknown-linux-gnu",
            crate::fetch::known_tools::DYLINT_DRIVER_NIGHTLY
        ),
        "1.99.0-nightly".to_string(),
        "0123456789abcdef".to_string(),
    );
    unpublished_driver_pin_check(&plan, "6.6.0").expect("published nightly passes");
}

#[test]
fn unpublished_driver_pin_is_an_error_under_clud() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _clud = crate::EnvVarGuard::set(crate::core::EnvKey::CludSessionId, "test-session");
    let error = unpublished_driver_pin_check(&sample_plan(), "6.6.0")
        .expect_err("an unpublished pin must fail under clud")
        .to_string();
    assert!(
        error.starts_with("ERROR: refusing to build the Dylint driver from source under clud")
            && error.contains("no pre-deployed driver for nightly-2026-05-28"),
        "{error}"
    );
    assert!(
        error.contains(&format!(
            "channel = \"{}\"",
            crate::fetch::known_tools::DYLINT_DRIVER_NIGHTLY
        )),
        "{error}"
    );
    assert!(error.contains("`=6.6.0`"), "{error}");
}

#[test]
fn unpublished_driver_pin_only_warns_outside_clud() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _clud = crate::EnvVarGuard::remove(crate::core::EnvKey::CludSessionId);
    unpublished_driver_pin_check(&sample_plan(), "6.6.0").expect("warning, not error");
}

// ---------------------------------------------------------------------
// POL-TOOLCHAIN-STRICT-Q1-2027 (expires 2027-03-31, soldr#5469):
// StrictBlessed refuses unsupported/legacy Dylint bundles before cold
// source builds; *.toml `conformance = "allow-unblessed"` opts out.
// ---------------------------------------------------------------------

#[test]
fn strict_blessed_driver_conformance_rejects_legacy_6_2_and_allows_active_6_6() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let workspace = temp.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("Cargo.toml"), "[workspace]\nmembers = []\n").unwrap();
    let paths = SoldrPaths::with_root(temp.path().join("soldr"));

    // Active blessed 6.6.0-nightly-2026-11-13 passes with zero warnings.
    let active_plan = DylintToolchainPlan::identity(
        "nightly-2026-11-13-x86_64-unknown-linux-gnu".to_string(),
        "1.102.0-nightly".to_string(),
        "0123456789abcdef0123456789abcdef01234567".to_string(),
    );
    assert!(
        !check_blessed_driver_conformance(
            &active_plan,
            DylintDriverVersion::new(6, 6, 0),
            &workspace,
            &paths,
        )
        .expect("blessed active bundle must succeed"),
        "blessed active bundle must emit zero warnings"
    );

    // Legacy 6.2.0-nightly-2026-08-15 fails immediately with UnblessedToolchain.
    let legacy_plan = DylintToolchainPlan::identity(
        "nightly-2026-08-15-x86_64-unknown-linux-gnu".to_string(),
        "1.99.0-nightly".to_string(),
        "0123456789abcdef0123456789abcdef01234567".to_string(),
    );
    let err = check_blessed_driver_conformance(
        &legacy_plan,
        DylintDriverVersion::new(6, 2, 0),
        &workspace,
        &paths,
    )
    .expect_err("legacy 6.2.0 must fail under default StrictBlessed");
    assert!(matches!(
        err,
        SoldrError::UnblessedToolchain {
            component: crate::core::UnblessedComponent::DylintBundle,
            ..
        }
    ));
    let msg = err.to_string();
    assert!(msg.contains("POL-TOOLCHAIN-STRICT-Q1-2027"), "{msg}");
    assert!(msg.contains("6.6.0-nightly-2026-11-13"), "{msg}");

    // Explicit Cargo.toml opt-out permits legacy 6.2.0 and reports warning emitted.
    std::fs::write(
        workspace.join("Cargo.toml"),
        "[workspace]\nmembers = []\n\n[workspace.metadata.soldr.toolchain]\nconformance = \"allow-unblessed\"\n",
    )
    .unwrap();
    assert!(
        check_blessed_driver_conformance(
            &legacy_plan,
            DylintDriverVersion::new(6, 2, 0),
            &workspace,
            &paths,
        )
        .expect("AllowUnblessed must permit legacy 6.2.0"),
        "AllowUnblessed must emit warning for legacy 6.2.0"
    );
}

#[test]
fn ensure_prebuilt_driver_refuses_legacy_6_2_before_network_or_source_build() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let workspace = temp.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("Cargo.toml"), "[workspace]\nmembers = []\n").unwrap();
    let paths = SoldrPaths::with_root(temp.path().join("soldr"));

    let legacy_plan = DylintToolchainPlan::identity(
        "nightly-2026-08-15-x86_64-unknown-linux-gnu".to_string(),
        "1.99.0-nightly".to_string(),
        "0123456789abcdef0123456789abcdef01234567".to_string(),
    );
    let rt = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let err = rt
        .block_on(ensure_prebuilt_driver_in(&legacy_plan, &workspace, &paths))
        .expect_err("ensure_prebuilt_driver_in must fail closed for unblessed 6.2.0");
    assert!(matches!(
        err,
        SoldrError::UnblessedToolchain {
            component: crate::core::UnblessedComponent::DylintBundle,
            ..
        }
    ));
}

/// ADV5-08 RED -> GREEN: `.probe-v1.json` must hash the real `dylint-driver-real`
/// binary (not only the Unix `#!/bin/sh` wrapper) and reject a wrapper whose
/// real binary is missing or mutated.
#[test]
fn adv5_08_probe_cache_hashes_real_driver_binary_and_detects_mutation() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let driver_dir = temp.path().join("driver");
    std::fs::create_dir_all(&driver_dir).unwrap();
    let wrapper = driver_dir.join("dylint-driver");
    let real_bin = driver_dir.join("dylint-driver-real");
    std::fs::write(&wrapper, "#!/bin/sh\nexec \"$0-real\" \"$@\"\n").unwrap();
    std::fs::write(&real_bin, b"real-driver-binary-v1").unwrap();

    let plan = DylintToolchainPlan::identity(
        "nightly-2026-11-13-x86_64-unknown-linux-gnu".into(),
        "1.97.0-nightly".into(),
        "deadbeef1234567890".into(),
    );
    let version = DylintDriverVersion::new(6, 6, 0);

    write_cached_driver_probe(&driver_dir, &wrapper, &plan, version);
    assert!(
        cached_driver_probe_matches(&driver_dir, &wrapper, &plan, version),
        "probe cache must match immediately after writing"
    );

    // Mutate `dylint-driver-real` with same length (and even preserved mtime)
    // while leaving shell wrapper `dylint-driver` untouched.
    let orig_mtime = std::fs::metadata(&real_bin).unwrap().modified().unwrap();
    std::fs::write(&real_bin, b"real-driver-binary-v2").unwrap();
    let _ = kernal_api::fs::set_file_mtime(
        &real_bin,
        kernal_api::fs::FileTime::from_system_time(orig_mtime),
    );
    assert!(
        !cached_driver_probe_matches(&driver_dir, &wrapper, &plan, version),
        "ADV5-08: mutating dylint-driver-real must invalidate cached probe even when wrapper is untouched"
    );

    // Removing `dylint-driver-real` behind a shell wrapper must also fail closed.
    std::fs::remove_file(&real_bin).unwrap();
    assert!(
        !cached_driver_probe_matches(&driver_dir, &wrapper, &plan, version),
        "ADV5-08: shell wrapper without dylint-driver-real must never match cached probe"
    );
}
