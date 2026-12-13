//! Bounded concurrent execution for independent `soldr lint` compile steps
//! (Wave 0 S2+S4, soldr#4519).
//!
//! Host `clippy`, host `dylint`, and cross-target `clippy`/`dylint` steps do
//! not depend on each other's outputs. Running them concurrently with disjoint
//! `CARGO_TARGET_DIR`s for cross targets eliminates Cargo `.cargo-lock`
//! serialization while sharing the single embedded `soldr-daemon` + zccache
//! store.

use crate::cargo_front_door;
use crate::cargo_front_door::porcelain_lint::{self, StepOutcome};
use crate::core::CommandEnvExt as _;
use crate::core::SoldrError;
use crate::lint_steps::{
    cargo_step_command, describe_command, spawn_guarded, target_arg_value, PlannedStep,
};
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread::{Scope, ScopedJoinHandle};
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
    pub(crate) evidence_key: String,
}

/// Offline attestation supplies the complete child environment and a private
/// verdict-key sink. Ordinary waves retain their existing preparation.
pub(crate) struct AttestationChild {
    pub(crate) command: Command,
    pub(crate) key_file: kernal_api::fs::TemporaryFile,
}

pub(crate) enum WaveMode<'a> {
    Standard(bool),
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

/// Compute bounded concurrency for a parallel lint wave from explicit override,
/// host CPUs, and tightest available memory (cgroup + physical).
pub(crate) fn resolve_lint_parallelism(wave_len: usize) -> usize {
    if wave_len <= 1 {
        return wave_len;
    }
    if let Some(explicit) = crate::core::EnvKey::SoldrLintParallelism
        .var()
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
    if let Some(explicit) = crate::core::EnvKey::CargoTargetDir
        .get_os()
        .filter(|v| !v.is_empty())
    {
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

impl RunningStep {
    fn finish(
        self,
        exit_code: i32,
        mode: &WaveMode<'_>,
        verbose: bool,
    ) -> Result<ParallelStepResult, SoldrError> {
        let elapsed = self.started.elapsed();
        let output = read_output_file(self.output_file);
        if verbose {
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
    attestation: Option<&mut AttestationChild>,
) -> Result<RunningStep, SoldrError> {
    let label = step.label();
    let args = match step {
        PlannedStep::Cargo { args, .. } => args.as_slice(),
        PlannedStep::Extra(_) | PlannedStep::Python(_) => &[],
    };
    let mut standard_command;
    let command = if let Some(child) = attestation {
        if matches!(step, PlannedStep::Cargo { .. }) {
            if let Some(target_dir) = disjoint_target_dir(ctx.base_target_dir, args) {
                child
                    .command
                    .env_key(crate::core::EnvKey::CargoTargetDir, target_dir);
            }
            child.command.env_key(
                crate::core::EnvKey::SoldrAttestKeyFile,
                child.key_file.path(),
            )
        } else {
            &mut child.command
        }
    } else {
        standard_command = cargo_step_command(
            ctx.soldr,
            args,
            ctx.cache_enabled,
            ctx.trust_inherited_soldr_env,
        );
        if let Some(target_dir) = disjoint_target_dir(ctx.base_target_dir, args) {
            standard_command.env_key(crate::core::EnvKey::CargoTargetDir, target_dir);
        }
        if !ctx.inherited_jobs && ctx.concurrency > 1 {
            standard_command.env_key(
                crate::core::EnvKey::CargoBuildJobs,
                ctx.step_jobs.to_string(),
            );
        }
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
    })
}

/// Execute a wave of independent `clippy`/`dylint` steps concurrently with
/// bounded parallelism and file-backed output. SDK preparation runs outside
/// the check slots, and its result is shared by both lints for the target.
pub(crate) fn run_parallel_wave(
    wave: &[&PlannedStep],
    soldr: &Path,
    cwd: &Path,
    cache_enabled: bool,
    trust_inherited_soldr_env: bool,
    concurrency: usize,
    mut mode: WaveMode<'_>,
) -> Result<ParallelWaveOutcome, SoldrError> {
    let attesting = matches!(mode, WaveMode::Attestation(_));
    let verbose_progress = matches!(mode, WaveMode::Standard(true));
    let concurrency = concurrency.max(1);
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
        inherited_jobs: crate::core::EnvKey::CargoBuildJobs
            .get_os()
            .is_some_and(|v| !v.is_empty()),
        step_jobs: per_step_build_jobs(cpus, concurrency),
        verbose_progress,
    };

    // soldr#4838: one provisioning pass for the whole wave, so the per-target
    // `soldr prepare` children below only find the toolchain and targets
    // already present. The attestation callers run the same pass themselves.
    if !attesting {
        crate::lint_steps::provision_before_fanout(
            wave.iter()
                .filter_map(|step| crate::lint_steps::cargo_step_args(step)),
        )?;
    }

    std::thread::scope(|scope| {
        let mut preparations = HashMap::new();
        let mut pending: Vec<_> = wave
            .iter()
            .enumerate()
            .map(|(index, step)| {
                let target = match step {
                    PlannedStep::Cargo { args, .. } => target_arg_value(args),
                    PlannedStep::Extra(_) | PlannedStep::Python(_) => None,
                }
                .filter(|target| target != crate::pyo3_detect::host_triple())
                .filter(|_| !attesting && !crate::core::flag("CARGO_NET_OFFLINE"));
                if let Some(target) = &target {
                    preparations
                        .entry(target.clone())
                        .or_insert_with(|| start_target_prep(scope, soldr, target.clone()));
                }
                (index, target)
            })
            .collect();
        pending.sort_by_key(|(_, target)| target.is_some());
        run_ready_steps(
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
    })
}

enum Preparation<'scope> {
    Running(ScopedJoinHandle<'scope, Result<(), String>>),
    Done(Result<(), String>),
}

impl Preparation<'_> {
    fn poll(&mut self) -> Option<&Result<(), String>> {
        if matches!(self, Self::Running(worker) if worker.is_finished()) {
            let Self::Running(worker) = std::mem::replace(self, Self::Done(Ok(()))) else {
                unreachable!("the worker just finished");
            };
            *self = Self::Done(
                worker
                    .join()
                    .unwrap_or_else(|_| Err("SDK preparation worker panicked".into())),
            );
        }
        match self {
            Self::Running(_) => None,
            Self::Done(result) => Some(result),
        }
    }
}

fn start_target_prep<'scope, 'env>(
    scope: &'scope Scope<'scope, 'env>,
    soldr: &'env Path,
    target: String,
) -> Preparation<'scope> {
    let spawn = std::thread::Builder::new().spawn_scoped(scope, move || {
        // Keep staging under the normal prepare locks. The Cargo child still
        // resolves its own features and target-scoped compiler environment.
        let mut command = Command::new(soldr);
        command.args(["prepare", "--target", &target]);
        command.env_key(crate::core::EnvKey::SoldrInternalSelfSpawnEdge, "1");
        porcelain_lint::scrub_child_env(&mut command);
        let output =
            crate::platform::wait::output_for(&mut command, crate::platform::wait::WHOLE_COMMAND);
        match output {
            Ok(output) if output.status.success() => Ok(()),
            Ok(output) => Err(format!(
                "{}\n{}{}",
                output.status,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            )),
            Err(error) => Err(error.to_string()),
        }
    });
    match spawn {
        Ok(worker) => Preparation::Running(worker),
        Err(error) => Preparation::Done(Err(error.to_string())),
    }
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

fn run_ready_steps<F>(
    wave: &[&PlannedStep],
    ctx: &WaveLaunchContext<'_>,
    mut pending: Vec<(usize, Option<String>)>,
    preparations: &mut HashMap<String, Preparation<'_>>,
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
    let verbose_progress = ctx.verbose_progress;
    let concurrency = ctx.concurrency;
    let mut active: Vec<RunningStep> = Vec::with_capacity(concurrency);
    let mut completed: Vec<ParallelStepResult> = Vec::with_capacity(wave.len());
    let mut first_failed_index: Option<usize> = None;

    let scheduled = (|| -> Result<(), SoldrError> {
        while !pending.is_empty() || !active.is_empty() {
            let mut position = 0;
            while first_failed_index.is_none()
                && active.len() < concurrency
                && position < pending.len()
            {
                let (index, target) = &pending[position];
                let index = *index;
                if attesting
                    && target_lock(wave[index], ctx.base_target_dir).is_some_and(|lock| {
                        active.iter().any(|child| {
                            target_lock(wave[child.index], ctx.base_target_dir).as_ref()
                                == Some(&lock)
                        })
                    })
                {
                    position += 1;
                    continue;
                }
                if let Some(target) = target {
                    match preparations
                        .get_mut(target)
                        .expect("scheduled target")
                        .poll()
                    {
                        None => {
                            position += 1;
                            continue;
                        }
                        Some(Err(error)) => {
                            first_failed_index.get_or_insert(index);
                            completed.push(prep_failure(index, wave[index], target, error));
                            pending.remove(position);
                            continue;
                        }
                        Some(Ok(())) => {}
                    }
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
                    completed.push(finished.finish(exit_code, mode, verbose_progress)?);
                    if !attesting && exit_code != 0 && first_failed_index.is_none() {
                        first_failed_index = Some(step_index);
                        cancel_active_siblings(&mut active);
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
                std::thread::sleep(POLL_INTERVAL);
            }
        }
        Ok(())
    })();
    if scheduled.is_err() {
        cancel_active_siblings(&mut active);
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

fn cancel_active_siblings(active: &mut Vec<RunningStep>) {
    for running in active.iter_mut() {
        let _ = cargo_front_door::kill_cargo_process_tree(&mut running.child);
        if let Err(err) =
            crate::platform::wait::wait_for(&mut running.child, crate::platform::wait::PROBE)
        {
            eprintln!("soldr: sibling lint step reap failed: {err}");
        }
    }
    active.clear();
}

#[cfg(test)]
#[path = "lint_steps_parallel_tests.rs"]
mod tests;
