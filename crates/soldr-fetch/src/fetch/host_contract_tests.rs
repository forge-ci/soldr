//! The host contract is checked twice: the checked-in document must equal the
//! rules this build states, and the real resolvers must behave as the rules
//! say against a simulated Forge host layout (read-only lower, shared tools
//! root, scoped roots, versioned Dylint drivers).

use super::*;
use crate::core::{ScopeId, SoldrPaths};
use crate::fetch::toolchain_assets::AssetSpec;
use crate::fetch::toolchain_lower::{bin_candidates_with_lower, record_lower_miss_to_path};
use crate::fetch::DylintDriverRoot;
use std::path::{Path, PathBuf};

const CHECKED_IN: &str = include_str!("../../../../contracts/soldr-host-contract.v1.json");
const CACHE_RUNTIME_PATHS: &str = include_str!("../../../../contracts/cache-runtime-paths.v1.json");

/// Expand a `{name}` template with `vars`; every placeholder must be bound.
fn expand(template: &str, vars: &[(&str, &str)]) -> PathBuf {
    let mut out = template.to_owned();
    for (name, value) in vars {
        out = out.replace(&format!("{{{name}}}"), value);
    }
    assert!(
        !out.contains('{'),
        "unbound placeholder in contract template {template:?} -> {out:?}"
    );
    PathBuf::from(out)
}

fn path_str(path: &Path) -> &str {
    path.to_str().expect("utf-8 test path")
}

#[test]
fn checked_in_contract_is_the_one_this_build_implements() {
    let expected = HostContractFile::current().to_file_text();
    assert!(
        CHECKED_IN == expected,
        "contracts/soldr-host-contract.v{HOST_CONTRACT_VERSION}.json is stale. A host contract rule \
         changed. If that is intended, bump HOST_CONTRACT_VERSION, write the new document \
         (`soldr host-contract --file`), update RULES_FINGERPRINT, and land gh-runner support for \
         the new version before any host pins this soldr. Expected:\n{expected}"
    );
}

#[test]
fn rules_cannot_change_under_the_same_contract_version() {
    let actual = HostContractRules::current().fingerprint();
    assert_eq!(
        actual, RULES_FINGERPRINT,
        "the host contract rules changed but HOST_CONTRACT_VERSION is still \
         {HOST_CONTRACT_VERSION}. gh-runner pins soldr by contract version: changing a rule in \
         place is exactly the silent break this contract exists to stop (soldr#5145, #5193, \
         #5206). Bump HOST_CONTRACT_VERSION and set RULES_FINGERPRINT to {actual}."
    );
}

#[test]
fn checked_in_contract_parses_strictly() {
    let parsed: HostContractFile =
        serde_json::from_str(CHECKED_IN).expect("checked-in contract parses");
    assert_eq!(parsed, HostContractFile::current());
    assert_eq!(parsed.schema, HOST_CONTRACT_SCHEMA);
}

#[test]
fn dump_carries_this_builds_pins_and_fingerprint() {
    let dump = HostContractDump::current().expect("dump");
    assert_eq!(dump.contract_version, HOST_CONTRACT_VERSION);
    assert_eq!(dump.rules_fingerprint, RULES_FINGERPRINT);
    assert_eq!(dump.pins.soldr_version, env!("CARGO_PKG_VERSION"));
    assert_eq!(
        dump.pins.dylint_version,
        DylintDriverVersion::pinned().expect("pin").to_string()
    );
}

#[test]
fn runtime_paths_equal_the_cache_runtime_paths_contract() {
    #[derive(serde::Deserialize)]
    struct RuntimePathsFile {
        schema_version: u32,
        #[serde(flatten)]
        rules: RuntimePathRules,
    }
    let file: RuntimePathsFile =
        serde_json::from_str(CACHE_RUNTIME_PATHS).expect("cache-runtime-paths parses");
    assert_eq!(file.schema_version, 1);
    assert_eq!(file.rules, HostContractRules::current().runtime_paths);
}

