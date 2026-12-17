//! Dispatch supported ordinary builds to the signed-in Forge CI worker.

use crate::core::CommandEnvExt as _;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use kernal_api::fs::{ContextPathKind, ScopedDirectory, ScopedOpenOptions};

use super::wire::{Action, Blob, Capabilities, Start};
use super::{artifacts, control, snapshot, Client};

pub(crate) mod remote_only;
mod test_local;
mod test_runtime;
pub(crate) mod unavailable;

pub(crate) const WORKER_BUILD_ENV: &str = "SOLDR_FORGE_WORKER_BUILD";

/// Opt-in switch for automatic Forge CI delegation (soldr#4311). Pairing a
/// host no longer routes its builds away: delegation happens only when this
/// is set to an "on" value, so a missing or broken worker can never make an
/// ordinary local build fail or wait.
pub(crate) const DELEGATE_ENV: &str = "SOLDR_REMOTE_BUILD";

pub(crate) fn delegation_enabled() -> bool {
    delegation_enabled_from(crate::core::EnvKey::SoldrRemoteBuild.var().ok().as_deref())
}

fn delegation_enabled_from(value: Option<&str>) -> bool {
    value.is_some_and(crate::core::flag_value)
}

/// Turn any remote failure into a local build (soldr#4311): print one
/// warning, remember the worker is unusable, and let the caller run locally.
fn local_fallback(result: io::Result<Option<i32>>) -> io::Result<Option<i32>> {
    match result {
        Err(error) => {
            eprintln!(
                "soldr: warning: Forge CI remote build failed ({error}); building locally instead."
            );
            unavailable::mark();
            Ok(None)
        }
        ok => ok,
    }
}

/// Cargo invokes this callback solely to return the local test result.
pub(crate) fn runtime_edge(args: &[String]) -> Option<&'static str> {
    (crate::core::flag(WORKER_BUILD_ENV)
        && args.get(1).is_some_and(|arg| arg == "remote")
        && args.get(2).is_some_and(|arg| arg == "test-runtime"))
    .then_some("forge-test-runtime")
}

const PROBE_DEADLINE: Duration = Duration::from_secs(3);
const WORKER_PROBE_ATTEMPTS: usize = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BuildMode {
    Blessed,
    Cargo,
    CargoCheck,
    CargoClippy,
    CargoTestCompile,
    CargoTestWorker,
    CargoTestLocal,
    CargoTestRuntime,
    Lint,
}

impl BuildMode {
    fn for_cargo(verb: &str, args: &[String]) -> Option<Self> {
        let no_run = args
            .iter()
            .take_while(|arg| *arg != "--")
            .any(|arg| arg == "--no-run");
        match verb {
            "build" => Some(Self::Cargo),
            "check" => Some(Self::CargoCheck),
            "clippy" => Some(Self::CargoClippy),
            "test" if no_run => Some(Self::CargoTestCompile),
            _ => None,
        }
    }

    fn action(self) -> Action {
        match self {
            Self::Blessed => Action::Build,
            Self::Cargo => Action::CargoBuild,
            Self::CargoCheck => Action::CargoCheck,
            Self::CargoClippy => Action::CargoClippy,
            Self::CargoTestCompile | Self::CargoTestLocal => Action::CargoTestCompile,
            Self::CargoTestWorker => Action::Test,
            Self::CargoTestRuntime => Action::CargoTestRuntime,
            Self::Lint => Action::Lint,
        }
    }
}

pub(crate) async fn try_cargo(
    verb: &str,
    args: &[String],
    cache_enabled: bool,
) -> io::Result<Option<i32>> {
    local_fallback(try_cargo_remote(verb, args, cache_enabled).await)
}

