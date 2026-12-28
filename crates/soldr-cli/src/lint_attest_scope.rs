//! Typed scope selection, Rust-input classification, and fail-closed base
//! attestation verification for `soldr lint attest-plan` (soldr#5464).
//!
//! Mirrors `ci/push_rust_lint.py`, `ci/cross_dylint.py`, and
//! `ci/rust_attestation.py` using typed `TargetTriple` and `CargoScope` values
//! with zero stringly target comparisons.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use kernal_api::hash::Sha256Hasher;

use crate::cargo_metadata_soldr::DylintTarget;
use crate::core::tools::git::{
    CommitId, CommitMetadata, DiffTarget, Git, HeadState, Revision, WorktreeState,
};
use crate::core::{Arch, Env, EnvKey, Os, SoldrError, TargetTriple};

pub(crate) const RUST_UNCHANGED_GATE: &str = "rust/all/unchanged";

/// Every Python module embedded into `soldr-cli` via `include_str!` in
/// `crates/soldr-cli/src/wheel_bundle.rs`.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "referenced by lint_attest_plan_tests")
)]
pub(crate) const WHEEL_BUNDLE_EMBEDDED_PY: [&str; 4] = [
    "src/soldr/_bundle_bins.py",
    "src/soldr/_process.py",
    "src/soldr/_env.py",
    "src/soldr/_env_keys.py",
];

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

const PLATFORM_CRATE: &str = "soldr-platform";
const KERNAL_API_CRATE: &str = "kernal-api";
const KERNAL_API_PREFIX: &str = "_vender/kernal-api/";
const STAMP_HEX_LEN: usize = 32;
const MAX_ANCESTOR_DEPTH: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum RustLintTool {
    Clippy,
    Dylint,
}

