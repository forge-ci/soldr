//! Rust lane path classification rules and glob matching for
//! `soldr lint attest-plan` (soldr#5464, LINT-09 / soldr#5767).

use std::fs;
use std::path::Path;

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
    "src/soldr/_bundle_bins.py",
    "src/soldr/_process.py",
    "src/soldr/_env.py",
    "src/soldr/_env_keys.py",
];

/// Gate and policy metadata files that belong to the Rust attestation lane
/// (so edits never hit `rust/all/unchanged`) without affecting Rust
/// compilation or target-conditional Dylint analysis (LINT-09 / soldr#5767).
const MANDATORY_RUST_POLICY_INPUTS: &[&str] = &[
    "deny.toml",
    "ci.toml",
    "local-gate.toml",
    "ci-attestations.yml",
    "ci/local_gate.py",
    "ci/push_rust_lint.py",
    "ci/rust_attestation.py",
];

const MANDATORY_RUST_PREFIXES: &[&str] = &[
    "crates/",
    "dylints/",
    "_vender/",
    ".cargo/",
    "tests/fixtures/",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RustLaneRules {
    pub(crate) exclude: Vec<String>,
    pub(crate) keep: Vec<String>,
}

impl RustLaneRules {
    pub(crate) fn load(root: &Path) -> Option<Self> {
        let text = fs::read_to_string(root.join("local-gate.toml")).ok()?;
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
/// and all 4 `wheel_bundle.rs` `include_str!` Python files.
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
    if rules
        .exclude
        .iter()
        .any(|pat| matches_glob(normalized, pat))
    {
        return false;
    }
    true
}

/// Whether `path` reaches a Rust/Cargo/Dylint compile, excluding non-compiling
/// gate/policy metadata (`ci/local_gate.py`, `local-gate.toml`, `ci.toml`,
/// `deny.toml`, etc.) so policy-only PRs skip cross-target Dylint cleanly
/// (LINT-09 / soldr#5767).
pub(crate) fn is_rust_compile_input(path: &str, rules: Option<&RustLaneRules>) -> bool {
    let trimmed = path.trim();
    let normalized = trimmed.strip_prefix("./").unwrap_or(trimmed);
    if normalized.is_empty() {
        return true;
    }
    if MANDATORY_RUST_POLICY_INPUTS.contains(&normalized) {
        return false;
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
    let Some(rules) = rules else {
        return true;
    };
    if rules.keep.iter().any(|pat| matches_glob(normalized, pat)) {
        return true;
    }
    if rules
        .exclude
        .iter()
        .any(|pat| matches_glob(normalized, pat))
    {
        return false;
    }
    true
}