async fn try_cargo_remote(
    verb: &str,
    args: &[String],
    cache_enabled: bool,
) -> io::Result<Option<i32>> {
    if verb == "run"
        && !crate::cargo_front_door::porcelain::enabled()
        && args
            .iter()
            .take_while(|arg| arg.as_str() != "--")
            .any(|arg| arg == "--target" || arg.starts_with("--target="))
    {
        // Local target preparation adds Cargo config and compiler environment.
        // Offer the original arguments to Forge before configuring this host.
        let mut invocation = vec!["run".to_owned()];
        invocation.extend_from_slice(args);
        let plan = crate::trampoline::plan_run(&invocation);
        return try_run(&plan, cache_enabled).await;
    }
    let Some(mode) = BuildMode::for_cargo(verb, args) else {
        return if verb == "test" {
            let args = normalize_workspace_alias(args, BuildMode::CargoTestLocal);
            test_local::try_test(&args, cache_enabled).await
        } else {
            Ok(None)
        };
    };
    try_build(args, cache_enabled, mode).await
}

pub(crate) async fn try_run(
    plan: &crate::trampoline::FellThroughPlan,
    cache_enabled: bool,
) -> io::Result<Option<i32>> {
    local_fallback(try_run_remote(plan, cache_enabled).await)
}

async fn try_run_remote(
    plan: &crate::trampoline::FellThroughPlan,
    cache_enabled: bool,
) -> io::Result<Option<i32>> {
    let started = std::time::Instant::now();
    let (Some(parsed), Some(binary)) = (&plan.parsed, &plan.binary_path) else {
        return Ok(None);
    };
    if parsed.toolchain.is_some()
        || crate::core::flag("CARGO_NET_OFFLINE")
        || crate::core::snapshot_vars_os().any(|(name, _)| {
            let name = name.to_string_lossy();
            name.starts_with("CARGO_TARGET_") && name.ends_with("_RUNNER")
        })
    {
        return Ok(None);
    }

    let Some((_, arguments)) = plan.cleaned_args.split_first() else {
        return Ok(None);
    };
    let build_end = arguments
        .iter()
        .position(|arg| arg == "--")
        .unwrap_or(arguments.len());
    let mut build_args = arguments[..build_end].to_vec();
    if let Some(target) = parsed.target.as_deref() {
        let Ok(host) = crate::core::TargetTriple::host() else {
            return Ok(None);
        };
        if target != host.triple()
            || build_args
                .iter()
                .filter(|arg| arg.as_str() == "--target" || arg.starts_with("--target="))
                .count()
                != 1
        {
            return Ok(None);
        }
    }
    if parsed.bin.is_none() {
        let Some(name) = crate::trampoline::resolve_bin_name(parsed).ok().flatten() else {
            return Ok(None);
        };
        build_args.extend(["--bin".into(), name]);
    }
    let Some((client, root, work_dir)) =
        find_worker(&build_args, cache_enabled, BuildMode::Cargo).await?
    else {
        return Ok(None);
    };
    let cwd = std::env::current_dir()?;
    if !uses_direct_run(&cwd, &root) {
        return Ok(None);
    }
    let Some(relative) = binary
        .strip_prefix(&root)
        .ok()
        .and_then(artifact_executable_path)
    else {
        return Ok(None);
    };
    let Some(session) =
        start_worktree(&client, &root, work_dir, &build_args, BuildMode::Cargo).await?
    else {
        return Ok(None);
    };
    eprintln!("Forge CI build session {}", session.id);
    let code = receive_build(&client, &root, &session.id).await?;
    let attestation_ms = started.elapsed().as_millis() as u64;
    if code != 0 {
        finish_client_timing(&root, &session.id, started, attestation_ms, false);
        return Ok(Some(code));
    }

    let staging = kernal_api::fs::TemporaryDirectory::new_in(&root)?;
    let output = staging.path().join("artifacts");
    let executable = output.join(&relative);
    artifacts::download(&client, &session.id, &output, vec![relative]).await?;
    finish_client_timing(&root, &session.id, started, attestation_ms, true);
    // Keep the downloaded executable alive until the user's program exits.
    crate::exit_guard::mark_spoke();
    let status = kernal_api::rt::tokio::process::Command::new(&executable)
        .args(&parsed.trailing)
        .status()
        .await;
    Ok(Some(match status {
        Ok(status) => status.code().unwrap_or(1),
        Err(error) => {
            eprintln!("soldr: could not run {}: {error}", executable.display());
            1
        }
    }))
}

