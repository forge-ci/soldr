//! Typed `rustup` probes, mutations, and parsed toolchain lists.

mod manifest;

use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Output};
use std::time::Duration;

use crate::core::rustup_home_lock::RustupHomeGuard;
use crate::core::tools::async_transport::{
    AsyncCommandPolicy, CancellationToken, StreamWatchdogConfig, WatchdogOutcome,
};
use crate::core::tools::cargo::CargoGcCleanRequest;
use crate::core::tools::{ToolEnvOverlay, ToolManifest as _, ToolchainHomePolicy};
use crate::core::SoldrError;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RustupExecutable<'a> {
    #[default]
    Ambient,
    Path(&'a Path),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RustupDeadline {
    #[default]
    Probe,
    LongChild,
    Custom(Duration),
}

#[derive(Clone, Copy, Debug, Default)]
pub struct RustupOptions<'a> {
    pub executable: RustupExecutable<'a>,
    pub homes: ToolchainHomePolicy<'a>,
    pub env_overlay: Option<&'a ToolEnvOverlay>,
    pub working_dir: Option<&'a Path>,
    pub deadline: RustupDeadline,
}

fn validate_token(raw: &str, what: &'static str) -> Result<(), RustupError> {
    if raw.is_empty()
        || raw.starts_with('-')
        || raw.contains('\0')
        || raw.chars().any(char::is_whitespace)
    {
        return Err(RustupError::InvalidInput(what));
    }
    Ok(())
}

/// Validated rustup toolchain name or channel selector (e.g. `1.100.1`,
/// `nightly-2026-11-13`, `stable-x86_64-unknown-linux-gnu`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ToolchainSelector<'a>(&'a str);

impl<'a> ToolchainSelector<'a> {
    pub fn parse(raw: &'a str) -> Result<Self, RustupError> {
        validate_token(raw, "toolchain selector")?;
        Ok(Self(raw))
    }

    pub fn as_str(self) -> &'a str {
        self.0
    }
}

/// Validated rustup component identifier (e.g. `clippy`, `rustfmt`, `rust-std-...`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RustupComponent<'a>(&'a str);

impl<'a> RustupComponent<'a> {
    pub fn parse(raw: &'a str) -> Result<Self, RustupError> {
        validate_token(raw, "rustup component")?;
        Ok(Self(raw))
    }

    pub fn as_str(self) -> &'a str {
        self.0
    }
}

/// Validated executable name passed to `rustup which`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ToolchainTool<'a>(&'a str);

impl<'a> ToolchainTool<'a> {
    pub const CARGO: Self = Self("cargo");
    pub const RUSTC: Self = Self("rustc");
    pub const CARGO_FMT: Self = Self("cargo-fmt");
    pub const CARGO_CLIPPY: Self = Self("cargo-clippy");
    pub const CARGO_MIRI: Self = Self("cargo-miri");

    pub fn parse(raw: &'a str) -> Result<Self, RustupError> {
        validate_token(raw, "toolchain binary name")?;
        Ok(Self(raw))
    }

