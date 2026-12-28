//! soldr#4308: `rustup component add` / `target add`, made aware of the
//! read-only `SOLDR_TOOLCHAIN_LOWER`. A provided toolchain is never mutated.

use crate::core::tools::rustup::{
    MutationRequest, Rustup, RustupComponent, RustupProfile, ToolchainFlagPosition,
    ToolchainSelector,
};
use crate::core::CommandEnvExt as _;
use std::path::{Path, PathBuf};

use crate::apply_implicit_toolchain_homes;
use crate::core::rustup_home_lock::RustupHomeGuard;
use crate::core::{ReadOnlyLowerDir, SoldrError};
use crate::rustup_binary;

/// soldr#4308: the stamped `channel` toolchain in `SOLDR_TOOLCHAIN_LOWER`.
pub(crate) fn lower_toolchain_dir(channel: &str) -> Option<ReadOnlyLowerDir> {
    let lower = crate::core::toolchain_lower()?;
    crate::core::scope::lower_toolchain_dir_in(&lower, channel, crate::pyo3_detect::host_triple())
        .map(ReadOnlyLowerDir::new)
}

/// Dylint launches Rustup against the effective home, so make its stamped
/// nightly visible there before checking readiness or resolving its compiler.
/// Requires `&RustupHomeGuard` so mutations cannot run unlocked (soldr#5135).
pub(crate) fn install_dylint_toolchain(
    guard: &RustupHomeGuard,
    channel: &str,
) -> Result<i32, SoldrError> {
    if let Some(lower) = lower_toolchain_dir(channel) {
        link_lower_into_rustup_home(guard, &lower)?;
    }
    crate::toolchain::rustup_toolchain_install_with_profile(guard, channel, Some("minimal"))
}

fn link_lower_into_rustup_home(
    guard: &RustupHomeGuard,
    lower: &ReadOnlyLowerDir,
) -> std::io::Result<()> {
    let lower_path = lower.as_path();
    let name = lower_path.file_name().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "lower toolchain has no name",
        )
    })?;
    let toolchains = guard.home().join("toolchains");
    let destination = toolchains.join(name);
    if destination.is_dir() {
        return Ok(());
    }
    std::fs::create_dir_all(&toolchains)?;
    let source = std::fs::canonicalize(lower_path)?;
    match crate::platform::fs::links::create(&source.to_string_lossy(), &destination, true) {
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists && destination.is_dir() => {
            Ok(())
        }
        result => result,
    }
}

/// A provided toolchain is never mutated: a present component or target is
/// already installed, a missing one is the typed read-only-lower error.
fn lower_toolchain_add(
    channel: &str,
    what: &str,
    present: impl FnOnce(&std::path::Path) -> bool,
) -> Option<Result<i32, SoldrError>> {
    let dir = lower_toolchain_dir(channel)?;
    if present(dir.as_path()) {
        return Some(Ok(0));
    }
    let lower = crate::core::toolchain_lower().unwrap_or_default();
    Some(Err(SoldrError::ToolchainLowerReadOnly(
        crate::core::ReadOnlyLowerError {
            what: what.to_string(),
            channel: channel.to_string(),
            lower: lower.display().to_string(),
        },
    )))
}

/// Lock-free check: whether the effective rustup home has its own distinct
/// toolchain for `channel` rather than a link to `SOLDR_TOOLCHAIN_LOWER`.
pub(crate) fn effective_home_has_distinct_toolchain(channel: &str) -> bool {
    let Some(lower_dir) = lower_toolchain_dir(channel) else {
        return false;
    };
    effective_rustup_home_for_lower()
        .is_some_and(|h| home_has_distinct_toolchain(&h, channel, lower_dir.as_path()))
}

/// Lock-free read-only check that `component` is satisfied by the read-only
/// lower for `channel` (or is an optional doc component skippable under
/// non-strict mode).
pub(crate) fn check_lower_component(channel: &str, component: &str) -> Result<(), SoldrError> {
    if let Some(lower_dir) = lower_toolchain_dir(channel) {
        let host = crate::pyo3_detect::host_triple();
        if skip_optional_component_missing_from_lower(
            lower_dir.as_path(),
            host,
            channel,
            component,
            lower_is_strict(),
        ) {
            return Ok(());
        }
        if let Some(result) =
            lower_toolchain_add(channel, &format!("component {component}"), |dir| {
                crate::core::scope::lower_toolchain_has_component(dir, host, component)
            })
        {
            result?;
        }
    }
    Ok(())
}

