//! Policy-enforced child command construction (`ManagedCommand`; soldr#5133).
//!
//! Constructing a raw `std::process::Command::new` silently inherits ambient
//! process variables (`SOLDR_PORCELAIN`, `RUSTC_WRAPPER` + its mirror
//! `SOLDR_EFFECTIVE_RUSTC_WRAPPER*`, `RUSTC_WORKSPACE_WRAPPER`,
//! `SOLDR_CACHE_LIFECYCLE`, `MAKEFLAGS`/`CARGO_MAKEFLAGS`, and Dylint scope
//! variables) and omits Windows console suppression.
//!
//! [`ManagedCommand::new`] requires every call site to declare its
//! [`ChildEnvPolicy`] up front so the right environment invariants are
//! applied unconditionally at construction time.

use std::ffi::OsStr;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use crate::core::rustup_home_lock::RustupHomeGuard;
use crate::core::wrapper_identity::{
    remove_owned_rustc_wrapper, set_owned_rustc_wrapper, WrapperOrigin,
};
use crate::core::{
    command_output_with_timeout, command_output_with_timeout_duration,
    suppress_windows_console_window, CommandEnvExt as _, EnvKey, SoldrError,
};

/// How a child command handles `RUSTC_WRAPPER` and its Soldr-owned mirror
/// (`SOLDR_EFFECTIVE_RUSTC_WRAPPER` + `SOLDR_EFFECTIVE_RUSTC_WRAPPER_ORIGIN`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WrapperEnvAction<'a> {
    /// Set `RUSTC_WRAPPER` and its mirror together from the same bytes.
    SetOwned {
        wrapper: &'a OsStr,
        origin: WrapperOrigin,
    },
    /// Clear `RUSTC_WRAPPER`, its mirror, and `RUSTC_WORKSPACE_WRAPPER`
    /// together, recording `disabled` as the origin so a child Soldr never
    /// mistakes removal for mid-build drift.
    RemoveOwned,
    /// Explicitly leave the caller's wrapper environment untouched.
    Inherit,
}

impl WrapperEnvAction<'_> {
    fn apply(self, command: &mut Command) {
        match self {
            Self::SetOwned { wrapper, origin } => {
                debug_assert_ne!(
                    origin,
                    WrapperOrigin::Disabled,
                    "SetOwned must not pair a wrapper path with WrapperOrigin::Disabled"
                );
                set_owned_rustc_wrapper(command, wrapper, origin);
            }
            Self::RemoveOwned => {
                remove_owned_rustc_wrapper(command);
                command.env_remove_key(EnvKey::RustcWorkspaceWrapper);
            }
            Self::Inherit => {}
        }
    }
}

/// Mandatory child-process environment policy for [`ManagedCommand::new`].
#[derive(Debug)]
pub enum ChildEnvPolicy<'a> {
    /// Observational host, toolchain, or metadata probe:
    /// - scrubs `SOLDR_PORCELAIN`
    /// - removes `RUSTC_WRAPPER` + `SOLDR_EFFECTIVE_RUSTC_WRAPPER*` mirror
    ///   and `RUSTC_WORKSPACE_WRAPPER`
    /// - scrubs `SOLDR_CACHE_LIFECYCLE` and `SOLDR_CACHE_SHUTDOWN_TIMEOUT_SECS`
    /// - scrubs `MAKEFLAGS` and `CARGO_MAKEFLAGS`
    /// - suppresses Windows console windows
    Probe,
    /// Nested `soldr` sub-invocation:
    /// - sets `SOLDR_INTERNAL_SELF_SPAWN_EDGE=1`
    /// - scrubs `SOLDR_PORCELAIN`
    /// - applies `wrapper` (`SetOwned` | `RemoveOwned` | `Inherit`)
    /// - scrubs `SOLDR_DYLINT_*` scope vars unless `preserve_dylint_scope` is true
    /// - sets `SOLDR_INTERNAL_INHERIT_PROCESS_GROUP=1` when `inherit_process_group` is true
    /// - suppresses Windows console windows
    NestedSoldr {
        preserve_dylint_scope: bool,
        inherit_process_group: bool,
        wrapper: WrapperEnvAction<'a>,
    },
    /// Child Cargo or build-tool invocation:
    /// - scrubs `SOLDR_PORCELAIN`
    /// - applies `wrapper` (`SetOwned` | `RemoveOwned` | `Inherit`)
    /// - optionally scrubs `SOLDR_CACHE_LIFECYCLE` and
    ///   `SOLDR_CACHE_SHUTDOWN_TIMEOUT_SECS`
    /// - suppresses Windows console windows
    ChildCargo {
        wrapper: WrapperEnvAction<'a>,
        scrub_cache_lifecycle: bool,
    },
    /// Mutating `rustup` invocation holding the exclusive [`RustupHomeGuard`]:
    /// - pins `RUSTUP_HOME = home_lock.home()`
    /// - optionally pins `CARGO_HOME`
    /// - scrubs `SOLDR_PORCELAIN`, `RUSTC_WRAPPER` + mirror, and
    ///   `RUSTC_WORKSPACE_WRAPPER`
    /// - suppresses Windows console windows
    RustupMutation {
        home_lock: &'a RustupHomeGuard,
        cargo_home: Option<&'a Path>,
    },
    /// Transparent binary delegation to a newer global `soldr` binary:
    /// - sets `SOLDR_GLOBAL_DELEGATING=1` to prevent delegation loops
    /// - preserves caller environment intentionally (porcelain, wrappers, etc.)
    /// - suppresses Windows console windows
    GlobalDelegation,
    /// Reviewed transparent passthrough (e.g. multicall shims, linkers/compilers,
    /// `soldr exec`, Cargo front-door, broker daemon, remote test harnesses)
    /// constructed through `core::tools::passthrough`:
    /// - preserves caller environment intentionally
    /// - suppresses Windows console windows (`CREATE_NO_WINDOW`)
    Passthrough,
}

