//! Runtime executable identities: the compiler, Dylint and daemon shims
//! materialized from the running soldr binary. Split from `binaries.rs`.

use super::*;

pub(crate) fn current_soldr_binary() -> Result<std::path::PathBuf, SoldrError> {
    std::env::current_exe().map_err(SoldrError::from)
}

/// Materialize a compiler-named multicall shim for use as Cargo's managed
/// wrapper. The current executable may itself be a Cargo multicall hardlink,
/// so it is not a safe wrapper path: Cargo would invoke that alias with the
/// compiler path and re-enter the front door. A versioned compiler identity
/// makes the wrapper contract explicit and keeps soldr versions isolated.
pub(crate) fn rustc_wrapper_shim_binary(
    paths: &SoldrPaths,
) -> Result<std::path::PathBuf, SoldrError> {
    tool_shim_binary(paths, "rustc")
}

/// Materialize a versioned multicall shim named `<tool>` from the running soldr image.
pub(crate) fn tool_shim_binary(
    paths: &SoldrPaths,
    tool: &str,
) -> Result<std::path::PathBuf, SoldrError> {
    let target = paths
        .versioned_shims_dir()
        .join(format!("{tool}{}", std::env::consts::EXE_SUFFIX));
    let source = crate::shim_materialize::soldr_binary_source()?;
    crate::shim_materialize::materialize_multicall_shim(&source, &target)?;
    // Every Cargo run resolves its wrapper here: keep this version's dir
    // visibly in use for the stale-version GC (another soldr version
    // sharing the root runs that GC).
    crate::gc::touch_version_last_used(paths);
    Ok(target)
}

/// Materialize the dedicated Dylint wrapper identity used when cargo-dylint
/// nests its workspace driver inside `RUSTC_WRAPPER`.
pub(crate) fn dylint_wrapper_shim_binary(
    paths: &SoldrPaths,
) -> Result<std::path::PathBuf, SoldrError> {
    let target = paths
        .versioned_shims_dir()
        .join(format!("soldr-dylint{}", std::env::consts::EXE_SUFFIX));
    let source = crate::shim_materialize::soldr_binary_source()?;
    crate::shim_materialize::materialize_multicall_shim(&source, &target)?;
    // Every Cargo run resolves its wrapper here: keep this version's dir
    // visibly in use for the stale-version GC (another soldr version
    // sharing the root runs that GC).
    crate::gc::touch_version_last_used(paths);
    Ok(target)
}

/// Materialize the GUI argv[0] identity from the single soldr image.
#[cfg(feature = "ui")]
pub(crate) fn ui_shim_binary(paths: &SoldrPaths) -> Result<std::path::PathBuf, SoldrError> {
    versioned_alias(paths, "soldr-ui")
}

/// Canonical CLI identity used by UI child commands, including from an alias.
#[cfg(feature = "ui")]
pub(crate) fn ui_cli_binary(paths: &SoldrPaths) -> Result<std::path::PathBuf, SoldrError> {
    versioned_alias(paths, "soldr")
}

#[cfg(feature = "ui")]
fn versioned_alias(paths: &SoldrPaths, stem: &str) -> Result<std::path::PathBuf, SoldrError> {
    let target = paths
        .versioned_shims_dir()
        .join(format!("{stem}{}", std::env::consts::EXE_SUFFIX));
    let source = crate::shim_materialize::soldr_binary_source()?;
    crate::shim_materialize::materialize_multicall_shim(&source, &target)?;
    crate::gc::touch_version_last_used(paths);
    Ok(target)
}

/// Materialize the daemon's stable process/service identity next to soldr.
pub(crate) fn soldr_daemon_binary() -> Result<std::path::PathBuf, SoldrError> {
    materialize_runtime_alias("soldr-daemon")
}

/// Materialize the phone-home service's argv[0] identity from the same binary.
pub(crate) fn soldr_agent_binary() -> Result<std::path::PathBuf, SoldrError> {
    materialize_runtime_alias("soldr-agent")
}

