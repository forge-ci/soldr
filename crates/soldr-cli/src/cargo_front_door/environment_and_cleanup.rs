pub(crate) const NO_GC_TARGET_FLAG: &str = "--no-gc-target";
pub(crate) const NO_GC_TARGET_BEFORE_FLAG: &str = "--no-gc-target-before";
pub(crate) const NO_GC_TARGET_AFTER_FLAG: &str = "--no-gc-target-after";
pub(crate) const DYLINT_DEPENDENCY_COOK_FLAG: &str = "--soldr-dylint-dependency-cook";

const INHERITED_SOLDR_WORKSPACE_ENV_VARS: &[crate::core::EnvKey] = &[
    crate::core::EnvKey::ZccacheCacheDir,
    crate::core::EnvKey::SoldrManagedZccacheCacheDir,
    crate::core::EnvKey::ZccacheSessionId,
    crate::core::EnvKey::SoldrTargetRegistryRecorded,
    crate::core::EnvKey::SoldrTargetCacheMode,
    crate::core::EnvKey::SoldrTargetCacheDir,
    crate::core::EnvKey::SoldrTargetCacheBundleDir,
    crate::core::EnvKey::SoldrTargetCacheProfile,
    crate::core::EnvKey::SoldrTargetCacheBackend,
    crate::core::EnvKey::SoldrTargetCacheTarThreads,
    crate::core::EnvKey::SoldrTargetCacheCompress,
    crate::core::EnvKey::SoldrTargetCacheCompressLevel,
    crate::core::EnvKey::SoldrBuildCacheMode,
];

struct FreshSoldrWorkspaceEnvGuard {
    _hidden: crate::core::env::HiddenEnvironment,
}

impl FreshSoldrWorkspaceEnvGuard {
    fn apply_unless_trusted(trust_inherited_soldr_env: bool) -> Self {
        if trust_inherited_soldr_env {
            return Self {
                _hidden: Default::default(),
            };
        }
        let node_cache = crate::cache_lib::forge_node_zccache_dir().is_some();
        let keys: Vec<_> = INHERITED_SOLDR_WORKSPACE_ENV_VARS
            .iter()
            .copied()
            .filter(|&key| !node_cache || key != crate::core::EnvKey::ZccacheCacheDir)
            .collect();
        Self {
            _hidden: crate::core::env::HiddenEnvironment::hide(&keys, "SETUP_SOLDR_"),
        }
    }
}

/// Read a soldr-owned switch (soldr#2740).
///
/// Thin alias kept because the name is used at a dozen call sites; the rule
/// itself lives in `soldr_core::core::env_flag`. Every caller here is a
/// `SOLDR_*` / `ZCCACHE_*` variable, so they all take the *owned* allowlist:
/// an unrecognised value must never enable a `NO_*` / `*_DISABLE` switch.
/// The two foreign variables this module also reads -- `GITHUB_ACTIONS` and
/// `RUSTC_BOOTSTRAP` -- use `foreign_env_flag` instead.
pub(super) fn env_flag_truthy(key: &str) -> bool {
    crate::core::flag(key)
}

/// Read a variable defined outside soldr (soldr#2740).
///
/// `RUSTC_BOOTSTRAP`'s real convention is `1` *or a crate name*, so the
/// owned allowlist would read `RUSTC_BOOTSTRAP=serde` as unset.
pub(super) fn foreign_env_flag(key: &str) -> bool {
    crate::core::foreign_flag(key)
}

/// Hard-ban `ZCCACHE_DISABLE` in soldr (forge-ci/soldr#5769).
///
/// `ZCCACHE_DISABLE` bypassed both the embedded compile cache and daemon
/// admission control, masking root-cause bugs and overloading shared hosts.
/// Any truthy value fails closed with `SoldrError::InvalidConfiguration` before
/// spawning Cargo or any compiler tool.
pub(crate) fn reject_banned_zccache_disable() -> Result<(), SoldrError> {
    if crate::core::EnvKey::ZccacheDisable.flag() {
        return Err(SoldrError::InvalidConfiguration {
            message: "ZCCACHE_DISABLE is banned in soldr (forge-ci/soldr#5769): \
                      do not bypass the compile cache or daemon admission gate. \
                      Unset ZCCACHE_DISABLE and diagnose cache or daemon issues with \
                      `soldr daemon status` and `soldr logs paths`."
                .to_string(),
        });
    }
    Ok(())
}

