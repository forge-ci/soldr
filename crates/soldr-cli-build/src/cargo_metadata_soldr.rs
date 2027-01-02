//! Reader for `[workspace.metadata.soldr]` / `[package.metadata.soldr]`
//! sections of `Cargo.toml` (RFC #914).
//!
//! Cargo's manifest reference explicitly blesses `[*.metadata.*]` tables
//! as the place for tool-specific configuration:
//!
//! > The `package.metadata` table, however, is completely ignored by
//! > Cargo and will not be warned about. This section can be used for
//! > tools which would like to store package configuration in
//! > `Cargo.toml`.
//!
//! soldr uses this to discover the multi-target shipping matrix for
//! `soldr prepare --target all` without inventing a new file format
//! and without piggybacking on `rust-toolchain.toml [toolchain].targets`
//! (rustup would unconditionally install every entry — ~30–80 MB of
//! `rust-std` per triple — on every fresh checkout).
//!
//! Lookup order:
//! 1. `[workspace.metadata.soldr].targets` — primary.
//! 2. `[package.metadata.soldr].targets`   — fallback for single-crate
//!    repos with no workspace table.
//! 3. Both missing → ERROR with a directive message naming the missing
//!    table. No fallback to `rust-toolchain.toml` or `.cargo/config.toml`
//!    because their semantics differ ("install these components" /
//!    "build for these by default") from "this is the shipping matrix".

use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::core::SoldrError;

/// Top-level shape of a `Cargo.toml` for the keys we care about.
/// `serde(default)` everywhere so the parse succeeds against any
/// well-formed manifest, even ones that don't mention soldr at all.
#[derive(Debug, Deserialize, Default)]
struct CargoToml {
    #[serde(default)]
    workspace: Option<WorkspaceTable>,
    #[serde(default)]
    package: Option<PackageTable>,
}

#[derive(Debug, Deserialize, Default)]
struct WorkspaceTable {
    #[serde(default)]
    metadata: Option<MetadataTable>,
}

#[derive(Debug, Deserialize, Default)]
struct PackageTable {
    #[serde(default)]
    metadata: Option<MetadataTable>,
}

#[derive(Debug, Deserialize, Default)]
struct MetadataTable {
    #[serde(default)]
    soldr: Option<SoldrMetadata>,
}

/// `[workspace.metadata.soldr]` / `[package.metadata.soldr]` body.
/// Public so future fields can be added (e.g. `[..].cache_archive`
/// default) without rewriting consumers.
#[derive(Debug, Deserialize, Default, Clone, PartialEq, Eq)]
pub struct SoldrMetadata {
    /// The shipping matrix: list of rust target triples this repo
    /// declares it builds for. Consumed by `soldr prepare --target all`.
    #[serde(default)]
    pub targets: Vec<String>,
    /// Prefer a newer `soldr` found globally on PATH over the binary launched
    /// from this checkout. Disabled unless the project opts in.
    #[serde(default)]
    pub prefer_newer_global: bool,
    /// Project-declared linker choice (soldr#3276), e.g. `"reld"`. Consumed by
    /// `linker::resolve_project_choice`, which validates the value; this
    /// reader does no validation of its own.
    #[serde(default)]
    pub linker: Option<String>,
    /// `[workspace.metadata.soldr.lint]` (soldr#3958): the declared `soldr lint`
    /// step list. Raw as written; [`LintMetadata::resolve`] validates it.
    #[serde(default)]
    pub lint: Option<LintMetadata>,
}

