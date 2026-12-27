use super::dylint_library_marker;
use super::execute_report::{
    format_duplicate_warning, summarize_compiler_report, write_compiler_run_report, CompilerEvent,
    CompilerIdentity,
};
use super::model::{CiTestPlan, Stage};
use super::nextest_resident_lease;
use crate::core::CommandEnvExt as _;
use crate::core::CommandTargetEnvExt as _;
use crate::core::SoldrError;

#[path = "execute_branches.rs"]
mod branches;
use branches::*;
#[path = "execute_stage_group.rs"]
mod stage_group;
use stage_group::*;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

const CI_TEST_CARGO_RUNNER_ENV: &str = "SOLDR_CI_TEST_CARGO_RUNNER";

pub(super) use super::executor_contract::validate_executor_contract;
#[cfg(test)]
pub(super) use super::executor_contract::{require_dependencies, validate_tail_dependencies};

/// Execute the frozen plan in its dependency order. After Clippy, two chains
/// run side by side: stable Nextest compilation -> Fresh Nextest execution,
/// and the Dylint library -> workspace-analysis -> UI-test branch. Compiles on
/// both sides are compiler-bearing, so the daemon's canonical shared/exclusive
/// admission sees all of their rustc work and grants the measured
/// `soldr_daemon --test` and `soldr_cli --test` links exclusive access. Fresh
/// test processes are outside compiler admission, so Nextest execution holds
/// a resident-capacity lease and runs under the memory monitor for exactly its
/// own lifetime (soldr#2878, soldr#2885), and starts as soon as its compile
/// succeeds rather than after Dylint's analysis (soldr#3446). Individual tests
/// may launch nested compiler fixtures; those and Dylint still share the
/// daemon's canonical admission gate.
/// Dylint stages run in sequence with a separate target tree per domain.
/// After both branches join, the three non-compiling policy consumers run
/// together from that completed join.
///
/// soldr#2349: the library half of the Dylint branch may be fast-forwarded
/// by an input-keyed marker skip straight to `dylint-workspace`. The skip is
/// OPT-IN (`SOLDR_DYLINT_LIBRARY_SKIP=on`); see `dylint_library_marker`.
pub(crate) async fn run(
    plan: &CiTestPlan,
    policy: crate::front_door_policy::FrontDoorPolicy,
) -> Result<i32, SoldrError> {
    validate_executor_contract(plan)?;
    let mut factory = StageCommandFactory::new(plan, policy)?;
    if plan.skip_attested_lint {
        return run_skip_attested_lint(&factory, plan).await;
    }
    if !plan.no_run && crate::core::env_flag::flag("SOLDR_CI_TEST_STATIC_ATTESTED") {
        return run_attested_tests(&mut factory, plan).await;
    }
    // soldr#3143: the policy tail's tool downloads depend on nothing the DAG
    // produces. Start them now, off the critical path, so a GitHub Releases
    // failure surfaces at the start of the run instead of after the gate.
    let policy_prefetch = super::policy_prefetch::PolicyPrefetch::start(&plan.stages);
    macro_rules! stop_on_failure {
        ($result:expr) => {
            let code = $result?;
            if let Some(failure) = failure_code(code) {
                return Ok(failure);
            }
        };
    }

    stop_on_failure!(run_group(&factory, plan, &["rustfmt", "lint-ci"]));
    // soldr#3460: resolving Dylint -- cargo-dylint, the nightly's rustc-dev /
    // rust-src / llvm-tools components (~22 s of download on a fresh runner),
    // and the prebuilt driver -- touches no stable target tree, so it runs
    // beside Clippy instead of after it. Clippy's code is reported first; the
    // preparation is still awaited so it never outlives the run half-done.
    let dylint_plan = factory
        .dylint
        .clone()
        .ok_or_else(|| SoldrError::InvalidConfiguration {
            message: "soldr ci-test: missing Dylint toolchain plan".into(),
        })?;
    let preparing = kernal_api::rt::tokio::spawn(prepare_dylint(dylint_plan));
    let clippy = run_group(&factory, plan, &["clippy"]);
    let prepared = preparing.await.map_err(|error| {
        SoldrError::Other(format!(
            "soldr ci-test: Dylint preparation task failed: {error}"
        ))
    })?;
    stop_on_failure!(clippy);
    factory.apply_prepared_dylint(prepared?);
    // soldr#2349: library-skip wiring lives in dylint_library_marker::decide/finish.
    let dylint_ref = factory
        .dylint
        .as_ref()
        .ok_or_else(|| SoldrError::InvalidConfiguration {
            message: "soldr ci-test: missing prepared Dylint toolchain plan".into(),
        })?;
    let library_decision = dylint_library_marker::decide(plan, dylint_ref)?;
    if plan.no_run {
        eprintln!(
            "soldr ci-test: overlapping Nextest compilation with Dylint library/workspace compilation under canonical compiler admission"
        );
        stop_on_failure!(run_parallel_nextest_compile_and_dylint_compile(
            &factory,
            plan,
            library_decision.skip
        ));
        dylint_library_marker::finish(&library_decision);
        let archive_file = plan.archive_file.as_ref().ok_or_else(|| {
            SoldrError::Other("soldr ci-test: compile-only plan has no archive path".into())
        })?;
        let parent = std::path::Path::new(archive_file).parent().ok_or_else(|| {
            SoldrError::Other("soldr ci-test: archive path has no parent directory".into())
        })?;
        std::fs::create_dir_all(parent)?;
        stop_on_failure!(run_group(&factory, plan, &["nextest-archive"]));
        if !std::fs::metadata(archive_file)
            .is_ok_and(|metadata| metadata.is_file() && metadata.len() > 0)
        {
            return Err(SoldrError::Other(format!(
                "soldr ci-test: Nextest archive stage succeeded without a non-empty archive at {archive_file}"
            )));
        }
        println!("soldr ci-test: archive: {archive_file}");
        policy_prefetch.join().await;
        stop_on_failure!(run_group(
            &factory,
            plan,
            &["cargo-deny-bans", "cargo-audit", "cargo-machete"]
        ));
        return Ok(0);
    }
    eprintln!(
        "soldr ci-test: running Nextest compile -> execution beside the Dylint library -> workspace -> UI-test branch under canonical compiler admission"
    );
    let (code, libraries_built) =
        run_nextest_and_dylint_branches(&factory, plan, Some(library_decision.skip))?;
    if libraries_built {
        dylint_library_marker::finish(&library_decision);
    }
    if let Some(failure) = failure_code(code) {
        return Ok(failure);
    }
    policy_prefetch.join().await;
    // All three tail stages consume the same completed Nextest + Dylint join.
    // The policy tools inspect manifests/advisories and do not compile.
    run_group(
        &factory,
        plan,
        &["cargo-deny-bans", "cargo-audit", "cargo-machete"],
    )
}

