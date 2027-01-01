//! The two chains `execute.rs` supervises side by side: the serial Dylint
//! branch, and the peer chain whose per-stage hooks scope Nextest
//! execution's lease and memory monitor (soldr#3446).

use super::*;

pub(super) fn tree_populated(path: &std::path::Path) -> bool {
    std::fs::read_dir(path)
        .map(|mut entries| entries.next().is_some())
        .unwrap_or(false)
}

pub(super) fn verify_target_tree_impl(label: &str, directory: &str) -> Result<(), SoldrError> {
    let path = std::path::Path::new(directory);
    if tree_populated(path) {
        return Ok(());
    }
    Err(SoldrError::Other(format!(
        "soldr ci-test: {label} target tree was not populated at {}; refusing to continue with a different target domain",
        path.display()
    )))
}

pub(super) fn verify_dylint_test_targets_impl(plan: &CiTestPlan) -> Result<(), SoldrError> {
    let shared = std::path::Path::new(&plan.dylint_target_trees.tests);
    // Legacy Cargo layout keeps dependency artifacts in `debug/deps`; the
    // build-dir layout the pinned nightly uses keeps them under `debug/build`.
    let debug = shared.join("debug");
    let deps = ["deps", "build"]
        .into_iter()
        .map(|leaf| debug.join(leaf))
        .find(|dir| tree_populated(dir))
        .unwrap_or_else(|| debug.join("deps"));
    verify_target_tree("Dylint UI-test dependencies", &deps.display().to_string())?;

    let dylints = std::path::Path::new(&plan.workspace_root).join("dylints");
    let entries = std::fs::read_dir(&dylints).map_err(|error| {
        SoldrError::Other(format!(
            "soldr ci-test: cannot inspect {}: {error}",
            dylints.display()
        ))
    })?;
    for entry in entries {
        let local_target = entry?.path().join("target");
        let offenders = super::super::dylint_target_guard::material_artifacts(
            &local_target,
            super::super::dylint_target_guard::MATERIAL_ARTIFACT_LIST_LIMIT,
        )?;
        if !offenders.is_empty() {
            // Name what was found, not just where: the writer is whichever
            // nested tool produced these paths, and that is the only lead a
            // reader of a CI log has (the tree is gone with the runner).
            let listing = offenders
                .iter()
                .map(|(path, bytes)| {
                    format!(
                        "\n    {} ({bytes} bytes)",
                        path.strip_prefix(&local_target).unwrap_or(path).display()
                    )
                })
                .collect::<String>();
            let limit = super::super::dylint_target_guard::MATERIAL_ARTIFACT_LIST_LIMIT;
            let more = if offenders.len() >= limit {
                format!("\n    ... (first {limit} shown)")
            } else {
                String::new()
            };
            return Err(SoldrError::Other(format!(
                "soldr ci-test: Dylint UI tests created compiler artifacts in {}; the suites must use {}. Found:{listing}{more}",
                local_target.display(),
                shared.display()
            )));
        }
    }
    Ok(())
}

pub(super) trait DylintBranchVerifier {
    fn libraries_complete(&self) -> Result<(), SoldrError>;
    fn analysis_complete(&self) -> Result<(), SoldrError>;
    fn ui_tests_complete(&self) -> Result<(), SoldrError>;
}

pub(super) struct PlanDylintVerifier<'a> {
    pub(super) plan: &'a CiTestPlan,
    pub(super) report_path: &'a std::path::Path,
}

impl DylintBranchVerifier for PlanDylintVerifier<'_> {
    fn libraries_complete(&self) -> Result<(), SoldrError> {
        verify_target_tree("Dylint library", &self.plan.dylint_target_trees.libraries)
    }

    fn analysis_complete(&self) -> Result<(), SoldrError> {
        // soldr#5393: when `dylint-workspace` took a passing verdict hit, the
        // front door returned before launching cargo-dylint so the analysis
        // target tree was never populated. Non-replayed runs still fail closed.
        if crate::verdict::gate::stage_replayed_verdict(
            self.report_path,
            "dylint-workspace",
            "dylint",
        ) {
            eprintln!(
                "soldr ci-test: Dylint analysis target-tree check skipped (dylint-workspace replayed a passing verdict)"
            );
            return Ok(());
        }
        verify_target_tree("Dylint analysis", &self.plan.dylint_target_trees.analysis)
    }

    fn ui_tests_complete(&self) -> Result<(), SoldrError> {
        verify_dylint_test_targets(self.plan)
    }
}