/// `[workspace.metadata.soldr.lint]` as written in the manifest.
///
/// ```toml
/// [workspace.metadata.soldr.lint]
/// steps = ["fmt", "clippy", "dylint"]   # built-ins, in order
/// dylint_targets = ["lib", "bins"]       # optional Cargo target scope for Dylint only
/// clippy_in_dylint = true                # run Clippy inside the Dylint pass
/// extra = [["ruff", "check", "."]]       # repo commands, run in the workspace root
/// ```
#[derive(Debug, Deserialize, Default, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LintMetadata {
    /// Built-in steps to run, in order. Absent means every built-in.
    #[serde(default)]
    pub steps: Option<Vec<String>>,
    /// Repo commands (`[program, args...]`) run after the built-ins.
    #[serde(default)]
    pub extra: Vec<Vec<String>>,
    /// Optional Cargo target selectors for Dylint (`lib`, `bins`, `tests`,
    /// `examples`, `benches`, `all-targets`; soldr#4537).
    #[serde(default)]
    pub dylint_targets: Option<Vec<String>>,
    /// Check Clippy and the Dylint libraries in one compiler pass where both
    /// cover the same packages and platform. Absent means soldr decides: one
    /// pass when both use the compiler whose Dylint driver contains Clippy.
    #[serde(default)]
    pub clippy_in_dylint: Option<bool>,
    #[serde(default)]
    pub python: PythonLintSetting,
    #[serde(default)]
    pub shell: ShellLintSetting,
    /// Named custom checks (`[[workspace.metadata.soldr.lint.check]]`, soldr#4565).
    #[serde(default)]
    pub check: Vec<LintCheckMetadata>,
}

/// One `[[workspace.metadata.soldr.lint.check]]` entry as written in `Cargo.toml`
/// (soldr#4565, soldr#4566).
#[derive(Debug, Deserialize, Default, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LintCheckMetadata {
    pub name: String,
    #[serde(default)]
    pub script: Option<String>,
    #[serde(default)]
    pub run: Option<Vec<String>>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub fix_args: Vec<String>,
    #[serde(default)]
    pub inputs: Vec<String>,
}

/// Execution form of a validated declared check (soldr#4565).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LintCheckKind {
    /// PEP 723 / standalone script executed via `uv run --script <path>`.
    Script(String),
    /// General command `[program, args...]` resolved via PATH or repo-relative path.
    Run(Vec<String>),
}

/// Validated `[[workspace.metadata.soldr.lint.check]]` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LintCheckConfig {
    pub name: String,
    pub kind: LintCheckKind,
    pub args: Vec<String>,
    pub fix_args: Vec<String>,
    pub inputs: Vec<String>,
}

/// A Cargo target-selection flag for the Dylint lint step (soldr#4537).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DylintTarget {
    Lib,
    Bins,
    Tests,
    Examples,
    Benches,
    AllTargets,
}

impl DylintTarget {
    pub const ALL: [DylintTarget; 6] = [
        DylintTarget::Lib,
        DylintTarget::Bins,
        DylintTarget::Tests,
        DylintTarget::Examples,
        DylintTarget::Benches,
        DylintTarget::AllTargets,
    ];

    pub fn name(self) -> &'static str {
        match self {
            DylintTarget::Lib => "lib",
            DylintTarget::Bins => "bins",
            DylintTarget::Tests => "tests",
            DylintTarget::Examples => "examples",
            DylintTarget::Benches => "benches",
            DylintTarget::AllTargets => "all-targets",
        }
    }

    pub fn cargo_flag(self) -> &'static str {
        match self {
            DylintTarget::Lib => "--lib",
            DylintTarget::Bins => "--bins",
            DylintTarget::Tests => "--tests",
            DylintTarget::Examples => "--examples",
            DylintTarget::Benches => "--benches",
            DylintTarget::AllTargets => "--all-targets",
        }
    }

    fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|target| target.name() == name)
    }
}

/// Python lint (Ruff + pyrighter) runs whenever the repo contains Python files
/// (or a root `pyproject.toml`), unless opted out.
#[derive(Debug, Deserialize, Clone, PartialEq, Eq)]
#[serde(untagged)]
pub enum PythonLintSetting {
    Enabled(bool),
    Overrides(Box<PythonLintConfig>),
}

impl Default for PythonLintSetting {
    fn default() -> Self {
        Self::Enabled(true)
    }
}