    pub fn as_str(self) -> &'a str {
        self.0
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RustupProfile<'a> {
    #[default]
    Minimal,
    Default,
    Complete,
    Custom(&'a str),
}

impl<'a> RustupProfile<'a> {
    pub fn parse(raw: Option<&'a str>) -> Result<Self, RustupError> {
        match raw.map(str::trim).filter(|s| !s.is_empty()) {
            None | Some("minimal") => Ok(Self::Minimal),
            Some("default") => Ok(Self::Default),
            Some("complete") => Ok(Self::Complete),
            Some(other) => {
                validate_token(other, "rustup profile")?;
                Ok(Self::Custom(other))
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstalledToolchain {
    pub name: String,
    pub is_default: bool,
    pub is_active: bool,
}

impl InstalledToolchain {
    pub fn matches_channel(&self, channel: &str) -> bool {
        self.name == channel
            || self
                .name
                .strip_prefix(channel)
                .is_some_and(|suffix| suffix.starts_with('-'))
    }
}

pub fn parse_toolchain_list(stdout: &str) -> Vec<InstalledToolchain> {
    stdout
        .lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                return None;
            }
            let mut parts = trimmed.split_whitespace();
            let name = parts.next()?.to_owned();
            let rest = trimmed[name.len()..].trim();
            Some(InstalledToolchain {
                name,
                is_default: rest.contains("default"),
                is_active: rest.contains("active") || rest.contains("override"),
            })
        })
        .collect()
}

pub fn parse_installed_list(stdout: &str) -> Vec<String> {
    stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

#[derive(Clone, Copy, Debug)]
pub enum Request<'a> {
    ToolchainList,
    Which {
        tool: ToolchainTool<'a>,
        toolchain: Option<ToolchainSelector<'a>>,
    },
    InstalledComponents {
        toolchain: Option<ToolchainSelector<'a>>,
    },
    InstalledTargets {
        toolchain: Option<ToolchainSelector<'a>>,
    },
    RunCargoGc {
        toolchain: ToolchainSelector<'a>,
        request: &'a CargoGcCleanRequest,
    },
    RunInstallRustcVersion {
        toolchain: ToolchainSelector<'a>,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ToolchainFlagPosition {
    /// `target add --toolchain <ch> <targets...>` (used by `toolchain prepare` / lower-aware adds).
    #[default]
    BeforeTargets,
    /// `target add <targets...> --toolchain <ch>` (used by `prepare_cmd` / `toolchain_std_libs`).
    AfterTargets,
}

#[derive(Clone, Copy, Debug)]
pub enum MutationRequest<'a> {
    ToolchainInstall {
        channel: ToolchainSelector<'a>,
        profile: RustupProfile<'a>,
        components: &'a [String],
        targets: &'a [String],
        no_self_update: bool,
    },
    ToolchainUninstall {
        toolchain: ToolchainSelector<'a>,
    },
    ComponentAdd {
        toolchain: Option<ToolchainSelector<'a>>,
        component: RustupComponent<'a>,
    },
    ComponentRemove {
        toolchain: ToolchainSelector<'a>,
        component: RustupComponent<'a>,
    },
    TargetsAdd {
        toolchain: Option<ToolchainSelector<'a>>,
        targets: &'a [String],
        toolchain_position: ToolchainFlagPosition,
    },
}

#[derive(Debug)]
pub enum RustupError {
    InvalidInput(&'static str),
    InvalidOutput,
    Run(SoldrError),
    Exit { status: ExitStatus, stderr: String },
}

impl std::fmt::Display for RustupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidInput(what) => write!(f, "invalid {what}"),
            Self::InvalidOutput => f.write_str("malformed or non-UTF-8 rustup output"),
            Self::Run(error) => error.fmt(f),
            Self::Exit { status, stderr } => {
                if stderr.is_empty() {
                    write!(f, "rustup failed ({status})")
                } else {
                    write!(f, "rustup failed ({status}): {stderr}")
                }
            }
        }
    }
}

impl std::error::Error for RustupError {}

pub struct Rustup<'a> {
    manifest: manifest::Manifest<'a>,
    cancellation: Option<CancellationToken>,
}

impl<'a> Rustup<'a> {
    pub fn ambient() -> Self {
        Self::with_options(RustupOptions::default())
    }

    pub fn new(executable: &'a Path) -> Self {
        Self::with_options(RustupOptions {
            executable: RustupExecutable::Path(executable),
            ..RustupOptions::default()
        })
    }

    pub fn with_options(options: RustupOptions<'a>) -> Self {
        Self {
            manifest: manifest::Manifest::new(options),
            cancellation: None,
        }
    }

    #[must_use]
    pub fn with_cancellation(mut self, token: CancellationToken) -> Self {
        self.cancellation = Some(token);
        self
    }

    /// Render the argv tokens for a [`MutationRequest`] purely for diagnostic
    /// context formatting without exposing a `Command`.
    #[must_use]
    pub fn mutation_rendered_args(request: MutationRequest<'_>) -> Vec<String> {
        manifest::render_mutation_args_strings(request)
    }

    fn policy(&self) -> AsyncCommandPolicy {
        let mut policy = AsyncCommandPolicy::new(self.manifest.deadline());
        if let Some(token) = &self.cancellation {
            policy = policy.with_cancellation(token.clone());
        }
        policy
    }

    async fn run(&self, request: Request<'_>) -> Result<Output, RustupError> {
        let policy = self.policy();
        crate::core::tools::execute_async(&self.manifest, request, &policy)
            .await
            .map_err(RustupError::Run)
    }

    async fn text(&self, request: Request<'_>) -> Result<String, RustupError> {
        let out = self.run(request).await?;
        if !out.status.success() {
            return Err(RustupError::Exit {
                status: out.status,
                stderr: String::from_utf8_lossy(&out.stderr).trim().to_owned(),
            });
        }
        String::from_utf8(out.stdout).map_err(|_| RustupError::InvalidOutput)
    }

    pub async fn toolchain_list(&self) -> Result<Vec<InstalledToolchain>, RustupError> {
        Ok(parse_toolchain_list(
            &self.text(Request::ToolchainList).await?,
        ))
    }

