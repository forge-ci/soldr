use crate::ci_test::model::{
    CiTestStageGroup, Invocation, NextestProfileMode, OutputFormat, Scope,
};
use crate::core::SoldrError;

pub(crate) fn parse(args: &[String]) -> Result<Invocation, SoldrError> {
    let mut explain = false;
    let mut format = OutputFormat::Human;
    let mut scope = Scope::default();
    let mut requested_target = None;
    let mut no_run = false;
    let mut skip_attested_lint = false;
    let mut stage = None;
    let mut nextest_profile = NextestProfileMode::Auto;
    let mut receipt_path = None;
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        let next = |flag: &str, index: &mut usize| -> Result<String, SoldrError> {
            *index += 1;
            args.get(*index)
                .cloned()
                .ok_or_else(|| SoldrError::Other(format!("soldr ci-test: {flag} requires a value")))
        };
        match arg {
            "--explain-plan" => explain = true,
            "--no-run" => no_run = true,
            "--skip-attested-lint" => skip_attested_lint = true,
            "--ci-profile" => nextest_profile = NextestProfileMode::Ci,
            "--stage" => set_stage(&mut stage, &next("--stage", &mut index)?)?,
            "--receipt-path" => {
                set_receipt_path(&mut receipt_path, &next("--receipt-path", &mut index)?)?
            }
            "--format" => format = parse_format(&next("--format", &mut index)?)?,
            "--package" | "-p" => scope.packages.push(next("--package", &mut index)?),
            "--exclude" => add_exclude(&mut scope.exclude, next("--exclude", &mut index)?)?,
            "-E" | "--filter-expr" => scope.filter_exprs.push(next("--filter-expr", &mut index)?),
            "--features" => add_features(&mut scope.features, &next("--features", &mut index)?),
            "--all-features" => scope.all_features = true,
            "--no-default-features" => scope.no_default_features = true,
            "--all-targets" | "--workspace" => {
                // Canonical, fixed workspace scope; accepting these harmless
                // spellings makes a copied CI command explain the same plan.
            }
            "--target" => set_target(&mut requested_target, next("--target", &mut index)?)?,
            "--" => {
                scope.passthrough.extend(args[index + 1..].iter().cloned());
                break;
            }
            value if !value.starts_with('-') && !value.starts_with('+') => {
                scope.test_names.push(value.to_string());
            }
            _ => parse_inline_or_reject(
                arg,
                &mut format,
                &mut scope,
                &mut requested_target,
                &mut stage,
                &mut receipt_path,
            )?,
        }
        index += 1;
    }
    if !explain && !matches!(format, OutputFormat::Human) {
        return Err(SoldrError::Other(
            "soldr ci-test: --format is only valid with --explain-plan".into(),
        ));
    }
    validate_stage_flags(stage, no_run, skip_attested_lint)?;
    finalize_scope(&mut scope)?;
    Ok(Invocation {
        explain,
        format,
        scope,
        requested_target,
        no_run,
        skip_attested_lint,
        stage,
        nextest_profile,
        receipt_path,
    })
}

fn parse_inline_or_reject(
    arg: &str,
    format: &mut OutputFormat,
    scope: &mut Scope,
    requested_target: &mut Option<String>,
    stage: &mut Option<CiTestStageGroup>,
    receipt_path: &mut Option<std::path::PathBuf>,
) -> Result<(), SoldrError> {
    if let Some(raw) = arg.strip_prefix("--stage=") {
        return set_stage(stage, raw);
    }
    if let Some(raw) = arg.strip_prefix("--receipt-path=") {
        return set_receipt_path(receipt_path, raw);
    }
    if let Some(raw) = arg.strip_prefix("--format=") {
        *format = parse_format(raw)?;
        return Ok(());
    }
    if let Some(raw) = arg.strip_prefix("--package=") {
        scope.packages.push(raw.into());
        return Ok(());
    }
    if let Some(raw) = arg.strip_prefix("--exclude=") {
        return add_exclude(&mut scope.exclude, raw.into());
    }
    if let Some(raw) = arg.strip_prefix("--filter-expr=") {
        scope.filter_exprs.push(raw.into());
        return Ok(());
    }
    if let Some(raw) = arg.strip_prefix("--features=") {
        add_features(&mut scope.features, raw);
        return Ok(());
    }
    if let Some(raw) = arg.strip_prefix("--target=") {
        return set_target(requested_target, raw.into());
    }
    if matches!(
        arg,
        "--target-dir" | "--profile" | "--toolchain" | "--manifest-path" | "--release"
    ) || arg.starts_with("--target-dir=")
        || arg.starts_with("--profile=")
        || arg.starts_with("--toolchain=")
        || arg.starts_with("--manifest-path=")
        || arg.starts_with('+')
    {
        return Err(incompatible_override(arg));
    }
    Err(SoldrError::Other(format!(
        "soldr test: unsupported option {arg:?}; supported options include --stage, --ci-profile, --target, --no-run, --skip-attested-lint, --package/-p, --exclude, -E/--filter-expr, --features, --all-features, --no-default-features, and -- <nextest args>"
    )))
}

