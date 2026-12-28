//! Typed container engine operations (Docker / Podman) behind a sealed
//! invocation manifest (soldr#5520, #5524).
//!
//! Separates `version`, `inspect`, `run`, `copy`, and `remove` operations with
//! validated opaque IDs, container paths, typed bind/named-volume mounts,
//! environment policies (including secret redaction), and resource limits.
//! Only the private [`ContainerManifest`] spells engine names and flags.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use super::shell::posix_shell_quote;
use super::{
    execute_async, CommandError, CommandOutput, CommandRunner, EnvVarName, EnvVarValue,
    InvocationPlan, PlatformManifest, PrivilegeClass, StreamPolicy, SystemRunner,
};
use crate::platform::wait;

/// Supported container engine binaries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ContainerEngine {
    /// Docker CLI (`docker`).
    #[default]
    Docker,
    /// Podman CLI (`podman`).
    Podman,
}

impl ContainerEngine {
    fn program_name(self) -> &'static str {
        match self {
            Self::Docker => "docker",
            Self::Podman => "podman",
        }
    }
}

/// Validated container identifier or name (non-empty, no leading `-`, no
/// whitespace or NUL).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ContainerId(String);

impl ContainerId {
    /// Validate a container ID or name.
    pub fn parse(raw: &str) -> Result<Self, CommandError> {
        if raw.is_empty()
            || raw.starts_with('-')
            || raw.contains('\0')
            || raw.chars().any(char::is_whitespace)
        {
            return Err(CommandError::InvalidInput {
                context: "container id",
                detail: format!("invalid container identifier `{raw}`"),
            });
        }
        Ok(Self(raw.to_owned()))
    }

    /// Borrow the validated identifier.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Validated container image reference (e.g. `python:3.12-slim-bookworm`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ImageRef(String);

impl ImageRef {
    /// Validate a container image reference.
    pub fn parse(raw: &str) -> Result<Self, CommandError> {
        if raw.is_empty()
            || raw.starts_with('-')
            || raw.contains('\0')
            || raw.chars().any(char::is_whitespace)
        {
            return Err(CommandError::InvalidInput {
                context: "container image reference",
                detail: format!("invalid image reference `{raw}`"),
            });
        }
        Ok(Self(raw.to_owned()))
    }

    /// Borrow the validated image reference.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Validated named container volume identifier.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct VolumeName(String);

impl VolumeName {
    /// Validate a named container volume.
    pub fn parse(raw: &str) -> Result<Self, CommandError> {
        let valid = !raw.is_empty()
            && !raw.starts_with('-')
            && raw
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'));
        if !valid {
            return Err(CommandError::InvalidInput {
                context: "container volume name",
                detail: format!("invalid volume name `{raw}`"),
            });
        }
        Ok(Self(raw.to_owned()))
    }

    /// Borrow the validated volume name.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Validated absolute POSIX path inside a container (starts with `/`, no NUL).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ContainerPath(String);

impl ContainerPath {
    /// Validate an absolute container path.
    pub fn parse(raw: &str) -> Result<Self, CommandError> {
        if !raw.starts_with('/') || raw.contains('\0') || raw.contains(':') {
            return Err(CommandError::InvalidInput {
                context: "container path",
                detail: format!("container path `{raw}` must start with `/` and omit `:`/NUL"),
            });
        }
        Ok(Self(raw.to_owned()))
    }

    /// Borrow the validated container path.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Validated host filesystem path for container bind mounts (`-v`).
///
/// Rejects empty paths, NUL bytes, and `:` outside a valid Windows drive
/// prefix (`C:\...`, `C:/...`, `\\?\C:\...`) so `-v host:container[:opts]`
/// cannot smuggle extra mount options.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct HostMountPath(PathBuf);

impl HostMountPath {
    /// Validate a host bind-mount path.
    pub fn parse(path: impl Into<PathBuf>) -> Result<Self, CommandError> {
        let path = path.into();
        validate_container_host_path(&path, false, "container bind-mount host path")?;
        Ok(Self(path))
    }

