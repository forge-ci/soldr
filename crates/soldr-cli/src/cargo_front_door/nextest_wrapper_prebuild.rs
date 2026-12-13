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

const WRAPPER_PACKAGE: &str = "soldr-nextest-wrapper";
const NEXTEST_CONFIG_REL: &str = ".config/nextest.toml";
const WRAPPER_SHIM_MARKER: &str = "nextest_wrapper.sh";
pub(crate) const NO_LAZY_BUILD_ENV_VAR: &str = "SOLDR_NEXTEST_WRAPPER_NO_LAZY_BUILD";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PrebuildPlan {
    pub(super) wrapper_path: PathBuf,
    pub(super) profile_dir: PathBuf,
    pub(super) build_args: Vec<String>,
}

/// Build `soldr-nextest-wrapper` ahead of `cargo nextest run` when this
/// workspace uses `nextest_wrapper.sh` and the binary is not yet present.
pub(super) fn ensure_prebuilt_if_needed(
    prepared: &mut super::PreparedCargo,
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
    let env_target_dir = command_env_or_process(&prepared.command, "CARGO_TARGET_DIR");
    let env_target = command_env_or_process(&prepared.command, "CARGO_BUILD_TARGET");
    let Some(plan) = plan_prebuild(
        &prepared.args,
        &cwd,
        env_target_dir.as_deref(),
        env_target.as_deref(),
    ) else {
        return Ok(());
    };
    if !plan.wrapper_path.is_file() {
        eprintln!(
            "soldr: prebuilding {WRAPPER_PACKAGE} into {} (soldr#4211)",
            plan.profile_dir.display()
        );
        let mut build = std::process::Command::new(&prepared.cargo);
        build.args(&plan.build_args);
        if let Some(dir) = prepared.command.get_current_dir() {
            build.current_dir(dir);
        }
        for (key, value) in prepared.command.get_envs() {
            match value {
                Some(val) => {
                    build.env(key, val);
                }
                None => {
                    build.env_remove(key);
                }
            }
        }
        let status =
            crate::platform::wait::status_for(&mut build, crate::platform::wait::LONG_CHILD)
                .map_err(|err| {
                    SoldrError::Other(format!(
                        "failed to prebuild {WRAPPER_PACKAGE} before nextest: {err}"
                    ))
                })?;
        if !status.success() {
            return Err(SoldrError::Other(format!(
                "prebuilding {WRAPPER_PACKAGE} before nextest exited with {}",
                status.code().unwrap_or(1)
            )));
        }
    }
    prepared
        .command
        .env_key(crate::core::EnvKey::SoldrNextestWrapperNoLazyBuild, "1");
    Ok(())
}

