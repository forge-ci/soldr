//! Central machine-readable Tool Registry (`soldr#5716`, meta `soldr#5511`).
//!
//! Single source of truth for every Soldr-owned external tool across all 5
//! Rust tool roots (`soldr-core`, `soldr-cache`, `soldr-fetch`,
//! `soldr-cli-build`, `soldr-platform`) and Python CI adapters (`ci/_tools/`,
//! `src/soldr/_soldr_manifest.py`).
//!
//! The canonical JSON catalog lives alongside this module in `registry.json`,
//! is embedded here via `include_str!("registry.json")`, and is parsed by both
//! Rust guards and the fast CI Pre Python gate
//! (`.github/scripts/indirect_launch_ratchet.py`).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use serde::Deserialize;

/// Raw canonical JSON source of truth embedded at compile time.
pub const REGISTRY_JSON: &str = include_str!("registry.json");

/// Expected schema version for `registry.json`.
pub const EXPECTED_SCHEMA_VERSION: u32 = 1;

/// Executable lookup strategy declared for a registered tool.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolutionPolicy {
    AmbientPath,
    AmbientOrExplicitPath,
    ExplicitPathOnly,
    ToolchainHome,
    FetchedOrAmbient,
}

/// Child environment policy family declared for a registered tool.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EnvPolicyKind {
    Probe,
    ChildCargo,
    NestedSoldr,
    Passthrough,
    GlobalDelegation,
    PlatformOpsEnv,
    PythonAsyncEnv,
}

/// Privilege tier declared for a registered tool.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrivilegeClassKind {
    ReadOnlyProbe,
    LocalMutation,
    PrivilegedElevation,
}

/// Execution transport declared for a registered tool.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransportKind {
    AsyncCommand,
    AsyncCommandAndDuplex,
    AsyncStreaming,
    PlatformInvocationPlan,
    PythonAsyncTransport,
    PythonBootstrap,
}

/// Structured execution policy for a registered tool.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionPolicy {
    pub env_policy: EnvPolicyKind,
    pub privilege_class: PrivilegeClassKind,
    pub transport: TransportKind,
}

/// Whether `PassthroughCommand` rejects or allows a registered tool's aliases.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PassthroughPolicy {
    ForbiddenFixedTool,
    DynamicPassthroughAllowed,
}

/// Target operating system family declared for a registered tool.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlatformKind {
    Linux,
    Macos,
    Windows,
}

/// Canonical registration record for one Soldr-owned external tool.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolEntry {
    pub id: String,
    pub aliases: Vec<String>,
    pub owner_module: String,
    #[serde(default)]
    pub additional_owners: Vec<String>,
    pub operations: Vec<String>,
    pub resolution_policy: ResolutionPolicy,
    pub execution_policy: ExecutionPolicy,
    pub passthrough_policy: PassthroughPolicy,
    pub passthrough_rationale: String,
    pub platforms: Vec<PlatformKind>,
    pub test_fixtures: Vec<String>,
}

impl ToolEntry {
    /// Iterator over primary `owner_module` followed by `additional_owners`.
    pub fn all_owners(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.owner_module.as_str())
            .chain(self.additional_owners.iter().map(String::as_str))
    }

    /// Whether `rel_path` (workspace-relative POSIX path) belongs to one of
    /// this tool's authorized manifest owners.
    #[must_use]
    pub fn owns_source_path(&self, rel_path: &str) -> bool {
        self.all_owners()
            .any(|owner| owner_matches_source_path(owner, rel_path))
    }

    /// Canonical lowercase executable stems for this tool (stripping `.exe`,
    /// `.cmd`, `.bat`), deduplicated in sorted order.
    #[must_use]
    pub fn canonical_stems(&self) -> BTreeSet<String> {
        self.aliases
            .iter()
            .map(|alias| canonical_stem(alias).to_owned())
            .collect()
    }
}

/// Top-level central Tool Registry document (`registry.json`).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolRegistry {
    pub schema_version: u32,
    pub rust_tool_manifest_roots: Vec<String>,
    pub rust_platform_ops_root: String,
    pub python_manifest_roots: Vec<String>,
    pub python_manifest_files: Vec<String>,
    pub tools: Vec<ToolEntry>,
}

