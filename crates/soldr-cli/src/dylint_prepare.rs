//! `soldr dylint prepare` — resolve and validate the complete Dylint
//! stack ahead of lint/test execution (soldr#2484 proposal item 5).
//!
//! The front door already auto-prepares on `soldr cargo dylint ...`;
//! this surface runs exactly that preparation pipeline standalone so a
//! caller (or CI step) can warm the stack and requested cross-target rust-std
//! deliberately, see what was
//! resolved, and know the next lint/test invocation will not stall on
//! downloads — pairing with the wrapper's fail-closed guard against
//! nested driver source builds.

use crate::core::{SoldrError, SoldrPaths};

pub(crate) async fn run(args: &[String]) -> Result<i32, SoldrError> {
    let targets = crate::dylint_target::prepare_targets(args)?;
    let paths = SoldrPaths::new()?;
    paths.ensure_dirs()?;
    let workspace_root = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));

    eprintln!("soldr: dylint prepare: resolving cargo-dylint + dylint-link prebuilts");
    let bootstrap =
        crate::cargo_front_door::ensure_known_subcommand_tool(&["dylint".to_string()], &paths)
            .await?;
    for dir in &bootstrap.bin_dirs {
        eprintln!("soldr: dylint prepare: tool bin dir {}", dir.display());
    }

    eprintln!("soldr: dylint prepare: resolving the Dylint toolchain plan");
    let plan = crate::dylint_toolchain::resolve_plan(None, &workspace_root).await?;
    eprintln!(
        "soldr: dylint prepare: channel {} (compiler {} {})",
        plan.channel, plan.compiler_release, plan.compiler_commit
    );

    let plan = prepare_toolchain_then_driver(
        plan,
        |resolved| {
            eprintln!("soldr: dylint prepare: ensuring the Dylint nightly toolchain is ready");
            crate::dylint_toolchain::prepare_resolved(resolved)
        },
        |prepared| {
            let paths = &paths;
            async move {
                eprintln!("soldr: dylint prepare: verifying the prebuilt driver");
                crate::dylint_driver::ensure_prebuilt_driver(&prepared, paths).await
            }
        },
    )
    .await?;
    crate::dylint_target::ensure_targets(&plan.channel, &targets)?;
    println!(
        "soldr: dylint ready on channel {} — the next `soldr cargo dylint` run starts warm",
        plan.channel
    );
    Ok(0)
}

/// Prepare and verify the nightly toolchain BEFORE probing/fetching the
/// prebuilt driver so `ensure_prebuilt_driver` never observes a missing
/// `rustc` on a cold runner (soldr#5435, soldr#5667).
async fn prepare_toolchain_then_driver<P, D, Fut>(
    plan: crate::dylint_toolchain::DylintToolchainPlan,
    prepare_toolchain: P,
    ensure_driver: D,
) -> Result<crate::dylint_toolchain::DylintToolchainPlan, SoldrError>
where
    P: FnOnce(
        crate::dylint_toolchain::DylintToolchainPlan,
    ) -> Result<crate::dylint_toolchain::DylintToolchainPlan, SoldrError>,
    D: FnOnce(crate::dylint_toolchain::DylintToolchainPlan) -> Fut,
    Fut: std::future::Future<Output = Result<(), SoldrError>>,
{
    let plan = prepare_toolchain(plan)?;
    ensure_driver(plan.clone()).await?;
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepare_rejects_arguments() {
        let runtime = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        let error = runtime
            .block_on(run(&["--driver-version".to_string()]))
            .expect_err("arguments must be rejected");
        assert!(
            error.to_string().contains("accepts only --target"),
            "{error}"
        );
    }

    #[test]
    fn prepare_runs_toolchain_prepare_before_driver_check_and_passes_qualified_plan() {
        let runtime = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let plan = crate::dylint_toolchain::DylintToolchainPlan::identity(
            "nightly-2026-11-13".to_string(),
            "1.102.0-nightly".to_string(),
            "0123456789abcdef0123456789abcdef01234567".to_string(),
        );

        let events_prepare = std::sync::Arc::clone(&events);
        let events_driver = std::sync::Arc::clone(&events);
        let prepared = runtime
            .block_on(prepare_toolchain_then_driver(
                plan.clone(),
                move |mut p| {
                    events_prepare
                        .lock()
                        .expect("events lock")
                        .push(format!("prepare:{}", p.channel));
                    p.channel.push_str("-x86_64-unknown-linux-gnu");
                    Ok(p)
                },
                move |p| {
                    let channel = p.channel.clone();
                    let events_driver = std::sync::Arc::clone(&events_driver);
                    async move {
                        events_driver
                            .lock()
                            .expect("events lock")
                            .push(format!("driver:{channel}"));
                        Ok(())
                    }
                },
            ))
            .expect("ordering pipeline must succeed");

        assert_eq!(
            prepared.channel,
            "nightly-2026-11-13-x86_64-unknown-linux-gnu"
        );
        assert_eq!(
            *events.lock().expect("events lock"),
            vec![
                "prepare:nightly-2026-11-13".to_string(),
                "driver:nightly-2026-11-13-x86_64-unknown-linux-gnu".to_string(),
            ]
        );

        // If toolchain preparation fails, driver probing must not run.
        let driver_called = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let driver_called_inner = std::sync::Arc::clone(&driver_called);
        let err = runtime
            .block_on(prepare_toolchain_then_driver(
                plan,
                |_| Err(SoldrError::Other("toolchain install failed".into())),
                move |_| {
                    let flag = std::sync::Arc::clone(&driver_called_inner);
                    async move {
                        flag.store(true, std::sync::atomic::Ordering::SeqCst);
                        Ok(())
                    }
                },
            ))
            .expect_err("toolchain failure must propagate");
        assert!(err.to_string().contains("toolchain install failed"));
        assert!(
            !driver_called.load(std::sync::atomic::Ordering::SeqCst),
            "ensure_prebuilt_driver must not run if prepare_resolved fails"
        );
    }
}
