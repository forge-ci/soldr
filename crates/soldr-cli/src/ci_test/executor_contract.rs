//! The frozen executor contract `soldr ci-test` checks before running a
//! plan. Split out of `execute.rs` for the 1,000-line production ceiling.

use super::clippy_fold::clippy_pass_of;
use super::execute::stage_named;
use super::model::{CiTestPlan, CiTestStageGroup, Stage};
use crate::clippy_in_dylint::ClippyPass;
use crate::core::SoldrError;

#[expect(clippy::too_many_lines, reason = "baseline, zackees/ci.yml#229")]
pub(super) fn validate_executor_contract(plan: &CiTestPlan) -> Result<(), SoldrError> {
    if let Some(stage_group) = plan.stage {
        return validate_stage_group_contract(plan, stage_group);
    }
    if plan.skip_attested_lint {
        return validate_skip_attested_lint_contract(plan);
    }
    let mut expected = vec![
        "rustfmt",
        "lint-ci",
        "cargo-deny-bans",
        "cargo-audit",
        "cargo-machete",
    ];
    // Without a `clippy` stage, the Dylint analysis is the one that proves it.
    let pass = clippy_pass_of(&plan.stages);
    let (library_upstream, clippy_proof): (&[&str], _) = match pass {
        ClippyPass::Separate => {
            expected.push("clippy");
            (&["clippy"], "clippy")
        }
        ClippyPass::InDylint => (&super::plan::POLICY_STAGES, "dylint-workspace"),
    };
    expected.extend(
        plan.stages
            .iter()
            .filter(|stage| stage.name.starts_with("dylint-library-"))
            .map(|stage| stage.name.as_str()),
    );
    expected.extend(
        plan.stages
            .iter()
            .filter(|stage| stage.name.starts_with("dylint-cook-"))
            .map(|stage| stage.name.as_str()),
    );
    expected.push("dylint-workspace");
    expected.extend(
        plan.stages
            .iter()
            .filter(|stage| stage.name.starts_with("dylint-test-"))
            .map(|stage| stage.name.as_str()),
    );
    expected.push("nextest-compile");
    if plan.no_run {
        expected.push("nextest-archive");
    } else {
        expected.push("nextest");
    }
    let actual: Vec<&str> = plan
        .stages
        .iter()
        .map(|stage| stage.name.as_str())
        .collect();
    if actual != expected {
        return Err(SoldrError::Other(format!(
            "soldr ci-test: executor/stage inventory drift: expected {expected:?}, got {actual:?}"
        )));
    }
    for (index, stage) in plan.stages.iter().enumerate() {
        for dependency in &stage.depends_on {
            if !plan.stages[..index]
                .iter()
                .any(|candidate| candidate.name == *dependency)
            {
                return Err(SoldrError::Other(format!(
                    "soldr ci-test: stage `{}` has missing or non-prior dependency `{dependency}`",
                    stage.name
                )));
            }
        }
    }
    for preflight in super::plan::PREFLIGHT_STAGES {
        require_dependencies(stage_named(plan, preflight)?, &[])?;
    }
    validate_policy_dependencies(&plan.stages, false)?;
    if pass == ClippyPass::Separate {
        require_dependencies(stage_named(plan, "clippy")?, &super::plan::POLICY_STAGES)?;
    }
    let libraries: Vec<_> = plan
        .stages
        .iter()
        .filter(|stage| stage.name.starts_with("dylint-library-"))
        .collect();
    for (index, stage) in libraries.iter().enumerate() {
        if index == 0 {
            require_dependencies(stage, library_upstream)?;
        } else {
            require_dependencies(stage, &[libraries[index - 1].name.as_str()])?;
        }
    }
    let last_library = libraries
        .last()
        .ok_or_else(|| SoldrError::Other("soldr ci-test: no Dylint libraries".into()))?
        .name
        .as_str();
    // soldr#5466: `dylint-cook-*` stages are retired now that `soldr_dylints`
    // UI tests run via lightweight `compiletest_rs` against the prebuilt
    // `dylint-library` cdylib. Still allow explicit cook stages if a custom
    // synthetic plan injects them, while requiring zero cooks by default.
    let cooks: Vec<_> = plan
        .stages
        .iter()
        .filter(|stage| stage.name.starts_with("dylint-cook-"))
        .collect();
    for (index, stage) in cooks.iter().enumerate() {
        let dependency = if index == 0 {
            last_library
        } else {
            cooks[index - 1].name.as_str()
        };
        require_dependencies(stage, &[dependency])?;
    }
    require_dependencies(
        stage_named(plan, "dylint-workspace")?,
        &[cooks.last().map_or(last_library, |cook| cook.name.as_str())],
    )?;
    let ui_tests: Vec<_> = plan
        .stages
        .iter()
        .filter(|stage| stage.name.starts_with("dylint-test-"))
        .collect();
    if plan.no_run && !ui_tests.is_empty() {
        return Err(SoldrError::Other(
            "soldr ci-test: compile-only plan must not execute Dylint UI tests".into(),
        ));
    }
    if plan.no_run && !cooks.is_empty() {
        return Err(SoldrError::Other(
            "soldr ci-test: compile-only plan must not cook Dylint UI tests".into(),
        ));
    }
    for (index, stage) in ui_tests.iter().enumerate() {
        let dependency = if index == 0 {
            "dylint-workspace"
        } else {
            ui_tests[index - 1].name.as_str()
        };
        require_dependencies(stage, &[dependency])?;
    }
    require_dependencies(stage_named(plan, "nextest-compile")?, &[clippy_proof])?;
    if plan.no_run {
        require_dependencies(
            stage_named(plan, "nextest-archive")?,
            &["nextest-compile", "dylint-workspace"],
        )?;
    } else {
        let nextest = stage_named(plan, "nextest")?;
        require_dependencies(nextest, &["nextest-compile"])?;
        if nextest.executes_compiler {
            return Err(SoldrError::Other(
                "soldr ci-test: Nextest execution must not rebuild its planned test profile after nextest-compile; nested compiler fixtures launched by tests remain allowed".into(),
            ));
        }
        let _last_ui_test = ui_tests
            .last()
            .ok_or_else(|| SoldrError::Other("soldr ci-test: no Dylint UI tests".into()))?;
    }
    Ok(())
}