#[derive(Clone, Copy)]
pub(super) enum DylintPhase {
    Library(usize),
    Cook(usize),
    Workspace,
    UiTest(usize),
    Complete,
}

pub(super) struct DylintBranch<'a> {
    pub(super) libraries: Vec<&'a Stage>,
    /// soldr#3460: the UI tests' dependency-layer cooks, between the
    /// libraries and the workspace analysis. Empty on the compile-only path.
    pub(super) cooks: Vec<&'a Stage>,
    pub(super) workspace: Option<&'a Stage>,
    pub(super) ui_tests: Vec<&'a Stage>,
    pub(super) phase: DylintPhase,
    /// Every `dylint-library-*` stage exited successfully in this run, so the
    /// library marker may record them (`dylint_library_marker::finish`).
    pub(super) libraries_built: bool,
}

impl<'a> DylintBranch<'a> {
    pub(super) fn from_plan(plan: &'a CiTestPlan) -> Result<Self, SoldrError> {
        let ui_tests: Vec<_> = plan
            .stages
            .iter()
            .filter(|stage| stage.name.starts_with("dylint-test-"))
            .collect();
        Self::new(ui_tests)
    }

    pub(super) fn compilation(
        libraries: Vec<&'a Stage>,
        workspace: &'a Stage,
    ) -> Result<Self, SoldrError> {
        if libraries.is_empty() {
            return Err(SoldrError::Other(
                "soldr ci-test: parallel Dylint compilation branch has no libraries".into(),
            ));
        }
        Ok(Self {
            libraries,
            cooks: Vec::new(),
            workspace: Some(workspace),
            ui_tests: Vec::new(),
            phase: DylintPhase::Library(0),
            libraries_built: false,
        })
    }

    /// The whole serial Dylint branch -- libraries, UI-test dependency cooks,
    /// workspace analysis, then UI tests -- supervised as one chain beside
    /// Nextest (soldr#3446, soldr#3460).
    pub(super) fn full_from_plan(
        plan: &'a CiTestPlan,
        skip_libraries: bool,
        verifier: &impl DylintBranchVerifier,
    ) -> Result<Self, SoldrError> {
        let mut branch = Self::compilation_from_plan(plan, skip_libraries, verifier)?;
        branch.ui_tests = Self::from_plan(plan)?.ui_tests;
        branch.set_cooks(
            plan.stages
                .iter()
                .filter(|stage| stage.name.starts_with("dylint-cook-"))
                .collect(),
        );
        Ok(branch)
    }

    /// Installs the cook stages. A branch already fast-forwarded past its
    /// libraries (soldr#2349's marker skip) starts at the first cook.
    pub(super) fn set_cooks(&mut self, cooks: Vec<&'a Stage>) {
        self.cooks = cooks;
        if matches!(self.phase, DylintPhase::Workspace) && !self.cooks.is_empty() {
            self.phase = DylintPhase::Cook(0);
        }
    }

    fn after_libraries(&self) -> DylintPhase {
        if self.cooks.is_empty() {
            DylintPhase::Workspace
        } else {
            DylintPhase::Cook(0)
        }
    }

    /// `skip_libraries` (soldr#2349) fast-forwards to `Workspace`, skipping
    /// the lint library build stage; `libraries_complete()` still runs
    /// eagerly as a safety net against the tree being wiped meanwhile.
    pub(super) fn compilation_from_plan(
        plan: &'a CiTestPlan,
        skip_libraries: bool,
        verifier: &impl DylintBranchVerifier,
    ) -> Result<Self, SoldrError> {
        let libraries = plan
            .stages
            .iter()
            .filter(|stage| stage.name.starts_with("dylint-library-"))
            .collect();
        let mut branch = Self::compilation(libraries, stage_named(plan, "dylint-workspace")?)?;
        if skip_libraries {
            let names: Vec<&str> = branch.libraries.iter().map(|s| s.name.as_str()).collect();
            dylint_library_marker::announce_skip(&names);
            verifier.libraries_complete()?;
            branch.phase = DylintPhase::Workspace;
        }
        Ok(branch)
    }

