//! Bounded concurrent execution for independent `soldr lint` compile steps
//! (Wave 0 S2+S4, soldr#4519).
//!
//! Host `clippy`, host `dylint`, and cross-target `clippy`/`dylint` steps do
//! not depend on each other's outputs. Running them concurrently with disjoint
//! `CARGO_TARGET_DIR`s for cross targets eliminates Cargo `.cargo-lock`
//! serialization while sharing the single embedded `soldr-daemon` + zccache
//! store.

use crate::cargo_front_door;
use crate::cargo_front_door::porcelain_lint::StepOutcome;
use crate::core::CommandEnvExt as _;
use crate::core::SoldrError;
use crate::lint_memory::LintPlan;
use crate::lint_steps::{cargo_step_command, describe_command, spawn_guarded, PlannedStep};
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const GIB: u64 = 1024 * 1024 * 1024;
/// Finished Dylint directories of large workspaces reach 2.1 GiB (soldr#5338).
pub(crate) const ESTIMATED_CROSS_TARGET_DIR_BYTES: u64 = 3 * GIB;
const WORKSPACE_DISK_HEADROOM_BYTES: u64 = 2 * GIB;
const CI_MAX_CROSS_TARGETS: usize = 2;
/// Free space from which `CI_MAX_CROSS_TARGETS` no longer applies on small
/// hosted runners. Forge Dell and high-vCPU hosts use `disk_cap` directly
/// instead of this threshold (soldr#5558).
const AMPLE_CI_DISK_BYTES: u64 = 128 * GIB;
const HIGH_VCPU_THRESHOLD: usize = 16;
const DEFAULT_MAX_CROSS_TARGETS: usize = 3;
/// Cap unbounded local high-vCPU cross-target fan-out so parallel worktrees on
/// one workstation do not simultaneously launch 12+ disjoint target trees
/// unless `SOLDR_LINT_MAX_CROSS_TARGETS` is explicit or running on Forge Dell
/// / ample-disk CI (LINT-02 / soldr#5767).
const DEFAULT_HIGH_VCPU_MAX_CROSS_TARGETS: usize = 8;
/// Floor for per-lane `CARGO_BUILD_JOBS` when running multiple concurrent lint
/// lanes so N parallel Cargo children do not oversubscribe the host across
/// multiple worktrees (`ADV5-09`).
const MIN_PER_LANE_CARGO_BUILD_JOBS: usize = 1;
const POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Refcounted in-process active-build guard backed by [`AtomicUsize`]
/// (`ADV5-10`).
///
/// Replaces bare boolean toggles so concurrent in-process callers never
/// prematurely clear `build_active` while sibling steps are still running.
static IN_PROCESS_BUILD_REFCOUNT: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

#[must_use]
pub(crate) struct InProcessBuildGuard {
    _private: (),
}

impl InProcessBuildGuard {
    pub(crate) fn acquire() -> Self {
        let prev = IN_PROCESS_BUILD_REFCOUNT.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        if prev == 0 {
            crate::cache_lib::build_active::set(true);
        }
        Self { _private: () }
    }

    #[cfg(test)]
    pub(crate) fn active_count() -> usize {
        IN_PROCESS_BUILD_REFCOUNT.load(std::sync::atomic::Ordering::Acquire)
    }
}

impl Drop for InProcessBuildGuard {
    fn drop(&mut self) {
        let prev = IN_PROCESS_BUILD_REFCOUNT.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
        if prev == 1 {
            crate::cache_lib::build_active::set(false);
        }
    }
}

/// Typed cross-target concurrency policy thresholds (soldr#5122, soldr#5338,
/// soldr#5479, soldr#5558, LINT-02 / soldr#5767).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CrossTargetConcurrencyPolicy {
    pub(crate) estimated_dir_bytes: u64,
    pub(crate) disk_headroom_bytes: u64,
    pub(crate) ample_ci_disk_bytes: u64,
    pub(crate) high_vcpu_threshold: usize,
    pub(crate) ci_max_cross_targets: usize,
    pub(crate) default_max_cross_targets: usize,
    pub(crate) high_vcpu_max_cross_targets: usize,
}

pub(crate) const DEFAULT_CROSS_TARGET_POLICY: CrossTargetConcurrencyPolicy =
    CrossTargetConcurrencyPolicy {
        estimated_dir_bytes: ESTIMATED_CROSS_TARGET_DIR_BYTES,
        disk_headroom_bytes: WORKSPACE_DISK_HEADROOM_BYTES,
        ample_ci_disk_bytes: AMPLE_CI_DISK_BYTES,
        high_vcpu_threshold: HIGH_VCPU_THRESHOLD,
        ci_max_cross_targets: CI_MAX_CROSS_TARGETS,
        default_max_cross_targets: DEFAULT_MAX_CROSS_TARGETS,
        high_vcpu_max_cross_targets: DEFAULT_HIGH_VCPU_MAX_CROSS_TARGETS,
    };