fn set_receipt_path(slot: &mut Option<std::path::PathBuf>, raw: &str) -> Result<(), SoldrError> {
    if slot.is_some() {
        return Err(SoldrError::InvalidConfiguration {
            message: "soldr ci-test: only one --receipt-path is allowed per invocation".into(),
        });
    }
    if raw.trim().is_empty() {
        return Err(SoldrError::InvalidConfiguration {
            message: "soldr ci-test: --receipt-path requires a non-empty path".into(),
        });
    }
    *slot = Some(std::path::PathBuf::from(raw));
    Ok(())
}

fn set_stage(slot: &mut Option<CiTestStageGroup>, raw: &str) -> Result<(), SoldrError> {
    if slot.is_some() {
        return Err(SoldrError::InvalidConfiguration {
            message: "soldr ci-test: only one --stage is allowed per invocation".into(),
        });
    }
    let parsed = CiTestStageGroup::parse(raw).ok_or_else(|| SoldrError::InvalidConfiguration {
        message: format!(
            "soldr ci-test: unknown --stage {raw:?}; expected one of: lint, compile, unit-tests, integration-tests, tests, policy"
        ),
    })?;
    *slot = Some(parsed);
    Ok(())
}

fn validate_stage_flags(
    stage: Option<CiTestStageGroup>,
    no_run: bool,
    skip_attested_lint: bool,
) -> Result<(), SoldrError> {
    let Some(stage) = stage else {
        return Ok(());
    };
    if stage == CiTestStageGroup::Lint && skip_attested_lint {
        return Err(SoldrError::InvalidConfiguration {
            message: "soldr ci-test: --stage lint conflicts with --skip-attested-lint".into(),
        });
    }
    if no_run
        && matches!(
            stage,
            CiTestStageGroup::UnitTests
                | CiTestStageGroup::IntegrationTests
                | CiTestStageGroup::Tests
                | CiTestStageGroup::Policy
        )
    {
        return Err(SoldrError::InvalidConfiguration {
            message: format!(
                "soldr ci-test: --no-run is incompatible with --stage {}; use `--stage compile --no-run` instead",
                stage.as_str()
            ),
        });
    }
    Ok(())
}

fn add_exclude(exclude: &mut Vec<String>, package: String) -> Result<(), SoldrError> {
    if package.is_empty() {
        return Err(SoldrError::InvalidConfiguration {
            message: "soldr ci-test: --exclude requires a non-empty package name".into(),
        });
    }
    exclude.push(package);
    Ok(())
}

fn finalize_scope(scope: &mut Scope) -> Result<(), SoldrError> {
    if scope.all_features && scope.no_default_features {
        return Err(SoldrError::Other(
            "soldr ci-test: --all-features conflicts with --no-default-features".into(),
        ));
    }
    if !scope.packages.is_empty() && !scope.exclude.is_empty() {
        return Err(SoldrError::InvalidConfiguration {
            message: "soldr ci-test: --exclude requires workspace selection and conflicts with --package/-p"
                .into(),
        });
    }
    scope.packages.sort();
    scope.packages.dedup();
    scope.exclude.sort();
    scope.exclude.dedup();
    scope.features.sort();
    scope.features.dedup();
    Ok(())
}

