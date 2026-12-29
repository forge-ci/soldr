//! Run one stage group to completion and reduce it to an exit code. A failing
//! `cargo-audit` stage is scoped by the soldr#3785 policy here (soldr#4134).

use super::super::model::Stage;
use super::{cancel_child, exit_code, report_status, StageSpawner};
use crate::core::SoldrError;
use std::process::Child;
use std::time::Duration;

pub(super) async fn run_stage_group(
    spawner: &impl StageSpawner,
    stages: &[&Stage],
) -> Result<i32, SoldrError> {
    if stages.len() == 1 {
        return wait_one(spawner, spawner.spawn_stage(stages[0])?, stages[0]).await;
    }
    let mut children = Vec::with_capacity(stages.len());
    for &stage in stages {
        match spawner.spawn_stage(stage) {
            Ok(child) => children.push((stage, child)),
            Err(error) => {
                cancel_remaining(&mut children, None);
                return Err(error);
            }
        }
    }
    wait_parallel(spawner, &mut children).await
}

async fn wait_one(
    spawner: &impl StageSpawner,
    mut child: Child,
    stage: &Stage,
) -> Result<i32, SoldrError> {
    let stderr_tap =
        super::super::warning_gate::StderrTap::attach_for_stage(&stage.name, child.stderr.take());
    let (child, status, warnings) = kernal_api::rt::tokio::task::spawn_blocking(move || {
        let status =
            crate::platform::wait::wait_for(&mut child, crate::platform::wait::LONG_CHILD)?;
        let warnings = stderr_tap.finish();
        Ok::<_, std::io::Error>((child, status, warnings))
    })
    .await
    .map_err(std::io::Error::other)??;
    report_status(stage, &child, status);
    let code = stage_exit_code(spawner, stage, status).await;
    Ok(super::super::warning_gate::enforce_stage_warnings(
        &stage.name,
        code,
        &warnings,
    ))
}

/// A stage's exit code after the soldr#3785 audit policy (soldr#4134).
async fn stage_exit_code(
    spawner: &impl StageSpawner,
    stage: &Stage,
    status: std::process::ExitStatus,
) -> i32 {
    super::super::audit_policy::effective_exit_code_async(
        &stage.name,
        exit_code(status),
        || spawner.audit_finding_blocks(stage),
        || spawner.emit_non_blocking_audit_warning(),
    )
    .await
}

pub(super) async fn wait_parallel(
    spawner: &impl StageSpawner,
    children: &mut [(&Stage, Child)],
) -> Result<i32, SoldrError> {
    // Each child's effective code, decided once when it is first seen done.
    let mut codes: Vec<Option<i32>> = vec![None; children.len()];
    let mut taps: Vec<Option<super::super::warning_gate::StderrTap>> = children
        .iter_mut()
        .map(|(stage, child)| {
            Some(super::super::warning_gate::StderrTap::attach_for_stage(
                &stage.name,
                child.stderr.take(),
            ))
        })
        .collect();
    loop {
        let mut complete = 0;
        for index in 0..children.len() {
            let failure = {
                let polled = children[index].1.try_wait();
                let status = match polled {
                    Ok(status) => status,
                    Err(error) => {
                        cancel_remaining(children, None);
                        return Err(error.into());
                    }
                };
                let (stage, child) = &mut children[index];
                if let Some(status) = status {
                    complete += 1;
                    let code = if let Some(cached) = codes[index] {
                        cached
                    } else {
                        report_status(stage, child, status);
                        let warnings = taps[index]
                            .take()
                            .map(super::super::warning_gate::StderrTap::finish)
                            .unwrap_or_default();
                        let base = stage_exit_code(spawner, stage, status).await;
                        let computed = super::super::warning_gate::enforce_stage_warnings(
                            &stage.name,
                            base,
                            &warnings,
                        );
                        codes[index] = Some(computed);
                        computed
                    };
                    (code != 0).then_some((child.id(), code))
                } else {
                    None
                }
            };
            if let Some((failed_pid, code)) = failure {
                cancel_remaining(children, Some(failed_pid));
                return Ok(code);
            }
        }
        if complete == children.len() {
            return Ok(0);
        }
        kernal_api::rt::tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn cancel_remaining(children: &mut [(&Stage, Child)], failed_pid: Option<u32>) {
    for (stage, child) in children {
        if Some(child.id()) == failed_pid {
            continue;
        }
        if child.try_wait().ok().flatten().is_some() {
            continue;
        }
        cancel_child(stage, child);
    }
}