/// A completed step from a parallel wave, preserving its original index in the
/// wave so callers can record and report steps in deterministic planned order.
pub(crate) struct ParallelStepResult {
    pub(crate) index: usize,
    pub(crate) label: String,
    pub(crate) command_line: String,
    pub(crate) args: Vec<String>,
    pub(crate) outcome: StepOutcome,
    pub(crate) output: Vec<u8>,
    pub(crate) evidence_key: String,
}

/// Offline attestation supplies the complete child environment and a private
/// verdict-key sink. Ordinary waves retain their existing preparation.
pub(crate) struct AttestationChild {
    pub(crate) command: Command,
    pub(crate) key_file: kernal_api::fs::TemporaryFile,
}

pub(crate) enum WaveMode<'a> {
    Standard(crate::front_door_policy::ProgressVerbosity),
    Attestation(&'a mut [AttestationChild]),
}

/// The Cargo target directory a step locks, or `None` when it locks none.
///
/// Attestation runs a step only while no active step locks the same directory
/// (soldr#4777). Cross-target steps get the same disjoint
/// `lint-targets/<subcommand>-<target>` directory the standard wave assigns,
/// host Dylint builds under `<base>/dylint`, and host Clippy keeps `<base>`.
/// Scheduling follows the directory, not the compiler: once Clippy and Dylint
/// share one pinned nightly, a toolchain label can no longer tell them apart.
fn target_lock(step: &PlannedStep, base_target_dir: &Path) -> Option<PathBuf> {
    let PlannedStep::Cargo { args, .. } = step else {
        return None;
    };
    match cargo_front_door::first_cargo_subcommand(args) {
        Some("fmt") => None,
        subcommand => Some(
            disjoint_target_dir(base_target_dir, args).unwrap_or_else(|| {
                if subcommand == Some("dylint") {
                    base_target_dir.join("dylint")
                } else {
                    base_target_dir.to_path_buf()
                }
            }),
        ),
    }
}

/// Outcome of running a parallel wave of lint steps.
pub(crate) struct ParallelWaveOutcome {
    /// Completed steps ordered by their planned index.
    pub(crate) results: Vec<ParallelStepResult>,
    /// Index into `results` of the step that failed first, if any.
    pub(crate) failed_result_index: Option<usize>,
}

/// True when `step` is a read-only compile lint (`clippy` or `dylint`) that
/// can run concurrently with sibling compile lints.
pub(crate) fn is_parallelizable_step(step: &PlannedStep) -> bool {
    matches!(
        step,
        PlannedStep::Cargo { args, .. }
            if matches!(
                cargo_front_door::first_cargo_subcommand(args),
                Some("clippy" | "dylint")
            )
    )
}

/// Decide whether completed ephemeral `target/lint-targets/<tool>-<target>`
/// directories should be deleted immediately on check exit (soldr#5122).
///
/// Defaults ON when `CI=true`, OFF locally, and always honors an explicit
/// `SOLDR_LINT_PRUNE_TARGETS=0|1` override.
pub(crate) fn should_prune_lint_targets(explicit: Option<&str>, ci: Option<&str>) -> bool {
    if let Some(value) = explicit.filter(|raw| !raw.trim().is_empty()) {
        if crate::core::env_flag::flag_value(value) {
            return true;
        }
        if crate::core::env_flag::is_off_value(value) {
            return false;
        }
    }
    ci.is_some_and(crate::core::env_flag::foreign_flag_value)
}

fn prune_lint_targets_enabled() -> bool {
    let explicit = crate::core::EnvKey::SoldrLintPruneTargets.var().ok();
    let ci = crate::core::EnvKey::Ci.var().ok();
    should_prune_lint_targets(explicit.as_deref(), ci.as_deref())
}

/// Eagerly parsed hardware & environment snapshot for cross-target concurrency
/// (soldr#5479, soldr#5558).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CrossTargetConcurrencyInput {
    pub(crate) concurrency: usize,
    pub(crate) cpu_count: usize,
    pub(crate) available_disk_bytes: Option<u64>,
    pub(crate) is_ci: bool,
    pub(crate) is_forge_dell: bool,
    pub(crate) explicit: Option<usize>,
}

/// Bound simultaneous disjoint `target/lint-targets/*` directories (soldr#5122,
/// soldr#5338, soldr#5479, soldr#5558) from workspace free space, CI/Dell/vCPU
/// policy, and explicit override.
///
/// On a Forge Dell (whose `@soldr-gates` volume carries a 96 GiB `DISK_LIMIT`)
/// or high-vCPU (`>= 16`) host with known free space, `disk_cap` and
/// `concurrency` govern directly instead of gating on the `128 GiB` cliff;
/// small hosted CI runners still require `>= 128 GiB` free to lift
/// `CI_MAX_CROSS_TARGETS`.
pub(crate) fn compute_max_cross_targets_from_input(input: CrossTargetConcurrencyInput) -> usize {
    compute_max_cross_targets_with_policy(input, DEFAULT_CROSS_TARGET_POLICY)
}

