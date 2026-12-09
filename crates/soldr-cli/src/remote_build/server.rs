use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use cap_fs_ext::DirExt;
use cap_std::{ambient_authority, fs::Dir};
use globset::{GlobBuilder, GlobSetBuilder};
use prost::Message;

use crate::attestation_stats::live::{LiveTracker, Stage};
use crate::attestation_stats::{outbox, OutcomeKind, WorkerTimer};
use crate::platform::{fs::permissions, wait};

use super::access::SessionAccess;
use super::attestation_v2::{self, AttestationSigner};
use super::slots;
use super::snapshot::{digest, relative_path};
use super::wire::{self, Action, Artifact, Artifacts, Blob, Fetch, ResultFrame, Session, Start};
use super::{artifacts, control, manifest, retention};

mod execution;
mod http;
mod output;
mod runtime;
pub(super) use runtime::run_test_program;
mod test_outputs;
pub(super) use http::{serve, serve_with_attestation_key};
use output::{finished_output, publish_session_failure};

pub(super) fn key(value: &str, len: usize) -> io::Result<&str> {
    if value.len() == len
        && value
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    {
        Ok(value)
    } else {
        Err(io::Error::other("invalid remote build identifier"))
    }
}

fn dispatch(
    root: &Path,
    operation: &str,
    body: &[u8],
    artifact_streams: u8,
    connection: &retention::Connection,
    access: &SessionAccess,
) -> io::Result<Vec<u8>> {
    let parts: Vec<_> = operation.split('/').collect();
    match parts.as_slice() {
        ["capabilities"] => wire::encode(&wire::Capabilities::worker()?),
        ["start"] => start(root, wire::decode(body)?, access),
        ["blob", hash] => store_blob(root, hash, wire::decode(body)?),
        ["workspace", id] => store_workspace(root, key(id, 32)?, wire::decode(body)?),
        ["artifact-list", id] => artifacts::inventory(
            &finished_output(root, id, connection)?.path,
            wire::decode(body)?,
            artifact_streams,
        ),
        ["fetch", id] => fetch(
            &finished_output(root, id, connection)?.path,
            wire::decode(body)?,
        ),
        _ => Err(io::Error::other("unknown remote build operation")),
    }
}

fn store_workspace(root: &Path, id: &str, batch: wire::WorkspaceBatch) -> io::Result<Vec<u8>> {
    if let Some(reply) = batch.runtime_reply {
        if !batch.blobs.is_empty() {
            return Err(io::Error::other(
                "a test runtime reply cannot include workspace blobs",
            ));
        }
        return runtime::store_result(root, id, reply);
    }

    let request =
        Start::decode(fs::read(root.join("sessions").join(id).join("start.pb"))?.as_slice())?;
    let expected: std::collections::HashSet<_> = request
        .files
        .iter()
        .map(|file| file.digest.as_str())
        .collect();
    for entry in batch.blobs {
        if !expected.contains(entry.digest.as_str()) {
            return Err(io::Error::other(
                "workspace blob was not declared in the session",
            ));
        }
        persist_blob(root, &entry.digest, &entry.data)?;
    }
    wire::encode(&Blob::default())
}

