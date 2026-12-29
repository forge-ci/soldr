//! Sole invocation renderer for `prooft` attestation verification and emission
//! (soldr#5518, soldr#5524).
//!
//! Read-only probes (`ProoftProbeRequest`) and signing/mutating emission
//! (`ProoftEmitRequest`) are separate types so callers can never invoke
//! emission through a probe boundary.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use soldr_core::core::{ChildEnvPolicy, ManagedCommand};

use crate::tools::{ExactPin, OfflinePolicy, TimeoutProfile, ToolManifest};

/// How `prooft` is launched: directly on PATH / absolute path, or via pinned `uv`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProoftLaunch {
    Direct(PathBuf),
    ViaUv {
        uv_binary: PathBuf,
        pin: ExactPin,
        offline: OfflinePolicy,
    },
}

/// Immutable options for a [`super::ProoftTool`] instance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProoftOptions {
    pub launch: ProoftLaunch,
    pub cwd: PathBuf,
    pub timeout: TimeoutProfile,
}

impl ProoftOptions {
    pub fn direct(binary: impl Into<PathBuf>, cwd: impl Into<PathBuf>) -> Self {
        Self {
            launch: ProoftLaunch::Direct(binary.into()),
            cwd: cwd.into(),
            timeout: TimeoutProfile::WholeCommand,
        }
    }

    pub fn via_uv(
        uv_binary: impl Into<PathBuf>,
        pin: ExactPin,
        offline: OfflinePolicy,
        cwd: impl Into<PathBuf>,
    ) -> Self {
        Self {
            launch: ProoftLaunch::ViaUv {
                uv_binary: uv_binary.into(),
                pin,
                offline,
            },
            cwd: cwd.into(),
            timeout: TimeoutProfile::WholeCommand,
        }
    }

    pub fn with_timeout(mut self, timeout: TimeoutProfile) -> Self {
        self.timeout = timeout;
        self
    }
}

/// Read-only `prooft` operations (never sign or mutate repository state).
#[derive(Clone, Copy, Debug)]
pub enum ProoftProbeRequest<'a> {
    Version,
    Verify {
        proof_path: &'a Path,
        expected_tree: Option<&'a str>,
        policy_path: Option<&'a Path>,
    },
    Inspect {
        proof_path: &'a Path,
    },
}

/// Explicit mutating/signing `prooft` emission request, separated from probes.
#[derive(Clone, Copy, Debug)]
pub struct ProoftEmitRequest<'a> {
    pub report_path: &'a Path,
    pub out_path: &'a Path,
    pub lane: &'a str,
    pub commit_tree: &'a str,
    pub dry_run: bool,
}