fn artifact_executable_path(path: &Path) -> Option<String> {
    let components: Option<Vec<_>> = path
        .components()
        .map(|component| {
            let std::path::Component::Normal(name) = component else {
                return None;
            };
            name.to_str().filter(|name| {
                name.bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
            })
        })
        .collect();
    let components = components?;
    (components.first() == Some(&"target")).then(|| components.join("/"))
}

fn uses_direct_run(cwd: &Path, root: &Path) -> bool {
    cwd.ancestors()
        .take_while(|directory| directory.starts_with(root))
        .all(|directory| {
            ["config.toml", "config"].iter().all(|filename| {
                match std::fs::read_to_string(directory.join(".cargo").join(filename)) {
                    Ok(text) => text.parse::<toml::Table>().is_ok_and(|config| {
                        !config.contains_key("target")
                            && !config
                                .get("build")
                                .is_some_and(|build| build.get("target").is_some())
                    }),
                    Err(error) => error.kind() == io::ErrorKind::NotFound,
                }
            })
        })
}

async fn receive_build(client: &Client, root: &Path, session: &str) -> io::Result<i32> {
    let session = super::server::key(session, 32)?;
    let code = match control::receive(client, session).await {
        Err(error) if control::terminal_blocked(&error) => return Ok(1),
        result => result?,
    };

    download_attestation(client, root, session).await?;
    Ok(code)
}

async fn download_attestation(client: &Client, root: &Path, session: &str) -> io::Result<()> {
    let session = super::server::key(session, 32)?;
    crate::exit_guard::mark_spoke();
    let staging = kernal_api::fs::TemporaryDirectory::new_in(root)?;
    let output = staging.path().join("artifacts");
    artifacts::download(client, session, &output, vec!["attestation.json".into()]).await?;

    let source = ScopedDirectory::open(&output)?;
    let local = ScopedDirectory::open(root)?;
    let target = local_target(&local, Path::new("target"))?;
    let attestations = local_target(&target, Path::new("forge-ci-attestations"))?;
    let name = format!("{session}.json");
    source.rename("attestation.json", &attestations, &name)?;
    eprintln!(
        "Forge CI build attestation: {}",
        root.join("target/forge-ci-attestations")
            .join(name)
            .display()
    );
    Ok(())
}

pub(crate) async fn try_build(
    args: &[String],
    cache_enabled: bool,
    mode: BuildMode,
) -> io::Result<Option<i32>> {
    local_fallback(try_build_remote(args, cache_enabled, mode).await)
}

async fn try_build_remote(
    args: &[String],
    cache_enabled: bool,
    mode: BuildMode,
) -> io::Result<Option<i32>> {
    let started = std::time::Instant::now();
    let args = normalize_workspace_alias(args, mode);
    let args = args.as_ref();
    let Some((client, root, work_dir)) = find_worker(args, cache_enabled, mode).await? else {
        return Ok(None);
    };
    let Some(session) = start_worktree(&client, &root, work_dir, args, mode).await? else {
        return Ok(None);
    };
    eprintln!("Forge CI build session {}", session.id);
    let code = receive_build(&client, &root, &session.id).await?;
    let attestation_ms = started.elapsed().as_millis() as u64;
    let download = code == 0
        && matches!(
            mode,
            BuildMode::Blessed | BuildMode::Cargo | BuildMode::CargoTestCompile
        );
    if download {
        download_target(&root, &client, &session.id, mode).await?;
    }
    finish_client_timing(&root, &session.id, started, attestation_ms, download);
    Ok(Some(code))
}

fn finish_client_timing(
    root: &Path,
    session: &str,
    started: std::time::Instant,
    attestation_ms: u64,
    downloaded: bool,
) {
    let total_ms = started.elapsed().as_millis() as u64;
    let result = record_client_timing(root, session, attestation_ms, total_ms, downloaded);
    if let Err(error) = result {
        eprintln!("soldr: could not record Forge CI client timing: {error}");
    }
}

