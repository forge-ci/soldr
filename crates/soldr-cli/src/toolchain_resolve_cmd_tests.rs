use super::*;
use crate::core::{
    embedded_toolchain_channels_manifest, embedded_toolchain_channels_sha256, resolve_toolchain,
    EffectiveChannelMode, ManifestSource, PolicySource, ResolutionSource, ToolchainChannel,
    ToolchainChannelMode, ToolchainConformanceMode, ToolchainPolicy, ToolchainResolutionInputs,
    BLESSED_TOOLCHAIN_POLICY_EXPIRES, BLESSED_TOOLCHAIN_POLICY_ID,
};
use std::path::PathBuf;

#[test]
fn json_and_human_output_include_required_fields() {
    let manifest = embedded_toolchain_channels_manifest();
    let sha = embedded_toolchain_channels_sha256();
    let policy = ToolchainPolicy {
        channel: ToolchainChannelMode::default(),
        conformance: ToolchainConformanceMode::StrictBlessed,
        stable: crate::core::AxisOverride::Inherit,
        nightly: crate::core::AxisOverride::Inherit,
        dylint: crate::core::DylintChannelPolicy::Floating,
        dylint_bundles: None,
        source: PolicySource::WorkspaceMetadata,
        manifest_path: PathBuf::from("Cargo.toml"),
    };
    let resolved = resolve_toolchain(
        &ToolchainResolutionInputs {
            policy: Some(policy),
            rust_toolchain_floor: Some("1.100.1".into()),
            ..Default::default()
        },
        &manifest,
        &sha,
        ManifestSource::EmbeddedDefault,
    )
    .unwrap();

    let mut json_buf = Vec::new();
    render_resolve_output(&resolved, true, &mut json_buf).unwrap();
    let doc: serde_json::Value = serde_json::from_slice(&json_buf).unwrap();
    assert_eq!(doc["schema_version"], 1);
    assert_eq!(doc["channel_mode"], EffectiveChannelMode::Floating.as_str());
    assert_eq!(
        doc["conformance_mode"],
        ToolchainConformanceMode::StrictBlessed.as_str()
    );
    assert!(doc["unblessed_warning"].is_null());
    assert_eq!(doc["stable"], "1.100.1");
    assert_eq!(doc["resolved_rust_channel"], "1.100.1");
    assert_eq!(doc["nightly"], "nightly-2026-11-13");
    assert_eq!(doc["dylint_version"], "6.6.0");
    assert_eq!(doc["resolved_dylint_bundle"], "6.6.0-nightly-2026-11-13");
    assert_eq!(
        doc["resolution_source"],
        ResolutionSource::EmbeddedDefault.as_str()
    );
    assert!(doc["dylint_bundles"].as_array().unwrap().len() >= 2);
    assert_eq!(doc["channel_manifest_sha256"], sha);

    let mut human_buf = Vec::new();
    render_resolve_output(&resolved, false, &mut human_buf).unwrap();
    let human = String::from_utf8(human_buf).unwrap();
    assert!(human.contains("channel_mode: floating"), "{human}");
    assert!(
        human.contains("conformance_mode: strict-blessed"),
        "{human}"
    );
    assert!(human.contains("stable: 1.100.1"), "{human}");
    assert!(human.contains("nightly: nightly-2026-11-13"), "{human}");
    assert!(human.contains("dylint_version: 6.6.0"), "{human}");
    assert!(
        human.contains("resolution_source: embedded-default"),
        "{human}"
    );
    assert!(!human.contains("unblessed_warning:"), "{human}");
}

#[test]
fn json_and_human_output_surface_allow_unblessed_diagnostic() {
    let manifest = embedded_toolchain_channels_manifest();
    let sha = embedded_toolchain_channels_sha256();
    let policy = ToolchainPolicy {
        channel: ToolchainChannelMode::Pinned(ToolchainChannel::parse("1.102.0").unwrap()),
        conformance: ToolchainConformanceMode::AllowUnblessed,
        stable: crate::core::AxisOverride::Inherit,
        nightly: crate::core::AxisOverride::Inherit,
        dylint: crate::core::DylintChannelPolicy::Floating,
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
    .unwrap();

    let mut json_buf = Vec::new();
    render_resolve_output(&resolved, true, &mut json_buf).unwrap();
    let doc: serde_json::Value = serde_json::from_slice(&json_buf).unwrap();
    assert_eq!(doc["conformance_mode"], "allow-unblessed");
    assert_eq!(
        doc["unblessed_warning"]["policy_id"],
        BLESSED_TOOLCHAIN_POLICY_ID
    );
    assert_eq!(
        doc["unblessed_warning"]["policy_expires"],
        BLESSED_TOOLCHAIN_POLICY_EXPIRES
    );
    assert_eq!(doc["unblessed_warning"]["requested"], "1.102.0");

    let mut human_buf = Vec::new();
    render_resolve_output(&resolved, false, &mut human_buf).unwrap();
    let human = String::from_utf8(human_buf).unwrap();
    assert!(
        human.contains("conformance_mode: allow-unblessed"),
        "{human}"
    );
    assert!(
        human.contains("[SOLDR WARNING: DEGENERATE UNBLESSED TOOLCHAIN]"),
        "{human}"
    );
}