pub(crate) fn compute_max_cross_targets_with_policy(
    input: CrossTargetConcurrencyInput,
    policy: CrossTargetConcurrencyPolicy,
) -> usize {
    let concurrency = input.concurrency.max(1);
    if let Some(cap) = input.explicit.filter(|&value| value > 0) {
        return cap.min(concurrency).max(1);
    }
    let has_disk_probe = input.available_disk_bytes.is_some();
    let ample_ci_disk = input
        .available_disk_bytes
        .is_some_and(|bytes| bytes >= policy.ample_ci_disk_bytes);
    let high_vcpu = input.cpu_count >= policy.high_vcpu_threshold;
    let policy_cap = if has_disk_probe && (input.is_forge_dell || (input.is_ci && ample_ci_disk)) {
        concurrency
    } else if has_disk_probe && high_vcpu {
        policy.high_vcpu_max_cross_targets
    } else if input.is_ci {
        policy.ci_max_cross_targets
    } else {
        policy.default_max_cross_targets
    };
    let disk_cap = match input.available_disk_bytes {
        Some(bytes) => {
            let usable = bytes.saturating_sub(policy.disk_headroom_bytes);
            usize::try_from((usable / policy.estimated_dir_bytes.max(1)).max(1))
                .unwrap_or(usize::MAX)
        }
        None => policy_cap,
    };
    concurrency.min(policy_cap).min(disk_cap).max(1)
}

/// Bound simultaneous disjoint `target/lint-targets/*` directories (soldr#5122)
/// from workspace free space, CI vs local policy, and explicit override.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "used by lint_steps_parallel unit tests")
)]
pub(crate) fn compute_max_cross_targets(
    concurrency: usize,
    available_disk_bytes: Option<u64>,
    is_ci: bool,
    explicit: Option<usize>,
) -> usize {
    compute_max_cross_targets_from_input(CrossTargetConcurrencyInput {
        concurrency,
        cpu_count: 4,
        available_disk_bytes,
        is_ci,
        is_forge_dell: false,
        explicit,
    })
}

fn resolve_max_cross_targets(concurrency: usize, base_target_dir: &Path) -> usize {
    let explicit = crate::core::EnvKey::SoldrLintMaxCrossTargets
        .var()
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|&value| value > 0);
    let is_ci = crate::core::EnvKey::Ci
        .var()
        .ok()
        .is_some_and(|value| crate::core::env_flag::foreign_flag_value(&value));
    let is_forge_dell = [
        crate::core::EnvKey::ForgeCi,
        crate::core::EnvKey::SoldrRemoteGate,
        crate::core::EnvKey::SoldrForgeWorkerBuild,
    ]
    .iter()
    .any(|key| {
        key.var()
            .ok()
            .is_some_and(|value| crate::core::env_flag::flag_value(&value))
    });
    let cpu_count = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(4);
    let probe = cargo_front_door::existing_filesystem_probe_path(base_target_dir);
    let available_disk_bytes = cargo_front_door::available_space(&probe).ok();
    compute_max_cross_targets_from_input(CrossTargetConcurrencyInput {
        concurrency,
        cpu_count,
        available_disk_bytes,
        is_ci,
        is_forge_dell,
        explicit,
    })
}

fn disjoint_target_dir_for_step(step: &PlannedStep, base_target_dir: &Path) -> Option<PathBuf> {
    let PlannedStep::Cargo { args, .. } = step else {
        return None;
    };
    disjoint_target_dir(base_target_dir, args)
}

fn prune_ephemeral_target_dir(base_target_dir: &Path, target_dir: &Path) {
    let lint_targets_root = base_target_dir.join("lint-targets");
    if target_dir.parent() != Some(lint_targets_root.as_path()) {
        return;
    }
    if let Err(err) = crate::cache_lib::artifact_lease::remove_dir_all_exclusive(target_dir) {
        if err.kind() != std::io::ErrorKind::NotFound {
            eprintln!(
                "soldr lint: warning: failed to prune ephemeral target dir {}: {err}",
                target_dir.display()
            );
        }
    }
}

/// Resolve the workspace's base target directory without spawning `cargo metadata`.
pub(crate) fn find_base_target_dir(cwd: &Path) -> PathBuf {
    find_base_target_dir_from(cwd, crate::core::EnvKey::CargoTargetDir.get_os())
}

/// [`find_base_target_dir`] with `CARGO_TARGET_DIR` as an argument.
fn find_base_target_dir_from(cwd: &Path, explicit: Option<std::ffi::OsString>) -> PathBuf {
    if let Some(explicit) = explicit.filter(|v| !v.is_empty()) {
        let path = PathBuf::from(explicit);
        return if path.is_absolute() {
            path
        } else {
            cwd.join(path)
        };
    }
    let mut nearest_manifest_dir: Option<PathBuf> = None;
    for ancestor in cwd.ancestors() {
        let manifest = ancestor.join("Cargo.toml");
        if manifest.is_file() {
            if nearest_manifest_dir.is_none() {
                nearest_manifest_dir = Some(ancestor.to_path_buf());
            }
            if let Ok(contents) = std::fs::read_to_string(&manifest) {
                if contents.lines().any(|line| line.trim() == "[workspace]") {
                    return ancestor.join("target");
                }
            }
        }
    }
    nearest_manifest_dir
        .unwrap_or_else(|| cwd.to_path_buf())
        .join("target")
}

fn sanitize_target_segment(target: &str) -> String {
    target
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect()
}