fn record_client_timing(
    root: &Path,
    session: &str,
    attestation_ms: u64,
    total_ms: u64,
    downloaded: bool,
) -> io::Result<()> {
    use std::io::Write as _;

    let session = super::server::key(session, 32)?;
    let local = ScopedDirectory::open(root)?;
    let target = local_target(&local, Path::new("target"))?;
    let mut options = ScopedOpenOptions::new();
    options.write(true).create_new(true);
    let receipt =
        crate::attestation_stats::client_receipt(session, attestation_ms, total_ms, downloaded)?;
    local_target(&target, Path::new("forge-ci-client-timings"))?
        .open_with(format!("{session}.json"), &options)?
        .write_all(&receipt)
}

fn normalize_workspace_alias(args: &[String], mode: BuildMode) -> std::borrow::Cow<'_, [String]> {
    if !matches!(
        mode,
        BuildMode::Cargo
            | BuildMode::CargoCheck
            | BuildMode::CargoClippy
            | BuildMode::CargoTestCompile
            | BuildMode::CargoTestLocal
    ) || !args
        .iter()
        .take_while(|arg| arg.as_str() != "--")
        .any(|arg| arg == "--all")
    {
        return std::borrow::Cow::Borrowed(args);
    }
    let mut normalized = args.to_vec();
    for arg in normalized.iter_mut().take_while(|arg| arg.as_str() != "--") {
        if arg == "--all" {
            *arg = "--workspace".into();
        }
    }
    std::borrow::Cow::Owned(normalized)
}

pub(crate) struct LintWorker {
    client: Client,
    root: PathBuf,
}

impl LintWorker {
    pub(crate) async fn connect(args: &[String], cache_enabled: bool) -> io::Result<Option<Self>> {
        match Self::connect_remote(args, cache_enabled).await {
            Err(error) => {
                eprintln!(
                    "soldr: warning: Forge CI worker unavailable ({error}); linting locally."
                );
                unavailable::mark();
                Ok(None)
            }
            ok => ok,
        }
    }

    async fn connect_remote(args: &[String], cache_enabled: bool) -> io::Result<Option<Self>> {
        if crate::core::flag("CARGO_NET_OFFLINE") {
            return Ok(None);
        }
        let flags = match args.split_first() {
            Some((suite, flags)) if suite == "rust" => flags,
            _ => args,
        };
        Ok(find_worker(flags, cache_enabled, BuildMode::Lint)
            .await?
            .map(|(client, root, _)| Self { client, root }))
    }

    pub(crate) async fn run(self, args: &[String]) -> io::Result<Option<i32>> {
        local_fallback(self.run_remote(args).await)
    }

    async fn run_remote(self, args: &[String]) -> io::Result<Option<i32>> {
        let started = std::time::Instant::now();
        let mut remote_args = args.to_vec();
        if remote_args.first().is_none_or(|arg| arg != "rust") {
            remote_args.insert(0, "rust".into());
        }
        if !remote_args.iter().any(|arg| arg == "--check") {
            remote_args.push("--check".into());
        }
        if crate::color_choice::stderr_enabled()
            && !remote_args
                .iter()
                .any(|arg| arg == "--color" || arg.starts_with("--color="))
        {
            remote_args.push("--color=always".into());
        }
        let Some(session) = start_worktree(
            &self.client,
            &self.root,
            None,
            &remote_args,
            BuildMode::Lint,
        )
        .await?
        else {
            return Ok(None);
        };
        eprintln!("Forge CI lint session {}", session.id);
        let path = self.root.join("target/attestation.json");
        let code = match self.client.finish_run(&session.id, &path).await {
            Err(error) if control::terminal_blocked(&error) => return Ok(Some(1)),
            result => result?,
        };
        let attestation_ms = started.elapsed().as_millis() as u64;
        crate::attestation_stats::write_explicit_client_receipt(
            &path,
            &session.id,
            started,
            attestation_ms,
            false,
        );
        crate::exit_guard::mark_spoke();
        eprintln!("Forge CI lint attestation: {}", path.display());
        Ok(Some(code))
    }
}

