//! End-to-end CLI tests for `soldr toolchain resolve` and `soldr toolchain sync`
//! plus bare Cargo compatibility on floating-configured repositories (soldr#5422).

use crate::common::{isolated_soldr_command, unique_temp_dir};
use serde_json::Value;
use soldr_cli::core::CommandEnvExt as _;
use std::fs;
use std::process::Command;

#[test]
fn cli_toolchain_resolve_and_sync_end_to_end_offline() {
    let workspace = unique_temp_dir("toolchain-floating-e2e");
    fs::write(
        workspace.join("Cargo.toml"),
        "[workspace]\nmembers = []\n\n[workspace.metadata.soldr.toolchain]\nchannel = \"canary\"\n",
    )
    .expect("write Cargo.toml");
    fs::write(
        workspace.join("rust-toolchain.toml"),
        "[toolchain]\nchannel = \"1.100.1\"\nprofile = \"minimal\"\n",
    )
    .expect("write rust-toolchain.toml");

    // 1. `soldr toolchain resolve --json --offline` reports floating canary channel.
    let resolve_out = isolated_soldr_command()
        .args(["toolchain", "resolve", "--json", "--offline"])
        .current_dir(&workspace)
        .env_remove_key(soldr_cli::core::EnvKey::RustupToolchain)
        .output()
        .expect("run soldr toolchain resolve");
    assert!(
        resolve_out.status.success(),
        "resolve failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&resolve_out.stdout),
        String::from_utf8_lossy(&resolve_out.stderr)
    );
    let doc: Value = serde_json::from_slice(&resolve_out.stdout).expect("valid JSON");
    assert_eq!(doc["schema_version"], 1);
    assert_eq!(doc["channel_mode"], "floating");
    assert_eq!(doc["stable"], "1.101.0");
    assert_eq!(doc["resolved_rust_channel"], "1.101.0");
    assert_eq!(doc["nightly"], "nightly-2026-11-13");
    assert_eq!(doc["dylint_version"], "6.6.0");
    assert_eq!(doc["resolution_source"], "embedded-default");

    // 2. `soldr toolchain sync --check --offline` exits 1 on drift without modifying disk.
    let check_drift = isolated_soldr_command()
        .args(["toolchain", "sync", "--check", "--offline", "--json"])
        .current_dir(&workspace)
        .env_remove_key(soldr_cli::core::EnvKey::RustupToolchain)
        .output()
        .expect("run soldr toolchain sync --check");
    assert_eq!(check_drift.status.code(), Some(1));
    let drift_doc: Value = serde_json::from_slice(&check_drift.stdout).expect("drift JSON");
    assert_eq!(drift_doc["in_sync"], false);
    assert!(
        fs::read_to_string(workspace.join("rust-toolchain.toml"))
            .unwrap()
            .contains("1.100.1"),
        "--check must not mutate rust-toolchain.toml"
    );

    // 3. `soldr toolchain sync --offline` updates the concrete floor in rust-toolchain.toml.
    let apply = isolated_soldr_command()
        .args(["toolchain", "sync", "--offline"])
        .current_dir(&workspace)
        .env_remove_key(soldr_cli::core::EnvKey::RustupToolchain)
        .output()
        .expect("run soldr toolchain sync");
    assert!(
        apply.status.success(),
        "sync apply failed: {}",
        String::from_utf8_lossy(&apply.stderr)
    );
    let updated_tc = fs::read_to_string(workspace.join("rust-toolchain.toml")).unwrap();
    assert!(updated_tc.contains("channel = \"1.101.0\""), "{updated_tc}");
    assert!(updated_tc.contains("profile = \"minimal\""), "{updated_tc}");

    // 4. Subsequent `soldr toolchain sync --check --offline` exits 0.
    let check_clean = isolated_soldr_command()
        .args(["toolchain", "sync", "--check", "--offline"])
        .current_dir(&workspace)
        .env_remove_key(soldr_cli::core::EnvKey::RustupToolchain)
        .output()
        .expect("run clean soldr toolchain sync --check");
    assert!(
        check_clean.status.success(),
        "clean sync --check failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&check_clean.stdout),
        String::from_utf8_lossy(&check_clean.stderr)
    );
}

#[test]
fn bare_cargo_check_succeeds_without_soldr_on_floating_configured_repo() {
    let workspace = unique_temp_dir("floating-bare-cargo-compat");
    fs::create_dir_all(workspace.join("src")).expect("create src");
    fs::write(
        workspace.join("Cargo.toml"),
        r#"[package]
name = "floating_compat_demo"
version = "0.1.0"
edition = "2021"

[package.metadata.soldr.toolchain]
channel = "floating"
dylint = "floating"
"#,
    )
    .expect("write Cargo.toml");
    fs::write(
        workspace.join("rust-toolchain.toml"),
        "[toolchain]\nchannel = \"1.100.1\"\nprofile = \"minimal\"\n",
    )
    .expect("write rust-toolchain.toml");
    fs::write(
        workspace.join("src/lib.rs"),
        "pub fn answer() -> u32 { 42 }\n",
    )
    .expect("write lib.rs");

    let cargo = soldr_cli::core::probe_toolchain_binary("cargo", Some(&workspace))
        .unwrap_or_else(|| std::path::PathBuf::from("cargo"));
    let output = Command::new(&cargo)
        .args(["check", "--offline"])
        .current_dir(&workspace)
        .env_remove_key(soldr_cli::core::EnvKey::RustcWrapper)
        .env_remove_key(soldr_cli::core::EnvKey::RustcWorkspaceWrapper)
        .output()
        .expect("run bare cargo check");
    assert!(
        output.status.success(),
        "bare cargo check must succeed with zero errors on floating-configured repo:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("unused manifest key"),
        "standard Cargo must ignore [package.metadata.soldr.toolchain] without warnings: {stderr}"
    );
}
