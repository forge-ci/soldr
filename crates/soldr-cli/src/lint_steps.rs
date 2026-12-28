//! Declared `soldr lint` steps and their execution (soldr#3958).
//!
//! `lint_cmd` decides *which* built-in steps exist; this module owns the
//! repo-declared extras (`[workspace.metadata.soldr.lint].extra`), the
//! typed plan both kinds of step share, and the porcelain runner that folds
//! a whole plan into one summary (see
//! [`crate::cargo_front_door::porcelain_lint`]).

use crate::cargo_front_door;
use crate::cargo_front_door::porcelain_lint::{self, LintLog, StepOutcome};
use crate::core::CommandEnvExt as _;
use crate::core::{SoldrError, SoldrPaths};
use crate::current_soldr_binary;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Instant;

/// A repo command from `extra`, resolved before anything runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ExtraCommand {
    /// The command as written (`ruff check .`); also the step name.
    pub(crate) label: String,
    pub(crate) program: PathBuf,
    pub(crate) args: Vec<String>,
    /// The workspace root: the directory of the manifest that declared it.
    pub(crate) cwd: PathBuf,
}

/// One step of a lint plan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PlannedStep {
    /// A cargo subcommand run through the Soldr front door.
    Cargo { label: String, args: Vec<String> },
    /// A repo command.
    Extra(ExtraCommand),
    /// One pinned Python tool invocation.
    Python(ExtraCommand),
    /// A declared `[[workspace.metadata.soldr.lint.check]]` (soldr#4564).
    Check(crate::lint_checks::DeclaredCheck),
}

impl PlannedStep {
    pub(crate) fn label(&self) -> &str {
        match self {
            Self::Cargo { label, .. } => label,
            Self::Extra(extra) | Self::Python(extra) => &extra.label,
            Self::Check(check) => &check.command.label,
        }
    }
}

/// Resolve every `extra` command up front. A tool that is not there fails the
/// whole lint, naming it, before any step runs.
pub(crate) fn plan_extras(
    extra: &[Vec<String>],
    root: &Path,
) -> Result<Vec<PlannedStep>, SoldrError> {
    extra
        .iter()
        .map(|command| {
            let (tool, args) = command
                .split_first()
                .ok_or_else(|| SoldrError::Other("lint: empty extra command".into()))?;
            let program = resolve_tool(tool, root).ok_or_else(|| {
                SoldrError::Other(format!(
                    "lint: extra step `{}`: tool `{tool}` not found on PATH (cwd {})",
                    command.join(" "),
                    root.display()
                ))
            })?;
            Ok(PlannedStep::Extra(ExtraCommand {
                label: command.join(" "),
                program,
                args: args.to_vec(),
                cwd: root.to_path_buf(),
            }))
        })
        .collect()
}

/// Find `tool`: a path (contains a separator) is taken relative to `root`;
/// a bare name is searched on `PATH`, trying each `PATHEXT` suffix when the
/// host defines one.
pub(crate) fn resolve_tool(tool: &str, root: &Path) -> Option<PathBuf> {
    if tool.contains('/') || tool.contains('\\') {
        let candidate = root.join(tool);
        return candidate.is_file().then_some(candidate);
    }
    let suffixes: Vec<String> = std::iter::once(String::new())
        .chain(
            crate::core::EnvKey::Pathext
                .var()
                .unwrap_or_default()
                .split(';')
                .filter(|ext| !ext.is_empty())
                .map(str::to_lowercase),
        )
        .collect();
    let path = crate::core::EnvKey::Path.get_os()?;
    std::env::split_paths(&path).find_map(|dir| {
        suffixes.iter().find_map(|suffix| {
            let candidate = dir.join(format!("{tool}{suffix}"));
            candidate.is_file().then_some(candidate)
        })
    })
}

pub(crate) fn spawn_guarded(command: &mut Command) -> std::io::Result<Child> {
    // Spawns share, staged writes block (soldr#3098); held across the spawn
    // call only.
    let guard = crate::core::spawn_exclusion::spawn_shared();
    let child = command.spawn();
    drop(guard);
    child
}

pub(crate) fn extra_command(extra: &ExtraCommand) -> Command {
    let mut command =
        crate::core::ManagedCommand::new(&extra.program, crate::core::ChildEnvPolicy::Probe)
            .into_command();
    command.args(&extra.args).current_dir(&extra.cwd);
    command.env_key(crate::core::EnvKey::SoldrInternalLintExtra, "1");
    command
}