fn start(root: &Path, request: Start, access: &SessionAccess) -> io::Result<Vec<u8>> {
    if !request.working_tree || !request.commit.is_empty() {
        if request.commit.len() != 40 && request.commit.len() != 64 {
            return Err(io::Error::other("invalid commit ID"));
        }
        key(&request.commit, request.commit.len())?;
    }
    if request.working_tree && request.manifest_json.is_some() {
        return Err(io::Error::other(
            "worktree builds cannot carry a commit manifest",
        ));
    }
    if let Some(directory) = &request.work_dir {
        relative_path(directory)?;
        if !request.working_tree {
            return Err(io::Error::other("work directory requires a worktree build"));
        }
    }
    let manifest = manifest::decode(request.manifest_json.as_deref(), &request.commit)?;
    Action::try_from(request.action).map_err(io::Error::other)?;
    let mut missing = std::collections::BTreeSet::new();
    let paths: std::collections::BTreeSet<_> = request
        .files
        .iter()
        .map(|file| file.path.as_str())
        .collect();
    if paths.len() != request.files.len() {
        return Err(io::Error::other("duplicate remote source path"));
    }
    for file in &request.files {
        let path = relative_path(&file.path)?;
        if path
            .ancestors()
            .skip(1)
            .any(|parent| parent.to_str().is_some_and(|path| paths.contains(path)))
        {
            return Err(io::Error::other(
                "remote source path has a file as an ancestor",
            ));
        }
        key(&file.digest, 64)?;
        if !root.join("blobs").join(&file.digest).is_file() {
            missing.insert(file.digest.clone());
        }
    }

    let mut random = [0; 16];
    kernal_api::random::SecureRandom::fill(&mut random).map_err(io::Error::other)?;
    let id = crate::core::hex_lower(&random);
    let directory = root.join("sessions").join(&id);
    #[expect(
        clippy::create_dir,
        reason = "atomic unique random session directory must fail if the random id collides"
    )]
    fs::create_dir(&directory)?;
    access.record(&directory)?;
    fs::write(
        directory.join("manifest.json"),
        serde_json::to_vec_pretty(&manifest)?,
    )?;
    fs::write(directory.join("start.pb"), request.encode_to_vec())?;
    wire::encode(&Session {
        id,
        missing: missing.into_iter().collect(),
        manifest_accepted: manifest.is_some(),
        working_tree_accepted: request.working_tree,
    })
}

fn store_blob(root: &Path, hash: &str, blob: Blob) -> io::Result<Vec<u8>> {
    persist_blob(root, hash, &blob.data)?;
    wire::encode(&Blob::default())
}

fn persist_blob(root: &Path, hash: &str, data: &[u8]) -> io::Result<()> {
    key(hash, 64)?;
    if digest(data) != hash {
        return Err(io::Error::other("uploaded blob does not match its digest"));
    }
    let directory = root.join("blobs");
    let mut staging = tempfile::NamedTempFile::new_in(&directory)?;
    staging.write_all(data)?;
    staging.persist(directory.join(hash))?;
    Ok(())
}

fn lock_session(root: &Path, session: &Path, request: &Start) -> io::Result<fs::File> {
    if let Some(source) = request
        .files
        .iter()
        .find(|source| !root.join("blobs").join(&source.digest).is_file())
    {
        return Err(io::Error::other(format!(
            "remote workspace is missing blob {}",
            source.digest
        )));
    }
    let lock = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(root.join("build.lock"))?;
    // A private worktree and output directory can share the compiler daemon.
    // Slot allocation and whole-cache exports need the worker to themselves.
    if request.manifest_json.is_some() || request.cache_zstd_level.is_some() {
        wait::lock_exclusive_announced(&lock, wait::LONG_LOCK, "remote build runner")?;
    } else {
        wait::lock_shared_for(&lock, wait::LONG_LOCK)?;
    }
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(session.join("started"))
        .map_err(|error| {
            if error.kind() == io::ErrorKind::AlreadyExists {
                io::Error::other("remote build session was already started")
            } else {
                error
            }
        })?;
    Ok(lock)
}

fn run_session(
    root: &Path,
    id: &str,
    slot_limit: Option<u32>,
    sink: Option<std::sync::Arc<control::Sink>>,
    archive: &retention::OutputDirectory,
    live: &std::sync::Arc<LiveTracker>,
    signer: &AttestationSigner,
) -> io::Result<ResultFrame> {
    let session = root.join("sessions").join(id);
    let timer = WorkerTimer::start();
    let result = run(
        root,
        &session,
        id,
        slot_limit,
        sink,
        archive,
        live,
        signer,
        timer,
    );
    if result.is_err() {
        archive.discard();
        record_worker_fault(root, &session, id, live);
    }
    result
}

