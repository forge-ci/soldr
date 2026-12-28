//! Profile selection for the host plan. Unconfigured plans are untouched.
use super::model::{CiTestStageGroup, Invocation, PlanScope, Stage};
use crate::cargo_front_door::canonical::{self, CompilingVerb, Selection};
use crate::cargo_metadata_canonical::{
    profile_from, CanonicalFeatures, CanonicalPackages, CanonicalTarget,
};
use crate::core::SoldrError;
use std::path::Path;

pub(super) fn apply(
    root: &Path,
    invocation: &Invocation,
    host: &str,
    target: &str,
    stages: &mut [Stage],
) -> Result<PlanScope, SoldrError> {
    let scope = &invocation.scope;
    let Some((mut profile, _)) = profile_from(root)? else {
        return Ok(PlanScope {
            packages: scope.packages.clone(),
            exclude: scope.exclude.clone(),
            features: scope.features.clone(),
            all_features: scope.all_features,
            no_default_features: scope.no_default_features,
        });
    };
    let (lint_config, _) = crate::cargo_metadata_soldr::lint_config_from(root)?;
    let dylint_targets = lint_config.dylint_targets;
    // A requested cross target must remain explicit even for an implicit-host
    // profile. The plan's domain already records this intentional override.
    if invocation.requested_target.is_some() {
        profile.target = CanonicalTarget::ExplicitHost;
    }
    let explicit = scope.cargo_args();
    let implicit_host =
        invocation.requested_target.is_none() && profile.target == CanonicalTarget::Implicit;
    for stage in stages {
        if matches!(stage.name.as_str(), "unit-lib-bins" | "unit-guards") {
            if implicit_host {
                strip_target_flag(&mut stage.command);
            }
            continue;
        }
        let verb = match stage.name.as_str() {
            "clippy" => CompilingVerb::Clippy,
            "nextest" | "nextest-compile" => CompilingVerb::NextestRun,
            "nextest-archive" => CompilingVerb::NextestArchive,
            "dylint-workspace" => CompilingVerb::Check,
            _ => continue,
        };
        let (stage_target, stage_explicit) = if stage.name == "dylint-workspace" {
            // Dylint analysis always runs on the host toolchain (`dylint-analysis`
            // domain) and honors declarative `[workspace.metadata.soldr.lint].dylint_targets`
            // (soldr#4776, matching `lint_invocation::build_dylint_steps`).
            let mut dylint_explicit = explicit.clone();
            if let Some(targets) = dylint_targets.as_deref() {
                dylint_explicit.extend(targets.iter().map(|t| t.cargo_flag().to_string()));
            }
            (host, dylint_explicit)
        } else {
            (target, explicit.clone())
        };
        let mut args = canonical::scoped_args(&profile, verb, stage_target, &stage_explicit);
        match stage.name.as_str() {
            "dylint-workspace" => {
                // Keep the frozen Dylint library selection. Only Cargo's
                // workspace selection after the separator is profile-specific.
                let separator = stage
                    .command
                    .iter()
                    .position(|arg| arg == "--")
                    .ok_or_else(|| SoldrError::Other("missing Dylint argument separator".into()))?;
                args.splice(0..1, stage.command[2..=separator].iter().cloned());
            }
            "clippy" => {}
            "nextest" => {
                args.extend(execution_args(&stage.command));
                if invocation.stage == Some(CiTestStageGroup::IntegrationTests) {
                    let include_guards = scope.include_guards_target(root);
                    args.extend([
                        "-E".into(),
                        super::plan::integration_tests_filter_expr(include_guards),
                    ]);
                }
                args.extend(scope.nextest_filter_args());
            }
            _ => args.extend(execution_args(&stage.command)),
        }
        stage.command = vec!["soldr".into(), "cargo".into()];
        stage.command.extend(args);
    }
    let selection = Selection::from_args(
        CompilingVerb::Clippy,
        &canonical::scoped_args(&profile, CompilingVerb::Clippy, target, &explicit),
        &[],
    );
    Ok(PlanScope {
        packages: match selection.packages {
            CanonicalPackages::Workspace => Vec::new(),
            CanonicalPackages::Explicit(packages) => packages,
        },
        exclude: selection.exclude,
        all_features: selection.features == CanonicalFeatures::All,
        features: match selection.features {
            CanonicalFeatures::All => Vec::new(),
            CanonicalFeatures::Explicit(features) => features,
        },
        no_default_features: !selection.default_features,
    })
}

/// Cargo's implicit-host artifacts live directly under target/, not target/host/.
pub(super) fn stable_target_dir(
    root: &Path,
    invocation: &Invocation,
    target_root: &Path,
    target: &str,
) -> Result<std::path::PathBuf, SoldrError> {
    let implicit = invocation.requested_target.is_none()
        && profile_from(root)?
            .is_some_and(|(profile, _)| profile.target == CanonicalTarget::Implicit);
    Ok(if implicit {
        target_root.to_path_buf()
    } else {
        target_root.join(target)
    })
}

