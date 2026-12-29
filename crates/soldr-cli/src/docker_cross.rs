//! Docker-delegated Linux cross builds (soldr#2319, Approach C, soldr#5658).
//!
//! Building `*-unknown-linux-gnu` from a Windows host cannot use the catalogue
//! `gnu-linux-toolchain` bundle directly: that bundle ships a Linux-ELF
//! `gcc`/`ld`, which a Windows host cannot exec (`os error 193`). Rather than
//! building a Windows-hosted Canadian-cross GCC (Approach A) or a Win-clang +
//! GNU-sysroot hybrid (Approach B), Approach C delegates the whole compile to a
//! Linux Docker container. Inside Linux, soldr's existing blessed linux-gnu
//! path uses the catalogue **gcc-13.3.0-glibc-2.17** toolchain and produces a
//! glibc-2.17 ELF -- byte-for-byte the same story a Linux release lane tells,
//! because it *is* a Linux build.
//!
//! The dispatch decision (`should_delegate_to_docker`) and the `docker run`
//! spec/argv builder (`docker_run_spec` / `docker_command`) are pure and
//! unit-tested on every CI host, so the Windows-only behavior is proven on
//! Linux CI without Docker (CLAUDE.md Agent-Dev rule). All Docker invocations
//! route through [`soldr_platform::platform::ops::container::ContainerClient`].

use std::path::PathBuf;

use crate::core::{SoldrError, TargetTriple};
use crate::platform::ops::container::{
    ContainerClient, ContainerCommand, ContainerEngine, ContainerOptions, ContainerPath,
    ContainerRunSpec, ImageRef, MountMode, MountSpec, ResourceLimits, VolumeName,
};
use crate::platform::ops::{CommandError, CommandRunner, StreamPolicy};

/// Container base image. `python:3.12-slim-bookworm` is Debian 12 (glibc 2.36
/// host libc), but the produced *target* ELF floors at glibc 2.17 because the
/// container's soldr links against the catalogue `gnu-linux-toolchain` sysroot,
/// not the container's own libc. It also ships `pip`, so bootstrapping soldr is
/// one line.
pub(crate) const CONTAINER_IMAGE: &str = "python:3.12-slim-bookworm";

/// Named docker volume backing the container's `~/.cargo` (registry + git deps)
/// so repeat cross builds are warm.
pub(crate) const CARGO_VOLUME: &str = "soldr-cross-cargo";

/// Named docker volume backing the container's `~/.soldr` (catalogue toolchain
/// + daemon cache) so the glibc-2.17 bundle is fetched once and reused.
pub(crate) const SOLDR_VOLUME: &str = "soldr-cross-soldr";

/// The host OS, as an injectable seam so `should_delegate_to_docker` is
/// testable on Linux CI. `Host::current()` resolves to the real host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Host {
    Windows,
    Other,
}

impl Host {
    pub(crate) fn current() -> Self {
        if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
            Host::Windows
        } else {
            Host::Other
        }
    }
}

/// The subset of process env the dispatch decision reads, snapshotted so the
/// decision function stays pure/testable.
#[derive(Debug, Clone, Default)]
pub(crate) struct EnvSnapshot {
    pub(crate) disabled: bool,
}

/// Does this `SOLDR_NO_DOCKER_CROSS` value mean "disabled"?
///
/// Pure so the test exercises *this* function rather than a copy of it
/// (soldr#2740). The previous test re-implemented the expression inline, so
/// it validated a duplicate and could not catch a drift between the two.
///
/// Denylist, not allowlist: anything that is not a recognised falsy spelling
/// disables. The falsy set is the full one -- the earlier version omitted
/// `no` and `off`, so `SOLDR_NO_DOCKER_CROSS=off` disabled Docker delegation,
/// the exact opposite of what someone writing `off` means.
pub(crate) fn disable_value_means_disabled(raw: &str) -> bool {
    crate::core::flag_value(raw)
}

