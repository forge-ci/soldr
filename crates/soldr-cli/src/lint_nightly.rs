//! One published compiler for Cargo builds, Clippy and Dylint (#5935).
use std::path::Path;

use crate::core::{
    is_bundle_blessed_for_host, read_rust_toolchain_manifest_from_ancestors,
    read_toolchain_policy_from_ancestors, resolve_toolchain, EnvKey, SoldrError, SoldrPaths,
    TargetTriple, ToolchainChannel, ToolchainEnvOverrides, ToolchainResolutionInputs,
};
use crate::dylint_libraries::{canonical_channel, resolve_state_channel, toolchain_state};
use crate::fetch::toolchain_channels::{
    load_cached_or_embedded_toolchain_channels, LoadedToolchainChannels,
};
use crate::fetch::DylintDriverVersion;

pub(super) fn validate(args: &[String]) -> Result<(), SoldrError> {
    let mut scope = vec!["check".to_owned()];
    scope.extend_from_slice(args);
    let cwd = std::env::current_dir()?;
    let explicit = soldr_core::cargo_args::CargoInvocation::parse(&scope).manifest_path;
    let Some(path) = explicit.map(|path| cwd.join(path)).or_else(|| {
        cwd.ancestors()
            .map(|p| p.join("Cargo.toml"))
            .find(|p| p.is_file())
    }) else {
        return Ok(());
    };
    let root = crate::cargo_front_door::resolve_workspace_root_from_manifest(&path);
    let channels = load_cached_or_embedded_toolchain_channels(&SoldrPaths::new()?);
    let env = ToolchainEnvOverrides::from_process();
    check(root.as_path(), &channels, &env).and_then(|()| {
        // A member can shadow the root pin when invoked from its own directory.
        if let Some(member) = path.parent().filter(|dir| *dir != root.as_path()) {
            check(member, &channels, &env)?;
        }
        Ok(())
    }).map_err(|error| SoldrError::InvalidConfiguration {
        message: format!(
            "{}: builds, Clippy and Dylint must use the same dated nightly provided by soldr-toolchain. \
             Set the root and Dylint rust-toolchain.toml channel to {} and align toolchain overrides. {error}",
            path.display(), crate::fetch::known_tools::DYLINT_DRIVER_NIGHTLY
        ),
    })
}

fn check(
    root: &Path,
    channels: &LoadedToolchainChannels,
    env: &ToolchainEnvOverrides,
) -> Result<(), SoldrError> {
    let host = TargetTriple::host()?;
    let library = resolve_state_channel(root, toolchain_state(root)?)?.map(|(pin, _)| pin);
    let inputs = ToolchainResolutionInputs {
        cli_channel: None,
        rustup_toolchain: None,
        soldr_toolchain_channel: None,
        policy: read_toolchain_policy_from_ancestors(root)?,
        rust_toolchain_floor: read_rust_toolchain_manifest_from_ancestors(root)?.channel,
        library_dylint_nightly: library.clone(),
        requested_targets: Vec::new(),
        host_triple: Some(host),
    };
    // A runner override cannot repair an invalid repository declaration.
    let resolved = resolve_toolchain(
        &inputs,
        &channels.manifest,
        &channels.sha256,
        channels.source,
    )?;
    let build = &resolved.resolved_rust_channel;
    let nightly = canonical_channel(build);
    let version = DylintDriverVersion::pinned()?.to_string();
    if !host_nightly(build, host)
        || !channels.manifest.dylint_bundles.values().any(|bundle| {
            bundle.nightly == nightly
                && bundle.cargo_dylint_version == version
                && bundle.dylint_link_version == version
                && is_bundle_blessed_for_host(bundle, Some(host))
        })
    {
        return Err(SoldrError::InvalidConfiguration {
            message: format!(
                "Build/Clippy channel {build:?} has no active Dylint {version} driver for {host}."
            ),
        });
    }
    let ensure_match = |source: &str, channel: &str| {
        if host_nightly(channel, host) && canonical_channel(channel) == nightly {
            Ok(())
        } else {
            Err(SoldrError::InvalidConfiguration {
                message: format!("Build/Clippy uses {build}, but {source} selects {channel}."),
            })
        }
    };
    ensure_match("Dylint", &resolved.nightly)?;
    if let Some(crate::core::AxisOverride::Pin(pin)) = inputs.policy.as_ref().map(|p| &p.nightly) {
        ensure_match("soldr.toolchain.nightly", &pin.to_string())?;
    }
    if let Some(pin) = library {
        ensure_match("Dylint library", &pin)?;
    }
    if let Some(pin) = env
        .rustup_toolchain
        .as_deref()
        .or(env.soldr_toolchain_channel.as_deref())
    {
        ensure_match("the Rust environment", pin)?;
    }
    for key in [
        EnvKey::SoldrDylintToolchain,
        EnvKey::SoldrDylintConfiguredToolchain,
    ] {
        if let Ok(pin) = key.var() {
            if !pin.trim().is_empty() {
                ensure_match("the Dylint environment", pin.trim())?;
            }
        }
    }
    Ok(())
}

fn host_nightly(channel: &str, target: TargetTriple) -> bool {
    matches!(
        ToolchainChannel::parse(channel),
        Ok(ToolchainChannel::DatedNightly { host, .. })
            if host.as_deref().is_none_or(|triple| triple == target.as_str())
    )
}

#[cfg(test)]
#[path = "lint_nightly_tests.rs"]
mod tests;
