//! The slow path of [`super::ensure_cargo_toolchain`]: everything that can
//! mutate the rustup home, run under the per-home lock (soldr#4835).

use super::CargoPrepareMemoKey;
use crate::core::rustup_home_lock::RustupHomeGuard;
use crate::core::{RustToolchainManifest, SoldrError, SoldrPaths};
use std::path::Path;

/// Install the channel, its components and targets, and repair missing std
/// files, holding the rustup home lock. The memo is checked again under the
/// lock: a sibling process that just finished makes this a no-op.
pub(super) fn provision_locked(
    paths: &SoldrPaths,
    channel: &str,
    manifest: &RustToolchainManifest,
    memo_key: Option<CargoPrepareMemoKey>,
    store: &Path,
) -> Result<(), SoldrError> {
    crate::toolchain_funnel::with_home_lock(&format!("prepare toolchain {channel}"), |guard| {
        if memo_key
            .as_ref()
            .and_then(|key| super::memoized_toolchain_dir(paths, key))
            .is_some()
        {
            return Ok(());
        }
        provision(guard, paths, channel, manifest, memo_key, store)
    })
}

fn provision(
    guard: &crate::core::rustup_home_lock::RustupHomeGuard,
    paths: &SoldrPaths,
    channel: &str,
    manifest: &RustToolchainManifest,
    memo_key: Option<CargoPrepareMemoKey>,
    store: &Path,
) -> Result<(), SoldrError> {
    let rustup = super::rustup_binary();
    let overlay = crate::binaries::implicit_toolchain_home_env();
    let timeout = crate::core::command_output_timeout();
    let list_client = crate::core::tools::rustup::Rustup::with_options(
        crate::core::tools::rustup::RustupOptions {
            executable: crate::core::tools::rustup::RustupExecutable::Path(&rustup),
            env_overlay: Some(&overlay),
            deadline: crate::core::tools::rustup::RustupDeadline::Custom(timeout),
            ..crate::core::tools::rustup::RustupOptions::default()
        },
    );
    let installed_name = crate::cli_runtime::drive_sync_tool(
        list_client.toolchain_list(),
        timeout.saturating_add(std::time::Duration::from_secs(5)),
    )
    .ok()
    .and_then(Result::ok)
    .and_then(|list| {
        list.into_iter()
            .find(|tc| tc.matches_channel(channel))
            .map(|tc| tc.name)
    });
    let installed_name = crate::toolchain_readiness::discard_partial_listed(guard, installed_name)?;
    if installed_name.is_none() {
        crate::toolchain_preseed::preseed_declared(guard, channel, manifest);
        crate::system_toolchain_pin::with_mismatch_note(channel, || {
            match super::rustup_toolchain_install_with_profile(
                guard,
                channel,
                manifest.profile.as_deref(),
            )? {
                0 => Ok(()),
                code => Err(SoldrError::Other(format!(
                    "toolchain install {channel} exited with code {code}"
                ))),
            }
        })?;
    }
    if let Some(components) = manifest.components.as_deref() {
        for component in components {
            let code = super::rustup_component_add(guard, channel, component)?;
            if code != 0 {
                return Err(SoldrError::Other(format!(
                    "component add {component} exited with code {code}"
                )));
            }
        }
    }
    if let Some(targets) = manifest.targets.as_deref() {
        if !targets.is_empty() {
            let code = crate::toolchain_lower::rustup_targets_add(guard, channel, targets)?;
            if code != 0 {
                return Err(SoldrError::Other(format!(
                    "target add {} exited with code {code}",
                    targets.join(" ")
                )));
            }
        }
    }
    if let Some(key) = memo_key {
        let toolchain_dirs = super::discover_toolchain_dirs(&key, None);
        if toolchain_dirs.len() == 1 {
            // soldr#3376 / soldr#4841: rustup's component list is a claim;
            // check the files and escalate to a full managed reinstall if
            // per-target rust-std repair cannot restore them.
            let repaired = std::cell::Cell::new(false);
            let toolchain_dir = toolchain_dirs[0].clone();
            crate::toolchain_std_libs::repair_missing_std_libs_or_reinstall(
                channel,
                &toolchain_dir,
                super::toolchain_host(&toolchain_dir).as_deref(),
                &key.targets,
                crate::core::toolchain_homes::ToolchainEnv::from_process()
                    .rustup_home
                    .is_some_and(|home| !home.is_empty()),
                &mut |triple| {
                    repaired.set(true);
                    crate::toolchain_std_libs::reinstall_rust_std(guard, channel, triple)
                },
                &mut || {
                    repaired.set(true);
                    reinstall_managed_toolchain(guard, channel, &toolchain_dir, manifest)
                },
            )?;
            let link =
                super::should_link_toolchain(installed_name.is_none(), manifest, repaired.get());
            crate::toolchain_store::link_fresh(store, link, &toolchain_dir);
            super::write_cargo_prepare_memo(paths, key, &toolchain_dir);
        }
    }
    Ok(())
}