    pub(super) fn new(ui_tests: Vec<&'a Stage>) -> Result<Self, SoldrError> {
        if ui_tests.is_empty() {
            return Err(SoldrError::Other(
                "soldr ci-test: parallel Dylint UI-test branch is empty".into(),
            ));
        }
        Ok(Self {
            libraries: Vec::new(),
            cooks: Vec::new(),
            workspace: None,
            ui_tests,
            phase: DylintPhase::UiTest(0),
            libraries_built: false,
        })
    }

    pub(super) fn current(&self) -> Option<&'a Stage> {
        match self.phase {
            DylintPhase::Library(index) => self.libraries.get(index).copied(),
            DylintPhase::Cook(index) => self.cooks.get(index).copied(),
            DylintPhase::Workspace => self.workspace,
            DylintPhase::UiTest(index) => self.ui_tests.get(index).copied(),
            DylintPhase::Complete => None,
        }
    }

    pub(super) fn advance(
        &mut self,
        verifier: &impl DylintBranchVerifier,
    ) -> Result<Option<&'a Stage>, SoldrError> {
        match self.phase {
            DylintPhase::Library(index) if index + 1 < self.libraries.len() => {
                self.phase = DylintPhase::Library(index + 1);
            }
            DylintPhase::Library(_) => {
                verifier.libraries_complete()?;
                self.libraries_built = true;
                self.phase = self.after_libraries();
            }
            DylintPhase::Cook(index) if index + 1 < self.cooks.len() => {
                self.phase = DylintPhase::Cook(index + 1);
            }
            DylintPhase::Cook(_) => {
                self.phase = DylintPhase::Workspace;
            }
            DylintPhase::Workspace => {
                verifier.analysis_complete()?;
                self.phase = if self.ui_tests.is_empty() {
                    DylintPhase::Complete
                } else {
                    DylintPhase::UiTest(0)
                };
            }
            DylintPhase::UiTest(index) if index + 1 < self.ui_tests.len() => {
                self.phase = DylintPhase::UiTest(index + 1);
            }
            DylintPhase::UiTest(_) => {
                verifier.ui_tests_complete()?;
                self.phase = DylintPhase::Complete;
            }
            DylintPhase::Complete => {}
        }
        Ok(self.current())
    }
}

/// Per-stage lifecycle hooks for the peer chain supervised beside Dylint.
///
/// `before_spawn` runs immediately before a peer stage starts and may refuse
/// it; `after_exit` runs once that stage has exited. Resources scoped to one
/// stage (Nextest execution's resident lease and memory monitor) attach here
/// so they cover exactly that stage's lifetime, not the whole chain's.
pub(super) trait PeerStageHooks {
    fn before_spawn(&mut self, stage: &Stage) -> Result<(), SoldrError>;
    fn after_exit(&mut self, stage: &Stage);
}

pub(super) struct NoPeerHooks;

impl PeerStageHooks for NoPeerHooks {
    fn before_spawn(&mut self, _stage: &Stage) -> Result<(), SoldrError> {
        Ok(())
    }

    fn after_exit(&mut self, _stage: &Stage) {}
}

/// Attaches Nextest EXECUTION's stage-scoped resources to the `nextest`
/// stage of the peer chain: soldr#2885's memory monitor, which the wrapper
/// around each Unix test obeys, and soldr#2878's daemon resident-capacity
/// lease. Both start immediately before that stage spawns and end the moment
/// it exits, so `nextest-compile` never holds either.
pub(super) struct NextestExecutionHooks<'f, C: nextest_resident_lease::ResidentLeaseController> {
    pub(super) admission: &'f super::super::test_pressure::NextestAdmission,
    pub(super) lease_controller: C,
    pub(super) lease: Option<Option<C::Lease>>,
    pub(super) pressure: Option<super::super::test_pressure::PressureMonitor>,
}