// Filtered `soldr test` subset execution (soldr#4811): run only the stages
// relevant to a narrowed test filter (`nextest-compile` -> `nextest`).
pub(crate) fn run_filtered_subset(
    plan: &CiTestPlan,
    policy: crate::front_door_policy::FrontDoorPolicy,
) -> Result<i32, SoldrError> {
    validate_executor_contract(plan)?;
    let factory = StageCommandFactory::new(plan, policy)?;
    let compile = run_group(&factory, plan, &["nextest-compile"])?;
    if let Some(failure) = failure_code(compile) {
        return Ok(failure);
    }
    run_group(&factory, plan, &["nextest"])
}

// CI sets this mode only after verifying the static receipt for the exact
// source tree. Nextest still needs locally built executables, and the Dylint
// UI suites still need their pinned nightly to exercise the lint libraries.
async fn run_attested_tests(
    factory: &mut StageCommandFactory,
    plan: &CiTestPlan,
) -> Result<i32, SoldrError> {
    eprintln!("soldr ci-test: static checks verified by the local CI gate");
    let dylint_plan = factory
        .dylint
        .clone()
        .ok_or_else(|| SoldrError::InvalidConfiguration {
            message: "soldr ci-test: missing Dylint toolchain plan".into(),
        })?;
    factory.apply_prepared_dylint(prepare_dylint(dylint_plan).await?);
    let (code, _) = run_nextest_and_dylint_branches(factory, plan, None)?;
    Ok(failure_code(code).unwrap_or(0))
}

trait StageSpawner {
    fn spawn_stage(&self, stage: &Stage) -> Result<Child, SoldrError>;

    /// soldr#4134: whether a failing `cargo-audit` stage blocks under the
    /// soldr#3785 policy. Consulted only after that stage fails.
    fn audit_finding_blocks(&self, stage: &Stage) -> bool {
        super::audit_policy::finding_blocks_in(std::path::Path::new(&stage.working_directory))
    }
}

impl StageSpawner for StageCommandFactory {
    fn spawn_stage(&self, stage: &Stage) -> Result<Child, SoldrError> {
        self.spawn(stage)
    }
}

struct RunningStage<'a> {
    stage: &'a Stage,
    child: Child,
    stderr_tap: super::warning_gate::StderrTap,
    started: Instant,
}