pub(super) enum ManifestRequest<'a> {
    Probe(ProoftProbeRequest<'a>),
    Emit(ProoftEmitRequest<'a>),
}

pub(super) struct Manifest {
    options: ProoftOptions,
}

impl Manifest {
    pub(super) fn new(options: ProoftOptions) -> Self {
        Self { options }
    }
}

impl ToolManifest for Manifest {
    type Request<'a> = ManifestRequest<'a>;

    fn deadline(&self) -> Duration {
        self.options.timeout.duration()
    }

    fn context(&self) -> &'static str {
        "prooft"
    }

    fn render(&self, request: ManifestRequest<'_>) -> Command {
        let mut managed = match &self.options.launch {
            ProoftLaunch::Direct(binary) => ManagedCommand::new(binary, ChildEnvPolicy::Probe),
            ProoftLaunch::ViaUv {
                uv_binary,
                pin,
                offline,
            } => {
                let mut cmd = ManagedCommand::new(uv_binary, ChildEnvPolicy::Probe);
                if *offline == OfflinePolicy::Offline {
                    cmd.arg("--offline");
                }
                cmd.args(["--no-config", "tool", "run", "--isolated", "--from"])
                    .arg(pin.requirement_spec())
                    .arg("prooft");
                cmd
            }
        };
        managed.current_dir(&self.options.cwd);

        match request {
            ManifestRequest::Probe(ProoftProbeRequest::Version) => {
                managed.arg("--version");
            }
            ManifestRequest::Probe(ProoftProbeRequest::Verify {
                proof_path,
                expected_tree,
                policy_path,
            }) => {
                managed
                    .args(["verify", "--format", "json", "--proof"])
                    .arg(proof_path);
                if let Some(tree) = expected_tree {
                    managed.arg("--tree").arg(tree);
                }
                if let Some(policy) = policy_path {
                    managed.arg("--policy").arg(policy);
                }
            }
            ManifestRequest::Probe(ProoftProbeRequest::Inspect { proof_path }) => {
                managed
                    .args(["inspect", "--format", "json", "--proof"])
                    .arg(proof_path);
            }
            ManifestRequest::Emit(emit) => {
                managed
                    .args(["emit", "--format", "json", "--report"])
                    .arg(emit.report_path)
                    .arg("--out")
                    .arg(emit.out_path)
                    .arg("--lane")
                    .arg(emit.lane)
                    .arg("--tree")
                    .arg(emit.commit_tree);
                if emit.dry_run {
                    managed.arg("--dry-run");
                }
            }
        }
        managed.into_command()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn via_uv_offline_verify_renders_pinned_offline_argv() {
        let pin = ExactPin::parse_version("prooft", "0.4.2").expect("pin");
        let manifest = Manifest::new(ProoftOptions::via_uv(
            "uv",
            pin,
            OfflinePolicy::Offline,
            "/repo",
        ));
        let cmd = manifest.render(ManifestRequest::Probe(ProoftProbeRequest::Verify {
            proof_path: Path::new("/repo/proof.json"),
            expected_tree: Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
            policy_path: Some(Path::new("/repo/local-gate.toml")),
        }));
        assert_eq!(cmd.get_program(), "uv");
        assert_eq!(cmd.get_current_dir(), Some(Path::new("/repo")));
        assert!(cmd.get_args().eq([
            "--offline",
            "--no-config",
            "tool",
            "run",
            "--isolated",
            "--from",
            "prooft==0.4.2",
            "prooft",
            "verify",
            "--format",
            "json",
            "--proof",
            "/repo/proof.json",
            "--tree",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "--policy",
            "/repo/local-gate.toml",
        ]));
    }

    #[test]
    fn emit_dry_run_vs_live_distinguish_dry_run_flag() {
        let manifest = Manifest::new(ProoftOptions::direct("prooft", "/repo"));
        let dry = manifest.render(ManifestRequest::Emit(ProoftEmitRequest {
            report_path: Path::new("/repo/report.json"),
            out_path: Path::new("/repo/proof.json"),
            lane: "lint",
            commit_tree: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            dry_run: true,
        }));
        assert!(dry.get_args().eq([
            "emit",
            "--format",
            "json",
            "--report",
            "/repo/report.json",
            "--out",
            "/repo/proof.json",
            "--lane",
            "lint",
            "--tree",
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "--dry-run",
        ]));

        let live = manifest.render(ManifestRequest::Emit(ProoftEmitRequest {
            report_path: Path::new("/repo/report.json"),
            out_path: Path::new("/repo/proof.json"),
            lane: "lint",
            commit_tree: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            dry_run: false,
        }));
        assert!(!live.get_args().any(|arg| arg == "--dry-run"));
    }

    #[test]
    fn prooft_preserves_spaced_and_leading_dash_paths() {
        let manifest = Manifest::new(ProoftOptions::direct(
            "/opt/my tools/prooft",
            "/tmp/repo with spaces/-ws",
        ));
        let cmd = manifest.render(ManifestRequest::Probe(ProoftProbeRequest::Inspect {
            proof_path: Path::new("/tmp/repo with spaces/-proof.json"),
        }));
        assert_eq!(cmd.get_program(), "/opt/my tools/prooft");
        assert_eq!(
            cmd.get_current_dir(),
            Some(Path::new("/tmp/repo with spaces/-ws"))
        );
        assert!(cmd.get_args().eq([
            "inspect",
            "--format",
            "json",
            "--proof",
            "/tmp/repo with spaces/-proof.json",
        ]));
    }
}
