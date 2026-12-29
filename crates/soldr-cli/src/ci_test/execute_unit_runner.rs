//! Parallel unit & guard test binary runner for `soldr ci-test --stage unit-tests`.
//!
//! `cargo test --workspace --lib --bins` runs each workspace crate's compiled
//! test executable serially, and `unit-guards` previously waited behind it.
//! Furthermore, `soldr-nextest-wrapper` sets `RUST_TEST_NOCAPTURE=1` so its
//! idle watchdog observes live child output, which caused passing unit tests
//! to spill thousands of stderr/stdout lines into Step #37 even under `--quiet`.
//!
//! This runner:
//! 1. Discovers the exact compiled test executables for `unit-lib-bins` (and
//!    `unit-guards` when present) via Cargo's `--no-run --message-format=json-render-diagnostics`
//!    (zero recompiles after `--stage compile`, full `StderrTap` warning-gate
//!    coverage during Cargo's pre-execution phase).
//! 2. Executes every discovered test binary concurrently with bounded
//!    parallelism (heaviest binaries first) through `soldr-nextest-wrapper`,
//!    under one shared `NextestExecutionHooks` lease and memory monitor.
//! 3. Buffers each binary's stdout/stderr independently: under compact CI mode
//!    (`--ci-profile` / `--quiet` without `--nocapture`/`--show-output`),
//!    passing binaries print a single crisp summary line while any failing
//!    binary prints its complete buffered stdout and stderr atomically.

use super::branches::PeerStageHooks;
use super::{configure_stage_cache_lifecycle, exit_code, stage_named, StageCommandFactory};
use crate::ci_test::model::{CiTestPlan, Stage};
use crate::core::{ChildEnvPolicy, CommandEnvExt as _, EnvKey, SoldrError};
use serde::Deserialize;
use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Upper bound on concurrent unit-test binaries so high-CPU hosts saturate all
/// heavy crates without over-multiplying wrapper processes.
const MAX_CONCURRENT_BINARIES: usize = 8;

/// Which logical stage inside `--stage unit-tests` produced a test binary.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum UnitStageKind {
    LibBins,
    Guards,
}

impl UnitStageKind {
    pub(super) fn from_stage_name(name: &str) -> Self {
        if name == "unit-guards" {
            Self::Guards
        } else {
            Self::LibBins
        }
    }

    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::LibBins => "unit-lib-bins",
            Self::Guards => "unit-guards",
        }
    }
}

/// Cargo target kind of a discovered test executable.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum TargetArtifactKind {
    Lib,
    Bin,
    Test,
    Other,
}

impl TargetArtifactKind {
    fn parse(raw: Option<&str>) -> Self {
        match raw {
            Some("lib" | "rlib" | "proc-macro") => Self::Lib,
            Some("bin") => Self::Bin,
            Some("test") => Self::Test,
            _ => Self::Other,
        }
    }

    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::Lib => "lib",
            Self::Bin => "bin",
            Self::Test => "test",
            Self::Other => "other",
        }
    }
}

/// Output verbosity mode for a unit test binary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum UnitOutputMode {
    /// `--ci-profile` / `--quiet` without `--nocapture` or `--show-output`:
    /// emit one crisp summary line on pass, full stdout+stderr on failure.
    Compact,
    /// Interactive / explicit `--nocapture`: emit full buffered output
    /// atomically when each binary completes (no cross-binary interleaving).
    Verbose,
}

/// One compiled unit or guard test binary ready to execute.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct UnitTestBinary {
    pub(super) stage: UnitStageKind,
    pub(super) target_name: String,
    pub(super) target_kind: TargetArtifactKind,
    pub(super) executable: PathBuf,
    pub(super) manifest_dir: PathBuf,
    pub(super) libtest_args: Vec<String>,
    pub(super) output_mode: UnitOutputMode,
    pub(super) size_bytes: u64,
}

impl UnitTestBinary {
    pub(super) fn label(&self) -> String {
        format!("{} ({})", self.target_name, self.target_kind.as_str())
    }
}

/// Parsed counts from libtest's `test result:` summary line.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct LibtestSummary {
    pub(super) passed: u64,
    pub(super) failed: u64,
    pub(super) ignored: u64,
    pub(super) filtered_out: u64,
}