/// soldr#3446: Nextest execution starts the moment `nextest-compile`
/// succeeds, beside whatever phase the serial Dylint branch (libraries ->
/// workspace analysis -> UI tests) has reached. It used to wait for Dylint's
/// workspace analysis as well, leaving ~56 s of the Linux gate's critical
/// path with no tests running (run 36512583508: compile done at t+137 s,
/// analysis at t+197 s). That wait was soldr#3024's answer to test processes
/// overlapping the exclusive nightly analysis before test memory was
/// governed. Test memory is governed now: the lease below declares Nextest's
/// resident footprint to compiler admission, and soldr#2885's monitor pauses
/// new tests under memory pressure.
fn run_nextest_and_dylint_branches(
    factory: &StageCommandFactory,
    plan: &CiTestPlan,
    skip_libraries: Option<bool>,
) -> Result<(i32, bool), SoldrError> {
    let peer_chain = [
        stage_named(plan, "nextest-compile")?,
        stage_named(plan, "nextest")?,
    ];
    let verifier = PlanDylintVerifier {
        plan,
        report_path: &factory.ci_test_report_path,
    };
    let mut dylint = match skip_libraries {
        Some(skip) => DylintBranch::full_from_plan(plan, skip, &verifier)?,
        None => DylintBranch::from_plan(plan)?,
    };
    let mut hooks = NextestExecutionHooks {
        admission: &factory.nextest_admission,
        lease_controller: nextest_resident_lease::DaemonResidentLeaseController {
            permits: nextest_resident_lease::NEXTEST_RESIDENT_LEASE_PERMITS,
            enabled: factory.policy.cache_enabled(),
        },
        lease: None,
        pressure: None,
    };
    let result =
        supervise_peer_chain_and_dylint(factory, &peer_chain, &mut hooks, &mut dylint, &verifier);
    Ok((result?, dylint.libraries_built))
}

fn run_parallel_nextest_compile_and_dylint_compile(
    factory: &StageCommandFactory,
    plan: &CiTestPlan,
    skip_libraries: bool,
) -> Result<i32, SoldrError> {
    let nextest_compile = stage_named(plan, "nextest-compile")?;
    let verifier = PlanDylintVerifier {
        plan,
        report_path: &factory.ci_test_report_path,
    };
    let dylint = DylintBranch::compilation_from_plan(plan, skip_libraries, &verifier)?;
    supervise_parallel_stage_and_dylint(factory, nextest_compile, dylint, &verifier)
}

fn supervise_parallel_stage_and_dylint<'a>(
    spawner: &impl StageSpawner,
    peer_stage: &'a Stage,
    dylint_branch: DylintBranch<'a>,
    verifier: &impl DylintBranchVerifier,
) -> Result<i32, SoldrError> {
    let mut dylint_branch = dylint_branch;
    supervise_peer_chain_and_dylint(
        spawner,
        &[peer_stage],
        &mut NoPeerHooks,
        &mut dylint_branch,
        verifier,
    )
}