fn strip_target_flag(command: &mut Vec<String>) {
    let mut filtered = Vec::with_capacity(command.len());
    let mut iter = std::mem::take(command).into_iter();
    let mut past_sep = false;
    while let Some(arg) = iter.next() {
        if arg == "--" {
            past_sep = true;
            filtered.push(arg);
            continue;
        }
        if !past_sep && arg == "--target" {
            let _ = iter.next();
            continue;
        }
        filtered.push(arg);
    }
    *command = filtered;
}

fn execution_args(command: &[String]) -> Vec<String> {
    let mut execution = Vec::new();
    let mut iter = command.iter().take_while(|arg| arg.as_str() != "--");
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--no-run" | "--no-fail-fast" => execution.push(arg.clone()),
            value if value.starts_with("--no-tests=") => execution.push(arg.clone()),
            "--test-threads" | "--archive-file" | "--archive-format" | "--profile"
            | "--no-tests" => {
                execution.push(arg.clone());
                execution.extend(iter.next().cloned());
            }
            _ => {}
        }
    }
    execution
}

#[cfg(test)]
mod tests {
    use super::super::model::{OutputFormat, Scope, StageMetrics};
    use super::*;

    fn stage(name: &str, args: &[&str]) -> Stage {
        Stage {
            name: name.into(),
            domain: "stable",
            kind: crate::core::CiTestStage::Compiler,
            command: args.iter().map(|arg| (*arg).into()).collect(),
            working_directory: ".".into(),
            depends_on: Vec::new(),
            concurrency_group: None,
            executes_compiler: true,
            metrics: StageMetrics {
                wall_time_ms: None,
                bytes: None,
                zccache_counters: None,
            },
        }
    }

    fn invocation() -> Invocation {
        Invocation {
            explain: true,
            format: OutputFormat::Json,
            scope: Scope::default(),
            requested_target: None,
            no_run: false,
            skip_attested_lint: false,
            stage: None,
            nextest_profile: super::super::model::NextestProfileMode::Auto,
            receipt_path: None,
        }
    }

    #[test]
    fn canonical_ci_plan_clippy_and_test_steps_share_the_profile() {
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        for selection in [
            "features = 'all'\npackages = 'workspace'\nexclude = ['skip']",
            "features = ['b', 'a']\npackages = ['b', 'a']\ndefault-features = false\ndev-targets = false\ntarget = 'implicit'",
        ] {
            std::fs::write(dir.path().join("Cargo.toml"), format!("[workspace.metadata.soldr.cargo]\n{selection}\nclippy-args = ['-W', 'clippy::all']")).unwrap();
            let (profile, _) = profile_from(dir.path()).unwrap().unwrap();
            let mut stages = [stage("clippy", &[]), stage("nextest-compile", &["--no-run"]),
                stage("nextest", &["--no-fail-fast", "--test-threads", "4"]),
                stage("nextest-archive", &["--archive-file", "tests.tar.zst", "--archive-format", "tar-zst"])];
            let scope = apply(dir.path(), &invocation(), "host", "host", &mut stages).unwrap();
            let expected: Vec<String> = canonical::command(&profile, CompilingVerb::Clippy, "host")
                .split_whitespace().map(str::to_owned).collect();
            assert_eq!(stages[0].command, expected);
            for (index, verb) in [(1, CompilingVerb::NextestRun), (2, CompilingVerb::NextestRun), (3, CompilingVerb::NextestArchive)] {
                let args = &stages[index].command[2..];
                assert!(Selection::from_args(verb, args, &[]).drift(&profile).is_empty(), "{args:?}");
            }
            assert_eq!(scope.all_features, profile.features == CanonicalFeatures::All);
            assert_eq!(scope.no_default_features, !profile.default_features);
            assert!(stages[1].command.ends_with(&["--no-run".into()]));
            assert!(!stages[1].command.contains(&"--test-threads".into()));
            assert!(stages[2].command.contains(&"--no-fail-fast".into()));
            assert!(stages[2].command.ends_with(&["--test-threads".into(), "4".into()]));
            assert!(stages[3].command.contains(&"tests.tar.zst".into()));
        }
    }

    #[test]
    fn canonical_ci_plan_without_profile_is_byte_for_byte_unchanged() {
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        std::fs::write(dir.path().join("Cargo.toml"), "[workspace]\nmembers = []").unwrap();
        let mut stages = [
            stage(
                "clippy",
                &[
                    "soldr",
                    "cargo",
                    "clippy",
                    "--workspace",
                    "--all-targets",
                    "--target",
                    "host",
                    "--",
                    "-D",
                    "warnings",
                ],
            ),
            stage(
                "nextest",
                &[
                    "soldr",
                    "cargo",
                    "nextest",
                    "run",
                    "--workspace",
                    "--lib",
                    "--tests",
                    "--target",
                    "host",
                    "--test-threads",
                    "4",
                ],
            ),
        ];
        let before = serde_json::to_value(&stages).unwrap();
        apply(dir.path(), &invocation(), "host", "host", &mut stages).unwrap();
        assert_eq!(serde_json::to_value(&stages).unwrap(), before);
    }