#[test]
fn a_stamped_lower_toolchain_resolves_under_every_declared_spelling() {
    let rules = HostContractRules::current().toolchain_lower;
    let host = "x86_64-unknown-linux-gnu";
    for template in &rules.toolchain_dirs {
        let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let lower = temp.path();
        let dir = lower.join(expand(template, &[("channel", "1.100.1"), ("host", host)]));
        std::fs::create_dir_all(&dir).expect("toolchain dir");
        assert_eq!(
            crate::core::scope::lower_toolchain_dir_in(lower, "1.100.1", host),
            None,
            "an unstamped {template} must not count as installed"
        );
        std::fs::write(dir.join(&rules.toolchain_stamp), "").expect("stamp");
        assert_eq!(
            crate::core::scope::lower_toolchain_dir_in(lower, "1.100.1", host),
            Some(dir.clone()),
            "stamped {template} must resolve"
        );
    }
}

#[test]
fn lower_bundle_lookups_follow_the_declared_candidates_in_order() {
    let rules = HostContractRules::current().toolchain_lower;
    let paths = SoldrPaths::with_root(PathBuf::from("/rw/soldr"));
    let lower = PathBuf::from("/ro/lower");
    let rel = "syslib/cmake/4.3.4/linux-x64-gnu";
    let expected: Vec<PathBuf> = rules
        .bin_candidates
        .iter()
        .map(|t| expand(t, &[("lower", path_str(&lower)), ("rel_from_bin", rel)]))
        .collect();
    assert_eq!(
        bin_candidates_with_lower(&paths, &paths.bin.join(rel), Some(&lower)),
        expected
    );
}

#[test]
fn shared_tools_root_is_consulted_only_for_unscoped_roots() {
    let rules = HostContractRules::current().shared_tools;
    let shared = PathBuf::from("/host-home/.soldr");
    let mut paths = SoldrPaths::with_root(PathBuf::from("/private/cache-a"));
    paths.shared_tools_root = shared.clone();
    let rel = "llvm-21.1.8-r1";
    let expected: Vec<PathBuf> = rules
        .bin_candidates
        .iter()
        .map(|t| expand(t, &[("shared", path_str(&shared)), ("rel_from_bin", rel)]))
        .collect();
    assert_eq!(
        bin_candidates_with_lower(&paths, &paths.bin.join(rel), None),
        expected
    );

    assert!(rules.scoped_roots_skip);
    let scoped = paths.scoped(&ScopeId::sanitize("job-7").expect("scope"));
    assert!(
        bin_candidates_with_lower(&scoped, &scoped.bin.join(rel), None)
            .iter()
            .all(|p| !p.starts_with(&shared)),
        "a scoped root must never consult the host shared tools root"
    );
}

#[test]
fn scoped_roots_follow_the_declared_layout() {
    let rules = HostContractRules::current().scope;
    let root = PathBuf::from("/srv/soldr");
    let scope = ScopeId::sanitize("dell/fsx 6").expect("scope");
    assert_eq!(
        scope.as_str(),
        "dell_fsx_6",
        "id_charset {}",
        rules.id_charset
    );
    assert_eq!(
        scope.apply_to_root(&root),
        expand(
            &rules.scoped_root,
            &[("root", path_str(&root)), ("id", scope.as_str())]
        )
    );
}

#[test]
fn dylint_drivers_live_under_the_declared_versioned_root() {
    let rules = HostContractRules::current().dylint;
    let soldr_root = PathBuf::from("/home/runner/.soldr");
    let version = DylintDriverVersion::pinned().expect("pin");
    let toolchain = "nightly-2026-11-13-x86_64-unknown-linux-gnu";
    let root = DylintDriverRoot::soldr_owned(&soldr_root, version);
    let declared_root = expand(
        &rules.driver_root,
        &[
            ("soldr_root", path_str(&soldr_root)),
            ("version", &version.to_string()),
        ],
    );
    assert_eq!(root.path(), declared_root.as_path());
    assert_eq!(
        root.toolchain_dir(toolchain).join("dylint-driver"),
        expand(
            &rules.driver,
            &[
                ("driver_root", path_str(&declared_root)),
                ("toolchain", toolchain)
            ]
        )
    );
}