fn parse_format(value: &str) -> Result<OutputFormat, SoldrError> {
    OutputFormat::parse(value).ok_or_else(|| {
        SoldrError::Other(format!(
            "soldr ci-test: unknown --format {value:?}; expected human or json"
        ))
    })
}

fn set_target(slot: &mut Option<String>, value: String) -> Result<(), SoldrError> {
    if slot.is_some() {
        return Err(SoldrError::Other(
            "soldr ci-test: only one --target is allowed per invocation".into(),
        ));
    }
    if value.is_empty() {
        return Err(SoldrError::Other(
            "soldr ci-test: --target requires a non-empty triple".into(),
        ));
    }
    let mut args = vec!["--target".into(), value];
    crate::target_alias::normalize_target_aliases_in_args(&mut args);
    let target = args.pop().expect("target argument exists");
    if !target
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    {
        return Err(SoldrError::Other(format!(
            "soldr ci-test: --target {target:?} must be a Rust target triple, not a path"
        )));
    }
    *slot = Some(target);
    Ok(())
}

fn incompatible_override(option: &str) -> SoldrError {
    SoldrError::Other(format!(
        "soldr ci-test: {option} is incompatible with the frozen validation domain; use `soldr cargo ...` for an explicit toolchain, profile, target-dir, or manifest override"
    ))
}

