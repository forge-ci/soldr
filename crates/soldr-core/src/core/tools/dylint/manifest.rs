//! Dylint invocation grammar (`dylint-driver` and `cargo-dylint`).
//! All Soldr-authored Dylint argv are serialized here.

use std::ffi::OsStr;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use super::{
    CargoDylintExecutable, CargoDylintOptions, CargoDylintRequest, DriverRequest,
    DylintDriverOptions, DylintListRequest, DylintRunRequest,
};
use crate::core::tools::cargo::manifest::{
    push_features, push_offline, push_package_scope, push_target_filter,
};
use crate::core::tools::ToolManifest;
use crate::core::{ChildEnvPolicy, ManagedCommand};

pub(super) struct DriverManifest<'a> {
    options: DylintDriverOptions<'a>,
}

impl<'a> DriverManifest<'a> {
    pub(super) fn new(options: DylintDriverOptions<'a>) -> Self {
        Self { options }
    }
}

impl ToolManifest for DriverManifest<'_> {
    type Request<'a> = DriverRequest;

    fn deadline(&self) -> Duration {
        self.options.deadline
    }

    fn context(&self) -> &'static str {
        "dylint-driver version probe"
    }

    fn render(&self, request: DriverRequest) -> Command {
        let mut cmd =
            ManagedCommand::new(self.options.executable, ChildEnvPolicy::Probe).into_command();
        match request {
            DriverRequest::Version => {
                cmd.arg("-V").stdout(Stdio::piped()).stderr(Stdio::piped());
            }
        }
        cmd
    }
}

pub(super) struct CargoDylintManifest<'a> {
    options: CargoDylintOptions<'a>,
}

impl<'a> CargoDylintManifest<'a> {
    pub(super) fn new(options: CargoDylintOptions<'a>) -> Self {
        Self { options }
    }
}

impl ToolManifest for CargoDylintManifest<'_> {
    type Request<'a> = CargoDylintRequest<'a>;

    fn deadline(&self) -> Duration {
        self.options.deadline
    }

    fn context(&self) -> &'static str {
        "cargo-dylint operation"
    }

    fn render(&self, request: CargoDylintRequest<'_>) -> Command {
        let program = match self.options.executable {
            CargoDylintExecutable::Ambient => OsStr::new("cargo-dylint"),
            CargoDylintExecutable::Path(path) => path.as_os_str(),
        };
        let mut cmd = ManagedCommand::new(program, ChildEnvPolicy::Probe).into_command();
        self.options.homes.apply(&mut cmd);
        if let Some(dir) = self.options.working_dir {
            cmd.current_dir(dir);
        }
        cmd.arg("dylint");
        match request {
            CargoDylintRequest::Run(req) => render_run(&mut cmd, &req),
            CargoDylintRequest::List(req) => render_list(&mut cmd, &req),
        }
        cmd
    }
}

fn push_lib_selectors(
    cmd: &mut Command,
    all_libs: bool,
    libs: &[String],
    lib_paths: &[std::path::PathBuf],
) {
    if all_libs {
        cmd.arg("--all");
    } else {
        for lib in libs {
            cmd.args(["--lib", lib.as_str()]);
        }
    }
    for path in lib_paths {
        cmd.arg("--lib-path").arg(path);
    }
}

fn render_run(cmd: &mut Command, req: &DylintRunRequest<'_>) {
    push_lib_selectors(cmd, req.all_libs, req.libs, req.lib_paths);
    if req.no_build {
        cmd.arg("--no-build");
    }
    if req.no_metadata {
        cmd.arg("--no-metadata");
    }
    let has_cargo_args = !matches!(
        req.package_scope,
        crate::core::tools::cargo::PackageScope::Default
    ) || !matches!(
        req.target_filter,
        crate::core::tools::cargo::TargetFilter::Default
    ) || req.target.is_some()
        || req.features.all_features
        || req.features.no_default_features
        || !req.features.features.is_empty()
        || !matches!(
            req.offline,
            crate::core::tools::cargo::OfflinePolicy::Online
        )
        || req.manifest_path.is_some();
    if has_cargo_args {
        cmd.arg("--");
        push_package_scope(cmd, &req.package_scope);
        push_target_filter(cmd, &req.target_filter);
        if let Some(target) = req.target {
            cmd.args(["--target", target]);
        }
        if let Some(path) = req.manifest_path {
            cmd.arg("--manifest-path").arg(path);
        }
        push_features(cmd, &req.features);
        push_offline(cmd, req.offline);
    }
}