/// Shell lint (shellcheck) runs when the repo has shell scripts, unless opted out.
#[derive(Debug, Deserialize, Clone, PartialEq, Eq)]
#[serde(untagged)]
pub enum ShellLintSetting {
    Enabled(bool),
    Overrides(ShellLintConfig),
}

impl Default for ShellLintSetting {
    fn default() -> Self {
        Self::Enabled(true)
    }
}

/// `shellcheck-py` pin and minimum severity. The default severity `info`
/// catches what nixpkgs `writeShellApplication` rejects in practice (SC2015).
#[derive(Debug, Deserialize, Clone, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct ShellLintConfig {
    pub version: String,
    pub severity: String,
}

impl Default for ShellLintConfig {
    fn default() -> Self {
        Self {
            version: "0.11.0.1".into(),
            severity: "info".into(),
        }
    }
}

/// Pyrighter type checking runs by default when Python lint is active, unless
/// opted out (`pyrighter = false` or `pyrighter = { mode = "off" }`).
#[derive(Debug, Deserialize, Clone, PartialEq, Eq)]
#[serde(untagged)]
pub enum PyrighterLintSetting {
    Enabled(bool),
    Overrides(Box<PyrighterLintConfig>),
}

impl Default for PyrighterLintSetting {
    fn default() -> Self {
        Self::Enabled(true)
    }
}

#[derive(Debug, Deserialize, Default, Clone, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct PythonLintConfig {
    pub paths: Vec<String>,
    pub ruff: RuffLintConfig,
    pub pyrighter: Option<PyrighterLintSetting>,
    pub basedpyright: Option<BasedpyrightLintConfig>,
}

#[derive(Debug, Deserialize, Default, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum PyrighterSource {
    #[default]
    GithubRelease,
    Pypi,
}

#[derive(Debug, Deserialize, Clone, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct PyrighterLintConfig {
    pub version: String,
    pub source: PyrighterSource,
    pub url: Option<String>,
    pub mode: BasedpyrightMode,
    pub project: Option<PathBuf>,
    pub with: Vec<String>,
}

impl Default for PyrighterLintConfig {
    fn default() -> Self {
        Self {
            version: "0.8.1".into(),
            source: PyrighterSource::GithubRelease,
            url: None,
            mode: BasedpyrightMode::All,
            project: None,
            with: Vec::new(),
        }
    }
}

#[derive(Debug, Deserialize, Clone, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct RuffLintConfig {
    pub version: String,
    pub check: bool,
    pub black: bool,
    pub isort: bool,
}

impl Default for RuffLintConfig {
    fn default() -> Self {
        Self {
            version: "0.12.12".into(),
            check: true,
            black: true,
            isort: true,
        }
    }
}

#[derive(Debug, Deserialize, Clone, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct BasedpyrightLintConfig {
    pub version: String,
    pub mode: BasedpyrightMode,
    pub project: Option<PathBuf>,
    pub with: Vec<String>,
}

#[derive(Debug, Deserialize, Default, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum BasedpyrightMode {
    #[default]
    All,
    Off,
}

impl Default for BasedpyrightLintConfig {
    fn default() -> Self {
        Self {
            version: "1.40.0".into(),
            mode: BasedpyrightMode::All,
            project: None,
            with: Vec::new(),
        }
    }
}

/// A built-in `soldr lint rust` step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LintStep {
    Fmt,
    Clippy,
    Dylint,
    Python,
    Shell,
}

impl LintStep {
    /// Every built-in step, in today's order.
    pub const ALL: [LintStep; 5] = [
        Self::Fmt,
        Self::Clippy,
        Self::Dylint,
        Self::Python,
        Self::Shell,
    ];

    pub fn name(self) -> &'static str {
        match self {
            LintStep::Fmt => "fmt",
            LintStep::Clippy => "clippy",
            LintStep::Dylint => "dylint",
            LintStep::Python => "python",
            LintStep::Shell => "shell",
        }
    }

    fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|step| step.name() == name)
    }
}

