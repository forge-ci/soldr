//! soldr#4308: `rustup component add` / `target add`, made aware of the
//! read-only `SOLDR_TOOLCHAIN_LOWER`. A provided toolchain is never mutated.

use crate::core::CommandEnvExt as _;
use std::path::{Path, PathBuf};

use crate::apply_implicit_toolchain_homes;
use crate::core::{suppress_windows_console_window, SoldrError};
use crate::rustup_binary;
use crate::toolchain::run_toolchain_command;

/// soldr#4308: the stamped `channel` toolchain in `SOLDR_TOOLCHAIN_LOWER`.
pub(crate) fn lower_toolchain_dir(channel: &str) -> Option<PathBuf> {
    let lower = crate::core::toolchain_lower()?;
    crate::core::scope::lower_toolchain_dir_in(&lower, channel, crate::pyo3_detect::host_triple())
}

/// Dylint launches Rustup against the effective home, so make its stamped
/// nightly visible there before checking readiness or resolving its compiler.
pub(crate) fn install_dylint_toolchain(channel: &str) -> Result<i32, SoldrError> {
    if let Some(lower) = lower_toolchain_dir(channel) {
        let home = crate::dylint_rustup_home::dylint_rustup_home()?;
        link_lower_into_rustup_home(&home, &lower)?;
    }
    crate::toolchain::rustup_toolchain_install_with_profile(channel, Some("minimal"))
}

