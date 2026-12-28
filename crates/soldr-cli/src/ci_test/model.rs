//! Frozen data model for `soldr ci-test` (soldr#2867).
//!
//! The plan is deliberately a value, rather than an ad-hoc set of argv
//! builders.  CI may change how it schedules this DAG, but a host-validation
//! invocation must continue to name the same compiler domains and stages.

use serde::Serialize;

// Version 4 adds an explicit target, compile-only mode, and an archive path.
// Unset Cargo/Soldr job limits remain JSON null: ci-test leaves them untouched
// and the canonical Cargo/daemon schedulers retain ownership of concurrency.
// Version 5 (soldr#2885) adds `test_admission`: an unset NEXTEST_TEST_THREADS
// is measured from CPUs and available memory instead of frozen at one, so the
// same `resource_limits.nextest_test_threads` value can now differ by host and
// the plan carries the measurements it came from.
pub(crate) const PLAN_SCHEMA_VERSION: u32 = 6;

pub(crate) use crate::core::OutputFormat;

/// Modular execution stage group for `soldr ci-test --stage <group>` (soldr#5688).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum CiTestStageGroup {
    Lint,
    Compile,
    UnitTests,
    IntegrationTests,
    Policy,
}

impl CiTestStageGroup {
    #[cfg(test)]
    pub(crate) const ALL: [Self; 5] = [
        Self::Lint,
        Self::Compile,
        Self::UnitTests,
        Self::IntegrationTests,
        Self::Policy,
    ];

    pub(crate) fn parse(raw: &str) -> Option<Self> {
        match raw {
            "lint" => Some(Self::Lint),
            "compile" => Some(Self::Compile),
            "unit-tests" => Some(Self::UnitTests),
            "integration-tests" => Some(Self::IntegrationTests),
            "policy" => Some(Self::Policy),
            _ => None,
        }
    }

    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Lint => "lint",
            Self::Compile => "compile",
            Self::UnitTests => "unit-tests",
            Self::IntegrationTests => "integration-tests",
            Self::Policy => "policy",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Scope {
    pub(crate) packages: Vec<String>,
    pub(crate) exclude: Vec<String>,
    pub(crate) features: Vec<String>,
    pub(crate) all_features: bool,
    pub(crate) no_default_features: bool,
    /// Nextest filter expressions passed via `-E` / `--filter-expr` (soldr#4811).
    pub(crate) filter_exprs: Vec<String>,
    /// Positional test name filters passed to Nextest (soldr#4811).
    pub(crate) test_names: Vec<String>,
    /// Extra Nextest arguments passed after `--` (soldr#4811).
    pub(crate) passthrough: Vec<String>,
}

impl Scope {
    pub(crate) fn cargo_args(&self) -> Vec<String> {
        let mut args = Vec::new();
        for package in &self.packages {
            args.extend(["--package".into(), package.clone()]);
        }
        for package in &self.exclude {
            args.extend(["--exclude".into(), package.clone()]);
        }
        if !self.features.is_empty() {
            args.extend(["--features".into(), self.features.join(",")]);
        }
        if self.all_features {
            args.push("--all-features".into());
        }
        if self.no_default_features {
            args.push("--no-default-features".into());
        }
        args
    }

    /// Feature flags only (`--features`, `--all-features`, `--no-default-features`),
    /// used for single-package unit targets such as `soldr-cli --test guards`.
    pub(crate) fn feature_args(&self) -> Vec<String> {
        let mut args = Vec::new();
        if !self.features.is_empty() {
            args.extend(["--features".into(), self.features.join(",")]);
        }
        if self.all_features {
            args.push("--all-features".into());
        }
        if self.no_default_features {
            args.push("--no-default-features".into());
        }
        args
    }