/// Admit an external lint tool, leaving a slot for any wrapped compiler it
/// may start. Dropping the lease releases capacity on every exit.
pub(crate) fn acquire_external_lint_capacity(
    cache_enabled: bool,
) -> Result<Option<crate::daemon::client::ResidentCapacityLease>, SoldrError> {
    if !cache_enabled || shares_resident_capacity() {
        return Ok(None);
    }
    let sock = crate::daemon::client::default_sock_path(&SoldrPaths::new()?);
    crate::rustfmt_admission::acquire_starting_daemon(
        || crate::daemon::client::acquire_lint_capacity(&sock, 1),
        || {
            crate::soldr_main::start_daemon_route(crate::soldr_main::DAEMON_START_ROUTE_BUDGET)
                .map_err(|error| error.to_string())
        },
    )
    .map(Some)
    .map_err(|error| SoldrError::Other(format!("lint: external tool admission failed: {error}")))
}

pub(crate) fn shares_resident_capacity() -> bool {
    matches_capacity_root(crate::core::EnvKey::SoldrResidentCapacityRoot)
}

pub(crate) fn matches_capacity_root(key: crate::core::EnvKey) -> bool {
    key.var().is_ok_and(|root| {
        SoldrPaths::new().is_ok_and(|paths| {
            crate::core::lint_priority::root_marker(&paths.root).is_ok_and(|marker| marker == root)
        })
    })
}

/// Children share the outer resident lease (for example a linter invoking
/// Soldr's own formatter or toolchain preparation).
pub(crate) fn mark_resident_child(
    command: &mut Command,
    lease: Option<&crate::daemon::client::ResidentCapacityLease>,
) {
    if !lease.is_some_and(|lease| lease.permits() > 0) {
        return;
    }
    if let Ok(marker) = SoldrPaths::new().and_then(|paths| {
        crate::core::lint_priority::root_marker(&paths.root).map_err(SoldrError::from)
    }) {
        command.env_key(crate::core::EnvKey::SoldrResidentCapacityRoot, marker);
    }
}

/// Run a whole plan under porcelain: one log, one summary line. Stops at the
/// first failing step, whose output is printed in full. Consecutive read-only
/// compile lints (`clippy` / `dylint`) run concurrently with bounded
/// parallelism and disjoint cross-target directories (soldr#4519).
pub(crate) async fn run_porcelain(
    steps: Vec<PlannedStep>,
    policy: crate::front_door_policy::FrontDoorPolicy,
) -> Result<i32, SoldrError> {
    let cwd = std::env::current_dir()
        .map_err(|e| SoldrError::Other(format!("lint: cannot resolve current directory: {e}")))?;
    let mut log = LintLog::create(&SoldrPaths::new()?, &cwd)?;
    let soldr = current_soldr_binary()?;
    let host_triple = crate::pyo3_detect::host_triple();
    let mut outcomes = Vec::with_capacity(steps.len());
    let mut evidence = Vec::with_capacity(steps.len());
    let mut failure_output = None;
    let mut autofixed = Vec::new();
    let mut index = 0;
    while index < steps.len() {
        if crate::lint_steps_parallel::is_parallelizable_step(&steps[index]) {
            let end = parallel_wave_end(&steps, index);
            if end - index > 1 {
                if let Some(mark) = run_porcelain_parallel_wave(
                    &mut log,
                    &steps[index..end],
                    &soldr,
                    &cwd,
                    host_triple,
                    policy,
                    &mut evidence,
                    &mut outcomes,
                )
                .await?
                {
                    failure_output = Some(log.step_output(mark));
                    index = end;
                    break;
                }
                index = end;
                continue;
            }
        }
        if matches!(steps[index], PlannedStep::Check(_)) {
            let end = check_wave_end(&steps, index);
            failure_output = run_porcelain_check_wave(
                &mut log,
                &steps[index..end],
                host_triple,
                &mut evidence,
                &mut outcomes,
            )?;
            index = end;
            if failure_output.is_some() {
                break;
            }
            continue;
        }
        let step = &steps[index];
        index += 1;
        let (exit_code, duration_ms, mark) =
            run_porcelain_single_step(&mut log, step, &soldr, policy)?;
        record_step_evidence(&mut evidence, step, host_triple, exit_code, duration_ms);
        outcomes.push(StepOutcome {
            name: step.label().to_string(),
            exit_code,
            duration_ms,
        });
        if exit_code != 0 {
            failure_output = Some(log.step_output(mark));
            break;
        }
        if step.label() == FMT_FIX_LABEL {
            autofixed = fixed_files(&log.step_output(mark));
        }
    }
    record_missing_tail(&mut evidence, &steps[index..], host_triple);
    let _ = crate::remote_build::attestation_v2::write_step_report_if_requested(&evidence);
    Ok(log.finish(&outcomes, failure_output.as_deref(), autofixed))
}

