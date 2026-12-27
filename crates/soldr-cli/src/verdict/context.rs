//! One checkout's key-derivation context: the git snapshot, the workspace's
//! `[workspace.metadata.soldr.verdict]` configuration and the effective
//! adapters. Shared by the front-door gate and `soldr verdict`.

use std::collections::BTreeMap;
use std::path::Path;

use super::key::{self, Derivation, KeyRequest, Snapshot};
use super::profiles::{self, Match};

/// Everything needed to derive keys for one checkout.
pub struct Context {
    pub snapshot: Snapshot,
    pub config: profiles::WorkspaceConfig,
    pub profiles: Vec<profiles::Profile>,
}

impl Context {
    pub async fn discover(cwd: &Path) -> Result<Self, String> {
        let snapshot = Snapshot::discover(cwd).await?;
        let config = profiles::workspace_config(&super::workspace_root(cwd, &snapshot.root));
        let profiles = profiles::effective(&config);
        Ok(Self {
            snapshot,
            config,
            profiles,
        })
    }

    /// The adapter claiming `args`, if it is a pure check.
    #[expect(clippy::wildcard_enum_match_arm, reason = "baseline, soldr#5136")]
    pub fn profile_for(&self, args: &[String]) -> Option<&profiles::Profile> {
        match profiles::match_invocation(&self.profiles, args) {
            Match::Check(profile) => Some(profile),
            _ => None,
        }
    }

    /// Per-member keys for a workspace-wide `args` (soldr#3897), from
    /// `cargo metadata`. `Err` means: use the workspace key alone.
    pub fn derive_crates(
        &self,
        args: &[String],
        cwd: &Path,
    ) -> Result<std::collections::BTreeMap<String, String>, String> {
        let profile = self
            .profile_for(args)
            .ok_or_else(|| "not a pure check".to_string())?;
        if !profile.per_package || !super::crates::selects_workspace(args) {
            return Err("not a narrowable workspace run".into());
        }
        let cargo = crate::binaries::resolve_toolchain_binary("cargo")
            .map_err(|err| format!("cannot resolve cargo: {err}"))?;
        let mut command = metadata_command(&cargo, args, cwd);
        let output = crate::core::command_output_with_timeout_duration(
            &mut command,
            "verdict cargo metadata",
            std::time::Duration::from_secs(60),
        )
        .map_err(|err| err.to_string())?;
        if !output.status.success() {
            return Err("cargo metadata failed".into());
        }
        let members = super::crates::parse_metadata(
            &String::from_utf8_lossy(&output.stdout),
            &self.snapshot.root,
        )?;
        key::derive_crates(
            &KeyRequest {
                profile,
                config: &self.config,
                args,
                cwd,
                env: None,
            },
            &self.snapshot,
            &members,
        )
    }

    /// Derive the key for `args` run in `cwd`.
    pub fn derive(&self, args: &[String], cwd: &Path) -> Result<Derivation, String> {
        self.derive_with_env(args, cwd, None)
    }

    /// [`Self::derive`] under a recorded environment (`None`: this
    /// process's), so a re-key matches the step that ran the check.
    pub fn derive_with_env(
        &self,
        args: &[String],
        cwd: &Path,
        env: Option<&BTreeMap<String, String>>,
    ) -> Result<Derivation, String> {
        if self.config.enabled == Some(false) {
            return Err("disabled by [workspace.metadata.soldr.verdict] enabled = false".into());
        }
        let profile = match profiles::match_invocation(&self.profiles, args) {
            Match::Check(profile) => profile,
            Match::NotPure(_, reason) => return Err(reason),
            Match::Unknown => return Err("no adapter for this subcommand".into()),
        };
        key::derive(
            &KeyRequest {
                profile,
                config: &self.config,
                args,
                cwd,
                env,
            },
            &self.snapshot,
        )
    }
}

pub(super) fn metadata_command(cargo: &Path, args: &[String], cwd: &Path) -> std::process::Command {
    let selector = super::crates::metadata_selector(args);
    let manifest_path = selector.windows(2).find_map(|pair| {
        (pair[0] == "--manifest-path").then(|| std::path::PathBuf::from(&pair[1]))
    });
    let mut command =
        crate::core::tools::cargo::Cargo::with_options(crate::core::tools::cargo::CargoOptions {
            executable: crate::core::tools::cargo::CargoExecutable::Path(cargo),
            env_kind: crate::core::tools::cargo::CargoEnvKind::Probe {
                scrub_rustflags: true,
            },
            working_dir: Some(cwd),
            ..crate::core::tools::cargo::CargoOptions::default()
        })
        .render_request(crate::core::tools::cargo::CargoRequest::Metadata(
            crate::core::tools::cargo::MetadataRequest {
                no_deps: true,
                offline: crate::core::tools::cargo::OfflinePolicy::Offline,
                manifest_path: manifest_path.as_deref(),
                ..crate::core::tools::cargo::MetadataRequest::default()
            },
        ));
    crate::binaries::apply_resolved_toolchain_homes(&mut command, cargo);
    crate::toolchain_dir_name::carry_toolchain_into_probe(&mut command, cwd);
    command
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_command_scrubs_porcelain_rustflags_and_wrapper_mirror() {
        let cmd = metadata_command(Path::new("cargo"), &["check".to_string()], Path::new("."));
        let envs: std::collections::HashMap<_, _> = cmd
            .get_envs()
            .map(|(k, v)| (k.to_owned(), v.map(ToOwned::to_owned)))
            .collect();
        for key in [
            "SOLDR_PORCELAIN",
            "RUSTC_WRAPPER",
            "SOLDR_EFFECTIVE_RUSTC_WRAPPER",
            "RUSTC_WORKSPACE_WRAPPER",
            "CARGO_ENCODED_RUSTFLAGS",
            "RUSTFLAGS",
        ] {
            assert_eq!(envs.get(std::ffi::OsStr::new(key)), Some(&None));
        }
        assert_eq!(
            envs.get(std::ffi::OsStr::new("SOLDR_EFFECTIVE_RUSTC_WRAPPER_ORIGIN")),
            Some(&Some(std::ffi::OsString::from("disabled")))
        );
    }
}