fn command_env_or_process(command: &std::process::Command, key: &str) -> Option<String> {
    if let Some((_, value)) = command.get_envs().find(|(k, _)| *k == OsStr::new(key)) {
        return value
            .and_then(OsStr::to_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
    }
    std::env::var(key)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Pure planner for unit tests and production dispatch.
pub(super) fn plan_prebuild(
    args: &[String],
    cwd: &Path,
    env_target_dir: Option<&str>,
    env_target: Option<&str>,
) -> Option<PrebuildPlan> {
    let parsed = parse_nextest_run_args(args)?;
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
    let workspace_root = find_nextest_wrapper_workspace(&search_start)?;

    let target_dir_raw = parsed
        .target_dir
        .as_deref()
        .or(env_target_dir)
        .map(PathBuf::from)
        .unwrap_or_else(|| workspace_root.join("target"));
    let target_dir = if target_dir_raw.is_absolute() {
        target_dir_raw
    } else {
        cwd.join(target_dir_raw)
    };
    let triple = parsed.target.as_deref().or(env_target);
    let cargo_profile = parsed.cargo_profile.as_deref().unwrap_or("test");
    let profile_dir_name = match cargo_profile {
        "test" | "dev" => "debug",
        other => other,
    };

    let mut profile_dir = target_dir.clone();
    if let Some(triple) = triple {
        profile_dir.push(triple);
    }
    profile_dir.push(profile_dir_name);

    let wrapper_path = profile_dir.join(WRAPPER_PACKAGE);
    let mut build_args = vec![
        "build".to_string(),
        "-p".to_string(),
        WRAPPER_PACKAGE.to_string(),
        "--bin".to_string(),
        WRAPPER_PACKAGE.to_string(),
        "--profile".to_string(),
        cargo_profile.to_string(),
    ];
    if let Some(triple) = triple {
        build_args.push("--target".to_string());
        build_args.push(triple.to_string());
    }
    build_args.push("--target-dir".to_string());
    build_args.push(target_dir.to_string_lossy().into_owned());
    if let Some(manifest) = parsed.manifest_path {
        build_args.push("--manifest-path".to_string());
        build_args.push(manifest);
    }

    Some(PrebuildPlan {
        wrapper_path,
        profile_dir,
        build_args,
    })
}

#[derive(Debug, Default)]
struct ParsedNextestRun {
    cargo_profile: Option<String>,
    target: Option<String>,
    target_dir: Option<String>,
    manifest_path: Option<String>,
}

fn parse_nextest_run_args(args: &[String]) -> Option<ParsedNextestRun> {
    let mut iter = args.iter().enumerate();
    let mut saw_nextest = false;
    let mut run_index = None;
    for (idx, arg) in &mut iter {
        if arg == "--" {
            return None;
        }
        if !saw_nextest {
            if arg.starts_with('-') || arg.starts_with('+') {
                continue;
            }
            if arg == "nextest" {
                saw_nextest = true;
                continue;
            }
            return None;
        }
        if arg == "run" || arg == "r" {
            run_index = Some(idx);
            break;
        }
        if !arg.starts_with('-') {
            return None;
        }
    }
    let start = run_index? + 1;
    let mut parsed = ParsedNextestRun::default();
    let mut i = start;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--" {
            break;
        }
        match arg {
            "--no-run" | "--list" | "-h" | "--help" | "-V" | "--version" => return None,
            "--archive-file" => return None,
            s if s.starts_with("--archive-file=") => return None,
            "-r" | "--release" => {
                parsed.cargo_profile = Some("release".to_string());
            }
            "--cargo-profile" => {
                i += 1;
                if let Some(val) = args.get(i) {
                    parsed.cargo_profile = Some(val.clone());
                }
            }
            s if s.starts_with("--cargo-profile=") => {
                if let Some(val) = s.strip_prefix("--cargo-profile=") {
                    parsed.cargo_profile = Some(val.to_string());
                }
            }
            "--target" => {
                i += 1;
                if let Some(val) = args.get(i) {
                    parsed.target = Some(val.clone());
                }
            }
            s if s.starts_with("--target=") => {
                if let Some(val) = s.strip_prefix("--target=") {
                    parsed.target = Some(val.to_string());
                }
            }
            "--target-dir" => {
                i += 1;
                if let Some(val) = args.get(i) {
                    parsed.target_dir = Some(val.clone());
                }
            }
            s if s.starts_with("--target-dir=") => {
                if let Some(val) = s.strip_prefix("--target-dir=") {
                    parsed.target_dir = Some(val.to_string());
                }
            }
            "--manifest-path" => {
                i += 1;
                if let Some(val) = args.get(i) {
                    parsed.manifest_path = Some(val.clone());
                }
            }
            s if s.starts_with("--manifest-path=") => {
                if let Some(val) = s.strip_prefix("--manifest-path=") {
                    parsed.manifest_path = Some(val.to_string());
                }
            }
            _ => {}
        }
        i += 1;
    }
    Some(parsed)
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
        let plan = plan_prebuild(
            &s(&["nextest", "run", "-p", "soldr-cli", "--lib"]),
            tmp.path(),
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
}
