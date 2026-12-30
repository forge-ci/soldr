//! Cargo invocation grammar. All Soldr-authored Cargo argv are serialized here.

use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use super::{
    BuildProfile, BuildRequest, CargoDeadline, CargoEnvKind, CargoExecutable, CargoGcCleanRequest,
    CargoOptions, CargoRequest, CheckRequest, ClippyRequest, FeatureSelection, FetchRequest,
    InstallCrateSpec, InstallProfile, InstallRequest, LocateProjectRequest, MessageFormat,
    MetadataFormat, MetadataRequest, OfflinePolicy, PackageScope, TargetFilter, TestRequest,
    ToolchainInvocation,
};
use crate::core::tools::ToolManifest;
use crate::core::{ChildEnvPolicy, CommandEnvExt as _, EnvKey, ManagedCommand};

pub(super) struct Manifest<'a> {
    options: CargoOptions<'a>,
}

impl<'a> Manifest<'a> {
    pub(super) fn new(options: CargoOptions<'a>) -> Self {
        Self { options }
    }
}

impl ToolManifest for Manifest<'_> {
    type Request<'a> = CargoRequest<'a>;

    fn deadline(&self) -> Duration {
        match self.options.deadline {
            CargoDeadline::Probe => crate::platform::wait::PROBE,
            CargoDeadline::Metadata => Duration::from_secs(60),
            CargoDeadline::Custom(duration) => duration,
        }
    }

    fn context(&self) -> &'static str {
        "cargo operation"
    }

    fn render(&self, request: CargoRequest<'_>) -> Command {
        let program = match self.options.executable {
            CargoExecutable::Ambient => OsStr::new("cargo"),
            CargoExecutable::Path(path) => path.as_os_str(),
        };
        let (policy, scrub_rustflags) = match self.options.env_kind {
            CargoEnvKind::Probe { scrub_rustflags } => (ChildEnvPolicy::Probe, scrub_rustflags),
            CargoEnvKind::ChildCargo {
                wrapper,
                scrub_cache_lifecycle,
            } => (
                ChildEnvPolicy::ChildCargo {
                    wrapper,
                    scrub_cache_lifecycle,
                },
                false,
            ),
        };
        let mut cmd = ManagedCommand::new(program, policy).into_command();
        self.options.homes.apply(&mut cmd);
        if let Some(overlay) = self.options.env_overlay {
            overlay.apply_to(&mut cmd);
        }
        if let Some(dir) = self.options.working_dir {
            cmd.current_dir(dir);
        }
        if scrub_rustflags {
            cmd.env_remove_key(EnvKey::CargoEncodedRustflags)
                .env_remove_key(EnvKey::Rustflags);
        }
        if let Some(rustc) = self.options.rustc_override {
            cmd.env_key(EnvKey::Rustc, rustc);
        }
        if let Some(toolchain) = self.options.toolchain {
            match toolchain {
                ToolchainInvocation::Env(channel) => {
                    cmd.env_key(EnvKey::RustupToolchain, channel.as_str());
                }
                ToolchainInvocation::PlusArg(channel) => {
                    cmd.arg(format!("+{}", channel.as_str()));
                }
            }
        }
        render_request_args(&mut cmd, &request);
        cmd
    }
}

pub(crate) fn render_gc_clean_args(req: &CargoGcCleanRequest) -> Vec<String> {
    let mut args = vec!["-Zgc".to_owned(), "clean".to_owned(), "gc".to_owned()];
    for (flag, value) in [
        ("--max-src-age", req.max_src_age.as_deref()),
        ("--max-crate-age", req.max_crate_age.as_deref()),
        ("--max-index-age", req.max_index_age.as_deref()),
        ("--max-git-co-age", req.max_git_co_age.as_deref()),
        ("--max-git-db-age", req.max_git_db_age.as_deref()),
        ("--max-download-age", req.max_download_age.as_deref()),
        ("--max-src-size", req.max_src_size.as_deref()),
        ("--max-crate-size", req.max_crate_size.as_deref()),
        ("--max-git-size", req.max_git_size.as_deref()),
        ("--max-download-size", req.max_download_size.as_deref()),
    ] {
        if let Some(v) = value {
            args.push(format!("{flag}={v}"));
        }
    }
    if req.dry_run {
        args.push("--dry-run".to_owned());
    }
    args
}

