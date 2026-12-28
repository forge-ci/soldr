//! Supervision loop running the peer stage chain alongside the serial Dylint
//! branch for `ci_test/execute.rs`.
//!
//! Extracted from `ci_test/execute.rs` to keep production source files within
//! the 1,000-line ceiling (soldr#5496).

use super::*;

struct RunningStage<'a> {
    stage: &'a Stage,
    child: Child,
    stderr_tap: super::super::warning_gate::StderrTap,
    started: Instant,
}

pub(super) fn supervise_parallel_stage_and_dylint<'a>(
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
pub(super) fn supervise_peer_chain_and_dylint<'a>(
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
            let elapsed_ms = completed.started.elapsed().as_millis() as u64;
            report_completed(&completed, status);
            let warnings = completed.stderr_tap.finish();
            let code = super::super::warning_gate::enforce_stage_warnings(
                &completed.stage.name,
                exit_code(status),
                &warnings,
            );
            spawner.record_stage_outcome(&completed.stage.name, elapsed_ms, code);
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
            let elapsed_ms = completed.started.elapsed().as_millis() as u64;
            report_completed(&completed, status);
            let warnings = completed.stderr_tap.finish();
            let code = super::super::warning_gate::enforce_stage_warnings(
                &completed.stage.name,
                exit_code(status),
                &warnings,
            );
            spawner.record_stage_outcome(&completed.stage.name, elapsed_ms, code);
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

fn spawn_running<'a>(
    spawner: &impl StageSpawner,
    stage: &'a Stage,
) -> Result<RunningStage<'a>, SoldrError> {
    let mut child = spawner.spawn_stage(stage)?;
    let stderr_tap =
        super::super::warning_gate::StderrTap::attach_for_stage(&stage.name, child.stderr.take());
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
