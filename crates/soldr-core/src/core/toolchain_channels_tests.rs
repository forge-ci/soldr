use super::*;

#[test]
fn embedded_manifest_is_valid_and_contains_floating_canary_and_multi_bundles() {
    let manifest = embedded_toolchain_channels_manifest();
    assert_eq!(manifest.schema_version, 1);
    assert_eq!(manifest.default_channel, "floating");

    let floating = manifest.channel("floating").expect("floating channel");
    assert_eq!(floating.rust.channel, "1.100.1");
    assert_eq!(floating.rust.msrv_train, "1.100");
    assert_eq!(floating.dylint_bundle.as_str(), "6.8.0-nightly-2026-11-13");

    let canary = manifest.channel("canary").expect("canary channel");
    assert_eq!(canary.rust.channel, "1.101.0");
    assert_eq!(canary.rust.msrv_train, "1.101");
    assert_eq!(canary.dylint_bundle.as_str(), "6.8.0-nightly-2026-11-13");

    // "latest" aliases default_channel when not explicitly defined.
    assert_eq!(manifest.channel("latest"), Some(floating));

    // Coexisting 6.8.0 and 6.2.0 bundles.
    let (name_66, spec_66) = manifest
        .bundle_for_nightly("nightly-2026-11-13-x86_64-unknown-linux-gnu")
        .expect("6.8.0 bundle");
    assert_eq!(name_66.as_str(), "6.8.0-nightly-2026-11-13");
    assert_eq!(spec_66.cargo_dylint_version, "6.8.0");

    let (name_62, spec_62) = manifest
        .bundle_for_nightly("nightly-2026-08-15")
        .expect("6.2.0 bundle");
    assert_eq!(name_62.as_str(), "6.2.0-nightly-2026-08-15");
    assert_eq!(spec_62.cargo_dylint_version, "6.2.0");
    assert_eq!(spec_62.status, DylintBundleStatus::Legacy);

    let sha = embedded_toolchain_channels_sha256();
    assert_eq!(sha.len(), 64);
    assert!(sha.bytes().all(|b| b.is_ascii_hexdigit()));
}

#[test]
fn rejects_unsupported_schema_version() {
    let raw = embedded_toolchain_channels_json()
        .replace("\"schema_version\": 1", "\"schema_version\": 2");
    let err = ToolchainChannelsManifest::parse_and_validate(raw.as_bytes()).unwrap_err();
    assert!(err.to_string().contains("schema_version"), "{err}");
}

#[test]
fn rejects_missing_dylint_bundle_reference() {
    let raw = r#"{
      "schema_version": 1,
      "channels": {
        "floating": {
          "rust": { "channel": "1.101.0", "msrv_train": "1.101" },
          "dylint_bundle": "9.9.9-nightly-2099-01-01"
        }
      },
      "dylint_bundles": {}
    }"#;
    let err = ToolchainChannelsManifest::parse_and_validate(raw.as_bytes()).unwrap_err();
    assert!(err.to_string().contains("unknown dylint_bundle"), "{err}");
}

#[test]
fn rejects_dylint_rustc_release_below_rust_msrv_train() {
    let raw = r#"{
      "schema_version": 1,
      "channels": {
        "floating": {
          "rust": { "channel": "1.101.0", "msrv_train": "1.101" },
          "dylint_bundle": "6.2.0-nightly-2026-08-15"
        }
      },
      "dylint_bundles": {
        "6.2.0-nightly-2026-08-15": {
          "cargo_dylint_version": "6.2.0",
          "dylint_link_version": "6.2.0",
          "dylint_linting_version": "6.2.0",
          "dylint_testing_version": "6.2.0",
          "nightly": "nightly-2026-08-15",
          "rustc_release": "1.99.0-nightly"
        }
      }
    }"#;
    let err = ToolchainChannelsManifest::parse_and_validate(raw.as_bytes()).unwrap_err();
    assert!(err.to_string().contains("below rust.msrv_train"), "{err}");
}

