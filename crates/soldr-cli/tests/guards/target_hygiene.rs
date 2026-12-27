//! soldr#4775: target and dependency hygiene for the workspace manifests.
//!
//! * Raw OS bindings (`libc`, `windows-sys`) belong to `soldr-platform`, the
//!   only crate allowed to select host platforms. Other crates declared them
//!   with zero call sites, so each compiled and linked bindings it never used.
//! * Every `[workspace.dependencies]` entry must have a workspace consumer; an
//!   orphaned `tokio = { features = ["full"] }` or `cap-std` survived that way.
//! * The `soldr` binary is a 3-line shim over `soldr_cli::run()`, so
//!   `--all-targets` must not build a test harness for it.

use std::fs;
use std::path::{Path, PathBuf};

use crate::common;

const OS_BINDINGS: &[&str] = &["libc", "windows-sys"];
const OS_BINDING_OWNERS: &[&str] = &["soldr-platform"];

fn repo_root() -> PathBuf {
    common::workspace_root()
}

fn parse(text: &str) -> toml::Value {
    toml::Value::Table(toml::from_str(text).expect("parse manifest"))
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

/// Workspace member manifests as `(crate dir name, manifest text)`.
fn members() -> Vec<(String, String)> {
    let root = repo_root();
    let manifest = parse(&read(&root.join("Cargo.toml")));
    manifest["workspace"]["members"]
        .as_array()
        .expect("workspace.members")
        .iter()
        .map(|m| {
            let rel = m.as_str().expect("member path");
            let name = rel.rsplit('/').next().unwrap_or(rel).to_string();
            (name, read(&root.join(rel).join("Cargo.toml")))
        })
        .collect()
}

/// Every dependency table in a manifest, including `[target.'cfg(..)'.*]`.
fn dependency_names(manifest: &toml::Value) -> Vec<String> {
    let mut tables: Vec<&toml::Value> = Vec::new();
    for key in ["dependencies", "dev-dependencies", "build-dependencies"] {
        tables.extend(manifest.get(key));
    }
    if let Some(targets) = manifest.get("target").and_then(toml::Value::as_table) {
        for target in targets.values() {
            for key in ["dependencies", "dev-dependencies", "build-dependencies"] {
                tables.extend(target.get(key));
            }
        }
    }
    tables
        .into_iter()
        .filter_map(toml::Value::as_table)
        .flat_map(|t| t.keys().cloned())
        .collect()
}

fn os_binding_violations(members: &[(String, String)]) -> Vec<String> {
    let mut found = Vec::new();
    for (name, text) in members {
        if OS_BINDING_OWNERS.contains(&name.as_str()) {
            continue;
        }
        let manifest = parse(text);
        for dep in dependency_names(&manifest) {
            if OS_BINDINGS.contains(&dep.as_str()) {
                found.push(format!("{name} declares `{dep}`"));
            }
        }
    }
    found
}

#[test]
fn only_soldr_platform_declares_raw_os_bindings() {
    let found = os_binding_violations(&members());
    assert!(
        found.is_empty(),
        "raw OS bindings belong to soldr-platform (soldr#4775); route the call \
         through it instead: {found:?}"
    );
}

#[test]
fn the_rule_flags_a_target_specific_binding() {
    let fake = vec![(
        "soldr-x".to_string(),
        "[target.'cfg(unix)'.dependencies]\nlibc = \"0.2\"\n".to_string(),
    )];
    assert_eq!(os_binding_violations(&fake), ["soldr-x declares `libc`"]);
}

#[test]
fn every_workspace_dependency_has_a_consumer() {
    let root = repo_root();
    let manifest = parse(&read(&root.join("Cargo.toml")));
    let declared = manifest["workspace"]["dependencies"]
        .as_table()
        .expect("workspace.dependencies");
    let used: Vec<String> = members()
        .iter()
        .flat_map(|(_, text)| dependency_names(&parse(text)))
        .collect();
    let orphans: Vec<&String> = declared.keys().filter(|k| !used.contains(k)).collect();
    assert!(
        orphans.is_empty(),
        "[workspace.dependencies] entries with no workspace consumer (soldr#4775): {orphans:?}"
    );
}

#[test]
fn the_soldr_shim_binary_builds_no_test_harness() {
    let manifest = parse(&read(&repo_root().join("crates/soldr-cli/Cargo.toml")));
    let bin = manifest["bin"]
        .as_array()
        .expect("[[bin]]")
        .iter()
        .find(|b| b["name"].as_str() == Some("soldr"))
        .expect("soldr bin");
    assert_eq!(
        bin.get("test").and_then(toml::Value::as_bool),
        Some(false),
        "[[bin]] soldr must set `test = false` (soldr#4775)"
    );
}

#[test]
fn soldr_cli_keeps_at_most_two_integration_test_binaries() {
    // soldr#5473: every `crates/soldr-cli/tests/<dir>/main.rs` or top-level
    // `crates/soldr-cli/tests/<file>.rs` statically links the entire `soldr_cli`
    // + `zccache` graph (~100-130 MiB each) and serializes on exclusive linker
    // slots. Keep all runtime integration modules mounted inside `integration`
    // and fast policy checks inside `guards`.
    let tests_dir = repo_root().join("crates/soldr-cli/tests");
    let mut targets = Vec::new();
    for entry in fs::read_dir(&tests_dir).expect("read crates/soldr-cli/tests") {
        let entry = entry.expect("test entry");
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if path.is_dir() && path.join("main.rs").is_file() {
            targets.push(name);
        } else if path.is_file() && path.extension().is_some_and(|ext| ext == "rs") {
            targets.push(
                path.file_stem()
                    .expect("file stem")
                    .to_string_lossy()
                    .into_owned(),
            );
        }
    }
    targets.sort();
    assert_eq!(
        targets,
        ["guards", "integration"],
        "soldr#5473: do not add extra integration-test link targets under \
         crates/soldr-cli/tests/; mount new modules in tests/integration/main.rs \
         (or tests/guards/main.rs for fast policy guards)"
    );
}

#[test]
fn soldr_cli_library_remains_static_rlib_only() {
    // soldr#5473: shipped and dev `soldr` binaries must remain self-contained
    // (zero non-system shared library dependencies, verified by
    // ci/check_linked_libs.py, static_liblzma, and musl cross-targets).
    let manifest = parse(&read(&repo_root().join("crates/soldr-cli/Cargo.toml")));
    let crate_types = manifest
        .get("lib")
        .and_then(|lib| lib.get("crate-type"))
        .and_then(toml::Value::as_array);
    if let Some(types) = crate_types {
        for kind in types.iter().filter_map(toml::Value::as_str) {
            assert_ne!(
                kind, "dylib",
                "soldr-cli [lib] must not declare dylib crate-type (breaks musl, \
                 ci/check_linked_libs.py, and relocated shims)"
            );
            assert_ne!(
                kind, "cdylib",
                "soldr-cli [lib] must not declare cdylib crate-type"
            );
        }
    }
}
