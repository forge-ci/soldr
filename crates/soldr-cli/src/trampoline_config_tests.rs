//! Unit tests for `trampoline_config`: the cargo-config walker and the
//! content digest.

use super::*;
use std::fs;

/// Pass a temporary Cargo home to discovery so tests do not change
/// process-wide paths or consult the user's Cargo configuration.
fn temp_layout(
    label: &str,
) -> (
    kernal_api::fs::TemporaryDirectory,
    std::path::PathBuf,
    std::path::PathBuf,
) {
    let _ = label;
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let manifest_dir = tmp.path().join("proj");
    fs::create_dir_all(&manifest_dir).expect("create manifest dir");
    let cargo_home = tmp.path().join("cargo-home");
    fs::create_dir_all(&cargo_home).expect("create cargo home");
    (tmp, manifest_dir, cargo_home)
}

fn write_config(dir: &std::path::Path, body: &str) -> std::path::PathBuf {
    let cargo_dir = dir.join(".cargo");
    fs::create_dir_all(&cargo_dir).expect("create .cargo");
    let path = cargo_dir.join("config.toml");
    fs::write(&path, body).expect("write config.toml");
    path
}

#[test]
fn discovers_configs_walking_up_three_levels() {
    let (_tmp, manifest_dir, cargo_home) = temp_layout("walk-three-levels");

    // Layout: tmp/a/b/c/proj/Cargo.toml — `proj` is the manifest dir.
    // Place .cargo/config.toml at depths 1, 2, and 3 above it.
    let deep_manifest = manifest_dir.join("a").join("b").join("c").join("proj");
    fs::create_dir_all(&deep_manifest).expect("create deep manifest");
    let depth_1 = write_config(deep_manifest.parent().unwrap(), "[build]\n");
    let depth_2 = write_config(deep_manifest.parent().unwrap().parent().unwrap(), "[net]\n");
    let depth_3 = write_config(
        deep_manifest
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .parent()
            .unwrap(),
        "[registries]\n",
    );

    let files = discover_with_home(&deep_manifest, Some(&cargo_home));
    let strs: Vec<String> = files
        .iter()
        .map(|p| p.to_string_lossy().to_string())
        .collect();
    let canon = |p: &std::path::Path| {
        fs::canonicalize(p)
            .unwrap_or_else(|_| p.to_path_buf())
            .to_string_lossy()
            .to_string()
    };
    assert!(strs.contains(&canon(&depth_1)), "missing depth 1: {strs:?}");
    assert!(strs.contains(&canon(&depth_2)), "missing depth 2: {strs:?}");
    assert!(strs.contains(&canon(&depth_3)), "missing depth 3: {strs:?}");

    // Sorted by canonical path string — deterministic.
    let mut sorted = strs.clone();
    sorted.sort();
    assert_eq!(strs, sorted, "discovered files should be sorted");
}

#[test]
fn discovers_cargo_home_config() {
    let (_tmp, manifest_dir, cargo_home) = temp_layout("cargo-home");

    let home_config = write_config(&cargo_home, "[build]\nrustflags = []\n");
    let files = discover_with_home(&manifest_dir, Some(&cargo_home));
    let canon_home = fs::canonicalize(&home_config)
        .unwrap_or(home_config.clone())
        .to_string_lossy()
        .to_string();
    let found: Vec<String> = files
        .iter()
        .map(|p| p.to_string_lossy().to_string())
        .collect();
    assert!(
        found.iter().any(|s| s == &canon_home),
        "cargo home config not discovered: {found:?}"
    );
}

#[test]
fn discovers_legacy_config_file_without_extension() {
    let (_tmp, manifest_dir, cargo_home) = temp_layout("legacy-name");

    // Use the legacy bare-`config` name.
    let cargo_dir = manifest_dir.join(".cargo");
    fs::create_dir_all(&cargo_dir).expect("create .cargo");
    let legacy = cargo_dir.join("config");
    fs::write(&legacy, "[build]\n").expect("write legacy config");

    let files = discover_with_home(&manifest_dir, Some(&cargo_home));
    let canon = fs::canonicalize(&legacy)
        .unwrap_or(legacy.clone())
        .to_string_lossy()
        .to_string();
    let found: Vec<String> = files
        .iter()
        .map(|p| p.to_string_lossy().to_string())
        .collect();
    assert!(
        found.iter().any(|s| s == &canon),
        "legacy config not discovered: {found:?}"
    );
}

#[test]
fn digest_changes_when_config_content_changes() {
    let (_tmp, manifest_dir, cargo_home) = temp_layout("content-change");

    let cfg_path = write_config(
        &manifest_dir,
        "[build]\nrustflags = [\"-C\", \"opt-level=0\"]\n",
    );
    let before = config_digest(&discover_with_home(&manifest_dir, Some(&cargo_home)));

    fs::write(
        &cfg_path,
        "[build]\nrustflags = [\"-C\", \"opt-level=0\", \"-C\", \"debug-assertions=on\"]\n",
    )
    .expect("rewrite config");
    let after = config_digest(&discover_with_home(&manifest_dir, Some(&cargo_home)));

    assert_ne!(before, after, "digest must change when rustflags change");
}

#[test]
fn digest_changes_when_config_appears() {
    let (_tmp, manifest_dir, cargo_home) = temp_layout("appears");

    let before = config_digest(&discover_with_home(&manifest_dir, Some(&cargo_home)));
    write_config(&manifest_dir, "[build]\nrustflags = []\n");
    let after = config_digest(&discover_with_home(&manifest_dir, Some(&cargo_home)));
    assert_ne!(before, after, "digest must change when a config appears");
}

#[test]
fn digest_stable_for_unchanged_inputs() {
    let (_tmp, manifest_dir, cargo_home) = temp_layout("stable");

    write_config(
        &manifest_dir,
        "[build]\nrustflags = [\"-C\", \"opt-level=3\"]\n",
    );
    let a = config_digest(&discover_with_home(&manifest_dir, Some(&cargo_home)));
    let b = config_digest(&discover_with_home(&manifest_dir, Some(&cargo_home)));
    assert_eq!(a, b, "digest must be deterministic");
    assert!(a.starts_with("blake3:"), "digest format: {a}");
}

#[test]
fn digest_with_no_configs_is_well_defined() {
    let (_tmp, manifest_dir, cargo_home) = temp_layout("no-configs");

    let d = config_digest(&discover_with_home(&manifest_dir, Some(&cargo_home)));
    assert!(d.starts_with("blake3:"));
    // Empty input is still deterministic.
    let d2 = config_digest(&discover_with_home(&manifest_dir, Some(&cargo_home)));
    assert_eq!(d, d2);
}
