//! Post-command finalization and pre-spawn checks for the Cargo front door.
//!
//! Extracted from `cargo_front_door/run_prepare.rs` to keep production source
//! files within the 1,000-line ceiling (soldr#5496).

use super::*;

pub(super) async fn finalize_child_cache_plan(
    command: &mut std::process::Command,
    cache_plan_prefetch: cache_plan::CargoCachePlanPrefetch,
    cache_enabled_for_cargo: bool,
    native_cache_target: Option<&str>,
    dylint: crate::dylint_library_cache::DylintCacheScope,
    paths: &SoldrPaths,
    profile: &mut crate::startup_profile::WrapperProfile,
) -> Result<CargoCachePlan, SoldrError> {
    // L3 (soldr#980): await the background zccache prefetch we kicked
    // off near the top of this function. Up until this point the cargo
    // command has been built without any wrapper env, so the prefetch
    // has been overlapping the entire setup pipeline. On a cold build
    // (binary not yet on disk) this is where the ~1-2 s saving falls
    // out — on a warm build the await is a near-no-op.
    //
    // Note: `cache_enabled_for_cargo` is currently `cache_enabled` (see
    // the comment above its assignment for the #824 follow-up
    // rationale). We thread it through `finalize` for symmetry with the
    // old synchronous API so that future divergence between the two
    // flags doesn't silently rewire the prefetch decision.
    let cache_plan = CargoCachePlan::finalize(cache_enabled_for_cargo, cache_plan_prefetch).await?;
    profile.mark("cache_plan_finalize");
    cache_plan.apply_to_command(command, native_cache_target)?;
    if dylint.active && cache_plan.uses_managed_zccache() {
        // The cache plan can seed a parallel width based on the parent
        // environment. Reapply the Dylint pin after it sets the child env.
        crate::dylint_toolchain::disable_parallel_frontend_in_cache(command);
        // Re-point the pair, not just RUSTC_WRAPPER: `apply_to_command`
        // above already stamped the rustc-shim identity into the
        // effective-wrapper mirror, and cargo-dylint re-enters the front
        // door (its nested `cargo metadata`), where a mismatched pair
        // fails the soldr#2545 drift guard. That failure is silent at
        // this level — dylint reports "No libraries were found" and
        // exits 0 having linted nothing (soldr#2634).
        crate::wrapper_identity::set_owned_rustc_wrapper(
            command,
            crate::binaries::dylint_wrapper_shim_binary(paths)?.as_os_str(),
            crate::wrapper_identity::WrapperOrigin::SoldrManaged,
        );
    }
    if cache_plan.uses_managed_zccache() {
        crate::dylint_library_cache::apply_library_build_cache_env(command, dylint);
    }
    Ok(cache_plan)
}

/// The checks between the finalized cache plan and the build session:
/// artifact capture, the test-suite guard, the disk watchdog, the no-cache
/// detach and the stale fallback-notice scrub. Returns whether cargo's JSON
/// artifact stream is captured.
pub(super) fn run_pre_spawn_checks(
    command: &mut std::process::Command,
    cache_plan: &CargoCachePlan,
    args: &[String],
    cargo: &Path,
    build_like_cargo: bool,
    profile: &mut crate::startup_profile::WrapperProfile,
) -> Result<bool, SoldrError> {
    // soldr#2996/#2997: packed-DWARF embedding (soldr#1775) used to be reachable
    // only when a target-cache plan existed, because this capture -- which
    // produces the artifact closure the embed consumes -- required one. That
    // coupling was accidental, so removing the target cache would have silently
    // deleted the feature.
    //
    // It gets its own explicit gate instead. Enabling the capture unconditionally
    // is not an option: it appends `--message-format=json` to every build-like
    // invocation, clippy and dylint included, which changes the command line the
    // whole toolchain sees. Default-off preserves exactly the behaviour every
    // caller has today; opting in is now a decision rather than a side effect of
    // a cache setting.
    let capture_cargo_artifacts = build_like_cargo
        && !cargo_args_have_message_format(args)
        && crate::core::EnvKey::SoldrEmbedPackedDwarf
            .get_os()
            .map(|value| crate::core::flag_value(&value.to_string_lossy()))
            .unwrap_or(false);
    if capture_cargo_artifacts {
        // Cargo's JSON stream is line-oriented and preserves rendered
        // diagnostics in the message payload. It lets us build an exact
        // package-aware closure while teeing the bytes unchanged below.
        command.arg("--message-format=json");
    }
    if build_like_cargo || cargo_args_may_compile_unmediated(args) {
        forbid_test_suite_target(args)?;
    }
    if build_like_cargo {
        check_build_disk_space(cache_plan, args)?;
    }
    detach_target_for_unmediated_build(cache_plan, args, cargo, command)?;
    // Two full recursive walks of target/ plus a `cargo metadata`
    // subprocess. Only runs without a zccache session (i.e. --no-cache).
    profile.mark("no_cache_detach");
    if build_like_cargo {
        scrub_stale_fallback_notices(cache_plan, args);
    }
    Ok(capture_cargo_artifacts)
}