    #[test]
    fn canonical_ci_repeating_canonical_scope_does_not_duplicate_flags() {
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        std::fs::write(dir.path().join("Cargo.toml"), "[workspace.metadata.soldr.cargo]\ndefault-features = false\npackages = ['a']\nfeatures = ['base']").unwrap();
        let mut invocation = invocation();
        invocation.scope.packages = vec!["a".into()];
        invocation.scope.features = vec!["base".into()];
        invocation.scope.no_default_features = true;
        let mut stages = [stage("clippy", &[])];
        apply(dir.path(), &invocation, "host", "host", &mut stages).unwrap();
        let args = &stages[0].command;
        assert_eq!(
            args.iter()
                .filter(|arg| *arg == "--no-default-features")
                .count(),
            1
        );
        assert!(!args.contains(&"-p".into()));
        assert_eq!(args.iter().filter(|arg| *arg == "--features").count(), 1);
    }

    #[test]
    fn canonical_ci_explicit_scope_reaches_runtime_enforcement() {
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "[workspace.metadata.soldr.cargo]\nfeatures = ['base']",
        )
        .unwrap();
        let mut invocation = invocation();
        invocation.scope.packages = vec!["a".into()];
        invocation.scope.features = vec!["extra".into()];
        let mut stages = [stage("clippy", &[])];
        apply(dir.path(), &invocation, "host", "host", &mut stages).unwrap();
        let args = &stages[0].command;
        assert!(args.windows(2).any(|w| w == ["--package", "a"]));
        assert!(args.windows(2).any(|w| w == ["--features", "extra"]));
        assert_eq!(&args[args.len() - 3..], ["--", "-D", "warnings"]);
    }

    #[test]
    fn canonical_ci_preserves_nextest_filters_and_passthrough_args() {
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "[workspace.metadata.soldr.cargo]\npackages = 'workspace'\n",
        )
        .unwrap();
        let mut invocation = invocation();
        invocation.scope.filter_exprs = vec!["test(foo)".into()];
        invocation.scope.test_names = vec!["bar_case".into()];
        invocation.scope.passthrough =
            vec!["--nocapture".into(), "--test-threads".into(), "1".into()];
        let mut stages = [stage(
            "nextest",
            &[
                "soldr",
                "cargo",
                "nextest",
                "run",
                "--no-fail-fast",
                "--test-threads",
                "4",
                "-E",
                "test(foo)",
                "bar_case",
                "--",
                "--nocapture",
                "--test-threads",
                "1",
            ],
        )];
        apply(dir.path(), &invocation, "host", "host", &mut stages).unwrap();
        let args = &stages[0].command;
        assert!(args.windows(2).any(|w| w == ["--test-threads", "4"]));
        assert!(args.windows(2).any(|w| w == ["-E", "test(foo)"]));
        assert!(args.contains(&"bar_case".to_string()));
        assert_eq!(
            &args[args.len() - 4..],
            ["--", "--nocapture", "--test-threads", "1"],
            "passthrough args must be preserved verbatim at the end: {args:?}"
        );
    }

    #[test]
    fn canonical_ci_dylint_workspace_preserves_dylint_targets_and_host_triple() {
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "[workspace]\nmembers = []\n\
             [workspace.metadata.soldr.lint]\ndylint_targets = ['lib', 'bins']\n\
             [workspace.metadata.soldr.cargo]\npackages = 'workspace'\ndev-targets = true\n",
        )
        .unwrap();
        let mut inv = invocation();
        inv.requested_target = Some("aarch64-apple-darwin".into());
        let mut stages = [
            stage("clippy", &[]),
            stage(
                "dylint-workspace",
                &[
                    "soldr",
                    "cargo",
                    "dylint",
                    "--no-build",
                    "--lib-path",
                    "/tmp/lib.so",
                    "--",
                    "--workspace",
                    "--lib",
                    "--bins",
                ],
            ),
        ];
        apply(
            dir.path(),
            &inv,
            "x86_64-unknown-linux-gnu",
            "aarch64-apple-darwin",
            &mut stages,
        )
        .unwrap();
        assert!(
            stages[0].command.contains(&"--all-targets".to_string())
                && stages[0]
                    .command
                    .windows(2)
                    .any(|w| w == ["--target", "aarch64-apple-darwin"]),
            "clippy must keep --all-targets and requested cross target: {:?}",
            stages[0].command
        );
        assert!(
            !stages[1].command.contains(&"--all-targets".to_string()),
            "dylint-workspace must honor dylint_targets instead of --all-targets: {:?}",
            stages[1].command
        );
        assert!(
            stages[1].command.contains(&"--lib".to_string())
                && stages[1].command.contains(&"--bins".to_string())
                && stages[1]
                    .command
                    .windows(2)
                    .any(|w| w == ["--target", "x86_64-unknown-linux-gnu"]),
            "dylint-workspace must preserve --lib --bins and host triple: {:?}",
            stages[1].command
        );
    }
}
