//! Native host-validation DAG for `soldr ci-test` (soldr#2867).

mod audit_policy;
mod canonical_profile;
mod dylint_library_marker;
mod dylint_target_guard;
mod execute;
mod execute_report;
mod executor_contract;
mod fingerprint;
mod model;
mod nextest_resident_lease;
mod parse;
pub(crate) mod plan;
mod policy_prefetch;
mod python_suite;
pub(crate) mod test_admission;
mod test_pressure;
mod test_targets;
mod warning_gate;

use crate::core::SoldrError;
use model::OutputFormat;

pub(crate) async fn run(
    args: &[String],
    policy: crate::front_door_policy::FrontDoorPolicy,
) -> Result<i32, SoldrError> {
    let invocation = parse::parse(args)?;
    let cwd = std::env::current_dir()?;
    let workspace_root = crate::cook::resolve_manifest_dir(&cwd)?;
    let toolchain_manifest = crate::core::read_rust_toolchain_manifest(&workspace_root)?;
    let test_config = toolchain_manifest
        .soldr
        .as_ref()
        .and_then(|s| s.test.as_ref());
    let fingerprint_guard = if !invocation.explain
        && !invocation.no_run
        && invocation.stage.is_none()
    {
        let channel = toolchain_manifest.channel.as_deref().unwrap_or("");
        match fingerprint::check(&workspace_root, args, channel, test_config)? {
            fingerprint::FingerprintCheck::Skip => {
                eprintln!(
                    "soldr test: inputs unchanged since last passing run; skipping (set SOLDR_TEST_FORCE=1 to force)"
                );
                return Ok(0);
            }
            fingerprint::FingerprintCheck::Run(guard) => Some(guard),
            fingerprint::FingerprintCheck::Disabled => None,
        }
    } else {
        None
    };

    let plan = plan::freeze(&invocation, policy.cache_enabled()).await?;
    // soldr#2936: advisory, on stderr, before anything compiles — and before
    // the explain branch, so `--explain-plan` surfaces it too (the plan JSON
    // goes to stdout, so the two never interleave). This never touches the
    // exit code: soldr's own workspace is expected to trip it until
    // soldr#2931's consolidation lands, and warning about ourselves honestly
    // is the point.
    test_targets::warn_if_excessive(plan.test_target_count, plan.test_target_warn_threshold);
    if invocation.explain {
        // soldr#3460: an explained plan must be one the executor accepts.
        // The planner and the executor contract changed apart once and only
        // a real CI run noticed; validating here puts every `--explain-plan`
        // guard test on the executor's side of that contract too.
        execute::validate_executor_contract(&plan)?;
        render(&plan, invocation.format)?;
        return Ok(0);
    }
    let mut code = if plan.stage.is_none() && invocation.scope.has_test_filter() && !plan.no_run {
        execute::run_filtered_subset(&plan, policy).await?
    } else {
        execute::run(&plan, policy).await?
    };
    if code == 0
        && plan.stage.is_none()
        && !invocation.no_run
        && !invocation.scope.has_test_filter()
    {
        if let Some(python_cmd) = test_config.and_then(|cfg| cfg.python.as_deref()) {
            code = python_suite::run(&workspace_root, python_cmd)?;
        }
    }
    if let Some(guard) = fingerprint_guard {
        guard.finish(code);
    }
    Ok(code)
}

fn render(plan: &model::CiTestPlan, format: OutputFormat) -> Result<(), SoldrError> {
    match format {
        OutputFormat::Json => println!(
            "{}",
            serde_json::to_string_pretty(plan).map_err(|error| {
                SoldrError::Other(format!(
                    "soldr ci-test: could not encode plan JSON: {error}"
                ))
            })?
        ),
        OutputFormat::Human => {
            println!("soldr ci-test plan v{}", plan.schema_version);
            println!("  workspace: {}", plan.workspace_root);
            println!("  host: {}", plan.host_triple);
            println!("  target: {}", plan.target_triple);
            if let Some(stage) = plan.stage {
                println!("  stage: {}", stage.as_str());
            }
            if plan.skip_attested_lint {
                println!("  skip-attested-lint: true");
            }
            if let Some(archive) = &plan.archive_file {
                println!("  compile-only archive: {archive}");
            }
            println!(
                "  integration-test link targets: {} (warn above {})",
                plan.test_target_count, plan.test_target_warn_threshold
            );
            println!("  nextest admission: {}", plan.test_admission.summary());
            if let Some(warning) = &plan.test_admission.warning {
                println!("  nextest admission warning: {warning}");
            }
            println!("  domains:");
            for domain in &plan.domains {
                println!(
                    "    {} ({}) {} -> {} [{}]",
                    domain.id,
                    domain.family,
                    domain.toolchain,
                    domain.target_directory,
                    domain.profile
                );
            }
            println!("  stages:");
            for stage in &plan.stages {
                println!("    {}: {}", stage.name, stage.command.join(" "));
            }
            for step in &plan.subsumed_steps {
                println!("  {}: {}", step.name, step.subsumed_by);
            }
        }
    }
    Ok(())
}

pub(crate) use test_targets::workspace_member_names;