/// A validated `[*.metadata.soldr.lint]` table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LintConfig {
    pub steps: Vec<LintStep>,
    pub extra: Vec<Vec<String>>,
    pub dylint_targets: Option<Vec<DylintTarget>>,
    pub clippy_in_dylint: Option<bool>,
    pub python: PythonLintSetting,
    pub shell: ShellLintSetting,
    pub checks: Vec<LintCheckConfig>,
}

impl Default for LintConfig {
    /// No table: today's behavior (every built-in, no extras).
    fn default() -> Self {
        Self {
            steps: LintStep::ALL.to_vec(),
            extra: Vec::new(),
            dylint_targets: None,
            clippy_in_dylint: None,
            python: PythonLintSetting::default(),
            shell: ShellLintSetting::default(),
            checks: Vec::new(),
        }
    }
}

/// Why a `lint` metadata table was rejected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LintConfigError {
    UnknownStep { name: String },
    DuplicateStep { name: String },
    EmptyExtraCommand { index: usize },
    EmptyDylintTargets,
    UnknownDylintTarget { name: String },
    DuplicateDylintTarget { name: String },
    InvalidCheckName { name: String },
    DuplicateCheckName { name: String },
    CheckCollidesWithBuiltin { name: String },
    CheckNeedsExactlyOneCommand { name: String },
    EmptyCheckCommand { name: String },
}

impl std::fmt::Display for LintConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownStep { name } => write!(
                f,
                "lint: unknown step {name:?} in [workspace.metadata.soldr.lint].steps; \
                 expected fmt, clippy, dylint, python, or shell (repo commands belong in `extra`)"
            ),
            Self::DuplicateStep { name } => write!(
                f,
                "lint: step {name:?} is listed twice in [workspace.metadata.soldr.lint].steps"
            ),
            Self::EmptyExtraCommand { index } => write!(
                f,
                "lint: [workspace.metadata.soldr.lint].extra[{index}] names no program; \
                 each entry is [program, args...]"
            ),
            Self::EmptyDylintTargets => write!(
                f,
                "lint: [workspace.metadata.soldr.lint].dylint_targets must not be empty; \
                 omit the key or specify at least one of lib, bins, tests, examples, benches, all-targets"
            ),
            Self::UnknownDylintTarget { name } => write!(
                f,
                "lint: unknown target {name:?} in [workspace.metadata.soldr.lint].dylint_targets; \
                 expected lib, bins, tests, examples, benches, or all-targets"
            ),
            Self::DuplicateDylintTarget { name } => write!(
                f,
                "lint: target {name:?} is listed twice in [workspace.metadata.soldr.lint].dylint_targets"
            ),
            Self::InvalidCheckName { name } => write!(
                f,
                "lint: invalid check name {name:?} in [[workspace.metadata.soldr.lint.check]]; \
                 names must be non-empty lowercase ASCII [a-z0-9-]"
            ),
            Self::DuplicateCheckName { name } => write!(
                f,
                "lint: check {name:?} is declared twice in [[workspace.metadata.soldr.lint.check]]"
            ),
            Self::CheckCollidesWithBuiltin { name } => write!(
                f,
                "lint: check {name:?} collides with built-in step {name:?}"
            ),
            Self::CheckNeedsExactlyOneCommand { name } => write!(
                f,
                "lint: check {name:?} must specify exactly one of `script` or `run`"
            ),
            Self::EmptyCheckCommand { name } => write!(
                f,
                "lint: check {name:?} has an empty `script` or `run` command"
            ),
        }
    }
}

impl std::error::Error for LintConfigError {}

impl From<LintConfigError> for SoldrError {
    fn from(error: LintConfigError) -> Self {
        SoldrError::InvalidConfiguration {
            message: error.to_string(),
        }
    }
}

