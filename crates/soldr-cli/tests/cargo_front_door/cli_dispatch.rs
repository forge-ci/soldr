#![allow(unused_imports)]

use crate::common;
use soldr_cli::core::CommandEnvExt as _;

use crate::common::*;
use serde_json::Value;
use std::io::Write;
use std::process::Command;
use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[test]
fn version_command_prints_workspace_version() {
    let output = Command::new(common::soldr_bin())
        .arg("version")
        .output()
        .expect("failed to run soldr version");

    assert!(output.status.success(), "version command failed");

    // The binary under build reports its own display version (a patched build
    // appends `+<SOLDR_VERSION_SUFFIX>`) and, when stamped, its commit.
    let mut expected = format!("soldr {}", soldr_core::core::version());
    if let Some(commit) = soldr_core::core::build_commit() {
        expected.push_str(&format!("\ncommit {commit}"));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(stdout.trim(), expected);
}

#[test]
fn version_command_emits_versioned_json() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let root = temp.path().join("selected-root");
    let output = Command::new(common::soldr_bin())
        .args(["version", "--json"])
        .env_key(soldr_cli::core::EnvKey::SoldrCacheDir, &root)
        .output()
        .expect("failed to run soldr version --json");

    assert!(output.status.success(), "version --json command failed");

    let json: Value =
        serde_json::from_slice(&output.stdout).expect("version --json did not return JSON");
    assert_eq!(json["schema_version"], 1);
    assert_eq!(json["command"], "version");
    assert_eq!(json["soldr_version"], soldr_core::core::version());
    assert_eq!(PathBuf::from(json["root_dir"].as_str().unwrap()), root);
}

#[test]
fn help_lists_phase_one_command_surface() {
    let output = Command::new(common::soldr_bin())
        .arg("--help")
        .output()
        .expect("failed to run soldr --help");

    assert!(output.status.success(), "help command failed");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("status"), "help output missing status");
    assert!(stdout.contains("clean"), "help output missing clean");
    assert!(stdout.contains("purge"), "help output missing purge");
    assert!(stdout.contains("config"), "help output missing config");
    assert!(stdout.contains("cache"), "help output missing cache");
    assert!(stdout.contains("version"), "help output missing version");
    assert!(stdout.contains("cargo"), "help output missing cargo");
    assert!(stdout.contains("rustup"), "help output missing rustup");
    assert!(
        stdout.contains("toolchain"),
        "help output missing toolchain"
    );
}