/// Remove retired `--no-gc-target*` flags from the argument vector.
/// Flags after the `--` separator are passed through untouched.
pub(crate) fn strip_no_gc_target_flags(args: &[String]) -> Vec<String> {
    let mut cleaned = Vec::with_capacity(args.len());
    let mut past_separator = false;
    for arg in args {
        if past_separator {
            cleaned.push(arg.clone());
            continue;
        }
        if arg == "--" {
            past_separator = true;
            cleaned.push(arg.clone());
            continue;
        }
        match arg.as_str() {
            NO_GC_TARGET_FLAG | NO_GC_TARGET_BEFORE_FLAG | NO_GC_TARGET_AFTER_FLAG => {}
            _ => cleaned.push(arg.clone()),
        }
    }
    cleaned
}

fn strip_dylint_dependency_cook_flag(args: &[String]) -> (Vec<String>, bool) {
    let mut cleaned = Vec::with_capacity(args.len());
    let mut found = false;
    let mut past_separator = false;
    for arg in args {
        if arg == "--" {
            past_separator = true;
        }
        if !past_separator && arg == DYLINT_DEPENDENCY_COOK_FLAG {
            found = true;
        } else {
            cleaned.push(arg.clone());
        }
    }
    (cleaned, found)
}

/// Resolve the Cargo `target/` directory used by front-door hooks, through the
/// shared resolver that follows Cargo's own rules (soldr#3203). This used to
/// take the nearest `Cargo.toml` rather than the workspace root and ignore
/// `.cargo/config.toml`, so a build from inside a member pointed every hook at
/// a `target/` Cargo never writes.
///
/// Returns `None` when no manifest can be found, so callers can skip rather
/// than guess.
fn resolve_target_dir_for_hooks(args: &[String]) -> Option<std::path::PathBuf> {
    let cwd = std::env::current_dir().ok()?;
    crate::core::cargo_target_dir::resolve_cargo_target_dir(
        &crate::core::cargo_target_dir::CargoTargetDirInputs::from_process(&cwd, args),
    )
}

/// soldr#3203 test tripwire: refuse a build or unmediated compile whose target
/// directory holds the running test binary, before any hook touches that tree.
fn forbid_test_suite_target(args: &[String]) -> Result<(), SoldrError> {
    match resolve_target_dir_for_hooks(args) {
        Some(dir) => crate::core::cargo_target_dir::forbid_test_suite_target_tripwire(&dir),
        None => Ok(()),
    }
}