/// Assign a disjoint `CARGO_TARGET_DIR` for cross-target lint steps so sibling
/// Cargo invocations never contend on `.cargo-lock`.
///
/// Host `clippy` keeps the base target dir warm; host `dylint` already uses
/// `<base>/dylint/target/<toolchain>` (disjoint from host `clippy`).
/// Multi-target batched steps get a deterministic `batch-*` directory so they
/// never collide with single-target steps.
pub(crate) fn disjoint_target_dir(base_target_dir: &Path, args: &[String]) -> Option<PathBuf> {
    let parsed = soldr_core::cargo_args::ParsedCargoInvocation::parse(args);
    if parsed.has_target_dir_flag {
        return None;
    }
    let targets = parsed.effective_targets();
    if targets.is_empty() {
        return None;
    }
    let subcommand = parsed.raw_subcommand(args)?;
    let suffix = if targets.len() == 1 {
        sanitize_target_segment(&targets[0])
    } else {
        let joined: Vec<String> = targets
            .iter()
            .map(|target| sanitize_target_segment(target))
            .collect();
        format!("batch-{}", joined.join("__"))
    };
    Some(
        base_target_dir
            .join("lint-targets")
            .join(format!("{subcommand}-{suffix}")),
    )
}

#[cfg(test)]
fn has_explicit_target_dir(args: &[String]) -> bool {
    soldr_core::cargo_args::ParsedCargoInvocation::parse(args).has_target_dir_flag
}

struct RunningStep {
    index: usize,
    label: String,
    command_line: String,
    args: Vec<String>,
    child: Child,
    output_file: File,
    started: Instant,
    ephemeral_target_dir: Option<PathBuf>,
}

impl RunningStep {
    fn finish(
        self,
        exit_code: i32,
        mode: &WaveMode<'_>,
        ctx: &WaveLaunchContext<'_>,
    ) -> Result<ParallelStepResult, SoldrError> {
        let elapsed = self.started.elapsed();
        let output = read_output_file(self.output_file);
        if ctx.verbose_progress {
            eprintln!(
                "soldr lint: `{}` finished (exit {exit_code}) in {:.2}s",
                self.label,
                elapsed.as_secs_f64()
            );
        }
        let evidence_key = match mode {
            WaveMode::Standard(_) => String::new(),
            WaveMode::Attestation(children) => {
                std::fs::read_to_string(children[self.index].key_file.path())
                    .map_err(|err| SoldrError::Other(format!("lint: reading verdict key: {err}")))?
            }
        };
        if ctx.prune_ephemeral_targets {
            if let Some(dir) = self.ephemeral_target_dir.as_deref() {
                prune_ephemeral_target_dir(ctx.base_target_dir, dir);
            }
        }
        Ok(ParallelStepResult {
            index: self.index,
            outcome: StepOutcome {
                name: self.label.clone(),
                exit_code,
                duration_ms: u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
            },
            label: self.label,
            command_line: self.command_line,
            args: self.args,
            output,
            evidence_key,
        })
    }
}

/// Compute the per-lane `CARGO_BUILD_JOBS` cap for a parallel lint wave
/// (LINT-02 / soldr#5767, `ADV5-09`).
///
/// When `active_lanes > 1`, bounds each concurrent Cargo child to
/// `max(1, compile_slots / active_lanes)` so N concurrent Cargo processes do
/// not spawn `N * cpus` blocked `soldr-dylint` / `rustc` wrapper children even
/// under 8-worktree host contention. Returns `None` for single-lane waves or
/// when the caller explicitly set `CARGO_BUILD_JOBS` or passed `-j` / `--jobs`.
pub(crate) fn compute_per_lane_cargo_build_jobs(
    active_lanes: usize,
    compile_slots: usize,
    explicit_env: Option<&str>,
    args: &[String],
) -> Option<usize> {
    if active_lanes <= 1 {
        return None;
    }
    if explicit_env.is_some_and(|raw| !raw.trim().is_empty()) {
        return None;
    }
    if has_explicit_jobs_arg(args) {
        return None;
    }
    Some((compile_slots.max(1) / active_lanes).max(MIN_PER_LANE_CARGO_BUILD_JOBS))
}

fn has_explicit_jobs_arg(args: &[String]) -> bool {
    let is_dylint = cargo_front_door::first_cargo_subcommand(args) == Some("dylint");
    for arg in args {
        if arg == "--" {
            if !is_dylint {
                break;
            }
            continue;
        }
        if arg == "-j"
            || arg == "--jobs"
            || arg.starts_with("--jobs=")
            || (arg.starts_with("-j") && arg.len() > 2)
        {
            return true;
        }
    }
    false
}

/// Pure host-cap + multi-worktree compile slot resolver (`ADV5-09`).
///
/// Honors `SOLDR_HOST_MAX_PARALLEL_COMPILES`, `SOLDR_JOBS`, and active peer
/// build leases so 8 concurrent worktrees divide host compile slots cleanly.
pub(crate) fn resolve_compile_slots_from_inputs(
    soldr_jobs: Option<usize>,
    host_max_parallel: Option<usize>,
    cpus: usize,
    active_peers: usize,
) -> usize {
    let mut host_cap = soldr_jobs.filter(|&v| v > 0).unwrap_or(cpus.max(1));
    if let Some(cap) = host_max_parallel.filter(|&v| v > 0) {
        host_cap = host_cap.min(cap);
    }
    (host_cap / active_peers.max(1)).max(1)
}