fn run_porcelain_single_step(
    log: &mut LintLog,
    step: &PlannedStep,
    soldr: &Path,
    policy: crate::front_door_policy::FrontDoorPolicy,
) -> Result<(i32, u64, porcelain_lint::StepMark), SoldrError> {
    let mut command = match step {
        PlannedStep::Cargo { args, .. } => {
            prepare_cargo_step(args)?;
            cargo_step_command(soldr, args, policy)
        }
        PlannedStep::Extra(extra) | PlannedStep::Python(extra) => extra_command(extra),
        PlannedStep::Check(check) => extra_command(&check.command),
    };
    let sink = log.begin_step(step.label(), &describe_command(&command))?;
    let mark = sink.mark;
    command.stdin(Stdio::null());
    let started = Instant::now();
    let exit_code = match step {
        PlannedStep::Extra(extra) => crate::lint_extra::run(
            extra,
            command,
            Some(sink.stderr),
            crate::lint_extra::ExternalAdmission::DaemonCapacity,
        )?,
        PlannedStep::Python(extra) => crate::lint_extra::run(
            extra,
            command,
            Some(sink.stderr),
            crate::lint_extra::ExternalAdmission::None,
        )?,
        PlannedStep::Check(check) => crate::lint_extra::run(
            &check.command,
            command,
            Some(sink.stderr),
            crate::lint_extra::ExternalAdmission::DaemonCapacity,
        )?,
        PlannedStep::Cargo { .. } => {
            command.stdout(sink.stdout).stderr(sink.stderr);
            crate::exit_guard::mark_spoke();
            spawn_guarded(&mut command)
                .and_then(|mut child| {
                    crate::platform::wait::wait_for(
                        &mut child,
                        crate::platform::wait::WHOLE_COMMAND,
                    )
                })
                .map_err(|error| {
                    SoldrError::Other(format!(
                        "lint: failed to run step `{}`: {error}",
                        step.label()
                    ))
                })?
                .code()
                .unwrap_or(1)
        }
    };
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    Ok((exit_code, duration_ms, mark))
}

/// A lint cargo step as a `soldr cargo <args>` child (soldr#4016). Going
/// through the `soldr cargo` dispatch is what applies
/// `target_lifecycle::prepare_cargo_invocation` — the same per-target C/asm
/// toolchain env `soldr prepare --target` exports — and keeps that env scoped
/// to this step instead of leaking into the next target's step.
pub(crate) fn cargo_step_command(
    soldr: &Path,
    args: &[String],
    policy: crate::front_door_policy::FrontDoorPolicy,
) -> Command {
    use soldr_cli_build::tools::soldr::{
        CacheMode, EnvTrust, SoldrOptions, SoldrRequest, SoldrTool, WrapperPolicy,
    };
    // soldr#4537: never let an ambient/inherited Dylint scope hijack non-Dylint
    // lint steps (`fmt`, `clippy`) onto nightly.
    let preserve_dylint_scope = cargo_front_door::first_cargo_subcommand(args) == Some("dylint");
    let options = SoldrOptions::new(soldr)
        .with_cache(if policy.cache_enabled() {
            CacheMode::Enabled
        } else {
            CacheMode::Disabled
        })
        .with_env_trust(if policy.trust_inherited_env() {
            EnvTrust::TrustInherited
        } else {
            EnvTrust::Isolated
        });
    let mut command = SoldrTool::new(options).plan_command(SoldrRequest::CargoStep {
        args,
        preserve_dylint_scope,
        inherit_process_group: false,
        wrapper: WrapperPolicy::Inherit,
    });
    cargo_front_door::configure_cargo_child_for_timeout(&mut command);
    command.env_key(crate::core::EnvKey::SoldrInternalInheritProcessGroup, "1");
    command
}