/// Return the compiled-in central Tool Registry parsed once per process.
///
/// # Panics
///
/// Panics only if the embedded `registry.json` is malformed JSON (guarded by
/// unit and workspace guard tests).
#[must_use]
pub fn registry() -> &'static ToolRegistry {
    static REGISTRY: OnceLock<ToolRegistry> = OnceLock::new();
    REGISTRY.get_or_init(|| {
        parse_registry(REGISTRY_JSON).expect("embedded tools/registry.json must be valid")
    })
}

/// Parse an arbitrary JSON string as a [`ToolRegistry`].
pub fn parse_registry(raw_json: &str) -> serde_json::Result<ToolRegistry> {
    serde_json::from_str(raw_json)
}

/// Strip Windows executable suffixes (`.exe`, `.cmd`, `.bat`) from a lowercased
/// executable alias or basename.
#[must_use]
pub fn canonical_stem(alias: &str) -> &str {
    alias
        .strip_suffix(".exe")
        .or_else(|| alias.strip_suffix(".cmd"))
        .or_else(|| alias.strip_suffix(".bat"))
        .unwrap_or(alias)
}

/// Whether `owner` (a manifest file path from `owner_module` /
/// `additional_owners`) authorizes `rel_path` to construct raw commands for
/// this tool.
///
/// Authorization is file-specific. A sibling client is never a renderer.
#[must_use]
pub fn owner_matches_source_path(owner: &str, rel_path: &str) -> bool {
    owner == rel_path
}

/// All canonical executable stems whose registry entry has
/// [`PassthroughPolicy::ForbiddenFixedTool`].
#[must_use]
pub fn forbidden_fixed_tool_stems(reg: &ToolRegistry) -> BTreeSet<String> {
    let mut stems = BTreeSet::new();
    for entry in &reg.tools {
        if entry.passthrough_policy == PassthroughPolicy::ForbiddenFixedTool {
            for alias in &entry.aliases {
                stems.insert(canonical_stem(alias).to_owned());
            }
        }
    }
    stems
}

/// Look up a registered [`ToolEntry`] by exact lowercase alias or canonical stem.
#[must_use]
pub fn find_tool_by_executable<'a>(
    reg: &'a ToolRegistry,
    basename_lower: &str,
) -> Option<&'a ToolEntry> {
    let stem = canonical_stem(basename_lower);
    reg.tools.iter().find(|entry| {
        entry
            .aliases
            .iter()
            .any(|alias| alias == basename_lower || canonical_stem(alias) == stem)
    })
}

/// Return all registered tools owned (primarily or additionally) under
/// `owner_prefix`.
#[must_use]
pub fn tools_for_owner_prefix<'a>(reg: &'a ToolRegistry, owner_prefix: &str) -> Vec<&'a ToolEntry> {
    reg.tools
        .iter()
        .filter(|entry| {
            entry
                .all_owners()
                .any(|owner| owner.starts_with(owner_prefix))
        })
        .collect()
}

fn is_valid_kebab_id(id: &str) -> bool {
    !id.is_empty()
        && !id.starts_with('-')
        && !id.ends_with('-')
        && !id.contains("--")
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn is_valid_alias(alias: &str) -> bool {
    !alias.is_empty()
        && alias == alias.to_ascii_lowercase()
        && !alias.contains('/')
        && !alias.contains('\\')
        && !alias.bytes().any(|b| b.is_ascii_whitespace() || b == 0)
}

fn has_windows_spelling(aliases: &[String]) -> bool {
    aliases
        .iter()
        .any(|alias| alias.ends_with(".exe") || alias.ends_with(".cmd") || alias.ends_with(".bat"))
}

fn validate_entry_fields<'a>(
    entry: &'a ToolEntry,
    seen_ids: &mut BTreeSet<&'a str>,
    errors: &mut Vec<String>,
) {
    if !is_valid_kebab_id(&entry.id) {
        errors.push(format!(
            "tool `{}`: id must be lowercase kebab-case",
            entry.id
        ));
    }
    if !seen_ids.insert(entry.id.as_str()) {
        errors.push(format!("duplicate canonical tool id `{}`", entry.id));
    }
    if entry.owner_module.trim().is_empty() {
        errors.push(format!(
            "tool `{}`: owner_module must not be empty",
            entry.id
        ));
    }
    if entry.operations.is_empty() {
        errors.push(format!(
            "tool `{}`: operations list must not be empty",
            entry.id
        ));
    }
    if entry.passthrough_rationale.trim().is_empty() {
        errors.push(format!(
            "tool `{}`: passthrough_rationale must not be empty",
            entry.id
        ));
    }
    if entry.platforms.is_empty() {
        errors.push(format!(
            "tool `{}`: platforms list must not be empty",
            entry.id
        ));
    }
    if entry.test_fixtures.is_empty() {
        errors.push(format!(
            "tool `{}`: test_fixtures list must not be empty",
            entry.id
        ));
    }
    if entry.passthrough_policy == PassthroughPolicy::ForbiddenFixedTool && entry.aliases.is_empty()
    {
        errors.push(format!(
            "tool `{}`: forbidden_fixed_tool must declare at least one executable alias",
            entry.id
        ));
    }
    if entry.platforms.contains(&PlatformKind::Windows)
        && !entry.aliases.is_empty()
        && !has_windows_spelling(&entry.aliases)
    {
        errors.push(format!(
            "tool `{}`: supports windows but declares no `.exe`/`.cmd`/`.bat` alias",
            entry.id
        ));
    }
}