    /// Borrow the validated host path.
    #[must_use]
    pub fn as_path(&self) -> &Path {
        &self.0
    }
}

/// Validated host filesystem path for `docker/podman cp`.
///
/// Rejects empty paths, NUL bytes, leading `-` (because `docker/podman cp`
/// lacks `--` protection across all engines), and `:` outside a valid Windows
/// drive prefix (because Docker interprets `<name>:<path>` as a container
/// endpoint).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct HostCopyPath(PathBuf);

impl HostCopyPath {
    /// Validate a host copy path.
    pub fn parse(path: impl Into<PathBuf>) -> Result<Self, CommandError> {
        let path = path.into();
        validate_container_host_path(&path, true, "container copy host path")?;
        Ok(Self(path))
    }

    /// Borrow the validated host path.
    #[must_use]
    pub fn as_path(&self) -> &Path {
        &self.0
    }
}

fn has_windows_drive_prefix(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
}

fn is_windows_style_path(raw: &str) -> bool {
    raw.starts_with(r"\\") || has_windows_drive_prefix(raw)
}

fn validate_container_host_path(
    path: &Path,
    reject_leading_dash: bool,
    context: &'static str,
) -> Result<(), CommandError> {
    let bytes = path.as_os_str().as_encoded_bytes();
    if bytes.is_empty() {
        return Err(CommandError::InvalidInput {
            context,
            detail: "host path must not be empty".to_owned(),
        });
    }
    if bytes.contains(&0) {
        return Err(CommandError::InvalidInput {
            context,
            detail: "host path must not contain NUL bytes".to_owned(),
        });
    }
    if reject_leading_dash && bytes.starts_with(b"-") {
        return Err(CommandError::InvalidInput {
            context,
            detail: "host path must not start with `-`".to_owned(),
        });
    }
    let colon_tail = match path.to_str() {
        Some(s) => strip_windows_drive_for_colon_check(s).as_bytes(),
        None => bytes,
    };
    if colon_tail.contains(&b':') {
        return Err(CommandError::InvalidInput {
            context,
            detail: "host path must not contain `:` (ambiguous container mount/copy separator)"
                .to_owned(),
        });
    }
    Ok(())
}

fn strip_windows_drive_for_colon_check(raw: &str) -> &str {
    let without_verbatim = raw.strip_prefix(r"\\?\").unwrap_or(raw);
    if has_windows_drive_prefix(without_verbatim) {
        &without_verbatim[2..]
    } else {
        without_verbatim
    }
}

/// Access mode for a container bind or volume mount.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum MountMode {
    /// Mount writable (`rw`).
    #[default]
    ReadWrite,
    /// Mount read-only (`ro`).
    ReadOnly,
}

/// One typed filesystem mount attached to a container run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MountSpec {
    /// Host path bind-mounted into `container_path`.
    Bind {
        /// Validated host directory or file path (spaces are preserved verbatim).
        host_path: HostMountPath,
        /// Destination path inside the container.
        container_path: ContainerPath,
        /// Read-write or read-only mode.
        mode: MountMode,
    },
    /// Named engine volume mounted into `container_path`.
    NamedVolume {
        /// Named engine volume.
        volume: VolumeName,
        /// Destination path inside the container.
        container_path: ContainerPath,
        /// Read-write or read-only mode.
        mode: MountMode,
    },
}

/// Optional container resource limits enforced at `run` time.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ResourceLimits {
    /// Memory ceiling in bytes (`--memory`).
    pub memory_bytes: Option<u64>,
    /// CPU count limit (`--cpus`).
    pub cpus: Option<u32>,
    /// Maximum PIDs inside the container (`--pids-limit`).
    pub pids_limit: Option<u32>,
}

/// Explicit container entrypoint command — separates direct argv execution
/// from an explicit POSIX login shell command string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContainerCommand {
    /// Direct exec of `program` with OS-native `args` (no shell).
    Exec {
        /// Executable inside the container.
        program: OsString,
        /// Arguments passed directly to `program`.
        args: Vec<OsString>,
    },
    /// Explicit `bash -lc <script>` invocation inside the container.
    BashLoginScript {
        /// Base command script.
        script: String,
        /// Extra passthrough tokens safely POSIX-quoted and appended.
        passthrough_args: Vec<String>,
    },
}

/// Immutable specification for a `container run` invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerRunSpec {
    /// Container image to run.
    pub image: ImageRef,
    /// Optional container working directory (`-w`).
    pub workdir: Option<ContainerPath>,
    /// Typed bind and volume mounts (`-v`).
    pub mounts: Vec<MountSpec>,
    /// Explicit container environment variables (`-e KEY=VALUE`).
    pub env: Vec<(EnvVarName, EnvVarValue)>,
    /// Optional resource limits.
    pub resources: ResourceLimits,
    /// Remove container automatically on exit (`--rm`).
    pub remove_on_exit: bool,
    /// Command executed inside the container.
    pub command: ContainerCommand,
    /// Stream policy (`Capture` or `Inherit`).
    pub stream_policy: StreamPolicy,
    /// Execution deadline.
    pub deadline: Duration,
}

