//! Concurrent execution of non-compiling local steps in `soldr lint attest-plan`
//! (`soldr#5559`).
//!
//! Runs `Format`, `Guard`, all `PythonLint` steps, and optional `PythonTest`
//! concurrently with each other and with the Rust compile wave, returning step
//! evidence in deterministic planned order.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use super::{AttestPlanStep, PlanStepKind};
use crate::cargo_front_door::porcelain_lint;
use crate::core::tools::passthrough::{
    ForwardedArgv, PassthroughCommand, PassthroughKind, PassthroughRequest,
};
use crate::core::CommandEnvExt as _;
use crate::core::{ChildEnvPolicy, SoldrError};
use crate::remote_build::attestation_v2::{StepEvidence, StepStatus};
use soldr_cli_build::tools::soldr::{SoldrOptions, SoldrRequest, SoldrTool, WrapperPolicy};

pub(crate) async fn execute_with_local_steps(
    cwd: PathBuf,
    local_steps: Vec<AttestPlanStep>,
    rust: impl std::future::Future<Output = Result<Vec<StepEvidence>, SoldrError>>,
) -> Result<Vec<StepEvidence>, SoldrError> {
    if local_steps.is_empty() {
        return rust.await;
    }
    let local_handle = kernal_api::rt::tokio::task::spawn_blocking(move || {
        run_local_steps_parallel(&cwd, &local_steps)
    });
    let (rust_result, local_result) = kernal_api::rt::tokio::join!(rust, local_handle);
    let mut combined = rust_result?;
    let local_evidence = local_result.map_err(|err| SoldrError::CommandFailed {
        message: format!("lint attest-plan: local worker failed: {err}"),
    })??;
    combined.extend(local_evidence);
    Ok(combined)
}

pub(crate) fn run_local_steps_parallel(
    cwd: &Path,
    steps: &[AttestPlanStep],
) -> Result<Vec<StepEvidence>, SoldrError> {
    if steps.is_empty() {
        return Ok(Vec::new());
    }
    if steps.len() == 1 {
        return Ok(run_single_local_step(cwd, &steps[0])?.into_iter().collect());
    }
    std::thread::scope(|scope| {
        let handles: Vec<_> = steps
            .iter()
            .map(|step| scope.spawn(move || run_single_local_step(cwd, step)))
            .collect();
        let mut evidence = Vec::with_capacity(steps.len());
        let mut first_err: Option<SoldrError> = None;
        for handle in handles {
            match handle.join() {
                Ok(Ok(Some(item))) => evidence.push(item),
                Ok(Ok(None)) => {}
                Ok(Err(err)) => {
                    first_err.get_or_insert(err);
                }
                Err(_) => {
                    first_err.get_or_insert_with(|| SoldrError::CommandFailed {
                        message: "lint attest-plan: local step thread panicked".into(),
                    });
                }
            }
        }
        if let Some(err) = first_err {
            return Err(err);
        }
        Ok(evidence)
    })
}

pub(crate) fn build_local_step_command(cwd: &Path, step: &AttestPlanStep) -> Option<Command> {
    let (program, rest) = step.argv.split_first()?;
    let mut cmd =
        if step.kind == PlanStepKind::Format && rest.first().map(String::as_str) == Some("cargo") {
            let tool = SoldrTool::new(SoldrOptions::new(program).with_cwd(cwd));
            if rest
                .iter()
                .map(String::as_str)
                .eq(["cargo", "fmt", "--all", "--", "--check"])
            {
                tool.plan_command(SoldrRequest::CargoFmtCheck)
            } else {
                tool.plan_command(SoldrRequest::CargoStep {
                    args: &rest[1..],
                    preserve_dylint_scope: false,
                    inherit_process_group: false,
                    wrapper: WrapperPolicy::RemoveOwned,
                })
            }
        } else {
            PassthroughCommand::from_program(PassthroughKind::LintExtra, program)
                .ok()?
                .render_request(PassthroughRequest {
                    env_policy: ChildEnvPolicy::Probe,
                    forwarded: ForwardedArgv::Strings(rest),
                    working_dir: Some(cwd),
                })
        };
    if step.kind == PlanStepKind::Format {
        // Format re-invokes `soldr cargo fmt --all -- --check` from a FrontDoor
        // parent; declare the sanctioned lint-extra edge and scrub porcelain mode
        // so strict re-entrancy guards accept it (soldr#5614, soldr#5114).
        porcelain_lint::scrub_child_env(&mut cmd);
        cmd.env_key(crate::core::EnvKey::SoldrInternalLintExtra, "1");
    }
    Some(cmd)
}

fn run_single_local_step(
    cwd: &Path,
    step: &AttestPlanStep,
) -> Result<Option<StepEvidence>, SoldrError> {
    let Some(mut cmd) = build_local_step_command(cwd, step) else {
        return Ok(None);
    };
    let started = Instant::now();
    let output = crate::platform::wait::output_for(&mut cmd, crate::platform::wait::WHOLE_COMMAND)
        .map_err(|source| SoldrError::CommandSpawn {
            context: format!("lint attest-plan step `{}`", step.label),
            source,
        })?;
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let code = output.status.code().unwrap_or(1);
    if code != 0 {
        let mut stderr = std::io::stderr().lock();
        let _ = stderr.write_all(&output.stdout);
        let _ = stderr.write_all(&output.stderr);
        let _ = stderr.flush();
    }
    Ok(Some(StepEvidence {
        gate: Some(step.gate.clone()),
        label: step.label.clone(),
        tool: step.tool.clone(),
        target: step.target.clone(),
        args: step.argv.clone(),
        status: if code == 0 {
            StepStatus::Passed
        } else {
            StepStatus::Failed
        },
        exit_code: Some(code),
        duration_ms,
        reason: None,
    }))
}