/// Ensure compiler-side daemon recovery has a canonically named executable.
///
/// The managed Cargo front door normally injects this handoff once for every
/// compiler child. Direct `RUSTC_WRAPPER` / `zccache-soldr` invocations do not
/// have that parent, so recover it lazily after the first failed daemon probe.
/// Reuse an existing sibling without hashing; only first use materializes the
/// multicall alias.
pub(crate) fn ensure_daemon_executable_handoff() -> Result<std::path::PathBuf, SoldrError> {
    let env_var = crate::core::EnvKey::SoldrInternalDaemonExe;
    if let Some(configured) = non_empty_env_path(env_var).filter(|path| {
        path.is_file()
            && path
                .file_stem()
                .and_then(std::ffi::OsStr::to_str)
                .is_some_and(|stem| stem.eq_ignore_ascii_case("soldr-daemon"))
    }) {
        return Ok(configured);
    }

    let current = std::env::current_exe().map_err(SoldrError::from)?;
    let sibling = current
        .parent()
        .map(|parent| crate::platform::executable::name::sibling(parent, "soldr-daemon"));
    let daemon = sibling
        .filter(|path| path.is_file())
        .map(Ok)
        .unwrap_or_else(soldr_daemon_binary)?;
    crate::core::EnvKey::SoldrInternalDaemonExe.set_var(&daemon);
    Ok(daemon)
}

pub(super) fn materialize_runtime_alias(stem: &str) -> Result<std::path::PathBuf, SoldrError> {
    let source = crate::shim_materialize::soldr_binary_source()?;
    let current = std::env::current_exe().map_err(SoldrError::from)?;
    let file = crate::platform::executable::name::native(stem);
    let (current_target, source_target) = runtime_alias_targets(&source, &current, &file)?;
    crate::shim_materialize::install_standalone_binary(&source, &current_target)?;

    // Self-relocated wrapper invocations run from a GC-managed runtime dir,
    // while `soldr_binary_source()` intentionally points at the package-owned
    // original. Keep both layouts complete: lifecycle resolves beside
    // `current_exe`, and package commands resolve beside the original.
    if let Some(source_target) = source_target {
        crate::shim_materialize::install_standalone_binary(&source, &source_target)?;
    }
    Ok(current_target)
}

pub(super) fn runtime_alias_targets(
    source: &std::path::Path,
    current: &std::path::Path,
    file: &str,
) -> Result<(std::path::PathBuf, Option<std::path::PathBuf>), SoldrError> {
    let current_parent = current.parent().ok_or_else(|| {
        SoldrError::Other(format!(
            "running soldr has no parent: {}",
            current.display()
        ))
    })?;
    let current_target = current_parent.join(file);
    let source_target = source
        .parent()
        .map(|parent| parent.join(file))
        .filter(|target| *target != current_target);
    Ok((current_target, source_target))
}

/// Materialize the `zccache-soldr` RUSTC_WRAPPER/CC shim name
/// (soldr#1081) from the main `soldr` binary. Native-C caching
/// injects this stable basename into `CC`/`CXX` so cc-rs build-script
/// compiles route through the soldr-daemon embedded zccache service
/// over the broker SESSION route.
///
/// The shim must be version-scoped just like the Rust compiler shim. A test
/// process running an older bootstrapped Soldr can overlap the source-built
/// CI process; an unversioned `~/.soldr/bin/zccache-soldr` let those versions
/// replace each other's native-compiler protocol endpoint mid-build.
pub(crate) fn zccache_soldr_shim_binary() -> Result<std::path::PathBuf, SoldrError> {
    let paths = SoldrPaths::new()?;
    paths.ensure_dirs()?;
    zccache_soldr_shim_binary_at(&paths)
}

pub(super) fn zccache_soldr_shim_binary_at(
    paths: &SoldrPaths,
) -> Result<std::path::PathBuf, SoldrError> {
    let file = crate::platform::executable::name::native("zccache-soldr");
    let source = crate::shim_materialize::soldr_binary_source()?;
    let target = zccache_soldr_shim_target(paths, &source)?.join(file);
    crate::shim_materialize::materialize_multicall_shim(&source, &target)?;
    // Every Cargo run resolves its wrapper here: keep this version's dir
    // visibly in use for the stale-version GC (another soldr version
    // sharing the root runs that GC).
    crate::gc::touch_version_last_used(paths);
    Ok(target)
}

pub(super) fn zccache_soldr_shim_target(
    paths: &SoldrPaths,
    source: &std::path::Path,
) -> Result<std::path::PathBuf, SoldrError> {
    let cache = crate::daemon::image_hash::machine_scoped_cache_dir(
        &paths.cache.join("native-shim-image-hash"),
    );
    let digest = crate::daemon::image_hash::cached_blake3_hex(&cache, source)?;
    Ok(paths.versioned_shims_dir().join("images").join(digest))
}

/// Resolve `<stem>` as a sibling of the running executable (adding
/// `.exe` on Windows), falling back to the bare stem when the sibling
/// is absent so a PATH lookup can still find it.
pub(super) fn sibling_binary(stem: &str) -> std::path::PathBuf {
    let file = crate::platform::executable::name::native(stem);
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join(&file);
            if sibling.is_file() {
                return sibling;
            }
        }
    }
    std::path::PathBuf::from(stem)
}
