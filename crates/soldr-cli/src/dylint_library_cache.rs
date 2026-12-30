//! Keep standalone lint-library builds in one compiler/home and path domain.
use crate::core::CommandEnvExt as _;
use running_process::broker::protocol_v2::SessionEnvVar;
use std::path::Path;
use std::process::Command;

use crate::core::SoldrPaths;

pub(crate) const BUILDING_LIBRARIES: &str = "DYLINT_BUILDING_LIBRARIES";
pub(crate) const SOURCE_ROOT: &str = "SOLDR_DYLINT_LIBRARY_SOURCE_ROOT";

/// Whether `DYLINT_BUILDING_LIBRARIES` is explicitly truthy in the current
/// process environment (set by `cargo-dylint` <= 6.3 and `soldr ci-test`).
pub(crate) fn explicit_building_libraries_env() -> bool {
    crate::core::EnvKey::DylintBuildingLibraries
        .var()
        .is_ok_and(|value| crate::core::flag_value(&value))
}

/// Shared predicate for Dylint lint-library Cargo builds (soldr#5202).
///
/// `cargo-dylint` 6.6 dropped `DYLINT_BUILDING_LIBRARIES=1` from its nested
/// `cargo build --release --target-dir <dir>` while still inheriting Soldr's
/// active Dylint scope (`SOLDR_DYLINT_TOOLCHAIN`, soldr#5168).
pub(crate) fn is_nested_library_build(args: &[String]) -> bool {
    is_nested_library_build_with_scope(
        args,
        crate::dylint_toolchain::active_scope_channel().is_some(),
    )
}

/// Pure-scope variant of [`is_nested_library_build`] for callers that already
/// resolved whether a Dylint scope is active.
///
/// Both branches require `cargo build` so non-build nested Cargo invocations
/// (`cargo metadata`, `cargo check`, `cargo dylint`, `cargo test`) inheriting
/// `DYLINT_BUILDING_LIBRARIES=1` or an active Dylint scope never trigger
/// library-build-only behavior.
pub(crate) fn is_nested_library_build_with_scope(args: &[String], in_dylint_scope: bool) -> bool {
    (explicit_building_libraries_env() || in_dylint_scope)
        && matches!(
            soldr_core::cargo_args::ParsedCargoInvocation::parse(args).subcommand,
            Some(soldr_core::cargo_args::CargoSubcommand::Builtin(
                soldr_core::cargo_args::BuiltinCargoVerb::Build
            ))
        )
}

/// Propagate `DYLINT_BUILDING_LIBRARIES=1` onto a nested lint-library build
/// command so the rustc wrapper (`session_transport::apply_compile_root`)
/// still recognizes it under `cargo-dylint` 6.6+ (soldr#5202).
pub(crate) fn propagate_building_libraries_env(
    command: &mut Command,
    args: &[String],
    in_dylint_scope: bool,
) {
    if is_nested_library_build_with_scope(args, in_dylint_scope) {
        command.env_key(crate::core::EnvKey::DylintBuildingLibraries, "1");
    }
}