pub(crate) fn push_package_scope(cmd: &mut Command, scope: &PackageScope<'_>) {
    match scope {
        PackageScope::Default => {}
        PackageScope::Workspace { exclude } => {
            cmd.arg("--workspace");
            for pkg in *exclude {
                cmd.args(["--exclude", pkg.as_str()]);
            }
        }
        PackageScope::Packages(packages) => {
            for pkg in *packages {
                cmd.args(["-p", pkg.as_str()]);
            }
        }
    }
}

pub(crate) fn push_target_filter(cmd: &mut Command, filter: &TargetFilter<'_>) {
    match filter {
        TargetFilter::Default => {}
        TargetFilter::AllTargets => {
            cmd.arg("--all-targets");
        }
        TargetFilter::LibOnly => {
            cmd.arg("--lib");
        }
        TargetFilter::LibAndBins => {
            cmd.args(["--lib", "--bins"]);
        }
        TargetFilter::Bin(name) => {
            cmd.args(["--bin", name]);
        }
    }
}

pub(crate) fn push_features(cmd: &mut Command, features: &FeatureSelection) {
    if features.all_features {
        cmd.arg("--all-features");
    }
    if features.no_default_features {
        cmd.arg("--no-default-features");
    }
    for feature in &features.features {
        if !feature.is_empty() {
            cmd.args(["--features", feature.as_str()]);
        }
    }
}

pub(crate) fn push_offline(cmd: &mut Command, offline: OfflinePolicy) {
    match offline {
        OfflinePolicy::Online => {}
        OfflinePolicy::Offline => {
            cmd.arg("--offline");
        }
        OfflinePolicy::Locked => {
            cmd.arg("--locked");
        }
        OfflinePolicy::OfflineLocked => {
            cmd.args(["--offline", "--locked"]);
        }
        OfflinePolicy::Frozen => {
            cmd.arg("--frozen");
        }
    }
}

fn push_profile(cmd: &mut Command, profile: BuildProfile<'_>) {
    match profile {
        BuildProfile::Default => {}
        BuildProfile::Release => {
            cmd.arg("--release");
        }
        BuildProfile::Named(name) => {
            cmd.args(["--profile", name]);
        }
    }
}

fn push_message_format(cmd: &mut Command, format: Option<MessageFormat>) {
    let Some(format) = format else {
        return;
    };
    let wire = match format {
        MessageFormat::Human => "human",
        MessageFormat::Short => "short",
        MessageFormat::Json => "json",
        MessageFormat::JsonDiagnosticRenderedAnsi => "json-diagnostic-rendered-ansi",
    };
    cmd.args(["--message-format", wire]);
}

fn push_manifest_path(cmd: &mut Command, manifest_path: Option<&Path>) {
    if let Some(path) = manifest_path {
        cmd.arg("--manifest-path").arg(path);
    }
}

fn render_metadata(cmd: &mut Command, req: &MetadataRequest) {
    cmd.arg("metadata");
    if req.no_deps {
        cmd.arg("--no-deps");
    }
    match req.format {
        MetadataFormat::V1 => {
            cmd.args(["--format-version", "1"]);
        }
    }
    push_offline(cmd, req.offline);
    push_manifest_path(
        cmd,
        req.manifest_path
            .as_ref()
            .map(crate::core::NormalizedPath::as_path),
    );
    for platform in &req.filter_platforms {
        if !platform.is_empty() {
            cmd.args(["--filter-platform", platform.as_str()]);
        }
    }
    push_features(cmd, &req.features);
    for kv in &req.config_overrides {
        cmd.args(["--config", kv.as_str()]);
    }
}

fn render_build(cmd: &mut Command, req: &BuildRequest<'_>) {
    cmd.arg("build");
    push_package_scope(cmd, &req.package_scope);
    push_target_filter(cmd, &req.target_filter);
    push_profile(cmd, req.profile);
    if let Some(target) = req.target {
        cmd.args(["--target", target]);
    }
    if let Some(target_dir) = req.target_dir {
        cmd.arg("--target-dir").arg(target_dir);
    }
    push_manifest_path(cmd, req.manifest_path);
    push_features(cmd, &req.features);
    push_offline(cmd, req.offline);
    push_message_format(cmd, req.message_format);
    for kv in req.config_overrides {
        cmd.args(["--config", kv.as_str()]);
    }
}