fn record_worker_fault(root: &Path, session: &Path, id: &str, live: &LiveTracker) {
    let Ok(raw) = fs::read(session.join("start.pb")) else {
        return;
    };
    let Ok(request) = Start::decode(raw.as_slice()) else {
        return;
    };
    let manifest = manifest::decode(request.manifest_json.as_deref(), &request.commit)
        .ok()
        .flatten();
    let mut timing = WorkerTimer::start().finish();
    timing.publication_ms = Some(0);
    record_completion(
        root,
        kernal_api::platform::host::hostname(),
        id,
        &request,
        1,
        OutcomeKind::WorkerFault,
        timing,
        manifest.as_ref(),
        live,
    );
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn run(
    root: &Path,
    session: &Path,
    id: &str,
    slot_limit: Option<u32>,
    sink: Option<std::sync::Arc<control::Sink>>,
    archive: &retention::OutputDirectory,
    live: &std::sync::Arc<LiveTracker>,
    signer: &AttestationSigner,
    mut timer: WorkerTimer,
) -> io::Result<ResultFrame> {
    let output = &archive.path().join("output");
    let build = execution::prepare_run(root, session, output, id, slot_limit, &mut timer, live)?;
    let request = &build.request;
    let lease = build.lease;
    let soldr = std::env::current_exe()?;
    let transcript = Transcript::new(
        parent(output)?,
        sink,
        Some((std::sync::Arc::clone(live), id.to_owned())),
    )?;
    let prep_ms = timer.command_started();
    live.set_stage(id, Stage::Command, Some(prep_ms));
    let step_report_path = session.join("lint-steps.json");
    let (result, action, full_lint) =
        execution::execute_action(&execution::ExecuteActionContext {
            soldr: &soldr,
            cache_root: &build.cache_root,
            source: &build.source,
            build_output: &build.build_output,
            request,
            transcript: &transcript,
            runtime_requests: &session.join("test-runtime"),
            step_report_path: &step_report_path,
        })?;
    let command_ms = timer.command_finished();
    live.set_stage(id, Stage::Postprocess, Some(command_ms));
    let exit_code = result.status.code().unwrap_or(1);
    let mut stderr = result.stderr;
    let stderr_before_postprocessing = stderr.len();
    let (cook_ready, cook_archive_sha256, cache_saved) = postprocess_outputs(
        PostprocessContext {
            root,
            soldr: &soldr,
            output,
            cache_root: &build.cache_root,
            source: &build.source,
            manifest: &build.manifest,
            lease: lease.as_ref(),
            changes: build.changes,
            cache_zstd_level: request.cache_zstd_level,
            exit_code,
            full_lint,
        },
        &mut stderr,
    )?;
    let (result_code, outcome_kind) = classify_run_outcome(
        result.status.code(),
        cache_saved,
        cook_ready,
        &result.stdout,
        &stderr,
    );
    let mut timing = timer.finish();
    live.set_stage(id, Stage::Publish, Some(timing.postprocessing_ms));
    let publication_started = Instant::now();
    let runner_name = kernal_api::platform::host::hostname();
    let tree_id = execution::publish_v2_and_snapshot(
        signer,
        &execution::V2PublishRequest {
            id,
            root,
            output,
            step_report_path: &step_report_path,
            request,
            source: &build.source,
            build_output: &build.build_output,
            manifest: build.manifest.as_ref(),
            action,
            result_code,
            exit_code,
            command_ms,
            full_lint,
        },
    )?;
    let attestation = encode_attestation(&AttestationPayload {
        id,
        timing: &timing,
        request,
        manifest: &build.manifest,
        slot: lease.as_ref().map(|lease| lease.slot),
        action,
        result_code,
        exit_code,
        outcome_kind,
        cache_saved,
        cook_ready,
        cook_archive_sha256: cook_archive_sha256.as_deref(),
        runner_name: runner_name.as_deref(),
        tree_id: &tree_id,
    })?;
    let result = ResultFrame {
        exit_code: result_code,
        stdout: result.stdout,
        stderr,
        attestation,
    };
    publish_result(
        archive,
        &result,
        &transcript,
        id,
        lease.as_ref(),
        stderr_before_postprocessing,
    )?;
    timing.publication_ms = Some(publication_started.elapsed().as_millis() as u64);
    drop((lease, build.runner_lock));
    build.live_guard.finish(result_code, outcome_kind, &timing);
    record_completion(
        root,
        runner_name,
        id,
        request,
        result_code,
        outcome_kind,
        timing,
        build.manifest.as_ref(),
        &build.source,
        live,
    );
    Ok(result)
}

fn classify_run_outcome(
    command_status_code: Option<i32>,
    cache_saved: Option<bool>,
    cook_ready: Option<bool>,
    stdout: &[u8],
    stderr: &[u8],
) -> (i32, OutcomeKind) {
    let exit_code = command_status_code.unwrap_or(1);
    let postprocess_failed = matches!(
        (exit_code, cache_saved, cook_ready),
        (0, Some(false), _) | (0, _, Some(false))
    );
    let result_code = if postprocess_failed { 1 } else { exit_code };
    let worker_fault_detected = result_code != 0
        && (control::worker_fault_marker(&String::from_utf8_lossy(stderr)).is_some()
            || control::worker_fault_marker(&String::from_utf8_lossy(stdout)).is_some());
    let outcome_kind = OutcomeKind::classify_command_run(
        command_status_code,
        postprocess_failed,
        worker_fault_detected,
    );
    (result_code, outcome_kind)
}

pub(super) fn infer_repo_slug(source: &Path) -> Option<String> {
    let text = fs::read_to_string(source.join("Cargo.toml")).ok()?;
    let manifest: toml::Table = text.parse().ok()?;
    let repo_url = manifest
        .get("workspace")
        .and_then(|ws| ws.get("package"))
        .and_then(|pkg| pkg.get("repository"))
        .and_then(toml::Value::as_str)
        .or_else(|| {
            manifest
                .get("package")
                .and_then(|pkg| pkg.get("repository"))
                .and_then(toml::Value::as_str)
        })?;
    let trimmed = repo_url
        .trim()
        .trim_end_matches('/')
        .trim_end_matches(".git");
    let path = trimmed
        .strip_prefix("https://github.com/")
        .or_else(|| trimmed.strip_prefix("http://github.com/"))
        .or_else(|| trimmed.strip_prefix("git@github.com:"))?;
    let mut parts = path.split('/');
    let owner = parts.next()?;
    let repo = parts.next()?;
    if parts.next().is_some() || owner.is_empty() || repo.is_empty() {
        return None;
    }
    let slug = format!("{owner}/{repo}");
    (slug.len() <= 128
        && !slug.contains("..")
        && slug
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'/')))
    .then_some(slug)
}