impl EnvSnapshot {
    pub(crate) fn from_process() -> Self {
        let disabled = crate::core::EnvKey::SoldrNoDockerCross
            .var()
            .map(|v| disable_value_means_disabled(&v))
            .unwrap_or(false);
        EnvSnapshot { disabled }
    }
}

/// Validated Linux GNU target for Docker-delegated cross builds, preserving an
/// optional `.major.minor[.patch]` glibc floor suffix (e.g.
/// `x86_64-unknown-linux-gnu.2.17`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DockerCrossTarget {
    triple: TargetTriple,
    glibc_floor: Option<String>,
}

impl DockerCrossTarget {
    pub(crate) fn parse(raw: &str) -> Result<Self, SoldrError> {
        let (triple, floor) = TargetTriple::parse_with_optional_glibc_floor(raw)?;
        if !triple.is_linux_gnu() {
            return Err(SoldrError::UnsupportedPlatform(format!(
                "docker cross-build delegation supports only *-unknown-linux-gnu targets, got `{raw}`"
            )));
        }
        Ok(Self {
            triple,
            glibc_floor: floor.map(str::to_owned),
        })
    }
}

impl std::fmt::Display for DockerCrossTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.glibc_floor.as_deref() {
            Some(floor) => write!(f, "{}.{floor}", self.triple),
            None => write!(f, "{}", self.triple),
        }
    }
}

/// True when a `soldr build --target <target>` should be delegated to a Linux
/// Docker container: Windows host, a `*-unknown-linux-gnu` target, and the
/// escape hatch not set. Every other combination (non-Windows host, musl /
/// windows / darwin targets, escape hatch) returns false and is completely
/// unaffected.
pub(crate) fn should_delegate_to_docker(host: Host, target: &str, env: &EnvSnapshot) -> bool {
    if env.disabled || host != Host::Windows {
        return false;
    }
    DockerCrossTarget::parse(target).is_ok()
}

/// The version of soldr to install inside the container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ContainerSoldrVersion {
    /// `pip install soldr==X.Y.Z` -- pinned to the host soldr's own version so
    /// host and container agree.
    Pinned(String),
    /// `pip install soldr` -- latest; used when the host's exact version is not
    /// yet on PyPI (dev builds).
    Latest,
}

impl ContainerSoldrVersion {
    /// The `soldr[==X.Y.Z]` argument for `pip install`.
    fn pip_spec(&self) -> String {
        match self {
            ContainerSoldrVersion::Pinned(v) => format!("soldr=={v}"),
            ContainerSoldrVersion::Latest => "soldr".to_string(),
        }
    }
}

/// Build the typed [`ContainerRunSpec`] for delegating `soldr build` into the
/// Linux container.
fn docker_run_spec(
    project_dir: &str,
    target: &DockerCrossTarget,
    soldr_version: &ContainerSoldrVersion,
    passthrough_args: &[String],
) -> Result<ContainerRunSpec, CommandError> {
    let work_path = ContainerPath::parse("/work")?;
    let cargo_path = ContainerPath::parse("/root/.cargo")?;
    let soldr_path = ContainerPath::parse("/root/.soldr")?;

    // The container is a fresh Linux env: pip-install soldr, then
    // `soldr toolchain install` so rustup + the project's pinned channel
    // (rust-toolchain.toml) exist before the build — without it the fresh
    // rustup has no default toolchain and `rustup target add` fails. The
    // /root/.soldr volume persists the toolchain, so this is a one-time cost.
    let quoted_target = crate::linker_shim::shell_single_quote(&target.to_string());
    let script = format!(
        "pip install --quiet {} && soldr toolchain install && \
         soldr build --target {}",
        soldr_version.pip_spec(),
        quoted_target
    );

    Ok(ContainerRunSpec {
        image: ImageRef::parse(CONTAINER_IMAGE)?,
        workdir: Some(work_path.clone()),
        mounts: vec![
            MountSpec::Bind {
                host_path: PathBuf::from(normalize_mount_path(project_dir)),
                container_path: work_path,
                mode: MountMode::ReadWrite,
            },
            MountSpec::NamedVolume {
                volume: VolumeName::parse(CARGO_VOLUME)?,
                container_path: cargo_path,
                mode: MountMode::ReadWrite,
            },
            MountSpec::NamedVolume {
                volume: VolumeName::parse(SOLDR_VOLUME)?,
                container_path: soldr_path,
                mode: MountMode::ReadWrite,
            },
        ],
        env: Vec::new(),
        resources: ResourceLimits::default(),
        remove_on_exit: true,
        command: ContainerCommand::BashLoginScript {
            script,
            passthrough_args: passthrough_args.to_vec(),
        },
        stream_policy: StreamPolicy::Inherit,
        deadline: crate::platform::wait::LONG_CHILD,
    })
}