    pub async fn has_toolchain(&self, channel: &str) -> Result<bool, RustupError> {
        Ok(self
            .toolchain_list()
            .await?
            .iter()
            .any(|tc| tc.matches_channel(channel)))
    }

    /// Resolve a toolchain binary path via `rustup which`. Returns `Ok(None)` when
    /// rustup reports the component/binary is missing (non-zero exit).
    pub async fn which(
        &self,
        tool: ToolchainTool<'_>,
        toolchain: Option<ToolchainSelector<'_>>,
    ) -> Result<Option<PathBuf>, RustupError> {
        let out = self.run(Request::Which { tool, toolchain }).await?;
        if !out.status.success() {
            return Ok(None);
        }
        let stdout = String::from_utf8(out.stdout).map_err(|_| RustupError::InvalidOutput)?;
        let trimmed = stdout.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        Ok(Some(PathBuf::from(trimmed)))
    }

    /// Execute `rustup which` under the progress watchdog, preserving raw
    /// stdout/stderr for callers that need diagnostic error rendering.
    pub async fn which_watched(
        &self,
        tool: ToolchainTool<'_>,
        toolchain: Option<ToolchainSelector<'_>>,
        watchdog: &StreamWatchdogConfig,
    ) -> Result<Output, RustupError> {
        let outcome = crate::core::tools::execute_watched(
            &self.manifest,
            Request::Which { tool, toolchain },
            self.cancellation.clone(),
            watchdog,
        )
        .await
        .map_err(RustupError::Run)?;
        Ok(outcome.into_output())
    }

    pub async fn which_output(
        &self,
        tool: ToolchainTool<'_>,
        toolchain: Option<ToolchainSelector<'_>>,
    ) -> Result<Output, RustupError> {
        self.run(Request::Which { tool, toolchain }).await
    }

    pub async fn installed_components(
        &self,
        toolchain: Option<ToolchainSelector<'_>>,
    ) -> Result<Vec<String>, RustupError> {
        Ok(parse_installed_list(
            &self
                .text(Request::InstalledComponents { toolchain })
                .await?,
        ))
    }

    pub async fn installed_targets(
        &self,
        toolchain: Option<ToolchainSelector<'_>>,
    ) -> Result<Vec<String>, RustupError> {
        Ok(parse_installed_list(
            &self.text(Request::InstalledTargets { toolchain }).await?,
        ))
    }

    pub async fn run_cargo_gc(
        &self,
        toolchain: ToolchainSelector<'_>,
        request: &CargoGcCleanRequest,
    ) -> Result<Output, RustupError> {
        self.run(Request::RunCargoGc { toolchain, request }).await
    }

    pub async fn run_install_rustc_version_watched(
        &self,
        toolchain: ToolchainSelector<'_>,
        watchdog: &StreamWatchdogConfig,
    ) -> Result<WatchdogOutcome, RustupError> {
        crate::core::tools::execute_watched(
            &self.manifest,
            Request::RunInstallRustcVersion { toolchain },
            self.cancellation.clone(),
            watchdog,
        )
        .await
        .map_err(RustupError::Run)
    }

    /// Execute a locked rustup home mutation with captured stdout/stderr.
    pub async fn mutate(
        &self,
        guard: &RustupHomeGuard,
        cargo_home: Option<&Path>,
        request: MutationRequest<'_>,
    ) -> Result<Output, RustupError> {
        let manifest = self.manifest.mutation_manifest();
        let policy = self.policy();
        crate::core::tools::execute_async(&manifest, (guard, cargo_home, request), &policy)
            .await
            .map_err(RustupError::Run)
    }

    /// Execute a locked rustup home mutation with inherited stdio.
    pub async fn mutate_status(
        &self,
        guard: &RustupHomeGuard,
        cargo_home: Option<&Path>,
        request: MutationRequest<'_>,
    ) -> Result<ExitStatus, RustupError> {
        let manifest = self.manifest.mutation_manifest();
        let policy = self.policy();
        crate::core::tools::execute_status_async(&manifest, (guard, cargo_home, request), &policy)
            .await
            .map_err(RustupError::Run)
    }

    /// Execute a locked rustup home mutation under the streaming progress watchdog.
    pub async fn mutate_watched(
        &self,
        guard: &RustupHomeGuard,
        cargo_home: Option<&Path>,
        request: MutationRequest<'_>,
        watchdog: &StreamWatchdogConfig,
    ) -> Result<WatchdogOutcome, RustupError> {
        let manifest = self.manifest.mutation_manifest();
        crate::core::tools::execute_watched(
            &manifest,
            (guard, cargo_home, request),
            self.cancellation.clone(),
            watchdog,
        )
        .await
        .map_err(RustupError::Run)
    }