#[allow(clippy::too_many_arguments)]
fn record_completion(
    root: &Path,
    worker: Option<String>,
    session: &str,
    request: &Start,
    exit_code: i32,
    outcome_kind: OutcomeKind,
    timing: crate::attestation_stats::Timing,
    manifest: Option<&manifest::Manifest>,
    source: &Path,
    live: &LiveTracker,
) {
    outbox::record(
        root,
        outbox::CompletionRecord {
            worker,
            session,
            action: Action::try_from(request.action).map_or("unknown", Action::stats_name),
            args: &request.args,
            exit_code,
            outcome_kind,
            timing,
            repo: manifest
                .map(manifest::Manifest::repository_slug)
                .or_else(|| infer_repo_slug(source)),
            branch: manifest.and_then(|item| item.branch().map(str::to_owned)),
            commit: (!request.commit.is_empty()).then(|| request.commit.clone()),
        },
        live,
    );
}

struct PostprocessContext<'a> {
    root: &'a Path,
    soldr: &'a Path,
    output: &'a Path,
    cache_root: &'a Path,
    source: &'a Path,
    manifest: &'a Option<manifest::Manifest>,
    lease: Option<&'a slots::Lease>,
    changes: Option<slots::OutputChanges>,
    cache_zstd_level: Option<i32>,
    exit_code: i32,
    full_lint: bool,
}