/// Build the `docker run` argv (pure -- unit-tested) by rendering the typed
/// [`ContainerRunSpec`] through [`ContainerClient`].
#[cfg(test)]
pub(crate) fn docker_command(
    project_dir: &str,
    target: &DockerCrossTarget,
    soldr_version: &ContainerSoldrVersion,
    passthrough_args: &[String],
) -> Vec<String> {
    let spec = docker_run_spec(project_dir, target, soldr_version, passthrough_args)
        .expect("static docker cross spec");
    ContainerClient::default()
        .plan_run(&spec)
        .args()
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect()
}

/// Strip the leading `build` verb and any `--target`/`--target=` flag from the
/// user's build args, leaving the passthrough the container invocation appends
/// after `--target <target>`.
fn passthrough_from_full_args(full_args: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(full_args.len());
    let mut skip_next = false;
    for (i, arg) in full_args.iter().enumerate() {
        if i == 0 && arg == "build" {
            continue;
        }
        if skip_next {
            skip_next = false;
            continue;
        }
        if arg == "--target" {
            skip_next = true;
            continue;
        }
        if arg.starts_with("--target=") {
            continue;
        }
        out.push(arg.clone());
    }
    out
}

/// Resolve which soldr version to install in the container: pin to the host's
/// own version when it is published on PyPI, else fall back to latest and log.
async fn resolve_container_version() -> ContainerSoldrVersion {
    let host_version = env!("CARGO_PKG_VERSION");
    if pypi_has_version("soldr", host_version).await {
        ContainerSoldrVersion::Pinned(host_version.to_string())
    } else {
        eprintln!(
            "soldr: version {host_version} is not on PyPI yet (dev build); \
             installing the latest published soldr in the Linux cross container"
        );
        ContainerSoldrVersion::Latest
    }
}

/// True when `https://pypi.org/pypi/<pkg>/<version>/json` returns 200. Any
/// network error is treated as "not available" so a transient failure degrades
/// to the latest-tag fallback rather than aborting the build.
async fn pypi_has_version(pkg: &str, version: &str) -> bool {
    crate::fetch::pypi_has_version(pkg, version).await
}

/// Probe `docker version` through [`ContainerClient`]. Returns an actionable
/// error (item C2) when Docker is absent or the engine is not running,
/// replacing the late `os error 193`.
async fn ensure_docker_available_with<R: CommandRunner + 'static>(
    client: &ContainerClient<R>,
) -> Result<(), SoldrError> {
    match client.version().await {
        Ok(_) => Ok(()),
        Err(_) => Err(SoldrError::Other(docker_missing_message())),
    }
}

fn docker_missing_message() -> String {
    "building *-unknown-linux-gnu from a Windows host requires Docker Desktop \
     -- soldr compiles the Linux target inside a Linux container (soldr#2319). \
     Install/start Docker, or build on a Linux host. \
     (Set SOLDR_NO_DOCKER_CROSS=1 to bypass this and use the native path.)"
        .to_string()
}

/// Normalize a host project path for a Docker `-v` bind mount. On Windows,
/// backslashes are converted to forward slashes so Docker Desktop's
/// drive-letter (`C:/...`) parsing accepts the source path.
fn normalize_mount_path(path: &str) -> String {
    path.replace('\\', "/")
}