/// Buffered execution outcome of one unit test binary.
#[derive(Clone, Debug)]
pub(super) struct UnitBinaryOutcome {
    pub(super) binary: UnitTestBinary,
    pub(super) exit_code: i32,
    pub(super) elapsed: Duration,
    pub(super) stdout: Vec<u8>,
    pub(super) stderr: Vec<u8>,
    pub(super) summary: Option<LibtestSummary>,
}

/// Aggregate pass/fail counters across all executed unit binaries.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct UnitRunTotals {
    pub(super) binaries_total: usize,
    pub(super) binaries_passed: usize,
    pub(super) binaries_failed: usize,
    pub(super) passed: u64,
    pub(super) failed: u64,
    pub(super) ignored: u64,
    pub(super) filtered_out: u64,
}

impl UnitRunTotals {
    fn record(&mut self, outcome: &UnitBinaryOutcome) {
        self.binaries_total += 1;
        if outcome.exit_code == 0 {
            self.binaries_passed += 1;
        } else {
            self.binaries_failed += 1;
        }
        if let Some(summary) = &outcome.summary {
            self.passed += summary.passed;
            self.failed += summary.failed;
            self.ignored += summary.ignored;
            self.filtered_out += summary.filtered_out;
        }
    }
}

/// Parallelism budget derived from `NEXTEST_TEST_THREADS` / `test_admission`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct UnitParallelism {
    pub(super) max_parallel_binaries: usize,
    pub(super) per_binary_test_threads: usize,
}

pub(super) fn compute_parallelism(total_budget: usize, binary_count: usize) -> UnitParallelism {
    let budget = total_budget.max(1);
    if binary_count <= 1 || budget <= 1 {
        return UnitParallelism {
            max_parallel_binaries: 1,
            per_binary_test_threads: budget,
        };
    }
    let max_parallel_binaries = budget.min(binary_count).min(MAX_CONCURRENT_BINARIES);
    let per_binary_test_threads = (budget / 2).clamp(2, 8).min(budget);
    UnitParallelism {
        max_parallel_binaries,
        per_binary_test_threads,
    }
}

fn resolve_total_thread_budget(plan: &CiTestPlan) -> usize {
    let raw = plan
        .resource_limits
        .nextest_test_threads
        .as_deref()
        .unwrap_or("1")
        .trim();
    if raw == "num-cpus" {
        return (plan.test_admission.logical_cpus as usize).max(1);
    }
    if let Ok(parsed) = raw.parse::<i64>() {
        if parsed > 0 {
            return parsed as usize;
        }
        if parsed < 0 {
            return plan
                .test_admission
                .logical_cpus
                .saturating_sub(parsed.unsigned_abs())
                .max(1) as usize;
        }
    }
    1
}

/// Split a frozen unit-test `Stage` into its Cargo `--no-run --message-format`
/// discovery stage and its post-`--` libtest arguments.
pub(super) fn build_discovery_stage(stage: &Stage) -> (Stage, Vec<String>, UnitOutputMode) {
    let (cargo_part, libtest_args) = match stage.command.iter().position(|arg| arg == "--") {
        Some(sep) => (&stage.command[..sep], stage.command[sep + 1..].to_vec()),
        None => (stage.command.as_slice(), Vec::new()),
    };
    let mut discovery_cmd: Vec<String> = cargo_part
        .iter()
        .filter(|arg| arg.as_str() != "--no-fail-fast")
        .cloned()
        .collect();
    discovery_cmd.push("--no-run".into());
    discovery_cmd.push("--message-format=json-render-diagnostics".into());
    let output_mode = detect_output_mode(&libtest_args);
    let discovery = Stage {
        name: stage.name.clone(),
        domain: stage.domain,
        kind: stage.kind,
        command: discovery_cmd,
        working_directory: stage.working_directory.clone(),
        depends_on: Vec::new(),
        concurrency_group: stage.concurrency_group,
        executes_compiler: stage.executes_compiler,
        metrics: super::super::model::StageMetrics {
            wall_time_ms: None,
            bytes: None,
            zccache_counters: None,
        },
    };
    (discovery, libtest_args, output_mode)
}