/// The low-disk advisory and the host-volume disk watchdog.
fn check_build_disk_space(cache_plan: &CargoCachePlan, args: &[String]) -> Result<(), SoldrError> {
    let probe_path = cache_plan
        .target_dir_for_hooks(args)
        .unwrap_or_else(|| disk::cargo_disk_space_probe_path(args));
    disk::maybe_emit_low_disk_warning(&probe_path);
    // Issue #574: host-volume disk watchdog. Distinct from the
    // legacy 2 GiB advisory above — this layer warns at 10 GiB and
    // aborts at 5 GiB so cross-repo target/ bloat surfaces before
    // the build sets the disk on fire. Returning Err here lets the
    // top-level dispatch print the error and exit with a non-zero
    // code (same path as any other SoldrError from the front door).
    let watchdog_path = cache_plan
        .target_dir_for_hooks(args)
        .unwrap_or_else(|| disk::cargo_disk_space_probe_path(args));
    match gc::disk::check_disk_or_warn_or_block(&watchdog_path) {
        gc::disk::DiskCheckOutcome::Disabled | gc::disk::DiskCheckOutcome::Ok { .. } => {}
        gc::disk::DiskCheckOutcome::Warn {
            free_bytes,
            threshold_gib,
        } => {
            gc::disk::warn_and_reclaim(&watchdog_path, free_bytes, threshold_gib);
        }
        // soldr#2134: reclaim first, block only if that was not enough.
        gc::disk::DiskCheckOutcome::Block {
            free_bytes,
            threshold_gib,
        } => gc::disk::reclaim_then_block(&watchdog_path, free_bytes, threshold_gib)?,
    }
    Ok(())
}

fn detach_target_for_unmediated_build(
    cache_plan: &CargoCachePlan,
    args: &[String],
    cargo: &Path,
    command: &std::process::Command,
) -> Result<(), SoldrError> {
    // A preceding cached build may have materialized immutable outputs as
    // protected hardlinks to cache blobs. Whenever the finalized wrapper plan
    // has no embedded-cache session, detach shared target files locally
    // before the unmediated compiler can overwrite them. This must not depend
    // on the daemon being responsive. Conservatively include `install`:
    // configuration can select a persistent target root without a visible
    // command-line or environment override.
    if cargo_args_may_compile_unmediated(args) && cache_plan.zccache_session().is_none() {
        let report = no_cache_detach::prepare_target_for_unmediated_build(cargo, args, command)?;
        if report.detached_shared > 0 || report.made_writable > 0 {
            eprintln!(
                "soldr: no-cache preflight prepared {}: detached {} shared file(s), made {} private file(s) writable",
                report.target_dir.display(),
                report.detached_shared,
                report.made_writable,
            );
        }
    }
    Ok(())
}

fn scrub_stale_fallback_notices(cache_plan: &CargoCachePlan, args: &[String]) {
    let target_dir_for_memo: Option<std::path::PathBuf> = cache_plan.target_dir_for_hooks(args);
    if let Some(dir) = target_dir_for_memo.as_deref() {
        match scrub_cached_fallback_diagnostics_once(dir) {
            Ok(FallbackOutputScrub::AlreadyDone | FallbackOutputScrub::Complete(0)) => {}
            Ok(FallbackOutputScrub::DeferredForActiveBuild(_)) => {}
            Ok(FallbackOutputScrub::Complete(count)) => eprintln!(
                "soldr: removed {count} stale compiler-cache fallback notice file(s) from {}",
                dir.display()
            ),
            Err(error) => eprintln!(
                "soldr warning: failed to remove stale compiler-cache fallback notices from {}: {error}",
                dir.display()
            ),
        }
    }
}

pub(super) async fn prepare_compilers(
    command: &mut std::process::Command,
    paths: &SoldrPaths,
    args: &[String],
    rustc: Option<&std::path::Path>,
    cache_plan: &CargoCachePlan,
    dylint: bool,
    profile: &mut crate::startup_profile::WrapperProfile,
) -> Result<(), SoldrError> {
    // Without the managed wrapper, the front door waits for LLVM (#3801).
    let managed = cache_plan.uses_managed_zccache();
    if !managed || dylint {
        crate::linker_shim::await_pending_fetch(command, paths).await?;
        profile.mark("llvm_fetch_wait");
    }
    if let Some(rustc) = rustc {
        let verb = first_cargo_subcommand(args).unwrap_or_default();
        crate::codegen::configure(command, paths, rustc, verb, args, managed).await?;
    }
    Ok(())
}