impl<C: nextest_resident_lease::ResidentLeaseController> PeerStageHooks
    for NextestExecutionHooks<'_, C>
{
    fn before_spawn(&mut self, stage: &Stage) -> Result<(), SoldrError> {
        if !is_test_execution_stage(stage) {
            return Ok(());
        }
        self.pressure = Some(self.admission.start()?);
        self.lease = nextest_resident_lease::acquire_for_stage(&self.lease_controller, &stage.name);
        Ok(())
    }

    fn after_exit(&mut self, stage: &Stage) {
        if !is_test_execution_stage(stage) {
            return;
        }
        if let Some(lease) = self.lease.take() {
            self.lease_controller.release(lease);
        }
        if let Some(pressure) = self.pressure.take() {
            pressure.finish();
        }
    }
}

/// Run a single stage bracketed by `PeerStageHooks::before_spawn` and
/// `after_exit`. Used by `--skip-attested-lint` so `nextest` keeps the exact
/// same resident lease and memory-pressure monitor as the full dual-branch DAG.
pub(super) async fn run_stage_with_hooks(
    spawner: &impl StageSpawner,
    stage: &Stage,
    hooks: &mut impl PeerStageHooks,
) -> Result<i32, SoldrError> {
    if let Err(error) = hooks.before_spawn(stage) {
        hooks.after_exit(stage);
        return Err(error);
    }
    let started = Instant::now();
    let result = run_stage_group(spawner, &[stage]).await;
    hooks.after_exit(stage);
    let code = result?;
    let elapsed_ms = started.elapsed().as_millis() as u64;
    spawner.record_stage_outcome(&stage.name, elapsed_ms, code);
    eprintln!(
        "soldr ci-test: stage `{}` completed in {} ms",
        stage.name, elapsed_ms
    );
    Ok(code)
}

/// Execute a `--skip-attested-lint` plan (soldr#5441): run the parallel policy
/// preflight (`cargo-deny-bans`, `cargo-audit`, `cargo-machete`) first so
/// advisory/ban failures short-circuit before `nextest-compile`, then compile
/// and run `nextest` under `NextestExecutionHooks` (or `nextest-archive` when
/// `--no-run`).
pub(super) async fn run_skip_attested_lint(
    factory: &StageCommandFactory,
    plan: &CiTestPlan,
) -> Result<i32, SoldrError> {
    let policy_prefetch = super::super::policy_prefetch::PolicyPrefetch::start(&plan.stages);
    eprintln!(
        "soldr ci-test: skipping already-attested lint stages (--skip-attested-lint); running policy preflight before nextest-compile"
    );
    policy_prefetch.join().await;
    let mut hooks = NextestExecutionHooks {
        admission: &factory.nextest_admission,
        lease_controller: nextest_resident_lease::DaemonResidentLeaseController {
            permits: nextest_resident_lease::NEXTEST_RESIDENT_LEASE_PERMITS,
            enabled: factory.policy.cache_enabled(),
        },
        lease: None,
        pressure: None,
    };
    run_skip_attested_lint_stages(factory, plan, &mut hooks).await
}

/// Core stage sequence for `--skip-attested-lint`, split out so unit tests can
/// drive it directly with fixture spawners and hooks.
pub(super) async fn run_skip_attested_lint_stages(
    spawner: &impl StageSpawner,
    plan: &CiTestPlan,
    hooks: &mut impl PeerStageHooks,
) -> Result<i32, SoldrError> {
    let policy = run_group(spawner, plan, &super::super::plan::POLICY_STAGES).await?;
    if let Some(failure) = failure_code(policy) {
        return Ok(failure);
    }
    let compile = run_group(spawner, plan, &["nextest-compile"]).await?;
    if let Some(failure) = failure_code(compile) {
        return Ok(failure);
    }
    if plan.no_run {
        let archive_file =
            plan.archive_file
                .as_ref()
                .ok_or_else(|| SoldrError::InvalidConfiguration {
                    message: "soldr ci-test: compile-only plan has no archive path".into(),
                })?;
        let parent = std::path::Path::new(archive_file).parent().ok_or_else(|| {
            SoldrError::InvalidConfiguration {
                message: "soldr ci-test: archive path has no parent directory".into(),
            }
        })?;
        std::fs::create_dir_all(parent)?;
        let archive = run_group(spawner, plan, &["nextest-archive"]).await?;
        if let Some(failure) = failure_code(archive) {
            return Ok(failure);
        }
        if !std::fs::metadata(archive_file)
            .is_ok_and(|metadata| metadata.is_file() && metadata.len() > 0)
        {
            return Err(SoldrError::Archive(format!(
                "soldr ci-test: Nextest archive stage succeeded without a non-empty archive at {archive_file}"
            )));
        }
        println!("soldr ci-test: archive: {archive_file}");
        Ok(0)
    } else {
        run_stage_with_hooks(spawner, stage_named(plan, "nextest")?, hooks).await
    }
}

