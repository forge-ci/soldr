//! Invocation manifest for fetched-binary smoke probes (`--version`, `--help`,
//! `/?`). Only this module spells probe flags and per-tool invocation
//! protocols (soldr#936, soldr#3274, soldr#5519, soldr#5524).

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use soldr_core::core::{ChildEnvPolicy, CommandEnvExt as _, EnvKey, ManagedCommand, TargetTriple};

use crate::fetch::tools::ToolManifest;

/// Closed protocol classification for smoke-probing a fetched binary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbeProtocol {
    /// Standard executable accepting `--version` / `--help` directly.
    Standard,
    /// `cargo-llvm-cov` requires the `llvm-cov` subcommand prefix.
    CargoLlvmCov,
    /// `cargo-machete` switches argv protocol if `CARGO` is inherited.
    CargoMachete,
    /// `dylint-link` requires `RUSTUP_TOOLCHAIN` even for `--version` / help.
    DylintLink,
}

impl ProbeProtocol {
    /// Parse once from a fetched tool cache name at the edge.
    #[must_use]
    pub fn from_cache_name(cache_name: &str) -> Self {
        match cache_name {
            "cargo-llvm-cov" => Self::CargoLlvmCov,
            "cargo-machete" => Self::CargoMachete,
            "dylint-link" => Self::DylintLink,
            _ => Self::Standard,
        }
    }

    /// The `RUSTUP_TOOLCHAIN` identity required for probing this tool, if any.
    #[must_use]
    pub fn rustup_toolchain(self, target: &TargetTriple) -> Option<String> {
        match self {
            Self::DylintLink => Some(format!("nightly-{}", target.triple())),
            Self::Standard | Self::CargoLlvmCov | Self::CargoMachete => None,
        }
    }

    /// Second-chance help probe kind when `--version` exits non-zero.
    #[must_use]
    pub fn help_request(self) -> ProbeRequest {
        match self {
            Self::DylintLink => ProbeRequest::WindowsLinkerHelp,
            Self::Standard | Self::CargoLlvmCov | Self::CargoMachete => ProbeRequest::Help,
        }
    }
}

/// Closed set of smoke-probe operations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbeRequest {
    Version,
    Help,
    /// MSVC `link.exe` help switch forwarded by `dylint-link` on Windows (`/?`).
    WindowsLinkerHelp,
}

impl ProbeRequest {
    #[must_use]
    pub fn flag_str(self) -> &'static str {
        match self {
            Self::Version => "--version",
            Self::Help => "--help",
            Self::WindowsLinkerHelp => "/?",
        }
    }
}

pub(super) struct BinaryProbeManifest {
    binary_path: PathBuf,
    protocol: ProbeProtocol,
    target: TargetTriple,
    deadline: Duration,
}

impl BinaryProbeManifest {
    pub(super) fn new(
        binary_path: &Path,
        protocol: ProbeProtocol,
        target: TargetTriple,
        deadline: Duration,
    ) -> Self {
        Self {
            binary_path: binary_path.to_path_buf(),
            protocol,
            target,
            deadline,
        }
    }
}

impl ToolManifest for BinaryProbeManifest {
    type Request<'a> = ProbeRequest;

    fn deadline(&self) -> Duration {
        self.deadline
    }

    fn context(&self) -> &'static str {
        "fetched binary smoke probe"
    }

    fn render(&self, request: ProbeRequest) -> Command {
        let mut command =
            ManagedCommand::new(&self.binary_path, ChildEnvPolicy::Probe).into_command();
        command.stdin(Stdio::null());
        let flag = request.flag_str();
        match self.protocol {
            ProbeProtocol::CargoLlvmCov => {
                command.args(["llvm-cov", flag]);
            }
            ProbeProtocol::CargoMachete => {
                command.env_remove_key(EnvKey::Cargo).arg(flag);
            }
            ProbeProtocol::Standard | ProbeProtocol::DylintLink => {
                command.arg(flag);
            }
        }
        if let Some(toolchain) = self.protocol.rustup_toolchain(&self.target) {
            command.env_key(EnvKey::RustupToolchain, toolchain);
        }
        command
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary_probe_manifest_renders_each_protocol_deterministically() {
        let target = TargetTriple::X86_64_UNKNOWN_LINUX_GNU;
        let cov = BinaryProbeManifest::new(
            Path::new("/opt/soldr bin/cargo-llvm-cov"),
            ProbeProtocol::from_cache_name("cargo-llvm-cov"),
            target,
            Duration::from_secs(30),
        );
        let cov_cmd = cov.render(ProbeRequest::Version);
        assert_eq!(cov_cmd.get_program(), "/opt/soldr bin/cargo-llvm-cov");
        assert_eq!(
            cov_cmd.get_args().collect::<Vec<_>>(),
            vec!["llvm-cov", "--version"]
        );

        let machete = BinaryProbeManifest::new(
            Path::new("/opt/soldr/cargo-machete"),
            ProbeProtocol::from_cache_name("cargo-machete"),
            target,
            Duration::from_secs(30),
        );
        let machete_cmd = machete.render(ProbeRequest::Help);
        assert_eq!(machete_cmd.get_args().collect::<Vec<_>>(), vec!["--help"]);
        assert!(machete_cmd
            .get_envs()
            .any(|(k, v)| k == "CARGO" && v.is_none()));

        let dylint_link = BinaryProbeManifest::new(
            Path::new("/opt/soldr/dylint-link"),
            ProbeProtocol::from_cache_name("dylint-link"),
            target,
            Duration::from_secs(30),
        );
        let dl_cmd = dylint_link.render(ProbeRequest::WindowsLinkerHelp);
        assert_eq!(dl_cmd.get_args().collect::<Vec<_>>(), vec!["/?"]);
        assert!(dl_cmd.get_envs().any(|(k, v)| {
            k == "RUSTUP_TOOLCHAIN"
                && v == Some(std::ffi::OsStr::new("nightly-x86_64-unknown-linux-gnu"))
        }));
    }
}
