//! Workspace-wide structural integrity & completeness guards for the central
//! machine-readable Tool Registry (`crates/soldr-core/src/core/tools/registry.json`,
//! `soldr#5716`, meta `soldr#5511`).
//!
//! Enforces:
//! 1. Schema integrity (unique kebab-case IDs, zero alias/stem collisions,
//!    cross-platform Windows spelling rule, non-empty operations & rationale).
//! 2. On-disk existence of every `owner_module`, `additional_owners`, and
//!    `test_fixtures` path.
//! 3. 1:1 manifest completeness across all 5 Rust tool roots
//!    (`soldr-core`, `soldr-cache`, `soldr-fetch`, `soldr-cli-build`,
//!    `soldr-platform/src/platform/ops`) and Python CI adapters (`ci/_tools/`,
//!    `src/soldr/_soldr_manifest.py`) — zero unregistered manifests.
//! 4. 1:1 parity between `FORBIDDEN_FIXED_TOOLS` and registry entries marked
//!    `forbidden_fixed_tool`.
//! 5. Lockstep between `soldr-cli-build::tools::BUILD_TOOL_REGISTRY` and the
//!    central registry.
//! 6. Dependency direction: `crates/soldr-platform/Cargo.toml` remains a leaf
//!    and never depends on `soldr-core` or any other internal `soldr-*` crate.

use std::collections::BTreeSet;
use std::path::Path;

use soldr_cli::core::tools::passthrough::FORBIDDEN_FIXED_TOOLS;
use soldr_cli::core::tools::registry::{
    check_passthrough_forbidden_parity, registry, validate_registry_schema, ToolRegistry,
};

use crate::common;

const PLATFORM_OPS_NON_TOOL_FILES: &[&str] = &["mod.rs", "exec.rs", "host_parsers.rs"];

const FORBIDDEN_PLATFORM_LEAF_DEPS: &[&str] = &[
    "soldr-core",
    "soldr-cache",
    "soldr-fetch",
    "soldr-cli",
    "soldr-cli-build",
    "soldr-cli-diagnostics",
    "soldr-cli-remote",
    "soldr-daemon",
    "soldr-agent",
    "soldr-ui",
    "soldr-nextest-wrapper",
    "zccache",
];

fn validate_platform_leaf_cargo_toml(cargo_toml_text: &str) -> Vec<String> {
    let mut errors = Vec::new();
    let Ok(doc) = cargo_toml_text.parse::<toml::Table>() else {
        errors.push("crates/soldr-platform/Cargo.toml: failed to parse TOML".to_owned());
        return errors;
    };
    for section_key in ["dependencies", "build-dependencies", "dev-dependencies"] {
        if let Some(table) = doc.get(section_key).and_then(toml::Value::as_table) {
            for dep in table.keys() {
                if FORBIDDEN_PLATFORM_LEAF_DEPS.contains(&dep.as_str()) {
                    errors.push(format!(
                        "crates/soldr-platform/Cargo.toml [{section_key}]: leaf crate must never depend on `{dep}`"
                    ));
                }
            }
        }
    }
    if let Some(targets) = doc.get("target").and_then(toml::Value::as_table) {
        for (cfg_name, cfg_val) in targets {
            let Some(cfg_table) = cfg_val.as_table() else {
                continue;
            };
            for section_key in ["dependencies", "build-dependencies", "dev-dependencies"] {
                if let Some(table) = cfg_table.get(section_key).and_then(toml::Value::as_table) {
                    for dep in table.keys() {
                        if FORBIDDEN_PLATFORM_LEAF_DEPS.contains(&dep.as_str()) {
                            errors.push(format!(
                                "crates/soldr-platform/Cargo.toml [target.{cfg_name}.{section_key}]: leaf crate must never depend on `{dep}`"
                            ));
                        }
                    }
                }
            }
        }
    }
    errors
}

fn collect_and_verify_declared_paths(
    reg: &ToolRegistry,
    workspace: &Path,
    errors: &mut Vec<String>,
) -> BTreeSet<String> {
    let mut registered_owners: BTreeSet<String> = BTreeSet::new();
    for entry in &reg.tools {
        for owner in entry.all_owners() {
            registered_owners.insert(owner.to_owned());
            if !workspace.join(owner).is_file() {
                errors.push(format!(
                    "tool `{}`: declared owner `{owner}` does not exist on disk",
                    entry.id
                ));
            }
        }
        for fixture in &entry.test_fixtures {
            if !workspace.join(fixture).is_file() {
                errors.push(format!(
                    "tool `{}`: declared test_fixture `{fixture}` does not exist on disk",
                    entry.id
                ));
            }
        }
    }
    registered_owners
}