/// A [`std::process::Command`] constructed with an explicit [`ChildEnvPolicy`].
#[must_use = "ManagedCommand does nothing until executed or converted with into_command()"]
pub struct ManagedCommand(Command);

impl ManagedCommand {
    /// Construct a new command and apply `policy` unconditionally.
    pub fn new(program: impl AsRef<OsStr>, policy: ChildEnvPolicy<'_>) -> Self {
        let mut command = Command::new(program);
        apply_policy(&mut command, policy);
        Self(command)
    }

    pub fn arg(&mut self, arg: impl AsRef<OsStr>) -> &mut Self {
        self.0.arg(arg);
        self
    }

    pub fn args<I, S>(&mut self, args: I) -> &mut Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.0.args(args);
        self
    }

    pub fn current_dir(&mut self, dir: impl AsRef<Path>) -> &mut Self {
        self.0.current_dir(dir);
        self
    }

    pub fn env_key(&mut self, key: EnvKey, value: impl AsRef<OsStr>) -> &mut Self {
        self.0.env_key(key, value);
        self
    }

    pub fn env_remove_key(&mut self, key: EnvKey) -> &mut Self {
        self.0.env_remove_key(key);
        self
    }

    pub fn stdin(&mut self, cfg: impl Into<Stdio>) -> &mut Self {
        self.0.stdin(cfg);
        self
    }

    pub fn stdout(&mut self, cfg: impl Into<Stdio>) -> &mut Self {
        self.0.stdout(cfg);
        self
    }

    pub fn stderr(&mut self, cfg: impl Into<Stdio>) -> &mut Self {
        self.0.stderr(cfg);
        self
    }

    pub fn as_command(&self) -> &Command {
        &self.0
    }

    pub fn as_command_mut(&mut self) -> &mut Command {
        &mut self.0
    }

    pub fn into_command(self) -> Command {
        self.0
    }

    pub fn output_with_timeout(&mut self, context: &str) -> Result<Output, SoldrError> {
        command_output_with_timeout(&mut self.0, context)
    }

    pub fn output_with_timeout_duration(
        &mut self,
        context: &str,
        timeout: Duration,
    ) -> Result<Output, SoldrError> {
        command_output_with_timeout_duration(&mut self.0, context, timeout)
    }
}