pub(super) fn detect_output_mode(libtest_args: &[String]) -> UnitOutputMode {
    let has_quiet = libtest_args
        .iter()
        .any(|arg| arg == "--quiet" || arg == "-q");
    let requests_output = libtest_args
        .iter()
        .any(|arg| arg == "--nocapture" || arg == "--show-output");
    if has_quiet && !requests_output {
        UnitOutputMode::Compact
    } else {
        UnitOutputMode::Verbose
    }
}

/// Rewrite the planner-injected leading `--test-threads=<N>` flag to the
/// per-binary thread budget while leaving any later user-passthrough flags
/// untouched.
pub(super) fn rewrite_libtest_threads(libtest_args: &[String], per_binary: usize) -> Vec<String> {
    let mut adjusted = libtest_args.to_vec();
    if let Some(first) = adjusted.first_mut() {
        if first.starts_with("--test-threads=") {
            *first = format!("--test-threads={per_binary}");
        }
    }
    adjusted
}

#[derive(Deserialize)]
struct CargoJsonArtifact {
    reason: String,
    #[serde(default)]
    manifest_path: Option<String>,
    #[serde(default)]
    target: Option<CargoJsonTarget>,
    #[serde(default)]
    profile: Option<CargoJsonProfile>,
    #[serde(default)]
    executable: Option<String>,
}

#[derive(Deserialize)]
struct CargoJsonTarget {
    name: String,
    #[serde(default)]
    kind: Vec<String>,
}

#[derive(Deserialize)]
struct CargoJsonProfile {
    #[serde(default)]
    test: bool,
}

/// Parse compiled test executables from Cargo's `--message-format=json*` stream.
pub(super) fn parse_cargo_test_executables(
    json_stdout: &[u8],
    stage_kind: UnitStageKind,
    workspace_root: &Path,
    libtest_args: &[String],
    output_mode: UnitOutputMode,
) -> Vec<UnitTestBinary> {
    let mut binaries = Vec::new();
    for raw_line in String::from_utf8_lossy(json_stdout).lines() {
        let trimmed = raw_line.trim();
        if !trimmed.starts_with('{') {
            continue;
        }
        let Ok(artifact) = serde_json::from_str::<CargoJsonArtifact>(trimmed) else {
            continue;
        };
        if artifact.reason != "compiler-artifact" {
            continue;
        }
        if !artifact.profile.is_some_and(|p| p.test) {
            continue;
        }
        let Some(executable_str) = artifact.executable.filter(|s| !s.is_empty()) else {
            continue;
        };
        let executable = PathBuf::from(&executable_str);
        let manifest_dir = artifact
            .manifest_path
            .as_deref()
            .and_then(|p| Path::new(p).parent())
            .map_or_else(|| workspace_root.to_path_buf(), Path::to_path_buf);
        let (target_name, target_kind) = match artifact.target {
            Some(target) => (
                target.name,
                TargetArtifactKind::parse(target.kind.first().map(String::as_str)),
            ),
            None => (
                executable
                    .file_stem()
                    .map_or_else(|| "test".to_string(), |s| s.to_string_lossy().into_owned()),
                TargetArtifactKind::Other,
            ),
        };
        let size_bytes = std::fs::metadata(&executable).map_or(0, |meta| meta.len());
        binaries.push(UnitTestBinary {
            stage: stage_kind,
            target_name,
            target_kind,
            executable,
            manifest_dir,
            libtest_args: libtest_args.to_vec(),
            output_mode,
            size_bytes,
        });
    }
    binaries
}

/// Sort binaries longest-processing-time first (larger compiled binaries tend
/// to carry more tests and dominate the tail), with deterministic tie-breaking.
pub(super) fn sort_binaries_for_scheduling(binaries: &mut [UnitTestBinary]) {
    binaries.sort_by(|a, b| {
        b.size_bytes
            .cmp(&a.size_bytes)
            .then_with(|| a.stage.cmp(&b.stage))
            .then_with(|| a.target_name.cmp(&b.target_name))
            .then_with(|| a.target_kind.cmp(&b.target_kind))
            .then_with(|| a.executable.cmp(&b.executable))
    });
}