fn resolve_compile_slots_for_wave() -> usize {
    let soldr_jobs = crate::core::EnvKey::SoldrJobs
        .var()
        .ok()
        .and_then(|raw| raw.trim().parse::<usize>().ok())
        .filter(|&jobs| jobs > 0);
    let host_max_parallel = crate::core::EnvKey::SoldrHostMaxParallelCompiles
        .var()
        .ok()
        .and_then(|raw| raw.trim().parse::<usize>().ok())
        .filter(|&cap| cap > 0);
    let cpus = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(4);
    let active_peers = crate::lint_memory::active_peer_worktrees();
    resolve_compile_slots_from_inputs(soldr_jobs, host_max_parallel, cpus, active_peers)
}

fn apply_per_lane_cargo_build_jobs(
    command: &mut Command,
    args: &[String],
    per_lane_jobs: Option<usize>,
) {
    let Some(jobs) = per_lane_jobs else {
        return;
    };
    if has_explicit_jobs_arg(args) {
        return;
    }
    let already_set = command
        .get_envs()
        .any(|(key, val)| key == std::ffi::OsStr::new("CARGO_BUILD_JOBS") && val.is_some());
    if !already_set {
        command.env_key(crate::core::EnvKey::CargoBuildJobs, jobs.to_string());
    }
}

struct WaveLaunchContext<'a> {
    soldr: &'a Path,
    base_target_dir: &'a Path,
    policy: crate::front_door_policy::FrontDoorPolicy,
    concurrency: usize,
    max_cross_targets: usize,
    max_dylint_steps: usize,
    per_lane_cargo_build_jobs: Option<usize>,
    prune_ephemeral_targets: bool,
    verbose_progress: bool,
}

fn spawn_wave_step(
    index: usize,
    step: &PlannedStep,
    ctx: &WaveLaunchContext<'_>,
    attestation: Option<&mut AttestationChild>,
) -> Result<RunningStep, SoldrError> {
    let label = step.label();
    let args = match step {
        PlannedStep::Cargo { args, .. } => args.as_slice(),
        PlannedStep::Extra(_) | PlannedStep::Python(_) | PlannedStep::Check(_) => &[],
    };
    let ephemeral_target_dir = if matches!(step, PlannedStep::Cargo { .. }) {
        disjoint_target_dir(ctx.base_target_dir, args)
    } else {
        None
    };
    let mut standard_command;
    let command = if let Some(child) = attestation {
        if matches!(step, PlannedStep::Cargo { .. }) {
            if let Some(target_dir) = &ephemeral_target_dir {
                child
                    .command
                    .env_key(crate::core::EnvKey::CargoTargetDir, target_dir);
            }
            apply_per_lane_cargo_build_jobs(
                &mut child.command,
                args,
                ctx.per_lane_cargo_build_jobs,
            );
            child.command.env_key(
                crate::core::EnvKey::SoldrAttestKeyFile,
                child.key_file.path(),
            )
        } else {
            &mut child.command
        }
    } else {
        standard_command = cargo_step_command(ctx.soldr, args, ctx.policy);
        if let Some(target_dir) = &ephemeral_target_dir {
            standard_command.env_key(crate::core::EnvKey::CargoTargetDir, target_dir);
        }
        apply_per_lane_cargo_build_jobs(&mut standard_command, args, ctx.per_lane_cargo_build_jobs);
        &mut standard_command
    };
    let command_line = describe_command(command);
    let output_file = kernal_api::fs::TemporaryFile::anonymous().map_err(|error| {
        SoldrError::Other(format!(
            "lint: failed to create output file for step `{label}`: {error}"
        ))
    })?;
    let stdout_handle = output_file.try_clone().map_err(|error| {
        SoldrError::Other(format!(
            "lint: failed to clone output file for step `{label}`: {error}"
        ))
    })?;
    let stderr_handle = output_file.try_clone().map_err(|error| {
        SoldrError::Other(format!(
            "lint: failed to clone stderr file for step `{label}`: {error}"
        ))
    })?;
    command
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout_handle))
        .stderr(Stdio::from(stderr_handle));
    crate::exit_guard::mark_spoke();
    if ctx.verbose_progress {
        eprintln!("soldr lint: starting `{label}`");
    }
    let started = Instant::now();
    let child = spawn_guarded(command).map_err(|error| {
        SoldrError::Other(format!("lint: failed to run step `{label}`: {error}"))
    })?;
    Ok(RunningStep {
        index,
        label: label.to_owned(),
        command_line,
        args: args.to_vec(),
        child,
        output_file,
        started,
        ephemeral_target_dir,
    })
}