fn apply_policy(command: &mut Command, policy: ChildEnvPolicy<'_>) {
    match policy {
        ChildEnvPolicy::Probe => {
            command.env_remove_key(EnvKey::SoldrPorcelain);
            WrapperEnvAction::RemoveOwned.apply(command);
            scrub_cache_lifecycle(command);
            command
                .env_remove_key(EnvKey::Makeflags)
                .env_remove_key(EnvKey::CargoMakeflags);
            suppress_windows_console_window(command);
        }
        ChildEnvPolicy::NestedSoldr {
            preserve_dylint_scope,
            inherit_process_group,
            wrapper,
        } => {
            command
                .env_key(EnvKey::SoldrInternalSelfSpawnEdge, "1")
                .env_remove_key(EnvKey::SoldrPorcelain);
            wrapper.apply(command);
            if !preserve_dylint_scope {
                command
                    .env_remove_key(EnvKey::SoldrDylintToolchain)
                    .env_remove_key(EnvKey::SoldrDylintPreparedIdentity)
                    .env_remove_key(EnvKey::SoldrDylintCacheIdentity);
            }
            if inherit_process_group {
                command.env_key(EnvKey::SoldrInternalInheritProcessGroup, "1");
            } else {
                command.env_remove_key(EnvKey::SoldrInternalInheritProcessGroup);
            }
            suppress_windows_console_window(command);
        }
        ChildEnvPolicy::ChildCargo {
            wrapper,
            scrub_cache_lifecycle: should_scrub_lifecycle,
        } => {
            command.env_remove_key(EnvKey::SoldrPorcelain);
            wrapper.apply(command);
            if should_scrub_lifecycle {
                scrub_cache_lifecycle(command);
            }
            suppress_windows_console_window(command);
        }
        ChildEnvPolicy::RustupMutation {
            home_lock,
            cargo_home,
        } => {
            command.env_key(EnvKey::RustupHome, home_lock.home());
            if let Some(cargo_home) = cargo_home {
                command.env_key(EnvKey::CargoHome, cargo_home);
            }
            command.env_remove_key(EnvKey::SoldrPorcelain);
            WrapperEnvAction::RemoveOwned.apply(command);
            suppress_windows_console_window(command);
        }
        ChildEnvPolicy::GlobalDelegation => {
            command.env_key(EnvKey::SoldrGlobalDelegating, "1");
            suppress_windows_console_window(command);
        }
        ChildEnvPolicy::Passthrough => {
            suppress_windows_console_window(command);
        }
    }
}

