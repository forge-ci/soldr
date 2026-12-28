//! Typed `rustup` probes, mutations, and parsed toolchain lists.

pub mod manifest;

use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Output};
use std::time::Duration;

use crate::core::rustup_home_lock::RustupHomeGuard;
use crate::core::tools::async_transport::AsyncCommandPolicy;
use crate::core::tools::cargo::CargoGcCleanRequest;
use crate::core::tools::{ToolManifest as _, ToolchainHomePolicy};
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
        }
    }

    pub fn render_request(&self, request: Request<'_>) -> Command {
        self.manifest.render(request)
    }

    pub fn render_mutation(
        &self,
        guard: &RustupHomeGuard,
        cargo_home: Option<&Path>,
        request: MutationRequest<'_>,
    ) -> Command {
        self.manifest.render_mutation(guard, cargo_home, request)
    }

    pub fn render_isolated_install(
        &self,
        private_home: &Path,
        request: MutationRequest<'_>,
    ) -> Command {
        self.manifest.render_isolated_install(private_home, request)
    }

    pub fn render_passthrough(&self, forwarded: &[String]) -> Command {
        self.manifest.render_passthrough(forwarded)
    }

    async fn run(&self, request: Request<'_>) -> Result<Output, RustupError> {
        let policy = AsyncCommandPolicy::new(self.manifest.deadline());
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
        });
    }
}