/// Lock-free read-only check that `target` is present in the read-only lower
/// for `channel`.
pub(crate) fn check_lower_target(channel: &str, target: &str) -> Result<(), SoldrError> {
    if let Some(result) = lower_toolchain_add(channel, &format!("target {target}"), |dir| {
        crate::core::scope::lower_toolchain_has_target(dir, target)
    }) {
        result?;
    }
    Ok(())
}
/// soldr#4934: documentation components never take part in a build, so a read-only
/// lower without one is not worth a failed job (or a writable copy of the whole
/// toolchain, 2.4 GB per slot on the Dells). Anything else, and everything under
/// `SOLDR_TOOLCHAIN_LOWER_STRICT`, still fails with the typed read-only error.
/// `SOLDR_TOOLCHAIN_LOWER_STRICT`: a lower miss fails instead of being tolerated.
fn lower_is_strict() -> bool {
    crate::core::env::EnvKey::SoldrToolchainLowerStrict
        .var()
        .is_ok_and(|value| crate::core::flag_value(&value))
}

const OPTIONAL_DOC_COMPONENTS: [&str; 4] = [
    "rust-docs",
    "rust-docs-json",
    "rust-docs-json-preview",
    "rustc-docs",
];

/// True (after logging which component and which lower) when `component` is a
/// documentation component the lower toolchain `dir` lacks and the caller may
/// skip it. A present component, a build component and strict mode are never skipped.
fn skip_optional_component_missing_from_lower(
    dir: &Path,
    host: &str,
    channel: &str,
    component: &str,
    strict: bool,
) -> bool {
    if strict
        || !OPTIONAL_DOC_COMPONENTS.contains(&component)
        || crate::core::scope::lower_toolchain_has_component(dir, host, component)
    {
        return false;
    }
    eprintln!(
        "soldr: skipping optional component {component} for {channel}: the read-only toolchain lower {} \
         does not have it, and it is not needed to build (no writable copy of the toolchain is made; \
         set SOLDR_TOOLCHAIN_LOWER_STRICT=1 to fail instead, or add {component} to the lower image)",
        dir.display(),
    );
    true
}

/// soldr#4851: make room for a writable `channel` toolchain in `home` when
/// the one there is a link into the read-only `lower_root`.
///
/// Returns `Ok(true)` when the link was removed: the caller then installs
/// the toolchain into `home` and adds `what` to it. The lower is never
/// written. `Ok(false)` means `home`'s toolchain is not lower-backed.
///
/// The typed read-only error is kept in two cases: `strict`
/// (`SOLDR_TOOLCHAIN_LOWER_STRICT`), and a lower entry named `<channel>`
/// without the host. rustup installs to `<channel>-<host>`, so a bare
/// `<channel>` link would be mounted again and shadow the writable copy.
pub(crate) fn detach_lower_link(
    guard: &RustupHomeGuard,
    channel: &str,
    host: &str,
    lower_root: &ReadOnlyLowerDir,
    strict: bool,
    what: &str,
) -> Result<bool, SoldrError> {
    let home = guard.home();
    let lower_root_path = lower_root.as_path();
    let Some(lower_dir) =
        crate::core::scope::lower_toolchain_dir_in(lower_root_path, channel, host)
    else {
        return Ok(false);
    };
    let read_only = || {
        SoldrError::ToolchainLowerReadOnly(crate::core::ReadOnlyLowerError {
            what: what.to_string(),
            channel: channel.to_string(),
            lower: lower_root_path.display().to_string(),
        })
    };
    let qualified = format!("{channel}-{host}");
    for name in [channel, qualified.as_str()] {
        let link = home.join("toolchains").join(name);
        let is_link = std::fs::symlink_metadata(&link)
            .is_ok_and(|meta| crate::platform::fs::links::is_link_or_reparse(&meta));
        if !is_link || !same_canonical_dir(&link, &lower_dir) {
            continue;
        }
        if strict || name == channel {
            return Err(read_only());
        }
        crate::platform::fs::links::remove_if_exists(&link)?;
        return Ok(true);
    }
    Ok(false)
}

/// soldr#4851: when `guard.home()`'s `channel` toolchain is the read-only lower
/// and it lacks `what`, replace the link with a writable install so the caller's
/// `rustup target add` / `component add` can succeed. A no-op without a
/// lower, or when the home already has its own toolchain. Requires
/// `&RustupHomeGuard` so locked and mutated homes cannot diverge.
pub(crate) fn provision_writable_on_lower_miss(
    guard: &RustupHomeGuard,
    cargo_home: &Path,
    channel: &str,
    what: &str,
) -> Result<(), SoldrError> {
    let Some(lower_root) = crate::core::toolchain_lower().map(ReadOnlyLowerDir::new) else {
        return Ok(());
    };
    let home = guard.home();
    let host = crate::pyo3_detect::host_triple();
    let strict = lower_is_strict();
    if !detach_lower_link(guard, channel, host, &lower_root, strict, what)? {
        return Ok(());
    }
    install_writable_after_detach(home, cargo_home, channel, &lower_root, what)
}

