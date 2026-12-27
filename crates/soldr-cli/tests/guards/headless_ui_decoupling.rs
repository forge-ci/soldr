//! Guard for headless UI decoupling (soldr#5475).
//!
//! `soldr-cli` keeps `default = ["ui"]` so shipped release builds and local
//! default builds continue to bundle the desktop UI. Headless CI runs pass
//! `--no-default-features` (and `--exclude soldr-ui` on workspace commands) so
//! ~134 GUI/Vulkan/X11/Wayland crates (`soldr-ui`, `eframe`, `egui`, `wgpu`,
//! `ash`, `naga`, `x11rb-protocol`, `wayland-protocols`,
//! `smithay-client-toolkit`) stay completely outside the headless compile graph.

use crate::common;
use soldr_cli::core::{CommandEnvExt as _, EnvKey};
use std::process::Command;

const FORBIDDEN_HEADLESS_CRATES: &[&str] = &[
    "soldr-ui",
    "eframe",
    "egui",
    "wgpu",
    "ash",
    "naga",
    "x11rb-protocol",
    "wayland-protocols",
    "smithay-client-toolkit",
];

const GUI_KERNAL_API_FEATURES: &[&str] = &["gfx-egui", "system-tray", "global-hotkey"];

fn parse_cargo_tree_packages(stdout: &str) -> Vec<String> {
    let mut pkgs: Vec<String> = stdout
        .lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                return None;
            }
            trimmed.split_whitespace().next().map(str::to_owned)
        })
        .collect();
    pkgs.sort();
    pkgs.dedup();
    pkgs
}

#[test]
fn soldr_cli_keeps_ui_optional_and_enabled_by_default_for_releases() {
    let root = common::workspace_root();
    let manifest_path = root.join("crates/soldr-cli/Cargo.toml");
    if !manifest_path.is_file() {
        return;
    }
    let manifest: toml::Value = toml::from_str(
        &std::fs::read_to_string(&manifest_path).expect("read crates/soldr-cli/Cargo.toml"),
    )
    .expect("parse crates/soldr-cli/Cargo.toml");

    let default_features = manifest["features"]["default"]
        .as_array()
        .expect("soldr-cli [features].default must be an array");
    assert!(
        default_features.iter().any(|v| v.as_str() == Some("ui")),
        "soldr-cli must keep `ui` in default features so shipped releases include the UI"
    );

    let ui_features = manifest["features"]["ui"]
        .as_array()
        .expect("soldr-cli [features].ui must be an array");
    assert!(
        ui_features
            .iter()
            .any(|v| v.as_str() == Some("dep:soldr-ui")),
        "soldr-cli [features].ui must gate optional dep:soldr-ui"
    );

    let soldr_ui_dep = manifest["dependencies"]["soldr-ui"]
        .as_table()
        .expect("soldr-cli must declare soldr-ui dependency table");
    assert_eq!(
        soldr_ui_dep.get("optional").and_then(toml::Value::as_bool),
        Some(true),
        "soldr-cli dependency on soldr-ui must remain optional = true"
    );
}

