//! Guards for the central typed `EnvKey` registry and `docs/env.json` (soldr#4200).
//!
//! 1. `docs/env.json` stays byte-identical to `soldr env list --schema`
//!    (`soldr_core::core::env::render_registry_schema_json()`), so `ci-lint`
//!    rule GEN-035 always reads the exact registry compiled into `soldr`.
//! 2. Every `public` `owned` key in `EnvKey::ALL` is documented somewhere under
//!    `docs/`.
//! 3. Every `const ... = "SOLDR_*"` declared in `crates/soldr-daemon/src` is
//!    registered in `EnvKey::ALL`.
//! 4. Retired dead documentation keys (`SOLDR_COOK_CACHE_KEY`,
//!    `SOLDR_COOK_CACHE_ROOT`) never reappear in `docs/`.

use crate::common;
use soldr_cli::core::env::{render_registry_schema_json, EnvKey, EnvOwner, EnvVisibility};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

fn collect_files(dir: &Path, ext: &str, out: &mut Vec<PathBuf>) {
    let entries = std::fs::read_dir(dir)
        .unwrap_or_else(|error| panic!("cannot read dir {}: {error}", dir.display()));
    for entry in entries {
        let path = entry.expect("dir entry").path();
        if path.is_dir() {
            collect_files(&path, ext, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some(ext) {
            out.push(path);
        }
    }
}

fn is_test_file(path: &Path) -> bool {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    name.ends_with("_tests.rs")
        || path
            .components()
            .any(|c| c.as_os_str() == std::ffi::OsStr::new("tests"))
}

fn env_literal(line: &str) -> Option<&str> {
    let mut rest = line;
    while let Some(pos) = rest.find("\"SOLDR_") {
        let body = &rest[pos + 1..];
        let len = body
            .find(|c: char| !(c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_'))
            .unwrap_or(body.len());
        if body[len..].starts_with('"') {
            return Some(&body[..len]);
        }
        rest = &rest[pos + 1..];
    }
    None
}

#[test]
fn docs_env_json_matches_compiled_registry() {
    let root = common::workspace_root();
    let path = root.join("docs/env.json");
    let actual = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()));
    let expected = render_registry_schema_json();
    assert_eq!(
        actual, expected,
        "docs/env.json is out of sync with EnvKey::ALL -- regenerate with `soldr env list --schema > docs/env.json` (soldr#4200)"
    );
}

#[test]
fn every_public_owned_env_key_is_documented_and_dead_doc_keys_stay_gone() {
    let root = common::workspace_root();
    let mut docs = Vec::new();
    collect_files(&root.join("docs"), "md", &mut docs);
    let mut corpus = String::new();
    for path in &docs {
        corpus.push_str(&std::fs::read_to_string(path).unwrap_or_default());
        corpus.push('\n');
    }

    let missing: Vec<&str> = EnvKey::ALL
        .iter()
        .map(|k| k.meta())
        .filter(|m| m.owner == EnvOwner::Owned && m.visibility == EnvVisibility::Public)
        .filter(|m| !corpus.contains(m.name))
        .map(|m| m.name)
        .collect();
    assert!(
        missing.is_empty(),
        "public owned EnvKey entries missing from docs/: {missing:?}"
    );

    // soldr#4952: every registered EnvKey must declare an explicit
    // `verdict_class` exported to `docs/env.json`, with semantic build flags
    // classified as `semantic` and scheduling/debug keys as `ignore`.
    for key in EnvKey::ALL {
        let class = key.verdict_class().as_str();
        assert!(
            matches!(class, "semantic" | "path" | "ignore"),
            "unexpected verdict_class {class:?} for {}",
            key.name()
        );
    }
    assert_eq!(EnvKey::Rustflags.verdict_class().as_str(), "semantic");
    assert_eq!(EnvKey::CargoTargetDir.verdict_class().as_str(), "ignore");
    assert_eq!(EnvKey::CargoBuildJobs.verdict_class().as_str(), "ignore");

    for dead in ["SOLDR_COOK_CACHE_KEY", "SOLDR_COOK_CACHE_ROOT"] {
        assert!(
            !corpus.contains(dead),
            "retired dead env key {dead} reappeared in docs/ (soldr#4200)"
        );
    }
}

fn scan_daemon_env_consts(text: &str, names: &mut BTreeSet<String>) {
    let production = crate::cfg_test_strip::strip_cfg_test_items(text);
    let mut pending_decl = false;
    for line in production.lines() {
        let is_decl = line.contains("const ") && line.contains("&str");
        if is_decl || pending_decl {
            if let Some(name) = env_literal(line) {
                if !name.starts_with("SOLDR_TEST_") && !name.ends_with('_') {
                    names.insert(name.to_string());
                }
                pending_decl = false;
                continue;
            }
        }
        pending_decl = is_decl && line.contains("&str =") && !line.contains('"');
    }
}

#[test]
fn daemon_env_scanner_preserves_consts_after_early_cfg_test() {
    let text = r#"
#[cfg(test)]
fn helper() {
    const IGNORED: &str = "SOLDR_HELPER_ONLY";
}

const PROD: &str = "SOLDR_PROD_AFTER_HELPER";

#[cfg(test)]
mod tests {
    const IGNORED_MOD: &str = "SOLDR_MOD_ONLY";
}
"#;
    let mut names = BTreeSet::new();
    scan_daemon_env_consts(text, &mut names);
    assert_eq!(
        names,
        BTreeSet::from(["SOLDR_PROD_AFTER_HELPER".to_string()])
    );
}

#[test]
fn every_daemon_soldr_env_const_is_registered_in_env_key() {
    let root = common::workspace_root();
    let mut sources = Vec::new();
    collect_files(&root.join("crates/soldr-daemon/src"), "rs", &mut sources);
    let mut names = BTreeSet::new();
    for path in sources.iter().filter(|p| !is_test_file(p)) {
        let text = std::fs::read_to_string(path)
            .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()));
        scan_daemon_env_consts(&text, &mut names);
    }
    let unregistered: Vec<&String> = names
        .iter()
        .filter(|name| EnvKey::from_name(name).is_none())
        .collect();
    assert!(
        unregistered.is_empty(),
        "daemon SOLDR_* constants missing from soldr_core::core::env::EnvKey: {unregistered:?}"
    );
}