impl LintMetadata {
    /// Validate at the boundary: unknown or repeated step/target names, empty
    /// `dylint_targets`, and empty `extra` commands are typed errors, never
    /// silently dropped.
    pub fn resolve(&self) -> Result<LintConfig, LintConfigError> {
        let steps = match &self.steps {
            None => LintStep::ALL.to_vec(),
            Some(names) => {
                let mut steps = Vec::with_capacity(names.len());
                for name in names {
                    let step = LintStep::parse(name)
                        .ok_or_else(|| LintConfigError::UnknownStep { name: name.clone() })?;
                    if steps.contains(&step) {
                        return Err(LintConfigError::DuplicateStep { name: name.clone() });
                    }
                    steps.push(step);
                }
                steps
            }
        };
        for (index, command) in self.extra.iter().enumerate() {
            if command
                .first()
                .is_none_or(|program| program.trim().is_empty())
            {
                return Err(LintConfigError::EmptyExtraCommand { index });
            }
        }
        let dylint_targets = match &self.dylint_targets {
            None => None,
            Some(names) => {
                if names.is_empty() {
                    return Err(LintConfigError::EmptyDylintTargets);
                }
                let mut targets = Vec::with_capacity(names.len());
                for name in names {
                    let target = DylintTarget::parse(name).ok_or_else(|| {
                        LintConfigError::UnknownDylintTarget { name: name.clone() }
                    })?;
                    if targets.contains(&target) {
                        return Err(LintConfigError::DuplicateDylintTarget { name: name.clone() });
                    }
                    targets.push(target);
                }
                Some(targets)
            }
        };
        let checks = resolve_lint_checks(&self.check)?;
        Ok(LintConfig {
            steps,
            extra: self.extra.clone(),
            dylint_targets,
            clippy_in_dylint: self.clippy_in_dylint,
            python: self.python.clone(),
            shell: self.shell.clone(),
            checks,
        })
    }
}

fn resolve_lint_checks(
    entries: &[LintCheckMetadata],
) -> Result<Vec<LintCheckConfig>, LintConfigError> {
    let mut checks = Vec::with_capacity(entries.len());
    let mut seen_checks = std::collections::BTreeSet::new();
    for entry in entries {
        if entry.name.is_empty()
            || !entry
                .name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err(LintConfigError::InvalidCheckName {
                name: entry.name.clone(),
            });
        }
        if LintStep::parse(&entry.name).is_some() {
            return Err(LintConfigError::CheckCollidesWithBuiltin {
                name: entry.name.clone(),
            });
        }
        if !seen_checks.insert(entry.name.clone()) {
            return Err(LintConfigError::DuplicateCheckName {
                name: entry.name.clone(),
            });
        }
        let kind = match (&entry.script, &entry.run) {
            (Some(script), None) => {
                if script.trim().is_empty() {
                    return Err(LintConfigError::EmptyCheckCommand {
                        name: entry.name.clone(),
                    });
                }
                LintCheckKind::Script(script.clone())
            }
            (None, Some(run)) => {
                if run.first().is_none_or(|p| p.trim().is_empty()) {
                    return Err(LintConfigError::EmptyCheckCommand {
                        name: entry.name.clone(),
                    });
                }
                LintCheckKind::Run(run.clone())
            }
            _ => {
                return Err(LintConfigError::CheckNeedsExactlyOneCommand {
                    name: entry.name.clone(),
                });
            }
        };
        checks.push(LintCheckConfig {
            name: entry.name.clone(),
            kind,
            args: entry.args.clone(),
            fix_args: entry.fix_args.clone(),
            inputs: entry.inputs.clone(),
        });
    }
    Ok(checks)
}