#[test]
fn listed_assets_carry_exactly_the_declared_fields() {
    let rules = HostContractRules::current().assets;
    let spec = AssetSpec {
        asset: "cmake".into(),
        version: "4.3.4".into(),
        target: Some("x86_64-unknown-linux-gnu".into()),
        install_rel_path: "bin/syslib/cmake/4.3.4/linux-x64-gnu".into(),
        stamp: BUNDLE_STAMP.into(),
        url: Some("https://example.invalid/cmake.tar.zst".into()),
        sha256: Some("0".repeat(64)),
    };
    let value = serde_json::to_value(&spec).expect("asset serializes");
    let mut keys: Vec<String> = value
        .as_object()
        .expect("asset is an object")
        .keys()
        .cloned()
        .collect();
    keys.sort();
    let mut declared = rules.asset_fields.clone();
    declared.sort();
    assert_eq!(keys, declared);
}

#[test]
fn lower_miss_records_carry_the_declared_event_and_fields() {
    let rules = HostContractRules::current().toolchain_lower;
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let log = temp.path().join("restore.jsonl");
    record_lower_miss_to_path(&log, "host-contract-probe", "1.0.0", "bin/probe-1.0.0");
    let text = std::fs::read_to_string(&log).expect("miss log");
    let record: serde_json::Value =
        serde_json::from_str(text.lines().next().expect("one record")).expect("json record");
    let object = record.as_object().expect("object");
    let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
    keys.sort_unstable();
    let mut declared: Vec<&str> = rules
        .miss_record_fields
        .iter()
        .map(String::as_str)
        .collect();
    declared.sort_unstable();
    assert_eq!(keys, declared);
    assert_eq!(object["event"], rules.miss_record_event.as_str());
}

/// Resolve the runtime checkout root so archived nextest replays locate the
/// repository on the target host without baking a build-host manifest path
/// (soldr#5546).
fn workspace_root() -> PathBuf {
    crate::core::EnvKey::SoldrTestWorkspaceRoot
        .get_os()
        .map(PathBuf::from)
        .or_else(|| {
            std::env::current_dir().ok().and_then(|cwd| {
                cwd.ancestors()
                    .find(|path| {
                        path.join("Cargo.toml").is_file()
                            && path.join("crates/soldr-fetch/Cargo.toml").is_file()
                    })
                    .map(Path::to_path_buf)
            })
        })
        .expect("run from the soldr workspace or set SOLDR_TEST_WORKSPACE_ROOT")
}

/// soldr#5212: the bundle stamp is a host-contract name, so production code
/// spells it only through `BUNDLE_STAMP`.
#[test]
fn production_code_names_the_bundle_stamp_through_the_contract() {
    let crates = workspace_root().join("crates");
    let mut pending = vec![crates.join("soldr-fetch/src"), crates.join("soldr-cli/src")];
    let mut offenders = Vec::new();
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(dir).expect("source dir") {
            let path = entry.expect("source entry").path();
            let name = path.to_string_lossy().replace('\\', "/");
            if path.is_dir() {
                pending.push(path);
                continue;
            }
            if !name.ends_with(".rs")
                || name.ends_with("_tests.rs")
                || name.ends_with("/host_contract.rs")
            {
                continue;
            }
            let source = std::fs::read_to_string(&path).expect("source file");
            let production = source.split("#[cfg(test)]\nmod ").next().unwrap_or("");
            if production.contains("\".complete\"") {
                offenders.push(name);
            }
        }
    }
    offenders.sort();
    assert!(offenders.is_empty(), "use BUNDLE_STAMP: {offenders:#?}");
}