pub(crate) fn describe_command(command: &Command) -> String {
    std::iter::once(command.get_program())
        .chain(command.get_args())
        .map(|part| part.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(" ")
}

pub(crate) async fn run_compile_steps(
    steps: Vec<Vec<String>>,
    policy: crate::front_door_policy::FrontDoorPolicy,
) -> Result<i32, SoldrError> {
    prepare_arg_targets(&steps)?;
    for args in steps {
        let code = run_cargo_step(&args, policy).await?;
        if code != 0 {
            return Ok(code);
        }
    }
    Ok(0)
}

/// Run a rust-suite plan with the caller's stdio, stopping at the first
/// failing step (soldr#3958). Consecutive read-only compile lints (`clippy` /
/// `dylint`) run concurrently with bounded parallelism and disjoint
/// cross-target directories (soldr#4519).
pub(crate) async fn run_planned_steps(
    steps: Vec<PlannedStep>,
    policy: crate::front_door_policy::FrontDoorPolicy,
) -> Result<i32, SoldrError> {
    let soldr = current_soldr_binary()?;
    let cwd = std::env::current_dir()
        .map_err(|e| SoldrError::Other(format!("lint: cannot resolve current directory: {e}")))?;
    let host_triple = crate::pyo3_detect::host_triple();
    let mut evidence = Vec::with_capacity(steps.len());
    let mut index = 0;
    while index < steps.len() {
        if crate::lint_steps_parallel::is_parallelizable_step(&steps[index]) {
            let end = parallel_wave_end(&steps, index);
            if end - index > 1 {
                if let Some(code) = run_planned_parallel_wave(
                    &steps[index..end],
                    &soldr,
                    &cwd,
                    host_triple,
                    policy,
                    &mut evidence,
                )
                .await?
                {
                    record_missing_tail(&mut evidence, &steps[end..], host_triple);
                    let _ = crate::remote_build::attestation_v2::write_step_report_if_requested(
                        &evidence,
                    );
                    return Ok(code);
                }
                index = end;
                continue;
            }
        }
        if matches!(steps[index], PlannedStep::Check(_)) {
            let end = check_wave_end(&steps, index);
            let worst_code =
                run_planned_check_wave(&steps[index..end], host_triple, &mut evidence)?;
            if worst_code != 0 {
                record_missing_tail(&mut evidence, &steps[end..], host_triple);
                let _ =
                    crate::remote_build::attestation_v2::write_step_report_if_requested(&evidence);
                return Ok(worst_code);
            }
            index = end;
            continue;
        }
        let step = &steps[index];
        index += 1;
        let started = Instant::now();
        let code = match step {
            PlannedStep::Cargo { args, .. } => run_cargo_step(args, policy).await?,
            PlannedStep::Extra(extra) => crate::lint_extra::run(
                extra,
                extra_command(extra),
                None,
                crate::lint_extra::ExternalAdmission::DaemonCapacity,
            )?,
            PlannedStep::Python(extra) => crate::lint_extra::run(
                extra,
                extra_command(extra),
                None,
                crate::lint_extra::ExternalAdmission::None,
            )?,
            PlannedStep::Check(check) => crate::lint_extra::run(
                &check.command,
                extra_command(&check.command),
                None,
                crate::lint_extra::ExternalAdmission::DaemonCapacity,
            )?,
        };
        let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        record_step_evidence(&mut evidence, step, host_triple, code, duration_ms);
        if code != 0 {
            record_missing_tail(&mut evidence, &steps[index..], host_triple);
            let _ = crate::remote_build::attestation_v2::write_step_report_if_requested(&evidence);
            return Ok(code);
        }
    }
    let _ = crate::remote_build::attestation_v2::write_step_report_if_requested(&evidence);
    Ok(0)
}

fn parallel_wave_end(steps: &[PlannedStep], start: usize) -> usize {
    let mut end = start + 1;
    while end < steps.len() && crate::lint_steps_parallel::is_parallelizable_step(&steps[end]) {
        end += 1;
    }
    end
}

#[expect(
    clippy::too_many_arguments,
    reason = "parallel porcelain wave runner threads log, targets, and execution flags"
)]
async fn run_porcelain_parallel_wave(
    log: &mut LintLog,
    wave_steps: &[PlannedStep],
    soldr: &Path,
    cwd: &Path,
    host_triple: &str,
    policy: crate::front_door_policy::FrontDoorPolicy,
    evidence: &mut Vec<crate::remote_build::attestation_v2::StepEvidence>,
    outcomes: &mut Vec<StepOutcome>,
) -> Result<Option<porcelain_lint::StepMark>, SoldrError> {
    let wave: Vec<&PlannedStep> = wave_steps.iter().collect();
    let plan = crate::lint_memory::resolve_lint_plan(wave.len(), cwd)?;
    log.note(&plan.note)?;
    let wave_outcome = crate::lint_steps_parallel::run_parallel_wave(
        &wave,
        soldr,
        cwd,
        policy,
        &plan,
        crate::lint_steps_parallel::WaveMode::Standard(
            crate::front_door_policy::ProgressVerbosity::Quiet,
        ),
    )
    .await?;
    let mut failed_mark = None;
    for (result_pos, result) in wave_outcome.results.into_iter().enumerate() {
        let mark =
            log.append_completed_step(&result.label, &result.command_line, &result.output)?;
        record_step_evidence(
            evidence,
            &PlannedStep::Cargo {
                label: result.label,
                args: result.args,
            },
            host_triple,
            result.outcome.exit_code,
            result.outcome.duration_ms,
        );
        outcomes.push(result.outcome);
        if wave_outcome.failed_result_index == Some(result_pos) {
            failed_mark = Some(mark);
        }
    }
    Ok(failed_mark)
}