/// Run the modular `--stage unit-tests` stage group by discovering all compiled
/// test binaries for `unit-lib-bins` (and `unit-guards` if present) and
/// executing them concurrently with per-binary output buffering.
pub(super) async fn run_unit_tests(
    factory: &StageCommandFactory,
    plan: &CiTestPlan,
    hooks: &mut impl PeerStageHooks,
) -> Result<i32, SoldrError> {
    let total_started = Instant::now();
    let lib_bins = stage_named(plan, "unit-lib-bins")?;
    let guards = stage_named(plan, "unit-guards").ok();

    let mut stage_list: Vec<&Stage> = vec![lib_bins];
    if let Some(guards_stage) = guards {
        stage_list.push(guards_stage);
    }

    let discovery_started = Instant::now();
    let mut binaries = Vec::new();
    for stage in &stage_list {
        let discovered = discover_stage_binaries(factory, stage).await?;
        match discovered {
            DiscoveryResult::Binaries(mut found) => binaries.append(&mut found),
            DiscoveryResult::Failed(code) => return Ok(code),
        }
    }
    sort_binaries_for_scheduling(&mut binaries);
    let total_budget = resolve_total_thread_budget(plan);
    let parallelism = compute_parallelism(total_budget, binaries.len());
    eprintln!(
        "soldr ci-test: unit-tests discovered {} test binaries in {} ms (parallel={}, per-binary-threads={})",
        binaries.len(),
        discovery_started.elapsed().as_millis(),
        parallelism.max_parallel_binaries,
        parallelism.per_binary_test_threads,
    );

    if binaries.is_empty() {
        report_unit_completion(&stage_list, total_started.elapsed());
        return Ok(0);
    }

    let runner_prefix = factory.unit_test_runner_prefix()?;
    let capacity_root = {
        let paths = crate::core::SoldrPaths::new()?;
        crate::core::lint_priority::root_marker(&paths.root)?
    };
    let admission_env = factory.nextest_admission.stage_env();
    let exec_ctx = Arc::new(BinaryExecContext {
        runner_prefix,
        admission_env,
        capacity_root,
        per_binary_threads: parallelism.per_binary_test_threads,
    });

    if let Err(error) = hooks.before_spawn(lib_bins) {
        hooks.after_exit(lib_bins);
        return Err(error);
    }
    let run_result =
        run_binaries_parallel(binaries, parallelism.max_parallel_binaries, move |binary| {
            run_single_unit_binary(&binary, &exec_ctx)
        })
        .await;
    hooks.after_exit(lib_bins);

    let (final_code, totals) = run_result?;
    let elapsed = total_started.elapsed();
    println!(
        "soldr ci-test: unit-tests summary: {} binaries ({} passed, {} failed), {} passed, {} failed, {} ignored, {} filtered out in {:.2}s",
        totals.binaries_total,
        totals.binaries_passed,
        totals.binaries_failed,
        totals.passed,
        totals.failed,
        totals.ignored,
        totals.filtered_out,
        elapsed.as_secs_f64(),
    );
    report_unit_completion(&stage_list, elapsed);
    Ok(final_code)
}

fn report_unit_completion(stages: &[&Stage], elapsed: Duration) {
    if stages.len() == 1 {
        eprintln!(
            "soldr ci-test: stage `{}` completed in {} ms",
            stages[0].name,
            elapsed.as_millis()
        );
    } else {
        let names: Vec<&str> = stages.iter().map(|stage| stage.name.as_str()).collect();
        eprintln!(
            "soldr ci-test: stage group [{}] completed in {} ms",
            names.join(", "),
            elapsed.as_millis()
        );
    }
}

enum DiscoveryResult {
    Binaries(Vec<UnitTestBinary>),
    Failed(i32),
}