impl RustLintTool {
    pub(crate) const fn wire(self) -> &'static str {
        match self {
            Self::Clippy => "clippy",
            Self::Dylint => "dylint",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum TargetSelection {
    AllTargets,
    LibBins,
    LibOnly,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct CargoScope {
    pub(crate) packages: Vec<&'static str>,
    pub(crate) selection: TargetSelection,
}

impl CargoScope {
    pub(crate) fn all_targets() -> Self {
        Self {
            packages: Vec::new(),
            selection: TargetSelection::AllTargets,
        }
    }

    pub(crate) fn lib_bins() -> Self {
        Self {
            packages: Vec::new(),
            selection: TargetSelection::LibBins,
        }
    }

    pub(crate) fn platform(include_kernal_api: bool) -> Self {
        let mut packages = vec![PLATFORM_CRATE];
        if include_kernal_api {
            packages.push(KERNAL_API_CRATE);
        }
        Self {
            packages,
            selection: TargetSelection::LibOnly,
        }
    }

    pub(crate) fn is_workspace(&self) -> bool {
        self.packages.is_empty()
    }

    pub(crate) fn to_cargo_args(&self) -> Vec<String> {
        let mut args = Vec::new();
        if self.packages.is_empty() {
            args.push("--workspace".into());
        } else {
            for pkg in &self.packages {
                args.push("-p".into());
                args.push((*pkg).into());
            }
        }
        match self.selection {
            TargetSelection::AllTargets => args.push("--all-targets".into()),
            TargetSelection::LibBins => {
                args.push("--lib".into());
                args.push("--bins".into());
            }
            TargetSelection::LibOnly => args.push("--lib".into()),
        }
        args
    }

    pub(crate) fn batch_name(&self) -> &'static str {
        if !self.is_workspace() {
            return "linux-batch-platform";
        }
        match self.selection {
            TargetSelection::AllTargets => "linux-batch",
            TargetSelection::LibBins => "linux-batch-lib-bins",
            TargetSelection::LibOnly => "linux-batch-lib",
        }
    }
}

/// Orthogonal Clippy scope per canonical target triple (soldr#4779).
pub(crate) fn orthogonal_clippy_scope(triple: &TargetTriple) -> CargoScope {
    match (triple.arch, triple.os, triple.env) {
        (Arch::X86_64, Os::Linux, Env::Gnu) | (Arch::X86_64, Os::Windows, Env::Msvc) => {
            CargoScope::all_targets()
        }
        (Arch::Aarch64, Os::Linux, Env::Musl)
        | (Arch::Aarch64, Os::MacOs, Env::None | Env::Gnu | Env::Musl | Env::Msvc)
        | (Arch::X86_64, Os::Windows, Env::Gnu) => CargoScope::lib_bins(),
        (Arch::Aarch64, Os::Linux, Env::Gnu)
        | (Arch::X86_64, Os::Linux, Env::Musl)
        | (Arch::X86_64, Os::MacOs, Env::None | Env::Gnu | Env::Musl | Env::Msvc)
        | (Arch::Aarch64, Os::Windows, Env::Msvc) => CargoScope::platform(false),
        (Arch::X86_64 | Arch::Aarch64, Os::Linux, Env::Msvc | Env::None)
        | (Arch::X86_64 | Arch::Aarch64, Os::Windows, Env::Musl | Env::None)
        | (Arch::Aarch64, Os::Windows, Env::Gnu) => CargoScope::all_targets(),
    }
}

pub(crate) fn is_linux_triple(triple: &TargetTriple) -> bool {
    matches!(
        (triple.arch, triple.os, triple.env),
        (
            Arch::X86_64 | Arch::Aarch64,
            Os::Linux,
            Env::Gnu | Env::Musl
        )
    )
}

pub(crate) fn clippy_scope_for(
    target: &str,
    host: &str,
    full: bool,
    kernal_api_changed: bool,
) -> CargoScope {
    if full || target == host {
        return CargoScope::all_targets();
    }
    let Ok(parsed) = TargetTriple::from_triple(target) else {
        return CargoScope::all_targets();
    };
    let scope = orthogonal_clippy_scope(&parsed);
    if !scope.is_workspace() && kernal_api_changed {
        return CargoScope::platform(true);
    }
    scope
}

pub(crate) fn dylint_scope_for(
    target: &str,
    host: &str,
    full: bool,
    kernal_api_changed: bool,
    workspace_scope: &CargoScope,
) -> CargoScope {
    if full || target == host {
        return workspace_scope.clone();
    }
    let Ok(parsed) = TargetTriple::from_triple(target) else {
        return workspace_scope.clone();
    };
    let ortho = orthogonal_clippy_scope(&parsed);
    if !ortho.is_workspace() {
        return CargoScope::platform(kernal_api_changed);
    }
    workspace_scope.clone()
}

pub(crate) fn dylint_workspace_scope_from(
    root: &Path,
) -> Result<(CargoScope, Vec<String>), SoldrError> {
    let (config, _) = crate::cargo_metadata_soldr::lint_config_from(root)?;
    let Some(targets) = config.dylint_targets else {
        return Ok((CargoScope::all_targets(), vec!["--all-targets".into()]));
    };
    let flags: Vec<String> = targets.iter().map(|t| t.cargo_flag().to_owned()).collect();
    let scope = if targets.contains(&DylintTarget::AllTargets) {
        CargoScope::all_targets()
    } else if targets.as_slice() == [DylintTarget::Lib] {
        CargoScope {
            packages: Vec::new(),
            selection: TargetSelection::LibOnly,
        }
    } else {
        CargoScope::lib_bins()
    };
    Ok((scope, flags))
}

pub(crate) fn cost_rank(tool: RustLintTool, scope: &CargoScope, is_host: bool) -> u8 {
    if is_host {
        return 0;
    }
    match tool {
        RustLintTool::Dylint => {
            if scope.is_workspace() {
                2
            } else {
                4
            }
        }
        RustLintTool::Clippy => match scope.selection {
            TargetSelection::AllTargets => 1,
            TargetSelection::LibBins => 3,
            TargetSelection::LibOnly => {
                if scope.is_workspace() {
                    3
                } else {
                    4
                }
            }
        },
    }
}

pub(crate) fn full_sweep_requested() -> bool {
    EnvKey::SoldrPushRustLintFull
        .var()
        .is_ok_and(|value| crate::core::env_flag::flag_value(&value))
}

pub(crate) fn skip_disabled() -> bool {
    EnvKey::SoldrPushRustLintNoSkip
        .var()
        .is_ok_and(|value| crate::core::env_flag::flag_value(&value))
}

/// Read `linter = "(forge-ci|zackees)/ci.yml@<40-hex>"` from `<root>/ci.toml`, if present.
pub(crate) fn ci_lint_pin_from(root: &Path) -> Option<String> {
    let text = fs::read_to_string(root.join("ci.toml")).ok()?;
    let doc: toml::Table = toml::from_str(&text).ok()?;
    let linter = doc.get("linter")?.as_str()?;
    let sha = linter
        .strip_prefix("forge-ci/ci.yml@")
        .or_else(|| linter.strip_prefix("zackees/ci.yml@"))?;
    (sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit())).then(|| linter.to_owned())
}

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

fn verify_trailer_json(
    raw_json: &str,
    expected_tree: &str,
    expected_parents: &[CommitId],
) -> Option<String> {
    let mut obj: BTreeMap<String, serde_json::Value> = serde_json::from_str(raw_json).ok()?;
    let version = obj.get("v")?.as_u64()?;
    if !matches!(version, 1..=3) {
        return None;
    }
    let gate = obj.get("gate")?.as_str()?.to_owned();
    let tree = obj.get("tree")?.as_str()?.to_owned();
    let stamp = obj.remove("stamp")?.as_str()?.to_owned();
    if stamp.len() != STAMP_HEX_LEN {
        return None;
    }
    let parents_val = obj.get("parents")?.as_array()?;
    let parents: Vec<String> = parents_val
        .iter()
        .map(|v| v.as_str().map(str::to_owned))
        .collect::<Option<_>>()?;
    let parents_match = parents.len() == expected_parents.len()
        && parents
            .iter()
            .zip(expected_parents)
            .all(|(got, expected)| got == expected.as_str());
    if tree != expected_tree || !parents_match {
        return None;
    }
    let canonical = serde_json::to_string(&obj).ok()?;
    let payload = format!("{tree}\n{}\n{canonical}", parents.join(","));
    let digest = Sha256Hasher::digest(payload.as_bytes()).to_hex();
    (digest.get(..STAMP_HEX_LEN) == Some(stamp.as_str())).then_some(gate)
}

async fn valid_commit_gates(
    git: &Git<'_>,
    sha: &CommitId,
) -> Option<(CommitMetadata, BTreeSet<String>)> {
    let meta = git.commit_metadata(sha).await.ok()?;
    let mut gates = BTreeSet::new();
    for line in meta.message.lines() {
        let Some(rest) = line.strip_prefix("Ci-Attestation:") else {
            continue;
        };
        let trimmed = rest.trim();
        if let Some(gate) = verify_trailer_json(trimmed, &meta.tree, &meta.parents) {
            gates.insert(gate);
        }
    }
    Some((meta, gates))
}

async fn diff_has_rust_inputs(
    git: &Git<'_>,
    parent: &CommitId,
    child: &CommitId,
    rules: &RustLaneRules,
) -> bool {
    let Ok(paths) = git.changed_paths(parent, DiffTarget::Commit(child)).await else {
        return true;
    };
    paths.iter().any(|p| is_rust_input(p, Some(rules)))
}

fn verify_base_recursive<'a>(
    git: &'a Git<'a>,
    sha: &'a CommitId,
    required_targets: &'a BTreeSet<String>,
    rules: &'a RustLaneRules,
    remaining_depth: usize,
    visited: &'a mut BTreeSet<CommitId>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<CommitId>> + 'a>> {
    Box::pin(async move {
        if remaining_depth == 0 || required_targets.is_empty() || !visited.insert(sha.clone()) {
            return None;
        }
        let (meta, gates) = valid_commit_gates(git, sha).await?;
        if required_targets.is_subset(&gates) {
            return Some(sha.clone());
        }
        if gates.contains(RUST_UNCHANGED_GATE)
            && meta.parents.len() == 1
            && !diff_has_rust_inputs(git, &meta.parents[0], sha, rules).await
            && verify_base_recursive(
                git,
                &meta.parents[0],
                required_targets,
                rules,
                remaining_depth - 1,
                visited,
            )
            .await
            .is_some()
        {
            return Some(sha.clone());
        }
        if meta.parents.len() == 2 {
            for parent in [&meta.parents[1], &meta.parents[0]] {
                if !diff_has_rust_inputs(git, parent, sha, rules).await
                    && verify_base_recursive(
                        git,
                        parent,
                        required_targets,
                        rules,
                        remaining_depth - 1,
                        visited,
                    )
                    .await
                    .is_some()
                {
                    return Some(sha.clone());
                }
            }
        }
        None
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BaseTrust {
    /// Base commit (or its verified merge/unchanged lineage) carries valid
    /// tamper-evident `Ci-Attestation:` trailers for every declared target.
    CryptographicTrailers,
    /// Base commit is an ancestor of a fetched protected default branch ref
    /// (e.g. `refs/remotes/origin/main`), which repository rulesets enforce
    /// even when squash-merges rewrite tree and parents (soldr#5557).
    ProtectedDefaultBranch { ref_name: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VerifiedBase {
    pub(crate) base_sha: String,
    pub(crate) trust: BaseTrust,
}

fn valid_remote_name(raw: Option<&str>) -> Option<&str> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() || trimmed.contains('/') || trimmed.chars().any(char::is_whitespace) {
        return None;
    }
    Some(trimmed)
}

async fn protected_default_branch_refs(git: &Git<'_>, remote: Option<&str>) -> Vec<String> {
    let mut remotes = Vec::new();
    for name in [valid_remote_name(remote), Some("origin")]
        .into_iter()
        .flatten()
    {
        if !remotes.contains(&name) {
            remotes.push(name);
        }
    }
    let mut refs = Vec::new();
    for remote_name in remotes {
        let prefix = format!("refs/remotes/{remote_name}/");
        let head_ref = format!("{prefix}HEAD");
        if let Ok(rev) = Revision::parse(&head_ref) {
            if let Some(resolved) = git.symbolic_ref(rev).await.ok().flatten() {
                if resolved.starts_with(&prefix) && !refs.iter().any(|r| r == &resolved) {
                    refs.push(resolved);
                }
            }
        }
        let main_ref = format!("{prefix}main");
        if !refs.contains(&main_ref) {
            refs.push(main_ref);
        }
    }
    refs
}

async fn protected_default_branch_match(
    git: &Git<'_>,
    sha: &CommitId,
    remote: Option<&str>,
) -> Option<String> {
    for ref_name in protected_default_branch_refs(git, remote).await {
        let Ok(rev) = Revision::parse(&ref_name) else {
            continue;
        };
        let Ok(tip) = git.resolve_commit(rev).await else {
            continue;
        };
        if matches!(git.is_ancestor(sha, &tip).await, Ok(true)) {
            return Some(ref_name);
        }
    }
    None
}

async fn verify_base_trust_with_git(
    git: &Git<'_>,
    sha: &CommitId,
    targets: &[String],
    rules: &RustLaneRules,
    remote: Option<&str>,
) -> Option<VerifiedBase> {
    if targets.is_empty() {
        return None;
    }
    let required: BTreeSet<String> = targets
        .iter()
        .flat_map(|t| [format!("rust/{t}/clippy"), format!("rust/{t}/dylint")])
        .collect();
    if let Some(verified_sha) = verify_base_recursive(
        git,
        sha,
        &required,
        rules,
        MAX_ANCESTOR_DEPTH,
        &mut BTreeSet::new(),
    )
    .await
    {
        return Some(VerifiedBase {
            base_sha: verified_sha.as_str().to_owned(),
            trust: BaseTrust::CryptographicTrailers,
        });
    }
    let ref_name = protected_default_branch_match(git, sha, remote).await?;
    Some(VerifiedBase {
        base_sha: sha.as_str().to_owned(),
        trust: BaseTrust::ProtectedDefaultBranch { ref_name },
    })
}

#[cfg(test)]
pub(crate) fn verify_base_trust(
    root: &Path,
    base_rev: &str,
    targets: &[String],
    rules: &RustLaneRules,
    remote: Option<&str>,
) -> Option<VerifiedBase> {
    crate::cli_runtime::drive_sync(
        async {
            let git = Git::for_attestation(root);
            let sha = git
                .resolve_commit(Revision::parse(base_rev).ok()?)
                .await
                .ok()?;
            verify_base_trust_with_git(&git, &sha, targets, rules, remote).await
        },
        crate::platform::wait::PROBE,
    )
    .ok()
    .flatten()
}

#[cfg(test)]
pub(crate) fn base_has_valid_rust_attestation(
    root: &Path,
    base_sha: &str,
    targets: &[String],
    rules: &RustLaneRules,
) -> Option<String> {
    verify_base_trust(root, base_sha, targets, rules, None).map(|v| v.base_sha)
}

fn workspace_crate_names(root: &Path) -> Option<BTreeSet<String>> {
    let entries = fs::read_dir(root.join("crates")).ok()?;
    let mut names = BTreeSet::new();
    for entry in entries.flatten() {
        let dir = entry.path();
        if dir.join("Cargo.toml").is_file() {
            if let Some(name) = dir.file_name().and_then(|s| s.to_str()) {
                names.insert(name.to_owned());
            }
        }
    }
    (!names.is_empty()).then_some(names)
}

/// Mirror `ci/cross_dylint.py::skip_reason` (soldr#3787): skip cross-target
/// Dylint only on proof that every Rust-compiling change lives in a non-platform
/// workspace crate and touches neither `Cargo.toml` nor `build.rs`.
pub(crate) fn cross_dylint_skip_reason(
    root: &Path,
    changed: &[String],
    rules: Option<&RustLaneRules>,
) -> Option<String> {
    if changed.is_empty() {
        return None;
    }
    let crates = workspace_crate_names(root)?;
    let mut touched = BTreeSet::new();
    for path in changed {
        if !is_rust_compile_input(path, rules) {
            continue;
        }
        let parts: Vec<&str> = path.split('/').collect();
        if parts.len() < 3 || parts[0] != "crates" || !crates.contains(parts[1]) {
            return None;
        }
        let file_name = *parts.last()?;
        if parts[1] == PLATFORM_CRATE || file_name == "Cargo.toml" || file_name == "build.rs" {
            return None;
        }
        touched.insert(parts[1].to_owned());
    }
    if touched.is_empty() {
        return Some(
            "cross dylint: SKIPPED (soldr#3787) -- no change reaches a Rust compile".into(),
        );
    }
    let list: Vec<String> = touched.into_iter().collect();
    Some(format!(
        "cross dylint: SKIPPED (soldr#3787) -- changes touch only [{}]; \
         the platform-cfg boundary keeps them target-independent, \
         so host dylint covers them",
        list.join(", ")
    ))
}

/// Typed env overrides parsed once at the boundary before pure plan decisions.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct AttestPlanEnvConfig {
    pub(crate) full_sweep: bool,
    pub(crate) no_skip: bool,
    pub(crate) push_base: Option<String>,
    pub(crate) push_remote: Option<String>,
    pub(crate) is_remote_gate: bool,
}

impl AttestPlanEnvConfig {
    pub(crate) fn from_env() -> Self {
        let trim_opt = |key: EnvKey| -> Option<String> {
            key.var()
                .ok()
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
        };
        Self {
            full_sweep: full_sweep_requested(),
            no_skip: skip_disabled(),
            push_base: trim_opt(EnvKey::SoldrPushBase),
            push_remote: trim_opt(EnvKey::SoldrPushRemote),
            is_remote_gate: EnvKey::SoldrRemoteGate
                .var()
                .is_ok_and(|value| crate::core::env_flag::flag_value(&value)),
        }
    }
}

/// Pure ordered candidate base-ref resolution for `decide_rust_plan` (soldr#5479).
pub(crate) fn candidate_base_refs(
    explicit_base: Option<&str>,
    env_cfg: &AttestPlanEnvConfig,
    detached_head: bool,
) -> Vec<String> {
    let mut out = Vec::new();
    let mut push_unique = |candidate: String| {
        if !candidate.is_empty() && !out.contains(&candidate) {
            out.push(candidate);
        }
    };
    if let Some(explicit) = explicit_base.map(str::trim).filter(|s| !s.is_empty()) {
        push_unique(explicit.to_owned());
    }
    if let Some(base) = env_cfg.push_base.as_deref() {
        let remote = env_cfg.push_remote.as_deref().unwrap_or("origin");
        let is_full_sha = base.len() == 40 && base.bytes().all(|b| b.is_ascii_hexdigit());
        if is_full_sha || base.starts_with("refs/") {
            push_unique(base.to_owned());
        } else if base.contains('/') {
            push_unique(base.to_owned());
            if !remote.is_empty() && !base.starts_with(&format!("{remote}/")) {
                push_unique(format!("{remote}/{base}"));
            }
        } else {
            if !remote.is_empty() {
                push_unique(format!("{remote}/{base}"));
            }
            push_unique(base.to_owned());
        }
    }
    push_unique("origin/main".to_owned());
    if env_cfg.is_remote_gate && detached_head {
        push_unique("HEAD~1".to_owned());
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RustPlanDecision {
    UnchangedFastPath {
        base_sha: String,
        trust: BaseTrust,
    },
    Compile {
        cross_dylint_skip_reason: Option<String>,
        kernal_api_changed: bool,
    },
}

/// Pure fail-closed plan decision operating on already-parsed inputs.
pub(crate) fn decide_rust_plan_from_inputs(
    root: &Path,
    changed: &[String],
    rules: Option<&RustLaneRules>,
    verified_base: Option<VerifiedBase>,
    env_cfg: &AttestPlanEnvConfig,
) -> RustPlanDecision {
    let kernal_api_changed = changed.iter().any(|p| p.starts_with(KERNAL_API_PREFIX));
    if !env_cfg.full_sweep && !env_cfg.no_skip {
        let zero_rust_inputs = changed.iter().all(|path| !is_rust_input(path, rules));
        if zero_rust_inputs {
            if let Some(verified) = verified_base {
                return RustPlanDecision::UnchangedFastPath {
                    base_sha: verified.base_sha,
                    trust: verified.trust,
                };
            }
        }
    }
    let cross_dylint_skip_reason = if env_cfg.no_skip {
        None
    } else {
        cross_dylint_skip_reason(root, changed, rules)
    };
    RustPlanDecision::Compile {
        cross_dylint_skip_reason,
        kernal_api_changed,
    }
}

async fn resolve_merge_base(
    git: &Git<'_>,
    base_ref: Option<&str>,
    env_cfg: &AttestPlanEnvConfig,
) -> Option<CommitId> {
    let head = git.head_state().await.ok()?;
    for candidate in candidate_base_refs(base_ref, env_cfg, head == HeadState::Detached) {
        let Ok(rev) = Revision::parse(&candidate) else {
            continue;
        };
        if let Ok(base) = git.merge_base_with_head(rev).await {
            return Some(base);
        }
    }
    None
}

/// Diff-based `_vender/kernal-api/` change detection for `soldr lint`
/// (soldr#5558).
///
/// Covers committed branch changes, staged/unstaged edits, and untracked
/// non-ignored files under `_vender/kernal-api/`. Returns `false` when
/// `_vender/kernal-api/Cargo.toml` does not exist; fails closed to `true`
/// whenever git diff / base resolution is unavailable.
pub(crate) async fn kernal_api_changed_in_workspace(root: &Path) -> bool {
    if !root.join(KERNAL_API_PREFIX).join("Cargo.toml").is_file() {
        return false;
    }
    let git = Git::for_attestation(root);
    let env_cfg = AttestPlanEnvConfig::from_env();
    let Some(merge_base) = resolve_merge_base(&git, None, &env_cfg).await else {
        return true;
    };
    let Ok(tracked_diff) = git.changed_paths(&merge_base, DiffTarget::Worktree).await else {
        return true;
    };
    if tracked_diff
        .iter()
        .any(|path| path.starts_with(KERNAL_API_PREFIX))
    {
        return true;
    }
    let Ok(untracked) = git.untracked_paths("_vender/kernal-api").await else {
        return true;
    };
    !untracked.is_empty()
}

pub(crate) async fn decide_rust_plan_async(
    root: &Path,
    base_ref: Option<&str>,
    targets: &[String],
    env_cfg: AttestPlanEnvConfig,
) -> RustPlanDecision {
    let fallback = RustPlanDecision::Compile {
        cross_dylint_skip_reason: None,
        kernal_api_changed: true,
    };
    let git = Git::for_attestation(root);
    if !matches!(git.worktree_state().await, Ok(WorktreeState::Clean)) {
        return fallback;
    }
    let Some(merge_base) = resolve_merge_base(&git, base_ref, &env_cfg).await else {
        return fallback;
    };
    let Ok(changed) = git.changed_paths(&merge_base, DiffTarget::Head).await else {
        return fallback;
    };
    let rules = RustLaneRules::load(root);
    let verified_base = if !env_cfg.full_sweep
        && !env_cfg.no_skip
        && changed
            .iter()
            .all(|path| !is_rust_input(path, rules.as_ref()))
    {
        match rules.as_ref() {
            Some(r) => {
                verify_base_trust_with_git(
                    &git,
                    &merge_base,
                    targets,
                    r,
                    env_cfg.push_remote.as_deref(),
                )
                .await
            }
            None => None,
        }
    } else {
        None
    };
    decide_rust_plan_from_inputs(root, &changed, rules.as_ref(), verified_base, &env_cfg)
}

#[cfg(test)]
pub(crate) fn decide_rust_plan(
    root: &Path,
    base_ref: Option<&str>,
    targets: &[String],
    env_cfg: AttestPlanEnvConfig,
) -> RustPlanDecision {
    crate::cli_runtime::drive_sync(
        decide_rust_plan_async(root, base_ref, targets, env_cfg),
        crate::platform::wait::PROBE,
    )
    .unwrap_or(RustPlanDecision::Compile {
        cross_dylint_skip_reason: None,
        kernal_api_changed: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_workspace() -> kernal_api::fs::TemporaryDirectory {
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        fs::create_dir_all(dir.path().join("crates/soldr-cli/src")).unwrap();
        fs::write(
            dir.path().join("crates/soldr-cli/Cargo.toml"),
            "[package]\nname = \"soldr-cli\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs::create_dir_all(dir.path().join("crates/soldr-platform/src")).unwrap();
        fs::write(
            dir.path().join("crates/soldr-platform/Cargo.toml"),
            "[package]\nname = \"soldr-platform\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        dir
    }

    /// LINT-09 (soldr#5767): editing non-compiling gate/policy files such as
    /// `ci/local_gate.py`, `local-gate.toml`, `ci.toml`, or `deny.toml` must
    /// skip the 8 cross-target Dylint passes while still refusing the
    /// `rust/all/unchanged` fast path.
    #[test]
    fn lint_09_gate_and_policy_only_changes_skip_cross_dylint() {
        let dir = fixture_workspace();
        let rules = RustLaneRules::parse(include_str!("../../../local-gate.toml"));
        for policy_file in [
            "ci/local_gate.py",
            "local-gate.toml",
            "ci.toml",
            "deny.toml",
            "ci/push_rust_lint.py",
            "ci/rust_attestation.py",
            "ci-attestations.yml",
        ] {
            assert!(
                is_rust_input(policy_file, rules.as_ref()),
                "{policy_file} must still require the Rust lane (never rust/all/unchanged)"
            );
            let reason =
                cross_dylint_skip_reason(dir.path(), &[policy_file.to_owned()], rules.as_ref());
            assert!(
                reason
                    .as_deref()
                    .is_some_and(|msg| msg.starts_with("cross dylint: SKIPPED")),
                "policy-only change `{policy_file}` must skip cross-target Dylint, got {reason:?}"
            );
        }

        // Combining a policy file with a non-platform crate edit still skips cross-target Dylint.
        let mixed = cross_dylint_skip_reason(
            dir.path(),
            &[
                "ci/local_gate.py".into(),
                "crates/soldr-cli/src/lib.rs".into(),
            ],
            rules.as_ref(),
        );
        assert!(
            mixed
                .as_deref()
                .is_some_and(|msg| msg.contains("soldr-cli")),
            "mixed policy + non-platform crate must skip cross-target Dylint, got {mixed:?}"
        );

        // Actual Rust-compile inputs still force cross-target Dylint (fail-closed).
        for compile_file in [
            "Cargo.toml",
            "Cargo.lock",
            "rust-toolchain.toml",
            "crates/soldr-platform/src/lib.rs",
            "dylints/soldr_dylints/src/lib.rs",
            "src/soldr/_env.py",
        ] {
            assert_eq!(
                cross_dylint_skip_reason(dir.path(), &[compile_file.to_owned()], rules.as_ref(),),
                None,
                "compile input `{compile_file}` must NOT skip cross-target Dylint"
            );
        }
    }
}