/// Runs `peer_chain` in order beside the serial Dylint branch.
///
/// Each chain advances on its own: a peer stage starts as soon as the one
/// before it succeeds, whatever phase Dylint is in (soldr#3446). A failed
/// stage ends its own chain -- later stages depend on it -- but never the
/// other chain (soldr#3100), and the first failure is the returned code.
#[expect(clippy::too_many_lines, reason = "baseline, zackees/ci.yml#229")]
fn supervise_peer_chain_and_dylint<'a>(
    spawner: &impl StageSpawner,
    peer_chain: &[&'a Stage],
    hooks: &mut impl PeerStageHooks,
    dylint_branch: &mut DylintBranch<'a>,
    verifier: &impl DylintBranchVerifier,
) -> Result<i32, SoldrError> {
    let fork_started = Instant::now();
    // soldr#3100: a failing branch no longer cancels its sibling. Both
    // branches run to completion so one red run reports every failure; the
    // first non-zero status is what the caller gets. Spawn errors still
    // cancel, since nothing meaningful can complete after them.
    let mut first_failure: Option<i32> = None;
    let mut remaining_peers = peer_chain.iter().copied();
    let first_peer = remaining_peers
        .next()
        .expect("a supervised peer chain has a first stage");
    hooks.before_spawn(first_peer)?;
    let mut peer = match spawn_running(spawner, first_peer) {
        Ok(running) => Some(running),
        Err(error) => {
            hooks.after_exit(first_peer);
            return Err(error);
        }
    };
    let first_dylint = dylint_branch
        .current()
        .expect("a validated Dylint branch has a first stage");
    let mut dylint = match spawn_running(spawner, first_dylint) {
        Ok(running) => Some(running),
        Err(error) => {
            cancel_peer(&mut peer, hooks);
            return Err(error);
        }
    };

    loop {
        let peer_status = match poll_running(&mut peer) {
            Ok(status) => status,
            Err(error) => {
                cancel_peer(&mut peer, hooks);
                cancel_running(&mut dylint);
                return Err(error);
            }
        };
        if let Some(status) = peer_status {
            let completed = peer.take().expect("polled peer child exists");
            report_completed(&completed, status);
            let warnings = completed.stderr_tap.finish();
            let code = super::warning_gate::enforce_stage_warnings(
                &completed.stage.name,
                exit_code(status),
                &warnings,
            );
            hooks.after_exit(completed.stage);
            if code == 0 {
                if let Some(next) = remaining_peers.next() {
                    let spawned = hooks
                        .before_spawn(next)
                        .and_then(|()| spawn_running(spawner, next));
                    match spawned {
                        Ok(running) => peer = Some(running),
                        Err(error) => {
                            hooks.after_exit(next);
                            cancel_running(&mut dylint);
                            return Err(error);
                        }
                    }
                }
            } else {
                first_failure.get_or_insert(code);
                eprintln!(
                    "soldr ci-test: `{}` failed; letting the Dylint branch finish so this run reports every failure",
                    completed.stage.name
                );
            }
        }

        let dylint_status = match poll_running(&mut dylint) {
            Ok(status) => status,
            Err(error) => {
                cancel_peer(&mut peer, hooks);
                cancel_running(&mut dylint);
                return Err(error);
            }
        };
        if let Some(status) = dylint_status {
            let completed = dylint.take().expect("polled Dylint child exists");
            report_completed(&completed, status);
            let warnings = completed.stderr_tap.finish();
            let code = super::warning_gate::enforce_stage_warnings(
                &completed.stage.name,
                exit_code(status),
                &warnings,
            );
            if code != 0 {
                // A failed lint stage stops its own branch (later stages
                // depend on it) but not the peer.
                first_failure.get_or_insert(code);
                if let Some(running) = &peer {
                    eprintln!(
                        "soldr ci-test: Dylint branch failed; letting `{}` finish so this run reports every failure",
                        running.stage.name
                    );
                }
                continue;
            }
            let next_stage = match dylint_branch.advance(verifier) {
                Ok(stage) => stage,
                Err(error) => {
                    cancel_peer(&mut peer, hooks);
                    return Err(error);
                }
            };
            if let Some(stage) = next_stage {
                dylint = match spawn_running(spawner, stage) {
                    Ok(running) => Some(running),
                    Err(error) => {
                        cancel_peer(&mut peer, hooks);
                        return Err(error);
                    }
                };
            }
        }

        if peer.is_none() && dylint.is_none() {
            let last_peer = peer_chain.last().expect("non-empty peer chain");
            eprintln!(
                "soldr ci-test: `{}` + Dylint branches joined in {} ms",
                last_peer.name,
                fork_started.elapsed().as_millis()
            );
            return Ok(first_failure.unwrap_or(0));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn cancel_peer(peer: &mut Option<RunningStage<'_>>, hooks: &mut impl PeerStageHooks) {
    let stage = peer.as_ref().map(|running| running.stage);
    cancel_running(peer);
    if let Some(stage) = stage {
        hooks.after_exit(stage);
    }
}

pub(super) fn stage_named<'a>(plan: &'a CiTestPlan, name: &str) -> Result<&'a Stage, SoldrError> {
    plan.stages
        .iter()
        .find(|stage| stage.name == name)
        .ok_or_else(|| {
            SoldrError::Other(format!(
                "soldr ci-test: frozen plan is missing stage {name:?}"
            ))
        })
}

fn spawn_running<'a>(
    spawner: &impl StageSpawner,
    stage: &'a Stage,
) -> Result<RunningStage<'a>, SoldrError> {
    let mut child = spawner.spawn_stage(stage)?;
    let stderr_tap = super::warning_gate::StderrTap::attach(child.stderr.take());
    Ok(RunningStage {
        stage,
        child,
        stderr_tap,
        started: Instant::now(),
    })
}

fn poll_running(
    running: &mut Option<RunningStage<'_>>,
) -> Result<Option<std::process::ExitStatus>, SoldrError> {
    running.as_mut().map_or(Ok(None), |running| {
        running.child.try_wait().map_err(Into::into)
    })
}