pub(super) fn validate_policy_dependencies(
    stages: &[Stage],
    skip_attested_lint: bool,
) -> Result<(), SoldrError> {
    let policy_dependencies = super::plan::policy_preflight_dependencies(skip_attested_lint);
    for stage in super::plan::POLICY_STAGES {
        let planned = stages
            .iter()
            .find(|candidate| candidate.name == stage)
            .ok_or_else(|| {
                SoldrError::Other(format!(
                    "soldr ci-test: frozen plan is missing stage {stage:?}"
                ))
            })?;
        require_dependencies(planned, policy_dependencies)?;
    }
    Ok(())
}

pub(super) fn require_dependencies(stage: &Stage, expected: &[&str]) -> Result<(), SoldrError> {
    if stage
        .depends_on
        .iter()
        .map(String::as_str)
        .eq(expected.iter().copied())
    {
        return Ok(());
    }
    Err(SoldrError::Other(format!(
        "soldr ci-test: stage `{}` dependency contract drift: expected {expected:?}, got {:?}",
        stage.name, stage.depends_on
    )))
}

fn validate_skip_attested_lint_contract(plan: &CiTestPlan) -> Result<(), SoldrError> {
    let mut expected = vec![
        "cargo-deny-bans",
        "cargo-audit",
        "cargo-machete",
        "nextest-compile",
    ];
    if plan.no_run {
        expected.push("nextest-archive");
    } else {
        expected.push("nextest");
    }
    let actual: Vec<&str> = plan
        .stages
        .iter()
        .map(|stage| stage.name.as_str())
        .collect();
    if actual != expected {
        return Err(SoldrError::InvalidConfiguration {
            message: format!(
                "soldr ci-test: executor/stage inventory drift (--skip-attested-lint): expected {expected:?}, got {actual:?}"
            ),
        });
    }
    for (index, stage) in plan.stages.iter().enumerate() {
        for dependency in &stage.depends_on {
            if !plan.stages[..index]
                .iter()
                .any(|candidate| candidate.name == *dependency)
            {
                return Err(SoldrError::InvalidConfiguration {
                    message: format!(
                        "soldr ci-test: stage `{}` has missing or non-prior dependency `{dependency}`",
                        stage.name
                    ),
                });
            }
        }
    }
    validate_policy_dependencies(&plan.stages, true)?;
    require_dependencies(
        stage_named(plan, "nextest-compile")?,
        &super::plan::POLICY_STAGES,
    )?;
    if plan.no_run {
        require_dependencies(stage_named(plan, "nextest-archive")?, &["nextest-compile"])?;
    } else {
        let nextest = stage_named(plan, "nextest")?;
        require_dependencies(nextest, &["nextest-compile"])?;
        if nextest.executes_compiler {
            return Err(SoldrError::InvalidConfiguration {
                message: "soldr ci-test: Nextest execution must not rebuild its planned test profile after nextest-compile; nested compiler fixtures launched by tests remain allowed".into(),
            });
        }
    }
    Ok(())
}