#[test]
fn non_ui_workspace_crates_do_not_pull_gui_features_or_soldr_ui() {
    let root = common::workspace_root();
    let crates_dir = root.join("crates");
    if !crates_dir.is_dir() {
        return;
    }

    let mut violations = Vec::new();
    for entry in std::fs::read_dir(&crates_dir)
        .expect("read crates/")
        .flatten()
    {
        let crate_dir = entry.path();
        if !crate_dir.is_dir() {
            continue;
        }
        let crate_name = entry.file_name().to_string_lossy().into_owned();
        if crate_name == "soldr-ui" {
            continue;
        }
        let manifest_path = crate_dir.join("Cargo.toml");
        if !manifest_path.is_file() {
            continue;
        }
        let manifest: toml::Value = toml::from_str(
            &std::fs::read_to_string(&manifest_path)
                .unwrap_or_else(|e| panic!("read {}: {e}", manifest_path.display())),
        )
        .unwrap_or_else(|e| panic!("parse {}: {e}", manifest_path.display()));

        for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
            let Some(deps) = manifest.get(section).and_then(toml::Value::as_table) else {
                continue;
            };
            if let Some(soldr_ui) = deps.get("soldr-ui") {
                let optional = soldr_ui
                    .as_table()
                    .and_then(|t| t.get("optional"))
                    .and_then(toml::Value::as_bool)
                    == Some(true);
                if !(crate_name == "soldr-cli" && section == "dependencies" && optional) {
                    violations.push(format!(
                        "{crate_name} [{section}] depends on soldr-ui non-optionally"
                    ));
                }
            }
            for forbidden in FORBIDDEN_HEADLESS_CRATES {
                if *forbidden != "soldr-ui" && deps.contains_key(*forbidden) {
                    violations.push(format!(
                        "{crate_name} [{section}] directly depends on GUI crate {forbidden}"
                    ));
                }
            }
            if let Some(features) = deps
                .get("kernal-api")
                .and_then(toml::Value::as_table)
                .and_then(|t| t.get("features"))
                .and_then(toml::Value::as_array)
            {
                for feature in features.iter().filter_map(toml::Value::as_str) {
                    if GUI_KERNAL_API_FEATURES.contains(&feature) {
                        violations.push(format!(
                            "{crate_name} [{section}] enables GUI kernal-api feature {feature:?}"
                        ));
                    }
                }
            }
        }
    }

    assert!(
        violations.is_empty(),
        "Non-UI workspace crates leaked GUI dependencies (soldr#5475):\n{}",
        violations.join("\n")
    );
}

#[test]
fn headless_cargo_tree_excludes_gui_vulkan_x11_wayland_crates() {
    let root = common::workspace_root();
    if !root.join("Cargo.toml").is_file() || !root.join("Cargo.lock").is_file() {
        return;
    }

    for (label, args) in [
        (
            "soldr-cli --no-default-features",
            vec![
                "tree",
                "--color",
                "never",
                "--locked",
                "--offline",
                "-p",
                "soldr-cli",
                "--edges",
                "normal",
                "--no-default-features",
                "--prefix",
                "none",
            ],
        ),
        (
            "workspace --exclude soldr-ui --no-default-features",
            vec![
                "tree",
                "--color",
                "never",
                "--locked",
                "--offline",
                "--workspace",
                "--exclude",
                "soldr-ui",
                "--edges",
                "normal",
                "--no-default-features",
                "--prefix",
                "none",
            ],
        ),
    ] {
        // Use the resolved real cargo binary with scrubbed outer Soldr env so
        // running under `soldr ci-test` (where `CARGO` is Soldr's shim and
        // `SOLDR_REENTRANCY_GUARD=strict` / `SOLDR_TEST_FORBID_TOOLCHAIN_INSTALL`
        // are armed) neither re-enters Soldr nor triggers toolchain installs.
        let mut command = Command::new(common::rustup_which("cargo"));
        common::scrub_outer_soldr_env(&mut command);
        let output = command
            .current_dir(&root)
            .env_key(EnvKey::CargoTermColor, "never")
            .args(&args)
            .output()
            .unwrap_or_else(|e| panic!("run cargo tree ({label}): {e}"));
        assert!(
            output.status.success(),
            "cargo tree ({label}) failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        let pkgs = parse_cargo_tree_packages(&String::from_utf8_lossy(&output.stdout));
        assert!(
            pkgs.iter().any(|pkg| pkg == "soldr-cli"),
            "cargo tree ({label}) must resolve soldr-cli"
        );
        let leaked: Vec<&str> = FORBIDDEN_HEADLESS_CRATES
            .iter()
            .copied()
            .filter(|forbidden| pkgs.iter().any(|pkg| pkg == forbidden))
            .collect();
        assert!(
            leaked.is_empty(),
            "headless graph ({label}) leaked GUI crates (soldr#5475): {leaked:?}"
        );
    }
}