fn report_completed(running: &RunningStage<'_>, status: std::process::ExitStatus) {
    report_status(running.stage, &running.child, status);
    eprintln!(
        "soldr ci-test: stage `{}` completed in {} ms",
        running.stage.name,
        running.started.elapsed().as_millis()
    );
}

fn cancel_running(running: &mut Option<RunningStage<'_>>) {
    if let Some(running) = running.as_mut() {
        cancel_child(running.stage, &mut running.child);
    }
    *running = None;
}

fn failure_code(code: i32) -> Option<i32> {
    (code != 0).then_some(code)
}

fn run_named_prefix(
    factory: &StageCommandFactory,
    plan: &CiTestPlan,
    prefix: &str,
) -> Result<i32, SoldrError> {
    for stage in plan
        .stages
        .iter()
        .filter(|stage| stage.name.starts_with(prefix))
    {
        let code = run_group(factory, plan, &[stage.name.as_str()])?;
        if code != 0 {
            return Ok(code);
        }
    }
    Ok(0)
}

fn run_group(
    factory: &StageCommandFactory,
    plan: &CiTestPlan,
    names: &[&str],
) -> Result<i32, SoldrError> {
    let started = std::time::Instant::now();
    let stages: Vec<&Stage> = names
        .iter()
        .map(|name| {
            plan.stages
                .iter()
                .find(|stage| stage.name == *name)
                .ok_or_else(|| {
                    SoldrError::Other(format!(
                        "soldr ci-test: frozen plan is missing stage {name:?}"
                    ))
                })
        })
        .collect::<Result<_, _>>()?;
    let code = run_stage_group(factory, &stages)?;
    if stages.len() == 1 {
        eprintln!(
            "soldr ci-test: stage `{}` completed in {} ms",
            stages[0].name,
            started.elapsed().as_millis()
        );
    } else {
        eprintln!(
            "soldr ci-test: stage group [{}] completed in {} ms",
            names.join(", "),
            started.elapsed().as_millis()
        );
    }
    Ok(code)
}

fn cancel_child(stage: &Stage, child: &mut Child) {
    if child.try_wait().ok().flatten().is_some() {
        return;
    }
    match crate::cargo_front_door::kill_cargo_process_tree(child) {
        Ok(kind) => eprintln!(
            "soldr ci-test: stage `{}` (pid {}) {kind}",
            stage.name,
            child.id()
        ),
        Err(error) => eprintln!(
            "soldr ci-test: stage `{}` (pid {}) could not be terminated: {error}",
            stage.name,
            child.id()
        ),
    }
    if let Ok(status) = crate::platform::wait::wait_for(child, crate::platform::wait::PROBE) {
        eprintln!(
            "soldr ci-test: stage `{}` (pid {}) canceled with {status}",
            stage.name,
            child.id()
        );
    }
}

fn report_status(stage: &Stage, child: &Child, status: std::process::ExitStatus) {
    eprintln!(
        "soldr ci-test: stage `{}` (pid {}) exited with {status}",
        stage.name,
        child.id()
    );
}

fn exit_code(status: std::process::ExitStatus) -> i32 {
    status.code().unwrap_or(1)
}

fn tree_populated(path: &std::path::Path) -> bool {
    std::fs::read_dir(path)
        .map(|mut entries| entries.next().is_some())
        .unwrap_or(false)
}

fn verify_target_tree(label: &str, directory: &str) -> Result<(), SoldrError> {
    let path = std::path::Path::new(directory);
    if tree_populated(path) {
        return Ok(());
    }
    Err(SoldrError::Other(format!(
        "soldr ci-test: {label} target tree was not populated at {}; refusing to continue with a different target domain",
        path.display()
    )))
}