fn postprocess_outputs(
    ctx: PostprocessContext<'_>,
    stderr: &mut Vec<u8>,
) -> io::Result<(Option<bool>, Option<String>, Option<bool>)> {
    let run_cook = ctx.lease.is_some() && ctx.exit_code == 0 && ctx.full_lint;
    let mut cook_archive_sha256 = None;
    if let (Some(lease), Some(changes)) = (ctx.lease, ctx.changes) {
        fs::create_dir_all(ctx.output)?;
        changes.publish(ctx.output, ctx.exit_code == 0)?;
        cook_archive_sha256 =
            cook_slot_output(ctx.root, lease, ctx.soldr, ctx.output, run_cook, stderr);
    }
    let cook_ready = run_cook.then_some(cook_archive_sha256.is_some());
    fs::write(
        ctx.output.join("manifest.json"),
        serde_json::to_vec_pretty(ctx.manifest)?,
    )?;
    let cache_saved = ctx.cache_zstd_level.map(|level| {
        save_cache(
            ctx.soldr,
            ctx.cache_root,
            ctx.source,
            &crate::core::SoldrPaths::with_root(ctx.cache_root.to_path_buf()).cache,
            ctx.output,
            level,
            stderr,
        )
    });
    Ok((cook_ready, cook_archive_sha256, cache_saved))
}

struct AttestationPayload<'a> {
    id: &'a str,
    timing: &'a crate::attestation_stats::Timing,
    request: &'a Start,
    manifest: &'a Option<manifest::Manifest>,
    slot: Option<i64>,
    action: &'a str,
    result_code: i32,
    exit_code: i32,
    outcome_kind: OutcomeKind,
    cache_saved: Option<bool>,
    cook_ready: Option<bool>,
    cook_archive_sha256: Option<&'a str>,
    runner_name: Option<&'a str>,
    tree_id: &'a str,
}

fn encode_attestation(payload: &AttestationPayload<'_>) -> io::Result<Vec<u8>> {
    let request = payload.request;
    serde_json::to_vec_pretty(&serde_json::json!({
        "schema_version": 1,
        "session": payload.id,
        "timing": payload.timing,
        "tree_id": payload.tree_id,
        "attestation_v2": "attestation-v2.json",
        "commit": (!request.working_tree).then_some(&request.commit),
        "base_commit": (request.working_tree && !request.commit.is_empty()).then_some(&request.commit),
        "manifest": payload.manifest,
        "slot": payload.slot,
        "action": payload.action,
        "args": request.args,
        "work_dir": request.work_dir,
        "exit_code": payload.result_code,
        "command_exit_code": payload.exit_code,
        "outcome_kind": payload.outcome_kind,
        "cache_saved": payload.cache_saved,
        "cook_ready": payload.cook_ready,
        "cook_archive_sha256": payload.cook_archive_sha256,
        "runner": payload.runner_name,
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "source": request.files.iter().map(|file| (&file.path, &file.digest)).collect::<std::collections::BTreeMap<_, _>>(),
    }))
    .map_err(io::Error::other)
}

fn publish_result(
    archive: &retention::OutputDirectory,
    result: &ResultFrame,
    transcript: &Transcript,
    id: &str,
    lease: Option<&slots::Lease>,
    stderr_offset: usize,
) -> io::Result<()> {
    let output = &archive.path().join("output");
    if let Some(lease) = lease {
        lease.finish(Some(result.exit_code))?;
    }
    transcript.record_stderr(&result.stderr[stderr_offset..])?;
    transcript.publish(output, result.exit_code)?;

    // Fetch uses the atomically published attestation as its readiness signal.
    let mut staging = tempfile::NamedTempFile::new_in(output)?;
    staging.write_all(&result.attestation)?;
    staging.persist(output.join("attestation.json"))?;
    archive.mark_ready();
    if let Some(sink) = &transcript.sink {
        sink.finish(
            transcript.start.elapsed().as_secs_f64(),
            result.exit_code,
            id,
        );
    }
    Ok(())
}

struct Transcript {
    start: std::time::Instant,
    file: tempfile::NamedTempFile,
    writer: std::sync::Arc<crate::platform::sync::Mutex<std::io::BufWriter<fs::File>>>,
    sink: Option<std::sync::Arc<control::Sink>>,
    live: Option<(std::sync::Arc<LiveTracker>, String)>,
}

#[derive(serde::Serialize)]
struct OutputLine {
    t: f64,
    #[serde(rename = "type")]
    kind: char,
    v: String,
}

