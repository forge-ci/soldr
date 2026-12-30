//! Prebuild `soldr-nextest-wrapper` before `cargo nextest run` starts (soldr#4211).
//!
//! `.github/scripts/nextest_wrapper.sh` runs every Unix test inside nextest's
//! per-test `slow-timeout` budget (120 s). A scoped invocation like
//! `soldr cargo nextest run -p soldr-cli ...` does not compile the
//! `soldr-nextest-wrapper` package, so on a fresh checkout the first test used
//! to compile it lazily while every concurrently started test waited on the
//! build lock with its 120 s clock ticking.
//!
//! Building `soldr-nextest-wrapper` here — once, as its own step, before
//! `cargo nextest run` spawns — keeps the compile outside every test budget and
//! lets the front door pass `SOLDR_NEXTEST_WRAPPER_NO_LAZY_BUILD=1` so the
//! wrapper shim fails fast if the binary is still absent.

use crate::core::CommandEnvExt as _;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use crate::core::SoldrError;
use soldr_core::cargo_args::{CargoProfile, ParsedCargoInvocation};

const WRAPPER_PACKAGE: &str = "soldr-nextest-wrapper";
const NEXTEST_CONFIG_REL: &str = ".config/nextest.toml";
const WRAPPER_SHIM_MARKER: &str = "nextest_wrapper.sh";

/// Lockfile / offline enforcement mode forwarded from the outer `nextest run`
/// invocation onto the wrapper prebuild (`ADV-7-12`, forge-ci/soldr#5834).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum CargoLockMode {
    #[default]
    Default,
    Locked,
    Frozen,
    Offline,
}

impl CargoLockMode {
    fn from_cargo_args(args: &[String]) -> Self {
        let mut frozen = false;
        let mut locked = false;
        let mut offline = false;
        for arg in args {
            if arg == "--" {
                break;
            }
            match arg.as_str() {
                "--frozen" => frozen = true,
                "--locked" => locked = true,
                "--offline" => offline = true,
                _ => {}
            }
        }
        if frozen || (locked && offline) {
            Self::Frozen
        } else if locked {
            Self::Locked
        } else if offline {
            Self::Offline
        } else {
            Self::Default
        }
    }

