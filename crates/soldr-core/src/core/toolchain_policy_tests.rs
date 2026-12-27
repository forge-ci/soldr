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
    assert_eq!(policy.conformance, ToolchainConformanceMode::StrictBlessed);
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

fn sample_floating_policy(conformance: ToolchainConformanceMode) -> ToolchainPolicy {
    ToolchainPolicy {
        channel: ToolchainChannelMode::Floating(FloatingChannelTrack::Floating),
        conformance,
        stable: AxisOverride::Inherit,
        nightly: AxisOverride::Inherit,
        dylint: DylintChannelPolicy::Floating,
        dylint_bundles: None,
        source: PolicySource::WorkspaceMetadata,
        manifest_path: PathBuf::from("Cargo.toml"),
    }
}

#[test]
fn precedence_cli_beats_rustup_beats_soldr_env_beats_policy_beats_floor() {
    let manifest = embedded_toolchain_channels_manifest();
    let sha = embedded_toolchain_channels_sha256();
    // Synthetic pins (`1.98.1`, `1.99.0`) exercise precedence ordering under explicit
    // `AllowUnblessed`; strict-blessed rejection is verified separately below (soldr#5469).
    let policy = sample_floating_policy(ToolchainConformanceMode::AllowUnblessed);

    // Tier 5: rust-toolchain.toml floor alone (no policy) preserves backwards compatibility.
    let floor_only = resolve_toolchain(
        &ToolchainResolutionInputs {
            rust_toolchain_floor: Some("1.100.1".into()),
            ..Default::default()
        },
        &manifest,
        &sha,
        ManifestSource::EmbeddedDefault,
    )
    .unwrap();
    assert_eq!(floor_only.resolved_rust_channel, "1.100.1");
    assert_eq!(floor_only.channel_mode, EffectiveChannelMode::Pinned);
    assert_eq!(
        floor_only.resolution_source,
        ResolutionSource::RustToolchainFloor
    );
    assert_eq!(
        floor_only.conformance_mode,
        ToolchainConformanceMode::StrictBlessed
    );
    assert!(floor_only.unblessed_warning.is_none());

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
    assert!(floating.unblessed_warning.is_none());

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
    assert_eq!(
        env_canary.resolution_source,
        ResolutionSource::ManifestCached
    );

    // Tier 2: RUSTUP_TOOLCHAIN beats SOLDR_TOOLCHAIN_CHANNEL (warns under AllowUnblessed).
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
    assert!(rustup_pin.unblessed_warning.is_some());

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
        conformance: ToolchainConformanceMode::StrictBlessed,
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
    assert!(resolved.unblessed_warning.is_none());
}