fn add_features(features: &mut Vec<String>, value: &str) {
    features.extend(
        value
            .split([',', ' '])
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).into()).collect()
    }

    #[test]
    fn accepts_scope_flags() {
        let parsed = parse(&strings(&["-p", "soldr-cli", "--features", "a,b"])).unwrap();
        assert_eq!(parsed.scope.packages, ["soldr-cli"]);
        assert_eq!(parsed.scope.features, ["a", "b"]);
    }

    #[test]
    fn preserves_target_for_validation() {
        let parsed = parse(&strings(&["--target=x86_64-unknown-linux-gnu"])).unwrap();
        assert_eq!(
            parsed.requested_target.as_deref(),
            Some("x86_64-unknown-linux-gnu")
        );
        for override_arg in ["+nightly", "--release"] {
            let error = parse(&strings(&[override_arg])).unwrap_err();
            assert!(error.to_string().contains("frozen validation domain"));
        }
    }

    #[test]
    fn compile_only_accepts_one_normalized_target() {
        let parsed = parse(&strings(&["--no-run", "--target", "mac-arm64"])).unwrap();
        assert!(parsed.no_run);
        assert_eq!(
            parsed.requested_target.as_deref(),
            Some("aarch64-apple-darwin")
        );
        let error = parse(&strings(&["--target", "mac-arm64", "--target", "win-x64"])).unwrap_err();
        assert!(error.to_string().contains("only one --target"));
        let error = parse(&strings(&["--no-run", "--target", "../archive"])).unwrap_err();
        assert!(error.to_string().contains("must be a Rust target triple"));
    }

    #[test]
    fn accepts_nextest_filter_expressions_and_passthrough() {
        let parsed = parse(&strings(&[
            "-p",
            "soldr-daemon",
            "-E",
            "test(/^broker::/)",
            "--",
            "--nocapture",
        ]))
        .unwrap();
        assert_eq!(parsed.scope.packages, ["soldr-daemon"]);
        assert_eq!(parsed.scope.filter_exprs, ["test(/^broker::/)"]);
        assert_eq!(parsed.scope.passthrough, ["--nocapture"]);
        assert!(parsed.scope.has_test_filter());
        assert_eq!(
            parsed.scope.nextest_filter_args(),
            ["-E", "test(/^broker::/)", "--", "--nocapture"]
        );
    }

    #[test]
    fn accepts_skip_attested_lint_flag() {
        let default = parse(&strings(&[])).unwrap();
        assert!(!default.skip_attested_lint);

        let skipped = parse(&strings(&[
            "--skip-attested-lint",
            "--no-run",
            "--target",
            "x86_64-unknown-linux-gnu",
        ]))
        .unwrap();
        assert!(skipped.skip_attested_lint);
        assert!(skipped.no_run);
        assert_eq!(
            skipped.requested_target.as_deref(),
            Some("x86_64-unknown-linux-gnu")
        );
    }

    #[test]
    fn accepts_exclude_flags_and_rejects_package_conflict() {
        let parsed = parse(&strings(&[
            "--no-default-features",
            "--exclude",
            "soldr-ui",
            "--exclude=soldr-ui",
            "--exclude",
            "soldr-agent",
        ]))
        .unwrap();
        assert!(parsed.scope.no_default_features);
        assert_eq!(parsed.scope.exclude, ["soldr-agent", "soldr-ui"]);
        assert_eq!(
            parsed.scope.cargo_args(),
            [
                "--exclude",
                "soldr-agent",
                "--exclude",
                "soldr-ui",
                "--no-default-features",
            ]
        );

        let conflict = parse(&strings(&["-p", "soldr-cli", "--exclude", "soldr-ui"])).unwrap_err();
        assert!(conflict.to_string().contains("--exclude"));

        let empty = parse(&strings(&["--exclude="])).unwrap_err();
        assert!(empty.to_string().contains("non-empty package name"));
    }

    #[test]
    fn parses_all_stage_groups_and_ci_profile_flag() {
        let bare = parse(&strings(&[])).unwrap();
        assert_eq!(bare.stage, None);
        assert_eq!(bare.nextest_profile, NextestProfileMode::Auto);

        for (raw, expected) in [
            ("lint", CiTestStageGroup::Lint),
            ("compile", CiTestStageGroup::Compile),
            ("unit-tests", CiTestStageGroup::UnitTests),
            ("integration-tests", CiTestStageGroup::IntegrationTests),
            ("tests", CiTestStageGroup::Tests),
            ("policy", CiTestStageGroup::Policy),
        ] {
            let split = parse(&strings(&["--stage", raw])).unwrap();
            assert_eq!(split.stage, Some(expected));
            let joined = parse(&strings(&[&format!("--stage={raw}"), "--ci-profile"])).unwrap();
            assert_eq!(joined.stage, Some(expected));
            assert_eq!(joined.nextest_profile, NextestProfileMode::Ci);
        }

        let unknown = parse(&strings(&["--stage", "bogus"])).unwrap_err();
        assert!(unknown.to_string().contains("unknown --stage"));

        let duplicate = parse(&strings(&["--stage", "lint", "--stage", "compile"])).unwrap_err();
        assert!(duplicate.to_string().contains("only one --stage"));

        let lint_conflict =
            parse(&strings(&["--stage", "lint", "--skip-attested-lint"])).unwrap_err();
        assert!(lint_conflict
            .to_string()
            .contains("conflicts with --skip-attested-lint"));

        for no_run_invalid in ["unit-tests", "integration-tests", "tests", "policy"] {
            let err = parse(&strings(&["--stage", no_run_invalid, "--no-run"])).unwrap_err();
            assert!(err.to_string().contains("--no-run is incompatible"));
        }

        let compile_archive = parse(&strings(&["--stage", "compile", "--no-run"])).unwrap();
        assert_eq!(compile_archive.stage, Some(CiTestStageGroup::Compile));
        assert!(compile_archive.no_run);
    }

    #[test]
    fn parses_receipt_path_flag_and_rejects_empty_or_duplicate() {
        let split = parse(&strings(&["--receipt-path", "/tmp/ci-receipt.json"])).unwrap();
        assert_eq!(
            split.receipt_path,
            Some(std::path::PathBuf::from("/tmp/ci-receipt.json"))
        );
        let inline = parse(&strings(&["--receipt-path=/tmp/inline.json"])).unwrap();
        assert_eq!(
            inline.receipt_path,
            Some(std::path::PathBuf::from("/tmp/inline.json"))
        );
        let empty = parse(&strings(&["--receipt-path="])).unwrap_err();
        assert!(empty.to_string().contains("non-empty path"));
        let dup = parse(&strings(&[
            "--receipt-path",
            "/tmp/a.json",
            "--receipt-path",
            "/tmp/b.json",
        ]))
        .unwrap_err();
        assert!(dup.to_string().contains("only one --receipt-path"));
    }
}