    fn as_offline_policy(self) -> crate::core::tools::cargo::OfflinePolicy {
        match self {
            Self::Default => crate::core::tools::cargo::OfflinePolicy::Online,
            Self::Locked => crate::core::tools::cargo::OfflinePolicy::Locked,
            Self::Frozen => crate::core::tools::cargo::OfflinePolicy::Frozen,
            Self::Offline => crate::core::tools::cargo::OfflinePolicy::Offline,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PrebuildPlan {
    pub(super) wrapper_path: PathBuf,
    pub(super) profile_dir: PathBuf,
    pub(super) build_args: Vec<String>,
    workspace_root: PathBuf,
    profile_name: String,
    target: Option<String>,
    target_dir: PathBuf,
    manifest_path: Option<PathBuf>,
    lock_mode: CargoLockMode,
    config_overrides: Vec<crate::core::tools::cargo::CargoConfigOverride>,
}

impl PrebuildPlan {
    #[cfg(test)]
    fn rendered_args(&self) -> Vec<String> {
        let packages = [WRAPPER_PACKAGE.to_string()];
        crate::core::tools::cargo::Cargo::ambient()
            .rendered_args(crate::core::tools::cargo::CargoRequest::Build(
                crate::core::tools::cargo::BuildRequest {
                    package_scope: crate::core::tools::cargo::PackageScope::Packages(&packages),
                    target_filter: crate::core::tools::cargo::TargetFilter::Bin(WRAPPER_PACKAGE),
                    target: self.target.as_deref(),
                    profile: crate::core::tools::cargo::BuildProfile::Named(&self.profile_name),
                    offline: self.lock_mode.as_offline_policy(),
                    target_dir: Some(&self.target_dir),
                    manifest_path: self.manifest_path.as_deref(),
                    config_overrides: &self.config_overrides,
                    ..crate::core::tools::cargo::BuildRequest::default()
                },
            ))
            .into_iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    fn execute_prebuild(
        &self,
        cargo: &Path,
        parent_command: &std::process::Command,
    ) -> Result<std::process::ExitStatus, SoldrError> {
        let packages = [WRAPPER_PACKAGE.to_string()];
        let mut overlay = crate::core::tools::ToolEnvOverlay::new();
        overlay.extend_from_command(parent_command);
        let client = crate::core::tools::cargo::Cargo::with_options(
            crate::core::tools::cargo::CargoOptions {
                executable: crate::core::tools::cargo::CargoExecutable::Path(cargo),
                env_kind: crate::core::tools::cargo::CargoEnvKind::ChildCargo {
                    wrapper: crate::core::WrapperEnvAction::Inherit,
                    scrub_cache_lifecycle: false,
                },
                working_dir: parent_command.get_current_dir(),
                env_overlay: Some(&overlay),
                deadline: crate::core::tools::cargo::CargoDeadline::Custom(
                    crate::platform::wait::LONG_CHILD,
                ),
                ..crate::core::tools::cargo::CargoOptions::default()
            },
        );
        crate::cli_runtime::drive_sync_tool(
            client.build_status(crate::core::tools::cargo::BuildRequest {
                package_scope: crate::core::tools::cargo::PackageScope::Packages(&packages),
                target_filter: crate::core::tools::cargo::TargetFilter::Bin(WRAPPER_PACKAGE),
                target: self.target.as_deref(),
                profile: crate::core::tools::cargo::BuildProfile::Named(&self.profile_name),
                offline: self.lock_mode.as_offline_policy(),
                target_dir: Some(&self.target_dir),
                manifest_path: self.manifest_path.as_deref(),
                config_overrides: &self.config_overrides,
                ..crate::core::tools::cargo::BuildRequest::default()
            }),
            crate::platform::wait::LONG_CHILD.saturating_add(std::time::Duration::from_secs(30)),
        )
        .map_err(|err| {
            SoldrError::Other(format!(
                "failed to prebuild {WRAPPER_PACKAGE} before nextest: {err}"
            ))
        })?
        .map_err(|err| {
            crate::cli_runtime::cargo_err(
                &format!("failed to prebuild {WRAPPER_PACKAGE} before nextest"),
                err,
            )
        })
    }

    /// True when the prebuilt wrapper is missing or older than any source/manifest
    /// file in `crates/soldr-nextest-wrapper/` (`ADV-7-12`).
    pub(super) fn needs_rebuild(&self) -> bool {
        if !self.wrapper_path.is_file() {
            return true;
        }
        let Ok(binary_mtime) = std::fs::metadata(&self.wrapper_path).and_then(|m| m.modified())
        else {
            return true;
        };
        let pkg_root = self.workspace_root.join("crates").join(WRAPPER_PACKAGE);
        newest_mtime_in_wrapper_package(&pkg_root).is_some_and(|src_mtime| src_mtime > binary_mtime)
    }
}

fn newest_mtime_in_wrapper_package(pkg_root: &Path) -> Option<std::time::SystemTime> {
    let mut newest: Option<std::time::SystemTime> = None;
    let mut visit = |path: &Path| {
        if let Ok(mtime) = std::fs::metadata(path).and_then(|m| m.modified()) {
            if newest.is_none_or(|current| mtime > current) {
                newest = Some(mtime);
            }
        }
    };
    visit(&pkg_root.join("Cargo.toml"));
    let mut stack = vec![pkg_root.join("src")];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.is_file() {
                visit(&path);
            }
        }
    }
    newest
}

/// Canonicalize `path` by resolving its deepest existing ancestor so a
/// symlinked worktree root produces the same `--target-dir` Cargo resolves
/// even before `target/` exists on disk (`ADV-7-12`).
fn canonicalize_existing_prefix(path: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }
    let mut suffix: Vec<std::ffi::OsString> = Vec::new();
    let mut current = path;
    while let Some(parent) = current.parent() {
        if let Some(name) = current.file_name() {
            suffix.push(name.to_os_string());
        }
        if let Ok(canon_parent) = std::fs::canonicalize(parent) {
            let mut out = canon_parent;
            for part in suffix.into_iter().rev() {
                out.push(part);
            }
            return out;
        }
        current = parent;
    }
    path.to_path_buf()
}

/// Build `soldr-nextest-wrapper` ahead of `cargo nextest run` when this
/// workspace uses `nextest_wrapper.sh` and the binary is not yet present.
pub(super) fn ensure_prebuilt_if_needed(
    prepared: &super::PreparedCargo,
    command: &mut std::process::Command,
) -> Result<(), SoldrError> {
    if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
        return Ok(());
    }
    if crate::core::EnvKey::SoldrNextestNativeWrapper
        .get_os()
        .is_some_and(|value| !value.is_empty())
    {
        return Ok(());
    }
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let env_target_dir = command_env_or_process(command, crate::core::EnvKey::CargoTargetDir);
    let env_target = command_env_or_process(command, crate::core::EnvKey::CargoBuildTarget);
    let mirror_config =
        command_env_or_process(command, crate::core::EnvKey::ForgeCargoMirrorConfig);
    let Some(plan) = plan_prebuild_with_mirror(
        &prepared.args,
        &cwd,
        env_target_dir.as_deref(),
        env_target.as_deref(),
        mirror_config.as_deref(),
    ) else {
        return Ok(());
    };
    if plan.needs_rebuild() {
        eprintln!(
            "soldr: prebuilding {WRAPPER_PACKAGE} into {} (soldr#4211)",
            plan.profile_dir.display()
        );
        let status = plan.execute_prebuild(&prepared.cargo, command)?;
        if !status.success() {
            return Err(SoldrError::Other(format!(
                "prebuilding {WRAPPER_PACKAGE} before nextest exited with {}",
                status.code().unwrap_or(1)
            )));
        }
    }
    command.env_key(crate::core::EnvKey::SoldrNextestWrapperNoLazyBuild, "1");
    Ok(())
}