/// The lint table that applies to `start` (a `Cargo.toml` or a directory to
/// walk up from), plus the directory extras run in -- the manifest's own
/// [`soldr_core::core::WorkspaceRoot`] directory. No manifest or no table means
/// [`LintConfig::default`] and `None`.
pub fn lint_config_from(
    start: &Path,
) -> Result<(LintConfig, Option<soldr_core::core::WorkspaceRoot>), SoldrError> {
    let manifest = if start.is_file() {
        start.to_path_buf()
    } else {
        match find_workspace_or_nearest_cargo_toml(start) {
            Some(path) => path,
            None => return Ok((LintConfig::default(), None)),
        }
    };
    let manifest = std::path::absolute(&manifest).map_err(|source| SoldrError::ManifestRead {
        kind: "Cargo.toml",
        path: manifest.clone(),
        source,
    })?;
    let root = soldr_core::core::WorkspaceRoot::from_manifest_path(&manifest).ok();
    let config = match read_soldr_metadata(&manifest)?.lint {
        Some(table) => table.resolve()?,
        None => LintConfig::default(),
    };
    Ok((config, root))
}

/// Read soldr metadata from the `Cargo.toml` at `path`. Returns the
/// merged `SoldrMetadata` honoring the workspace → package fallback
/// order described in the module docstring.
///
/// **Does not error on missing tables** — returns `Ok(SoldrMetadata
/// { targets: vec![] })` when no `[*.metadata.soldr]` section exists.
/// Callers that need to require the section (e.g. `--target all`)
/// must check `targets.is_empty()` themselves and surface a
/// directive error; that keeps this reader reusable for any future
/// soldr-metadata field that's genuinely optional.
pub fn read_soldr_metadata(cargo_toml_path: &Path) -> Result<SoldrMetadata, SoldrError> {
    // soldr#3378: this reader is now shared by `soldr prepare --target all`
    // and `soldr lint`'s declared-target resolution, so the error text no
    // longer names one specific caller.
    let body =
        std::fs::read_to_string(cargo_toml_path).map_err(|source| SoldrError::ManifestRead {
            kind: "Cargo.toml",
            path: cargo_toml_path.to_path_buf(),
            source,
        })?;
    let parsed: CargoToml = toml::from_str(&body).map_err(|error| SoldrError::ManifestParse {
        kind: "Cargo.toml",
        path: cargo_toml_path.to_path_buf(),
        detail: error.to_string(),
    })?;
    // Workspace takes precedence; package-scoped metadata is fallback
    // for single-crate repos that don't declare a workspace table.
    let workspace_meta = parsed
        .workspace
        .and_then(|w| w.metadata)
        .and_then(|m| m.soldr);
    if let Some(meta) = workspace_meta {
        return Ok(meta);
    }
    let package_meta = parsed
        .package
        .and_then(|p| p.metadata)
        .and_then(|m| m.soldr);
    Ok(package_meta.unwrap_or_default())
}

/// Walk up from `start_dir` looking for the first `Cargo.toml`. Used
/// when `soldr prepare --target all` is invoked from a subdirectory
/// of the repo. Returns `None` if no manifest is found before the
/// filesystem root.
pub fn find_cargo_toml(start_dir: &Path) -> Option<PathBuf> {
    let mut cur = start_dir;
    loop {
        let candidate = cur.join("Cargo.toml");
        if candidate.is_file() {
            return Some(candidate);
        }
        cur = cur.parent()?;
    }
}

/// Walk up from `start_dir` looking for the enclosing workspace `Cargo.toml`
/// (the first ancestor declaring `[workspace]`), falling back to the nearest
/// `Cargo.toml` for single-crate repositories (soldr#5115).
pub fn find_workspace_or_nearest_cargo_toml(start_dir: &Path) -> Option<PathBuf> {
    let mut cur = start_dir;
    let mut nearest: Option<PathBuf> = None;
    loop {
        let candidate = cur.join("Cargo.toml");
        if candidate.is_file() {
            if nearest.is_none() {
                nearest = Some(candidate.clone());
            }
            if let Ok(body) = std::fs::read_to_string(&candidate) {
                if toml::from_str::<CargoToml>(&body)
                    .ok()
                    .and_then(|parsed| parsed.workspace)
                    .is_some()
                {
                    return Some(candidate);
                }
            }
        }
        match cur.parent() {
            Some(parent) => cur = parent,
            None => return nearest,
        }
    }
}