/// Scrub target-lifecycle linker, sysroot, and rustflags variables before
/// compiling or testing a Dylint lint library.
///
/// Dylint lint libraries are host-native `rustc_private` cdylibs linked via
/// `dylint-link` (which invokes system `cc`) and loaded in-process by host
/// `dylint-driver`. Inheriting target-lifecycle `CARGO_TARGET_<HOST>_RUSTFLAGS`
/// (which carries `--sysroot=.../bin/syslib/gnu-linux-toolchain/...`,
/// `-L.../bin/syslib/{libuuid,alsa,xcb}/...`, and `-C link-self-contained=no`)
/// causes `rustc` on `x86_64-unknown-linux-gnu` to still emit `-fuse-ld=lld`
/// while withholding its self-contained `-B.../gcc-ld` directory, so
/// `dylint-link`'s `cc` fails with `collect2: fatal error: cannot find 'ld'`.
pub(crate) fn scrub_target_toolchain_env_for_library_build(command: &mut Command) {
    command.env_remove_key(crate::core::EnvKey::Rustflags);
    command.env_remove_key(crate::core::EnvKey::CargoEncodedRustflags);
    command.env_remove_key(crate::core::EnvKey::CargoBuildTarget);
    crate::core::env::remove_env_where(command, |name, value| {
        let key = name.to_string_lossy();
        if (key.starts_with("CARGO_TARGET_")
            && (key.ends_with("_RUSTFLAGS") || key.ends_with("_LINKER")))
            || matches!(
                key.as_ref(),
                "SOLDR_GNU_LINUX_SYSROOT"
                    | "SOLDR_GNU_LINUX_TOOLCHAIN_ROOT"
                    | "SOLDR_MUSL_LINUX_SYSROOT"
                    | "SOLDR_MUSL_LINUX_TOOLCHAIN_ROOT"
            )
        {
            return true;
        }
        let is_target_c_toolchain_key = key.starts_with("CC_")
            || key.starts_with("CXX_")
            || key.starts_with("AR_")
            || key.starts_with("RANLIB_")
            || key.starts_with("CFLAGS_")
            || key.starts_with("CXXFLAGS_")
            || key.starts_with("CXXSTDLIB")
            || key.starts_with("CMAKE_")
            || key.starts_with("PKG_CONFIG_");
        if is_target_c_toolchain_key {
            let val = value.to_string_lossy().replace('\\', "/");
            if val.contains("/syslib/") {
                return true;
            }
        }
        false
    });
}

/// Dylint execution flags needed when finalizing the child zccache plan.
#[derive(Clone, Copy)]
pub(crate) struct DylintCacheScope {
    pub(crate) active: bool,
    pub(crate) dependency_cook: bool,
}

impl DylintCacheScope {
    pub(crate) const fn new(active: bool, dependency_cook: bool) -> Self {
        Self {
            active,
            dependency_cook,
        }
    }
}

/// Apply nested library-build cache environment (marker propagation and
/// `ZCCACHE_WORKTREE_ROOT` remap) after the zccache plan is finalized,
/// skipping `soldr dylint cook` dependency-cook builds.
pub(crate) fn apply_library_build_cache_env(command: &mut Command, scope: DylintCacheScope) {
    if scope.dependency_cook {
        return;
    }
    let args = command
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    if is_nested_library_build_with_scope(&args, scope.active) {
        propagate_building_libraries_env(command, &args, scope.active);
        apply_target_remap(command, &args);
    }
}

/// Homes follow the selected compiler, including when the caller checkout has
/// a `.cargo/config.toml` directory that is not a registry/toolchain home.
pub(crate) fn apply_homes(
    command: &mut Command,
    cargo: &Path,
    paths: &SoldrPaths,
    caller_home: Option<&std::ffi::OsStr>,
) {
    if caller_home.is_none()
        && crate::binaries::home_origin_for_binary(cargo, paths)
            == crate::binaries::HomeOrigin::Managed
    {
        command.env_key(
            crate::core::EnvKey::CargoHome,
            crate::fetch::managed_cargo_home(paths),
        );
    }
}

/// `cargo-dylint` supplies a checkout-local symlink as `--target-dir`. Resolve
/// it before building, so rustc output/search/extern paths use the real store.
pub(crate) fn canonical_target_args(args: &[String]) -> Vec<String> {
    let mut args = args.to_vec();
    let mut index = 0;
    while index < args.len() {
        if args[index] == "--" {
            break;
        }
        if args[index] == "--target-dir" {
            if let Some(value) = args.get_mut(index + 1) {
                canonicalize_target(value);
            }
            index += 2;
        } else {
            if let Some(value) = args[index].strip_prefix("--target-dir=") {
                let mut value = value.to_owned();
                canonicalize_target(&mut value);
                args[index] = format!("--target-dir={value}");
            }
            index += 1;
        }
    }
    args
}

fn canonicalize_target(value: &mut String) {
    // A cold store has no toolchain child yet. Create the directory the build
    // would create anyway, then resolve its checkout-local parent symlink.
    let _ = std::fs::create_dir_all(&*value);
    if let Ok(path) = Path::new(value).canonicalize() {
        *value = path.to_string_lossy().into_owned();
    }
}