fn scrub_cache_lifecycle(command: &mut Command) {
    command
        .env_remove_key(EnvKey::SoldrCacheLifecycle)
        .env_remove_key(EnvKey::SoldrCacheShutdownTimeoutSecs);
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::ffi::{OsStr, OsString};

    use super::*;

    fn env_map(command: &ManagedCommand) -> HashMap<OsString, Option<OsString>> {
        command
            .as_command()
            .get_envs()
            .map(|(k, v)| (k.to_owned(), v.map(ToOwned::to_owned)))
            .collect()
    }

    #[test]
    fn probe_policy_scrubs_porcelain_wrapper_mirror_lifecycle_and_makeflags() {
        let cmd = ManagedCommand::new("rustc", ChildEnvPolicy::Probe);
        let envs = env_map(&cmd);
        for removed in [
            "SOLDR_PORCELAIN",
            "RUSTC_WRAPPER",
            "SOLDR_EFFECTIVE_RUSTC_WRAPPER",
            "RUSTC_WORKSPACE_WRAPPER",
            "SOLDR_CACHE_LIFECYCLE",
            "SOLDR_CACHE_SHUTDOWN_TIMEOUT_SECS",
            "MAKEFLAGS",
            "CARGO_MAKEFLAGS",
        ] {
            assert_eq!(
                envs.get(OsStr::new(removed)),
                Some(&None),
                "Probe must scrub {removed}"
            );
        }
        assert_eq!(
            envs.get(OsStr::new("SOLDR_EFFECTIVE_RUSTC_WRAPPER_ORIGIN")),
            Some(&Some(OsString::from("disabled")))
        );
    }

    #[test]
    fn nested_soldr_policy_sets_edge_scrubs_porcelain_and_controls_dylint_scope() {
        let scrubbed = ManagedCommand::new(
            "soldr",
            ChildEnvPolicy::NestedSoldr {
                preserve_dylint_scope: false,
                inherit_process_group: true,
                wrapper: WrapperEnvAction::RemoveOwned,
            },
        );
        let envs = env_map(&scrubbed);
        assert_eq!(
            envs.get(OsStr::new("SOLDR_INTERNAL_SELF_SPAWN_EDGE")),
            Some(&Some(OsString::from("1")))
        );
        assert_eq!(
            envs.get(OsStr::new("SOLDR_INTERNAL_INHERIT_PROCESS_GROUP")),
            Some(&Some(OsString::from("1")))
        );
        for removed in [
            "SOLDR_PORCELAIN",
            "RUSTC_WRAPPER",
            "SOLDR_EFFECTIVE_RUSTC_WRAPPER",
            "RUSTC_WORKSPACE_WRAPPER",
            "SOLDR_DYLINT_TOOLCHAIN",
            "SOLDR_DYLINT_PREPARED_IDENTITY",
            "SOLDR_DYLINT_CACHE_IDENTITY",
        ] {
            assert_eq!(envs.get(OsStr::new(removed)), Some(&None));
        }

        let preserved = ManagedCommand::new(
            "soldr",
            ChildEnvPolicy::NestedSoldr {
                preserve_dylint_scope: true,
                inherit_process_group: false,
                wrapper: WrapperEnvAction::Inherit,
            },
        );
        let p_envs = env_map(&preserved);
        assert!(!p_envs.contains_key(OsStr::new("SOLDR_DYLINT_TOOLCHAIN")));
        assert_eq!(
            p_envs.get(OsStr::new("SOLDR_INTERNAL_INHERIT_PROCESS_GROUP")),
            Some(&None)
        );
        assert!(!p_envs.contains_key(OsStr::new("RUSTC_WRAPPER")));
        assert_eq!(p_envs.get(OsStr::new("SOLDR_PORCELAIN")), Some(&None));
    }

    #[test]
    fn child_cargo_policy_sets_owned_wrapper_and_scrubs_lifecycle() {
        let cmd = ManagedCommand::new(
            "cargo",
            ChildEnvPolicy::ChildCargo {
                wrapper: WrapperEnvAction::SetOwned {
                    wrapper: OsStr::new("/shim/rustc"),
                    origin: WrapperOrigin::SoldrManaged,
                },
                scrub_cache_lifecycle: true,
            },
        );
        let envs = env_map(&cmd);
        assert_eq!(
            envs.get(OsStr::new("RUSTC_WRAPPER")),
            Some(&Some(OsString::from("/shim/rustc")))
        );
        assert_eq!(
            envs.get(OsStr::new("SOLDR_EFFECTIVE_RUSTC_WRAPPER")),
            Some(&Some(OsString::from("/shim/rustc")))
        );
        assert_eq!(
            envs.get(OsStr::new("SOLDR_EFFECTIVE_RUSTC_WRAPPER_ORIGIN")),
            Some(&Some(OsString::from("soldr-managed")))
        );
        assert_eq!(envs.get(OsStr::new("SOLDR_PORCELAIN")), Some(&None));
        assert_eq!(envs.get(OsStr::new("SOLDR_CACHE_LIFECYCLE")), Some(&None));
    }

    #[test]
    fn rustup_mutation_policy_pins_locked_home_and_scrubs_wrapper() {
        let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let rustup_home = tmp.path().join("rustup");
        let cargo_home = tmp.path().join("cargo");
        crate::core::rustup_home_lock::with_rustup_home_lock::<(), SoldrError, _>(
            &rustup_home,
            "test",
            |guard| {
                let cmd = ManagedCommand::new(
                    "rustup",
                    ChildEnvPolicy::RustupMutation {
                        home_lock: guard,
                        cargo_home: Some(&cargo_home),
                    },
                );
                let envs = env_map(&cmd);
                assert_eq!(
                    envs.get(OsStr::new("RUSTUP_HOME")),
                    Some(&Some(guard.home().as_os_str().to_owned()))
                );
                assert_eq!(
                    envs.get(OsStr::new("CARGO_HOME")),
                    Some(&Some(cargo_home.clone().into_os_string()))
                );
                assert_eq!(envs.get(OsStr::new("RUSTC_WRAPPER")), Some(&None));
                assert_eq!(
                    envs.get(OsStr::new("SOLDR_EFFECTIVE_RUSTC_WRAPPER")),
                    Some(&None)
                );
                assert_eq!(envs.get(OsStr::new("SOLDR_PORCELAIN")), Some(&None));
                Ok(())
            },
        )
        .expect("acquire rustup lock");
    }

    #[test]
    fn passthrough_policy_preserves_caller_env_without_mutations() {
        let cmd = ManagedCommand::new("clang", ChildEnvPolicy::Passthrough);
        let envs = env_map(&cmd);
        assert!(
            envs.is_empty(),
            "Passthrough must not inject or scrub caller env vars: {envs:?}"
        );
    }
}
