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
        let stdout = run_metadata_probe(&cargo, args, cwd).map_err(|err| err.to_string())?;
        let members =
            super::crates::parse_metadata(&String::from_utf8_lossy(&stdout), &self.snapshot.root)?;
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

pub(super) fn run_metadata_probe(
    cargo: &Path,
    args: &[String],
    cwd: &Path,
) -> Result<Vec<u8>, crate::core::SoldrError> {
    let (request, overlay) = metadata_probe_spec(cargo, args, cwd);
    let timeout = std::time::Duration::from_secs(60);
    let client =
        crate::core::tools::cargo::Cargo::with_options(crate::core::tools::cargo::CargoOptions {
            executable: crate::core::tools::cargo::CargoExecutable::Path(cargo),
            env_kind: crate::core::tools::cargo::CargoEnvKind::Probe {
                scrub_rustflags: true,
            },
            working_dir: Some(cwd),
            env_overlay: Some(&overlay),
            deadline: crate::core::tools::cargo::CargoDeadline::Custom(timeout),
            ..crate::core::tools::cargo::CargoOptions::default()
        });
    crate::cli_runtime::drive_sync_tool(
        client.metadata_raw(request),
        timeout.saturating_add(std::time::Duration::from_secs(5)),
    )
    .map_err(|err| crate::cli_runtime::wait_err("cargo metadata", err))?
    .map_err(|err| crate::cli_runtime::cargo_err("cargo metadata", err))
}

fn metadata_probe_spec(
    cargo: &Path,
    args: &[String],
    cwd: &Path,
) -> (
    crate::core::tools::cargo::MetadataRequest,
    crate::core::tools::ToolEnvOverlay,
) {
    let selector = super::crates::metadata_selector(args);
    let manifest_path = selector.windows(2).find_map(|pair| {
        (pair[0] == "--manifest-path").then(|| crate::core::NormalizedPath::new(&pair[1]))
    });
    let request = crate::core::tools::cargo::MetadataRequest {
        no_deps: true,
        offline: crate::core::tools::cargo::OfflinePolicy::Offline,
        manifest_path,
        ..crate::core::tools::cargo::MetadataRequest::default()
    };
    let mut overlay = crate::binaries::resolved_toolchain_home_env(cargo, Some(cwd));
    crate::toolchain_dir_name::carry_toolchain_into_env(&mut overlay, cwd);
    (request, overlay)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_probe_spec_renders_no_deps_offline_manifest() {
        let (request, _overlay) = metadata_probe_spec(
            Path::new("cargo"),
            &[
                "check".to_string(),
                "--manifest-path".to_string(),
                "sub/Cargo.toml".to_string(),
            ],
            Path::new("."),
        );
        let args: Vec<String> = crate::core::tools::cargo::Cargo::ambient()
            .rendered_args(crate::core::tools::cargo::CargoRequest::Metadata(request))
            .into_iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            vec![
                "metadata",
                "--no-deps",
                "--format-version",
                "1",
                "--offline",
                "--manifest-path",
                "sub/Cargo.toml",
            ]
        );
    }
}
