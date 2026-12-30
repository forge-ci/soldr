//! `rustup` invocation grammar. All Soldr-authored rustup argv are serialized here.

use std::ffi::OsStr;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use super::{
    MutationRequest, Request, RustupDeadline, RustupExecutable, RustupOptions, RustupProfile,
    ToolchainFlagPosition,
};
use crate::core::rustup_home_lock::RustupHomeGuard;
use crate::core::tools::cargo::render_gc_clean_args;
use crate::core::tools::ToolManifest;
use crate::core::{ChildEnvPolicy, CommandEnvExt as _, EnvKey, ManagedCommand};

pub(super) struct Manifest<'a> {
    options: RustupOptions<'a>,
}

pub(super) struct MutationManifest<'a> {
    options: RustupOptions<'a>,
}

pub(super) struct IsolatedInstallManifest<'a> {
    options: RustupOptions<'a>,
}

pub(super) struct PassthroughManifest<'a> {
    options: RustupOptions<'a>,
}

pub(super) struct PassthroughLockedManifest<'a> {
    options: RustupOptions<'a>,
}

impl<'a> Manifest<'a> {
    pub(super) fn new(options: RustupOptions<'a>) -> Self {
        Self { options }
    }

    pub(super) fn mutation_manifest(&self) -> MutationManifest<'a> {
        MutationManifest {
            options: self.options,
        }
    }

    pub(super) fn isolated_install_manifest(&self) -> IsolatedInstallManifest<'a> {
        IsolatedInstallManifest {
            options: self.options,
        }
    }

    pub(super) fn passthrough_manifest(&self) -> PassthroughManifest<'a> {
        PassthroughManifest {
            options: self.options,
        }
    }

    pub(super) fn passthrough_locked_manifest(&self) -> PassthroughLockedManifest<'a> {
        PassthroughLockedManifest {
            options: self.options,
        }
    }

    fn program(&self) -> &OsStr {
        program_for(self.options.executable)
    }

    fn render_probe(&self, request: Request<'_>) -> Command {
        let mut cmd = ManagedCommand::new(self.program(), ChildEnvPolicy::Probe).into_command();
        self.options.homes.apply(&mut cmd);
        if let Some(overlay) = self.options.env_overlay {
            overlay.apply_to(&mut cmd);
        }
        if let Some(dir) = self.options.working_dir {
            cmd.current_dir(dir);
        }
        match request {
            Request::ToolchainList => {
                cmd.args(["toolchain", "list"]);
            }
            Request::Which { tool, toolchain } => {
                cmd.arg("which");
                if let Some(ch) = toolchain {
                    cmd.args(["--toolchain", ch.as_str()]);
                }
                cmd.arg(tool.as_str());
            }
            Request::InstalledComponents { toolchain } => {
                cmd.args(["component", "list", "--installed"]);
                if let Some(ch) = toolchain {
                    cmd.args(["--toolchain", ch.as_str()]);
                }
            }
            Request::InstalledTargets { toolchain } => {
                cmd.args(["target", "list", "--installed"]);
                if let Some(ch) = toolchain {
                    cmd.args(["--toolchain", ch.as_str()]);
                }
            }
            Request::RunCargoGc { toolchain, request } => {
                cmd.args(["run", toolchain.as_str(), "cargo"]);
                cmd.args(render_gc_clean_args(request));
            }
            Request::RunInstallRustcVersion { toolchain } => {
                cmd.args(["run", "--install", toolchain.as_str(), "rustc", "--version"]);
            }
        }
        cmd
    }

    #[cfg(test)]
    pub(super) fn render_isolated_install(
        &self,
        private_home: &Path,
        request: MutationRequest<'_>,
    ) -> Command {
        self.isolated_install_manifest()
            .render((private_home, request))
    }

    #[cfg(test)]
    pub(super) fn render_passthrough(&self, forwarded: &[String]) -> Command {
        self.passthrough_manifest().render(forwarded)
    }
}

fn program_for(executable: RustupExecutable<'_>) -> &OsStr {
    match executable {
        RustupExecutable::Ambient => OsStr::new("rustup"),
        RustupExecutable::Path(path) => path.as_os_str(),
    }
}