#[test]
fn cli_env_list_emits_valid_json_and_hides_internal_without_all() {
    let bin = common::soldr_bin();
    let public_out = std::process::Command::new(&bin)
        .args(["env", "list", "--json"])
        .output()
        .expect("run soldr env list --json");
    assert!(
        public_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&public_out.stderr)
    );
    let public_doc: serde_json::Value =
        serde_json::from_slice(&public_out.stdout).expect("public json");
    let public_keys = public_doc["keys"].as_array().expect("public keys");
    assert!(!public_keys.is_empty());
    assert!(
        public_keys.iter().all(|k| k["visibility"] == "public"),
        "internal keys must stay hidden without --all"
    );

    let all_out = std::process::Command::new(&bin)
        .args(["env", "list", "--all", "--json"])
        .output()
        .expect("run soldr env list --all --json");
    assert!(all_out.status.success());
    let all_doc: serde_json::Value = serde_json::from_slice(&all_out.stdout).expect("all json");
    let all_keys = all_doc["keys"].as_array().expect("all keys");
    assert_eq!(all_keys.len(), EnvKey::ALL.len());
    assert!(all_keys.len() > public_keys.len());

    let schema_out = std::process::Command::new(&bin)
        .args(["env", "list", "--schema"])
        .output()
        .expect("run soldr env list --schema");
    assert!(schema_out.status.success());
    assert_eq!(
        String::from_utf8(schema_out.stdout).expect("utf8"),
        render_registry_schema_json()
    );
}

#[test]
fn env_list_reports_credential_presence_without_printing_secrets() {
    use soldr_cli::core::CommandEnvExt as _;
    let marker = "env-list-private-fixture-value";
    for json in [false, true] {
        let mut cmd = std::process::Command::new(common::soldr_bin());
        cmd.args(["env", "list", "--all"])
            .env_key(EnvKey::GithubToken, marker)
            .env_key(EnvKey::SoldrS3CacheSecretKey, marker)
            .env_remove_key(EnvKey::SoldrS3CacheAccessKey);
        if json {
            cmd.arg("--json");
        }
        let out = cmd.output().expect("run env list");
        assert!(out.status.success());
        let text = String::from_utf8(out.stdout).expect("utf8");
        assert!(!text.contains(marker));
        assert!(!String::from_utf8_lossy(&out.stderr).contains(marker));
        if json {
            let doc: serde_json::Value = serde_json::from_str(&text).expect("list JSON");
            let entries = doc["keys"].as_array().unwrap();
            let row = |key: EnvKey| {
                entries
                    .iter()
                    .find(|entry| entry["name"] == key.name())
                    .unwrap()
            };
            for key in [EnvKey::GithubToken, EnvKey::SoldrS3CacheSecretKey] {
                assert_eq!(row(key)["set"], true);
                assert_eq!(row(key)["value"], "[redacted]");
            }
            assert_eq!(row(EnvKey::SoldrS3CacheAccessKey)["set"], false);
            assert!(row(EnvKey::SoldrS3CacheAccessKey)["value"].is_null());
        } else {
            assert!(text
                .lines()
                .any(|line| line.starts_with(EnvKey::GithubToken.name())
                    && line.contains("[redacted]")));
        }
    }
}
