//! Invocation manifest for `rustup-init` non-interactive bootstrap
//! (soldr#5519, soldr#5524).

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use soldr_core::core::{ChildEnvPolicy, EnvKey, ManagedCommand};

use crate::fetch::tools::ToolManifest;

/// Profile passed to `rustup-init --profile`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RustupInstallProfile {
    #[default]
    Minimal,
    Default,
}

impl RustupInstallProfile {
    fn as_flag_value(self) -> &'static str {
        match self {
            Self::Minimal => "minimal",
            Self::Default => "default",
        }
    }
}

/// Default toolchain policy passed to `rustup-init --default-toolchain`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DefaultToolchainPolicy {
    #[default]
    None,
    Stable,
}

impl DefaultToolchainPolicy {
    fn as_flag_value(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Stable => "stable",
        }
    }
}

/// Whether `rustup-init` may edit the user's shell profile.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PathModification {
    #[default]
    Disabled,
    Enabled,
}

/// Immutable options for [`RustupInitManifest`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RustupInitOptions {
    pub cargo_home: PathBuf,
    pub rustup_home: PathBuf,
    pub profile: RustupInstallProfile,
    pub default_toolchain: DefaultToolchainPolicy,
    pub modify_path: PathModification,
}

pub(super) enum RustupInitRequest {
    InstallNonInteractive,
}

pub(super) struct RustupInitManifest {
    installer: PathBuf,
    options: RustupInitOptions,
}

impl RustupInitManifest {
    pub(super) fn new(installer: &Path, options: RustupInitOptions) -> Self {
        Self {
            installer: installer.to_path_buf(),
            options,
        }
    }
}

impl ToolManifest for RustupInitManifest {
    type Request<'a> = RustupInitRequest;

    fn deadline(&self) -> Duration {
        crate::platform::wait::LONG_CHILD
    }

    fn context(&self) -> &'static str {
        "rustup-init bootstrap"
    }

    fn render(&self, request: RustupInitRequest) -> Command {
        let mut command = ManagedCommand::new(&self.installer, ChildEnvPolicy::Probe);
        match request {
            RustupInitRequest::InstallNonInteractive => {
                command.arg("-y");
                if self.options.modify_path == PathModification::Disabled {
                    command.arg("--no-modify-path");
                }
                command.args([
                    "--default-toolchain",
                    self.options.default_toolchain.as_flag_value(),
                    "--profile",
                    self.options.profile.as_flag_value(),
                ]);
                command.env_key(EnvKey::CargoHome, &self.options.cargo_home);
                command.env_key(EnvKey::RustupHome, &self.options.rustup_home);
            }
        }
        command.into_command()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rustup_init_manifest_renders_minimal_non_interactive_install_with_scoped_homes() {
        let manifest = RustupInitManifest::new(
            Path::new("/tmp/soldr cache/rustup-init"),
            RustupInitOptions {
                cargo_home: PathBuf::from("/tmp/soldr root/cargo"),
                rustup_home: PathBuf::from("/tmp/soldr root/rustup"),
                profile: RustupInstallProfile::Minimal,
                default_toolchain: DefaultToolchainPolicy::None,
                modify_path: PathModification::Disabled,
            },
        );
        let cmd = manifest.render(RustupInitRequest::InstallNonInteractive);
        assert_eq!(cmd.get_program(), "/tmp/soldr cache/rustup-init");
        assert_eq!(
            cmd.get_args().collect::<Vec<_>>(),
            vec![
                "-y",
                "--no-modify-path",
                "--default-toolchain",
                "none",
                "--profile",
                "minimal",
            ]
        );
        assert!(cmd.get_envs().any(|(k, v)| {
            k == "CARGO_HOME" && v == Some(std::ffi::OsStr::new("/tmp/soldr root/cargo"))
        }));
        assert!(cmd.get_envs().any(|(k, v)| {
            k == "RUSTUP_HOME" && v == Some(std::ffi::OsStr::new("/tmp/soldr root/rustup"))
        }));
    }
}