/// The library target is outside the source checkout. Use the shared closure
/// store root (when `target` lives inside a closure store) as the cache key
/// root so all lint libraries in the closure share one `ContextInstanceKey`
/// for shared registry dependencies (LINT-04 / soldr#5767).
pub(crate) fn apply_target_remap(command: &mut Command, args: &[String]) {
    if !crate::toolchain_dir_name::effective_command_env(
        command,
        crate::core::EnvKey::ZccachePathRemap,
    )
    .is_some_and(|value| value.eq_ignore_ascii_case("auto"))
    {
        return;
    }
    let cwd = command
        .get_current_dir()
        .map(Path::to_path_buf)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_default();
    let target = crate::core::cargo_target_dir::resolve_cargo_target_dir(
        &crate::core::cargo_target_dir::CargoTargetDirInputs::from_process(&cwd, args),
    );
    if let Some(target) = target {
        if let Some(source) = crate::toolchain_dir_name::effective_command_env(
            command,
            crate::core::EnvKey::SoldrDylintLibrarySourceRoot,
        )
        .or_else(|| {
            crate::toolchain_dir_name::effective_command_env(
                command,
                crate::core::EnvKey::ZccacheWorktreeRoot,
            )
        }) {
            command.env_key(crate::core::EnvKey::SoldrDylintLibrarySourceRoot, source);
        }
        let worktree_root = shared_closure_worktree_root(&target);
        command.env_key(crate::core::EnvKey::ZccacheWorktreeRoot, worktree_root);
    }
}

fn shared_closure_worktree_root(target: &Path) -> std::path::PathBuf {
    // ADV5-07: strip to the closure store parent ONLY when `parent` is a real
    // closure store (carrying `.soldr-libraries`), never for an arbitrary
    // user directory literally named `"shared"`.
    if let Some(parent) = target.parent() {
        if parent.join(".soldr-libraries").is_dir() {
            return parent.to_path_buf();
        }
    }
    target.to_path_buf()
}

/// Registry dependencies share the external target domain. Lint-local units
/// keep the source domain so identical lints can hit across checkouts sharing
/// that target. Change only the request, never this process's environment.
pub(crate) fn apply_compile_root(env: &mut [SessionEnvVar]) {
    let get = |key: &str| {
        env.iter()
            .find(|entry| entry.key == key)
            .map(|entry| entry.value.as_str())
    };
    if !get(BUILDING_LIBRARIES).is_some_and(crate::core::flag_value)
        || !get(crate::cache_lib::ZCCACHE_PATH_REMAP_ENV_VAR)
            .is_some_and(|value| value.eq_ignore_ascii_case("auto"))
    {
        return;
    }
    let Some(source) = get(SOURCE_ROOT).map(str::to_owned) else {
        return;
    };
    let Some(manifest) = get("CARGO_MANIFEST_DIR") else {
        return;
    };
    // ADV5-07: canonicalize both paths when present on disk so symlinked
    // worktree roots (e.g. `/var/...` -> `/mnt/...` or `/tmp` -> `/private/tmp`)
    // match `CARGO_MANIFEST_DIR` instead of silently busting zccache hits.
    let manifest_path = Path::new(manifest);
    let source_path = Path::new(&source);
    let (matches, remapped_source) = if manifest_path.starts_with(source_path) {
        (true, source)
    } else if let (Ok(canon_manifest), Ok(canon_source)) =
        (manifest_path.canonicalize(), source_path.canonicalize())
    {
        if canon_manifest.starts_with(&canon_source) {
            (true, canon_source.to_string_lossy().into_owned())
        } else {
            (false, source)
        }
    } else {
        (false, source)
    };
    if !matches {
        return;
    }
    if let Some(root) = env
        .iter_mut()
        .find(|entry| entry.key == crate::cache_lib::ZCCACHE_WORKTREE_ROOT_ENV_VAR)
    {
        root.value = remapped_source;
    }
}

#[cfg(test)]
#[path = "dylint_library_cache_tests.rs"]
mod tests;