    /// Execute an isolated-home rustup mutation with captured stdout/stderr.
    pub async fn isolated_install(
        &self,
        private_home: &Path,
        request: MutationRequest<'_>,
    ) -> Result<Output, RustupError> {
        let manifest = self.manifest.isolated_install_manifest();
        let policy = self.policy();
        crate::core::tools::execute_async(&manifest, (private_home, request), &policy)
            .await
            .map_err(RustupError::Run)
    }

    /// Execute an isolated-home rustup mutation under the streaming progress watchdog.
    pub async fn isolated_install_watched(
        &self,
        private_home: &Path,
        request: MutationRequest<'_>,
        watchdog: &StreamWatchdogConfig,
    ) -> Result<WatchdogOutcome, RustupError> {
        let manifest = self.manifest.isolated_install_manifest();
        crate::core::tools::execute_watched(
            &manifest,
            (private_home, request),
            self.cancellation.clone(),
            watchdog,
        )
        .await
        .map_err(RustupError::Run)
    }

    /// Execute a read-only `soldr rustup <args...>` passthrough under the
    /// streaming progress watchdog.
    pub async fn passthrough_watched(
        &self,
        forwarded: &[String],
        watchdog: &StreamWatchdogConfig,
    ) -> Result<WatchdogOutcome, RustupError> {
        let manifest = self.manifest.passthrough_manifest();
        crate::core::tools::execute_watched(
            &manifest,
            forwarded,
            self.cancellation.clone(),
            watchdog,
        )
        .await
        .map_err(RustupError::Run)
    }