impl Transcript {
    fn new(
        session: &Path,
        sink: Option<std::sync::Arc<control::Sink>>,
        live: Option<(std::sync::Arc<LiveTracker>, String)>,
    ) -> io::Result<Self> {
        let file = tempfile::NamedTempFile::new_in(session)?;
        let writer = std::io::BufWriter::new(file.reopen()?);
        Ok(Self {
            start: std::time::Instant::now(),
            file,
            writer: std::sync::Arc::new(crate::platform::sync::Mutex::new(writer)),
            sink,
            live,
        })
    }

    fn run(&self, command: &mut Command) -> io::Result<std::process::Output> {
        let writer = self.writer.clone();
        let start = self.start;
        let sink = self.sink.clone();
        let live = self.live.clone();
        let capture_limit = self.sink.is_none().then_some(wire::MAX_FRAME / 4);
        wait::output_for_observed(
            command,
            wait::WHOLE_COMMAND,
            capture_limit,
            move |is_stderr, line| {
                let mut writer = writer.lock();
                let record = OutputLine::new(start, if is_stderr { 'e' } else { 'o' }, line);
                write_json_line(&mut *writer, &record)?;
                if let Some(sink) = &sink {
                    sink.output(&record);
                }
                if let Some((tracker, session_id)) = &live {
                    tracker.push_output(
                        session_id,
                        is_stderr,
                        start.elapsed().as_millis() as u64,
                        line,
                    );
                }
                Ok(())
            },
        )
    }

    fn record_stderr(&self, bytes: &[u8]) -> io::Result<()> {
        let mut writer = self.writer.lock();
        let elapsed_ms = self.start.elapsed().as_millis() as u64;
        for line in bytes.split_inclusive(|&byte| byte == b'\n') {
            let record = OutputLine::new(self.start, 'e', line);
            write_json_line(&mut *writer, &record)?;
            if let Some(sink) = &self.sink {
                sink.output(&record);
            }
            if let Some((tracker, session_id)) = &self.live {
                tracker.push_output(session_id, true, elapsed_ms, line);
            }
        }
        Ok(())
    }

    fn publish(&self, output: &Path, code: i32) -> io::Result<()> {
        let mut writer = self.writer.lock();
        write_json_line(&mut *writer, &serde_json::json!({"return": code}))?;
        writer.flush()?;
        fs::copy(self.file.path(), output.join("stdout-stderr.jsonl"))?;
        Ok(())
    }
}

fn write_json_line(writer: &mut impl Write, record: &impl serde::Serialize) -> io::Result<()> {
    serde_json::to_writer(&mut *writer, record)?;
    writer.write_all(b"\n")
}

impl OutputLine {
    fn new(start: std::time::Instant, kind: char, line: &[u8]) -> Self {
        Self {
            t: (start.elapsed().as_secs_f64() * 100.0).floor() / 100.0,
            kind,
            v: String::from_utf8_lossy(line).into_owned(),
        }
    }
}

fn cook_slot_output(
    root: &Path,
    lease: &slots::Lease,
    soldr: &Path,
    output: &Path,
    run_cook: bool,
    stderr: &mut Vec<u8>,
) -> Option<String> {
    if run_cook {
        warm_cook(
            output,
            lease,
            soldr,
            &root.join("compiler"),
            &lease.workspace.join("source"),
            stderr,
        )
    } else {
        None
    }
}

fn warm_cook(
    output: &Path,
    lease: &slots::Lease,
    soldr: &Path,
    cache_root: &Path,
    source: &Path,
    stderr: &mut Vec<u8>,
) -> Option<String> {
    use crate::cache_lib::cook_archive;

    let run = || -> io::Result<String> {
        let archives = tempfile::tempdir_in(output)?;
        let target = tempfile::tempdir_in(&lease.workspace)?;
        let result = bounded_postprocessing(
            runner_soldr(soldr, cache_root)
                .current_dir(source)
                .env("CARGO_TARGET_DIR", target.path())
                .args(["cook", "--workspace", "--no-index"]),
            wait::WHOLE_COMMAND,
        )?;
        if !result.status.success() {
            return Err(io::Error::other(format!(
                "soldr cook exited with {}: {}",
                result.status,
                String::from_utf8_lossy(&result.stderr)
            )));
        }
        let packed = cook_archive::pack_cook_archive(&target.path().join("debug"), archives.path())
            .map_err(io::Error::other)?;
        let hash = crate::core::hex_lower(&packed.sha256);
        slots::reflink(
            &archives.path().join(format!("{hash}.tar.zst")),
            &output.join("cook.tar.zst"),
        )?;
        Ok(hash)
    };
    match run() {
        Ok(hash) => Some(hash),
        Err(error) => {
            stderr.extend_from_slice(
                format!("\nsoldr remote: cook archive unavailable: {error}\n").as_bytes(),
            );
            None
        }
    }
}