/// Read the declared cross-target marker list for `soldr lint` (soldr#3378):
/// `[workspace.metadata.soldr].targets` (package fallback), starting from
/// `start` — either a `Cargo.toml` file directly (so a caller can honor an
/// explicit `--manifest-path`) or a directory to walk up from via
/// [`find_cargo_toml`].
///
/// Unlike [`resolve_all_targets`], this returns an **empty** list — never
/// soldr's compiled-in canonical target list — when nothing is declared or no
/// manifest is found. `soldr prepare --target all` needs *something* to
/// build for and falls back to the canonical list; `soldr lint` reads
/// "nothing declared" as "keep today's host-only behaviour", so a silent
/// canonical-list fallback here would turn on cross-target Clippy for every
/// workspace, declared or not.
pub fn declared_targets_from(start: &Path) -> Result<Vec<String>, SoldrError> {
    let manifest = if start.is_file() {
        start.to_path_buf()
    } else {
        match find_workspace_or_nearest_cargo_toml(start) {
            Some(path) => path,
            None => return Ok(Vec::new()),
        }
    };
    Ok(read_soldr_metadata(&manifest)?.targets)
}

/// Whether any Cargo manifest from `start_dir` through its ancestor chain
/// opts into handing off local soldr invocations to a newer global binary.
///
/// Walking the full chain matters when the command starts in a workspace
/// member: its nearest manifest usually has package metadata while the policy
/// belongs to the root's `[workspace.metadata.soldr]` table.
pub fn prefer_newer_global_from(start_dir: &Path) -> bool {
    let mut current = start_dir;
    loop {
        let candidate = current.join("Cargo.toml");
        if candidate.is_file()
            && read_soldr_metadata(&candidate)
                .map(|metadata| metadata.prefer_newer_global)
                .unwrap_or(false)
        {
            return true;
        }
        match current.parent() {
            Some(parent) => current = parent,
            None => return false,
        }
    }
}

/// Best-effort current-directory wrapper around [`prefer_newer_global_from`].
/// An unreadable working directory simply leaves the opt-in policy disabled.
pub fn prefer_newer_global_from_cwd() -> bool {
    std::env::current_dir()
        .ok()
        .is_some_and(|cwd| prefer_newer_global_from(&cwd))
}

/// Resolve `--target all` to the explicit target list.
///
/// Resolution order (soldr#937 — containerized image-build needs a
/// no-workspace fallback):
///
/// 1. Walk up from the current working directory; on the first
///    `Cargo.toml` found, return `[*.metadata.soldr].targets` if the
///    section is present **and non-empty**.
/// 2. Otherwise fall back to [`crate::core::canonical_targets`] —
///    soldr's compiled-in canonical target list. Prints a one-line stderr
///    notice so the fallback is visible in container build logs.
///
/// The fallback path is what makes `soldr prepare --target all`
/// work inside `examples/docker-cross-all/Dockerfile` where the
/// soldr source isn't mounted — no need for the explicit
/// comma-separated 8-triple form the Dockerfile used to ship.
pub fn resolve_all_targets() -> Result<Vec<String>, SoldrError> {
    let cwd = std::env::current_dir()?;

    if let Some(manifest) = find_workspace_or_nearest_cargo_toml(&cwd) {
        let meta = read_soldr_metadata(&manifest)?;
        if !meta.targets.is_empty() {
            return Ok(meta.targets);
        }
        eprintln!(
            "soldr prepare --target all: `{}` declares no \
             `[workspace.metadata.soldr].targets` — falling back to soldr's \
             compiled-in canonical target list (soldr#937).",
            manifest.display()
        );
    } else {
        eprintln!(
            "soldr prepare --target all: no Cargo.toml under `{}` — \
             falling back to soldr's compiled-in canonical target list (soldr#937).",
            cwd.display()
        );
    }

    Ok(crate::core::canonical_targets()
        .iter()
        .map(|s| (*s).to_string())
        .collect())
}

#[cfg(test)]
#[path = "cargo_metadata_soldr_tests.rs"]
mod tests;