    /// Execute a home-mutating `soldr rustup <args...>` passthrough pinned to
    /// `guard.home()` under the streaming progress watchdog.
    pub async fn passthrough_locked_watched(
        &self,
        guard: &RustupHomeGuard,
        forwarded: &[String],
        watchdog: &StreamWatchdogConfig,
    ) -> Result<WatchdogOutcome, RustupError> {
        let manifest = self.manifest.passthrough_locked_manifest();
        crate::core::tools::execute_watched(
            &manifest,
            (guard, forwarded),
            self.cancellation.clone(),
            watchdog,
        )
        .await
        .map_err(RustupError::Run)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_toolchain_selectors_and_components() {
        assert!(ToolchainSelector::parse("1.100.1").is_ok());
        assert!(ToolchainSelector::parse("nightly-2026-11-13").is_ok());
        assert!(ToolchainSelector::parse("").is_err());
        assert!(ToolchainSelector::parse("--help").is_err());
        assert!(ToolchainSelector::parse("stable foo").is_err());
        assert!(RustupComponent::parse("rust-std-aarch64-unknown-linux-gnu").is_ok());
        assert!(RustupComponent::parse("-x").is_err());
        assert!(ToolchainTool::parse("cargo-clippy").is_ok());
        assert!(ToolchainTool::parse("").is_err());
    }

    #[test]
    fn parses_toolchain_list_and_matches_channels() {
        let sample = "\
1.100.1-x86_64-unknown-linux-gnu (default)
nightly-2026-11-13-x86_64-unknown-linux-gnu (override)
stable-x86_64-unknown-linux-gnu
";
        let list = parse_toolchain_list(sample);
        assert_eq!(list.len(), 3);
        assert_eq!(list[0].name, "1.100.1-x86_64-unknown-linux-gnu");
        assert!(list[0].is_default);
        assert!(list[0].matches_channel("1.100.1"));
        assert!(!list[0].matches_channel("1.10"));
        assert!(list[1].is_active);
        assert!(list[1].matches_channel("nightly"));
        assert!(list[1].matches_channel("nightly-2026-11-13"));
    }

    #[test]
    fn synthetic_fake_rustup_handles_missing_component_and_list() {
        crate::core::tools::block_on_single_thread(async {
            let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
            let list_bin = crate::core::tool_output::write_fake_tool(
                dir.path(),
                "fake-rustup-list",
                "1.100.1-x86_64-unknown-linux-gnu (default)",
                "",
                0,
            );
            let rustup = Rustup::new(&list_bin);
            assert!(rustup.has_toolchain("1.100.1").await.unwrap());
            assert!(!rustup.has_toolchain("nightly").await.unwrap());

            let missing_bin = crate::core::tool_output::write_fake_tool(
                dir.path(),
                "fake-rustup-missing",
                "",
                "error: 'cargo-clippy' is not installed",
                1,
            );
            let missing = Rustup::new(&missing_bin)
                .which(ToolchainTool::CARGO_CLIPPY, None)
                .await
                .unwrap();
            assert_eq!(missing, None);

            let token = CancellationToken::new();
            token.cancel();
            let cancelled = Rustup::new(&list_bin)
                .with_cancellation(token)
                .toolchain_list()
                .await
                .unwrap_err();
            assert!(matches!(cancelled, RustupError::Run(_)));
        });
    }

    #[test]
    fn rustup_mutate_isolated_install_and_run_cargo_gc_preserve_env_argv_and_deadlines() {
        if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
            return;
        }

        crate::core::tools::block_on_single_thread(async {
            let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
            let probe = dir.path().join("fake-rustup-probe");
            std::fs::write(
                &probe,
                "#!/bin/sh\nprintf '%s|%s\n' \"$*\" \"$RUSTUP_HOME\"\n",
            )
            .unwrap();
            crate::platform::fs::permissions::make_executable(&probe).unwrap();

            let private_home = dir.path().join("isolated-home");
            std::fs::create_dir_all(&private_home).unwrap();
            let mut hostile_overlay = ToolEnvOverlay::new();
            hostile_overlay.set_key(crate::core::EnvKey::RustupHome, "/wrong/home");
            let iso_out = Rustup::with_options(RustupOptions {
                executable: RustupExecutable::Path(&probe),
                env_overlay: Some(&hostile_overlay),
                ..RustupOptions::default()
            })
            .isolated_install(
                &private_home,
                MutationRequest::ComponentAdd {
                    toolchain: Some(ToolchainSelector::parse("1.100.1").unwrap()),
                    component: RustupComponent::parse("clippy").unwrap(),
                },
            )
            .await
            .unwrap();
            let iso_text = String::from_utf8_lossy(&iso_out.stdout);
            assert!(
                iso_text.contains(&format!(
                    "component add --toolchain 1.100.1 clippy|{}",
                    private_home.display()
                )),
                "expected isolated RUSTUP_HOME pinning, got: {iso_text:?}"
            );

            let locked_home = dir.path().join("locked-home");
            std::fs::create_dir_all(&locked_home).unwrap();
            let mut_out = std::thread::scope(|s| {
                s.spawn(|| {
                    crate::core::rustup_home_lock::with_rustup_home_lock(
                        &locked_home,
                        "test mutate",
                        |guard| {
                            let out = crate::core::tools::block_on_single_thread(
                                Rustup::with_options(RustupOptions {
                                    executable: RustupExecutable::Path(&probe),
                                    env_overlay: Some(&hostile_overlay),
                                    ..RustupOptions::default()
                                })
                                .mutate(
                                    guard,
                                    None,
                                    MutationRequest::ToolchainUninstall {
                                        toolchain: ToolchainSelector::parse("nightly").unwrap(),
                                    },
                                ),
                            )
                            .unwrap();
                            Ok::<Output, SoldrError>(out)
                        },
                    )
                    .unwrap()
                })
                .join()
                .unwrap()
            });
            let mut_text = String::from_utf8_lossy(&mut_out.stdout);
            assert!(
                mut_text.contains(&format!(
                    "toolchain uninstall nightly|{}",
                    locked_home.display()
                )),
                "expected locked RUSTUP_HOME pinning, got: {mut_text:?}"
            );

            let gc_req = CargoGcCleanRequest {
                dry_run: true,
                ..CargoGcCleanRequest::default()
            };
            let gc_out = Rustup::new(&probe)
                .run_cargo_gc(ToolchainSelector::parse("nightly").unwrap(), &gc_req)
                .await
                .unwrap();
            assert!(
                String::from_utf8_lossy(&gc_out.stdout)
                    .contains("run nightly cargo -Zgc clean gc --dry-run"),
                "unexpected gc argv: {:?}",
                String::from_utf8_lossy(&gc_out.stdout)
            );
        });
    }

    #[test]
    fn rustup_enforces_bounded_deadline_on_slow_child() {
        if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
            return;
        }

        crate::core::tools::block_on_single_thread(async {
            let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
            let slow = dir.path().join("fake-rustup-slow");
            std::fs::write(&slow, "#!/bin/sh\nsleep 30\n").unwrap();
            crate::platform::fs::permissions::make_executable(&slow).unwrap();
            let timed_out = Rustup::with_options(RustupOptions {
                executable: RustupExecutable::Path(&slow),
                deadline: RustupDeadline::Custom(Duration::from_millis(120)),
                ..RustupOptions::default()
            })
            .toolchain_list()
            .await
            .unwrap_err();
            assert!(
                matches!(timed_out, RustupError::Run(SoldrError::CommandWait { .. })),
                "expected bounded timeout Run error, got {timed_out:?}"
            );
        });
    }
}
