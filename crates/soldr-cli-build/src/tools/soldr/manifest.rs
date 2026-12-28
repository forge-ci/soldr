//! Sole invocation renderer for self-invoked `soldr` commands (soldr#5518).

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use soldr_core::core::{
    ChildEnvPolicy, CommandEnvExt as _, EnvKey, ManagedCommand, WrapperEnvAction,
};

use crate::tools::{TimeoutProfile, ToolManifest};

/// Whether a child `soldr` command enables compiler/build caching.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CacheMode {
    #[default]
    Enabled,
    Disabled,
}

/// Whether a child `soldr` command trusts inherited `SOLDR_*` environment variables.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum EnvTrust {
    #[default]
    Isolated,
    TrustInherited,
}

/// How a nested `soldr` child handles `RUSTC_WRAPPER` and its Soldr-owned mirror.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WrapperPolicy {
    #[default]
    RemoveOwned,
    Inherit,
}

/// Immutable options for a [`super::SoldrTool`] instance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SoldrOptions {
    pub binary: PathBuf,
    pub cwd: Option<PathBuf>,
    pub cache: CacheMode,
    pub env_trust: EnvTrust,
    pub timeout: TimeoutProfile,
}

impl SoldrOptions {
    pub fn new(binary: impl Into<PathBuf>) -> Self {
        Self {
            binary: binary.into(),
            cwd: None,
            cache: CacheMode::Enabled,
            env_trust: EnvTrust::Isolated,
            timeout: TimeoutProfile::WholeCommand,
        }
    }

    pub fn with_cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    pub fn with_cache(mut self, cache: CacheMode) -> Self {
        self.cache = cache;
        self
    }

    pub fn with_env_trust(mut self, env_trust: EnvTrust) -> Self {
        self.env_trust = env_trust;
        self
    }

    pub fn with_timeout(mut self, timeout: TimeoutProfile) -> Self {
        self.timeout = timeout;
        self
    }
}