async fn exec_container_build_with<R: CommandRunner + 'static>(
    client: &ContainerClient<R>,
    project_dir: &str,
    target: &DockerCrossTarget,
    version: &ContainerSoldrVersion,
    full_args: &[String],
) -> Result<i32, SoldrError> {
    let passthrough = passthrough_from_full_args(full_args);
    let spec = docker_run_spec(project_dir, target, version, &passthrough).map_err(|e| {
        SoldrError::CommandFailed {
            message: format!("invalid docker cross-build spec: {e}"),
        }
    })?;
    let redacted = client.plan_run(&spec).redacted();

    eprintln!(
        "soldr: delegating {target} build to Docker Linux (soldr#2319): {} {}",
        redacted.program,
        redacted.args.join(" ")
    );

    // soldr#2718: `StreamPolicy::Inherit` hands this process's stdio to
    // `docker run`, so every diagnostic the container's soldr writes -- compile
    // errors, a missing rust-toolchain.toml, an unresolved dependency --
    // reaches the user through our streams. That is exactly the "spawns a child
    // that inherits stdio" case `exit_guard` asks callers to record. Without it
    // the delegation site's `guarded_exit` sees `spoke() == false` and appends
    // "soldr emitted no diagnostic and ran no child process ... this is a fault
    // in soldr itself", directly under the container's perfectly good
    // explanation. Marked before the spawn, not after, so it holds no matter
    // how the child fares or which exit path runs next.
    crate::exit_guard::mark_spoke();
    let output = client
        .run(&spec)
        .await
        .map_err(|e| SoldrError::Other(format!("failed to launch docker: {e}")))?;

    Ok(output.exit_code.unwrap_or(1))
}