fn validate_prior_dependencies(plan: &CiTestPlan) -> Result<(), SoldrError> {
    for (index, stage) in plan.stages.iter().enumerate() {
        for dependency in &stage.depends_on {
            if !plan.stages[..index]
                .iter()
                .any(|candidate| candidate.name == *dependency)
            {
                return Err(SoldrError::InvalidConfiguration {
                    message: format!(
                        "soldr ci-test: stage `{}` has missing or non-prior dependency `{dependency}`",
                        stage.name
                    ),
                });
            }
        }
    }
    Ok(())
}

fn validate_stage_group_contract(
    plan: &CiTestPlan,
    stage_group: CiTestStageGroup,
) -> Result<(), SoldrError> {
    match stage_group {
        CiTestStageGroup::Lint => validate_lint_stage_contract(plan),
        CiTestStageGroup::Compile => validate_compile_stage_contract(plan),
        CiTestStageGroup::UnitTests => validate_unit_tests_stage_contract(plan),
        CiTestStageGroup::IntegrationTests => validate_integration_tests_stage_contract(plan),
        CiTestStageGroup::Tests => {
            let nextest = stage_named(plan, "nextest")?;
            if plan.stages.len() != 1 || !nextest.executes_compiler {
                return Err(SoldrError::InvalidConfiguration {
                    message: "soldr ci-test: --stage tests requires one compiling Nextest run"
                        .into(),
                });
            }
            require_dependencies(nextest, &[])
        }
        CiTestStageGroup::Policy => validate_policy_stage_contract(plan),
    }
}

fn validate_lint_stage_contract(plan: &CiTestPlan) -> Result<(), SoldrError> {
    let mut expected = vec!["rustfmt", "lint-ci"];
    let pass = clippy_pass_of(&plan.stages);
    let library_upstream: &[&str] = match pass {
        ClippyPass::Separate => {
            expected.push("clippy");
            &["clippy"]
        }
        ClippyPass::InDylint => &super::plan::PREFLIGHT_STAGES,
    };
    expected.extend(
        plan.stages
            .iter()
            .filter(|stage| stage.name.starts_with("dylint-library-"))
            .map(|stage| stage.name.as_str()),
    );
    expected.push("dylint-workspace");
    expected.extend(
        plan.stages
            .iter()
            .filter(|stage| stage.name.starts_with("dylint-test-"))
            .map(|stage| stage.name.as_str()),
    );
    let actual: Vec<&str> = plan.stages.iter().map(|s| s.name.as_str()).collect();
    if actual != expected {
        return Err(SoldrError::InvalidConfiguration {
            message: format!(
                "soldr ci-test: executor/stage inventory drift (--stage lint): expected {expected:?}, got {actual:?}"
            ),
        });
    }
    validate_prior_dependencies(plan)?;
    require_dependencies(stage_named(plan, "rustfmt")?, &[])?;
    require_dependencies(stage_named(plan, "lint-ci")?, &[])?;
    if pass == ClippyPass::Separate {
        require_dependencies(stage_named(plan, "clippy")?, &["rustfmt", "lint-ci"])?;
    }
    let libraries: Vec<_> = plan
        .stages
        .iter()
        .filter(|stage| stage.name.starts_with("dylint-library-"))
        .collect();
    let last_library = libraries
        .last()
        .ok_or_else(|| SoldrError::InvalidConfiguration {
            message: "soldr ci-test: --stage lint has no Dylint libraries".into(),
        })?
        .name
        .as_str();
    for (index, stage) in libraries.iter().enumerate() {
        if index == 0 {
            require_dependencies(stage, library_upstream)?;
        } else {
            require_dependencies(stage, &[libraries[index - 1].name.as_str()])?;
        }
    }
    require_dependencies(stage_named(plan, "dylint-workspace")?, &[last_library])?;
    let ui_tests: Vec<_> = plan
        .stages
        .iter()
        .filter(|stage| stage.name.starts_with("dylint-test-"))
        .collect();
    if plan.no_run && !ui_tests.is_empty() {
        return Err(SoldrError::InvalidConfiguration {
            message: "soldr ci-test: --stage lint --no-run must not execute Dylint UI tests".into(),
        });
    }
    for (index, stage) in ui_tests.iter().enumerate() {
        let dep = if index == 0 {
            "dylint-workspace"
        } else {
            ui_tests[index - 1].name.as_str()
        };
        require_dependencies(stage, &[dep])?;
    }
    Ok(())
}