fn install_writable_after_detach(
    home: &Path,
    cargo_home: &Path,
    channel: &str,
    lower_root: &ReadOnlyLowerDir,
    what: &str,
) -> Result<(), SoldrError> {
    eprintln!(
        "soldr: the read-only toolchain lower {} has {channel} but not {what}; installing a \
         writable {channel} in {} (the lower is left untouched). Add {what} to the lower image \
         to avoid this download, or set SOLDR_TOOLCHAIN_LOWER_STRICT=1 to fail instead.",
        lower_root.as_path().display(),
        home.display(),
    );
    let context = format!("rustup toolchain install {channel}");
    crate::core::forbid_toolchain_install_tripwire(&context)?;
    let rustup = rustup_binary();
    let selector = parse_toolchain_selector(channel)?;
    let mut command = Rustup::new(&rustup).render_isolated_install(
        home,
        MutationRequest::ToolchainInstall {
            channel: selector,
            profile: RustupProfile::Minimal,
            components: &[],
            targets: &[],
            no_self_update: true,
        },
    );
    command.env_key(crate::core::EnvKey::CargoHome, cargo_home);
    command.env_key(crate::core::EnvKey::RustupHome, home);
    crate::rustup_origin::route(&mut command);
    let status = crate::exit_guard::run_child_command(
        &mut command,
        &context,
        "toolchain-install",
        crate::core::InstallerWatchdogConfig::from_env(
            crate::toolchain::TOOLCHAIN_COMMAND_TIMEOUT_ENV_VAR,
        ),
    )?;
    if status.success() {
        Ok(())
    } else {
        Err(SoldrError::Other(format!("{context} exited with {status}")))
    }
}

fn effective_rustup_home_for_lower() -> Option<PathBuf> {
    if let Some(explicit) = crate::core::toolchain_homes::ToolchainEnv::from_process()
        .rustup_home
        .filter(|value| !value.is_empty())
    {
        return Some(PathBuf::from(explicit));
    }
    if crate::core::current_scope().is_some() {
        if let Ok(paths) = crate::core::SoldrPaths::new() {
            return Some(crate::fetch::managed_rustup_home(&paths));
        }
    }
    crate::toolchain::effective_rustup_home()
}

pub(crate) fn rustup_component_add(
    guard: &RustupHomeGuard,
    channel: &str,
    component: &str,
) -> Result<i32, SoldrError> {
    rustup_component_add_at(guard, channel, component)
}

/// Like [`rustup_component_add`], pinned to the exact locked Dylint home whose
/// toolchain directory [`crate::dylint_toolchain_readiness`] probes (soldr#4687).
pub(crate) fn rustup_component_add_for_dylint(
    guard: &RustupHomeGuard,
    channel: &str,
    component: &str,
) -> Result<i32, SoldrError> {
    rustup_component_add_at(guard, channel, component)
}

/// Remove a component from the writable Dylint toolchain in `guard.home()` before
/// re-adding it to repair a poisoned `lib/rustlib/components` claim (soldr#4687).
pub(crate) fn rustup_component_remove_for_dylint(
    guard: &RustupHomeGuard,
    channel: &str,
    component: &str,
) -> Result<i32, SoldrError> {
    crate::core::forbid_toolchain_install_tripwire(&format!(
        "rustup component remove {component} --toolchain {channel}"
    ))?;
    let mut command = build_rustup_component_command(guard.home(), "remove", channel, component)?;
    let status = crate::toolchain_funnel::run_mutation_locked(
        guard,
        &mut command,
        &format!("rustup component remove {component} --toolchain {channel}"),
    )?;
    Ok(status.code().unwrap_or(1))
}

fn parse_toolchain_selector(channel: &str) -> Result<ToolchainSelector<'_>, SoldrError> {
    ToolchainSelector::parse(channel).map_err(|e| SoldrError::InvalidConfiguration {
        message: format!("invalid toolchain channel `{channel}`: {e}"),
    })
}

fn build_rustup_component_command(
    home: &Path,
    verb: &str,
    channel: &str,
    component: &str,
) -> Result<std::process::Command, SoldrError> {
    let rustup = rustup_binary();
    let selector = parse_toolchain_selector(channel)?;
    let comp = RustupComponent::parse(component).map_err(|e| SoldrError::InvalidConfiguration {
        message: format!("invalid rustup component `{component}`: {e}"),
    })?;
    let request = match verb {
        "remove" => MutationRequest::ComponentRemove {
            toolchain: selector,
            component: comp,
        },
        _ => MutationRequest::ComponentAdd {
            toolchain: Some(selector),
            component: comp,
        },
    };
    let mut command = Rustup::new(&rustup).render_isolated_install(home, request);
    apply_implicit_toolchain_homes(&mut command);
    if verb == "add" {
        crate::rustup_origin::route(&mut command);
    }
    command.env_key(crate::core::EnvKey::RustupHome, home);
    Ok(command)
}