async fn probe_wave_verdicts(
    wave: &[&PlannedStep],
    soldr: &Path,
    cwd: &Path,
    policy: crate::front_door_policy::FrontDoorPolicy,
    verbose_progress: bool,
) -> (Vec<ParallelStepResult>, Vec<usize>) {
    let mut replayed_results: Vec<ParallelStepResult> = Vec::new();
    let mut uncached_indices: Vec<usize> = Vec::with_capacity(wave.len());
    let prober = crate::verdict::gate::WaveVerdictProber::open(cwd).await;
    for (index, step) in wave.iter().enumerate() {
        if let (Some(prober), PlannedStep::Cargo { label, args }) = (prober.as_ref(), step) {
            let started = Instant::now();
            if let Some(replayed) = prober.probe_replay(args, policy.cache_enabled()) {
                let elapsed = started.elapsed();
                if verbose_progress {
                    eprintln!(
                        "soldr lint: `{label}` replayed from verdict ledger in {:.2}s",
                        elapsed.as_secs_f64()
                    );
                }
                replayed_results.push(ParallelStepResult {
                    index,
                    label: label.clone(),
                    command_line: describe_command(&cargo_step_command(soldr, args, policy)),
                    args: args.clone(),
                    outcome: StepOutcome {
                        name: label.clone(),
                        exit_code: 0,
                        duration_ms: u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
                    },
                    output: replayed.output,
                    evidence_key: replayed.key,
                });
                continue;
            }
        }
        uncached_indices.push(index);
    }
    (replayed_results, uncached_indices)
}

fn resolve_wave_per_lane_jobs(
    wave: &[&PlannedStep],
    uncached_indices: &[usize],
    concurrency: usize,
) -> Option<usize> {
    let uncached_cargo_steps = uncached_indices
        .iter()
        .filter(|&&index| matches!(wave[index], PlannedStep::Cargo { .. }))
        .count();
    let effective_lanes = concurrency.min(uncached_cargo_steps).max(1);
    let explicit_cargo_jobs = crate::core::EnvKey::CargoBuildJobs.var().ok();
    compute_per_lane_cargo_build_jobs(
        effective_lanes,
        resolve_compile_slots_for_wave(),
        explicit_cargo_jobs.as_deref(),
        &[],
    )
}

type PendingWaveStep = (usize, Vec<String>);

fn schedule_wave_preparations(
    wave: &[&PlannedStep],
    uncached_indices: &[usize],
    soldr: &Path,
    prep_enabled: bool,
) -> (Vec<PendingWaveStep>, HashMap<String, Preparation>) {
    let mut preparations = HashMap::new();
    let host = crate::pyo3_detect::host_triple();
    let mut pending: Vec<_> = uncached_indices
        .iter()
        .map(|&index| {
            let mut targets: Vec<String> = Vec::new();
            if prep_enabled {
                if let PlannedStep::Cargo { args, .. } = wave[index] {
                    let parsed = soldr_core::cargo_args::ParsedCargoInvocation::parse(args);
                    for target in parsed.effective_targets() {
                        if target != host && !targets.iter().any(|seen| seen == target) {
                            targets.push(target.clone());
                        }
                    }
                }
            }
            for target in &targets {
                preparations
                    .entry(target.clone())
                    .or_insert_with(|| start_target_prep(soldr, target.clone()));
            }
            (index, targets)
        })
        .collect();
    pending.sort_by_key(|(_, targets)| !targets.is_empty());
    (pending, preparations)
}

/// Execute a wave of independent `clippy`/`dylint` steps concurrently with
/// bounded parallelism and file-backed output. SDK preparation runs outside
/// the check slots, and its result is shared by both lints for the target.
pub(crate) async fn run_parallel_wave(
    wave: &[&PlannedStep],
    soldr: &Path,
    cwd: &Path,
    policy: crate::front_door_policy::FrontDoorPolicy,
    plan: &LintPlan,
    mut mode: WaveMode<'_>,
) -> Result<ParallelWaveOutcome, SoldrError> {
    if wave.is_empty() {
        return Ok(ParallelWaveOutcome {
            results: Vec::new(),
            failed_result_index: None,
        });
    }
    let _in_process_guard = InProcessBuildGuard::acquire();
    let attesting = matches!(mode, WaveMode::Attestation(_));
    let verbose_progress = matches!(
        mode,
        WaveMode::Standard(crate::front_door_policy::ProgressVerbosity::Verbose)
    );
    let concurrency = plan.lanes.max(1);
    let base_target_dir = find_base_target_dir(cwd);
    let max_cross_targets = resolve_max_cross_targets(concurrency, &base_target_dir);
    let prune_ephemeral_targets = prune_lint_targets_enabled();

    // soldr#5559: probe the verdict ledger in-process before provisioning
    // targets or spawning `soldr prepare --target` / child `soldr cargo`.
    let (replayed_results, uncached_indices) = if !attesting {
        let pair = probe_wave_verdicts(wave, soldr, cwd, policy, verbose_progress).await;
        if pair.1.is_empty() {
            let mut results = pair.0;
            results.sort_by_key(|item| item.index);
            return Ok(ParallelWaveOutcome {
                results,
                failed_result_index: None,
            });
        }
        crate::lint_steps::provision_before_fanout(
            pair.1
                .iter()
                .filter_map(|&index| crate::lint_steps::cargo_step_args(wave[index])),
        )?;
        pair
    } else {
        (Vec::new(), (0..wave.len()).collect())
    };

    let ctx = WaveLaunchContext {
        soldr,
        base_target_dir: &base_target_dir,
        policy,
        concurrency,
        max_cross_targets,
        max_dylint_steps: plan.dylint,
        per_lane_cargo_build_jobs: resolve_wave_per_lane_jobs(wave, &uncached_indices, concurrency),
        prune_ephemeral_targets,
        verbose_progress,
    };

    let prep_enabled = !attesting && !crate::core::flag("CARGO_NET_OFFLINE");
    let (pending, mut preparations) =
        schedule_wave_preparations(wave, &uncached_indices, soldr, prep_enabled);
    let mut outcome = run_ready_steps(
        wave,
        &ctx,
        pending,
        &mut preparations,
        &mut mode,
        |index, step, ctx, mode| {
            let child = match mode {
                WaveMode::Standard(_) => None,
                WaveMode::Attestation(children) => Some(&mut children[index]),
            };
            spawn_wave_step(index, step, ctx, child)
        },
    )
    .await?;
    for prep in preparations.values() {
        if let Preparation::Running(handle) = prep {
            handle.abort();
        }
    }

    if !replayed_results.is_empty() {
        let failed_step_index = outcome
            .failed_result_index
            .map(|pos| outcome.results[pos].index);
        outcome.results.extend(replayed_results);
        outcome.results.sort_by_key(|item| item.index);
        outcome.failed_result_index = failed_step_index.and_then(|failed_idx| {
            outcome
                .results
                .iter()
                .position(|item| item.index == failed_idx)
        });
    }
    Ok(outcome)
}