async fn run_planned_parallel_wave(
    wave_steps: &[PlannedStep],
    soldr: &Path,
    cwd: &Path,
    host_triple: &str,
    policy: crate::front_door_policy::FrontDoorPolicy,
    evidence: &mut Vec<crate::remote_build::attestation_v2::StepEvidence>,
) -> Result<Option<i32>, SoldrError> {
    let wave: Vec<&PlannedStep> = wave_steps.iter().collect();
    let plan = crate::lint_memory::resolve_lint_plan(wave.len(), cwd)?;
    eprintln!("{}", plan.note);
    let wave_outcome = crate::lint_steps_parallel::run_parallel_wave(
        &wave,
        soldr,
        cwd,
        policy,
        &plan,
        crate::lint_steps_parallel::WaveMode::Standard(
            crate::front_door_policy::ProgressVerbosity::Verbose,
        ),
    )
    .await?;
    let mut stderr = std::io::stderr().lock();
    for result in &wave_outcome.results {
        use std::io::Write as _;
        if !result.output.is_empty() {
            let _ = stderr.write_all(&result.output);
            if !result.output.ends_with(b"\n") {
                let _ = stderr.write_all(b"\n");
            }
        }
        record_step_evidence(
            evidence,
            &PlannedStep::Cargo {
                label: result.label.clone(),
                args: result.args.clone(),
            },
            host_triple,
            result.outcome.exit_code,
            result.outcome.duration_ms,
        );
    }
    let _ = std::io::Write::flush(&mut stderr);
    drop(stderr);
    if let Some(failed_pos) = wave_outcome.failed_result_index {
        let failed = &wave_outcome.results[failed_pos];
        if let Some(target) = target_arg_value(&failed.args) {
            let dylint = cargo_front_door::first_cargo_subcommand(&failed.args) == Some("dylint");
            let command = if dylint { "dylint" } else { "clippy" };
            eprintln!("soldr lint: {command} failed for target {target}");
        }
        return Ok(Some(failed.outcome.exit_code));
    }
    Ok(None)
}

fn check_wave_end(steps: &[PlannedStep], start: usize) -> usize {
    let mut end = start + 1;
    while end < steps.len() && matches!(steps[end], PlannedStep::Check(_)) {
        end += 1;
    }
    end
}

#[expect(clippy::wildcard_enum_match_arm, reason = "baseline, soldr#5136")]
fn check_refs(steps: &[PlannedStep]) -> Vec<&crate::lint_checks::DeclaredCheck> {
    steps
        .iter()
        .filter_map(|step| match step {
            PlannedStep::Check(check) => Some(check),
            _ => None,
        })
        .collect()
}