fn read_only_lower_error(channel: &str, what: &str, lower_root: &Path) -> SoldrError {
    SoldrError::ToolchainLowerReadOnly(crate::core::ReadOnlyLowerError {
        what: what.to_string(),
        channel: channel.to_string(),
        lower: lower_root.display().to_string(),
    })
}

fn effective_cargo_home_for_lower() -> Result<PathBuf, SoldrError> {
    let paths = crate::core::SoldrPaths::new()?;
    let env = crate::core::toolchain_homes::ToolchainEnv::from_process();
    Ok(
        crate::core::toolchain_homes::ToolchainHomes::provision(&env, &paths)
            .cargo_home
            .value,
    )
}

struct LowerAddContext<'a> {
    guard: &'a RustupHomeGuard,
    channel: &'a str,
    host: &'a str,
    lower_root: &'a ReadOnlyLowerDir,
    lower_dir: &'a Path,
    strict: bool,
}

/// soldr#4851: decide whether a component/target add against a lower-backed
/// toolchain is a hit (`Ok(true)` — zero rustup calls), must fail closed under
/// `strict`, or should detach the lower link and install a writable toolchain
/// under the already-held home lock before running the rustup mutation.
fn resolve_lower_for_add(
    ctx: &LowerAddContext<'_>,
    what: &str,
    present_in_lower: bool,
    install_writable: impl FnOnce(&Path) -> Result<(), SoldrError>,
) -> Result<bool, SoldrError> {
    if present_in_lower {
        return Ok(true);
    }
    if ctx.strict {
        return Err(read_only_lower_error(
            ctx.channel,
            what,
            ctx.lower_root.as_path(),
        ));
    }
    let home = ctx.guard.home();
    // Re-check under the caller's held lock: a sibling may have already detached
    // the lower link and installed a writable copy.
    if home_has_distinct_toolchain(home, ctx.channel, ctx.lower_dir) {
        return Ok(false);
    }
    if detach_lower_link(
        ctx.guard,
        ctx.channel,
        ctx.host,
        ctx.lower_root,
        ctx.strict,
        what,
    )? {
        install_writable(home)?;
        return Ok(false);
    }
    // Lower is served directly without a detachable host-qualified link in
    // `home` (for example a bare-named `<channel>` lower): preserve the typed
    // read-only-lower error instead of bypassing it to rustup.
    Err(read_only_lower_error(
        ctx.channel,
        what,
        ctx.lower_root.as_path(),
    ))
}

fn rustup_component_add_at(
    guard: &RustupHomeGuard,
    channel: &str,
    component: &str,
) -> Result<i32, SoldrError> {
    let home = guard.home();
    let host = crate::pyo3_detect::host_triple();
    let use_lower = lower_toolchain_dir(channel)
        .filter(|lower_dir| !home_has_distinct_toolchain(home, channel, lower_dir.as_path()));
    if let Some(lower_dir) = &use_lower {
        let strict = lower_is_strict();
        if skip_optional_component_missing_from_lower(
            lower_dir.as_path(),
            host,
            channel,
            component,
            strict,
        ) {
            return Ok(0);
        }
        if crate::core::scope::lower_toolchain_has_component(lower_dir.as_path(), host, component) {
            return Ok(0);
        }
        let lower_root = ReadOnlyLowerDir::new(crate::core::toolchain_lower().unwrap_or_default());
        let what = format!("component {component}");
        if strict {
            return Err(read_only_lower_error(channel, &what, lower_root.as_path()));
        }
        let cargo_home = effective_cargo_home_for_lower()?;
        let desc = format!("rustup component add {component} --toolchain {channel}");
        let ctx = LowerAddContext {
            guard,
            channel,
            host,
            lower_root: &lower_root,
            lower_dir: lower_dir.as_path(),
            strict,
        };
        let hit = resolve_lower_for_add(&ctx, &what, false, |h| {
            install_writable_after_detach(h, &cargo_home, channel, &lower_root, &what)
        })?;
        if hit {
            return Ok(0);
        }
        crate::core::forbid_toolchain_install_tripwire(&desc)?;
        let mut command = build_rustup_component_command(home, "add", channel, component)?;
        let status = crate::toolchain_funnel::run_mutation_locked(guard, &mut command, &desc)?;
        return Ok(status.code().unwrap_or(1));
    }
    crate::core::forbid_toolchain_install_tripwire(&format!(
        "rustup component add {component} --toolchain {channel}"
    ))?;
    let mut command = build_rustup_component_command(home, "add", channel, component)?;
    let status = crate::toolchain_funnel::run_mutation_locked(
        guard,
        &mut command,
        &format!("rustup component add {component} --toolchain {channel}"),
    )?;
    Ok(status.code().unwrap_or(1))
}

