//! Bridge between `soldr-core`'s `[workspace.metadata.soldr.toolchain]`
//! policy resolver, `soldr-fetch`'s `toolchain-channels.v1.json` loader, and
//! CLI surfaces (`toolchain resolve`, `toolchain sync`, `toolchain ensure`,
//! `dylint_toolchain`, `dylint_driver`) (soldr#5422).

use std::path::Path;

use crate::core::{
    read_rust_toolchain_manifest_from_ancestors, read_toolchain_policy_from_ancestors,
    resolve_toolchain, DylintBundleName, ResolvedToolchain, SoldrError, SoldrPaths,
    ToolchainEnvOverrides, ToolchainResolutionInputs,
};
use crate::fetch::toolchain_channels::{
    load_cached_or_embedded_toolchain_channels, load_toolchain_channels,
    ToolchainChannelsLoadOptions,
};
use crate::fetch::DylintDriverVersion;

/// Dylint channel & bundle identity resolved from a floating toolchain policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FloatingDylintSelection {
    pub nightly: String,
    pub dylint_version: String,
    pub bundle_name: Option<DylintBundleName>,
    pub rustc_release: Option<String>,
    pub rustc_commit_hash: Option<String>,
    pub advisory: Option<String>,
}

/// Resolve the effective Rust and Dylint toolchain for `workspace_root`.
pub(crate) async fn resolve_workspace_toolchain(
    workspace_root: &Path,
    cli_channel: Option<&str>,
    offline: bool,
) -> Result<ResolvedToolchain, SoldrError> {
    let paths = SoldrPaths::new()?;
    let env = ToolchainEnvOverrides::from_process();
    let policy = read_toolchain_policy_from_ancestors(workspace_root)?;
    let floor = read_rust_toolchain_manifest_from_ancestors(workspace_root)?.channel;
    let library_dylint_nightly = detect_library_dylint_nightly(workspace_root);

    let options = ToolchainChannelsLoadOptions {
        expected_sha256: env.soldr_toolchain_channel_sha256.clone(),
        offline,
        ..Default::default()
    };
    let loaded = load_toolchain_channels(&paths, &options).await?;

    let inputs = ToolchainResolutionInputs {
        cli_channel: cli_channel.map(str::to_string),
        rustup_toolchain: env.rustup_toolchain,
        soldr_toolchain_channel: env.soldr_toolchain_channel,
        policy,
        rust_toolchain_floor: floor,
        library_dylint_nightly,
    };
    resolve_toolchain(&inputs, &loaded.manifest, &loaded.sha256, loaded.source)
}

/// Resolve a floating Dylint nightly + bundle when `[workspace.metadata.soldr.toolchain]`
/// (or `[package.metadata.soldr.toolchain]`) is declared on `workspace_root`.
///
/// Returns `Ok(None)` when the workspace declares no `soldr.toolchain` policy,
/// keeping 100% backwards-compatible `rust-toolchain.toml` / version-map
/// behaviour for legacy repositories.
pub(crate) async fn resolve_dylint_floating_override(
    workspace_root: &Path,
    paths: &SoldrPaths,
) -> Result<Option<FloatingDylintSelection>, SoldrError> {
    let Some(policy) = read_toolchain_policy_from_ancestors(workspace_root)? else {
        return Ok(None);
    };
    let env = ToolchainEnvOverrides::from_process();
    let floor = read_rust_toolchain_manifest_from_ancestors(workspace_root)?.channel;
    let options = ToolchainChannelsLoadOptions {
        expected_sha256: env.soldr_toolchain_channel_sha256.clone(),
        ..Default::default()
    };
    let loaded = load_toolchain_channels(paths, &options).await?;
    let inputs = ToolchainResolutionInputs {
        cli_channel: None,
        rustup_toolchain: None,
        soldr_toolchain_channel: env.soldr_toolchain_channel,
        policy: Some(policy),
        rust_toolchain_floor: floor,
        library_dylint_nightly: None,
    };
    let resolved = resolve_toolchain(&inputs, &loaded.manifest, &loaded.sha256, loaded.source)?;
    let bundle_spec = resolved
        .resolved_dylint_bundle
        .as_ref()
        .and_then(|name| loaded.manifest.bundle(name));

    Ok(Some(FloatingDylintSelection {
        nightly: resolved.nightly,
        dylint_version: resolved.dylint_version,
        bundle_name: resolved.resolved_dylint_bundle,
        rustc_release: bundle_spec.map(|b| b.rustc_release.clone()),
        rustc_commit_hash: bundle_spec.and_then(|b| b.rustc_commit_hash.clone()),
        advisory: resolved.dylint_advisory,
    }))
}