/// Closed set of self-invoked `soldr` operations.
#[derive(Clone, Copy, Debug)]
pub enum SoldrRequest<'a> {
    /// `soldr --version` probe for global delegation.
    VersionProbe,
    /// Transparent binary delegation (`soldr <forwarded_args...>`).
    GlobalDelegate { forwarded_args: &'a [String] },
    /// Nested `soldr [--no-cache] [--trust-inherited-soldr-env] cargo <args...>`.
    CargoStep {
        args: &'a [String],
        preserve_dylint_scope: bool,
        inherit_process_group: bool,
        wrapper: WrapperPolicy,
    },
    /// Canonical format check (`soldr cargo fmt --all -- --check`).
    CargoFmtCheck,
    /// Metadata probe (`soldr --no-cache cargo metadata --format-version 1 --no-deps`).
    CargoMetadataNoDeps,
    /// Target SDK preparation (`soldr prepare --target <triple>`).
    PrepareTarget { target: &'a str },
    /// Detached background GC sweep (`soldr gc auto-sweep`).
    GcAutoSweep,
    /// `soldr ci-test` stage invocation (`soldr [--no-cache] [--trust-inherited-soldr-env] <stage_args...>`).
    CiTestStage { stage_args: &'a [String] },
}

pub(super) struct Manifest {
    options: SoldrOptions,
}

impl Manifest {
    pub(super) fn new(options: SoldrOptions) -> Self {
        Self { options }
    }

    pub(super) fn binary(&self) -> &Path {
        &self.options.binary
    }

    fn nested_managed(
        &self,
        preserve_dylint_scope: bool,
        inherit_process_group: bool,
        wrapper: WrapperEnvAction<'_>,
    ) -> ManagedCommand {
        ManagedCommand::new(
            &self.options.binary,
            ChildEnvPolicy::NestedSoldr {
                preserve_dylint_scope,
                inherit_process_group,
                wrapper,
            },
        )
    }

    fn append_front_door_flags(&self, managed: &mut ManagedCommand) {
        if self.options.cache == CacheMode::Disabled {
            managed.arg("--no-cache");
        }
        if self.options.env_trust == EnvTrust::TrustInherited {
            managed.arg("--trust-inherited-soldr-env");
        }
    }
}

impl ToolManifest for Manifest {
    type Request<'a> = SoldrRequest<'a>;

    fn deadline(&self) -> Duration {
        self.options.timeout.duration()
    }

    fn context(&self) -> &'static str {
        "soldr subprocess"
    }

    fn render(&self, request: SoldrRequest<'_>) -> Command {
        let mut cmd = match request {
            SoldrRequest::VersionProbe => {
                let mut managed = ManagedCommand::new(&self.options.binary, ChildEnvPolicy::Probe);
                managed
                    .arg("--version")
                    .env_key(EnvKey::SoldrGlobalDelegating, "1");
                managed.into_command()
            }
            SoldrRequest::GlobalDelegate { forwarded_args } => {
                let mut managed =
                    ManagedCommand::new(&self.options.binary, ChildEnvPolicy::GlobalDelegation);
                managed.args(forwarded_args);
                managed.into_command()
            }
            SoldrRequest::CargoStep {
                args,
                preserve_dylint_scope,
                inherit_process_group,
                wrapper,
            } => {
                let wrapper_action = match wrapper {
                    WrapperPolicy::RemoveOwned => WrapperEnvAction::RemoveOwned,
                    WrapperPolicy::Inherit => WrapperEnvAction::Inherit,
                };
                let mut managed = self.nested_managed(
                    preserve_dylint_scope,
                    inherit_process_group,
                    wrapper_action,
                );
                self.append_front_door_flags(&mut managed);
                managed.arg("cargo").args(args);
                managed.into_command()
            }
            SoldrRequest::CargoFmtCheck => {
                let mut managed = self.nested_managed(false, false, WrapperEnvAction::RemoveOwned);
                managed.args(["cargo", "fmt", "--all", "--", "--check"]);
                managed.into_command()
            }
            SoldrRequest::CargoMetadataNoDeps => {
                let mut managed = self.nested_managed(false, false, WrapperEnvAction::RemoveOwned);
                managed.args([
                    "--no-cache",
                    "cargo",
                    "metadata",
                    "--format-version",
                    "1",
                    "--no-deps",
                ]);
                managed.into_command()
            }
            SoldrRequest::PrepareTarget { target } => {
                let mut managed = self.nested_managed(false, false, WrapperEnvAction::Inherit);
                managed.args(["prepare", "--target", target]);
                managed.into_command()
            }
            SoldrRequest::GcAutoSweep => {
                let mut managed = self.nested_managed(false, false, WrapperEnvAction::RemoveOwned);
                managed.args(["gc", "auto-sweep"]);
                let mut cmd = managed.into_command();
                cmd.env_key(EnvKey::SoldrArgv0Shim, "soldr");
                cmd
            }
            SoldrRequest::CiTestStage { stage_args } => {
                let mut managed = self.nested_managed(true, false, WrapperEnvAction::Inherit);
                self.append_front_door_flags(&mut managed);
                managed.args(stage_args);
                managed.into_command()
            }
        };
        if let Some(cwd) = &self.options.cwd {
            cmd.current_dir(cwd);
        }
        cmd
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_probe_scrubs_porcelain_and_sets_delegation_guard() {
        let manifest = Manifest::new(
            SoldrOptions::new("/usr/local/bin/soldr").with_timeout(TimeoutProfile::Probe),
        );
        let cmd = manifest.render(SoldrRequest::VersionProbe);
        assert_eq!(cmd.get_program(), "/usr/local/bin/soldr");
        assert!(cmd.get_args().eq(["--version"]));
        let envs: std::collections::HashMap<_, _> = cmd.get_envs().collect();
        assert_eq!(
            envs.get(std::ffi::OsStr::new("SOLDR_GLOBAL_DELEGATING")),
            Some(&Some(std::ffi::OsStr::new("1")))
        );
        assert_eq!(
            envs.get(std::ffi::OsStr::new("SOLDR_PORCELAIN")),
            Some(&None)
        );
    }

    #[test]
    fn cargo_step_respects_cache_env_trust_and_dylint_scope() {
        let manifest = Manifest::new(
            SoldrOptions::new("/bin/soldr")
                .with_cache(CacheMode::Disabled)
                .with_env_trust(EnvTrust::TrustInherited),
        );
        let args = vec!["clippy".to_owned(), "--workspace".to_owned()];
        let cmd = manifest.render(SoldrRequest::CargoStep {
            args: &args,
            preserve_dylint_scope: false,
            inherit_process_group: true,
            wrapper: WrapperPolicy::RemoveOwned,
        });
        assert!(cmd.get_args().eq([
            "--no-cache",
            "--trust-inherited-soldr-env",
            "cargo",
            "clippy",
            "--workspace"
        ]));
        let envs: std::collections::HashMap<_, _> = cmd.get_envs().collect();
        assert_eq!(
            envs.get(std::ffi::OsStr::new("SOLDR_DYLINT_TOOLCHAIN")),
            Some(&None)
        );
        assert_eq!(
            envs.get(std::ffi::OsStr::new("SOLDR_INTERNAL_INHERIT_PROCESS_GROUP")),
            Some(&Some(std::ffi::OsStr::new("1")))
        );
    }

    #[test]
    fn gc_auto_sweep_sets_argv0_shim_and_self_spawn_edge() {
        let manifest = Manifest::new(SoldrOptions::new("/shims/cargo"));
        let cmd = manifest.render(SoldrRequest::GcAutoSweep);
        assert!(cmd.get_args().eq(["gc", "auto-sweep"]));
        let envs: std::collections::HashMap<_, _> = cmd.get_envs().collect();
        assert_eq!(
            envs.get(std::ffi::OsStr::new("SOLDR_ARGV0_SHIM")),
            Some(&Some(std::ffi::OsStr::new("soldr")))
        );
        assert_eq!(
            envs.get(std::ffi::OsStr::new("SOLDR_INTERNAL_SELF_SPAWN_EDGE")),
            Some(&Some(std::ffi::OsStr::new("1")))
        );
    }

    #[test]
    fn cargo_fmt_check_and_prepare_target_render_exact_argv() {
        let manifest = Manifest::new(SoldrOptions::new("soldr"));
        let fmt = manifest.render(SoldrRequest::CargoFmtCheck);
        assert!(fmt
            .get_args()
            .eq(["cargo", "fmt", "--all", "--", "--check"]));
        let prep = manifest.render(SoldrRequest::PrepareTarget {
            target: "aarch64-unknown-linux-gnu",
        });
        assert!(prep
            .get_args()
            .eq(["prepare", "--target", "aarch64-unknown-linux-gnu"]));
    }

    #[test]
    fn soldr_manifest_preserves_spaced_and_leading_dash_binary_and_cwd() {
        let manifest = Manifest::new(
            SoldrOptions::new("/opt/dir with spaces/-soldr").with_cwd("/tmp/ws with spaces/-repo"),
        );
        let cmd = manifest.render(SoldrRequest::CargoMetadataNoDeps);
        assert_eq!(cmd.get_program(), "/opt/dir with spaces/-soldr");
        assert_eq!(
            cmd.get_current_dir(),
            Some(Path::new("/tmp/ws with spaces/-repo"))
        );
        assert!(cmd.get_args().eq([
            "--no-cache",
            "cargo",
            "metadata",
            "--format-version",
            "1",
            "--no-deps",
        ]));
    }
}