/// Delegate `soldr build --target <target> ...` to a Linux Docker container.
/// Probes Docker first (actionable error when absent), then execs `docker run`
/// with inherited stdio and propagates the container's exit code.
pub(crate) async fn run(target: &str, full_args: &[String]) -> Result<i32, SoldrError> {
    let target = DockerCrossTarget::parse(target)?;
    let client = ContainerClient::new(ContainerOptions {
        engine: ContainerEngine::Docker,
        probe_deadline: crate::platform::wait::PROBE,
    });
    ensure_docker_available_with(&client).await?;

    let project_dir = std::env::current_dir()
        .map_err(|e| SoldrError::Other(format!("cannot resolve current directory: {e}")))?;
    let project_dir = normalize_mount_path(&project_dir.to_string_lossy());
    let version = resolve_container_version().await;

    exec_container_build_with(&client, &project_dir, &target, &version, full_args).await
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::platform::ops::{CommandOutput, InvocationPlan};

    struct StubRunner {
        plans: Mutex<Vec<InvocationPlan>>,
        responses: Mutex<Vec<Result<CommandOutput, CommandError>>>,
    }

    impl StubRunner {
        fn new(responses: Vec<Result<CommandOutput, CommandError>>) -> Self {
            Self {
                plans: Mutex::new(Vec::new()),
                responses: Mutex::new(responses),
            }
        }

        fn recorded_plans(&self) -> Vec<InvocationPlan> {
            self.plans.lock().unwrap().clone()
        }
    }

    impl CommandRunner for StubRunner {
        fn execute(&self, plan: &InvocationPlan) -> Result<CommandOutput, CommandError> {
            self.plans.lock().unwrap().push(plan.clone());
            self.responses.lock().unwrap().remove(0)
        }
    }

    fn env(disabled: bool) -> EnvSnapshot {
        EnvSnapshot { disabled }
    }

    #[test]
    fn delegates_on_windows_linux_gnu() {
        assert!(should_delegate_to_docker(
            Host::Windows,
            "x86_64-unknown-linux-gnu",
            &env(false)
        ));
        assert!(should_delegate_to_docker(
            Host::Windows,
            "aarch64-unknown-linux-gnu",
            &env(false)
        ));
    }

    #[test]
    fn no_delegate_for_non_gnu_targets() {
        for target in [
            "x86_64-unknown-linux-musl",
            "aarch64-unknown-linux-musl",
            "x86_64-pc-windows-msvc",
            "aarch64-pc-windows-msvc",
            "x86_64-apple-darwin",
            "aarch64-apple-darwin",
        ] {
            assert!(
                !should_delegate_to_docker(Host::Windows, target, &env(false)),
                "unexpected delegation for {target}"
            );
        }
    }

    #[test]
    fn no_delegate_on_non_windows_host() {
        assert!(!should_delegate_to_docker(
            Host::Other,
            "x86_64-unknown-linux-gnu",
            &env(false)
        ));
    }

    #[test]
    fn escape_hatch_disables_delegation() {
        assert!(!should_delegate_to_docker(
            Host::Windows,
            "x86_64-unknown-linux-gnu",
            &env(true)
        ));
    }

    /// soldr#2740: exercises the real parser, not a copy of it, and covers
    /// the two spellings that used to invert.
    #[test]
    fn env_snapshot_parses_disable_values() {
        for (raw, want) in [
            ("1", true),
            ("true", true),
            ("yes", true),
            // soldr#2740: an owned switch takes the allowlist rule, so an
            // unrecognised value no longer disables delegation.
            ("enabled", false),
            ("maybe", false),
            ("0", false),
            ("false", false),
            ("FALSE", false),
            // These two disabled Docker delegation before soldr#2740 --
            // the opposite of what someone writing them means.
            ("no", false),
            ("off", false),
            ("OFF", false),
            (" off ", false),
            ("", false),
        ] {
            assert_eq!(
                disable_value_means_disabled(raw),
                want,
                "disable parse for {raw:?}"
            );
        }
    }

    #[test]
    fn docker_command_argv_snapshot() {
        let target = DockerCrossTarget::parse("x86_64-unknown-linux-gnu").unwrap();
        let argv = docker_command(
            "/home/u/proj",
            &target,
            &ContainerSoldrVersion::Pinned("0.8.42".to_string()),
            &[
                "--release".to_string(),
                "-p".to_string(),
                "demo".to_string(),
            ],
        );
        let expected = vec![
            "run",
            "--rm",
            "-v",
            "/home/u/proj:/work",
            "-v",
            "soldr-cross-cargo:/root/.cargo",
            "-v",
            "soldr-cross-soldr:/root/.soldr",
            "-w",
            "/work",
            "python:3.12-slim-bookworm",
            "bash",
            "-lc",
            "pip install --quiet soldr==0.8.42 && soldr toolchain install && \
             soldr build --target 'x86_64-unknown-linux-gnu' --release -p demo",
        ];
        assert_eq!(argv, expected);
    }

    #[test]
    fn docker_command_latest_fallback() {
        let target = DockerCrossTarget::parse("aarch64-unknown-linux-gnu").unwrap();
        let argv = docker_command("/w", &target, &ContainerSoldrVersion::Latest, &[]);
        // Latest => unpinned `soldr`, and --target is always present and quoted.
        let inner = argv.last().unwrap();
        assert_eq!(
            inner,
            "pip install --quiet soldr && soldr toolchain install && \
             soldr build --target 'aarch64-unknown-linux-gnu'"
        );
        assert!(argv.contains(&"python:3.12-slim-bookworm".to_string()));
    }

    #[test]
    fn passthrough_strips_verb_and_target() {
        let full = vec![
            "build".to_string(),
            "--target".to_string(),
            "x86_64-unknown-linux-gnu".to_string(),
            "--release".to_string(),
            "-p".to_string(),
            "demo".to_string(),
        ];
        assert_eq!(
            passthrough_from_full_args(&full),
            vec![
                "--release".to_string(),
                "-p".to_string(),
                "demo".to_string()
            ]
        );

        // `--target=` spelling is also stripped.
        let eq = vec![
            "build".to_string(),
            "--target=aarch64-unknown-linux-gnu".to_string(),
            "--verbose".to_string(),
        ];
        assert_eq!(
            passthrough_from_full_args(&eq),
            vec!["--verbose".to_string()]
        );
    }

    #[test]
    fn mount_path_normalizes_backslashes() {
        assert_eq!(
            normalize_mount_path("C:\\Users\\niteris\\dev\\soldr2"),
            "C:/Users/niteris/dev/soldr2"
        );
        assert_eq!(normalize_mount_path("/home/u/p"), "/home/u/p");
    }

    #[test]
    fn docker_missing_message_is_actionable() {
        let msg = docker_missing_message();
        assert!(msg.contains("Docker"));
        assert!(msg.contains("soldr#2319"));
        assert!(msg.contains("Linux host"));
        // The old failure mode must not be what the user sees.
        assert!(!msg.contains("os error 193"));
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn run_with_client_probes_docker_and_delegates_container_run() {
        let runner = Arc::new(StubRunner::new(vec![
            Ok(CommandOutput {
                exit_code: Some(0),
                stdout: b"27.3.1\n".to_vec(),
                stderr: Vec::new(),
            }),
            Ok(CommandOutput {
                exit_code: Some(42),
                stdout: Vec::new(),
                stderr: Vec::new(),
            }),
        ]));
        let client = ContainerClient::with_runner(ContainerOptions::default(), Arc::clone(&runner));
        ensure_docker_available_with(&client).await.unwrap();
        let target = DockerCrossTarget::parse("x86_64-unknown-linux-gnu").unwrap();
        let exit = exec_container_build_with(
            &client,
            "C:\\Users\\dev\\proj",
            &target,
            &ContainerSoldrVersion::Pinned("0.9.70".to_string()),
            &[
                "build".to_string(),
                "--target".to_string(),
                "x86_64-unknown-linux-gnu".to_string(),
                "--release".to_string(),
            ],
        )
        .await
        .unwrap();
        assert_eq!(exit, 42);
        let plans = runner.recorded_plans();
        assert_eq!(plans.len(), 2);
        assert_eq!(plans[0].program(), "docker");
        assert_eq!(plans[0].args()[0], "version");
        assert_eq!(plans[1].program(), "docker");
        assert_eq!(plans[1].args()[0], "run");
        assert_eq!(plans[1].stream_policy(), StreamPolicy::Inherit);
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn ensure_docker_available_maps_absent_engine_to_actionable_error() {
        let runner = Arc::new(StubRunner::new(vec![Err(CommandError::AbsentTool {
            context: "container engine version probe",
            program: "docker".to_owned(),
        })]));
        let client = ContainerClient::with_runner(ContainerOptions::default(), runner);
        let err = ensure_docker_available_with(&client).await.unwrap_err();
        assert!(err.to_string().contains("Docker Desktop"));
        assert!(err.to_string().contains("SOLDR_NO_DOCKER_CROSS=1"));
    }

    #[test]
    fn docker_run_spec_rejects_shell_injection_in_target() {
        assert!(
            DockerCrossTarget::parse("x86_64-unknown-linux-gnu; touch /tmp/pwn").is_err(),
            "DockerCrossTarget must reject shell-injected targets"
        );
        assert!(
            DockerCrossTarget::parse("$(id)").is_err(),
            "DockerCrossTarget must reject command substitution"
        );
        assert!(
            DockerCrossTarget::parse("x86_64-unknown-linux-musl").is_err(),
            "DockerCrossTarget must reject non-GNU targets"
        );
        let floored = DockerCrossTarget::parse("x86_64-unknown-linux-gnu.2.17").unwrap();
        let argv = docker_command("/w", &floored, &ContainerSoldrVersion::Latest, &[]);
        assert_eq!(
            argv.last().unwrap(),
            "pip install --quiet soldr && soldr toolchain install && \
             soldr build --target 'x86_64-unknown-linux-gnu.2.17'"
        );
    }
}