fn validate_compile_stage_contract(plan: &CiTestPlan) -> Result<(), SoldrError> {
    let mut expected = vec!["nextest-compile"];
    if plan.no_run {
        expected.push("nextest-archive");
    }
    let actual: Vec<&str> = plan.stages.iter().map(|s| s.name.as_str()).collect();
    if actual != expected {
        return Err(SoldrError::InvalidConfiguration {
            message: format!(
                "soldr ci-test: executor/stage inventory drift (--stage compile): expected {expected:?}, got {actual:?}"
            ),
        });
    }
    validate_prior_dependencies(plan)?;
    require_dependencies(stage_named(plan, "nextest-compile")?, &[])?;
    if plan.no_run {
        require_dependencies(stage_named(plan, "nextest-archive")?, &["nextest-compile"])?;
    }
    Ok(())
}

fn validate_unit_tests_stage_contract(plan: &CiTestPlan) -> Result<(), SoldrError> {
    let mut expected = vec!["unit-lib-bins"];
    if plan.stages.iter().any(|s| s.name == "unit-guards") {
        expected.push("unit-guards");
    }
    let actual: Vec<&str> = plan.stages.iter().map(|s| s.name.as_str()).collect();
    if actual != expected {
        return Err(SoldrError::InvalidConfiguration {
            message: format!(
                "soldr ci-test: executor/stage inventory drift (--stage unit-tests): expected {expected:?}, got {actual:?}"
            ),
        });
    }
    validate_prior_dependencies(plan)?;
    let lib_bins = stage_named(plan, "unit-lib-bins")?;
    require_dependencies(lib_bins, &[])?;
    if lib_bins.executes_compiler {
        return Err(SoldrError::InvalidConfiguration {
            message: "soldr ci-test: unit-lib-bins must not classify as a compiler stage".into(),
        });
    }
    if let Ok(guards) = stage_named(plan, "unit-guards") {
        require_dependencies(guards, &[])?;
        if guards.executes_compiler {
            return Err(SoldrError::InvalidConfiguration {
                message: "soldr ci-test: unit-guards must not classify as a compiler stage".into(),
            });
        }
    }
    Ok(())
}

fn validate_integration_tests_stage_contract(plan: &CiTestPlan) -> Result<(), SoldrError> {
    let actual: Vec<&str> = plan.stages.iter().map(|s| s.name.as_str()).collect();
    if actual != ["nextest"] {
        return Err(SoldrError::InvalidConfiguration {
            message: format!(
                "soldr ci-test: executor/stage inventory drift (--stage integration-tests): expected [\"nextest\"], got {actual:?}"
            ),
        });
    }
    let nextest = stage_named(plan, "nextest")?;
    require_dependencies(nextest, &[])?;
    if nextest.executes_compiler {
        return Err(SoldrError::InvalidConfiguration {
            message: "soldr ci-test: Nextest execution must not rebuild its planned test profile"
                .into(),
        });
    }
    Ok(())
}

fn validate_policy_stage_contract(plan: &CiTestPlan) -> Result<(), SoldrError> {
    let expected = ["cargo-deny-bans", "cargo-audit", "cargo-machete"];
    let actual: Vec<&str> = plan.stages.iter().map(|s| s.name.as_str()).collect();
    if actual != expected {
        return Err(SoldrError::InvalidConfiguration {
            message: format!(
                "soldr ci-test: executor/stage inventory drift (--stage policy): expected {expected:?}, got {actual:?}"
            ),
        });
    }
    for name in expected {
        require_dependencies(stage_named(plan, name)?, &[])?;
    }
    Ok(())
}