fn verify_dylint_test_targets(plan: &CiTestPlan) -> Result<(), SoldrError> {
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
        let offenders = super::dylint_target_guard::material_artifacts(
            &local_target,
            super::dylint_target_guard::MATERIAL_ARTIFACT_LIST_LIMIT,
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
            let limit = super::dylint_target_guard::MATERIAL_ARTIFACT_LIST_LIMIT;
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

struct StageCommandFactory {
    soldr: PathBuf,
    policy: crate::front_door_policy::FrontDoorPolicy,
    cargo_build_jobs: Option<String>,
    soldr_jobs: Option<String>,
    host_triple: crate::core::TargetSpec,
    nextest_test_cargo_runner: Option<PathBuf>,
    dylint: Option<crate::dylint_toolchain::DylintToolchainPlan>,
    dylint_prebuilt_lib: Option<PathBuf>,
    dylint_bin_dirs: Vec<PathBuf>,
    dylint_env: Vec<(String, String)>,
    ci_test_report_path: PathBuf,
    nextest_admission: super::test_pressure::NextestAdmission,
}

/// What `prepare_dylint` resolves for every Dylint stage.
struct PreparedDylint {
    dylint: crate::dylint_toolchain::DylintToolchainPlan,
    bin_dirs: Vec<PathBuf>,
    env: Vec<(String, String)>,
}

/// Owns its inputs so it can run as its own task beside Clippy (soldr#3460).
async fn prepare_dylint(
    dylint: crate::dylint_toolchain::DylintToolchainPlan,
) -> Result<PreparedDylint, SoldrError> {
    let paths = crate::core::SoldrPaths::new()?;
    paths.ensure_dirs()?;
    let bootstrap =
        crate::cargo_front_door::ensure_known_subcommand_tool(&["dylint".to_string()], &paths)
            .await?;
    // The prebuilt driver probe needs the selected rustc's runtime
    // libraries. Install and verify the exact nightly first so a clean
    // managed rustup home cannot fail while probing an otherwise valid
    // catalogued driver.
    let dylint = crate::dylint_toolchain::prepare_resolved(dylint)?;
    crate::dylint_driver::ensure_prebuilt_driver(&dylint, &paths).await?;
    Ok(PreparedDylint {
        dylint,
        bin_dirs: bootstrap.bin_dirs,
        env: bootstrap.env,
    })
}

impl StageCommandFactory {
    fn new(
        plan: &CiTestPlan,
        policy: crate::front_door_policy::FrontDoorPolicy,
    ) -> Result<Self, SoldrError> {
        let dylint = if plan.skip_attested_lint {
            None
        } else {
            let dylint_domain = plan
                .domains
                .iter()
                .find(|domain| domain.id == "dylint-libraries")
                .ok_or_else(|| SoldrError::Other("soldr ci-test: missing Dylint domain".into()))?;
            let compiler_release = dylint_domain.compiler_release.clone().ok_or_else(|| {
                SoldrError::Other("soldr ci-test: Dylint domain has no compiler release".into())
            })?;
            let compiler_commit = dylint_domain.compiler_commit.clone().ok_or_else(|| {
                SoldrError::Other("soldr ci-test: Dylint domain has no compiler commit".into())
            })?;
            // Reconstructed from the frozen plan document rather than
            // re-derived, so it carries no precedence tier (soldr#2945).
            Some(crate::dylint_toolchain::DylintToolchainPlan::identity(
                dylint_domain.toolchain.clone(),
                compiler_release,
                compiler_commit,
            ))
        };
        let dylint_prebuilt_lib = dylint.as_ref().and_then(|plan_dylint| {
            let libraries = &plan.dylint_target_trees.libraries;
            if libraries.is_empty() {
                return None;
            }
            let key = super::plan::canonical_channel(&plan_dylint.channel, &plan.host_triple);
            Some(PathBuf::from(libraries).join("release").join(
                crate::dylint_library_uplift::suffixed_library_filename("soldr_dylints", &key),
            ))
        });
        let cargo_build_jobs = plan.resource_limits.cargo_build_jobs.clone();
        let soldr_jobs = plan.resource_limits.soldr_jobs.clone();
        let paths = crate::core::SoldrPaths::new()?;
        let report_dir = paths.cache.join("logs").join("ci-test");
        std::fs::create_dir_all(&report_dir)?;
        let ci_test_report_path = report_dir.join(format!(
            "compiler-events-{}-{}.jsonl",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis()
        ));
        eprintln!(
            "soldr ci-test: compiler-unit report will be written to {}",
            ci_test_report_path.display()
        );
        Ok(Self {
            soldr: crate::current_soldr_binary()?,
            // The parent `--no-cache` choice is process-local. It needs to be
            // repeated for child Soldr commands, otherwise the plan would
            // silently switch wrapper identity at its first stage.
            policy,
            cargo_build_jobs,
            soldr_jobs,
            host_triple: plan.host_triple.clone(),
            nextest_test_cargo_runner: crate::core::EnvKey::SoldrCiTestCargoRunner
                .get_os()
                .map(PathBuf::from),
            dylint,
            dylint_prebuilt_lib,
            dylint_bin_dirs: Vec::new(),
            dylint_env: Vec::new(),
            ci_test_report_path,
            nextest_admission: super::test_pressure::NextestAdmission::new(
                &report_dir,
                plan.test_admission.clone(),
            ),
        })
    }

    fn apply_prepared_dylint(&mut self, prepared: PreparedDylint) {
        self.dylint = Some(prepared.dylint);
        self.dylint_bin_dirs = prepared.bin_dirs;
        self.dylint_env = prepared.env;
    }

    fn spawn(&self, stage: &Stage) -> Result<Child, SoldrError> {
        let mut command = Command::new(&self.soldr);
        if !self.policy.cache_enabled() {
            command.arg("--no-cache");
        }
        if self.policy.trust_inherited_env() {
            command.arg("--trust-inherited-soldr-env");
        }
        command.args(stage.command.iter().skip(1));
        command.current_dir(&stage.working_directory);
        apply_stage_resource_limits(
            &mut command,
            self.cargo_build_jobs.as_deref(),
            self.soldr_jobs.as_deref(),
        );
        let _ = std::fs::remove_file(crate::verdict::gate::ci_test_replay_marker_path(
            &self.ci_test_report_path,
            &stage.name,
        ));
        command.env_key(
            crate::core::EnvKey::SoldrCiTestReportPath,
            &self.ci_test_report_path,
        );
        command.env_key(crate::core::EnvKey::SoldrCiTestStage, &stage.name);
        let lint = stage.name == "clippy"
            || matches!(stage.domain, "dylint-libraries" | "dylint-analysis");
        command.env_key(
            crate::core::EnvKey::SoldrLintPriority,
            if lint && self.policy.cache_enabled() {
                "1"
            } else {
                "0"
            },
        );
        configure_stage_cache_lifecycle(&mut command);
        configure_nextest_test_cargo_runner(
            &mut command,
            stage,
            &self.host_triple,
            self.nextest_test_cargo_runner.as_deref(),
        )?;
        configure_nextest_admission(&mut command, stage, &self.nextest_admission);
        if stage.name == "nextest" {
            let paths = crate::core::SoldrPaths::new()?;
            command.env_key(
                crate::core::EnvKey::SoldrNextestStageCapacityRoot,
                crate::core::lint_priority::root_marker(&paths.root)?,
            );
        }
        if stage.domain.starts_with("dylint-") {
            let dylint = self.dylint.as_ref().ok_or_else(|| {
                SoldrError::InvalidConfiguration {
                    message: format!(
                        "soldr ci-test: stage `{}` requires Dylint domain, which is absent in this plan",
                        stage.name
                    ),
                }
            })?;
            for (key, value) in &self.dylint_env {
                crate::core::EnvName::from_plan(key)?.set_on(&mut command, value);
            }
            dylint.apply_to_command(&mut command);
            prepend_command_path(&mut command, &self.dylint_bin_dirs)?;
            command.env_key(crate::core::EnvKey::SoldrNoGcTarget, "1");
            command.env_key(crate::core::EnvKey::SoldrLinker, "default");
            if stage.name.starts_with("dylint-library-") {
                // Publish the stamped copy even on a cache hit with no link step.
                command.env_key(crate::core::EnvKey::DylintBuildingLibraries, "1");
            }
            // UI tests run via lightweight compiletest_rs against the prebuilt
            // `dylint-library` cdylib when available (soldr#5466).
            if stage.name.starts_with("dylint-test-") {
                command.env_key(
                    crate::core::EnvKey::CargoTargetDir,
                    &self.dylint_test_target_dir(stage)?,
                );
                if let Some(prebuilt) = self
                    .dylint_prebuilt_lib
                    .as_deref()
                    .filter(|path| path.is_file())
                {
                    command.env_key(crate::core::EnvKey::SoldrDylintPrebuiltLib, prebuilt);
                }
            }
            // soldr#3460: tests-tree cook uses `--target-root`; scrub inherited CARGO_TARGET_DIR.
            if stage.name.starts_with("dylint-cook-") {
                command.env_remove_key(crate::core::EnvKey::CargoTargetDir);
            }
        }
        crate::cargo_front_door::configure_cargo_child_for_timeout(&mut command);
        command.env_key(crate::core::EnvKey::SoldrInternalInheritProcessGroup, "1");
        command.stderr(std::process::Stdio::piped());
        crate::exit_guard::mark_spoke();
        let _spawn = crate::core::spawn_exclusion::spawn_shared(); // soldr#3098
        command.spawn().map_err(|error| {
            SoldrError::Other(format!(
                "soldr ci-test: failed to start stage `{}`: {error}",
                stage.name
            ))
        })
    }

    fn dylint_test_target_dir(&self, stage: &Stage) -> Result<String, SoldrError> {
        stage
            .command
            .windows(2)
            .find(|pair| pair[0] == "--target-dir")
            .map(|pair| pair[1].clone())
            .ok_or_else(|| {
                SoldrError::Other(format!(
                    "soldr ci-test: frozen Dylint test stage `{}` has no --target-dir",
                    stage.name
                ))
            })
    }
}

fn configure_nextest_test_cargo_runner(
    command: &mut Command,
    stage: &Stage,
    host_triple: &str,
    runner: Option<&std::path::Path>,
) -> Result<(), SoldrError> {
    // Cargo deliberately replaces an inherited CARGO with the real binary
    // performing the build. Nextest carries that value into tests. A target
    // runner is the last process boundary before the test executable, so the
    // generated runner can restore the allowed Soldr shim after Cargo's write.
    if stage.name != "nextest" {
        return Ok(());
    }
    let Some(runner) = runner else {
        return Ok(());
    };
    if !runner.is_absolute() || !runner.is_file() {
        return Err(SoldrError::Other(format!(
            "soldr ci-test: {CI_TEST_CARGO_RUNNER_ENV} must name an absolute runner file: {}",
            runner.display()
        )));
    }
    command.env_target(
        &crate::core::EnvFamily::CargoTargetRunner.target(host_triple),
        runner,
    );
    Ok(())
}

/// soldr#2885: only Nextest *execution* runs tests, so only it receives the
/// admission directory, the per-test ceiling, and the admission summary.
fn configure_nextest_admission(
    command: &mut Command,
    stage: &Stage,
    admission: &super::test_pressure::NextestAdmission,
) {
    if stage.name != "nextest" {
        return;
    }
    for (key, value) in admission.stage_env() {
        command.env_key(key, value);
    }
}

fn apply_stage_resource_limits(
    command: &mut Command,
    cargo_build_jobs: Option<&str>,
    soldr_jobs: Option<&str>,
) {
    if let Some(value) = cargo_build_jobs {
        command.env_key(crate::core::EnvKey::CargoBuildJobs, value);
    }
    if let Some(value) = soldr_jobs {
        command.env_key(crate::core::EnvKey::SoldrJobs, value);
    }
}

impl Drop for StageCommandFactory {
    fn drop(&mut self) {
        let Ok(report) = summarize_compiler_report(&self.ci_test_report_path) else {
            eprintln!(
                "soldr ci-test: compiler-unit report has no compiler events (all units may be Fresh): {}",
                self.ci_test_report_path.display()
            );
            return;
        };
        let summary_path = self.ci_test_report_path.with_extension("summary.json");
        if let Err(error) = write_compiler_run_report(&summary_path, &report) {
            eprintln!(
                "warning: soldr ci-test: could not write compiler-unit summary {}: {error}",
                summary_path.display()
            );
        }
        eprintln!(
            "soldr ci-test: compiler-unit report: {} executions, {} identities, {} duplicate executions; {}",
            report.compiler_executions,
            report.unique_identities,
            report.duplicate_executions,
            summary_path.display()
        );
        if report.duplicate_executions != 0 {
            for duplicate in &report.duplicates {
                eprintln!("{}", format_duplicate_warning(duplicate));
            }
        }
    }
}

/// `ci-test` owns one shared daemon across its overlapping Cargo branches.
/// setup-soldr deliberately exports command-lifetime flushing for ordinary
/// one-command jobs, but inheriting that value here lets the first completed
/// stage checkpoint the cache while sibling stages still have writes in
/// flight. Keep stage children in job-lifetime mode; the workflow-level
/// shutdown remains the single durability boundary after the DAG joins.
fn configure_stage_cache_lifecycle(command: &mut Command) {
    command
        .env_key(crate::core::EnvKey::SoldrCacheLifecycle, "job")
        .env_remove_key(crate::core::EnvKey::SoldrCacheShutdownTimeoutSecs)
        .env_remove_key(crate::core::EnvKey::SoldrPorcelain);
}

fn prepend_command_path(command: &mut Command, prefixes: &[PathBuf]) -> Result<(), SoldrError> {
    if prefixes.is_empty() {
        return Ok(());
    }
    let mut entries = prefixes.to_vec();
    let configured = command
        .get_envs()
        .find(|(key, _)| *key == std::ffi::OsStr::new("PATH"))
        .and_then(|(_, value)| value.map(std::ffi::OsString::from));
    if let Some(path) = configured.or_else(|| crate::core::EnvKey::Path.get_os()) {
        entries.extend(std::env::split_paths(&path));
    }
    let joined = std::env::join_paths(entries).map_err(|error| {
        SoldrError::Other(format!("soldr ci-test: invalid Dylint PATH: {error}"))
    })?;
    command.env_key(crate::core::EnvKey::Path, joined);
    Ok(())
}

#[cfg(test)]
#[path = "execute_tests.rs"]
mod tests;