/// Direction and endpoints for a `container cp` transfer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContainerCopySpec {
    /// Copy `host_path` into `<container>:<container_path>`.
    FromHost {
        /// Validated source path on the host.
        host_path: HostCopyPath,
        /// Target container identifier.
        container: ContainerId,
        /// Destination path inside the container.
        container_path: ContainerPath,
    },
    /// Copy `<container>:<container_path>` onto `host_path`.
    ToHost {
        /// Source container identifier.
        container: ContainerId,
        /// Source path inside the container.
        container_path: ContainerPath,
        /// Validated destination path on the host.
        host_path: HostCopyPath,
    },
}

/// Cleanup intensity for `container rm`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ContainerCleanupMode {
    /// Remove a stopped container (`rm <id>`).
    #[default]
    Graceful,
    /// Force-remove a running container (`rm --force <id>`).
    Force,
}

/// Decoded output of `container version`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerVersion {
    /// Reported client/server version string.
    pub version: String,
}

/// Decoded output of `container inspect`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerInspectInfo {
    /// Resolved container ID.
    pub id: ContainerId,
    /// Whether the container is currently running.
    pub running: bool,
    /// Last recorded exit code when not running.
    pub exit_code: Option<i32>,
}

/// Immutable configuration for [`ContainerClient`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContainerOptions {
    /// Container engine binary (`Docker` or `Podman`).
    pub engine: ContainerEngine,
    /// Deadline for short control-plane probes (`version`, `inspect`, `rm`).
    pub probe_deadline: Duration,
}

impl Default for ContainerOptions {
    fn default() -> Self {
        Self {
            engine: ContainerEngine::Docker,
            probe_deadline: wait::PROBE,
        }
    }
}