enum Preparation {
    Running(kernal_api::rt::tokio::task::JoinHandle<Result<(), String>>),
    Done(Result<(), String>),
}

impl Preparation {
    async fn poll(&mut self) -> Option<&Result<(), String>> {
        if matches!(self, Self::Running(worker) if worker.is_finished()) {
            let Self::Running(worker) = std::mem::replace(self, Self::Done(Ok(()))) else {
                unreachable!("the worker just finished");
            };
            *self = Self::Done(
                worker
                    .await
                    .unwrap_or_else(|_| Err("SDK preparation worker panicked".into())),
            );
        }
        match self {
            Self::Running(_) => None,
            Self::Done(result) => Some(result),
        }
    }
}

fn start_target_prep(soldr: &Path, target: String) -> Preparation {
    let soldr = soldr.to_path_buf();
    let worker = kernal_api::rt::tokio::spawn(async move {
        // Keep staging under the normal prepare locks. The Cargo child still
        // resolves its own features and target-scoped compiler environment.
        let tool = soldr_cli_build::tools::soldr::SoldrTool::new(
            soldr_cli_build::tools::soldr::SoldrOptions::new(soldr)
                .with_timeout(soldr_cli_build::tools::TimeoutProfile::WholeCommand),
        );
        tool.prepare_target(&target)
            .await
            .map_err(|error| error.to_string())
    });
    Preparation::Running(worker)
}

fn prep_failure(index: usize, step: &PlannedStep, target: &str, error: &str) -> ParallelStepResult {
    let PlannedStep::Cargo { label, args } = step else {
        unreachable!("SDK preparation applies only to Cargo steps");
    };
    ParallelStepResult {
        index,
        label: label.clone(),
        command_line: format!("soldr prepare --target {target}"),
        args: args.clone(),
        outcome: StepOutcome {
            name: label.clone(),
            exit_code: 1,
            duration_ms: 0,
        },
        output: format!("lint: SDK preparation failed for {target}: {error}\n").into_bytes(),
        evidence_key: String::new(),
    }
}

fn is_dylint_step(step: &PlannedStep) -> bool {
    matches!(
        step,
        PlannedStep::Cargo { args, .. }
            if cargo_front_door::first_cargo_subcommand(args) == Some("dylint")
    )
}

fn can_launch_step(
    step: &PlannedStep,
    wave: &[&PlannedStep],
    active: &[RunningStep],
    ctx: &WaveLaunchContext<'_>,
    attesting: bool,
) -> bool {
    if is_dylint_step(step) {
        let active_dylint = active
            .iter()
            .filter(|child| is_dylint_step(wave[child.index]))
            .count();
        if active_dylint >= ctx.max_dylint_steps.max(1) {
            return false;
        }
    }
    if disjoint_target_dir_for_step(step, ctx.base_target_dir).is_some() {
        let active_cross = active
            .iter()
            .filter(|child| child.ephemeral_target_dir.is_some())
            .count();
        if active_cross >= ctx.max_cross_targets.max(1) {
            return false;
        }
    }
    !(attesting
        && target_lock(step, ctx.base_target_dir).is_some_and(|lock| {
            active.iter().any(|child| {
                target_lock(wave[child.index], ctx.base_target_dir).as_ref() == Some(&lock)
            })
        }))
}

enum PrepPollState {
    Ready,
    Waiting,
    Failed { target: String, error: String },
}

