//! Rust lane path classification rules and glob matching for
//! `soldr lint attest-plan` (soldr#5464, LINT-09 / soldr#5767, ADV5-11 / #5832).

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use super::PLATFORM_CRATE;

/// Files that directly feed Rust/Cargo/Dylint compilation (manifests,
/// lockfile, toolchain pin, Clippy config, and `include_str!` assets).
const MANDATORY_RUST_COMPILE_INPUTS: &[&str] = &[
    "Cargo.toml",
    "Cargo.lock",
    "rust-toolchain.toml",
    "clippy.toml",
    "ci/audit-policy-cases.json",
    "contracts/soldr-host-contract.v1.json",
    "contracts/cache-runtime-paths.v1.json",
    "contracts/soldr-cli-json.v1.json",
    "src/soldr/_bundle_bins.py",
    "src/soldr/_async_process.py",
    "src/soldr/_soldr_manifest.py",
    "src/soldr/_soldr_client.py",
    "src/soldr/_env.py",
    "src/soldr/_env_keys.py",
];

/// Gate and policy metadata files that belong to the Rust attestation lane
/// (so edits never hit `rust/all/unchanged`).
const MANDATORY_RUST_POLICY_INPUTS: &[&str] = &[
    "deny.toml",
    "ci.toml",
    "local-gate.toml",
    "ci-attestations.yml",
    "ci/local_gate.py",
    "ci/push_rust_lint.py",
    "ci/push_rust_lint_checks.py",
    "ci/push_rust_lint_combined.py",
    "ci/rust_attestation.py",
];

/// Non-compiling prefixes and root files matching `ci/cross_dylint.py`
/// (`NON_COMPILE_PREFIXES` / `NON_COMPILE_ROOT_FILES`, `ADV5-11`).
const CROSS_DYLINT_NON_COMPILE_PREFIXES: &[&str] = &[".github/", "docs/", "tests/"];
const CROSS_DYLINT_NON_COMPILE_ROOT_FILES: &[&str] = &["ci.toml"];

const MANDATORY_RUST_PREFIXES: &[&str] = &[
    "crates/",
    "dylints/",
    "_vender/",
    ".cargo/",
    "tests/fixtures/",
];

/// Unified classification of a repository path for Rust lane and cross-Dylint
/// skip decisions (`ADV5-11`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RustInputClassification {
    /// Affects Rust compilation and may diverge across target triples.
    CompileTargetSensitive,
    /// Affects Rust compilation inside a non-platform crate without target
    /// sensitivity; covered by host Dylint.
    CompilePlatformNeutral { crate_name: String },
    /// Policy/pin file that prevents `rust/all/unchanged` but never enters
    /// Rust compilation (matches `ci/cross_dylint.py::NON_COMPILE_ROOT_FILES`).
    PolicyGateOnly,
    /// Non-Rust file outside the Rust lane.
    NonRust,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RustLaneRules {
    pub(crate) exclude: Vec<String>,
    pub(crate) keep: Vec<String>,
}

impl RustLaneRules {
    pub(crate) fn load(root: &Path) -> Option<Self> {
        let path = crate::core::NormalizedPath::new(root).join("local-gate.toml");
        let text = fs::read_to_string(path.as_path()).ok()?;
        Self::parse(&text)
    }

    pub(crate) fn parse(toml_text: &str) -> Option<Self> {
        let doc: toml::Table = toml::from_str(toml_text).ok()?;
        let rust = doc
            .get("gate")?
            .as_table()?
            .get("lanes")?
            .as_table()?
            .get("rust")?
            .as_table()?;
        let extract = |key: &str| -> Vec<String> {
            rust.get(key)
                .and_then(toml::Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default()
        };
        Some(Self {
            exclude: extract("exclude"),
            keep: extract("keep"),
        })
    }
}

pub(crate) fn matches_glob(path: &str, pattern: &str) -> bool {
    let normalized = path.strip_prefix("./").unwrap_or(path);
    if let Some(prefix) = pattern.strip_suffix("/**") {
        return normalized == prefix
            || normalized
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with('/'));
    }
    if let Some((_, suffix)) = pattern.split_once("**/") {
        let basename = Path::new(normalized)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(normalized);
        if wildcard_match(normalized, suffix) || wildcard_match(basename, suffix) {
            return true;
        }
    }
    if !pattern.contains('/') {
        return !normalized.contains('/') && wildcard_match(normalized, pattern);
    }
    wildcard_match(normalized, pattern)
}