fn command_env_or_process(
    command: &std::process::Command,
    key: crate::core::EnvKey,
) -> Option<String> {
    if let Some((_, value)) = command.get_envs().find(|(k, _)| key.matches(k)) {
        return value
            .and_then(OsStr::to_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
    }
    key.var()
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Pure planner for unit tests and production dispatch.
#[cfg(test)]
pub(super) fn plan_prebuild(
    args: &[String],
    cwd: &Path,
    env_target_dir: Option<&str>,
    env_target: Option<&str>,
) -> Option<PrebuildPlan> {
    let mirror_config = crate::core::EnvKey::ForgeCargoMirrorConfig
        .var()
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    plan_prebuild_with_mirror(
        args,
        cwd,
        env_target_dir,
        env_target,
        mirror_config.as_deref(),
    )
}

fn collect_forwarded_config_overrides(
    forwarded_configs: &[String],
    mirror_config: Option<&str>,
) -> Vec<crate::core::tools::cargo::CargoConfigOverride> {
    let mut config_overrides = Vec::new();
    let mut forwarded_values = Vec::new();
    let mut idx = 0;
    while idx < forwarded_configs.len() {
        let token = &forwarded_configs[idx];
        if token == "--config" {
            if let Some(value) = forwarded_configs.get(idx + 1) {
                forwarded_values.push(value.as_str());
                idx += 2;
                continue;
            }
        } else if let Some(value) = token.strip_prefix("--config=") {
            forwarded_values.push(value);
        }
        idx += 1;
    }
    if let Some(mirror) = mirror_config.map(str::trim).filter(|s| !s.is_empty()) {
        if !forwarded_values.contains(&mirror) {
            if let Ok(parsed_override) =
                crate::core::tools::cargo::CargoConfigOverride::parse(mirror)
            {
                config_overrides.push(parsed_override);
            }
        }
    }
    for value in forwarded_values {
        if let Ok(parsed_override) = crate::core::tools::cargo::CargoConfigOverride::parse(value) {
            config_overrides.push(parsed_override);
        }
    }
    config_overrides
}

fn plan_prebuild_with_mirror(
    args: &[String],
    cwd: &Path,
    env_target_dir: Option<&str>,
    env_target: Option<&str>,
    mirror_config: Option<&str>,
) -> Option<PrebuildPlan> {
    let parsed = ParsedCargoInvocation::parse(args);
    if !parsed.is_executing_nextest_run() {
        return None;
    }
    let search_start = parsed
        .manifest_path
        .as_deref()
        .and_then(|manifest| Path::new(manifest).parent())
        .map(|parent| {
            if parent.is_absolute() {
                parent.to_path_buf()
            } else {
                cwd.join(parent)
            }
        })
        .unwrap_or_else(|| cwd.to_path_buf());
    let workspace_root =
        canonicalize_existing_prefix(&find_nextest_wrapper_workspace(&search_start)?);
    let canonical_cwd = canonicalize_existing_prefix(cwd);

    let target_dir_raw = parsed
        .target_dir
        .as_deref()
        .or(env_target_dir)
        .map(PathBuf::from)
        .unwrap_or_else(|| workspace_root.join("target"));
    let target_dir = canonicalize_existing_prefix(&if target_dir_raw.is_absolute() {
        target_dir_raw
    } else {
        canonical_cwd.join(target_dir_raw)
    });
    // ADV-7-12: resolve target consistently across CLI `--target`,
    // `CARGO_BUILD_TARGET`, and `.cargo/config.toml` `[build].target`.
    let resolved_target = crate::target_lifecycle::resolve_cargo_build_target(
        parsed.first_target(),
        env_target,
        Some(&workspace_root),
    );
    let triple = resolved_target.as_ref().map(|r| r.target.as_str());
    let lock_mode = CargoLockMode::from_cargo_args(args);
    let cargo_profile = parsed.effective_profile().unwrap_or(CargoProfile::Test);
    let profile_dir_name = cargo_profile.target_dir_name();

    let mut profile_dir = target_dir.clone();
    if let Some(triple) = triple {
        profile_dir.push(triple);
    }
    profile_dir.push(profile_dir_name);

    // soldr#5766 (META-06): forward FORGE_CARGO_MIRROR_CONFIG and any Cargo
    // `--config` overrides from the nextest invocation onto the wrapper
    // prebuild (all placed post-subcommand, mirror first so caller overrides
    // win, matching `append_child_cargo_args_with_mirror` / soldr#5688).
    let pre_separator_end = args
        .iter()
        .position(|arg| arg == "--")
        .unwrap_or(args.len());
    let (_, forwarded_configs) = super::extract_config_args(&args[..pre_separator_end]);
    let config_overrides = collect_forwarded_config_overrides(&forwarded_configs, mirror_config);

    let wrapper_path = profile_dir.join(WRAPPER_PACKAGE);
    let profile_name = cargo_profile.as_str().to_string();
    let manifest_path = parsed.manifest_path.as_deref().map(PathBuf::from);
    let packages = [WRAPPER_PACKAGE.to_string()];
    let build_args: Vec<String> = crate::core::tools::cargo::Cargo::ambient()
        .rendered_args(crate::core::tools::cargo::CargoRequest::Build(
            crate::core::tools::cargo::BuildRequest {
                package_scope: crate::core::tools::cargo::PackageScope::Packages(&packages),
                target_filter: crate::core::tools::cargo::TargetFilter::Bin(WRAPPER_PACKAGE),
                target: triple,
                profile: crate::core::tools::cargo::BuildProfile::Named(&profile_name),
                offline: lock_mode.as_offline_policy(),
                target_dir: Some(&target_dir),
                manifest_path: manifest_path.as_deref(),
                config_overrides: &config_overrides,
                ..crate::core::tools::cargo::BuildRequest::default()
            },
        ))
        .into_iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();

    Some(PrebuildPlan {
        wrapper_path,
        profile_dir,
        build_args,
        workspace_root,
        profile_name,
        target: triple.map(str::to_owned),
        target_dir,
        manifest_path,
        lock_mode,
        config_overrides,
    })
}

fn find_nextest_wrapper_workspace(start: &Path) -> Option<PathBuf> {
    let mut current = Some(start);
    while let Some(dir) = current {
        let config_path = dir.join(NEXTEST_CONFIG_REL);
        let wrapper_manifest = dir.join("crates").join(WRAPPER_PACKAGE).join("Cargo.toml");
        if config_path.is_file() && wrapper_manifest.is_file() {
            if let Ok(text) = std::fs::read_to_string(&config_path) {
                if text.contains(WRAPPER_SHIM_MARKER) {
                    return Some(dir.to_path_buf());
                }
            }
        }
        current = dir.parent();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seed_workspace(root: &Path) {
        std::fs::create_dir_all(root.join(".config")).unwrap();
        std::fs::write(
            root.join(".config/nextest.toml"),
            "command = { command-line = \".github/scripts/nextest_wrapper.sh\" }\n",
        )
        .unwrap();
        std::fs::create_dir_all(root.join("crates/soldr-nextest-wrapper")).unwrap();
        std::fs::write(
            root.join("crates/soldr-nextest-wrapper/Cargo.toml"),
            "[package]\nname = \"soldr-nextest-wrapper\"\n",
        )
        .unwrap();
    }

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|v| (*v).to_string()).collect()
    }

    #[test]
    fn scoped_nextest_run_plans_prebuild_for_default_test_profile() {
        let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        seed_workspace(tmp.path());
        let plan = plan_prebuild_with_mirror(
            &s(&["nextest", "run", "-p", "soldr-cli", "--lib"]),
            tmp.path(),
            None,
            None,
            None,
        )
        .expect("plan");
        assert_eq!(
            plan.wrapper_path,
            tmp.path().join("target/debug/soldr-nextest-wrapper")
        );
        assert_eq!(
            plan.build_args,
            s(&[
                "build",
                "-p",
                "soldr-nextest-wrapper",
                "--bin",
                "soldr-nextest-wrapper",
                "--profile",
                "test",
                "--target-dir",
                &tmp.path().join("target").to_string_lossy(),
            ])
        );
    }

    #[test]
    fn custom_profile_target_and_target_dir_are_mirrored() {
        let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        seed_workspace(tmp.path());
        let custom_target = tmp.path().join("custom-target");
        let plan = plan_prebuild(
            &s(&[
                "nextest",
                "run",
                "--cargo-profile",
                "ci-nextest",
                "--target=x86_64-unknown-linux-gnu",
                "--target-dir",
                &custom_target.to_string_lossy(),
                "-p",
                "soldr-cli",
            ]),
            tmp.path(),
            None,
            None,
        )
        .expect("plan");
        assert_eq!(
            plan.wrapper_path,
            custom_target.join("x86_64-unknown-linux-gnu/ci-nextest/soldr-nextest-wrapper")
        );
        assert!(plan
            .build_args
            .windows(2)
            .any(|w| w == ["--profile", "ci-nextest"]));
        assert!(plan
            .build_args
            .windows(2)
            .any(|w| w == ["--target", "x86_64-unknown-linux-gnu"]));
    }

    #[test]
    fn non_run_archive_list_and_other_repos_skip_prebuild() {
        let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        seed_workspace(tmp.path());
        assert!(plan_prebuild(
            &s(&["nextest", "run", "--no-run", "-p", "soldr-cli"]),
            tmp.path(),
            None,
            None
        )
        .is_none());
        assert!(plan_prebuild(
            &s(&["nextest", "run", "--archive-file", "tests.tar.zst"]),
            tmp.path(),
            None,
            None
        )
        .is_none());
        assert!(plan_prebuild(&s(&["nextest", "run", "--list"]), tmp.path(), None, None).is_none());
        assert!(plan_prebuild(&s(&["test", "-p", "soldr-cli"]), tmp.path(), None, None).is_none());

        let other = kernal_api::fs::TemporaryDirectory::new().unwrap();
        assert!(plan_prebuild(
            &s(&["nextest", "run", "-p", "foo"]),
            other.path(),
            None,
            None
        )
        .is_none());
    }

    /// forge-ci/soldr#5132: leading `--manifest-path` before `nextest run` and
    /// `--cargo-profile bench` resolving to `target/release/`.
    #[test]
    fn issue_5132_leading_manifest_path_and_bench_profile_dir() {
        let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        seed_workspace(tmp.path());
        let manifest = tmp.path().join("Cargo.toml");
        let plan = plan_prebuild(
            &s(&[
                "--manifest-path",
                &manifest.to_string_lossy(),
                "nextest",
                "run",
                "-p",
                "soldr-cli",
            ]),
            tmp.path(),
            None,
            None,
        )
        .expect("leading --manifest-path before nextest run must produce a prebuild plan");
        assert_eq!(
            plan.wrapper_path,
            tmp.path().join("target/debug/soldr-nextest-wrapper")
        );

        let bench_plan = plan_prebuild(
            &s(&["nextest", "run", "--cargo-profile", "bench"]),
            tmp.path(),
            None,
            None,
        )
        .expect("bench profile plan");
        assert_eq!(
            bench_plan.wrapper_path,
            tmp.path().join("target/release/soldr-nextest-wrapper")
        );
    }

    // soldr#5766 (META-06): nextest wrapper prebuild must forward `--config`
    // overrides from the prepared nextest invocation and `FORGE_CARGO_MIRROR_CONFIG`
    // so prebuild and `nextest run` share identical Cargo config / registry sources.
    #[test]
    fn meta_06_prebuild_forwards_config_overrides_and_mirror_config() {
        let _lock = crate::TEST_PROCESS_ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        seed_workspace(tmp.path());
        let mirror = tmp.path().join("forge-mirror.toml");
        let _mirror_guard =
            crate::EnvVarGuard::set(crate::core::EnvKey::ForgeCargoMirrorConfig, &mirror);

        let lzma_cfg = "target.x86_64-unknown-linux-gnu.lzma.rustc-link-lib=[\"static=lzma\"]";
        let plan = plan_prebuild(
            &s(&[
                "nextest",
                "run",
                "--config",
                lzma_cfg,
                "-p",
                "soldr-cli",
                "--lib",
            ]),
            tmp.path(),
            None,
            None,
        )
        .expect("plan");

        let mirror_str = mirror.to_string_lossy();
        assert!(
            plan.build_args
                .windows(2)
                .any(|w| w == ["--config", mirror_str.as_ref()]),
            "META-06: prebuild build_args missing FORGE_CARGO_MIRROR_CONFIG: {:?}",
            plan.build_args
        );
        assert!(
            plan.build_args
                .windows(2)
                .any(|w| w == ["--config", lzma_cfg]),
            "META-06: prebuild build_args dropped --config override: {:?}",
            plan.build_args
        );
        let rendered_args = plan.rendered_args();
        assert!(
            rendered_args
                .windows(2)
                .any(|w| w == ["--config", mirror_str.as_ref()]),
            "META-06: render_command missing FORGE_CARGO_MIRROR_CONFIG: {rendered_args:?}"
        );
        assert!(
            rendered_args
                .windows(2)
                .any(|w| w == ["--config", lzma_cfg]),
            "META-06: render_command dropped --config override: {rendered_args:?}"
        );
    }

    #[test]
    fn adv_7_12_reads_cargo_config_target_canonicalizes_symlink_and_forwards_lock_flags() {
        let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
        let real_ws = tmp.path().join("real-ws");
        std::fs::create_dir_all(real_ws.join(".cargo")).expect("mkdir .cargo");
        seed_workspace(&real_ws);
        std::fs::write(
            real_ws.join(".cargo/config.toml"),
            "[build]\ntarget = \"x86_64-unknown-linux-gnu\"\n",
        )
        .expect("write config.toml");

        let link_ws = tmp.path().join("link-ws");
        let ws_under_test =
            if crate::platform::fs::links::create(&real_ws.to_string_lossy(), &link_ws, true)
                .is_ok()
            {
                link_ws
            } else {
                real_ws.clone()
            };

        let plan = plan_prebuild_with_mirror(
            &s(&["nextest", "run", "--locked", "-p", "soldr-cli", "--lib"]),
            &ws_under_test,
            None,
            None,
            None,
        )
        .expect("plan");

        let canon_real = std::fs::canonicalize(&real_ws).unwrap_or(real_ws);
        assert_eq!(
            plan.target_dir,
            canon_real.join("target"),
            "ADV-7-12: --target-dir must be canonicalized under symlinked worktree"
        );
        assert_eq!(
            plan.wrapper_path,
            canon_real.join("target/x86_64-unknown-linux-gnu/debug/soldr-nextest-wrapper"),
            "ADV-7-12: wrapper_path must honor .cargo/config.toml [build].target"
        );
        assert!(
            plan.build_args.iter().any(|a| a == "--locked"),
            "ADV-7-12: --locked must be forwarded: {:?}",
            plan.build_args
        );
        let rendered_args = plan.rendered_args();
        assert!(
            rendered_args.iter().any(|a| a == "--locked"),
            "ADV-7-12: render_command dropped --locked: {rendered_args:?}"
        );
        assert!(
            rendered_args
                .windows(2)
                .any(|w| w == ["--target", "x86_64-unknown-linux-gnu"]),
            "ADV-7-12: render_command missing .cargo/config.toml [build].target: {rendered_args:?}"
        );
    }
}
