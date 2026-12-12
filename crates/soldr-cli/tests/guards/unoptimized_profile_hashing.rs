//! soldr#4775: every unoptimized Cargo profile must still optimize the hash
//! crates, and `dev`/`test` must optimize proc-macros and build scripts.
//!
//! The broker image hash (blake3) and the daemon identity hash (sha2) run on
//! every cold broker/daemon start. At `opt-level = 0` they cost ~8.9 s per
//! start; at `opt-level = 3` they cost well under a second. `dev` and `test`
//! carried the per-package overrides, but `ci-bootstrap` and `ci-nextest` are
//! also `opt-level = 0` and did not, so every Linux `./push` bootstrap and
//! every archived target-run test that cold-starts a daemon paid the full
//! unoptimized hash. This guard derives the set of unoptimized profiles from
//! the manifest itself, so a new `opt-level = 0` profile is covered too.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

/// Crates on the cold-start hashing path (blake3 and its SIMD helpers, sha2
/// and its CPU-feature probe).
const HASH_CRATES: &[&str] = &[
    "blake3",
    "constant_time_eq",
    "arrayvec",
    "sha2",
    "cpufeatures",
];

/// Profiles that compile proc-macros and build scripts for everyday work.
const BUILD_OVERRIDE_PROFILES: &[&str] = &["dev", "test"];

type Sections = BTreeMap<String, BTreeMap<String, String>>;

fn manifest_sections() -> Sections {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let manifest = fs::read_to_string(root.join("Cargo.toml")).expect("read workspace manifest");
    parse_sections(&manifest)
}

fn parse_sections(manifest: &str) -> Sections {
    let mut sections = Sections::new();
    let mut current = String::new();
    for raw in manifest.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.starts_with('[') {
            current = line
                .trim_matches(|c| c == '[' || c == ']')
                .replace('"', "")
                .to_string();
            sections.entry(current.clone()).or_default();
            continue;
        }
        if let Some((key, value)) = line.split_once('=') {
            sections.entry(current.clone()).or_default().insert(
                key.trim().to_string(),
                value.trim().trim_matches('"').to_string(),
            );
        }
    }
    sections
}

/// Resolve a profile's effective `opt-level` through its `inherits` chain,
/// using Cargo's built-in defaults for the four root profiles.
fn effective_opt_level(sections: &Sections, profile: &str) -> String {
    let mut name = profile.to_string();
    for _ in 0..16 {
        let table = sections.get(&format!("profile.{name}"));
        if let Some(level) = table.and_then(|t| t.get("opt-level")) {
            return level.clone();
        }
        match table.and_then(|t| t.get("inherits")) {
            Some(parent) => name = parent.clone(),
            None => {
                return match name.as_str() {
                    "release" | "bench" => "3".to_string(),
                    _ => "0".to_string(),
                }
            }
        }
    }
    panic!("profile `{profile}` has an inherits cycle");
}

fn profile_names(sections: &Sections) -> Vec<String> {
    let mut names: Vec<String> = sections
        .keys()
        .filter_map(|s| s.strip_prefix("profile."))
        .filter(|rest| !rest.contains('.'))
        .map(str::to_string)
        .collect();
    for builtin in ["dev", "test"] {
        if !names.iter().any(|n| n == builtin) {
            names.push(builtin.to_string());
        }
    }
    names
}

fn missing_hash_overrides(sections: &Sections) -> Vec<String> {
    let mut missing = Vec::new();
    for profile in profile_names(sections) {
        if effective_opt_level(sections, &profile) != "0" {
            continue;
        }
        for krate in HASH_CRATES {
            let key = format!("profile.{profile}.package.{krate}");
            let level = sections.get(&key).and_then(|t| t.get("opt-level"));
            if level.map(String::as_str) != Some("3") {
                missing.push(format!("[{key}] opt-level = 3"));
            }
        }
    }
    missing
}

fn missing_build_overrides(sections: &Sections) -> Vec<String> {
    let mut missing = Vec::new();
    for profile in BUILD_OVERRIDE_PROFILES {
        let key = format!("profile.{profile}.build-override");
        let table = sections.get(&key);
        if table.and_then(|t| t.get("opt-level")).map(String::as_str) != Some("3") {
            missing.push(format!("[{key}] opt-level = 3"));
        }
        if table.and_then(|t| t.get("debug")).map(String::as_str) != Some("false") {
            missing.push(format!("[{key}] debug = false"));
        }
    }
    missing
}

#[test]
fn every_unoptimized_profile_optimizes_the_hash_crates() {
    let missing = missing_hash_overrides(&manifest_sections());
    assert!(
        missing.is_empty(),
        "unoptimized profiles must build the cold-start hash crates at opt-level 3 \
         (soldr#4775); add to Cargo.toml:\n{}",
        missing.join("\n")
    );
}

#[test]
fn dev_and_test_optimize_proc_macros_and_build_scripts() {
    let missing = missing_build_overrides(&manifest_sections());
    assert!(
        missing.is_empty(),
        "dev/test must optimize proc-macros and build scripts (soldr#4775); add to \
         Cargo.toml:\n{}",
        missing.join("\n")
    );
}

#[test]
fn a_new_unoptimized_profile_is_covered_by_the_rule() {
    let sections = parse_sections(
        "[profile.release]\n[profile.fast]\ninherits = \"release\"\nopt-level = 0\n",
    );
    assert_eq!(effective_opt_level(&sections, "fast"), "0");
    assert_eq!(effective_opt_level(&sections, "release"), "3");
    let missing = missing_hash_overrides(&sections);
    assert!(missing
        .iter()
        .any(|m| m.contains("profile.fast.package.blake3")));
    assert!(!missing.iter().any(|m| m.contains("profile.release")));
}
