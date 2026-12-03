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

pub(super) fn execute_action(
    soldr: &Path,
    cache_root: &Path,
    source: &Path,
    build_output: &Path,
    request: &Start,
    transcript: &Transcript,
    runtime_requests: &Path,
    step_report_path: &Path,
) -> io::Result<(std::process::Output, &'static str, bool)> {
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
            .env("CARGO_TARGET_DIR", &target)
            .arg(action);
        if action_kind == Action::Lint {
            command.env(
                super::super::attestation_v2::STEP_REPORT_ENV,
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