enum ContainerRequest<'a> {
    Version,
    Inspect(&'a ContainerId),
    Run(&'a ContainerRunSpec),
    Copy(&'a ContainerCopySpec),
    Remove {
        id: &'a ContainerId,
        mode: ContainerCleanupMode,
    },
}

struct ContainerManifest {
    options: ContainerOptions,
}

impl PlatformManifest for ContainerManifest {
    type Request<'a> = ContainerRequest<'a>;

    fn render(&self, request: Self::Request<'_>) -> InvocationPlan {
        let program = self.options.engine.program_name();
        match request {
            ContainerRequest::Version => InvocationPlan::new(
                program,
                vec![
                    OsString::from("version"),
                    OsString::from("--format"),
                    OsString::from("{{.Client.Version}}"),
                ],
                self.options.probe_deadline,
                StreamPolicy::Capture,
                PrivilegeClass::ReadOnlyProbe,
                "container engine version probe",
            ),
            ContainerRequest::Inspect(id) => InvocationPlan::new(
                program,
                vec![
                    OsString::from("inspect"),
                    OsString::from("--format"),
                    OsString::from("{{json .}}"),
                    OsString::from(id.as_str()),
                ],
                self.options.probe_deadline,
                StreamPolicy::Capture,
                PrivilegeClass::ReadOnlyProbe,
                "container inspect",
            ),
            ContainerRequest::Run(spec) => render_container_run(program, spec),
            ContainerRequest::Copy(spec) => {
                render_container_copy(program, spec, self.options.probe_deadline)
            }
            ContainerRequest::Remove { id, mode } => {
                let mut args = vec![OsString::from("rm")];
                match mode {
                    ContainerCleanupMode::Graceful => {}
                    ContainerCleanupMode::Force => args.push(OsString::from("--force")),
                }
                args.push(OsString::from(id.as_str()));
                InvocationPlan::new(
                    program,
                    args,
                    self.options.probe_deadline,
                    StreamPolicy::Capture,
                    PrivilegeClass::LocalMutation,
                    "container cleanup remove",
                )
            }
        }
    }
}

fn render_container_run(program: &'static str, spec: &ContainerRunSpec) -> InvocationPlan {
    let mut args = vec![OsString::from("run")];
    let mut redacted_indices = Vec::new();
    if spec.remove_on_exit {
        args.push(OsString::from("--rm"));
    }
    if let Some(memory) = spec.resources.memory_bytes {
        args.push(OsString::from("--memory"));
        args.push(OsString::from(memory.to_string()));
    }
    if let Some(cpus) = spec.resources.cpus {
        args.push(OsString::from("--cpus"));
        args.push(OsString::from(cpus.to_string()));
    }
    if let Some(pids) = spec.resources.pids_limit {
        args.push(OsString::from("--pids-limit"));
        args.push(OsString::from(pids.to_string()));
    }
    for mount in &spec.mounts {
        args.push(OsString::from("-v"));
        args.push(render_mount_arg(mount));
    }
    if let Some(workdir) = &spec.workdir {
        args.push(OsString::from("-w"));
        args.push(OsString::from(workdir.as_str()));
    }
    for (key, value) in &spec.env {
        args.push(OsString::from("-e"));
        let mut binding = OsString::from(key.as_str());
        binding.push("=");
        binding.push(value.as_os_str());
        if matches!(value, EnvVarValue::Secret(_)) {
            redacted_indices.push(args.len());
        }
        args.push(binding);
    }
    args.push(OsString::from(spec.image.as_str()));
    match &spec.command {
        ContainerCommand::Exec {
            program: inner_prog,
            args: inner_args,
        } => {
            args.push(inner_prog.clone());
            args.extend(inner_args.iter().cloned());
        }
        ContainerCommand::BashLoginScript {
            script,
            passthrough_args,
        } => {
            let mut full = script.clone();
            for token in passthrough_args {
                full.push(' ');
                full.push_str(&posix_shell_quote(token));
            }
            args.push(OsString::from("bash"));
            args.push(OsString::from("-lc"));
            args.push(OsString::from(full));
        }
    }
    InvocationPlan::new(
        program,
        args,
        spec.deadline,
        spec.stream_policy,
        PrivilegeClass::LocalMutation,
        "container run",
    )
    .with_redacted_arg_indices(redacted_indices)
}

fn render_mount_arg(mount: &MountSpec) -> OsString {
    let mut spec = OsString::new();
    match mount {
        MountSpec::Bind {
            host_path,
            container_path,
            mode,
        } => {
            spec.push(normalize_host_mount_path(host_path.as_path()));
            spec.push(":");
            spec.push(container_path.as_str());
            if *mode == MountMode::ReadOnly {
                spec.push(":ro");
            }
        }
        MountSpec::NamedVolume {
            volume,
            container_path,
            mode,
        } => {
            spec.push(volume.as_str());
            spec.push(":");
            spec.push(container_path.as_str());
            if *mode == MountMode::ReadOnly {
                spec.push(":ro");
            }
        }
    }
    spec
}

fn normalize_host_mount_path(path: &Path) -> OsString {
    match path.to_str() {
        Some(utf8) if is_windows_style_path(utf8) => OsString::from(utf8.replace('\\', "/")),
        _ => path.as_os_str().to_owned(),
    }
}

fn render_container_copy(
    program: &'static str,
    spec: &ContainerCopySpec,
    deadline: Duration,
) -> InvocationPlan {
    let args = match spec {
        ContainerCopySpec::FromHost {
            host_path,
            container,
            container_path,
        } => vec![
            OsString::from("cp"),
            host_path.as_path().as_os_str().to_owned(),
            OsString::from(format!(
                "{}:{}",
                container.as_str(),
                container_path.as_str()
            )),
        ],
        ContainerCopySpec::ToHost {
            container,
            container_path,
            host_path,
        } => vec![
            OsString::from("cp"),
            OsString::from(format!(
                "{}:{}",
                container.as_str(),
                container_path.as_str()
            )),
            host_path.as_path().as_os_str().to_owned(),
        ],
    };
    InvocationPlan::new(
        program,
        args,
        deadline,
        StreamPolicy::Capture,
        PrivilegeClass::LocalMutation,
        "container copy",
    )
}

/// Async client for typed container lifecycle operations.
#[derive(Debug, Clone)]
pub struct ContainerClient<R: CommandRunner = SystemRunner> {
    options: ContainerOptions,
    runner: Arc<R>,
}

impl Default for ContainerClient<SystemRunner> {
    fn default() -> Self {
        Self::new(ContainerOptions::default())
    }
}

impl ContainerClient<SystemRunner> {
    /// Construct a container client backed by the real OS [`SystemRunner`].
    #[must_use]
    pub fn new(options: ContainerOptions) -> Self {
        Self::with_runner(options, Arc::new(SystemRunner::new()))
    }
}

impl<R: CommandRunner + 'static> ContainerClient<R> {
    /// Construct a container client backed by an injected [`CommandRunner`].
    #[must_use]
    pub fn with_runner(options: ContainerOptions, runner: Arc<R>) -> Self {
        Self { options, runner }
    }

    fn manifest(&self) -> ContainerManifest {
        ContainerManifest {
            options: self.options,
        }
    }

    /// Render the pure invocation plan for `version`.
    #[must_use]
    pub fn plan_version(&self) -> InvocationPlan {
        self.manifest().render(ContainerRequest::Version)
    }

    /// Render the pure invocation plan for `inspect`.
    #[must_use]
    pub fn plan_inspect(&self, id: &ContainerId) -> InvocationPlan {
        self.manifest().render(ContainerRequest::Inspect(id))
    }

    /// Render the pure invocation plan for `run`.
    #[must_use]
    pub fn plan_run(&self, spec: &ContainerRunSpec) -> InvocationPlan {
        self.manifest().render(ContainerRequest::Run(spec))
    }

    /// Render the pure invocation plan for `cp`.
    #[must_use]
    pub fn plan_copy(&self, spec: &ContainerCopySpec) -> InvocationPlan {
        self.manifest().render(ContainerRequest::Copy(spec))
    }

    /// Render the pure invocation plan for `rm`.
    #[must_use]
    pub fn plan_remove(&self, id: &ContainerId, mode: ContainerCleanupMode) -> InvocationPlan {
        self.manifest()
            .render(ContainerRequest::Remove { id, mode })
    }

    /// Probe container engine availability and version (`ReadOnlyProbe`).
    pub async fn version(&self) -> Result<ContainerVersion, CommandError> {
        let plan = self.plan_version();
        let out = execute_async(Arc::clone(&self.runner), plan.clone()).await?;
        if !out.success() {
            return Err(CommandError::UnexpectedExit {
                context: plan.context(),
                exit_code: out.exit_code,
                stderr_excerpt: out.redacted_stderr_excerpt(&plan),
            });
        }
        let version = out.stdout_utf8(plan.context())?.trim();
        if version.is_empty() {
            return Err(CommandError::MalformedOutput {
                context: plan.context(),
                detail: "container engine returned an empty version string".to_owned(),
            });
        }
        Ok(ContainerVersion {
            version: version.to_owned(),
        })
    }

    /// Inspect a container by ID (`ReadOnlyProbe`).
    /// Returns `Ok(None)` when the engine reports the container does not exist.
    pub async fn inspect(
        &self,
        id: &ContainerId,
    ) -> Result<Option<ContainerInspectInfo>, CommandError> {
        let plan = self.plan_inspect(id);
        let out = execute_async(Arc::clone(&self.runner), plan.clone()).await?;
        if !out.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).to_ascii_lowercase();
            if stderr.contains("no such") || stderr.contains("not found") {
                return Ok(None);
            }
            return Err(CommandError::UnexpectedExit {
                context: plan.context(),
                exit_code: out.exit_code,
                stderr_excerpt: out.redacted_stderr_excerpt(&plan),
            });
        }
        let text = out.stdout_utf8(plan.context())?;
        parse_container_inspect_json(text).map(Some)
    }

    /// Run a container workload (`LocalMutation`).
    pub async fn run(&self, spec: &ContainerRunSpec) -> Result<CommandOutput, CommandError> {
        let plan = self.plan_run(spec);
        execute_async(Arc::clone(&self.runner), plan).await
    }

    /// Copy files to or from a container (`LocalMutation`).
    pub async fn copy(&self, spec: &ContainerCopySpec) -> Result<(), CommandError> {
        let plan = self.plan_copy(spec);
        let out = execute_async(Arc::clone(&self.runner), plan.clone()).await?;
        if !out.success() {
            return Err(CommandError::UnexpectedExit {
                context: plan.context(),
                exit_code: out.exit_code,
                stderr_excerpt: out.redacted_stderr_excerpt(&plan),
            });
        }
        Ok(())
    }

    /// Remove a container (`LocalMutation`).
    pub async fn remove(
        &self,
        id: &ContainerId,
        mode: ContainerCleanupMode,
    ) -> Result<(), CommandError> {
        let plan = self.plan_remove(id, mode);
        let out = execute_async(Arc::clone(&self.runner), plan.clone()).await?;
        if !out.success() {
            return Err(CommandError::UnexpectedExit {
                context: plan.context(),
                exit_code: out.exit_code,
                stderr_excerpt: out.redacted_stderr_excerpt(&plan),
            });
        }
        Ok(())
    }
}

/// Decode `docker/podman inspect --format {{json .}}` output into typed fields.
pub fn parse_container_inspect_json(raw: &str) -> Result<ContainerInspectInfo, CommandError> {
    #[derive(serde::Deserialize)]
    struct InspectState {
        #[serde(rename = "Running")]
        running: bool,
        #[serde(rename = "ExitCode")]
        exit_code: Option<i32>,
    }
    #[derive(serde::Deserialize)]
    struct InspectPayload {
        #[serde(rename = "Id")]
        id: String,
        #[serde(rename = "State")]
        state: InspectState,
    }
    let parsed: InspectPayload =
        serde_json::from_str(raw.trim()).map_err(|err| CommandError::MalformedOutput {
            context: "container inspect",
            detail: format!("invalid inspect JSON: {err}"),
        })?;
    let id = ContainerId::parse(&parsed.id)?;
    Ok(ContainerInspectInfo {
        id,
        running: parsed.state.running,
        exit_code: if parsed.state.running {
            None
        } else {
            parsed.state.exit_code
        },
    })
}