/// Uninstall and cleanly reinstall a managed toolchain under the caller's
/// already-held rustup home lock (soldr#4841 / soldr#4892).
fn reinstall_managed_toolchain(
    guard: &RustupHomeGuard,
    channel: &str,
    toolchain_dir: &Path,
    manifest: &RustToolchainManifest,
) -> Result<(), SoldrError> {
    let toolchain_name = toolchain_dir
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(channel);
    let rustup = super::rustup_binary();
    let selector =
        crate::core::tools::rustup::ToolchainSelector::parse(toolchain_name).map_err(|e| {
            SoldrError::InvalidConfiguration {
                message: format!("invalid toolchain `{toolchain_name}`: {e}"),
            }
        })?;
    let overlay = crate::binaries::implicit_toolchain_home_env();
    let uninstall_client = crate::core::tools::rustup::Rustup::with_options(
        crate::core::tools::rustup::RustupOptions {
            executable: crate::core::tools::rustup::RustupExecutable::Path(&rustup),
            env_overlay: Some(&overlay),
            deadline: crate::core::tools::rustup::RustupDeadline::LongChild,
            ..crate::core::tools::rustup::RustupOptions::default()
        },
    );
    let desc = format!("rustup toolchain uninstall {toolchain_name}");
    let _ =
        crate::toolchain_funnel::run_mutation_locked_watched(guard, &desc, |guard, watchdog| {
            let bound = watchdog
                .watchdog
                .safety_timeout
                .saturating_add(std::time::Duration::from_secs(30));
            crate::cli_runtime::drive_sync_local(
                uninstall_client.mutate_watched(
                    guard,
                    None,
                    crate::core::tools::rustup::MutationRequest::ToolchainUninstall {
                        toolchain: selector,
                    },
                    watchdog,
                ),
                bound,
            )
            .map_err(|err| crate::cli_runtime::wait_err(&desc, err))?
            .map_err(|err| crate::cli_runtime::rustup_err(&desc, err))
        })?;
    crate::toolchain_preseed::preseed_declared(guard, channel, manifest);
    let code =
        super::rustup_toolchain_install_with_profile(guard, channel, manifest.profile.as_deref())?;
    if code != 0 {
        return Err(SoldrError::Other(format!(
            "toolchain reinstall {channel} exited with code {code}"
        )));
    }
    if let Some(components) = manifest.components.as_deref() {
        for component in components {
            let code = super::rustup_component_add(guard, channel, component)?;
            if code != 0 {
                return Err(SoldrError::Other(format!(
                    "component add {component} exited with code {code}"
                )));
            }
        }
    }
    if let Some(targets) = manifest.targets.as_deref() {
        if !targets.is_empty() {
            let code = crate::toolchain_lower::rustup_targets_add(guard, channel, targets)?;
            if code != 0 {
                return Err(SoldrError::Other(format!(
                    "target add {} exited with code {code}",
                    targets.join(" ")
                )));
            }
        }
    }
    Ok(())
}