async fn discover_stage_binaries(
    factory: &StageCommandFactory,
    stage: &Stage,
) -> Result<DiscoveryResult, SoldrError> {
    let (discovery_stage, libtest_args, output_mode) = build_discovery_stage(stage);
    let mut child = factory.spawn_with_piped_stdout(&discovery_stage)?;
    let stderr_tap =
        super::super::warning_gate::StderrTap::attach_for_stage(&stage.name, child.stderr.take());
    let stdout_pipe = child.stdout.take();
    let stdout_reader = std::thread::spawn(move || read_pipe_to_end(stdout_pipe));
    let (status, stdout_bytes, warnings) = kernal_api::rt::tokio::task::spawn_blocking(move || {
        let status =
            crate::platform::wait::wait_for(&mut child, crate::platform::wait::LONG_CHILD)?;
        let stdout_bytes = join_pipe_reader(stdout_reader, "discovery stdout");
        let warnings = stderr_tap.finish();
        Ok::<_, std::io::Error>((status, stdout_bytes, warnings))
    })
    .await
    .map_err(std::io::Error::other)??;
    let code = super::super::warning_gate::enforce_stage_warnings(
        &stage.name,
        exit_code(status),
        &warnings,
    );
    if code != 0 {
        return Ok(DiscoveryResult::Failed(code));
    }
    let stage_kind = UnitStageKind::from_stage_name(&stage.name);
    let binaries = parse_cargo_test_executables(
        &stdout_bytes,
        stage_kind,
        &factory.workspace_root,
        &libtest_args,
        output_mode,
    );
    Ok(DiscoveryResult::Binaries(binaries))
}

pub(super) struct BinaryExecContext {
    pub(super) runner_prefix: Vec<PathBuf>,
    pub(super) admission_env: Vec<(EnvKey, String)>,
    pub(super) capacity_root: String,
    pub(super) per_binary_threads: usize,
}

fn run_single_unit_binary(
    binary: &UnitTestBinary,
    ctx: &BinaryExecContext,
) -> Result<UnitBinaryOutcome, SoldrError> {
    let started = Instant::now();
    let adjusted_args = rewrite_libtest_threads(&binary.libtest_args, ctx.per_binary_threads);
    let mut command = build_unit_binary_command(binary, ctx, &adjusted_args)?;
    let mut child = super::spawn_unit_binary_command(&mut command, &binary.executable)?;
    let outcome = collect_child_output(binary, &mut child, started)?;
    Ok(outcome)
}

pub(super) fn build_unit_binary_command(
    binary: &UnitTestBinary,
    ctx: &BinaryExecContext,
    libtest_args: &[String],
) -> Result<std::process::Command, SoldrError> {
    let (program, rendered_args): (&Path, Vec<OsString>) =
        if let Some((first, rest)) = ctx.runner_prefix.split_first() {
            let mut args = Vec::with_capacity(rest.len() + 1 + libtest_args.len());
            args.extend(rest.iter().map(|p| p.as_os_str().to_os_string()));
            args.push(binary.executable.as_os_str().to_os_string());
            args.extend(libtest_args.iter().map(OsString::from));
            (first.as_path(), args)
        } else {
            let args = libtest_args.iter().map(OsString::from).collect();
            (binary.executable.as_path(), args)
        };
    let mut command = crate::core::tools::passthrough::PassthroughCommand::from_program(
        crate::core::tools::passthrough::PassthroughKind::TestCapacityRunner,
        program,
    )?
    .render_request(crate::core::tools::passthrough::PassthroughRequest {
        env_policy: ChildEnvPolicy::Passthrough,
        forwarded: crate::core::tools::passthrough::ForwardedArgv::OsStrings(&rendered_args),
        working_dir: Some(&binary.manifest_dir),
    });
    command
        .env_key(EnvKey::CargoManifestDir, &binary.manifest_dir)
        .env_key(EnvKey::SoldrCanonical, "off")
        .env_key(EnvKey::SoldrNextestStageCapacityRoot, &ctx.capacity_root)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    configure_stage_cache_lifecycle(&mut command);
    for (key, value) in &ctx.admission_env {
        if *key == EnvKey::SoldrNextestTestMemoryCeilingBytes {
            continue;
        }
        command.env_key(*key, value);
    }
    command.env_remove_key(EnvKey::SoldrNextestTestMemoryCeilingBytes);
    crate::cargo_front_door::configure_cargo_child_for_timeout(&mut command);
    // Unit test binaries must NOT inherit SOLDR_INTERNAL_INHERIT_PROCESS_GROUP=1:
    // tests inside `soldr_cli::ci_test::execute` spawn sibling child trees and
    // assert that `configure_cargo_child_for_timeout` places each child in its
    // own process group so cancellation reaps the sibling tree promptly.
    command.env_remove_key(EnvKey::SoldrInternalInheritProcessGroup);
    // Unit & guard test binaries model fresh user sessions, not re-entries
    // beneath the outer `soldr ci-test` driver. Scrub the outer driver's
    // re-entrancy provenance so tests invoking `$CARGO` (which under the CI
    // Cargo guard re-enters `soldr cargo`) or `soldr` directly are not rejected
    // under `SOLDR_REENTRANCY_GUARD=strict`, while leaving
    // `SOLDR_REENTRANCY_GUARD` itself live for any real re-entry inside a test.
    command.env_remove_key(EnvKey::InSoldrPid);
    command.env_remove_key(EnvKey::InSoldrRole);
    Ok(command)
}

