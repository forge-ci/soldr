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
use crate::core::SoldrError;
use crate::lint_steps::{
    cargo_step_command, describe_command, prepare_cargo_step, spawn_guarded, target_arg_value,
    PlannedStep,
};
use std::fs::File;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

const GIB: u64 = 1024 * 1024 * 1024;
const POLL_INTERVAL: Duration = Duration::from_millis(20);
pub(crate) const LINT_PARALLELISM_ENV: &str = "SOLDR_LINT_PARALLELISM";

/// A completed step from a parallel wave, preserving its original index in the
/// wave so callers can record and report steps in deterministic planned order.
pub(crate) struct ParallelStepResult {
    pub(crate) index: usize,
    pub(crate) label: String,
    pub(crate) command_line: String,
    pub(crate) args: Vec<String>,
    pub(crate) outcome: StepOutcome,
    pub(crate) output: Vec<u8>,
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

/// Compute bounded concurrency for a parallel lint wave from explicit override,
/// host CPUs, and tightest available memory (cgroup + physical).
pub(crate) fn resolve_lint_parallelism(wave_len: usize) -> usize {
    if wave_len <= 1 {
        return wave_len;
    }
    if let Some(explicit) = std::env::var(LINT_PARALLELISM_ENV)
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|&value| value > 0)
    {
        return explicit.min(wave_len);
    }
    let cpus = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(2);
    let available_mem_bytes = crate::ci_test::test_admission::read_memory(None).available_bytes;
    compute_lint_parallelism(wave_len, cpus, available_mem_bytes)
}

pub(crate) fn compute_lint_parallelism(
    wave_len: usize,
    cpus: usize,
    available_mem_bytes: Option<u64>,
) -> usize {
    if wave_len <= 1 || cpus < 4 {
        return wave_len.min(1);
    }
    let cpu_cap = (cpus.saturating_add(1) / 3).clamp(2, 6);
    let mem_cap = match available_mem_bytes {
        Some(bytes) => usize::try_from((bytes / (4 * GIB)).max(1)).unwrap_or(usize::MAX),
        None => 2,
    };
    cpu_cap.min(mem_cap).min(wave_len).max(1)
}

/// Per-child `CARGO_BUILD_JOBS` when `concurrency > 1` and the caller did not
/// pin `CARGO_BUILD_JOBS`. Slight oversubscription (1.5x / K) keeps cores busy
/// across serial proc-macro/zccache IPC phases without spawning K * CPUs rustcs.
pub(crate) fn per_step_build_jobs(cpus: usize, concurrency: usize) -> usize {
    if concurrency <= 1 {
        return cpus.max(1);
    }
    ((cpus.saturating_mul(3) / 2) / concurrency).clamp(2, cpus.max(2))
}