    /// True when this workspace carries `crates/soldr-cli/tests/guards/main.rs`
    /// and the current package/exclude selection includes `soldr-cli`.
    pub(crate) fn include_guards_target(&self, workspace_root: &std::path::Path) -> bool {
        if !workspace_root
            .join("crates/soldr-cli/tests/guards/main.rs")
            .is_file()
        {
            return false;
        }
        if self.exclude.iter().any(|pkg| pkg == "soldr-cli") {
            return false;
        }
        self.packages.is_empty() || self.packages.iter().any(|pkg| pkg == "soldr-cli")
    }

    /// True when the caller narrowed execution to a specific test subset
    /// (`-E`/`--filter-expr`, positional test filter, or `-- <args>`).
    pub(crate) fn has_test_filter(&self) -> bool {
        !self.filter_exprs.is_empty() || !self.test_names.is_empty() || !self.passthrough.is_empty()
    }

    /// Nextest-only filter arguments forwarded to the `nextest` run stage.
    pub(crate) fn nextest_filter_args(&self) -> Vec<String> {
        let mut args = Vec::new();
        for expr in &self.filter_exprs {
            args.extend(["-E".into(), expr.clone()]);
        }
        args.extend(self.test_names.iter().cloned());
        if !self.passthrough.is_empty() {
            args.push("--".into());
            args.extend(self.passthrough.iter().cloned());
        }
        args
    }
}

/// Nextest profile selection mode for `--stage integration-tests` (soldr#5688).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum NextestProfileMode {
    /// Use `[profile.ci]` under `GITHUB_ACTIONS=true`, `[profile.default]` locally.
    #[default]
    Auto,
    /// Explicitly select `[profile.ci]` (`--ci-profile`).
    Ci,
}

impl NextestProfileMode {
    pub(crate) fn profile_name(self) -> &'static str {
        match self {
            Self::Ci => "ci",
            Self::Auto if crate::core::foreign_flag("GITHUB_ACTIONS") => "ci",
            Self::Auto => "default",
        }
    }

    /// True when compact CI output is active (`--ci-profile` or `GITHUB_ACTIONS=true`).
    pub(crate) fn is_ci(self) -> bool {
        self.profile_name() == "ci"
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Invocation {
    pub(crate) explain: bool,
    pub(crate) format: OutputFormat,
    pub(crate) scope: Scope,
    pub(crate) requested_target: Option<String>,
    pub(crate) no_run: bool,
    pub(crate) skip_attested_lint: bool,
    pub(crate) stage: Option<CiTestStageGroup>,
    pub(crate) nextest_profile: NextestProfileMode,
}

#[derive(Debug, Serialize)]
pub(crate) struct CiTestPlan {
    pub(crate) schema_version: u32,
    pub(crate) command: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) stage: Option<CiTestStageGroup>,
    pub(crate) workspace_root: String,
    pub(crate) workspace_metadata: WorkspaceMetadata,
    pub(crate) host_triple: crate::core::TargetSpec,
    pub(crate) target_triple: crate::core::TargetSpec,
    pub(crate) no_run: bool,
    pub(crate) skip_attested_lint: bool,
    pub(crate) archive_file: Option<String>,
    pub(crate) scope: PlanScope,
    pub(crate) domains: Vec<CompileDomain>,
    pub(crate) stages: Vec<Stage>,
    pub(crate) subsumed_steps: Vec<SubsumedStep>,
    pub(crate) cook: CookDecision,
    pub(crate) resource_limits: ResourceLimits,
    /// How `resource_limits.nextest_test_threads` was chosen, the memory
    /// envelope it was measured against, and the run-time pressure marks and
    /// per-test ceiling Nextest execution enforces (soldr#2885).
    pub(crate) test_admission: super::test_admission::TestAdmission,
    /// Integration-test *link targets* in the workspace, and the count above
    /// which planning shouts (soldr#2936).
    ///
    /// Additive fields on schema v1: a v1 consumer reads the payload it always
    /// read, so the version does not move. They are on the plan rather than
    /// computed by the renderer because the census is a planning observation —
    /// `--explain-plan --format json` has to report the same number the
    /// warning was derived from.
    pub(crate) test_target_count: u64,
    pub(crate) test_target_warn_threshold: u64,
    pub(crate) dylint_target_trees: DylintTargetTrees,
    /// Planned compiler execution groups by compile domain. Cargo remains the
    /// freshness authority, so explain mode cannot invent outcomes.
    pub(crate) compiler_execution_groups: Vec<CompilerExecutionGroup>,
    pub(crate) observability: Observability,
}