fn verify_rust_manifest_roots_complete(
    reg: &ToolRegistry,
    workspace: &Path,
    registered_owners: &BTreeSet<String>,
    errors: &mut Vec<String>,
) {
    for root_rel in &reg.rust_tool_manifest_roots {
        let root_dir = workspace.join(root_rel);
        if !root_dir.is_dir() {
            errors.push(format!(
                "rust_tool_manifest_roots entry `{root_rel}` does not exist"
            ));
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&root_dir) else {
            continue;
        };
        for item in entries.flatten() {
            let path = item.path();
            if !path.is_dir() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let manifest_rel = format!("{root_rel}/{name}/manifest.rs");
            if !registered_owners.contains(&manifest_rel) {
                errors.push(format!(
                    "unregistered Rust tool manifest directory `{manifest_rel}` (add to crates/soldr-core/src/core/tools/registry.json)"
                ));
            }
        }
    }
}

fn verify_platform_ops_root_complete(
    reg: &ToolRegistry,
    workspace: &Path,
    registered_owners: &BTreeSet<String>,
    errors: &mut Vec<String>,
) {
    let ops_dir = workspace.join(&reg.rust_platform_ops_root);
    if !ops_dir.is_dir() {
        errors.push(format!(
            "rust_platform_ops_root `{}` does not exist",
            reg.rust_platform_ops_root
        ));
        return;
    }
    let Ok(entries) = std::fs::read_dir(&ops_dir) else {
        return;
    };
    for item in entries.flatten() {
        let path = item.path();
        if !path.is_file() || path.extension().and_then(|e| e.to_str()) != Some("rs") {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if PLATFORM_OPS_NON_TOOL_FILES.contains(&name)
            || name.ends_with("_tests.rs")
            || name == "tests.rs"
        {
            continue;
        }
        let rel = format!("{}/{name}", reg.rust_platform_ops_root);
        if !registered_owners.contains(&rel) {
            errors.push(format!(
                "unregistered soldr-platform ops manifest `{rel}` (add to crates/soldr-core/src/core/tools/registry.json)"
            ));
        }
    }
}

fn verify_python_manifests_complete(
    reg: &ToolRegistry,
    workspace: &Path,
    registered_owners: &BTreeSet<String>,
    errors: &mut Vec<String>,
) {
    for py_root_rel in &reg.python_manifest_roots {
        let py_dir = workspace.join(py_root_rel);
        if !py_dir.is_dir() {
            errors.push(format!(
                "python_manifest_roots entry `{py_root_rel}` does not exist"
            ));
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&py_dir) else {
            continue;
        };
        for item in entries.flatten() {
            let path = item.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if path.is_file() && name.ends_with("manifest.py") {
                let rel = format!("{py_root_rel}/{name}");
                if !registered_owners.contains(&rel) {
                    errors.push(format!(
                        "unregistered Python tool manifest `{rel}` (add to crates/soldr-core/src/core/tools/registry.json)"
                    ));
                }
            }
        }
    }
    for py_file_rel in &reg.python_manifest_files {
        if !workspace.join(py_file_rel).is_file() {
            errors.push(format!(
                "python_manifest_files entry `{py_file_rel}` does not exist"
            ));
        } else if !registered_owners.contains(py_file_rel) {
            errors.push(format!(
                "unregistered Python manifest file `{py_file_rel}` (add to crates/soldr-core/src/core/tools/registry.json)"
            ));
        }
    }
}

fn validate_registry_against_workspace(reg: &ToolRegistry, workspace: &Path) -> Vec<String> {
    let mut errors = validate_registry_schema(reg);
    let registered_owners = collect_and_verify_declared_paths(reg, workspace, &mut errors);
    verify_rust_manifest_roots_complete(reg, workspace, &registered_owners, &mut errors);
    verify_platform_ops_root_complete(reg, workspace, &registered_owners, &mut errors);
    verify_python_manifests_complete(reg, workspace, &registered_owners, &mut errors);

    let platform_cargo = workspace.join("crates/soldr-platform/Cargo.toml");
    match std::fs::read_to_string(&platform_cargo) {
        Ok(text) => errors.extend(validate_platform_leaf_cargo_toml(&text)),
        Err(err) => errors.push(format!(
            "failed to read crates/soldr-platform/Cargo.toml: {err}"
        )),
    }

    errors
}

#[test]
fn central_tool_registry_is_complete_consistent_and_enforces_leaf_direction() {
    let workspace = common::workspace_root();
    if !workspace
        .join("crates/soldr-core/src/core/tools/registry.json")
        .is_file()
    {
        return;
    }

    let reg = registry();
    let mut errors = validate_registry_against_workspace(reg, &workspace);
    errors.extend(check_passthrough_forbidden_parity(
        reg,
        FORBIDDEN_FIXED_TOOLS,
    ));

    assert!(
        errors.is_empty(),
        "Central Tool Registry guard failed (soldr#5716):\n  - {}",
        errors.join("\n  - ")
    );
}

#[test]
fn red_to_green_rejects_missing_owner_unregistered_manifest_and_platform_cycle() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let root = tmp.path();

    // Minimal valid synthetic workspace with 1 manifest root, 1 platform ops root,
    // 1 Python manifest root, and a clean soldr-platform/Cargo.toml.
    let demo_manifest = root.join("crates/soldr-core/src/core/tools/demo/manifest.rs");
    std::fs::create_dir_all(demo_manifest.parent().unwrap()).unwrap();
    std::fs::write(&demo_manifest, "// manifest\n").unwrap();

    let ops_host = root.join("crates/soldr-platform/src/platform/ops/host.rs");
    std::fs::create_dir_all(ops_host.parent().unwrap()).unwrap();
    std::fs::write(&ops_host, "// host ops\n").unwrap();

    let py_manifest = root.join("ci/_tools/git_manifest.py");
    std::fs::create_dir_all(py_manifest.parent().unwrap()).unwrap();
    std::fs::write(&py_manifest, "# py manifest\n").unwrap();

    let pkg_manifest = root.join("src/soldr/_soldr_manifest.py");
    std::fs::create_dir_all(pkg_manifest.parent().unwrap()).unwrap();
    std::fs::write(&pkg_manifest, "# pkg manifest\n").unwrap();

    let platform_cargo = root.join("crates/soldr-platform/Cargo.toml");
    std::fs::write(
        &platform_cargo,
        "[package]\nname = \"soldr-platform\"\n[dependencies]\nserde = \"1\"\n",
    )
    .unwrap();

    // Create an unregistered second tool directory to trigger RED.
    let rogue_dir = root.join("crates/soldr-core/src/core/tools/rogue");
    std::fs::create_dir_all(&rogue_dir).unwrap();
    std::fs::write(rogue_dir.join("manifest.rs"), "// unregistered\n").unwrap();

    let mut synth = soldr_cli::core::tools::registry::parse_registry(
        r#"{
          "schema_version": 1,
          "rust_tool_manifest_roots": ["crates/soldr-core/src/core/tools"],
          "rust_platform_ops_root": "crates/soldr-platform/src/platform/ops",
          "python_manifest_roots": ["ci/_tools"],
          "python_manifest_files": ["src/soldr/_soldr_manifest.py"],
          "tools": [
            {
              "id": "demo",
              "aliases": ["demo", "demo.exe"],
              "owner_module": "crates/soldr-core/src/core/tools/demo/manifest.rs",
              "additional_owners": [
                "crates/soldr-platform/src/platform/ops/host.rs",
                "ci/_tools/git_manifest.py",
                "src/soldr/_soldr_manifest.py"
              ],
              "operations": ["version"],
              "resolution_policy": "ambient_path",
              "execution_policy": {
                "env_policy": "probe",
                "privilege_class": "read_only_probe",
                "transport": "async_command"
              },
              "passthrough_policy": "forbidden_fixed_tool",
              "passthrough_rationale": "synthetic demo",
              "platforms": ["linux", "windows"],
              "test_fixtures": ["crates/soldr-core/src/core/tools/demo/manifest.rs"]
            }
          ]
        }"#,
    )
    .expect("parse synthetic registry");

    // RED 1: unregistered manifest directory `rogue`.
    let red1 = validate_registry_against_workspace(&synth, root);
    assert!(
        red1.iter()
            .any(|e| e.contains("unregistered Rust tool manifest directory") && e.contains("rogue")),
        "expected unregistered manifest error, got: {red1:?}"
    );

    // RED 2: missing owner_module on disk.
    synth.tools[0].owner_module = "crates/soldr-core/src/core/tools/ghost/manifest.rs".to_owned();
    let red2 = validate_registry_against_workspace(&synth, root);
    assert!(
        red2.iter()
            .any(|e| e.contains("does not exist on disk") && e.contains("ghost")),
        "expected missing owner error, got: {red2:?}"
    );

    // RED 3: soldr-platform depending on soldr-core violates leaf rule.
    std::fs::write(
        &platform_cargo,
        "[package]\nname = \"soldr-platform\"\n[dependencies]\nsoldr-core = { path = \"../soldr-core\" }\n",
    )
    .unwrap();
    let red3 = validate_registry_against_workspace(&synth, root);
    assert!(
        red3.iter()
            .any(|e| e.contains("leaf crate must never depend on `soldr-core`")),
        "expected leaf dependency violation, got: {red3:?}"
    );

    // GREEN: fix owner, register rogue manifest, restore clean leaf Cargo.toml.
    synth.tools[0].owner_module = "crates/soldr-core/src/core/tools/demo/manifest.rs".to_owned();
    synth.tools[0]
        .additional_owners
        .push("crates/soldr-core/src/core/tools/rogue/manifest.rs".to_owned());
    std::fs::write(
        &platform_cargo,
        "[package]\nname = \"soldr-platform\"\n[dependencies]\nserde = \"1\"\n",
    )
    .unwrap();
    let green = validate_registry_against_workspace(&synth, root);
    assert!(
        green.is_empty(),
        "expected GREEN synthetic workspace, got: {green:?}"
    );
}
