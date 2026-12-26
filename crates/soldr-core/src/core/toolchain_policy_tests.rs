use super::*;
use crate::core::toolchain_channels::{
    embedded_toolchain_channels_manifest, embedded_toolchain_channels_sha256,
};
use kernal_api::fs::TemporaryDirectory;

#[test]
fn parses_workspace_metadata_floating_by_default() {
    let dir = TemporaryDirectory::new().unwrap();
    std::fs::write(
        dir.path().join("Cargo.toml"),
        "[workspace]\nmembers = []\n\n[workspace.metadata.soldr.toolchain]\n",
    )
    .unwrap();

    let policy = read_toolchain_policy(dir.path())
        .unwrap()
        .expect("policy must parse");
    assert_eq!(policy.source, PolicySource::WorkspaceMetadata);
    assert_eq!(
        policy.channel,
        ToolchainChannelMode::Floating(FloatingChannelTrack::Floating)
    );
    assert_eq!(policy.stable, AxisOverride::Inherit);
    assert_eq!(policy.nightly, AxisOverride::Inherit);
    assert_eq!(policy.dylint, DylintChannelPolicy::Floating);
    assert!(policy.dylint_bundles.is_none());
}

#[test]
fn parses_package_metadata_and_explicit_axis_overrides() {
    let dir = TemporaryDirectory::new().unwrap();
    std::fs::write(
        dir.path().join("Cargo.toml"),
        r#"
[package]
name = "demo"
version = "0.1.0"
edition = "2021"

[package.metadata.soldr.toolchain]
channel = "canary"
stable = "1.101.0"
nightly = "nightly-2026-08-15"
dylint = "6.2.0-nightly-2026-08-15"
dylint_bundles = ["6.6.0-nightly-2026-11-13", "6.2.0-nightly-2026-08-15"]
"#,
    )
    .unwrap();

    let policy = read_toolchain_policy(dir.path())
        .unwrap()
        .expect("package policy");
    assert_eq!(policy.source, PolicySource::PackageMetadata);
    assert_eq!(
        policy.channel,
        ToolchainChannelMode::Floating(FloatingChannelTrack::Canary)
    );
    assert_eq!(
        policy.stable,
        AxisOverride::Pin(ToolchainChannel::parse("1.101.0").unwrap())
    );
    assert_eq!(
        policy.nightly,
        AxisOverride::Pin(ToolchainChannel::parse("nightly-2026-08-15").unwrap())
    );
    assert_eq!(
        policy.dylint,
        DylintChannelPolicy::PinnedBundle(
            DylintBundleName::parse("6.2.0-nightly-2026-08-15").unwrap()
        )
    );
    assert_eq!(policy.dylint_bundles.as_ref().map(Vec::len), Some(2));
}

#[test]
fn pin_field_opts_into_exact_pin_and_rejects_conflicting_channel() {
    let dir = TemporaryDirectory::new().unwrap();
    std::fs::write(
        dir.path().join("Cargo.toml"),
        "[workspace]\nmembers = []\n\n[workspace.metadata.soldr.toolchain]\npin = \"1.100.1\"\n",
    )
    .unwrap();
    let policy = read_toolchain_policy(dir.path()).unwrap().unwrap();
    assert_eq!(
        policy.channel,
        ToolchainChannelMode::Pinned(ToolchainChannel::parse("1.100.1").unwrap())
    );

    std::fs::write(
        dir.path().join("Cargo.toml"),
        "[workspace]\nmembers = []\n\n[workspace.metadata.soldr.toolchain]\nchannel = \"1.101.0\"\npin = \"1.100.1\"\n",
    )
    .unwrap();
    assert!(read_toolchain_policy(dir.path()).is_err());
}