async fn find_worker(
    args: &[String],
    cache_enabled: bool,
    mode: BuildMode,
) -> io::Result<Option<(Client, PathBuf, Option<String>)>> {
    if !delegation_enabled() || !cache_enabled || !can_delegate(args, mode) {
        return Ok(None);
    }
    let cwd = std::env::current_dir()?;
    let Ok(root) = snapshot::worktree_root(&cwd) else {
        return Ok(None);
    };
    if !root.join("Cargo.toml").is_file()
        || !uses_default_target_dir(&cwd, &root)
        || std::fs::symlink_metadata(root.join("target")).is_ok_and(|entry| !entry.is_dir())
    {
        return Ok(None);
    }
    let work_dir = if cwd == root {
        None
    } else {
        if mode == BuildMode::Lint {
            return Ok(None);
        }
        let Some(directory) = workspace_subdirectory(&root, &cwd).await else {
            return Ok(None);
        };
        Some(directory)
    };
    let Ok(commit) = snapshot::worktree_commit(&root) else {
        return Ok(None);
    };
    let cache = (!crate::core::flag(unavailable::REPROBE_ENV))
        .then(|| crate::core::SoldrPaths::new().ok())
        .flatten()
        .map(|paths| unavailable::path_in(&paths.root));
    let client = cached_worker(
        cache.as_deref(),
        std::time::SystemTime::now(),
        unavailable::TTL,
        || worker(mode, work_dir.is_some(), commit.is_empty()),
    )
    .await;
    Ok(client.map(|client| (client, root, work_dir)))
}

/// Fail-closed worker discovery for `--remote-only` (soldr#4490). Never reads
/// the negative cache and returns explicit errors rather than falling back.
pub(super) async fn find_worker_strict(
    args: &[String],
    mode: BuildMode,
) -> io::Result<(Client, PathBuf)> {
    if !can_delegate(args, mode) {
        return Err(io::Error::other(
            "arguments or environment prevent remote delegation",
        ));
    }
    let cwd = std::env::current_dir()?;
    let root = snapshot::worktree_root(&cwd)?;
    if !root.join("Cargo.toml").is_file() || cwd != root || !uses_default_target_dir(&cwd, &root) {
        return Err(io::Error::other(
            "remote-only lint must run from the workspace root with default target dir",
        ));
    }
    let commit = snapshot::worktree_commit(&root)?;
    let client = worker(mode, false, commit.is_empty())
        .await?
        .ok_or_else(|| io::Error::other("no compatible paired Forge CI worker responded"))?;
    Ok((client, root))
}

/// Consult the shared negative cache before discovery (soldr#4311). A fresh
/// "unavailable" record skips discovery entirely; any probe outcome that
/// yields no usable worker writes one, so the next build starts locally at
/// once. The record path is `None` when the cache is bypassed.
async fn cached_worker<T, F, Fut>(
    cache: Option<&Path>,
    now: std::time::SystemTime,
    ttl: Duration,
    probe: F,
) -> Option<T>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = io::Result<Option<T>>>,
{
    if cache.is_some_and(|path| unavailable::is_fresh(path, now, ttl)) {
        eprintln!("soldr: Forge CI worker recently unavailable; building locally.");
        return None;
    }
    let found = match probe().await {
        Ok(Some(found)) => Some(found),
        Ok(None) => {
            eprintln!("soldr: no compatible paired Forge CI worker responded; building locally.");
            None
        }
        Err(error) => {
            eprintln!("soldr: warning: Forge CI worker unavailable ({error}); building locally.");
            None
        }
    };
    if found.is_none() {
        if let Some(path) = cache {
            let _ = unavailable::record(path, now);
        }
    }
    found
}