fn run_porcelain_check_wave(
    log: &mut LintLog,
    wave_steps: &[PlannedStep],
    host_triple: &str,
    evidence: &mut Vec<crate::remote_build::attestation_v2::StepEvidence>,
    outcomes: &mut Vec<StepOutcome>,
) -> Result<Option<String>, SoldrError> {
    let results = crate::lint_checks::run_checks_concurrently(&check_refs(wave_steps))?;
    let mut combined_failure = String::new();
    for (step, result) in wave_steps.iter().zip(results) {
        let mark = log.append_completed_step(&result.name, &result.command_line, &result.output)?;
        record_step_evidence(
            evidence,
            step,
            host_triple,
            result.exit_code,
            result.duration_ms,
        );
        outcomes.push(StepOutcome {
            name: result.name,
            exit_code: result.exit_code,
            duration_ms: result.duration_ms,
        });
        if result.exit_code != 0 {
            if !combined_failure.is_empty() {
                combined_failure.push('\n');
            }
            combined_failure.push_str(&log.step_output(mark));
        }
    }
    Ok((!combined_failure.is_empty()).then_some(combined_failure))
}

fn run_planned_check_wave(
    wave_steps: &[PlannedStep],
    host_triple: &str,
    evidence: &mut Vec<crate::remote_build::attestation_v2::StepEvidence>,
) -> Result<i32, SoldrError> {
    let results = crate::lint_checks::run_checks_concurrently(&check_refs(wave_steps))?;
    let mut worst_code = 0;
    let mut stderr = std::io::stderr().lock();
    for (step, result) in wave_steps.iter().zip(results) {
        use std::io::Write as _;
        if !result.output.is_empty() {
            let _ = stderr.write_all(&result.output);
            if !result.output.ends_with(b"\n") {
                let _ = stderr.write_all(b"\n");
            }
        }
        record_step_evidence(
            evidence,
            step,
            host_triple,
            result.exit_code,
            result.duration_ms,
        );
        if result.exit_code != 0 && worst_code == 0 {
            worst_code = result.exit_code;
        }
    }
    let _ = std::io::Write::flush(&mut stderr);
    Ok(worst_code)
}

fn record_step_evidence(
    out: &mut Vec<crate::remote_build::attestation_v2::StepEvidence>,
    step: &PlannedStep,
    host_triple: &str,
    exit_code: i32,
    duration_ms: u64,
) {
    use crate::remote_build::attestation_v2::{
        step_evidences_from_cargo, StepEvidence, StepStatus,
    };
    let status = if exit_code == 0 {
        StepStatus::Passed
    } else {
        StepStatus::Failed
    };
    match step {
        PlannedStep::Cargo { label, args } => out.extend(step_evidences_from_cargo(
            label,
            args,
            host_triple,
            status,
            Some(exit_code),
            duration_ms,
            None,
        )),
        PlannedStep::Extra(extra) | PlannedStep::Python(extra) => out.push(StepEvidence {
            gate: None,
            label: extra.label.clone(),
            tool: extra
                .program
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "extra".into()),
            target: host_triple.to_owned(),
            args: extra.args.clone(),
            status,
            exit_code: Some(exit_code),
            duration_ms,
            reason: None,
        }),
        PlannedStep::Check(check) => out.push(StepEvidence {
            gate: None,
            label: check.command.label.clone(),
            tool: check
                .command
                .program
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "check".into()),
            target: host_triple.to_owned(),
            args: check.command.args.clone(),
            status,
            exit_code: Some(exit_code),
            duration_ms,
            reason: None,
        }),
    }
}

fn record_missing_tail(
    out: &mut Vec<crate::remote_build::attestation_v2::StepEvidence>,
    remaining: &[PlannedStep],
    host_triple: &str,
) {
    use crate::remote_build::attestation_v2::{
        step_evidences_from_cargo, StepEvidence, StepStatus,
    };
    for step in remaining {
        match step {
            PlannedStep::Cargo { label, args } => out.extend(step_evidences_from_cargo(
                label,
                args,
                host_triple,
                StepStatus::Missing,
                None,
                0,
                Some("not executed after earlier step failure".into()),
            )),
            PlannedStep::Extra(extra) | PlannedStep::Python(extra) => out.push(StepEvidence {
                gate: None,
                label: extra.label.clone(),
                tool: extra
                    .program
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "extra".into()),
                target: host_triple.to_owned(),
                args: extra.args.clone(),
                status: StepStatus::Missing,
                exit_code: None,
                duration_ms: 0,
                reason: Some("not executed after earlier step failure".into()),
            }),
            PlannedStep::Check(check) => out.push(StepEvidence {
                gate: None,
                label: check.command.label.clone(),
                tool: check
                    .command
                    .program
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "check".into()),
                target: host_triple.to_owned(),
                args: check.command.args.clone(),
                status: StepStatus::Missing,
                exit_code: None,
                duration_ms: 0,
                reason: Some("not executed after earlier step failure".into()),
            }),
        }
    }
}