#[test]
fn local_dylint_library_pin_resolves_matching_bundle_and_emits_advisory() {
    let manifest = embedded_toolchain_channels_manifest();
    let sha = embedded_toolchain_channels_sha256();
    let policy = ToolchainPolicy {
        channel: ToolchainChannelMode::Floating(FloatingChannelTrack::Floating),
        conformance: ToolchainConformanceMode::AllowUnblessed,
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
    assert!(
        resolved.unblessed_warning.is_some(),
        "legacy 6.2.0 bundle must emit unblessed diagnostic under AllowUnblessed"
    );
}

#[test]
fn conformance_parses_from_cargo_toml_and_soldr_toml_and_rejects_invalid() {
    let dir = TemporaryDirectory::new().unwrap();
    std::fs::write(
        dir.path().join("Cargo.toml"),
        "[workspace]\nmembers = []\n\n[workspace.metadata.soldr.toolchain]\nconformance = \"allow-unblessed\"\n",
    )
    .unwrap();
    let policy = read_toolchain_policy(dir.path()).unwrap().unwrap();
    assert_eq!(policy.conformance, ToolchainConformanceMode::AllowUnblessed);
    assert_eq!(policy.source, PolicySource::WorkspaceMetadata);

    let soldr_only = TemporaryDirectory::new().unwrap();
    std::fs::write(
        soldr_only.path().join("soldr.toml"),
        "[toolchain]\nchannel = \"1.102.0\"\nconformance = \"allow-unblessed\"\n",
    )
    .unwrap();
    let policy = read_toolchain_policy(soldr_only.path()).unwrap().unwrap();
    assert_eq!(policy.conformance, ToolchainConformanceMode::AllowUnblessed);
    assert_eq!(policy.source, PolicySource::SoldrToml);

    let invalid = TemporaryDirectory::new().unwrap();
    std::fs::write(
        invalid.path().join("Cargo.toml"),
        "[workspace]\nmembers = []\n\n[workspace.metadata.soldr.toolchain]\nconformance = \"yolo\"\n",
    )
    .unwrap();
    let err = read_toolchain_policy(invalid.path()).unwrap_err();
    assert!(matches!(err, SoldrError::InvalidConfiguration { .. }));
}

#[test]
fn strict_blessed_rejects_unblessed_rust_compiler_and_stdlib() {
    let manifest = embedded_toolchain_channels_manifest();
    let sha = embedded_toolchain_channels_sha256();

    // 1. Unblessed Rust compiler (`1.102.0`) fails under default StrictBlessed.
    let err = resolve_toolchain(
        &ToolchainResolutionInputs {
            cli_channel: Some("1.102.0".into()),
            ..Default::default()
        },
        &manifest,
        &sha,
        ManifestSource::EmbeddedDefault,
    )
    .expect_err("1.102.0 must fail under default StrictBlessed");
    let SoldrError::UnblessedToolchain {
        component,
        requested,
        blessed_alternatives,
    } = &err
    else {
        panic!("expected UnblessedToolchain, got {err:?}");
    };
    assert_eq!(*component, UnblessedComponent::RustToolchain);
    assert_eq!(requested, "1.102.0");
    assert!(
        blessed_alternatives.iter().any(|s| s.contains("1.100.1")),
        "{blessed_alternatives:?}"
    );
    assert!(
        blessed_alternatives.iter().any(|s| s.contains("1.101.0")),
        "{blessed_alternatives:?}"
    );
    let msg = err.to_string();
    assert!(msg.contains(BLESSED_TOOLCHAIN_POLICY_ID), "{msg}");
    assert!(msg.contains(BLESSED_TOOLCHAIN_POLICY_EXPIRES), "{msg}");
    assert!(msg.contains("conformance = \"allow-unblessed\""), "{msg}");

    // 2. Unblessed cross-target stdlib (`wasm32-unknown-unknown`) fails under StrictBlessed.
    let wasm = TargetSpec::parse("wasm32-unknown-unknown").unwrap();
    let err = resolve_toolchain(
        &ToolchainResolutionInputs {
            cli_channel: Some("floating".into()),
            requested_targets: vec![wasm.clone()],
            ..Default::default()
        },
        &manifest,
        &sha,
        ManifestSource::EmbeddedDefault,
    )
    .expect_err("non-canonical wasm32 target stdlib must fail under StrictBlessed");
    assert!(matches!(
        err,
        SoldrError::UnblessedToolchain {
            component: UnblessedComponent::RustStdlib { ref target },
            ..
        } if target == &wasm
    ));
}

#[test]
fn strict_blessed_rejects_legacy_dylint_and_missing_host_driver_asset() {
    let manifest = embedded_toolchain_channels_manifest();
    let sha = embedded_toolchain_channels_sha256();

    // Legacy/unsupported Dylint 6.2.0 fails under StrictBlessed.
    let err = resolve_toolchain(
        &ToolchainResolutionInputs {
            library_dylint_nightly: Some("nightly-2026-08-15".into()),
            ..Default::default()
        },
        &manifest,
        &sha,
        ManifestSource::EmbeddedDefault,
    )
    .expect_err("legacy dylint 6.2.0 must fail under StrictBlessed");
    assert!(matches!(
        err,
        SoldrError::UnblessedToolchain {
            component: UnblessedComponent::DylintBundle,
            ..
        }
    ));

    // Active Dylint bundle missing the current host in `driver_assets` fails under StrictBlessed.
    let host_restricted = r#"{
      "schema_version": 1,
      "default_channel": "floating",
      "channels": {
        "floating": {
          "rust": { "channel": "1.100.1", "msrv_train": "1.100" },
          "dylint_bundle": "6.6.0-nightly-2026-11-13"
        }
      },
      "dylint_bundles": {
        "6.6.0-nightly-2026-11-13": {
          "cargo_dylint_version": "6.6.0",
          "dylint_link_version": "6.6.0",
          "dylint_linting_version": "6.6.0",
          "dylint_testing_version": "6.6.0",
          "nightly": "nightly-2026-11-13",
          "rustc_release": "1.102.0-nightly",
          "status": "active",
          "driver_assets": {
            "x86_64-unknown-linux-gnu": "dylint-driver-6.6.0-nightly-2026-11-13-x86_64-unknown-linux-gnu.tar.gz"
          }
        }
      }
    }"#;
    let restricted_manifest =
        crate::core::ToolchainChannelsManifest::parse_and_validate(host_restricted.as_bytes())
            .unwrap();
    resolve_toolchain(
        &ToolchainResolutionInputs {
            host_triple: Some(crate::core::TargetTriple::X86_64_UNKNOWN_LINUX_GNU),
            ..Default::default()
        },
        &restricted_manifest,
        &sha,
        ManifestSource::Fetched,
    )
    .expect("host present in driver_assets must succeed");
    let err = resolve_toolchain(
        &ToolchainResolutionInputs {
            host_triple: Some(crate::core::TargetTriple::AARCH64_PC_WINDOWS_MSVC),
            ..Default::default()
        },
        &restricted_manifest,
        &sha,
        ManifestSource::Fetched,
    )
    .expect_err("host absent from driver_assets must fail under StrictBlessed");
    assert!(matches!(
        err,
        SoldrError::UnblessedToolchain {
            component: UnblessedComponent::DylintBundle,
            ..
        }
    ));
}