#[test]
fn parses_both_string_and_pinned_driver_asset_refs() {
    let raw = r#"{
      "schema_version": 1,
      "revision": "2026-12-26",
      "channels": {
        "floating": {
          "rust": {
            "channel": "1.101.0",
            "msrv_train": "1.101",
            "manifest_date": "2026-11-26",
            "manifest_sha256": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
          },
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
          "rustc_commit_hash": "0123456789abcdef0123456789abcdef01234567",
          "driver_assets": {
            "x86_64-unknown-linux-gnu": "dylint-driver-6.6.0-nightly-2026-11-13-x86_64-unknown-linux-gnu.tar.gz",
            "aarch64-apple-darwin": {
              "asset": "dylint-driver-6.6.0-nightly-2026-11-13-aarch64-apple-darwin.tar.gz",
              "sha256": "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789"
            }
          }
        }
      }
    }"#;
    let manifest = ToolchainChannelsManifest::parse_and_validate(raw.as_bytes()).unwrap();
    let bundle = manifest
        .bundle(&DylintBundleName::parse("6.6.0-nightly-2026-11-13").unwrap())
        .unwrap();
    assert!(matches!(
        bundle.driver_assets.get("x86_64-unknown-linux-gnu"),
        Some(DriverAssetRef::Filename(_))
    ));
    assert!(matches!(
        bundle.driver_assets.get("aarch64-apple-darwin"),
        Some(DriverAssetRef::Pinned {
            sha256: Some(_),
            ..
        })
    ));
}

#[test]
fn dylint_bundle_name_rejects_empty_and_path_chars() {
    assert!(DylintBundleName::parse("").is_err());
    assert!(DylintBundleName::parse("   ").is_err());
    assert!(DylintBundleName::parse("../evil").is_err());
    assert!(DylintBundleName::parse("6.6.0 nightly").is_err());
    assert_eq!(
        DylintBundleName::parse(" 6.6.0-nightly-2026-11-13 ")
            .unwrap()
            .as_str(),
        "6.6.0-nightly-2026-11-13"
    );
}

#[test]
fn max_semver_channel_never_downgrades_below_floor() {
    assert_eq!(max_semver_channel("1.100.1", "1.101.0"), "1.101.0");
    assert_eq!(max_semver_channel("1.102.0", "1.101.0"), "1.102.0");
    assert_eq!(max_semver_channel("1.101.0", "1.101.0"), "1.101.0");
    assert_eq!(max_semver_channel("1.99.9", "1.100.0"), "1.100.0");
    // Non-semver channels keep candidate untouched.
    assert_eq!(
        max_semver_channel("nightly-2026-11-13", "1.101.0"),
        "nightly-2026-11-13"
    );
}

/// A newer Dylint for a nightly in use is published below `active` first, so
/// a soldr that pins the older release is not moved to a driver it does not
/// expect.
#[test]
fn a_lower_ranked_bundle_never_displaces_the_active_one_of_its_nightly() {
    let nightly = "nightly-2026-11-13-x86_64-unknown-linux-gnu";
    let mut doc: serde_json::Value =
        serde_json::from_str(embedded_toolchain_channels_json()).unwrap();
    let mut newer = doc["dylint_bundles"]["6.8.0-nightly-2026-11-13"].clone();
    for field in [
        "cargo_dylint_version",
        "dylint_link_version",
        "dylint_linting_version",
        "dylint_testing_version",
    ] {
        newer[field] = "6.99.0".into();
    }
    newer["status"] = "legacy".into();
    doc["dylint_bundles"]["6.99.0-nightly-2026-11-13"] = newer;
    let manifest =
        ToolchainChannelsManifest::parse_and_validate(doc.to_string().as_bytes()).unwrap();

    let (_, chosen) = manifest.bundle_for_nightly(nightly).unwrap();
    assert_eq!(chosen.cargo_dylint_version, "6.8.0");
    let pinned = |version| {
        manifest
            .bundle_for_nightly_and_version(nightly, version)
            .map(|spec| spec.cargo_dylint_version.as_str())
    };
    assert_eq!(pinned("6.99.0"), Some("6.99.0"));
    assert_eq!(pinned("6.8.0"), Some("6.8.0"));
    assert_eq!(pinned("6.2.0"), None);
}