/// Provision once, before any lint child starts (soldr#4838): the pinned
/// toolchain, then every unique non-Dylint `--target` in one locked
/// `rustup target add` (soldr#4519). Children then find both on the lock-free
/// fast path instead of each provisioning the same home. Does nothing for
/// steps that name no cross target, and nothing offline. Already-installed
/// toolchains and targets spawn no rustup.
pub(crate) fn provision_before_fanout<'a>(
    steps: impl IntoIterator<Item = &'a [String]>,
) -> Result<(), SoldrError> {
    if crate::core::flag("CARGO_NET_OFFLINE") {
        return Ok(());
    }
    let host = crate::pyo3_detect::host_triple();
    let mut cross = false;
    let mut targets = Vec::new();
    for args in steps {
        let parsed = soldr_core::cargo_args::ParsedCargoInvocation::parse(args);
        let is_dylint = cargo_front_door::first_cargo_subcommand(args) == Some("dylint");
        for target in parsed.effective_targets() {
            if target == host {
                continue;
            }
            cross = true;
            // Dylint targets belong to the lint library's toolchain, not the pin.
            if !is_dylint && !targets.iter().any(|t| t == target) {
                targets.push(target.clone());
            }
        }
    }
    if !cross {
        return Ok(());
    }
    crate::toolchain_readiness::ensure_pinned_toolchain_installed()?;
    crate::prepare_cmd::rustup_add_targets(&targets)
}

/// The Cargo argv of a planned step, if it is one.
pub(crate) fn cargo_step_args(step: &PlannedStep) -> Option<&[String]> {
    match step {
        PlannedStep::Cargo { args, .. } => Some(args),
        PlannedStep::Extra(_) | PlannedStep::Python(_) | PlannedStep::Check(_) => None,
    }
}

fn prepare_arg_targets(steps: &[Vec<String>]) -> Result<(), SoldrError> {
    provision_before_fanout(steps.iter().map(Vec::as_slice))
}

/// Per-step preparation shared by every runner: a cross-target Clippy only
/// needs the target's std, not a full cross linker. `rustup_add_target` is
/// idempotent, a no-op for the host triple, and routes through soldr's managed
/// rustup/cargo homes rather than a bare `rustup` on PATH.
pub(crate) fn prepare_cargo_step(args: &[String]) -> Result<(), SoldrError> {
    // Offline runs use preinstalled target standard libraries; Cargo reports
    // a missing one without initiating a target download.
    if crate::core::flag("CARGO_NET_OFFLINE") {
        return Ok(());
    }
    let dylint = cargo_front_door::first_cargo_subcommand(args) == Some("dylint");
    if !dylint {
        if let Some(target) = target_arg_value(args) {
            crate::prepare_cmd::rustup_add_target(&target)?;
        }
    }
    Ok(())
}

async fn run_cargo_step(
    args: &[String],
    policy: crate::front_door_policy::FrontDoorPolicy,
) -> Result<i32, SoldrError> {
    prepare_cargo_step(args)?;
    let mut command = cargo_step_command(&current_soldr_binary()?, args, policy);
    crate::exit_guard::mark_spoke();
    let status = kernal_api::rt::tokio::task::spawn_blocking(move || {
        spawn_guarded(&mut command).and_then(|mut child| {
            crate::platform::wait::wait_for(&mut child, crate::platform::wait::WHOLE_COMMAND)
        })
    })
    .await
    .map_err(std::io::Error::other)
    .and_then(|result| result)
    .map_err(|error| SoldrError::Other(format!("lint: failed to run cargo step: {error}")))?;
    let code = status.code().unwrap_or(1);
    if code != 0 {
        if let Some(target) = target_arg_value(args) {
            let dylint = cargo_front_door::first_cargo_subcommand(args) == Some("dylint");
            let command = if dylint { "dylint" } else { "clippy" };
            eprintln!("soldr lint: {command} failed for target {target}");
        }
    }
    Ok(code)
}

pub(crate) use soldr_core::cargo_args::target_arg_value;

/// Label of the in-place format pass `soldr lint` runs before the `fmt`
/// check when it may fix (soldr#4006).
pub(crate) const FMT_FIX_LABEL: &str = "fmt-fix";