fn link_lower_into_rustup_home(home: &Path, lower: &Path) -> std::io::Result<()> {
    let name = lower.file_name().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "lower toolchain has no name",
        )
    })?;
    let toolchains = home.join("toolchains");
    let destination = toolchains.join(name);
    if destination.is_dir() {
        return Ok(());
    }
    std::fs::create_dir_all(&toolchains)?;
    let source = std::fs::canonicalize(lower)?;
    match crate::platform::fs::links::create(&source.to_string_lossy(), &destination, true) {
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists && destination.is_dir() => {
            Ok(())
        }
        result => result,
    }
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
    home: &Path,
    channel: &str,
    host: &str,
    lower_root: &Path,
    strict: bool,
    what: &str,
) -> Result<bool, SoldrError> {
    let Some(lower_dir) = crate::core::scope::lower_toolchain_dir_in(lower_root, channel, host)
    else {
        return Ok(false);
    };
    let read_only = || {
        SoldrError::ToolchainLowerReadOnly(crate::core::ReadOnlyLowerError {
            what: what.to_string(),
            channel: channel.to_string(),
            lower: lower_root.display().to_string(),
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

/// soldr#4851: when `home`'s `channel` toolchain is the read-only lower and
/// it lacks `what`, replace the link with a writable install so the caller's
/// `rustup target add` / `component add` can succeed. A no-op without a
/// lower, or when `home` already has its own toolchain. The caller holds
/// the home lock.
pub(crate) fn provision_writable_on_lower_miss(
    home: &Path,
    cargo_home: &Path,
    channel: &str,
    what: &str,
) -> Result<(), SoldrError> {
    let Some(lower_root) = crate::core::toolchain_lower() else {
        return Ok(());
    };
    let host = crate::pyo3_detect::host_triple();
    let strict = lower_is_strict();
    if !detach_lower_link(home, channel, host, &lower_root, strict, what)? {
        return Ok(());
    }
    install_writable_after_detach(home, cargo_home, channel, &lower_root, what)
}

fn install_writable_after_detach(
    home: &Path,
    cargo_home: &Path,
    channel: &str,
    lower_root: &Path,
    what: &str,
) -> Result<(), SoldrError> {
    eprintln!(
        "soldr: the read-only toolchain lower {} has {channel} but not {what}; installing a \
         writable {channel} in {} (the lower is left untouched). Add {what} to the lower image \
         to avoid this download, or set SOLDR_TOOLCHAIN_LOWER_STRICT=1 to fail instead.",
        lower_root.display(),
        home.display(),
    );
    let context = format!("rustup toolchain install {channel}");
    crate::core::forbid_toolchain_install_tripwire(&context)?;
    let mut command = std::process::Command::new(rustup_binary());
    command.args([
        "toolchain",
        "install",
        channel,
        "--profile",
        "minimal",
        "--no-self-update",
    ]);
    command.env_key(crate::core::EnvKey::CargoHome, cargo_home);
    command.env_key(crate::core::EnvKey::RustupHome, home);
    crate::rustup_origin::route(&mut command);
    suppress_windows_console_window(&mut command);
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

pub(crate) fn rustup_component_add(channel: &str, component: &str) -> Result<i32, SoldrError> {
    let home = effective_rustup_home_for_lower();
    rustup_component_add_at(home.as_deref(), channel, component)
}

/// Like [`rustup_component_add`], pinned to the exact Dylint `home` whose
/// toolchain directory [`crate::dylint_toolchain_readiness`] probes (soldr#4687).
pub(crate) fn rustup_component_add_for_dylint(
    home: &Path,
    channel: &str,
    component: &str,
) -> Result<i32, SoldrError> {
    rustup_component_add_at(Some(home), channel, component)
}

/// Remove a component from the writable Dylint toolchain in `home` before
/// re-adding it to repair a poisoned `lib/rustlib/components` claim (soldr#4687).
pub(crate) fn rustup_component_remove_for_dylint(
    home: &Path,
    channel: &str,
    component: &str,
) -> Result<i32, SoldrError> {
    crate::core::forbid_toolchain_install_tripwire(&format!(
        "rustup component remove {component} --toolchain {channel}"
    ))?;
    let mut command = build_rustup_component_command(Some(home), "remove", channel, component);
    let status = crate::toolchain_funnel::run_mutation(
        &mut command,
        &format!("rustup component remove {component} --toolchain {channel}"),
    )?;
    Ok(status.code().unwrap_or(1))
}

fn build_rustup_component_command(
    home: Option<&Path>,
    verb: &str,
    channel: &str,
    component: &str,
) -> std::process::Command {
    let mut command = std::process::Command::new(rustup_binary());
    command.args(["component", verb, "--toolchain", channel, component]);
    apply_implicit_toolchain_homes(&mut command);
    if verb == "add" {
        crate::rustup_origin::route(&mut command);
    }
    if let Some(home) = home {
        command.env_key(crate::core::EnvKey::RustupHome, home);
    }
    suppress_windows_console_window(&mut command);
    command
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
    home: Option<&'a Path>,
    channel: &'a str,
    host: &'a str,
    lower_root: &'a Path,
    lower_dir: &'a Path,
    strict: bool,
}

/// soldr#4851: decide whether a component/target add against a lower-backed
/// toolchain is a hit (`Ok(true)` — zero rustup calls), must fail closed under
/// `strict` or missing home, or should detach the lower link and install a
/// writable toolchain under the home lock before running the rustup mutation.
fn resolve_lower_for_add(
    ctx: &LowerAddContext<'_>,
    what: &str,
    present_in_lower: bool,
    install_writable: impl FnOnce(&Path) -> Result<(), SoldrError>,
) -> Result<bool, SoldrError> {
    if present_in_lower {
        return Ok(true);
    }
    let Some(home) = ctx.home else {
        return Err(read_only_lower_error(ctx.channel, what, ctx.lower_root));
    };
    if ctx.strict {
        return Err(read_only_lower_error(ctx.channel, what, ctx.lower_root));
    }
    // Re-check under the caller's held lock: a sibling may have already detached
    // the lower link and installed a writable copy.
    if home_has_distinct_toolchain(home, ctx.channel, ctx.lower_dir) {
        return Ok(false);
    }
    if detach_lower_link(
        home,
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
    Err(read_only_lower_error(ctx.channel, what, ctx.lower_root))
}

fn rustup_component_add_at(
    home: Option<&Path>,
    channel: &str,
    component: &str,
) -> Result<i32, SoldrError> {
    let host = crate::pyo3_detect::host_triple();
    let use_lower = lower_toolchain_dir(channel).filter(|lower_dir| {
        !home.is_some_and(|h| home_has_distinct_toolchain(h, channel, lower_dir))
    });
    if let Some(lower_dir) = &use_lower {
        let strict = lower_is_strict();
        if skip_optional_component_missing_from_lower(lower_dir, host, channel, component, strict) {
            return Ok(0);
        }
        if crate::core::scope::lower_toolchain_has_component(lower_dir, host, component) {
            return Ok(0);
        }
        let lower_root = crate::core::toolchain_lower().unwrap_or_default();
        let what = format!("component {component}");
        let Some(home_path) = home else {
            return Err(read_only_lower_error(channel, &what, &lower_root));
        };
        if strict {
            return Err(read_only_lower_error(channel, &what, &lower_root));
        }
        let cargo_home = effective_cargo_home_for_lower()?;
        let desc = format!("rustup component add {component} --toolchain {channel}");
        let ctx = LowerAddContext {
            home: Some(home_path),
            channel,
            host,
            lower_root: &lower_root,
            lower_dir,
            strict,
        };
        return crate::toolchain_funnel::with_home_lock_at(home_path, &desc, |_guard| {
            let hit = resolve_lower_for_add(&ctx, &what, false, |h| {
                install_writable_after_detach(h, &cargo_home, channel, &lower_root, &what)
            })?;
            if hit {
                return Ok(0);
            }
            crate::core::forbid_toolchain_install_tripwire(&desc)?;
            let mut command = build_rustup_component_command(home, "add", channel, component);
            let status = crate::toolchain_funnel::run_mutation(&mut command, &desc)?;
            Ok(status.code().unwrap_or(1))
        });
    }
    crate::core::forbid_toolchain_install_tripwire(&format!(
        "rustup component add {component} --toolchain {channel}"
    ))?;
    let mut command = build_rustup_component_command(home, "add", channel, component);
    let status = crate::toolchain_funnel::run_mutation(
        &mut command,
        &format!("rustup component add {component} --toolchain {channel}"),
    )?;
    Ok(status.code().unwrap_or(1))
}

pub(crate) fn rustup_target_add(channel: &str, target: &str) -> Result<i32, SoldrError> {
    rustup_targets_add(channel, &[target.to_string()])
}

/// Batch one or more `rustup target add --toolchain <channel> <t1> <t2> ...`
/// requests into a single rustup invocation so rustup downloads and unpacks
/// all missing targets concurrently (soldr#4519).
pub(crate) fn rustup_targets_add(channel: &str, targets: &[String]) -> Result<i32, SoldrError> {
    let home = effective_rustup_home_for_lower();
    rustup_targets_add_at(
        home.as_deref(),
        channel,
        targets,
        crate::core::scope::lower_toolchain_has_target,
    )
}

/// Like [`rustup_targets_add`], pinned to the exact Dylint `home` whose
/// toolchain directory [`crate::dylint_target`] probes (soldr#4612).
///
/// Only short-circuits against `SOLDR_TOOLCHAIN_LOWER` when `home`'s ready
/// toolchain actually resolves to that lower (so a separate writable toolchain
/// in `home` still receives the target install), and checks for a real
/// `libcore-*.rlib` rather than an empty target directory.
pub(crate) fn rustup_targets_add_for_dylint(
    home: &Path,
    channel: &str,
    targets: &[String],
) -> Result<i32, SoldrError> {
    rustup_targets_add_at(
        Some(home),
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
    home: Option<&Path>,
    channel: &str,
    targets: &[String],
) -> std::process::Command {
    let mut command = std::process::Command::new(rustup_binary());
    command.args(["target", "add", "--toolchain", channel]);
    command.args(targets);
    apply_implicit_toolchain_homes(&mut command);
    crate::rustup_origin::route(&mut command);
    if let Some(home) = home {
        command.env_key(crate::core::EnvKey::RustupHome, home);
    }
    suppress_windows_console_window(&mut command);
    command
}

fn rustup_targets_add_at(
    home: Option<&Path>,
    channel: &str,
    targets: &[String],
    lower_has_target: impl Fn(&Path, &str) -> bool,
) -> Result<i32, SoldrError> {
    if targets.is_empty() {
        return Ok(0);
    }
    let host = crate::pyo3_detect::host_triple();
    let use_lower = lower_toolchain_dir(channel).filter(|lower_dir| {
        !home.is_some_and(|h| home_has_distinct_toolchain(h, channel, lower_dir))
    });
    if let Some(lower_dir) = &use_lower {
        let missing: Vec<&str> = targets
            .iter()
            .map(String::as_str)
            .filter(|target| !lower_has_target(lower_dir, target))
            .collect();
        if missing.is_empty() {
            return Ok(0);
        }
        let lower_root = crate::core::toolchain_lower().unwrap_or_default();
        let strict = lower_is_strict();
        let what = format!("target {}", missing.join(" "));
        let Some(home_path) = home else {
            return Err(read_only_lower_error(channel, &what, &lower_root));
        };
        if strict {
            return Err(read_only_lower_error(channel, &what, &lower_root));
        }
        let cargo_home = effective_cargo_home_for_lower()?;
        let joined = targets.join(" ");
        let desc = format!("rustup target add {joined} --toolchain {channel}");
        let ctx = LowerAddContext {
            home: Some(home_path),
            channel,
            host,
            lower_root: &lower_root,
            lower_dir,
            strict,
        };
        return crate::toolchain_funnel::with_home_lock_at(home_path, &desc, |_guard| {
            let hit = resolve_lower_for_add(&ctx, &what, false, |h| {
                install_writable_after_detach(h, &cargo_home, channel, &lower_root, &what)
            })?;
            if hit {
                return Ok(0);
            }
            crate::core::forbid_toolchain_install_tripwire(&desc)?;
            let mut command = build_rustup_targets_add_command(home, channel, targets);
            let status = crate::toolchain_funnel::run_mutation(&mut command, &desc)?;
            Ok(status.code().unwrap_or(1))
        });
    }
    let joined = targets.join(" ");
    crate::core::forbid_toolchain_install_tripwire(&format!(
        "rustup target add {joined} --toolchain {channel}"
    ))?;
    let mut command = build_rustup_targets_add_command(home, channel, targets);
    let status = crate::toolchain_funnel::run_mutation(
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
            build_rustup_component_command(Some(home), "add", "nightly-2026-08-15", "rustc-dev");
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
            Some(home),
            "nightly-2026-08-15",
            &["x86_64-apple-darwin".to_string()],
        );
        let rustup_home = cmd
            .get_envs()
            .find(|(k, _)| k.eq_ignore_ascii_case(crate::core::RUSTUP_HOME_ENV_VAR))
            .and_then(|(_, v)| v);
        assert_eq!(rustup_home, Some(home.as_os_str()));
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
        link_lower_into_rustup_home(&linked_home, &lower_dir).unwrap();
        assert!(!home_has_distinct_toolchain(
            &linked_home,
            channel,
            &lower_dir
        ));
    }

    /// A lower holding a stamped host-qualified toolchain, and a home whose
    /// toolchain is a link to it.
    fn lower_backed_home(root: &Path, name: &str) -> (PathBuf, PathBuf, PathBuf) {
        let lower = root.join("lower");
        let lower_dir = lower.join("toolchains").join(name);
        write_stub_toolchain(&lower_dir);
        std::fs::write(
            lower_dir.join(crate::core::scope::LOWER_TOOLCHAIN_STAMP),
            "",
        )
        .unwrap();
        let home = root.join("home");
        link_lower_into_rustup_home(&home, &lower_dir).unwrap();
        (lower, home, lower_dir)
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
        let before = listing(&lower);

        let detached = detach_lower_link(&home, channel, host, &lower, false, "target wasm32");
        assert!(detached.unwrap());
        assert!(std::fs::symlink_metadata(home.join("toolchains").join(&name)).is_err());
        assert!(lower_dir.is_dir());
        assert_eq!(listing(&lower), before);
        // Nothing left to detach.
        assert!(!detach_lower_link(&home, channel, host, &lower, false, "x").unwrap());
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
            let error = detach_lower_link(&home, channel, host, &lower, strict, "target wasm32")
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
        let lower = root.path().join("lower");
        let lower_dir = lower.join("toolchains").join(&name);
        write_stub_toolchain(&lower_dir);
        std::fs::write(
            lower_dir.join(crate::core::scope::LOWER_TOOLCHAIN_STAMP),
            "",
        )
        .unwrap();
        let home = root.path().join("home");
        write_stub_toolchain(&home.join("toolchains").join(&name));
        assert!(!detach_lower_link(&home, channel, host, &lower, true, "x").unwrap());
        // No lower entry for the channel at all.
        assert!(!detach_lower_link(&home, "1.90.0", host, &lower, true, "x").unwrap());
    }

    /// soldr#4934: a lower without rust-docs skips it (no error, no writable copy);
    /// build components, a present component and strict mode keep the old behaviour.
    #[test]
    fn a_lower_without_a_doc_component_skips_it_but_not_build_components() {
        let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let (channel, host) = ("nightly-2026-08-15", "x86_64-unknown-linux-gnu");
        let (lower, _home, lower_dir) =
            lower_backed_home(root.path(), &format!("{channel}-{host}"));
        let before = listing(&lower);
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
        assert_eq!(listing(&lower), before);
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
        let before = listing(&lower);

        let mut installs = 0usize;
        let non_strict = LowerAddContext {
            home: Some(&home),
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
        let strict_err = resolve_lower_for_add(&strict_ctx, "component rust-src", false, |_| {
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
        assert_eq!(listing(&lower), before);

        // Unlinked lower (no link in `home` to detach, e.g. bare-named or
        // direct lower scope): keep the typed read-only-lower error.
        let unlinked_home = root.path().join("unlinked-home");
        std::fs::create_dir_all(&unlinked_home).unwrap();
        let unlinked_ctx = LowerAddContext {
            home: Some(&unlinked_home),
            ..non_strict
        };
        let err = resolve_lower_for_add(&unlinked_ctx, "component clippy", false, |_| {
            installs += 1;
            Ok(())
        })
        .unwrap_err();
        assert!(matches!(err, SoldrError::ToolchainLowerReadOnly(_)));
        assert_eq!(installs, 1);
    }
}