fn prepare_sources(
    root: &Path,
    session: &Path,
    workspace: &Path,
    output: &Path,
    request: &Start,
    slotted: bool,
) -> io::Result<(PathBuf, PathBuf)> {
    let source = workspace.join("source");
    let build_output = if slotted {
        workspace.join("output")
    } else {
        output.to_owned()
    };
    if fs::symlink_metadata(&source).is_ok() {
        fs::rename(&source, session.join("previous-source"))?;
    }
    fs::create_dir_all(&source)?;
    fs::create_dir_all(&build_output)?;
    materialize(root, &source, request, slotted)?;
    Ok((source, build_output))
}

fn materialize(root: &Path, source: &Path, request: &Start, reflink: bool) -> io::Result<()> {
    for file in request.files.iter().filter(|file| !file.symlink) {
        let path = source.join(relative_path(&file.path)?);
        fs::create_dir_all(parent(&path)?)?;
        let blob = root.join("blobs").join(key(&file.digest, 64)?);
        if reflink {
            slots::reflink(&blob, &path)?;
            if file.executable {
                permissions::make_executable(&path)?;
            }
        } else {
            write_file(&path, &fs::read(blob)?, file.executable)?;
        }
    }
    for file in request.files.iter().filter(|file| file.symlink) {
        let relative = relative_path(&file.path)?;
        let path = source.join(relative);
        fs::create_dir_all(parent(&path)?)?;
        let data = fs::read(root.join("blobs").join(key(&file.digest, 64)?))?;
        create_link(&path, &data)?;
    }

    Ok(())
}

fn save_cache(
    soldr: &Path,
    cache_root: &Path,
    source: &Path,
    cache_dir: &Path,
    output: &Path,
    level: i32,
    stderr: &mut Vec<u8>,
) -> bool {
    let cache = bounded_postprocessing(
        runner_soldr(soldr, cache_root)
            .current_dir(source)
            .args(["save", "--zstd-level"])
            .arg(level.to_string())
            .arg("--cache-dir")
            .arg(cache_dir)
            .arg("--out")
            .arg(output.join("cache.tar.zst")),
        wait::LONG_CHILD,
    );
    match cache {
        Ok(cache) if cache.status.success() => true,
        Ok(cache) => {
            stderr.extend_from_slice(b"\nRemote soldr save failed:\n");
            stderr.extend_from_slice(&cache.stderr);
            false
        }
        Err(error) => {
            stderr.extend_from_slice(format!("\nRemote soldr save failed: {error}\n").as_bytes());
            false
        }
    }
}

fn bounded_postprocessing(
    command: &mut Command,
    timeout: std::time::Duration,
) -> io::Result<std::process::Output> {
    const LIMIT: usize = 16 * 1024;
    let tail = std::sync::Arc::new(crate::platform::sync::Mutex::new(Vec::new()));
    let observed = tail.clone();
    let mut output = wait::output_for_observed(command, timeout, None, move |stderr, chunk| {
        if stderr {
            let chunk = &chunk[chunk.len().saturating_sub(LIMIT)..];
            let mut tail = observed.lock();
            let discard = (tail.len() + chunk.len()).saturating_sub(LIMIT);
            tail.drain(..discard);
            tail.extend_from_slice(chunk);
        }
        Ok(())
    })?;
    output.stderr = std::mem::take(&mut *tail.lock());
    Ok(output)
}