/// Resolve the workspace's base target directory without spawning `cargo metadata`.
pub(crate) fn find_base_target_dir(cwd: &Path) -> PathBuf {
    if let Some(explicit) = std::env::var_os("CARGO_TARGET_DIR").filter(|v| !v.is_empty()) {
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

/// Assign a disjoint `CARGO_TARGET_DIR` for cross-target lint steps so sibling
/// Cargo invocations never contend on `.cargo-lock`.
///
/// Host `clippy` keeps the base target dir warm; host `dylint` already uses
/// `<base>/dylint/target/<toolchain>` (disjoint from host `clippy`).
pub(crate) fn disjoint_target_dir(base_target_dir: &Path, args: &[String]) -> Option<PathBuf> {
    if has_explicit_target_dir(args) {
        return None;
    }
    let target = target_arg_value(args)?;
    let subcommand = cargo_front_door::first_cargo_subcommand(args)?;
    let sanitized: String = target
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    Some(
        base_target_dir
            .join("lint-targets")
            .join(format!("{subcommand}-{sanitized}")),
    )
}

fn has_explicit_target_dir(args: &[String]) -> bool {
    args.iter()
        .any(|arg| arg == "--target-dir" || arg.starts_with("--target-dir="))
}

struct RunningStep {
    index: usize,
    label: String,
    command_line: String,
    args: Vec<String>,
    child: Child,
    output_file: File,
    started: Instant,
}

struct WaveLaunchContext<'a> {
    soldr: &'a Path,
    base_target_dir: &'a Path,
    cache_enabled: bool,
    trust_inherited_soldr_env: bool,
    concurrency: usize,
    inherited_jobs: bool,
    step_jobs: usize,
    verbose_progress: bool,
}

fn spawn_wave_step(
    index: usize,
    step: &PlannedStep,
    ctx: &WaveLaunchContext<'_>,
) -> Result<RunningStep, SoldrError> {
    let PlannedStep::Cargo { label, args } = step else {
        return Err(SoldrError::Other(
            "lint: non-cargo step scheduled in parallel wave".into(),
        ));
    };
    prepare_cargo_step(args)?;
    let mut command = cargo_step_command(
        ctx.soldr,
        args,
        ctx.cache_enabled,
        ctx.trust_inherited_soldr_env,
    );
    if let Some(target_dir) = disjoint_target_dir(ctx.base_target_dir, args) {
        command.env("CARGO_TARGET_DIR", target_dir);
    }
    if !ctx.inherited_jobs && ctx.concurrency > 1 {
        command.env("CARGO_BUILD_JOBS", ctx.step_jobs.to_string());
    }
    let command_line = describe_command(&command);
    let output_file = tempfile::tempfile().map_err(|error| {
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
    let child = spawn_guarded(&mut command).map_err(|error| {
        SoldrError::Other(format!("lint: failed to run step `{label}`: {error}"))
    })?;
    Ok(RunningStep {
        index,
        label: label.clone(),
        command_line,
        args: args.clone(),
        child,
        output_file,
        started,
    })
}

/// Execute a wave of independent `clippy`/`dylint` steps concurrently with
/// bounded parallelism, file-backed non-interleaved output, and fail-fast
/// sibling cancellation.
pub(crate) fn run_parallel_wave(
    wave: &[&PlannedStep],
    soldr: &Path,
    cwd: &Path,
    cache_enabled: bool,
    trust_inherited_soldr_env: bool,
    concurrency: usize,
    verbose_progress: bool,
) -> Result<ParallelWaveOutcome, SoldrError> {
    let base_target_dir = find_base_target_dir(cwd);
    let cpus = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(2);
    let ctx = WaveLaunchContext {
        soldr,
        base_target_dir: &base_target_dir,
        cache_enabled,
        trust_inherited_soldr_env,
        concurrency,
        inherited_jobs: std::env::var_os("CARGO_BUILD_JOBS").is_some_and(|v| !v.is_empty()),
        step_jobs: per_step_build_jobs(cpus, concurrency),
        verbose_progress,
    };

    let mut next_to_launch = 0usize;
    let mut active: Vec<RunningStep> = Vec::with_capacity(concurrency);
    let mut completed: Vec<ParallelStepResult> = Vec::with_capacity(wave.len());
    let mut first_failed_index: Option<usize> = None;

    while next_to_launch < wave.len() || !active.is_empty() {
        while first_failed_index.is_none()
            && active.len() < concurrency
            && next_to_launch < wave.len()
        {
            let index = next_to_launch;
            next_to_launch += 1;
            active.push(spawn_wave_step(index, wave[index], &ctx)?);
        }

        let mut progressed = false;
        let mut idx = 0;
        while idx < active.len() {
            if let Some(status) = active[idx].child.try_wait().map_err(|error| {
                SoldrError::Other(format!(
                    "lint: failed while polling step `{}`: {error}",
                    active[idx].label
                ))
            })? {
                progressed = true;
                let finished = active.swap_remove(idx);
                let exit_code = status.code().unwrap_or(1);
                let duration_ms =
                    u64::try_from(finished.started.elapsed().as_millis()).unwrap_or(u64::MAX);
                let output = read_output_file(finished.output_file);
                if verbose_progress {
                    eprintln!(
                        "soldr lint: `{}` finished (exit {exit_code}) in {:.2}s",
                        finished.label,
                        finished.started.elapsed().as_secs_f64()
                    );
                }
                let step_index = finished.index;
                completed.push(ParallelStepResult {
                    index: step_index,
                    label: finished.label,
                    command_line: finished.command_line,
                    args: finished.args,
                    outcome: StepOutcome {
                        name: wave[step_index].label().to_string(),
                        exit_code,
                        duration_ms,
                    },
                    output,
                });
                if exit_code != 0 && first_failed_index.is_none() {
                    first_failed_index = Some(step_index);
                    cancel_active_siblings(&mut active);
                    break;
                }
            } else {
                idx += 1;
            }
        }

        if first_failed_index.is_some() {
            break;
        }
        if !progressed && !active.is_empty() {
            std::thread::sleep(POLL_INTERVAL);
        }
    }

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

fn cancel_active_siblings(active: &mut Vec<RunningStep>) {
    for running in active.iter_mut() {
        let _ = cargo_front_door::kill_cargo_process_tree(&mut running.child);
        let _ = crate::platform::wait::wait_for(&mut running.child, crate::platform::wait::PROBE);
    }
    active.clear();
}

#[cfg(test)]
#[path = "lint_steps_parallel_tests.rs"]
mod tests;