pub(crate) fn emit_dylint_upgrade_advisory(
    workspace_root: &Path,
    library_nightly: &str,
    paths: &SoldrPaths,
) {
    if let Some(advisory) = maybe_dylint_upgrade_advisory(workspace_root, library_nightly, paths) {
        eprintln!("soldr: advisory: {advisory}");
    }
}

/// Emit a one-line advisory if local `dylints/*` pin an older bundle than the
/// floating channel offers (only when `[workspace.metadata.soldr.toolchain]` is
/// declared).
pub(crate) fn maybe_dylint_upgrade_advisory(
    workspace_root: &Path,
    library_nightly: &str,
    paths: &SoldrPaths,
) -> Option<String> {
    let policy = read_toolchain_policy_from_ancestors(workspace_root).ok()??;
    let loaded = load_cached_or_embedded_toolchain_channels(paths);
    let inputs = ToolchainResolutionInputs {
        policy: Some(policy),
        library_dylint_nightly: Some(library_nightly.to_string()),
        ..Default::default()
    };
    resolve_toolchain(&inputs, &loaded.manifest, &loaded.sha256, loaded.source)
        .ok()
        .and_then(|resolved| resolved.dylint_advisory)
}

/// Multi-bundle `DylintDriverVersion` lookup for `channel` (soldr#5422).
///
/// Resolves `channel` against the cached or embedded `dylint_bundles` map so
/// coexisting bundles (for example `6.6.0-nightly-2026-11-13` and
/// `6.2.0-nightly-2026-08-15`) each stage into their own version-scoped driver
/// directory (`<soldr_root>/dylint/drivers/v<ver>/`) without clashing. Falls
/// back to [`DylintDriverVersion::pinned`] when no bundle matches.
pub(crate) fn driver_version_for_channel(
    channel: &str,
    paths: &SoldrPaths,
) -> Result<DylintDriverVersion, SoldrError> {
    let loaded = load_cached_or_embedded_toolchain_channels(paths);
    if let Some((_, bundle)) = loaded.manifest.bundle_for_nightly(channel) {
        return DylintDriverVersion::parse(&bundle.cargo_dylint_version);
    }
    DylintDriverVersion::pinned()
}

/// True when `channel` has a pre-deployed driver according to either the
/// compiled-in `known_tools::DYLINT_DRIVER_NIGHTLY` pin or any entry in the
/// cached/embedded `toolchain-channels.v1.json` `dylint_bundles` map.
pub(crate) fn is_known_published_driver_nightly(channel: &str, paths: &SoldrPaths) -> bool {
    let canonical = crate::dylint_libraries::canonical_channel(channel);
    if canonical == crate::fetch::known_tools::DYLINT_DRIVER_NIGHTLY {
        return true;
    }
    let loaded = load_cached_or_embedded_toolchain_channels(paths);
    loaded.manifest.bundle_for_nightly(canonical).is_some()
}

fn detect_library_dylint_nightly(workspace_root: &Path) -> Option<String> {
    match crate::dylint_libraries::toolchain_state(workspace_root).ok()? {
        crate::dylint_libraries::LibraryToolchainState::Pinned { channel, .. } => Some(channel),
        crate::dylint_libraries::LibraryToolchainState::InheritRoot { .. }
        | crate::dylint_libraries::LibraryToolchainState::NoLibraries => None,
    }
}

#[cfg(test)]
#[path = "toolchain_floating_tests.rs"]
mod tests;