pub(super) fn collect_child_output(
    binary: &UnitTestBinary,
    child: &mut Child,
    started: Instant,
) -> Result<UnitBinaryOutcome, SoldrError> {
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let stdout_reader = std::thread::spawn(move || read_pipe_to_end(stdout_pipe));
    let stderr_reader = std::thread::spawn(move || read_pipe_to_end(stderr_pipe));
    let status = crate::platform::wait::wait_for(child, crate::platform::wait::LONG_CHILD)?;
    let stdout = join_pipe_reader(stdout_reader, "unit binary stdout");
    let stderr = join_pipe_reader(stderr_reader, "unit binary stderr");
    let summary = parse_libtest_summary(&stdout);
    Ok(UnitBinaryOutcome {
        binary: binary.clone(),
        exit_code: exit_code(status),
        elapsed: started.elapsed(),
        stdout,
        stderr,
        summary,
    })
}

fn read_pipe_to_end<R: Read>(pipe: Option<R>) -> Vec<u8> {
    let Some(mut reader) = pipe else {
        return Vec::new();
    };
    let mut buf = Vec::new();
    let _ = reader.read_to_end(&mut buf);
    buf
}

fn join_pipe_reader(handle: std::thread::JoinHandle<Vec<u8>>, label: &str) -> Vec<u8> {
    match crate::platform::wait::join_for(handle, crate::platform::wait::HELPER_JOIN) {
        Ok(bytes) => bytes,
        Err((_, error)) => {
            eprintln!("warning: soldr ci-test: failed to join {label} reader: {error}");
            Vec::new()
        }
    }
}