fn validate_entry_aliases<'a>(
    entry: &'a ToolEntry,
    alias_owners: &mut BTreeMap<&'a str, &'a str>,
    stem_owners: &mut BTreeMap<&'a str, &'a str>,
    errors: &mut Vec<String>,
) {
    let mut local_aliases: BTreeSet<&str> = BTreeSet::new();
    for alias in &entry.aliases {
        if !is_valid_alias(alias) {
            errors.push(format!(
                "tool `{}`: invalid alias `{alias}` (must be lowercase executable name)",
                entry.id
            ));
            continue;
        }
        if !local_aliases.insert(alias.as_str()) {
            errors.push(format!(
                "tool `{}`: duplicate alias `{alias}` within same tool",
                entry.id
            ));
        }
        if let Some(&other_id) = alias_owners.get(alias.as_str()) {
            if other_id != entry.id {
                errors.push(format!(
                    "alias collision for `{alias}` between tools `{other_id}` and `{}`",
                    entry.id
                ));
            }
        } else {
            alias_owners.insert(alias.as_str(), entry.id.as_str());
        }
        let stem = canonical_stem(alias);
        if let Some(&other_id) = stem_owners.get(stem) {
            if other_id != entry.id {
                errors.push(format!(
                    "stem collision for `{stem}` (from `{alias}`) between tools `{other_id}` and `{}`",
                    entry.id
                ));
            }
        } else {
            stem_owners.insert(stem, entry.id.as_str());
        }
    }
}

/// Validate pure structural invariants of a parsed [`ToolRegistry`] without
/// touching the filesystem:
/// - `schema_version == 1`
/// - non-empty tool list, unique canonical kebab-case IDs
/// - zero alias collisions across tools (exact aliases AND canonical stems)
/// - valid lowercase path-free aliases; forbidden fixed tools must declare >= 1 alias
/// - non-empty `operations`, `platforms`, `test_fixtures`, and `passthrough_rationale`
/// - cross-platform rule: tools supporting `windows` with non-empty aliases must
///   declare at least one Windows spelling (`.exe`/`.cmd`/`.bat`)
#[must_use]
pub fn validate_registry_schema(reg: &ToolRegistry) -> Vec<String> {
    let mut errors = Vec::new();
    if reg.schema_version != EXPECTED_SCHEMA_VERSION {
        errors.push(format!(
            "unsupported schema_version {} (expected {EXPECTED_SCHEMA_VERSION})",
            reg.schema_version
        ));
    }
    if reg.tools.is_empty() {
        errors.push("tool registry must contain at least one tool entry".to_owned());
    }

    let mut seen_ids: BTreeSet<&str> = BTreeSet::new();
    let mut alias_owners: BTreeMap<&str, &str> = BTreeMap::new();
    let mut stem_owners: BTreeMap<&str, &str> = BTreeMap::new();

    for entry in &reg.tools {
        validate_entry_fields(entry, &mut seen_ids, &mut errors);
        validate_entry_aliases(entry, &mut alias_owners, &mut stem_owners, &mut errors);
    }

    errors
}