async fn start_worktree(
    client: &Client,
    root: &Path,
    work_dir: Option<String>,
    args: &[String],
    mode: BuildMode,
) -> io::Result<Option<super::wire::Session>> {
    let snapshot = match snapshot::capture_worktree(root) {
        Ok(snapshot) => snapshot,
        Err(error) => {
            eprintln!("Forge CI could not capture this worktree ({error}). Running locally.");
            return Ok(None);
        }
    };
    if work_dir.as_ref().is_some_and(|directory| {
        !snapshot
            .files
            .iter()
            .any(|file| Path::new(&file.path).starts_with(directory))
    }) {
        return Ok(None);
    }
    client
        .start_session(
            Start {
                commit: snapshot.commit,
                files: snapshot.files,
                action: mode.action() as i32,
                args: args
                    .iter()
                    .filter(|arg| mode != BuildMode::CargoTestCompile || *arg != "--no-run")
                    .cloned()
                    .collect(),
                working_tree: true,
                work_dir,
                ..Start::default()
            },
            snapshot.blobs,
        )
        .await
        .map(Some)
}

async fn worker(
    mode: BuildMode,
    subdirectory: bool,
    without_commit: bool,
) -> io::Result<Option<Client>> {
    retry_worker(crate::forge_sign_in::discover_worker, |grant| async move {
        let client = Client::forge(grant)?;
        let capabilities: Capabilities = client.post("capabilities", &Blob::default()).await?;
        let host = crate::core::TargetTriple::host().map_err(io::Error::other)?;
        let supported = (!subdirectory || capabilities.worktree_subdirectories)
            && (!without_commit || capabilities.worktree_without_commit)
            && (mode != BuildMode::CargoTestLocal || capabilities.test_executables)
            && supports_build(&capabilities, &host.triple(), mode);
        Ok(supported.then_some(client))
    })
    .await
}

async fn retry_worker<G, T, D, P>(
    mut discover: impl FnMut() -> D,
    mut probe: impl FnMut(G) -> P,
) -> io::Result<Option<T>>
where
    D: Future<Output = io::Result<Option<G>>>,
    P: Future<Output = io::Result<Option<T>>>,
{
    let mut result = Ok(None);
    for _ in 0..WORKER_PROBE_ATTEMPTS {
        // Each fresh grant gives the gateway another chance to route the build.
        let grant = match probe_request(discover()).await {
            Ok(Some(grant)) => grant,
            Ok(None) => return Ok(None),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
                ) =>
            {
                return Err(error);
            }
            Err(error) => {
                result = Err(error);
                continue;
            }
        };
        result = probe_request(probe(grant)).await;
        if matches!(result, Ok(Some(_))) {
            return result;
        }
    }
    result
}

async fn probe_request<T>(request: impl Future<Output = io::Result<T>>) -> io::Result<T> {
    kernal_api::rt::tokio::time::timeout(PROBE_DEADLINE, request)
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "worker probe expired"))?
}

fn supports_build(capabilities: &Capabilities, host: &str, mode: BuildMode) -> bool {
    capabilities.working_tree_builds
        && capabilities.host == host
        && match mode {
            BuildMode::Blessed
            | BuildMode::Cargo
            | BuildMode::CargoTestWorker
            | BuildMode::Lint => true,
            BuildMode::CargoCheck => capabilities.cargo_check,
            BuildMode::CargoClippy
            | BuildMode::CargoTestCompile
            | BuildMode::CargoTestLocal
            | BuildMode::CargoTestRuntime => capabilities
                .compile_actions
                .contains(&(mode.action() as i32)),
        }
}

fn can_delegate(args: &[String], mode: BuildMode) -> bool {
    crate::core::EnvKey::SoldrForgeWorkerBuild
        .get_os()
        .is_none()
        && [
            crate::core::EnvKey::CargoTargetDir,
            crate::core::EnvKey::CargoBuildTargetDir,
            crate::core::EnvKey::CargoBuildTarget,
            crate::core::EnvKey::CargoEncodedRustflags,
            crate::core::EnvKey::CargoBuildRustflags,
            crate::core::EnvKey::Rustflags,
            crate::core::EnvKey::Rustc,
            crate::core::EnvKey::RustcWrapper,
            crate::core::EnvKey::RustcWorkspaceWrapper,
            crate::core::EnvKey::RustupToolchain,
        ]
        .iter()
        .all(|key| key.get_os().is_none())
        && supported_args(args, mode)
}