/// Run a list of unit test binaries with bounded concurrency (`--no-fail-fast`),
/// reporting each binary atomically as it completes.
pub(super) async fn run_binaries_parallel<F>(
    binaries: Vec<UnitTestBinary>,
    max_parallel: usize,
    executor: F,
) -> Result<(i32, UnitRunTotals), SoldrError>
where
    F: Fn(UnitTestBinary) -> Result<UnitBinaryOutcome, SoldrError> + Send + Sync + 'static,
{
    let semaphore = Arc::new(kernal_api::rt::tokio::sync::Semaphore::new(
        max_parallel.max(1),
    ));
    let executor = Arc::new(executor);
    let mut join_set = kernal_api::rt::tokio::task::JoinSet::new();

    for binary in binaries {
        let permit = Arc::clone(&semaphore)
            .acquire_owned()
            .await
            .map_err(|error| SoldrError::InvalidConfiguration {
                message: format!("soldr ci-test: unit runner semaphore closed: {error}"),
            })?;
        let exec = Arc::clone(&executor);
        join_set.spawn_blocking(move || {
            let outcome = exec(binary);
            drop(permit);
            outcome
        });
    }

    let mut totals = UnitRunTotals::default();
    let mut first_failure: Option<i32> = None;
    let mut first_error: Option<SoldrError> = None;

    while let Some(joined) = join_set.join_next().await {
        match joined {
            Ok(Ok(outcome)) => {
                totals.record(&outcome);
                if outcome.exit_code != 0 && first_failure.is_none() {
                    first_failure = Some(outcome.exit_code);
                }
                emit_outcome(&outcome);
            }
            Ok(Err(error)) => {
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
            Err(join_err) => {
                if first_error.is_none() {
                    first_error = Some(SoldrError::InvalidConfiguration {
                        message: format!("soldr ci-test: unit runner task failed: {join_err}"),
                    });
                }
            }
        }
    }

    if let Some(error) = first_error {
        return Err(error);
    }
    Ok((first_failure.unwrap_or(0), totals))
}

fn emit_outcome(outcome: &UnitBinaryOutcome) {
    let formatted = format_outcome_report(outcome);
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(formatted.as_bytes());
    let _ = out.flush();
}

/// Format one binary's report atomically:
/// - Compact + pass: 1 crisp summary line.
/// - Any failure: failure header + complete buffered stdout & stderr.
/// - Verbose + pass: header + complete buffered stdout & stderr.
pub(super) fn format_outcome_report(outcome: &UnitBinaryOutcome) -> String {
    let stage = outcome.binary.stage.as_str();
    let label = outcome.binary.label();
    let secs = outcome.elapsed.as_secs_f64();

    if outcome.exit_code == 0 && outcome.binary.output_mode == UnitOutputMode::Compact {
        return match &outcome.summary {
            Some(summary) => format!(
                "  PASS [{stage}] {label}: {} passed; {} failed; {} ignored; {} filtered out ({secs:.2}s)\n",
                summary.passed, summary.failed, summary.ignored, summary.filtered_out
            ),
            None => format!("  PASS [{stage}] {label} ({secs:.2}s)\n"),
        };
    }

    let mut report = String::new();
    if outcome.exit_code == 0 {
        report.push_str(&format!("  PASS [{stage}] {label} ({secs:.2}s)\n"));
    } else {
        report.push_str(&format!(
            "  FAIL [{stage}] {label} (exit {}, {secs:.2}s)\n",
            outcome.exit_code
        ));
    }
    if !outcome.stdout.is_empty() {
        report.push_str(&format!("--- stdout ({label}) ---\n"));
        report.push_str(&String::from_utf8_lossy(&outcome.stdout));
        if !report.ends_with('\n') {
            report.push('\n');
        }
    }
    if !outcome.stderr.is_empty() {
        report.push_str(&format!("--- stderr ({label}) ---\n"));
        report.push_str(&String::from_utf8_lossy(&outcome.stderr));
        if !report.ends_with('\n') {
            report.push('\n');
        }
    }
    report
}

/// Extract the final libtest `test result:` summary line from a binary's stdout.
pub(super) fn parse_libtest_summary(stdout: &[u8]) -> Option<LibtestSummary> {
    let text = String::from_utf8_lossy(stdout);
    let summary_line = text.lines().rev().map(strip_ansi_csi).find_map(|line| {
        let trimmed = line.trim();
        trimmed
            .strip_prefix("test result:")
            .map(|rest| rest.trim().to_string())
    })?;
    let passed = extract_labeled_count(&summary_line, "passed").unwrap_or(0);
    let failed = extract_labeled_count(&summary_line, "failed").unwrap_or(0);
    let ignored = extract_labeled_count(&summary_line, "ignored").unwrap_or(0);
    let filtered_out = extract_labeled_count(&summary_line, "filtered out").unwrap_or(0);
    Some(LibtestSummary {
        passed,
        failed,
        ignored,
        filtered_out,
    })
}

fn extract_labeled_count(line: &str, label: &str) -> Option<u64> {
    let idx = line.find(label)?;
    let prefix = line[..idx].trim_end();
    let digits = prefix.rsplit(|c: char| !c.is_ascii_digit()).next()?;
    digits.parse::<u64>().ok()
}

fn strip_ansi_csi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut bytes = input.bytes().peekable();
    while let Some(b) = bytes.next() {
        if b == 0x1b && bytes.peek() == Some(&b'[') {
            bytes.next();
            for next in bytes.by_ref() {
                if (0x40..=0x7e).contains(&next) {
                    break;
                }
            }
            continue;
        }
        out.push(b as char);
    }
    out
}

#[cfg(test)]
#[path = "execute_unit_runner_tests.rs"]
mod tests;