#[test]
fn ancestor_lookup_prefers_workspace_metadata_from_nested_crate() {
    let dir = TemporaryDirectory::new().unwrap();
    std::fs::write(
        dir.path().join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/a\"]\n\n[workspace.metadata.soldr.toolchain]\nchannel = \"canary\"\n",
    )
    .unwrap();
    let member = dir.path().join("crates/a");
    std::fs::create_dir_all(&member).unwrap();
    std::fs::write(
        member.join("Cargo.toml"),
        "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();

    let policy = read_toolchain_policy_from_ancestors(&member)
        .unwrap()
        .expect("workspace policy found from member");
    assert_eq!(policy.source, PolicySource::WorkspaceMetadata);
    assert_eq!(
        policy.channel,
        ToolchainChannelMode::Floating(FloatingChannelTrack::Canary)
    );
}

#[test]
fn precedence_cli_beats_rustup_beats_soldr_env_beats_policy_beats_floor() {
    let manifest = embedded_toolchain_channels_manifest();
    let sha = embedded_toolchain_channels_sha256();
    let policy = ToolchainPolicy {
        channel: ToolchainChannelMode::Floating(FloatingChannelTrack::Floating),
        stable: AxisOverride::Inherit,
        nightly: AxisOverride::Inherit,
        dylint: DylintChannelPolicy::Floating,
        dylint_bundles: None,
        source: PolicySource::WorkspaceMetadata,
        manifest_path: PathBuf::from("Cargo.toml"),
    };

    // Tier 5: rust-toolchain.toml floor alone (no policy) preserves backwards compatibility.
    let floor_only = resolve_toolchain(
        &ToolchainResolutionInputs {
            rust_toolchain_floor: Some("1.98.1".into()),
            ..Default::default()
        },
        &manifest,
        &sha,
        ManifestSource::EmbeddedDefault,
    )
    .unwrap();
    assert_eq!(floor_only.resolved_rust_channel, "1.98.1");
    assert_eq!(floor_only.channel_mode, EffectiveChannelMode::Pinned);
    assert_eq!(
        floor_only.resolution_source,
        ResolutionSource::RustToolchainFloor
    );

    // Tier 4: floating policy upgrades 1.98.1 floor to floating 1.100.1.
    let floating = resolve_toolchain(
        &ToolchainResolutionInputs {
            policy: Some(policy.clone()),
            rust_toolchain_floor: Some("1.98.1".into()),
            ..Default::default()
        },
        &manifest,
        &sha,
        ManifestSource::Fetched,
    )
    .unwrap();
    assert_eq!(floating.resolved_rust_channel, "1.100.1");
    assert_eq!(floating.channel_mode, EffectiveChannelMode::Floating);
    assert_eq!(
        floating.resolution_source,
        ResolutionSource::ManifestFetched
    );
    assert_eq!(floating.nightly, "nightly-2026-11-13");
    assert_eq!(floating.dylint_version, "6.6.0");

    // Tier 3: SOLDR_TOOLCHAIN_CHANNEL=canary beats policy floating.
    let env_canary = resolve_toolchain(
        &ToolchainResolutionInputs {
            soldr_toolchain_channel: Some("canary".into()),
            policy: Some(policy.clone()),
            rust_toolchain_floor: Some("1.98.1".into()),
            ..Default::default()
        },
        &manifest,
        &sha,
        ManifestSource::Cached,
    )
    .unwrap();
    assert_eq!(env_canary.resolved_rust_channel, "1.101.0");
    assert_eq!(env_canary.channel_mode, EffectiveChannelMode::Floating);
    assert_eq!(
        env_canary.resolution_source,
        ResolutionSource::ManifestCached
    );

    // Tier 2: RUSTUP_TOOLCHAIN beats SOLDR_TOOLCHAIN_CHANNEL.
    let rustup_pin = resolve_toolchain(
        &ToolchainResolutionInputs {
            rustup_toolchain: Some("1.99.0".into()),
            soldr_toolchain_channel: Some("canary".into()),
            policy: Some(policy.clone()),
            rust_toolchain_floor: Some("1.98.1".into()),
            ..Default::default()
        },
        &manifest,
        &sha,
        ManifestSource::Cached,
    )
    .unwrap();
    assert_eq!(rustup_pin.resolved_rust_channel, "1.99.0");
    assert_eq!(rustup_pin.channel_mode, EffectiveChannelMode::Pinned);
    assert_eq!(rustup_pin.resolution_source, ResolutionSource::Pinned);

    // Tier 1: CLI --channel beats RUSTUP_TOOLCHAIN.
    let cli_override = resolve_toolchain(
        &ToolchainResolutionInputs {
            cli_channel: Some("canary".into()),
            rustup_toolchain: Some("1.99.0".into()),
            soldr_toolchain_channel: Some("1.98.1".into()),
            policy: Some(policy),
            rust_toolchain_floor: Some("1.98.1".into()),
            ..Default::default()
        },
        &manifest,
        &sha,
        ManifestSource::EmbeddedDefault,
    )
    .unwrap();
    assert_eq!(cli_override.resolved_rust_channel, "1.101.0");
    assert_eq!(cli_override.channel_mode, EffectiveChannelMode::Floating);
    assert_eq!(
        cli_override.resolution_source,
        ResolutionSource::EmbeddedDefault
    );
}

#[test]
fn offline_floating_respects_max_semver_floor_and_never_downgrades() {
    let manifest = embedded_toolchain_channels_manifest();
    let sha = embedded_toolchain_channels_sha256();
    let policy = ToolchainPolicy {
        channel: ToolchainChannelMode::Floating(FloatingChannelTrack::Floating),
        stable: AxisOverride::Inherit,
        nightly: AxisOverride::Inherit,
        dylint: DylintChannelPolicy::Floating,
        dylint_bundles: None,
        source: PolicySource::WorkspaceMetadata,
        manifest_path: PathBuf::from("Cargo.toml"),
    };

    // Repo floor is 1.101.0, while embedded floating is 1.100.1 -> must not downgrade!
    let resolved = resolve_toolchain(
        &ToolchainResolutionInputs {
            policy: Some(policy),
            rust_toolchain_floor: Some("1.101.0".into()),
            ..Default::default()
        },
        &manifest,
        &sha,
        ManifestSource::EmbeddedDefault,
    )
    .unwrap();
    assert_eq!(resolved.resolved_rust_channel, "1.101.0");
    assert_eq!(
        resolved.resolution_source,
        ResolutionSource::RustToolchainFloor
    );
}

#[test]
fn local_dylint_library_pin_resolves_matching_bundle_and_emits_advisory() {
    let manifest = embedded_toolchain_channels_manifest();
    let sha = embedded_toolchain_channels_sha256();
    let policy = ToolchainPolicy {
        channel: ToolchainChannelMode::Floating(FloatingChannelTrack::Floating),
        stable: AxisOverride::Inherit,
        nightly: AxisOverride::Inherit,
        dylint: DylintChannelPolicy::Floating,
        dylint_bundles: None,
        source: PolicySource::WorkspaceMetadata,
        manifest_path: PathBuf::from("Cargo.toml"),
    };

    let resolved = resolve_toolchain(
        &ToolchainResolutionInputs {
            policy: Some(policy),
            library_dylint_nightly: Some("nightly-2026-08-15".into()),
            ..Default::default()
        },
        &manifest,
        &sha,
        ManifestSource::EmbeddedDefault,
    )
    .unwrap();
    assert_eq!(resolved.nightly, "nightly-2026-08-15");
    assert_eq!(resolved.dylint_version, "6.2.0");
    assert_eq!(
        resolved
            .resolved_dylint_bundle
            .as_ref()
            .map(DylintBundleName::as_str),
        Some("6.2.0-nightly-2026-08-15")
    );
    let advisory = resolved
        .dylint_advisory
        .expect("must emit upgrade advisory");
    assert!(advisory.contains("6.6.0-nightly-2026-11-13"), "{advisory}");
    assert!(advisory.contains("soldr toolchain sync"), "{advisory}");
}
