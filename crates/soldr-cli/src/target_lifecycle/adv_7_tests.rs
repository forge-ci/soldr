use super::*;

#[test]
fn adv_7_08_apply_to_process_target_scoped_clears_shadowing_ambient_globals() {
    let _lock = crate::TEST_PROCESS_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let target_key = EnvFamily::CargoTargetRustflags.target("x86_64-unknown-linux-gnu");
    let _g_target = crate::EnvVarGuard::remove(&target_key);
    let _g_rustflags = crate::EnvVarGuard::set(EnvKey::Rustflags, "-D warnings");
    let _g_encoded =
        crate::EnvVarGuard::set(EnvKey::CargoEncodedRustflags, "--cfg\u{1f}tokio_unstable");

    let mut prep = BlessedPrep::default();
    prep.env.push((
        target_key.name().to_string(),
        "-C link-arg=--sysroot=/catalogue/sysroot".to_string(),
    ));

    apply_to_process_target_scoped_in(&prep, None).expect("apply target-scoped prep");
    assert!(
        EnvKey::Rustflags.get_os().is_none(),
        "ADV-7-08: ambient RUSTFLAGS must be cleared so Cargo honors CARGO_TARGET_*_RUSTFLAGS"
    );
    assert!(
        EnvKey::CargoEncodedRustflags.get_os().is_none(),
        "ADV-7-08: ambient CARGO_ENCODED_RUSTFLAGS must be cleared so Cargo honors CARGO_TARGET_*_RUSTFLAGS"
    );
    let target_val = target_key.var().expect("target rustflags set");
    assert!(
        target_val.contains("--sysroot=/catalogue/sysroot"),
        "{target_val}"
    );
    assert!(target_val.contains("--cfg tokio_unstable"), "{target_val}");
    assert!(target_val.contains("-D warnings"), "{target_val}");
}

#[test]
fn adv_7_07_space_bearing_rustflags_use_encoded_or_config_array_without_corruption() {
    let _lock = crate::TEST_PROCESS_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let target_key = EnvFamily::CargoTargetRustflags.target("x86_64-unknown-linux-gnu");
    let _g_target = crate::EnvVarGuard::remove(&target_key);
    let _g_rustflags = crate::EnvVarGuard::remove(EnvKey::Rustflags);
    let _g_encoded =
        crate::EnvVarGuard::set(EnvKey::CargoEncodedRustflags, "--cfg\u{1f}foo=\"a b\"");

    let mut prep = BlessedPrep::default();
    prep.env.push((
        target_key.name().to_string(),
        "-C link-arg=--sysroot=/tmp/my soldr/sysroot".to_string(),
    ));

    // Process-env-only path preserves spaces via CARGO_ENCODED_RUSTFLAGS.
    apply_to_process_in(&prep, None).expect("apply_to_process_in");
    let encoded = EnvKey::CargoEncodedRustflags
        .var()
        .expect("ADV-7-07: space-bearing flags must be carried in CARGO_ENCODED_RUSTFLAGS");
    let tokens: Vec<_> = encoded.split('\u{1f}').collect();
    assert!(
        tokens
            .windows(2)
            .any(|p| p == ["-C", "link-arg=--sysroot=/tmp/my soldr/sysroot"]),
        "space-bearing sysroot corrupted: {tokens:?}"
    );
    assert!(
        tokens.windows(2).any(|p| p == ["--cfg", "foo=\"a b\""]),
        "space-bearing --cfg corrupted: {tokens:?}"
    );
    assert!(
        target_key.get_os().is_none(),
        "lossy CARGO_TARGET_*_RUSTFLAGS must not be left set alongside space-bearing encoded flags"
    );

    // Cargo-args path emits target-scoped `--config target.<t>.rustflags=[...]` and clears globals.
    EnvKey::CargoEncodedRustflags.set_var("--cfg\u{1f}foo=\"a b\"");
    let cargo_args = apply_to_process_with_cargo_args(&prep, None).expect("apply with cargo args");
    assert!(EnvKey::CargoEncodedRustflags.get_os().is_none());
    assert!(EnvKey::Rustflags.get_os().is_none());
    assert!(
        cargo_args.iter().any(|arg| {
            arg.starts_with("target.x86_64-unknown-linux-gnu.rustflags=[")
                && arg.contains("link-arg=--sysroot=/tmp/my soldr/sysroot")
                && arg.contains("foo=\\\"a b\\\"")
        }),
        "expected lossless target.<t>.rustflags TOML array, got: {cargo_args:?}"
    );
}

#[test]
fn adv_7_09_target_triple_from_rustflags_key_preserves_underscore_arches() {
    assert_eq!(
        target_triple_from_rustflags_key("CARGO_TARGET_AARCH64_BE_UNKNOWN_LINUX_GNU_RUSTFLAGS")
            .as_deref(),
        Some("aarch64_be-unknown-linux-gnu")
    );
    assert_eq!(
        target_triple_from_rustflags_key("CARGO_TARGET_X86_64H_APPLE_DARWIN_RUSTFLAGS").as_deref(),
        Some("x86_64h-apple-darwin")
    );
    assert_eq!(
        target_triple_from_rustflags_key("CARGO_TARGET_ARM64_32_APPLE_WATCHOS_RUSTFLAGS")
            .as_deref(),
        Some("arm64_32-apple-watchos")
    );
    assert_eq!(
        target_triple_from_rustflags_key("CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS")
            .as_deref(),
        Some("x86_64-unknown-linux-gnu")
    );
}

#[test]
fn adv_7_12_resolve_cargo_build_target_reads_cargo_config_toml() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
    std::fs::create_dir_all(tmp.path().join(".cargo")).expect("mkdir .cargo");
    std::fs::write(
        tmp.path().join(".cargo/config.toml"),
        "[build]\ntarget = \"x86_64-unknown-linux-gnu\"\n",
    )
    .expect("write config");
    let resolved = resolve_cargo_build_target(None, None, Some(tmp.path()))
        .expect("must read [build].target from .cargo/config.toml");
    assert_eq!(resolved.target, "x86_64-unknown-linux-gnu");
    assert_eq!(resolved.source, CargoBuildTargetSource::CargoConfigToml);
}