/// Execute a single modular `--stage <group>` plan (soldr#5688).
pub(super) async fn run_stage_group_mode(
    factory: &mut StageCommandFactory,
    plan: &CiTestPlan,
    stage_group: CiTestStageGroup,
) -> Result<i32, SoldrError> {
    match stage_group {
        CiTestStageGroup::Lint => run_stage_lint(factory, plan).await,
        CiTestStageGroup::Compile => run_stage_compile(factory, plan).await,
        CiTestStageGroup::UnitTests => run_stage_unit_tests(factory, plan).await,
        CiTestStageGroup::IntegrationTests | CiTestStageGroup::Tests => {
            run_stage_integration_tests(factory, plan).await
        }
        CiTestStageGroup::Policy => run_stage_policy(factory, plan).await,
    }
}

/// The `clippy` stage, for a plan that has one.
pub(super) async fn run_separate_clippy(
    spawner: &impl StageSpawner,
    plan: &CiTestPlan,
    pass: ClippyPass,
) -> Result<i32, SoldrError> {
    match pass {
        ClippyPass::Separate => run_group(spawner, plan, &["clippy"]).await,
        ClippyPass::InDylint => Ok(0),
    }
}

/// The lint library and then the analysis that also runs Clippy.
pub(super) async fn run_combined_analysis(
    factory: &StageCommandFactory,
    plan: &CiTestPlan,
    skip_libraries: bool,
) -> Result<i32, SoldrError> {
    let verifier = PlanDylintVerifier {
        plan,
        report_path: &factory.ci_test_report_path,
    };
    let mut branch = DylintBranch::compilation_from_plan(plan, skip_libraries, &verifier)?;
    run_dylint_stages(factory, &mut branch, &verifier).await
}

/// Run a Dylint branch one stage after another, up to the first failure.
pub(super) async fn run_dylint_stages(
    spawner: &impl StageSpawner,
    branch: &mut DylintBranch<'_>,
    verifier: &impl DylintBranchVerifier,
) -> Result<i32, SoldrError> {
    while let Some(stage) = branch.current() {
        let started = Instant::now();
        let code = run_stage_group(spawner, &[stage]).await?;
        let elapsed_ms = started.elapsed().as_millis() as u64;
        spawner.record_stage_outcome(&stage.name, elapsed_ms, code);
        eprintln!(
            "soldr ci-test: stage `{}` completed in {} ms",
            stage.name, elapsed_ms
        );
        if failure_code(code).is_some() {
            return Ok(code);
        }
        let _ = branch.advance(verifier)?;
    }
    Ok(0)
}

async fn run_stage_lint(
    factory: &mut StageCommandFactory,
    plan: &CiTestPlan,
) -> Result<i32, SoldrError> {
    let preflight = run_group(factory, plan, &["rustfmt", "lint-ci"]).await?;
    if let Some(failure) = failure_code(preflight) {
        return Ok(failure);
    }
    let dylint_plan = factory
        .dylint
        .clone()
        .ok_or_else(|| SoldrError::InvalidConfiguration {
            message: "soldr ci-test: missing Dylint toolchain plan".into(),
        })?;
    let preparing = kernal_api::rt::tokio::spawn(prepare_dylint(dylint_plan));
    let clippy = run_separate_clippy(factory, plan, clippy_pass_of(&plan.stages)).await;
    let prepared = preparing
        .await
        .map_err(|error| SoldrError::InvalidConfiguration {
            message: format!("soldr ci-test: Dylint preparation task failed: {error}"),
        })?;
    if let Some(failure) = failure_code(clippy?) {
        return Ok(failure);
    }
    factory.apply_prepared_dylint(prepared?);
    let dylint_ref = factory
        .dylint
        .as_ref()
        .ok_or_else(|| SoldrError::InvalidConfiguration {
            message: "soldr ci-test: missing prepared Dylint toolchain plan".into(),
        })?;
    let library_decision = dylint_library_marker::decide(plan, dylint_ref)?;
    let verifier = PlanDylintVerifier {
        plan,
        report_path: &factory.ci_test_report_path,
    };
    let mut branch = if plan.no_run {
        DylintBranch::compilation_from_plan(plan, library_decision.skip, &verifier)?
    } else {
        DylintBranch::full_from_plan(plan, library_decision.skip, &verifier)?
    };
    if let Some(failure) = failure_code(run_dylint_stages(factory, &mut branch, &verifier).await?) {
        return Ok(failure);
    }
    if branch.libraries_built {
        dylint_library_marker::finish(&library_decision);
    }
    Ok(0)
}

