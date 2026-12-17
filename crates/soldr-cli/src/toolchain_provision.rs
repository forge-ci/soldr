//! The slow path of [`super::ensure_cargo_toolchain`]: everything that can
//! mutate the rustup home, run under the per-home lock (soldr#4835).

use super::CargoPrepareMemoKey;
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
    let mut list = std::process::Command::new(super::rustup_binary());
    list.args(["toolchain", "list"]);
    super::apply_implicit_toolchain_homes(&mut list);
    let installed_name = crate::core::command_output_with_timeout(&mut list, "toolchain list")
        .ok()
        .and_then(|output| super::installed_toolchain_name(&output.stdout, channel));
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
            // soldr#3376: rustup's component list is a claim; check the files.
            let mut repaired = false;
            crate::toolchain_std_libs::repair_missing_std_libs(
                channel,
                &toolchain_dirs[0],
                super::toolchain_host(&toolchain_dirs[0]).as_deref(),
                &key.targets,
                crate::core::toolchain_homes::ToolchainEnv::from_process()
                    .rustup_home
                    .is_some_and(|home| !home.is_empty()),
                &mut |triple| {
                    repaired = true;
                    crate::toolchain_std_libs::reinstall_rust_std(guard, channel, triple)
                },
            )?;
            let link = super::should_link_toolchain(installed_name.is_none(), manifest, repaired);
            crate::toolchain_store::link_fresh(store, link, &toolchain_dirs[0]);
            super::write_cargo_prepare_memo(paths, key, &toolchain_dirs[0]);
        }
    }
    Ok(())
}