#[derive(Debug, Default, Serialize)]
pub(crate) struct PlanScope {
    pub(crate) packages: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) exclude: Vec<String>,
    pub(crate) features: Vec<String>,
    pub(crate) all_features: bool,
    pub(crate) no_default_features: bool,
}

#[derive(Debug, Serialize)]
pub(crate) struct WorkspaceMetadata {
    pub(crate) manifest_path: String,
    pub(crate) lockfile_path: String,
    pub(crate) cargo_config: Vec<String>,
    pub(crate) fingerprint: String,
}

#[derive(Debug, Serialize)]
pub(crate) struct DylintTargetTrees {
    pub(crate) libraries: String,
    pub(crate) analysis: String,
    pub(crate) tests: String,
}

#[derive(Debug, Serialize)]
pub(crate) struct CompileDomain {
    pub(crate) id: &'static str,
    pub(crate) family: &'static str,
    pub(crate) toolchain: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) compiler_release: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) compiler_commit: Option<String>,
    pub(crate) target_triple: crate::core::TargetSpec,
    pub(crate) target_directory: String,
    pub(crate) profile: &'static str,
    pub(crate) rustflags: Option<String>,
    pub(crate) cargo_config: Vec<String>,
    pub(crate) wrapper_identity: String,
}

#[derive(Debug, Serialize)]
pub(crate) struct Stage {
    pub(crate) name: String,
    pub(crate) domain: &'static str,
    pub(crate) kind: crate::core::CiTestStage,
    pub(crate) command: Vec<String>,
    pub(crate) working_directory: String,
    pub(crate) depends_on: Vec<String>,
    pub(crate) concurrency_group: Option<&'static str>,
    /// Whether the planned stage command builds its own Cargo graph. This does
    /// not classify compiler fixtures intentionally launched by test bodies.
    pub(crate) executes_compiler: bool,
    pub(crate) metrics: StageMetrics,
}

/// Explain mode describes the metrics slots without fabricating Cargo's
/// freshness or zccache observations. Execution fills the human diagnostics
/// as stages finish; persisted metrics are deliberately out of scope here.
#[derive(Debug, Serialize)]
pub(crate) struct StageMetrics {
    pub(crate) wall_time_ms: Option<u64>,
    pub(crate) bytes: Option<u64>,
    pub(crate) zccache_counters: Option<String>,
}

#[derive(Debug, Serialize)]
pub(crate) struct SubsumedStep {
    pub(crate) name: &'static str,
    pub(crate) subsumed_by: &'static str,
    pub(crate) reason: &'static str,
}

#[derive(Debug, Serialize)]
pub(crate) struct CookDecision {
    pub(crate) action: &'static str,
    pub(crate) reason: &'static str,
}

#[derive(Debug, Serialize)]
pub(crate) struct ResourceLimits {
    /// Exact inherited value, or null when ci-test must not stamp the child.
    pub(crate) cargo_build_jobs: Option<String>,
    /// Exact inherited value, or null when ci-test must not stamp the child.
    pub(crate) soldr_jobs: Option<String>,
    pub(crate) nextest_test_threads: Option<String>,
}

#[derive(Debug, Serialize)]
pub(crate) struct CompilerExecutionGroup {
    pub(crate) id: &'static str,
    pub(crate) domain: &'static str,
    pub(crate) stages: Vec<String>,
    pub(crate) fresh_dirty: &'static str,
}

#[derive(Debug, Serialize)]
pub(crate) struct Observability {
    pub(crate) freshness_authority: &'static str,
    pub(crate) zccache_counters: &'static str,
    pub(crate) stage_wall_time: &'static str,
    pub(crate) stage_bytes: &'static str,
}