fn deadline_for(deadline: RustupDeadline) -> Duration {
    match deadline {
        RustupDeadline::Probe => crate::platform::wait::PROBE,
        RustupDeadline::LongChild => crate::platform::wait::LONG_CHILD,
        RustupDeadline::Custom(duration) => duration,
    }
}

impl ToolManifest for Manifest<'_> {
    type Request<'a> = Request<'a>;

    fn deadline(&self) -> Duration {
        deadline_for(self.options.deadline)
    }

    fn context(&self) -> &'static str {
        "rustup toolchain probe"
    }

    fn render(&self, request: Request<'_>) -> Command {
        self.render_probe(request)
    }
}

impl ToolManifest for MutationManifest<'_> {
    type Request<'a> = (&'a RustupHomeGuard, Option<&'a Path>, MutationRequest<'a>);

    fn deadline(&self) -> Duration {
        deadline_for(self.options.deadline)
    }

    fn context(&self) -> &'static str {
        "rustup home mutation"
    }

    fn render(
        &self,
        (guard, cargo_home, request): (&RustupHomeGuard, Option<&Path>, MutationRequest<'_>),
    ) -> Command {
        let mut cmd = ManagedCommand::new(
            program_for(self.options.executable),
            ChildEnvPolicy::RustupMutation {
                home_lock: guard,
                cargo_home,
            },
        )
        .into_command();
        self.options.homes.apply(&mut cmd);
        if let Some(overlay) = self.options.env_overlay {
            overlay.apply_to(&mut cmd);
        }
        // Re-pin RUSTUP_HOME to the locked guard after implicit home discovery
        // and any caller env overlay so locked and mutated homes can never
        // diverge (soldr#5135).
        cmd.env_key(EnvKey::RustupHome, guard.home());
        if let Some(cargo_home) = cargo_home {
            cmd.env_key(EnvKey::CargoHome, cargo_home);
        }
        if let Some(dir) = self.options.working_dir {
            cmd.current_dir(dir);
        }
        render_mutation_args(&mut cmd, request);
        cmd
    }
}

impl ToolManifest for IsolatedInstallManifest<'_> {
    type Request<'a> = (&'a Path, MutationRequest<'a>);

    fn deadline(&self) -> Duration {
        deadline_for(self.options.deadline)
    }

    fn context(&self) -> &'static str {
        "rustup isolated install"
    }

    fn render(&self, (private_home, request): (&Path, MutationRequest<'_>)) -> Command {
        let mut cmd =
            ManagedCommand::new(program_for(self.options.executable), ChildEnvPolicy::Probe)
                .into_command();
        self.options.homes.apply(&mut cmd);
        if let Some(overlay) = self.options.env_overlay {
            overlay.apply_to(&mut cmd);
        }
        cmd.env_key(EnvKey::RustupHome, private_home);
        if let Some(dir) = self.options.working_dir {
            cmd.current_dir(dir);
        }
        render_mutation_args(&mut cmd, request);
        cmd
    }
}

impl ToolManifest for PassthroughManifest<'_> {
    type Request<'a> = &'a [String];

    fn deadline(&self) -> Duration {
        deadline_for(self.options.deadline)
    }

    fn context(&self) -> &'static str {
        "rustup passthrough"
    }

    fn render(&self, forwarded: &[String]) -> Command {
        let mut cmd = ManagedCommand::new(
            program_for(self.options.executable),
            ChildEnvPolicy::Passthrough,
        )
        .into_command();
        self.options.homes.apply(&mut cmd);
        if let Some(overlay) = self.options.env_overlay {
            overlay.apply_to(&mut cmd);
        }
        if let Some(dir) = self.options.working_dir {
            cmd.current_dir(dir);
        }
        cmd.args(forwarded);
        cmd
    }
}

impl ToolManifest for PassthroughLockedManifest<'_> {
    type Request<'a> = (&'a RustupHomeGuard, &'a [String]);

    fn deadline(&self) -> Duration {
        deadline_for(self.options.deadline)
    }

    fn context(&self) -> &'static str {
        "rustup locked passthrough"
    }

    fn render(&self, (guard, forwarded): (&RustupHomeGuard, &[String])) -> Command {
        let mut cmd = PassthroughManifest {
            options: self.options,
        }
        .render(forwarded);
        cmd.env_key(EnvKey::RustupHome, guard.home());
        cmd
    }
}