pub(crate) fn rustup_target_add(
    guard: &RustupHomeGuard,
    channel: &str,
    target: &str,
) -> Result<i32, SoldrError> {
    rustup_targets_add(guard, channel, &[target.to_string()])
}

/// Batch one or more `rustup target add --toolchain <channel> <t1> <t2> ...`
/// requests into a single rustup invocation so rustup downloads and unpacks
/// all missing targets concurrently (soldr#4519).
pub(crate) fn rustup_targets_add(
    guard: &RustupHomeGuard,
    channel: &str,
    targets: &[String],
) -> Result<i32, SoldrError> {
    rustup_targets_add_at(
        guard,
        channel,
        targets,
        crate::core::scope::lower_toolchain_has_target,
    )
}

/// Like [`rustup_targets_add`], pinned to the exact locked Dylint home whose
/// toolchain directory [`crate::dylint_target`] probes (soldr#4612).
///
/// Only short-circuits against `SOLDR_TOOLCHAIN_LOWER` when `guard.home()`'s ready
/// toolchain actually resolves to that lower (so a separate writable toolchain
/// in `home` still receives the target install), and checks for a real
/// `libcore-*.rlib` rather than an empty target directory.
pub(crate) fn rustup_targets_add_for_dylint(
    guard: &RustupHomeGuard,
    channel: &str,
    targets: &[String],
) -> Result<i32, SoldrError> {
    rustup_targets_add_at(
        guard,
        channel,
        targets,
        crate::dylint_target::target_std_installed,
    )
}

fn same_canonical_dir(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => a == b,
    }
}

#[expect(clippy::wildcard_enum_match_arm, reason = "baseline, soldr#5136")]
fn home_has_distinct_toolchain(home: &Path, channel: &str, lower_dir: &Path) -> bool {
    match crate::dylint_toolchain_readiness::dylint_toolchain_readiness_at(home, channel) {
        crate::dylint_toolchain_readiness::DylintToolchainReadiness::Ready {
            directory, ..
        } => !same_canonical_dir(&directory, lower_dir),
        _ => false,
    }
}

fn build_rustup_targets_add_command(
    home: &Path,
    channel: &str,
    targets: &[String],
) -> Result<std::process::Command, SoldrError> {
    let rustup = rustup_binary();
    let selector = parse_toolchain_selector(channel)?;
    let mut command = Rustup::new(&rustup).render_isolated_install(
        home,
        MutationRequest::TargetsAdd {
            toolchain: Some(selector),
            targets,
            toolchain_position: ToolchainFlagPosition::BeforeTargets,
        },
    );
    apply_implicit_toolchain_homes(&mut command);
    crate::rustup_origin::route(&mut command);
    command.env_key(crate::core::EnvKey::RustupHome, home);
    Ok(command)
}