fn wildcard_match(text: &str, pattern: &str) -> bool {
    let t = text.as_bytes();
    let p = pattern.as_bytes();
    let (mut ti, mut pi) = (0usize, 0usize);
    let (mut star_pi, mut star_ti) = (None, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == b'?' || p[pi] == t[ti]) {
            ti += 1;
            pi += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star_pi = Some(pi);
            pi += 1;
            star_ti = ti;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

/// Fail-closed Rust input predicate matching `local-gate.toml` `[gate.lanes.rust]`
/// and all 6 `wheel_bundle.rs` `include_str!` Python files.
pub(crate) fn is_rust_input(path: &str, rules: Option<&RustLaneRules>) -> bool {
    let trimmed = path.trim();
    let normalized = trimmed.strip_prefix("./").unwrap_or(trimmed);
    if normalized.is_empty() {
        return true;
    }
    if MANDATORY_RUST_COMPILE_INPUTS.contains(&normalized)
        || MANDATORY_RUST_POLICY_INPUTS.contains(&normalized)
    {
        return true;
    }
    if MANDATORY_RUST_PREFIXES
        .iter()
        .any(|prefix| normalized.starts_with(prefix))
    {
        return true;
    }
    let Some(rules) = rules else {
        return true;
    };
    if rules.keep.iter().any(|pat| matches_glob(normalized, pat)) {
        return true;
    }
    !rules
        .exclude
        .iter()
        .any(|pat| matches_glob(normalized, pat))
}

fn is_cross_dylint_non_compile(normalized: &str) -> bool {
    if normalized.starts_with("tests/fixtures/") {
        return false;
    }
    if CROSS_DYLINT_NON_COMPILE_PREFIXES
        .iter()
        .any(|prefix| normalized.starts_with(prefix))
    {
        return true;
    }
    !normalized.contains('/')
        && (normalized.ends_with(".md")
            || CROSS_DYLINT_NON_COMPILE_ROOT_FILES.contains(&normalized))
}

/// Whether `path` reaches a Rust/Cargo/Dylint compile (`ADV5-11`).
///
/// Honors `local-gate.toml` `[gate.lanes.rust].keep` BEFORE non-compile
/// exclusions and aligns with `ci/cross_dylint.py` (never silently skipping
/// `local-gate.toml`, `ci/local_gate.py`, `deny.toml`, `ci-attestations.yml`,
/// or `contracts/soldr-cli-json.v1.json`).
pub(crate) fn is_rust_compile_input(path: &str, rules: Option<&RustLaneRules>) -> bool {
    let trimmed = path.trim();
    let normalized = trimmed.strip_prefix("./").unwrap_or(trimmed);
    if normalized.is_empty() {
        return true;
    }
    if MANDATORY_RUST_COMPILE_INPUTS.contains(&normalized) {
        return true;
    }
    if MANDATORY_RUST_PREFIXES
        .iter()
        .any(|prefix| normalized.starts_with(prefix))
    {
        return true;
    }
    // ADV5-11: respect `[gate.lanes.rust].keep` BEFORE any non-compile skip.
    if let Some(rules) = rules {
        if rules.keep.iter().any(|pat| matches_glob(normalized, pat)) {
            return true;
        }
    }
    if is_cross_dylint_non_compile(normalized) {
        return false;
    }
    let Some(rules) = rules else {
        return true;
    };
    !rules
        .exclude
        .iter()
        .any(|pat| matches_glob(normalized, pat))
}

fn crate_custom_build_script(root: &Path, crate_name: &str) -> Option<String> {
    let manifest_path = crate::core::NormalizedPath::new(root)
        .join("crates")
        .join(crate_name)
        .join("Cargo.toml");
    let text = fs::read_to_string(manifest_path.as_path()).ok()?;
    let value: toml::Value = toml::from_str(&text).ok()?;
    value
        .get("package")?
        .get("build")?
        .as_str()
        .map(|s| s.trim().trim_start_matches("./").to_owned())
        .filter(|s| !s.is_empty())
}

fn rust_source_has_target_conditional_cfg(root: &Path, rel_path: &str) -> bool {
    if !rel_path.ends_with(".rs") {
        return false;
    }
    let full_path = crate::core::NormalizedPath::new(root).join(rel_path);
    let Ok(contents) = fs::read_to_string(full_path.as_path()) else {
        return false;
    };
    // Detect target-conditional `#[cfg(...)]` / `#[cfg_attr(...)]` attributes
    // that can produce target-specific post-expansion Dylint findings (`ADV5-11`).
    for line in contents.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("//") {
            continue;
        }
        if !(trimmed.contains("cfg(") || trimmed.contains("cfg_attr(")) {
            continue;
        }
        for needle in [
            "target_os",
            "target_arch",
            "target_env",
            "target_family",
            "target_vendor",
            "target_pointer_width",
            "target_endian",
            "cfg(windows)",
            "cfg(unix)",
            "cfg_attr(windows",
            "cfg_attr(unix",
            "(windows",
            "(unix",
            " windows)",
            " unix)",
        ] {
            if trimmed.contains(needle) {
                return true;
            }
        }
    }
    false
}

/// Classify a single path into [`RustInputClassification`] (`ADV5-11`).
pub(crate) fn classify_rust_input(
    root: &Path,
    path: &str,
    crates: &BTreeSet<String>,
    rules: Option<&RustLaneRules>,
) -> RustInputClassification {
    let trimmed = path.trim();
    let normalized = trimmed.strip_prefix("./").unwrap_or(trimmed);
    if !is_rust_compile_input(normalized, rules) {
        return if is_rust_input(normalized, rules) {
            RustInputClassification::PolicyGateOnly
        } else {
            RustInputClassification::NonRust
        };
    }
    let parts: Vec<&str> = normalized.split('/').collect();
    if parts.len() < 3 || parts[0] != "crates" || !crates.contains(parts[1]) {
        return RustInputClassification::CompileTargetSensitive;
    }
    let crate_name = parts[1];
    let Some(&file_name) = parts.last() else {
        return RustInputClassification::CompileTargetSensitive;
    };
    if crate_name == PLATFORM_CRATE || file_name == "Cargo.toml" || file_name == "build.rs" {
        return RustInputClassification::CompileTargetSensitive;
    }
    // ADV5-11: reject `crates/<crate>/build/**` modules and custom
    // `[package].build = "..."` scripts as target-sensitive.
    if parts.len() >= 4 && parts[2] == "build" {
        return RustInputClassification::CompileTargetSensitive;
    }
    let crate_rel = parts[2..].join("/");
    if crate_custom_build_script(root, crate_name).is_some_and(|custom| custom == crate_rel) {
        return RustInputClassification::CompileTargetSensitive;
    }
    if rust_source_has_target_conditional_cfg(root, normalized) {
        return RustInputClassification::CompileTargetSensitive;
    }
    RustInputClassification::CompilePlatformNeutral {
        crate_name: crate_name.to_owned(),
    }
}