pub(super) fn render_mutation_args_strings(request: MutationRequest<'_>) -> Vec<String> {
    let mut cmd = ManagedCommand::new(OsStr::new("rustup"), ChildEnvPolicy::Probe).into_command();
    render_mutation_args(&mut cmd, request);
    cmd.get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect()
}

fn render_mutation_args(cmd: &mut Command, request: MutationRequest<'_>) {
    match request {
        MutationRequest::ToolchainInstall {
            channel,
            profile,
            components,
            targets,
            no_self_update,
        } => {
            cmd.args(["toolchain", "install", channel.as_str()]);
            cmd.args(["--profile", profile.as_str()]);
            if no_self_update {
                cmd.arg("--no-self-update");
            }
            for component in components {
                cmd.args(["--component", component.as_str()]);
            }
            for target in targets {
                cmd.args(["--target", target.as_str()]);
            }
        }
        MutationRequest::ToolchainUninstall { toolchain } => {
            cmd.args(["toolchain", "uninstall", toolchain.as_str()]);
        }
        MutationRequest::ComponentAdd {
            toolchain,
            component,
        } => {
            cmd.args(["component", "add"]);
            if let Some(ch) = toolchain {
                cmd.args(["--toolchain", ch.as_str()]);
            }
            cmd.arg(component.as_str());
        }
        MutationRequest::ComponentRemove {
            toolchain,
            component,
        } => {
            cmd.args([
                "component",
                "remove",
                "--toolchain",
                toolchain.as_str(),
                component.as_str(),
            ]);
        }
        MutationRequest::TargetsAdd {
            toolchain,
            targets,
            toolchain_position,
        } => {
            cmd.args(["target", "add"]);
            match toolchain_position {
                ToolchainFlagPosition::BeforeTargets => {
                    if let Some(ch) = toolchain {
                        cmd.args(["--toolchain", ch.as_str()]);
                    }
                    cmd.args(targets);
                }
                ToolchainFlagPosition::AfterTargets => {
                    cmd.args(targets);
                    if let Some(ch) = toolchain {
                        cmd.args(["--toolchain", ch.as_str()]);
                    }
                }
            }
        }
    }
}