async fn poll_step_preparations(
    targets: &[String],
    preparations: &mut HashMap<String, Preparation>,
) -> PrepPollState {
    let mut waiting = false;
    for target in targets {
        match preparations
            .get_mut(target)
            .expect("scheduled target")
            .poll()
            .await
        {
            None => waiting = true,
            Some(Err(error)) => {
                return PrepPollState::Failed {
                    target: target.clone(),
                    error: error.clone(),
                };
            }
            Some(Ok(())) => {}
        }
    }
    if waiting {
        PrepPollState::Waiting
    } else {
        PrepPollState::Ready
    }
}

async fn run_ready_steps<F>(
    wave: &[&PlannedStep],
    ctx: &WaveLaunchContext<'_>,
    mut pending: Vec<(usize, Vec<String>)>,
    preparations: &mut HashMap<String, Preparation>,
    mode: &mut WaveMode<'_>,
    mut launch: F,
) -> Result<ParallelWaveOutcome, SoldrError>
where
    F: FnMut(
        usize,
        &PlannedStep,
        &WaveLaunchContext<'_>,
        &mut WaveMode<'_>,
    ) -> Result<RunningStep, SoldrError>,
{
    let attesting = matches!(mode, WaveMode::Attestation(_));
    let concurrency = ctx.concurrency;
    let mut active: Vec<RunningStep> = Vec::with_capacity(concurrency);
    let mut completed: Vec<ParallelStepResult> = Vec::with_capacity(wave.len());
    let mut first_failed_index: Option<usize> = None;

    let scheduled = async {
        while !pending.is_empty() || !active.is_empty() {
            let mut position = 0;
            while first_failed_index.is_none()
                && active.len() < concurrency
                && position < pending.len()
            {
                let (index, targets) = &pending[position];
                let index = *index;
                if !can_launch_step(wave[index], wave, &active, ctx, attesting) {
                    position += 1;
                    continue;
                }
                match poll_step_preparations(targets, preparations).await {
                    PrepPollState::Failed { target, error } => {
                        first_failed_index.get_or_insert(index);
                        completed.push(prep_failure(index, wave[index], &target, &error));
                        pending.remove(position);
                        continue;
                    }
                    PrepPollState::Waiting => {
                        position += 1;
                        continue;
                    }
                    PrepPollState::Ready => {}
                }
                pending.remove(position);
                active.push(launch(index, wave[index], ctx, mode)?);
            }

            let mut progressed = false;
            let mut idx = 0;
            while idx < active.len() {
                if attesting
                    && active[idx].started.elapsed() >= crate::platform::wait::WHOLE_COMMAND
                {
                    return Err(SoldrError::Other(format!(
                        "lint: step `{}` exceeded its deadline",
                        active[idx].label
                    )));
                }
                if let Some(status) = active[idx].child.try_wait().map_err(|error| {
                    SoldrError::Other(format!(
                        "lint: failed while polling step `{}`: {error}",
                        active[idx].label
                    ))
                })? {
                    progressed = true;
                    let finished = active.swap_remove(idx);
                    let exit_code = status.code().unwrap_or(1);
                    let step_index = finished.index;
                    completed.push(finished.finish(exit_code, mode, ctx)?);
                    if !attesting && exit_code != 0 && first_failed_index.is_none() {
                        first_failed_index = Some(step_index);
                        cancel_active_siblings(&mut active, ctx);
                        pending.clear();
                        break;
                    }
                } else {
                    idx += 1;
                }
            }

            if first_failed_index.is_some() {
                break;
            }
            if !progressed && (!active.is_empty() || !pending.is_empty()) {
                kernal_api::rt::tokio::time::sleep(POLL_INTERVAL).await;
            }
        }
        Ok(())
    }
    .await;
    if scheduled.is_err() {
        cancel_active_siblings(&mut active, ctx);
    }
    scheduled?;

    completed.sort_by_key(|item| item.index);
    let failed_result_index = first_failed_index
        .and_then(|failed_idx| completed.iter().position(|item| item.index == failed_idx));
    Ok(ParallelWaveOutcome {
        results: completed,
        failed_result_index,
    })
}

fn read_output_file(mut file: File) -> Vec<u8> {
    let mut bytes = Vec::new();
    if file.seek(SeekFrom::Start(0)).is_ok() {
        let _ = file.read_to_end(&mut bytes);
    }
    bytes
}

fn cancel_active_siblings(active: &mut Vec<RunningStep>, ctx: &WaveLaunchContext<'_>) {
    for running in active.iter_mut() {
        if matches!(running.child.try_wait(), Ok(None)) {
            let _ = cargo_front_door::kill_cargo_process_tree(&mut running.child);
        }
        if let Err(err) =
            crate::platform::wait::wait_for(&mut running.child, crate::platform::wait::PROBE)
        {
            eprintln!("soldr: sibling lint step reap failed: {err}");
        }
        if ctx.prune_ephemeral_targets {
            if let Some(dir) = running.ephemeral_target_dir.as_deref() {
                prune_ephemeral_target_dir(ctx.base_target_dir, dir);
            }
        }
    }
    active.clear();
}

#[cfg(test)]
#[path = "lint_steps_parallel_tests.rs"]
mod tests;