async fn run_stage_compile(
    factory: &StageCommandFactory,
    plan: &CiTestPlan,
) -> Result<i32, SoldrError> {
    let compile = run_group(factory, plan, &["nextest-compile"]).await?;
    if let Some(failure) = failure_code(compile) {
        return Ok(failure);
    }
    if !plan.no_run {
        return Ok(0);
    }
    let archive_file =
        plan.archive_file
            .as_ref()
            .ok_or_else(|| SoldrError::InvalidConfiguration {
                message: "soldr ci-test: compile-only plan has no archive path".into(),
            })?;
    let parent = std::path::Path::new(archive_file).parent().ok_or_else(|| {
        SoldrError::InvalidConfiguration {
            message: "soldr ci-test: archive path has no parent directory".into(),
        }
    })?;
    std::fs::create_dir_all(parent)?;
    let archive = run_group(factory, plan, &["nextest-archive"]).await?;
    if let Some(failure) = failure_code(archive) {
        return Ok(failure);
    }
    if !std::fs::metadata(archive_file)
        .is_ok_and(|metadata| metadata.is_file() && metadata.len() > 0)
    {
        return Err(SoldrError::Archive(format!(
            "soldr ci-test: Nextest archive stage succeeded without a non-empty archive at {archive_file}"
        )));
    }
    println!("soldr ci-test: archive: {archive_file}");
    Ok(0)
}

async fn run_stage_unit_tests(
    factory: &StageCommandFactory,
    plan: &CiTestPlan,
) -> Result<i32, SoldrError> {
    let mut hooks = NextestExecutionHooks {
        admission: &factory.nextest_admission,
        lease_controller: nextest_resident_lease::DaemonResidentLeaseController {
            permits: nextest_resident_lease::NEXTEST_RESIDENT_LEASE_PERMITS,
            enabled: factory.policy.cache_enabled(),
        },
        lease: None,
        pressure: None,
    };
    let started = Instant::now();
    let code = super::unit_runner::run_unit_tests(factory, plan, &mut hooks).await?;
    factory.record_stage_outcome("unit-tests", started.elapsed().as_millis() as u64, code);
    Ok(code)
}

async fn run_stage_integration_tests(
    factory: &StageCommandFactory,
    plan: &CiTestPlan,
) -> Result<i32, SoldrError> {
    let mut hooks = NextestExecutionHooks {
        admission: &factory.nextest_admission,
        lease_controller: nextest_resident_lease::DaemonResidentLeaseController {
            permits: nextest_resident_lease::NEXTEST_RESIDENT_LEASE_PERMITS,
            enabled: factory.policy.cache_enabled(),
        },
        lease: None,
        pressure: None,
    };
    run_stage_with_hooks(factory, stage_named(plan, "nextest")?, &mut hooks).await
}

async fn run_stage_policy(
    factory: &StageCommandFactory,
    plan: &CiTestPlan,
) -> Result<i32, SoldrError> {
    let policy_prefetch = super::super::policy_prefetch::PolicyPrefetch::start(&plan.stages);
    policy_prefetch.join().await;
    run_group(
        factory,
        plan,
        &["cargo-deny-bans", "cargo-audit", "cargo-machete"],
    )
    .await
}