fn render_check(cmd: &mut Command, req: &CheckRequest<'_>) {
    cmd.arg("check");
    push_package_scope(cmd, &req.package_scope);
    push_target_filter(cmd, &req.target_filter);
    if let Some(target) = req.target {
        cmd.args(["--target", target]);
    }
    push_manifest_path(cmd, req.manifest_path);
    push_features(cmd, &req.features);
    push_offline(cmd, req.offline);
    push_message_format(cmd, req.message_format);
}

fn render_test(cmd: &mut Command, req: &TestRequest<'_>) {
    cmd.arg("test");
    push_package_scope(cmd, &req.package_scope);
    push_target_filter(cmd, &req.target_filter);
    push_profile(cmd, req.profile);
    if let Some(target) = req.target {
        cmd.args(["--target", target]);
    }
    if req.no_run {
        cmd.arg("--no-run");
    }
    push_manifest_path(cmd, req.manifest_path);
    push_features(cmd, &req.features);
    push_offline(cmd, req.offline);
    if !req.forwarded_args.is_empty() {
        cmd.arg("--");
        cmd.args(req.forwarded_args);
    }
}

fn render_clippy(cmd: &mut Command, req: &ClippyRequest<'_>) {
    cmd.arg("clippy");
    push_package_scope(cmd, &req.package_scope);
    push_target_filter(cmd, &req.target_filter);
    if let Some(target) = req.target {
        cmd.args(["--target", target]);
    }
    push_manifest_path(cmd, req.manifest_path);
    push_features(cmd, &req.features);
    push_offline(cmd, req.offline);
    push_message_format(cmd, req.message_format);
    if !req.clippy_args.is_empty() {
        cmd.arg("--");
        cmd.args(req.clippy_args);
    }
}

fn render_install(cmd: &mut Command, req: &InstallRequest<'_>) {
    cmd.arg("install");
    match req.crate_spec {
        InstallCrateSpec::Name(name) => {
            cmd.arg(name);
        }
        InstallCrateSpec::NameAtVersion { name, version } => {
            cmd.arg(format!("{name}@{version}"));
        }
        InstallCrateSpec::Path(path) => {
            cmd.arg("--path").arg(path);
        }
    }
    if let Some(version) = req.version {
        let trimmed = version.trim();
        if !trimmed.is_empty() && trimmed != "*" {
            cmd.args(["--version", trimmed]);
        }
    }
    if let Some(target) = req.target {
        cmd.args(["--target", target]);
    }
    if req.locked {
        cmd.arg("--locked");
    }
    if req.profile == InstallProfile::Debug {
        cmd.arg("--debug");
    }
    for bin in req.bins {
        if !bin.is_empty() {
            cmd.args(["--bin", bin.as_str()]);
        }
    }
    if req.no_default_features {
        cmd.arg("--no-default-features");
    }
    if let Some(features) = req.features.as_deref().filter(|f| !f.is_empty()) {
        cmd.args(["--features", features]);
    }
    if let Some(root) = req.root {
        cmd.arg("--root").arg(root);
    }
    if req.force {
        cmd.arg("--force");
    }
}

fn render_fetch(cmd: &mut Command, req: &FetchRequest<'_>) {
    cmd.arg("fetch");
    if req.locked {
        cmd.arg("--locked");
    }
    if let Some(target) = req.target {
        cmd.args(["--target", target]);
    }
    push_manifest_path(cmd, req.manifest_path);
}

fn render_locate_project(cmd: &mut Command, req: LocateProjectRequest) {
    cmd.arg("locate-project");
    if req.workspace {
        cmd.arg("--workspace");
    }
    if req.plain {
        cmd.args(["--message-format", "plain"]);
    }
}