/// Compare [`crate::core::tools::passthrough::FORBIDDEN_FIXED_TOOLS`] against
/// `forbidden_fixed_tool_stems(reg)` and return human-readable drift messages.
#[must_use]
pub fn check_passthrough_forbidden_parity(
    reg: &ToolRegistry,
    forbidden_fixed_tools: &[&str],
) -> Vec<String> {
    let expected = forbidden_fixed_tool_stems(reg);
    let mut actual: BTreeSet<String> = BTreeSet::new();
    let mut errors = Vec::new();
    for &stem in forbidden_fixed_tools {
        if !actual.insert(stem.to_owned()) {
            errors.push(format!("duplicate stem `{stem}` in FORBIDDEN_FIXED_TOOLS"));
        }
    }
    for missing in expected.difference(&actual) {
        errors.push(format!(
            "registered forbidden_fixed_tool stem `{missing}` is missing from FORBIDDEN_FIXED_TOOLS"
        ));
    }
    for extra in actual.difference(&expected) {
        errors.push(format!(
            "FORBIDDEN_FIXED_TOOLS stem `{extra}` is not registered as forbidden_fixed_tool in tools/registry.json"
        ));
    }
    errors
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::tools::passthrough::FORBIDDEN_FIXED_TOOLS;

    #[test]
    fn manifest_ownership_is_file_specific() {
        let owner = "tools/git/manifest.rs";
        assert!(owner_matches_source_path(owner, owner));
        assert!(!owner_matches_source_path(owner, "tools/git/client.rs"));
        assert!(!owner_matches_source_path(
            owner,
            "tools/git/other_manifest.rs"
        ));
    }

    #[test]
    fn embedded_registry_passes_schema_validation_and_passthrough_parity() {
        let reg = registry();
        let schema_errors = validate_registry_schema(reg);
        assert!(
            schema_errors.is_empty(),
            "embedded tools/registry.json schema errors:\n  - {}",
            schema_errors.join("\n  - ")
        );
        let parity_errors = check_passthrough_forbidden_parity(reg, FORBIDDEN_FIXED_TOOLS);
        assert!(
            parity_errors.is_empty(),
            "FORBIDDEN_FIXED_TOOLS parity errors:\n  - {}",
            parity_errors.join("\n  - ")
        );
    }

    #[test]
    fn red_to_green_rejects_duplicate_id_alias_collision_and_windows_alias_gap() {
        let mut bad = registry().clone();
        // Inject duplicate ID, alias collision, and Windows platform without .exe.
        let mut dup = bad.tools[0].clone();
        dup.aliases = vec!["git".to_owned()];
        dup.platforms = vec![PlatformKind::Windows];
        bad.tools.push(dup);

        let red = validate_registry_schema(&bad);
        assert!(
            red.iter()
                .any(|e| e.contains("duplicate canonical tool id")),
            "expected duplicate id failure, got: {red:?}"
        );
        assert!(
            red.iter().any(|e| e.contains("alias collision for `git`")),
            "expected alias collision failure, got: {red:?}"
        );
        assert!(
            red.iter().any(|e| e.contains("supports windows")),
            "expected windows spelling failure, got: {red:?}"
        );

        // GREEN: fix duplicate ID, give unique Windows alias.
        let last = bad.tools.last_mut().unwrap();
        last.id = "synthetic-win-tool".to_owned();
        last.aliases = vec![
            "synthetic-win-tool".to_owned(),
            "synthetic-win-tool.exe".to_owned(),
        ];
        let green = validate_registry_schema(&bad);
        assert!(green.is_empty(), "expected GREEN, got: {green:?}");
    }

    #[test]
    fn red_to_green_detects_passthrough_forbidden_drift() {
        let reg = registry();
        let truncated: Vec<&str> = FORBIDDEN_FIXED_TOOLS
            .iter()
            .copied()
            .filter(|&stem| stem != "docker")
            .collect();
        let red = check_passthrough_forbidden_parity(reg, &truncated);
        assert!(
            red.iter()
                .any(|e| e.contains("`docker`") && e.contains("missing")),
            "expected missing docker drift error, got: {red:?}"
        );

        let mut extra: Vec<&str> = FORBIDDEN_FIXED_TOOLS.to_vec();
        extra.push("unregistered-ghost");
        let red_extra = check_passthrough_forbidden_parity(reg, &extra);
        assert!(
            red_extra
                .iter()
                .any(|e| e.contains("`unregistered-ghost`") && e.contains("not registered")),
            "expected extra unregistered stem error, got: {red_extra:?}"
        );

        let green = check_passthrough_forbidden_parity(reg, FORBIDDEN_FIXED_TOOLS);
        assert!(green.is_empty(), "expected GREEN parity, got: {green:?}");
    }
}