fn rustup_targets_add_at(
    guard: &RustupHomeGuard,
    channel: &str,
    targets: &[String],
    lower_has_target: impl Fn(&Path, &str) -> bool,
) -> Result<i32, SoldrError> {
    if targets.is_empty() {
        return Ok(0);
    }
    let home = guard.home();
    let host = crate::pyo3_detect::host_triple();
    let use_lower = lower_toolchain_dir(channel)
        .filter(|lower_dir| !home_has_distinct_toolchain(home, channel, lower_dir.as_path()));
    if let Some(lower_dir) = &use_lower {
        let missing: Vec<&str> = targets
            .iter()
            .map(String::as_str)
            .filter(|target| !lower_has_target(lower_dir.as_path(), target))
            .collect();
        if missing.is_empty() {
            return Ok(0);
        }
        let lower_root = ReadOnlyLowerDir::new(crate::core::toolchain_lower().unwrap_or_default());
        let strict = lower_is_strict();
        let what = format!("target {}", missing.join(" "));
        if strict {
            return Err(read_only_lower_error(channel, &what, lower_root.as_path()));
        }
        let cargo_home = effective_cargo_home_for_lower()?;
        let joined = targets.join(" ");
        let desc = format!("rustup target add {joined} --toolchain {channel}");
        let ctx = LowerAddContext {
            guard,
            channel,
            host,
            lower_root: &lower_root,
            lower_dir: lower_dir.as_path(),
            strict,
        };
        let hit = resolve_lower_for_add(&ctx, &what, false, |h| {
            install_writable_after_detach(h, &cargo_home, channel, &lower_root, &what)
        })?;
        if hit {
            return Ok(0);
        }
        crate::core::forbid_toolchain_install_tripwire(&desc)?;
        let mut command = build_rustup_targets_add_command(home, channel, targets)?;
        let status = crate::toolchain_funnel::run_mutation_locked(guard, &mut command, &desc)?;
        return Ok(status.code().unwrap_or(1));
    }
    let joined = targets.join(" ");
    crate::core::forbid_toolchain_install_tripwire(&format!(
        "rustup target add {joined} --toolchain {channel}"
    ))?;
    let mut command = build_rustup_targets_add_command(home, channel, targets)?;
    let status = crate::toolchain_funnel::run_mutation_locked(
        guard,
        &mut command,
        &format!("rustup target add {joined} --toolchain {channel}"),
    )?;
    Ok(status.code().unwrap_or(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_stub_toolchain(dir: &Path) {
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        std::fs::create_dir_all(dir.join("lib/rustlib")).unwrap();
        std::fs::write(dir.join("lib/rustlib/multirust-channel-manifest.toml"), "").unwrap();
        std::fs::write(
            dir.join("bin")
                .join(crate::platform::executable::name::native("rustc")),
            "",
        )
        .unwrap();
    }

    #[test]
    fn build_rustup_component_command_pins_explicit_rustup_home() {
        let home = Path::new("/tmp/soldr-test-rustup-overlay");
        let cmd =
            build_rustup_component_command(home, "add", "nightly-2026-08-15", "rustc-dev").unwrap();
        let rustup_home = cmd
            .get_envs()
            .find(|(k, _)| k.eq_ignore_ascii_case(crate::core::RUSTUP_HOME_ENV_VAR))
            .and_then(|(_, v)| v);
        assert_eq!(rustup_home, Some(home.as_os_str()));
        let args: Vec<_> = cmd.get_args().collect();
        assert_eq!(
            args,
            [
                "component",
                "add",
                "--toolchain",
                "nightly-2026-08-15",
                "rustc-dev"
            ]
        );
    }

    #[test]
    fn build_rustup_targets_add_command_pins_explicit_rustup_home() {
        let home = Path::new("/tmp/soldr-test-rustup-overlay");
        let cmd = build_rustup_targets_add_command(
            home,
            "nightly-2026-08-15",
            &["x86_64-apple-darwin".to_string()],
        )
        .unwrap();
        let rustup_home = cmd
            .get_envs()
            .find(|(k, _)| k.eq_ignore_ascii_case(crate::core::RUSTUP_HOME_ENV_VAR))
            .and_then(|(_, v)| v);
        assert_eq!(rustup_home, Some(home.as_os_str()));
    }

    #[test]
    fn build_rustup_commands_reject_invalid_channel_or_component_without_panicking() {
        let home = Path::new("/tmp/soldr-test-rustup-overlay");
        assert!(matches!(
            build_rustup_component_command(home, "add", "--bad-channel", "rustc-dev"),
            Err(SoldrError::InvalidConfiguration { .. })
        ));
        assert!(matches!(
            build_rustup_component_command(home, "add", "", "rustc-dev"),
            Err(SoldrError::InvalidConfiguration { .. })
        ));
        assert!(matches!(
            build_rustup_component_command(home, "add", "nightly-2026-08-15", "--bad-component"),
            Err(SoldrError::InvalidConfiguration { .. })
        ));
        assert!(matches!(
            build_rustup_targets_add_command(
                home,
                "--bad-channel",
                &["x86_64-apple-darwin".to_string()],
            ),
            Err(SoldrError::InvalidConfiguration { .. })
        ));
    }

    #[test]
    fn home_has_distinct_toolchain_distinguishes_overlay_copy_from_lower_link() {
        let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let channel = "nightly-2026-08-15";
        let lower_dir = root.path().join("lower/toolchains").join(channel);
        write_stub_toolchain(&lower_dir);

        // Separate directory in home: distinct from lower_dir.
        let copy_home = root.path().join("copy-home");
        write_stub_toolchain(&copy_home.join("toolchains").join(channel));
        assert!(home_has_distinct_toolchain(&copy_home, channel, &lower_dir));

        // Linked to lower_dir: same canonical directory, not distinct.
        let linked_home = root.path().join("linked-home");
        crate::toolchain_funnel::with_home_lock_at(&linked_home, "link test", |guard| {
            link_lower_into_rustup_home(guard, &ReadOnlyLowerDir::new(lower_dir.clone()))
                .map_err(SoldrError::from)
        })
        .unwrap();
        assert!(!home_has_distinct_toolchain(
            &linked_home,
            channel,
            &lower_dir
        ));
    }

    /// A lower holding a stamped host-qualified toolchain, and a home whose
    /// toolchain is a link to it.
    fn lower_backed_home(root: &Path, name: &str) -> (ReadOnlyLowerDir, PathBuf, PathBuf) {
        let lower = root.join("lower");
        let lower_dir = lower.join("toolchains").join(name);
        write_stub_toolchain(&lower_dir);
        std::fs::write(
            lower_dir.join(crate::core::scope::LOWER_TOOLCHAIN_STAMP),
            "",
        )
        .unwrap();
        let home = root.join("home");
        crate::toolchain_funnel::with_home_lock_at(&home, "link test", |guard| {
            link_lower_into_rustup_home(guard, &ReadOnlyLowerDir::new(lower_dir.clone()))
                .map_err(SoldrError::from)
        })
        .unwrap();
        (ReadOnlyLowerDir::new(lower), home, lower_dir)
    }

    fn listing(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        let mut files = Vec::new();
        let mut pending = vec![dir.to_path_buf()];
        while let Some(dir) = pending.pop() {
            for entry in std::fs::read_dir(&dir).unwrap().filter_map(Result::ok) {
                if entry.path().is_dir() {
                    pending.push(entry.path());
                } else {
                    files.push((entry.path(), std::fs::read(entry.path()).unwrap()));
                }
            }
        }
        files.sort();
        files
    }

    /// soldr#4851: a miss on a host-qualified lower toolchain removes only
    /// the home's link; the lower is byte-identical afterwards.
    #[test]
    fn a_lower_miss_detaches_the_link_and_leaves_the_lower_untouched() {
        let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let (channel, host) = ("nightly-2026-08-15", "x86_64-unknown-linux-gnu");
        let name = format!("{channel}-{host}");
        let (lower, home, lower_dir) = lower_backed_home(root.path(), &name);
        let before = listing(lower.as_path());

        let detached = crate::toolchain_funnel::with_home_lock_at(&home, "detach test", |guard| {
            detach_lower_link(guard, channel, host, &lower, false, "target wasm32")
        });
        assert!(detached.unwrap());
        assert!(std::fs::symlink_metadata(home.join("toolchains").join(&name)).is_err());
        assert!(lower_dir.is_dir());
        assert_eq!(listing(lower.as_path()), before);
        // Nothing left to detach.
        let again = crate::toolchain_funnel::with_home_lock_at(&home, "detach test", |guard| {
            detach_lower_link(guard, channel, host, &lower, false, "x")
        })
        .unwrap();
        assert!(!again);
    }

    #[test]
    fn strict_and_bare_named_lowers_keep_the_typed_error_and_the_link() {
        let (channel, host) = ("nightly-2026-08-15", "x86_64-unknown-linux-gnu");
        for (name, strict) in [
            (format!("{channel}-{host}"), true),
            (channel.to_string(), false),
        ] {
            let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
            let (lower, home, _) = lower_backed_home(root.path(), &name);
            let error = crate::toolchain_funnel::with_home_lock_at(&home, "detach test", |guard| {
                detach_lower_link(guard, channel, host, &lower, strict, "target wasm32")
            })
            .unwrap_err();
            assert!(
                matches!(&error, SoldrError::ToolchainLowerReadOnly(e) if e.what == "target wasm32"),
                "{error:?}"
            );
            assert!(std::fs::symlink_metadata(home.join("toolchains").join(&name)).is_ok());
        }
    }

    #[test]
    fn a_home_with_its_own_toolchain_is_not_lower_backed() {
        let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let (channel, host) = ("nightly-2026-08-15", "x86_64-unknown-linux-gnu");
        let name = format!("{channel}-{host}");
        let lower = ReadOnlyLowerDir::new(root.path().join("lower"));
        let lower_dir = lower.as_path().join("toolchains").join(&name);
        write_stub_toolchain(&lower_dir);
        std::fs::write(
            lower_dir.join(crate::core::scope::LOWER_TOOLCHAIN_STAMP),
            "",
        )
        .unwrap();
        let home = root.path().join("home");
        write_stub_toolchain(&home.join("toolchains").join(&name));
        crate::toolchain_funnel::with_home_lock_at(&home, "detach test", |guard| {
            assert!(!detach_lower_link(guard, channel, host, &lower, true, "x")?);
            // No lower entry for the channel at all.
            assert!(!detach_lower_link(
                guard, "1.90.0", host, &lower, true, "x"
            )?);
            Ok(())
        })
        .unwrap();
    }

    /// soldr#4934: a lower without rust-docs skips it (no error, no writable copy);
    /// build components, a present component and strict mode keep the old behaviour.
    #[test]
    fn a_lower_without_a_doc_component_skips_it_but_not_build_components() {
        let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let (channel, host) = ("nightly-2026-08-15", "x86_64-unknown-linux-gnu");
        let (lower, _home, lower_dir) =
            lower_backed_home(root.path(), &format!("{channel}-{host}"));
        let before = listing(lower.as_path());
        for doc in OPTIONAL_DOC_COMPONENTS {
            assert!(
                skip_optional_component_missing_from_lower(&lower_dir, host, channel, doc, false),
                "{doc}"
            );
            assert!(
                !skip_optional_component_missing_from_lower(&lower_dir, host, channel, doc, true),
                "strict keeps the typed error for {doc}"
            );
        }
        for build in [
            "clippy",
            "rustfmt",
            "rust-src",
            "rustc-dev",
            "llvm-tools-preview",
        ] {
            assert!(
                !skip_optional_component_missing_from_lower(
                    &lower_dir, host, channel, build, false
                ),
                "{build} is a build component"
            );
        }
        // Nothing was written: no copy, no link removed.
        assert_eq!(listing(lower.as_path()), before);
    }

    /// soldr#4851: a hit on a lower-backed toolchain returns `Ok(true)` with
    /// zero rustup calls; a miss when non-strict detaches the link, triggers
    /// writable installation, and leaves the lower byte-identical.
    #[test]
    fn resolve_lower_for_add_short_circuits_hits_and_detaches_misses() {
        let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let channel = "nightly-2026-08-15";
        let host = crate::pyo3_detect::host_triple();
        let name = format!("{channel}-{host}");
        let (lower, home, lower_dir) = lower_backed_home(root.path(), &name);
        let before = listing(lower.as_path());

        let mut installs = 0usize;
        crate::toolchain_funnel::with_home_lock_at(&home, "test", |guard| {
            let non_strict = LowerAddContext {
                guard,
                channel,
                host,
                lower_root: &lower,
                lower_dir: &lower_dir,
                strict: false,
            };
            let hit = resolve_lower_for_add(&non_strict, "component rust-src", true, |_| {
                installs += 1;
                Ok(())
            })
            .unwrap();
            assert!(hit);
            assert_eq!(installs, 0);
            assert!(std::fs::symlink_metadata(home.join("toolchains").join(&name)).is_ok());

            // Strict miss fails closed and preserves link.
            let strict_ctx = LowerAddContext {
                strict: true,
                ..non_strict
            };
            let strict_err =
                resolve_lower_for_add(&strict_ctx, "component rust-src", false, |_| {
                    installs += 1;
                    Ok(())
                })
                .unwrap_err();
            assert!(matches!(strict_err, SoldrError::ToolchainLowerReadOnly(_)));
            assert_eq!(installs, 0);
            assert!(std::fs::symlink_metadata(home.join("toolchains").join(&name)).is_ok());

            // Non-strict miss detaches the link and requests writable install.
            let hit = resolve_lower_for_add(&non_strict, "component rust-src", false, |h| {
                installs += 1;
                let dir = h.join("toolchains").join(&name);
                write_stub_toolchain(&dir);
                let std_lib_dir = dir.join("lib/rustlib").join(host).join("lib");
                std::fs::create_dir_all(&std_lib_dir).unwrap();
                std::fs::write(std_lib_dir.join("libcore-test.rlib"), "").unwrap();
                std::fs::write(std_lib_dir.join("libstd-test.rlib"), "").unwrap();
                Ok(())
            })
            .unwrap();
            assert!(!hit);
            assert_eq!(installs, 1);
            assert!(home_has_distinct_toolchain(&home, channel, &lower_dir));
            assert_eq!(listing(lower.as_path()), before);
            Ok(())
        })
        .unwrap();

        // Unlinked lower (no link in `home` to detach, e.g. bare-named or
        // direct lower scope): keep the typed read-only-lower error.
        let unlinked_home = root.path().join("unlinked-home");
        std::fs::create_dir_all(&unlinked_home).unwrap();
        crate::toolchain_funnel::with_home_lock_at(&unlinked_home, "test-unlinked", |guard| {
            let unlinked_ctx = LowerAddContext {
                guard,
                channel,
                host,
                lower_root: &lower,
                lower_dir: &lower_dir,
                strict: false,
            };
            let err = resolve_lower_for_add(&unlinked_ctx, "component clippy", false, |_| {
                installs += 1;
                Ok(())
            })
            .unwrap_err();
            assert!(matches!(err, SoldrError::ToolchainLowerReadOnly(_)));
            assert_eq!(installs, 1);
            Ok(())
        })
        .unwrap();
    }
}