fn render_request_args(cmd: &mut Command, request: &CargoRequest<'_>) {
    match request {
        CargoRequest::Metadata(req) => render_metadata(cmd, req),
        CargoRequest::Build(req) => render_build(cmd, req),
        CargoRequest::Check(req) => render_check(cmd, req),
        CargoRequest::Test(req) => render_test(cmd, req),
        CargoRequest::Clippy(req) => render_clippy(cmd, req),
        CargoRequest::Install(req) => render_install(cmd, req),
        CargoRequest::Fetch(req) => render_fetch(cmd, req),
        CargoRequest::LocateProject(req) => render_locate_project(cmd, *req),
        CargoRequest::GcClean(req) => {
            cmd.args(render_gc_clean_args(req));
        }
    }
}

pub(super) fn rendered_args(cmd: &Command) -> Vec<OsString> {
    cmd.get_args().map(OsStr::to_os_string).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::tools::cargo::CargoConfigOverride;
    use crate::core::tools::rustup::ToolchainSelector;

    fn args_of(cmd: &Command) -> Vec<String> {
        cmd.get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn metadata_renders_cross_offline_features_and_config_overrides() {
        let manifest = Manifest::new(CargoOptions {
            executable: CargoExecutable::Path(Path::new("/opt/cargo")),
            env_kind: CargoEnvKind::Probe {
                scrub_rustflags: true,
            },
            working_dir: Some(Path::new("/repo")),
            rustc_override: Some(Path::new("/opt/rustc")),
            ..CargoOptions::default()
        });
        let cmd = manifest.render(CargoRequest::Metadata(MetadataRequest {
            format: MetadataFormat::V1,
            no_deps: true,
            offline: OfflinePolicy::OfflineLocked,
            manifest_path: Some(crate::core::NormalizedPath::new("/repo/Cargo.toml")),
            filter_platforms: vec!["aarch64-unknown-linux-gnu".into()],
            features: FeatureSelection {
                all_features: false,
                no_default_features: true,
                features: vec!["feat-a".into(), "feat-b".into()],
            },
            config_overrides: vec![CargoConfigOverride::parse("net.offline=true").unwrap()],
        }));
        assert_eq!(cmd.get_program(), "/opt/cargo");
        assert_eq!(cmd.get_current_dir(), Some(Path::new("/repo")));
        assert_eq!(
            args_of(&cmd),
            vec![
                "metadata",
                "--no-deps",
                "--format-version",
                "1",
                "--offline",
                "--locked",
                "--manifest-path",
                "/repo/Cargo.toml",
                "--filter-platform",
                "aarch64-unknown-linux-gnu",
                "--no-default-features",
                "--features",
                "feat-a",
                "--features",
                "feat-b",
                "--config",
                "net.offline=true",
            ]
        );
        let envs: std::collections::HashMap<_, _> = cmd
            .get_envs()
            .map(|(k, v)| (k.to_owned(), v.map(ToOwned::to_owned)))
            .collect();
        assert_eq!(envs.get(OsStr::new("RUSTFLAGS")), Some(&None));
        assert_eq!(envs.get(OsStr::new("CARGO_ENCODED_RUSTFLAGS")), Some(&None));
        assert_eq!(
            envs.get(OsStr::new("RUSTC")),
            Some(&Some(OsString::from("/opt/rustc")))
        );
    }

    #[test]
    fn workspace_exclusions_and_clippy_forwarded_args_preserve_separator_boundary() {
        let excludes = vec!["excluded-a".into(), "excluded-b".into()];
        let clippy_args = vec!["-D".into(), "warnings".into()];
        let manifest = Manifest::new(CargoOptions {
            toolchain: Some(ToolchainInvocation::PlusArg(
                ToolchainSelector::parse("1.100.1").unwrap(),
            )),
            ..CargoOptions::default()
        });
        let cmd = manifest.render(CargoRequest::Clippy(ClippyRequest {
            package_scope: PackageScope::Workspace { exclude: &excludes },
            target_filter: TargetFilter::AllTargets,
            target: Some("x86_64-unknown-linux-gnu"),
            features: FeatureSelection {
                no_default_features: true,
                ..FeatureSelection::default()
            },
            offline: OfflinePolicy::Offline,
            manifest_path: None,
            message_format: Some(MessageFormat::JsonDiagnosticRenderedAnsi),
            clippy_args: &clippy_args,
        }));
        assert_eq!(
            args_of(&cmd),
            vec![
                "+1.100.1",
                "clippy",
                "--workspace",
                "--exclude",
                "excluded-a",
                "--exclude",
                "excluded-b",
                "--all-targets",
                "--target",
                "x86_64-unknown-linux-gnu",
                "--no-default-features",
                "--offline",
                "--message-format",
                "json-diagnostic-rendered-ansi",
                "--",
                "-D",
                "warnings",
            ]
        );
    }

    #[test]
    fn test_and_install_requests_preserve_exact_arg_order() {
        let pkgs = vec!["soldr-cli".into(), "soldr-core".into()];
        let forwarded = vec!["--nocapture".into(), "guard_test".into()];
        let manifest = Manifest::new(CargoOptions::default());
        let test_cmd = manifest.render(CargoRequest::Test(TestRequest {
            package_scope: PackageScope::Packages(&pkgs),
            target_filter: TargetFilter::LibOnly,
            target: None,
            profile: BuildProfile::Named("test"),
            features: FeatureSelection::default(),
            offline: OfflinePolicy::Locked,
            no_run: true,
            manifest_path: None,
            forwarded_args: &forwarded,
        }));
        assert_eq!(
            args_of(&test_cmd),
            vec![
                "test",
                "-p",
                "soldr-cli",
                "-p",
                "soldr-core",
                "--lib",
                "--profile",
                "test",
                "--no-run",
                "--locked",
                "--",
                "--nocapture",
                "guard_test",
            ]
        );

        let install_cmd = manifest.render(CargoRequest::Install(InstallRequest {
            crate_spec: InstallCrateSpec::NameAtVersion {
                name: "cargo-nextest",
                version: "0.9.100",
            },
            version: None,
            target: Some("x86_64-unknown-linux-gnu"),
            locked: true,
            profile: InstallProfile::Release,
            bins: &[],
            no_default_features: false,
            features: None,
            root: Some(Path::new("/tmp/stage")),
            force: true,
        }));
        assert_eq!(
            args_of(&install_cmd),
            vec![
                "install",
                "cargo-nextest@0.9.100",
                "--target",
                "x86_64-unknown-linux-gnu",
                "--locked",
                "--root",
                "/tmp/stage",
                "--force",
            ]
        );

        let locate_cmd = manifest.render(CargoRequest::LocateProject(LocateProjectRequest {
            workspace: true,
            plain: true,
        }));
        assert_eq!(
            args_of(&locate_cmd),
            vec!["locate-project", "--workspace", "--message-format", "plain"]
        );
    }

    #[test]
    fn gc_clean_renders_all_age_size_and_dry_run_flags() {
        let req = CargoGcCleanRequest {
            max_src_age: Some("7 days".into()),
            max_crate_age: Some("14 days".into()),
            max_index_age: Some("30 days".into()),
            max_git_co_age: Some("7 days".into()),
            max_git_db_age: Some("60 days".into()),
            max_download_age: Some("90 days".into()),
            max_src_size: Some("1G".into()),
            max_crate_size: Some("2G".into()),
            max_git_size: Some("3G".into()),
            max_download_size: Some("4G".into()),
            dry_run: true,
        };
        let expected = vec![
            "-Zgc",
            "clean",
            "gc",
            "--max-src-age=7 days",
            "--max-crate-age=14 days",
            "--max-index-age=30 days",
            "--max-git-co-age=7 days",
            "--max-git-db-age=60 days",
            "--max-download-age=90 days",
            "--max-src-size=1G",
            "--max-crate-size=2G",
            "--max-git-size=3G",
            "--max-download-size=4G",
            "--dry-run",
        ];
        assert_eq!(req.rendered_args(), expected);

        let manifest = Manifest::new(CargoOptions::default());
        let cmd = manifest.render(CargoRequest::GcClean(&req));
        assert_eq!(args_of(&cmd), expected);
    }

    #[test]
    fn install_from_path_renders_debug_bins_features_target_root_and_spaces() {
        let bins = vec!["my-bin".into(), "helper-bin".into(), String::new()];
        let manifest = Manifest::new(CargoOptions {
            executable: CargoExecutable::Path(Path::new("/opt/cargo")),
            working_dir: Some(Path::new("/tmp/src dir")),
            ..CargoOptions::default()
        });
        let cmd = manifest.render(CargoRequest::Install(InstallRequest {
            crate_spec: InstallCrateSpec::Path(Path::new("/tmp/src dir")),
            version: None,
            target: Some("aarch64-unknown-linux-gnu"),
            locked: true,
            profile: InstallProfile::Debug,
            bins: &bins,
            no_default_features: false,
            features: Some("feat-a,feat-b".into()),
            root: Some(Path::new("/tmp/stage root")),
            force: true,
        }));
        assert_eq!(cmd.get_program(), "/opt/cargo");
        assert_eq!(cmd.get_current_dir(), Some(Path::new("/tmp/src dir")));
        assert_eq!(
            args_of(&cmd),
            vec![
                "install",
                "--path",
                "/tmp/src dir",
                "--target",
                "aarch64-unknown-linux-gnu",
                "--locked",
                "--debug",
                "--bin",
                "my-bin",
                "--bin",
                "helper-bin",
                "--features",
                "feat-a,feat-b",
                "--root",
                "/tmp/stage root",
                "--force",
            ]
        );
    }

    #[test]
    fn no_cache_metadata_probe_extracts_cargo_args_and_stops_at_separator() {
        let outer: Vec<String> = [
            "build",
            "--offline",
            "--locked",
            "--manifest-path",
            "/repo/sub dir/Cargo.toml",
            "--filter-platform=x86_64-unknown-linux-gnu",
            "--no-default-features",
            "--features",
            "alpha",
            "--features=beta",
            "--config",
            "build.target-dir=\"custom\"",
            "--config=net.retry=0",
            "--",
            "--frozen",
            "--config",
            "ignored=true",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let req = MetadataRequest::no_deps_from_cargo_args(&outer);
        let manifest = Manifest::new(CargoOptions::default());
        let cmd = manifest.render(CargoRequest::Metadata(req));
        assert_eq!(
            args_of(&cmd),
            vec![
                "metadata",
                "--no-deps",
                "--format-version",
                "1",
                "--offline",
                "--locked",
                "--manifest-path",
                "/repo/sub dir/Cargo.toml",
                "--filter-platform",
                "x86_64-unknown-linux-gnu",
                "--no-default-features",
                "--features",
                "alpha",
                "--features",
                "beta",
                "--config",
                "build.target-dir=\"custom\"",
                "--config",
                "net.retry=0",
            ]
        );
    }

    #[test]
    fn cargo_config_override_rejects_flag_injection_and_spaced_manifest_paths_stay_intact() {
        assert!(CargoConfigOverride::parse("net.offline=true").is_ok());
        assert!(CargoConfigOverride::parse("/tmp/my cfg/config.toml").is_ok());
        for bad in [
            "",
            "   ",
            "--offline",
            "-Zunstable-options",
            "net.offline=true\n--evil",
            "net.offline=\0",
            "bare-token-without-equals",
            "=missing-key",
            "missing-val=",
        ] {
            assert!(
                CargoConfigOverride::parse(bad).is_err(),
                "expected invalid CargoConfigOverride: {bad:?}"
            );
        }

        let manifest = Manifest::new(CargoOptions {
            executable: CargoExecutable::Path(Path::new("/opt/dir with spaces/-cargo")),
            working_dir: Some(Path::new("/tmp/ws with spaces/-member")),
            ..CargoOptions::default()
        });
        let cmd = manifest.render(CargoRequest::Metadata(MetadataRequest {
            manifest_path: Some(crate::core::NormalizedPath::new(
                "/tmp/ws with spaces/-member/Cargo.toml",
            )),
            config_overrides: vec![CargoConfigOverride::parse("/tmp/cfg dir/extra.toml").unwrap()],
            ..MetadataRequest::default()
        }));
        assert_eq!(cmd.get_program(), "/opt/dir with spaces/-cargo");
        assert_eq!(
            cmd.get_current_dir(),
            Some(Path::new("/tmp/ws with spaces/-member"))
        );
        assert_eq!(
            args_of(&cmd),
            vec![
                "metadata",
                "--format-version",
                "1",
                "--manifest-path",
                "/tmp/ws with spaces/-member/Cargo.toml",
                "--config",
                "/tmp/cfg dir/extra.toml",
            ]
        );
    }
}