fn runner_soldr(executable: &Path, cache_root: &Path) -> Command {
    let mut command = Command::new(executable);
    outbox::remove_service_credentials(&mut command);
    attestation_v2::scrub_signing_env(&mut command);
    command
        .env(soldr_core::self_relocate::SELF_SPAWN_EDGE_ENV_VAR, "1")
        .env("SOLDR_CACHE_DIR", cache_root)
        .env(super::auto::WORKER_BUILD_ENV, "1");
    command
}

fn compile_args(action: Action, original: &[String], output: &Path) -> io::Result<Vec<String>> {
    let mut args = original.to_vec();
    if action == Action::Lint {
        if args.is_empty() {
            args.push("rust".into());
        }
        if args.iter().any(|arg| arg == "--attest") {
            return Err(io::Error::other(
                "remote lint uses the remote session attestation; lint --attest requires a Git checkout",
            ));
        }
        if matches!(args[0].as_str(), "rust" | "all") && !args.iter().any(|arg| arg == "--check") {
            args.push("--check".into());
        }
        return Ok(args);
    }
    let mut cargo_separator = action == Action::Dylint;
    let mut index = 0;
    while index < args.len() {
        let argument = &args[index];
        if argument == "--" {
            if !cargo_separator {
                break;
            }
            cargo_separator = false;
        } else if argument == "--target-dir" {
            index += 1;
            let value = args
                .get_mut(index)
                .ok_or_else(|| io::Error::other("--target-dir requires a relative path"))?;
            *value = output_path(output, value)?;
        } else if let Some(value) = argument.strip_prefix("--target-dir=") {
            args[index] = format!("--target-dir={}", output_path(output, value)?);
        }
        index += 1;
    }
    Ok(args)
}

fn output_path(output: &Path, value: &str) -> io::Result<String> {
    output
        .join(relative_path(value)?)
        .into_os_string()
        .into_string()
        .map_err(|_| io::Error::other("remote output path must be UTF-8"))
}

pub(super) fn parent(path: &Path) -> io::Result<&Path> {
    path.parent()
        .ok_or_else(|| io::Error::other("missing parent directory"))
}

fn create_link(path: &Path, data: &[u8]) -> io::Result<()> {
    let target = std::str::from_utf8(data).map_err(io::Error::other)?;
    let target = relative_path(target)?;
    let directory = Dir::open_ambient_dir(parent(path)?, ambient_authority())?;
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::other("missing remote symlink file name"))?;
    DirExt::symlink(&directory, target, name)
}

pub(super) fn write_file(path: &Path, data: &[u8], executable: bool) -> io::Result<()> {
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    file.write_all(data)?;
    if executable {
        permissions::make_executable(path)?;
    }
    Ok(())
}

fn fetch(output: &Path, request: Fetch) -> io::Result<Vec<u8>> {
    let mut builder = GlobSetBuilder::new();
    for pattern in request.globs {
        builder.add(
            GlobBuilder::new(&pattern)
                .literal_separator(true)
                .build()
                .map_err(io::Error::other)?,
        );
    }
    let patterns = builder.build().map_err(io::Error::other)?;
    let mut files = Vec::new();
    let mut size = 0_u64;
    for entry in jwalk::WalkDir::new(output).skip_hidden(false) {
        let entry = entry.map_err(io::Error::other)?;
        if !entry.file_type().is_file() {
            continue;
        }
        let absolute = entry.path();
        let path = absolute.strip_prefix(output).map_err(io::Error::other)?;
        if !patterns.is_match(path) {
            continue;
        }
        let metadata = fs::symlink_metadata(&absolute)?;
        size = size.saturating_add(metadata.len());
        if size > wire::MAX_FRAME as u64 {
            return Err(io::Error::other(
                "remote artifacts exceed 256 MiB. Fetch a narrower glob.",
            ));
        }
        let executable = permissions::mode(&absolute).is_some_and(|mode| mode & 0o111 != 0);
        let path = path
            .components()
            .map(|part| {
                part.as_os_str()
                    .to_str()
                    .ok_or_else(|| io::Error::other("non-UTF-8 artifact path"))
            })
            .collect::<io::Result<Vec<_>>>()?
            .join("/");
        files.push(Artifact {
            path,
            data: fs::read(absolute)?,
            executable,
        });
    }
    wire::encode(&Artifacts { files })
}

#[cfg(test)]
mod start_tests;