fn render_list(cmd: &mut Command, req: &DylintListRequest<'_>) {
    cmd.arg("--list");
    push_lib_selectors(cmd, req.all_libs, req.libs, req.lib_paths);
}

pub(super) fn render_driver_version_probe(executable: &Path) -> Command {
    DriverManifest::new(DylintDriverOptions::new(executable)).render(DriverRequest::Version)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::tools::cargo::{FeatureSelection, OfflinePolicy, PackageScope, TargetFilter};
    use std::path::PathBuf;

    fn args_of(cmd: &Command) -> Vec<String> {
        cmd.get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn renders_driver_version_probe_and_cargo_dylint_separator_boundary() {
        let driver_cmd = render_driver_version_probe(Path::new("/opt/dylint/dylint-driver"));
        assert_eq!(driver_cmd.get_program(), "/opt/dylint/dylint-driver");
        assert_eq!(args_of(&driver_cmd), vec!["-V"]);

        let libs = vec!["soldr_dylints".into()];
        let lib_paths = vec![PathBuf::from("/opt/lib dir/-libs")];
        let excludes = vec!["soldr-ui".into()];
        let manifest = CargoDylintManifest::new(CargoDylintOptions {
            executable: CargoDylintExecutable::Path(Path::new("/opt/bin with spaces/cargo-dylint")),
            working_dir: Some(Path::new("/tmp/repo with spaces/-ws")),
            ..CargoDylintOptions::default()
        });
        let cmd = manifest.render(CargoDylintRequest::Run(DylintRunRequest {
            libs: &libs,
            all_libs: false,
            lib_paths: &lib_paths,
            no_build: true,
            no_metadata: true,
            package_scope: PackageScope::Workspace { exclude: &excludes },
            target_filter: TargetFilter::AllTargets,
            target: Some("x86_64-unknown-linux-gnu"),
            features: FeatureSelection {
                no_default_features: true,
                ..FeatureSelection::default()
            },
            offline: OfflinePolicy::OfflineLocked,
            manifest_path: Some(Path::new("/tmp/repo with spaces/-ws/Cargo.toml")),
        }));
        assert_eq!(cmd.get_program(), "/opt/bin with spaces/cargo-dylint");
        assert_eq!(
            args_of(&cmd),
            vec![
                "dylint",
                "--lib",
                "soldr_dylints",
                "--lib-path",
                "/opt/lib dir/-libs",
                "--no-build",
                "--no-metadata",
                "--",
                "--workspace",
                "--exclude",
                "soldr-ui",
                "--all-targets",
                "--target",
                "x86_64-unknown-linux-gnu",
                "--manifest-path",
                "/tmp/repo with spaces/-ws/Cargo.toml",
                "--no-default-features",
                "--offline",
                "--locked",
            ]
        );
    }

    #[test]
    fn cargo_dylint_list_does_not_emit_separator() {
        let manifest = CargoDylintManifest::new(CargoDylintOptions::default());
        let cmd = manifest.render(CargoDylintRequest::List(DylintListRequest {
            libs: &[],
            all_libs: true,
            lib_paths: &[],
        }));
        assert_eq!(cmd.get_program(), "cargo-dylint");
        assert_eq!(args_of(&cmd), vec!["dylint", "--list", "--all"]);
    }
}