/// The files `cargo fmt -- -l` rewrote. The step log also holds the child's
/// stderr, so only Rust source paths count.
pub(crate) fn fixed_files(output: &str) -> Vec<String> {
    output
        .lines()
        .map(str::trim)
        .filter(|line| line.ends_with(".rs"))
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_extra_tool_fails_naming_the_tool() {
        let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
        let error = plan_extras(
            &[vec![
                "definitely-not-a-real-tool-3958".into(),
                "check".into(),
            ]],
            tmp.path(),
        )
        .expect_err("missing tool");
        let message = error.to_string();
        assert!(
            message.contains("definitely-not-a-real-tool-3958"),
            "{message}"
        );
        assert!(message.contains("not found"), "{message}");
    }

    #[test]
    fn extra_with_a_path_resolves_against_the_workspace_root() {
        let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
        std::fs::create_dir_all(tmp.path().join("ci")).expect("dir");
        std::fs::write(tmp.path().join("ci/guard.sh"), "").expect("script");
        let planned = plan_extras(&[vec!["ci/guard.sh".into(), "--strict".into()]], tmp.path())
            .expect("plan");
        let PlannedStep::Extra(extra) = &planned[0] else {
            panic!("expected an extra step");
        };
        assert_eq!(extra.program, tmp.path().join("ci/guard.sh"));
        assert_eq!(extra.args, vec!["--strict".to_string()]);
        assert_eq!(extra.cwd, tmp.path());
        assert_eq!(planned[0].label(), "ci/guard.sh --strict");
    }

    // soldr#4016: every runner executes a cargo step as a `soldr cargo`
    // child, so cross Clippy and cross Dylint get the same per-target C
    // toolchain prep the `soldr cargo` dispatch applies, scoped to that child.
    #[test]
    fn cargo_steps_run_through_the_soldr_cargo_dispatch() {
        let args = vec![
            "clippy".to_string(),
            "--target".into(),
            "x86_64-pc-windows-msvc".into(),
        ];
        let command = cargo_step_command(
            Path::new("/bin/soldr"),
            &args,
            crate::front_door_policy::FrontDoorPolicy::default(),
        );
        let argv: Vec<String> = command
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(command.get_program(), "/bin/soldr");
        assert_eq!(
            argv,
            ["cargo", "clippy", "--target", "x86_64-pc-windows-msvc"]
        );
    }

    #[test]
    fn clippy_step_scrubs_dylint_scope_env_while_dylint_step_preserves_override() {
        let clippy = cargo_step_command(
            Path::new("/bin/soldr"),
            &["clippy".to_string(), "--workspace".into()],
            crate::front_door_policy::FrontDoorPolicy::default(),
        );
        let clippy_envs: std::collections::HashMap<_, _> = clippy.get_envs().collect();
        for key in [
            crate::dylint_toolchain::TOOLCHAIN_ENV_VAR,
            crate::dylint_toolchain::PREPARED_IDENTITY_ENV_VAR,
            crate::dylint_toolchain::CACHE_IDENTITY_ENV_VAR,
        ] {
            assert_eq!(
                clippy_envs.get(std::ffi::OsStr::new(key)),
                Some(&None),
                "clippy step must remove {key}"
            );
        }

        let dylint = cargo_step_command(
            Path::new("/bin/soldr"),
            &["dylint".to_string(), "--all".into()],
            crate::front_door_policy::FrontDoorPolicy::default(),
        );
        let dylint_envs: std::collections::HashMap<_, _> = dylint.get_envs().collect();
        assert!(
            !dylint_envs.contains_key(std::ffi::OsStr::new(
                crate::dylint_toolchain::TOOLCHAIN_ENV_VAR
            )),
            "dylint step must preserve caller SOLDR_DYLINT_TOOLCHAIN"
        );
    }

    #[test]
    fn extra_command_scrubs_soldr_porcelain() {
        let extra = ExtraCommand {
            label: "custom check".into(),
            program: PathBuf::from("/bin/true"),
            args: Vec::new(),
            cwd: PathBuf::from("."),
        };
        let cmd = extra_command(&extra);
        let envs: std::collections::HashMap<_, _> = cmd.get_envs().collect();
        assert_eq!(
            envs.get(std::ffi::OsStr::new(
                crate::core::EnvKey::SoldrPorcelain.name()
            )),
            Some(&None),
            "extra_command must scrub SOLDR_PORCELAIN"
        );
    }
}
