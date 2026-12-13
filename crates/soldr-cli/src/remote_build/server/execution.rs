use crate::core::CommandEnvExt as _;
use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
};

use prost::Message;

use crate::attestation_stats::live::{ActiveSessionGuard, LiveTracker, SessionContext, Stage};
use crate::attestation_stats::WorkerTimer;

use super::{
    compile_args, lock_session, manifest, prepare_sources, relative_path, runner_soldr, runtime,
    slots, test_outputs, Action, Start, Transcript,
};

pub(super) struct PreparedRun {
    pub(super) request: Start,
    pub(super) runner_lock: fs::File,
    pub(super) cache_root: PathBuf,
    pub(super) manifest: Option<manifest::Manifest>,
    pub(super) lease: Option<slots::Lease>,
    pub(super) source: PathBuf,
    pub(super) build_output: PathBuf,
    pub(super) changes: Option<slots::OutputChanges>,
    pub(super) live_guard: ActiveSessionGuard,
}

pub(super) fn prepare_run(
    root: &Path,
    session: &Path,
    output: &Path,
    id: &str,
    slot_limit: Option<u32>,
    timer: &mut WorkerTimer,
    live: &Arc<LiveTracker>,
) -> io::Result<PreparedRun> {
    let request = Start::decode(fs::read(session.join("start.pb"))?.as_slice())?;
    let action_name = Action::try_from(request.action).map_or("unknown", Action::stats_name);
    let manifest_preview = manifest::decode(request.manifest_json.as_deref(), &request.commit)
        .ok()
        .flatten();
    let live_guard = live.begin_session(
        id,
        action_name,
        SessionContext {
            repo: manifest_preview
                .as_ref()
                .map(manifest::Manifest::repository_slug),
            branch: manifest_preview
                .as_ref()
                .and_then(|item| item.branch().map(str::to_owned)),
            commit: (!request.commit.is_empty()).then(|| request.commit.clone()),
            args: &request.args,
        },
    );
    let runner_lock = match lock_session(root, session, &request) {
        Ok(lock) => lock,
        Err(error) => {
            live_guard.fail(&error.to_string());
            return Err(error);
        }
    };
    let lock_ms = timer.locked();
    live.set_stage(id, Stage::Prepare, Some(lock_ms));
    let manifest = manifest::decode(request.manifest_json.as_deref(), &request.commit)?;
    let lease = manifest
        .as_ref()
        .filter(|_| slot_limit != Some(0))
        .map(|manifest| slots::Lease::acquire(root, id, manifest, slot_limit))
        .transpose()?;
    if let Some(lease) = &lease {
        live.set_slot(id, lease.slot);
    }
    let workspace = lease
        .as_ref()
        .map_or(session, |lease| lease.workspace.as_path());
    let (source, build_output) =
        prepare_sources(root, session, workspace, output, &request, lease.is_some())?;
    let changes = lease
        .as_ref()
        .map(|lease| slots::OutputChanges::capture(&lease.workspace, &request))
        .transpose()?;
    Ok(PreparedRun {
        request,
        runner_lock,
        cache_root: root.join("compiler"),
        manifest,
        lease,
        source,
        build_output,
        changes,
        live_guard,
    })
}

pub(super) struct ExecuteActionContext<'a> {
    pub(super) soldr: &'a Path,
    pub(super) cache_root: &'a Path,
    pub(super) source: &'a Path,
    pub(super) build_output: &'a Path,
    pub(super) request: &'a Start,
    pub(super) transcript: &'a Transcript,
    pub(super) runtime_requests: &'a Path,
    pub(super) step_report_path: &'a Path,
}

pub(super) fn execute_action(
    ctx: &ExecuteActionContext<'_>,
) -> io::Result<(std::process::Output, &'static str, bool)> {
    let ExecuteActionContext {
        soldr,
        cache_root,
        source,
        build_output,
        request,
        transcript,
        runtime_requests,
        step_report_path,
    } = *ctx;
    let action = Action::try_from(request.action).map_err(io::Error::other)?;
    let mut arguments = compile_args(action, &request.args, build_output)?;
    if action == Action::CargoTestRuntime {
        if transcript.sink.is_none() || !request.working_tree {
            return Err(io::Error::other(
                "test runtime requires a streamed worktree build",
            ));
        }
        runtime::configure_runner(&mut arguments, soldr, source, runtime_requests)?;
    }
    let full_lint = action == Action::Lint
        && arguments.first().map(String::as_str) == Some("rust")
        && arguments.iter().any(|arg| arg == "--check");
    let action_kind = action;
    let action = action.worker_command(&mut arguments);
    let directory = match &request.work_dir {
        Some(directory) => {
            let directory = fs::canonicalize(source.join(relative_path(directory)?))?;
            if !directory.starts_with(fs::canonicalize(source)?) || !directory.is_dir() {
                return Err(io::Error::other("work directory is outside the snapshot"));
            }
            directory
        }
        None => source.to_path_buf(),
    };
    let target = build_output.join("target");
    let command = || {
        let mut command = runner_soldr(soldr, cache_root);
        command
            .current_dir(&directory)
            .env_key(crate::core::EnvKey::CargoTargetDir, &target)
            .arg(action);
        if action_kind == Action::Lint {
            command.env_key(
                crate::core::EnvKey::SoldrLintStepReportPath,
                step_report_path,
            );
        }
        command
    };
    let result = transcript.run(command().args(&arguments))?;
    if result.status.success() && test_outputs::requested(request) {
        test_outputs::save(
            transcript,
            source,
            &target,
            build_output,
            command(),
            &arguments,
        )?;
    }
    Ok((result, action, full_lint))
}

pub(super) struct V2PublishRequest<'a> {
    pub(super) id: &'a str,
    pub(super) root: &'a Path,
    pub(super) output: &'a Path,
    pub(super) step_report_path: &'a Path,
    pub(super) request: &'a Start,
    pub(super) source: &'a Path,
    pub(super) build_output: &'a Path,
    pub(super) manifest: Option<&'a super::manifest::Manifest>,
    pub(super) action: &'a str,
    pub(super) result_code: i32,
    pub(super) exit_code: i32,
    pub(super) command_ms: u64,
    pub(super) full_lint: bool,
}

pub(super) fn publish_v2_and_snapshot(
    signer: &super::AttestationSigner,
    req: &V2PublishRequest<'_>,
) -> io::Result<String> {
    let input = super::attestation_v2::PublishV2Input {
        id: req.id,
        blobs_dir: &req.root.join("blobs"),
        output_dir: req.output,
        step_report_path: req.step_report_path,
        request: req.request,
        repository: req.manifest.map(super::manifest::Manifest::repository_slug),
        action: req.action,
        result_code: req.result_code,
        command_exit_code: req.exit_code,
        command_ms: req.command_ms,
    };
    let tree_id = super::attestation_v2::publish_signed_v2(signer, &input)?;
    if req.result_code == 0 && req.full_lint {
        let repo = req
            .manifest
            .map(super::manifest::Manifest::repository_slug)
            .unwrap_or_else(|| "unknown/repo".to_owned());
        let branch = req
            .manifest
            .and_then(super::manifest::Manifest::branch)
            .unwrap_or("main");
        let _ = super::super::attest_snapshot::maybe_freeze_worker_target(
            req.source,
            &req.build_output.join("target"),
            &repo,
            branch,
            &tree_id,
        );
    }
    Ok(tree_id)
}