#[cfg(test)]
fn apply_target_registry_memo(
    command: &mut std::process::Command,
    target_dir: &std::path::Path,
    paths: &SoldrPaths,
) {
    // `cargo clean` removes target/ before the next soldr invocation. The
    // future path is still authoritative and the registry accepts paths that
    // do not exist yet, so absence must not disable wrapper memoization.
    let _ = (command, target_dir, paths);
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct CargoAbortCleanupReport {
    orphan_rmetas_pruned: usize,
    incremental_dirs_removed: usize,
}

impl CargoAbortCleanupReport {
    fn summary(self) -> String {
        format!(
            "pruned {} orphan .rmeta file(s), removed {} incremental/ dir(s)",
            self.orphan_rmetas_pruned, self.incremental_dirs_removed
        )
    }
}

fn cargo_run_error_is_timeout(err: &SoldrError) -> bool {
    matches!(err, SoldrError::CargoTimedOut { .. })
}

fn cleanup_after_aborted_cargo_run(
    cache_plan: &CargoCachePlan,
    args: &[String],
    timeout: bool,
) -> CargoAbortCleanupReport {
    let orphan_rmetas_pruned = if orphan_rmeta::should_prune_orphan_rmetas(args) {
        cache_plan
            .target_dir_for_hooks(args)
            .map(|target_dir| orphan_rmeta::prune_orphan_rmetas_after_failed_build(&target_dir))
            .unwrap_or(0)
    } else {
        0
    };
    let incremental_dirs_removed = if timeout {
        cache_plan
            .target_dir_for_hooks(args)
            .as_deref()
            .map(cleanup_target_incremental_dirs_after_aborted_build)
            .unwrap_or(0)
    } else {
        0
    };
    if orphan_rmetas_pruned > 0 || incremental_dirs_removed > 0 {
        eprintln!(
            "soldr: cleanup after aborted cargo build: {} (soldr#1384)",
            CargoAbortCleanupReport {
                orphan_rmetas_pruned,
                incremental_dirs_removed,
            }
            .summary()
        );
    }
    CargoAbortCleanupReport {
        orphan_rmetas_pruned,
        incremental_dirs_removed,
    }
}

fn cleanup_target_incremental_dirs_after_aborted_build(target_dir: &std::path::Path) -> usize {
    // soldr#4487: never remove incremental dirs while another live Cargo build
    // holds a `.cargo-lock` anywhere under `target_dir`.
    let _cargo_locks = match crate::cache_lib::cargo_lock::probe(target_dir) {
        Ok(crate::cache_lib::cargo_lock::CargoLockProbe::Idle(guard)) => guard,
        Ok(crate::cache_lib::cargo_lock::CargoLockProbe::Active(lock)) => {
            eprintln!(
                "soldr: skipping incremental dir cleanup under {}: active cargo lock at {} (soldr#4487)",
                target_dir.display(),
                lock.display()
            );
            return 0;
        }
        Err(_) => return 0,
    };

    let mut candidates = Vec::new();
    collect_incremental_dir_candidates(target_dir, &mut candidates);
    candidates.sort();
    candidates.dedup();

    let mut removed = 0usize;
    for path in candidates {
        if !path.is_dir() {
            continue;
        }
        match crate::cache_lib::artifact_lease::remove_dir_all_exclusive(&path) {
            Ok(()) => removed = removed.saturating_add(1),
            Err(err) => eprintln!(
                "soldr warning: failed to remove incremental dir {} after aborted cargo build: {err}",
                path.display()
            ),
        }
    }
    removed
}

fn collect_incremental_dir_candidates(
    target_dir: &std::path::Path,
    out: &mut Vec<std::path::PathBuf>,
) {
    let Ok(first_level) = std::fs::read_dir(target_dir) else {
        return;
    };
    for first in first_level.flatten() {
        let first_path = first.path();
        if !first_path.is_dir() {
            continue;
        }
        let direct = first_path.join(crate::cache_lib::prune_target::INCREMENTAL_SUBDIR);
        if direct.is_dir() {
            out.push(direct);
        }
        let Ok(second_level) = std::fs::read_dir(&first_path) else {
            continue;
        };
        for second in second_level.flatten() {
            let second_path = second.path();
            if !second_path.is_dir() {
                continue;
            }
            let nested = second_path.join(crate::cache_lib::prune_target::INCREMENTAL_SUBDIR);
            if nested.is_dir() {
                out.push(nested);
            }
        }
    }
}

#[expect(clippy::wildcard_enum_match_arm, reason = "baseline, soldr#5136")]
fn augment_aborted_cargo_error(
    err: SoldrError,
    cleanup: CargoAbortCleanupReport,
    timeout: bool,
) -> SoldrError {
    let append_notes = |message: &mut String| {
        message.push_str(&format!(
            "; soldr cleanup after abort: {}",
            cleanup.summary()
        ));
        if timeout {
            // soldr#4203: never recommend ZCCACHE_DISABLE=1 on daemon/compile stalls.
            message.push_str(
                "; if the next build still stalls, check `soldr daemon status` or run \
                 `soldr daemon restart`, run `soldr cargo clean -p <crate>` or remove \
                 the affected target/*/incremental directory; use `soldr logs paths` to \
                 inspect durable logs, and lower `SOLDR_CARGO_WAIT_TIMEOUT_SECS` or \
                 `SOLDR_COMPILE_REPLY_TIMEOUT_SECS` while diagnosing",
            );
        }
    };
    match err {
        SoldrError::CargoTimedOut {
            timeout_secs,
            env_var,
            mut message,
        } => {
            append_notes(&mut message);
            SoldrError::CargoTimedOut {
                timeout_secs,
                env_var,
                message,
            }
        }
        SoldrError::Other(mut message) => {
            append_notes(&mut message);
            SoldrError::Other(message)
        }
        other => other,
    }
}

fn scrub_soldr_cache_lifecycle_env_for_child_cargo(command: &mut std::process::Command) {
    command.env_remove_key(crate::core::EnvKey::SoldrCacheLifecycle);
    command.env_remove_key(crate::core::EnvKey::SoldrCacheShutdownTimeoutSecs);
    // soldr#5769: never forward ZCCACHE_DISABLE (even falsy values) to child
    // Cargo or compiler processes.
    command.env_remove_key(crate::core::EnvKey::ZccacheDisable);
    // soldr#4175: `--porcelain` / `SOLDR_PORCELAIN` is consumed by this
    // top-level front door. Letting Cargo inherit it turns nested shim
    // invocations (such as `cargo-dylint`'s `cargo metadata`) into porcelain
    // JSON reports instead of Cargo's real stdout.
    command.env_remove_key(crate::core::EnvKey::SoldrPorcelain);
}

/// Keep panic backtraces, drop library-error backtraces, for the child Cargo.
///
/// `anyhow` (which Cargo, cargo-chef, dylint and nextest all use for their
/// `Result` errors) captures a backtrace inside every error it creates when
/// `RUST_LIB_BACKTRACE` is set to anything but `0`, or -- when that variable
/// is unset -- when `RUST_BACKTRACE` is. CI sets `RUST_BACKTRACE=1` so a real
/// panic is diagnosable, and the host lane sets
/// `CARGO_LOG=cargo::core::compiler::fingerprint=info` so a warm tree that
/// recompiles explains itself. Together, on a cold tree, Cargo logs one
/// expected "failed to read .fingerprint/<unit>" `Err` per unit and prints a
/// 30-frame backtrace under each -- a thousand stack traces on a build that
/// is working. Setting `RUST_LIB_BACKTRACE=0` for the child turns those back
/// into single lines; `RUST_BACKTRACE` is left alone, so panics keep theirs.
///
/// An explicit `RUST_LIB_BACKTRACE` from the caller always wins: someone
/// chasing a real Cargo error can set it to `1` and get the frames back.
pub(crate) fn quiet_library_backtraces_for_child_cargo(command: &mut std::process::Command) {
    apply_library_backtrace_policy(
        command,
        crate::core::EnvKey::RustBacktrace.get_os().as_deref(),
        crate::core::EnvKey::RustLibBacktrace.get_os().as_deref(),
    );
}

pub(crate) fn apply_library_backtrace_policy(
    command: &mut std::process::Command,
    rust_backtrace: Option<&std::ffi::OsStr>,
    rust_lib_backtrace: Option<&std::ffi::OsStr>,
) {
    if rust_lib_backtrace.is_some() {
        return;
    }
    match rust_backtrace {
        Some(value) if value != "0" => {
            command.env_key(crate::core::EnvKey::RustLibBacktrace, "0");
        }
        _ => {}
    }
}

fn scrub_inherited_soldr_workspace_env_for_child_cargo(command: &mut std::process::Command) {
    let node_cache = crate::cache_lib::forge_node_zccache_dir();
    for key in INHERITED_SOLDR_WORKSPACE_ENV_VARS {
        command.env_remove_key(*key);
    }
    if let Some(path) = node_cache {
        command.env_key(crate::core::EnvKey::ZccacheCacheDir, path);
    }
    crate::core::env::remove_inherited_where(command, |name, _| {
        name.to_string_lossy().starts_with("SETUP_SOLDR_")
    });
}

fn maybe_apply_rustfmt_zccache_shim(
    command: &mut std::process::Command,
    args: &[String],
    cache_enabled: bool,
) -> Option<crate::shim_dir::ShimDirGuard> {
    if !cache_enabled
        || !cargo_args_should_apply_rustfmt_shim(args)
        || crate::core::EnvKey::Rustfmt.get_os().is_some()
    {
        return None;
    }

    match crate::shim_dir::build_shim_dir() {
        Ok(guard) => {
            command.env_key(
                crate::core::EnvKey::Rustfmt,
                crate::shim_dir::shim_tool_path(&guard.path, "rustfmt"),
            );
            command.env_key(crate::core::EnvKey::SoldrChildShimsActive, "1");
            Some(guard)
        }
        Err(err) => {
            eprintln!(
                "soldr warning: failed to build rustfmt shim for cargo fmt; rustfmt will run without zccache format caching: {err}"
            );
            None
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ZthreadsRetryContext {
    original_cargo_args: Vec<String>,
    policy: crate::front_door_policy::FrontDoorPolicy,
}

impl ZthreadsRetryContext {
    fn new(
        original_cargo_args: &[String],
        policy: crate::front_door_policy::FrontDoorPolicy,
    ) -> Self {
        Self {
            original_cargo_args: original_cargo_args.to_vec(),
            policy,
        }
    }

    fn cli_args(&self) -> Vec<String> {
        let mut retry_args = Vec::with_capacity(self.original_cargo_args.len() + 3);
        if !self.policy.cache_enabled() {
            retry_args.push(String::from("--no-cache"));
        }
        if self.policy.trust_inherited_env() {
            retry_args.push(String::from("--trust-inherited-soldr-env"));
        }
        retry_args.push(String::from("cargo"));
        retry_args.extend_from_slice(&self.original_cargo_args);
        retry_args
    }
}

#[cfg(test)]
mod child_cargo_env_tests {
    use super::*;

    #[test]
    fn child_cargo_scrubs_soldr_porcelain() {
        let mut command = std::process::Command::new("cargo");
        command.env_key(crate::core::EnvKey::SoldrPorcelain, "1");

        scrub_soldr_cache_lifecycle_env_for_child_cargo(&mut command);

        let override_val = command
            .get_envs()
            .find(|(k, _)| *k == std::ffi::OsStr::new(porcelain::PORCELAIN_ENV_VAR))
            .map(|(_, v)| v.map(std::ffi::OsStr::to_os_string));
        assert_eq!(
            override_val,
            Some(None),
            "soldr#4175: child cargo must not inherit SOLDR_PORCELAIN"
        );
    }

    #[test]
    fn child_cargo_scrubs_zccache_disable() {
        let mut command = std::process::Command::new("cargo");
        command.env_key(crate::core::EnvKey::ZccacheDisable, "0");

        scrub_soldr_cache_lifecycle_env_for_child_cargo(&mut command);

        let override_val = command
            .get_envs()
            .find(|(k, _)| crate::core::EnvKey::ZccacheDisable.matches(k))
            .map(|(_, v)| v.map(std::ffi::OsStr::to_os_string));
        assert_eq!(
            override_val,
            Some(None),
            "soldr#5769: child cargo must never inherit ZCCACHE_DISABLE"
        );
    }

    #[test]
    fn reject_banned_zccache_disable_rejects_truthy_and_allows_falsy() {
        let _lock = crate::TEST_PROCESS_ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _guard = crate::EnvVarGuard::remove(crate::core::EnvKey::ZccacheDisable);

        assert!(reject_banned_zccache_disable().is_ok());

        for falsy in ["0", "false", "off", "no", ""] {
            crate::core::EnvKey::ZccacheDisable.set_var(falsy);
            assert!(
                reject_banned_zccache_disable().is_ok(),
                "falsy value {falsy:?} must be allowed"
            );
        }

        for truthy in ["1", "true", "TRUE", "yes", "on"] {
            crate::core::EnvKey::ZccacheDisable.set_var(truthy);
            let err = reject_banned_zccache_disable()
                .expect_err(&format!("truthy value {truthy:?} must be rejected"));
            assert!(
                matches!(err, SoldrError::InvalidConfiguration { .. }),
                "expected InvalidConfiguration, got {err:?}"
            );
            let msg = err.to_string();
            assert!(msg.contains("ZCCACHE_DISABLE"), "{msg}");
            assert!(msg.contains("banned"), "{msg}");
            assert!(msg.contains("soldr daemon status"), "{msg}");
            assert!(msg.contains("soldr logs paths"), "{msg}");
        }
    }
}