fn supported_args(args: &[String], mode: BuildMode) -> bool {
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let (flag, value) = arg
            .split_once('=')
            .map_or((arg.as_str(), None), |(f, v)| (f, Some(v)));
        match flag {
            "--release"
            | "--locked"
            | "--workspace"
            | "--all-features"
            | "--no-default-features"
            | "--lib"
            | "--bins"
            | "--examples"
            | "--all-targets"
            | "--tests"
            | "--benches"
                if value.is_none() => {}
            "--" if mode == BuildMode::CargoClippy && value.is_none() => {
                return supported_clippy_lints(args);
            }
            "--no-run" if mode == BuildMode::CargoTestCompile && value.is_none() => {}
            "--check" | "--host-only" | "--cross-dylint"
                if mode == BuildMode::Lint && value.is_none() => {}
            "--color" if mode == BuildMode::Lint => {
                if !matches!(
                    value.or_else(|| args.next().map(String::as_str)),
                    Some("auto" | "always" | "never")
                ) {
                    return false;
                }
            }
            "--target" => {
                if !value
                    .or_else(|| args.next().map(String::as_str))
                    .is_some_and(portable_target)
                {
                    return false;
                }
            }
            "-p" | "--package" | "--features" | "-F" | "--profile" | "--bin" | "--example"
            | "--test" | "--bench" => {
                if !value
                    .or_else(|| args.next().map(String::as_str))
                    .is_some_and(|value| !value.is_empty() && !value.starts_with('-'))
                {
                    return false;
                }
            }
            _ => return false,
        }
    }
    true
}

fn supported_clippy_lints<'a>(mut args: impl Iterator<Item = &'a String>) -> bool {
    while let Some(arg) = args.next() {
        let name = if let Some((flag, name)) = arg.split_once('=') {
            if !matches!(flag, "--allow" | "--warn" | "--deny" | "--forbid") {
                return false;
            }
            name
        } else if matches!(
            arg.as_str(),
            "-A" | "-W" | "-D" | "-F" | "--allow" | "--warn" | "--deny" | "--forbid"
        ) {
            let Some(name) = args.next() else {
                return false;
            };
            name
        } else if let Some(name) = ["-A", "-W", "-D", "-F"]
            .into_iter()
            .find_map(|flag| arg.strip_prefix(flag))
        {
            name
        } else {
            return false;
        };
        if name.is_empty()
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b':' | b'_' | b'-'))
            || name.starts_with('-')
        {
            return false;
        }
    }
    true
}

fn portable_target(target: &str) -> bool {
    target
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        && crate::target_alias::resolve_soldr_target(target).is_ok()
}

async fn workspace_subdirectory(root: &Path, cwd: &Path) -> Option<String> {
    let relative = cwd
        .strip_prefix(root)
        .ok()?
        .to_str()?
        .replace(std::path::MAIN_SEPARATOR, "/");
    snapshot::relative_path(&relative).ok()?;
    let tool = crate::binaries::resolve_toolchain_binary("cargo").ok()?;
    let mut probe = std::process::Command::new(&tool);
    crate::binaries::apply_resolved_toolchain_homes(&mut probe, &tool);
    probe
        .args(["locate-project", "--workspace", "--message-format", "plain"])
        .env_remove_key(crate::core::EnvKey::Makeflags)
        .env_remove_key(crate::core::EnvKey::CargoMakeflags)
        .current_dir(cwd);
    let result = kernal_api::rt::tokio::process::Command::from(probe)
        .output()
        .await
        .ok()?;
    let manifest = std::str::from_utf8(&result.stdout)
        .ok()?
        .trim_end_matches(['\r', '\n']);
    (result.status.success() && Path::new(manifest) == root.join("Cargo.toml")).then_some(relative)
}