#[test]
fn allow_unblessed_formats_bold_yellow_ansi_and_plain_warning_banners() {
    let manifest = embedded_toolchain_channels_manifest();
    let sha = embedded_toolchain_channels_sha256();
    let policy = ToolchainPolicy {
        channel: ToolchainChannelMode::Pinned(ToolchainChannel::parse("1.102.0").unwrap()),
        conformance: ToolchainConformanceMode::AllowUnblessed,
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
            ..Default::default()
        },
        &manifest,
        &sha,
        ManifestSource::EmbeddedDefault,
    )
    .expect("AllowUnblessed must permit 1.102.0");
    assert_eq!(
        resolved.conformance_mode,
        ToolchainConformanceMode::AllowUnblessed
    );
    let diag = resolved
        .unblessed_warning
        .expect("AllowUnblessed must populate unblessed_warning");
    assert_eq!(diag.component, UnblessedComponent::RustToolchain);
    assert_eq!(diag.requested, "1.102.0");
    assert_eq!(diag.policy_id, BLESSED_TOOLCHAIN_POLICY_ID);
    assert_eq!(diag.policy_expires, BLESSED_TOOLCHAIN_POLICY_EXPIRES);

    let ansi = format_unblessed_warning(&diag, true);
    assert!(
        ansi.starts_with("\x1b[1;33m[SOLDR WARNING: DEGENERATE UNBLESSED TOOLCHAIN]"),
        "{ansi:?}"
    );
    assert!(ansi.ends_with("\x1b[0m"), "{ansi:?}");
    assert!(ansi.contains("1.102.0"), "{ansi}");
    assert!(
        ansi.contains("POL-TOOLCHAIN-STRICT-Q1-2027 (expires 2027-03-31)"),
        "{ansi}"
    );

    let plain = format_unblessed_warning(&diag, false);
    assert!(
        plain.starts_with("[SOLDR WARNING: DEGENERATE UNBLESSED TOOLCHAIN]"),
        "{plain:?}"
    );
    assert!(
        !plain.contains("\x1b["),
        "non-TTY warning must omit ANSI: {plain:?}"
    );
    assert!(plain.contains("floating (1.100.1)"), "{plain}");
}