impl RustupProfile<'_> {
    pub(super) fn as_str(&self) -> &str {
        match self {
            Self::Minimal => "minimal",
            Self::Default => "default",
            Self::Complete => "complete",
            Self::Custom(name) => name,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::tools::cargo::CargoGcCleanRequest;
    use crate::core::tools::rustup::{RustupComponent, ToolchainSelector, ToolchainTool};

    fn args_of(cmd: &Command) -> Vec<String> {
        cmd.get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn renders_read_only_rustup_queries() {
        let manifest = Manifest::new(RustupOptions {
            executable: RustupExecutable::Path(Path::new("/opt/rustup")),
            ..RustupOptions::default()
        });
        assert_eq!(
            args_of(&manifest.render(Request::ToolchainList)),
            vec!["toolchain", "list"]
        );
        assert_eq!(
            args_of(&manifest.render(Request::Which {
                tool: ToolchainTool::RUSTC,
                toolchain: Some(ToolchainSelector::parse("1.100.1").unwrap()),
            })),
            vec!["which", "--toolchain", "1.100.1", "rustc"]
        );
        assert_eq!(
            args_of(&manifest.render(Request::InstalledComponents {
                toolchain: Some(ToolchainSelector::parse("stable").unwrap()),
            })),
            vec!["component", "list", "--installed", "--toolchain", "stable"]
        );
        assert_eq!(
            args_of(&manifest.render(Request::InstalledTargets { toolchain: None })),
            vec!["target", "list", "--installed"]
        );
    }

    #[test]
    fn renders_rustup_run_cargo_gc_and_mutations() {
        let manifest = Manifest::new(RustupOptions::default());
        let gc = CargoGcCleanRequest {
            max_download_age: Some("30 days".into()),
            dry_run: true,
            ..CargoGcCleanRequest::default()
        };
        assert_eq!(
            args_of(&manifest.render(Request::RunCargoGc {
                toolchain: ToolchainSelector::parse("nightly").unwrap(),
                request: &gc,
            })),
            vec![
                "run",
                "nightly",
                "cargo",
                "-Zgc",
                "clean",
                "gc",
                "--max-download-age=30 days",
                "--dry-run",
            ]
        );

        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let components = vec!["clippy".into(), "rustfmt".into()];
        let targets = vec!["aarch64-unknown-linux-gnu".into()];
        let cmd = manifest.render_isolated_install(
            dir.path(),
            MutationRequest::ToolchainInstall {
                channel: ToolchainSelector::parse("1.100.1").unwrap(),
                profile: RustupProfile::Minimal,
                components: &components,
                targets: &targets,
                no_self_update: true,
            },
        );
        assert_eq!(
            args_of(&cmd),
            vec![
                "toolchain",
                "install",
                "1.100.1",
                "--profile",
                "minimal",
                "--no-self-update",
                "--component",
                "clippy",
                "--component",
                "rustfmt",
                "--target",
                "aarch64-unknown-linux-gnu",
            ]
        );

        let comp_cmd = manifest.render_isolated_install(
            dir.path(),
            MutationRequest::ComponentAdd {
                toolchain: Some(ToolchainSelector::parse("1.100.1").unwrap()),
                component: RustupComponent::parse("llvm-tools-preview").unwrap(),
            },
        );
        assert_eq!(
            args_of(&comp_cmd),
            vec![
                "component",
                "add",
                "--toolchain",
                "1.100.1",
                "llvm-tools-preview",
            ]
        );
    }

    #[test]
    fn renders_targets_add_in_both_toolchain_flag_positions() {
        let manifest = Manifest::new(RustupOptions::default());
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let multi_targets = vec![
            "x86_64-pc-windows-gnu".into(),
            "aarch64-apple-darwin".into(),
        ];
        let target_before_cmd = manifest.render_isolated_install(
            dir.path(),
            MutationRequest::TargetsAdd {
                toolchain: Some(ToolchainSelector::parse("1.100.1").unwrap()),
                targets: &multi_targets,
                toolchain_position: ToolchainFlagPosition::BeforeTargets,
            },
        );
        assert_eq!(
            args_of(&target_before_cmd),
            vec![
                "target",
                "add",
                "--toolchain",
                "1.100.1",
                "x86_64-pc-windows-gnu",
                "aarch64-apple-darwin",
            ]
        );
        let target_after_cmd = manifest.render_isolated_install(
            dir.path(),
            MutationRequest::TargetsAdd {
                toolchain: Some(ToolchainSelector::parse("1.100.1").unwrap()),
                targets: &multi_targets,
                toolchain_position: ToolchainFlagPosition::AfterTargets,
            },
        );
        assert_eq!(
            args_of(&target_after_cmd),
            vec![
                "target",
                "add",
                "x86_64-pc-windows-gnu",
                "aarch64-apple-darwin",
                "--toolchain",
                "1.100.1",
            ]
        );
    }

    #[test]
    fn renders_run_install_rustc_version_and_passthrough() {
        let manifest = Manifest::new(RustupOptions::default());
        let install_cmd = manifest.render(Request::RunInstallRustcVersion {
            toolchain: ToolchainSelector::parse("1.100.1").unwrap(),
        });
        assert_eq!(
            args_of(&install_cmd),
            vec!["run", "--install", "1.100.1", "rustc", "--version"]
        );

        let forwarded = vec!["show".to_owned(), "active-toolchain".to_owned()];
        let passthrough = manifest.render_passthrough(&forwarded);
        assert_eq!(passthrough.get_program(), OsStr::new("rustup"));
        assert_eq!(args_of(&passthrough), vec!["show", "active-toolchain"]);
    }

    #[test]
    fn rustup_preserves_spaced_and_leading_dash_paths() {
        let manifest = Manifest::new(RustupOptions {
            executable: RustupExecutable::Path(Path::new("/opt/rust tools/-rustup")),
            working_dir: Some(Path::new("/tmp/ws with spaces/-dir")),
            ..RustupOptions::default()
        });
        let cmd = manifest.render(Request::ToolchainList);
        assert_eq!(cmd.get_program(), "/opt/rust tools/-rustup");
        assert_eq!(
            cmd.get_current_dir(),
            Some(Path::new("/tmp/ws with spaces/-dir"))
        );
        assert_eq!(args_of(&cmd), vec!["toolchain", "list"]);
    }
}
