use super::*;
use crate::core::{
    embedded_toolchain_channels_manifest, embedded_toolchain_channels_sha256, ManifestSource,
};
use std::fs;

fn channels() -> LoadedToolchainChannels {
    LoadedToolchainChannels {
        manifest: embedded_toolchain_channels_manifest(),
        sha256: embedded_toolchain_channels_sha256(),
        source: ManifestSource::EmbeddedDefault,
    }
}

fn project(pin: Option<&str>) -> kernal_api::fs::TemporaryDirectory {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    fs::write(
        dir.path().join("Cargo.toml"),
        "[package]\nname='app'\nversion='0.1.0'\n",
    )
    .unwrap();
    if let Some(channel) = pin {
        write_pin(dir.path(), channel);
    }
    dir
}

fn write_pin(dir: &Path, pin: &str) {
    fs::write(
        dir.join("rust-toolchain.toml"),
        format!("[toolchain]\nchannel='{pin}'\n"),
    )
    .unwrap();
}

const PIN: &str = "nightly-2026-11-13";

#[test]
fn rejects_unpinned_stable_floating_legacy_and_unpublished_even_with_runner_override() {
    let env = ToolchainEnvOverrides {
        rustup_toolchain: Some(PIN.into()),
        ..Default::default()
    };
    for pin in [
        None,
        Some("1.100.1"),
        Some("stable"),
        Some("nightly"),
        Some("nightly-2026-08-15"),
        Some("nightly-2026-11-14"),
    ] {
        assert!(
            check(project(pin).path(), &channels(), &env).is_err(),
            "{pin:?}"
        );
    }
}

#[test]
fn standalone_package_requires_a_catalogued_driver_even_if_locally_installed() {
    let dir = project(Some(PIN));
    let mut catalog = channels();
    check(dir.path(), &catalog, &ToolchainEnvOverrides::default()).unwrap();
    catalog
        .manifest
        .dylint_bundles
        .retain(|_, b| b.nightly != PIN);
    assert!(check(dir.path(), &catalog, &ToolchainEnvOverrides::default()).is_err());
}

#[test]
fn workspace_allows_inheritance_and_rejects_split_compilers() {
    let dir = project(Some(PIN));
    fs::write(
        dir.path().join("Cargo.toml"),
        "[workspace]\n[workspace.metadata.dylint]\nlibraries=[{path='lint'}]\n",
    )
    .unwrap();
    let lint = NormalizedPath::new(dir.path()).join("lint");
    fs::create_dir_all(lint.as_path()).unwrap();
    let env = ToolchainEnvOverrides::default();
    check(dir.path(), &channels(), &env).unwrap();
    write_pin(lint.as_path(), PIN);
    check(dir.path(), &channels(), &env).unwrap();
    write_pin(lint.as_path(), "nightly-2026-08-15");
    assert!(check(dir.path(), &channels(), &env).is_err());
}

#[test]
fn stable_environment_cannot_override_a_valid_pin() {
    let env = ToolchainEnvOverrides {
        rustup_toolchain: Some("1.100.1".into()),
        ..Default::default()
    };
    assert!(check(project(Some(PIN)).path(), &channels(), &env).is_err());
}

#[test]
fn cargo_metadata_pins_are_checked_even_with_unblessed_opt_out() {
    let dir = project(None);
    for (channel, ok) in [
        (PIN, true),
        ("nightly-2026-11-14", false),
        ("1.100.1", false),
    ] {
        fs::write(dir.path().join("Cargo.toml"), format!(
            "[package]\nname='app'\nversion='0.1.0'\n[package.metadata.soldr.toolchain]\nchannel='{channel}'\nconformance='allow-unblessed'\n"
        )).unwrap();
        let result = check(dir.path(), &channels(), &ToolchainEnvOverrides::default());
        assert_eq!(result.is_ok(), ok, "{channel}: {result:?}");
    }
}