fn uses_default_target_dir(cwd: &Path, root: &Path) -> bool {
    let cargo_home = crate::core::resolve_cargo_home();
    let directories = cwd
        .ancestors()
        .map(|ancestor| (ancestor.join(".cargo"), ancestor.starts_with(root)))
        .chain(cargo_home.into_iter().map(|home| (home, false)));
    directories.into_iter().all(|(directory, in_repo)| {
        ["config.toml", "config"].iter().all(|name| {
            let path = directory.join(name);
            let content = match std::fs::read_to_string(path) {
                Ok(content) => content,
                Err(error) => return error.kind() == io::ErrorKind::NotFound,
            };
            let Ok(config) = content.parse::<toml::Table>() else {
                return false;
            };
            config
                .get("build")
                .and_then(|build| build.get("target-dir"))
                .is_none()
                && (in_repo || config.is_empty())
        })
    })
}

async fn download_target(
    root: &Path,
    client: &Client,
    session: &str,
    mode: BuildMode,
) -> io::Result<()> {
    let local = ScopedDirectory::open(root)?;
    let staging = kernal_api::fs::TemporaryDirectory::new_in(root)?;
    let out = staging.path().join("artifacts");
    artifacts::download(client, session, &out, vec!["target/**".into()]).await?;
    let source = ScopedDirectory::open(&out)?;
    let remote = match source.open_dir_nofollow("target") {
        Ok(remote) => remote,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let target = local_target(&local, Path::new("target"))?;
    if mode == BuildMode::CargoTestCompile {
        let tests = local_target(&target, Path::new("forge-ci-tests"))?;
        source.rename("target", &tests, session)?;
        eprintln!(
            "Forge CI test artifacts: {}",
            root.join("target/forge-ci-tests").join(session).display()
        );
        return Ok(());
    }
    publish_build_products(&remote, &target, true)
}

fn local_target(parent: &ScopedDirectory, name: &Path) -> io::Result<ScopedDirectory> {
    match parent.create_dir(name) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    parent.open_dir_nofollow(name)
}

fn publish_build_products(
    source: &ScopedDirectory,
    local: &ScopedDirectory,
    top_level: bool,
) -> io::Result<()> {
    for entry in source.entries()? {
        let entry = entry?;
        let name = entry.file_name();
        if entry.kind()? != ContextPathKind::Directory || name.to_string_lossy().starts_with('.') {
            continue;
        }
        let path = Path::new(&name);
        let source_profile = source.open_dir_nofollow(path)?;
        let local_profile = local_target(local, path)?;
        if top_level && name.to_str().is_some_and(portable_target) {
            publish_build_products(&source_profile, &local_profile, false)?;
        } else {
            publish_locked_profile(&source_profile, &local_profile)?;
        }
    }
    Ok(())
}

fn publish_locked_profile(source: &ScopedDirectory, local: &ScopedDirectory) -> io::Result<()> {
    let mut options = ScopedOpenOptions::new();
    options
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .no_follow();
    let mut locks = Vec::new();
    // Cargo uses separate build and artifact locks on newer toolchains.
    for name in [".cargo-lock", ".cargo-build-lock", ".cargo-artifact-lock"] {
        let lock = local.open_with(name, &options)?;
        lock.try_lock().map_err(|error| {
            io::Error::other(format!(
                "Could not lock local Cargo outputs ({name}): {error}"
            ))
        })?;
        locks.push(lock);
    }
    publish_profile_products(source, local, true)
}

fn publish_profile_products(
    source: &ScopedDirectory,
    local: &ScopedDirectory,
    include_examples: bool,
) -> io::Result<()> {
    for entry in source.entries()? {
        let entry = entry?;
        let name = entry.file_name();
        let path = Path::new(&name);
        let kind = entry.kind()?;
        if kind == ContextPathKind::RegularFile
            && !name.to_string_lossy().starts_with('.')
            && path.extension().is_none_or(|extension| extension != "d")
        {
            source.rename(path, local, path)?;
        } else if include_examples && name == "examples" && kind == ContextPathKind::Directory {
            publish_profile_products(
                &source.open_dir_nofollow(path)?,
                &local_target(local, path)?,
                false,
            )?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
