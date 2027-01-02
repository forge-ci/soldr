//! Bridge between `soldr-core`'s `[workspace.metadata.soldr.toolchain]`
//! policy resolver, `soldr-fetch`'s `toolchain-channels.v1.json` loader, and
//! CLI surfaces (`toolchain resolve`, `toolchain sync`, `toolchain ensure`,
//! `dylint_toolchain`, `dylint_driver`) (soldr#5422).

use std::path::Path;

use crate::core::{
    blessed_dylint_alternatives, check_blessed_dylint_selection, format_unblessed_warning,
    read_rust_toolchain_manifest_from_ancestors, read_toolchain_policy_from_ancestors,
    resolve_toolchain, toolchain_channels::canonical_dated_nightly, DylintBundleName,
    ResolvedToolchain, SoldrError, SoldrPaths, TargetSpec, TargetTriple, ToolchainConformanceMode,
    ToolchainEnvOverrides, ToolchainResolutionInputs, UnblessedComponent,
    UnblessedToolchainDiagnostic,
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

/// Emit the bold-yellow (TTY/GHA) or plain-text (non-TTY) warning banner for
/// an explicit `conformance = "allow-unblessed"` opt-out (soldr#5469).
pub(crate) fn emit_unblessed_warning(diagnostic: &UnblessedToolchainDiagnostic) {
    let use_ansi = crate::color_choice::stderr_enabled();
    eprintln!("{}", format_unblessed_warning(diagnostic, use_ansi));
}

/// Read the workspace's [`ToolchainConformanceMode`] from `Cargo.toml` or
/// `soldr.toml` (defaults to [`ToolchainConformanceMode::StrictBlessed`]).
pub(crate) fn workspace_conformance_mode(
    workspace_root: &Path,
) -> Result<ToolchainConformanceMode, SoldrError> {
    Ok(read_toolchain_policy_from_ancestors(workspace_root)?
        .map_or(ToolchainConformanceMode::StrictBlessed, |p| p.conformance))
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
    let tc_manifest = read_rust_toolchain_manifest_from_ancestors(workspace_root)?;
    let floor = tc_manifest.channel;
    let requested_targets = tc_manifest
        .targets
        .unwrap_or_default()
        .into_iter()
        .filter(|raw| !raw.trim().is_empty())
        .map(|raw| {
            TargetSpec::parse(&raw).map_err(|err| SoldrError::InvalidConfiguration {
                message: format!("invalid rust-toolchain.toml target {raw:?}: {err}"),
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let library_dylint_nightly = detect_library_dylint_nightly(workspace_root);
    let host_triple = TargetTriple::host().ok();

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
        requested_targets,
        host_triple,
    };
    let resolved = resolve_toolchain(&inputs, &loaded.manifest, &loaded.sha256, loaded.source)?;
    if let Some(ref warning) = resolved.unblessed_warning {
        emit_unblessed_warning(warning);
    }
    Ok(resolved)
}

/// Synchronously resolve the effective Rust channel override from
/// `SOLDR_TOOLCHAIN_CHANNEL` or `[workspace.metadata.soldr.toolchain]`
/// (`[package.metadata.soldr.toolchain]` / `soldr.toml` `[toolchain]`) when
/// `RUSTUP_TOOLCHAIN` is unset (soldr#5657).
///
/// Returns `Ok(None)` when `RUSTUP_TOOLCHAIN` is already set (tier 2 wins) or
/// when neither `SOLDR_TOOLCHAIN_CHANNEL` nor a workspace toolchain policy is
/// declared (preserving 100% backwards-compatible `rust-toolchain.toml`
/// resolution for repos without a policy table).
pub(crate) fn resolve_effective_workspace_channel(
    start_dir: &Path,
) -> Result<Option<String>, SoldrError> {
    let paths = SoldrPaths::new()?;
    let env = ToolchainEnvOverrides::from_process();
    resolve_effective_workspace_channel_in(start_dir, &paths, &env)
}

/// The channel the workspace at `root` compiles with, when one is named:
/// `RUSTUP_TOOLCHAIN`, then soldr's toolchain policy, then `rust-toolchain.toml`.
pub(crate) fn workspace_channel(root: &Path) -> Option<String> {
    let from_env = ToolchainEnvOverrides::from_process()
        .rustup_toolchain
        .filter(|channel| !channel.trim().is_empty());
    if from_env.is_some() {
        return from_env;
    }
    match resolve_effective_workspace_channel(root).ok()? {
        Some(channel) => Some(channel),
        None => {
            read_rust_toolchain_manifest_from_ancestors(root)
                .ok()?
                .channel
        }
    }
}

pub(crate) fn resolve_effective_workspace_channel_in(
    start_dir: &Path,
    paths: &SoldrPaths,
    env: &ToolchainEnvOverrides,
) -> Result<Option<String>, SoldrError> {
    if env
        .rustup_toolchain
        .as_deref()
        .is_some_and(|v| !v.trim().is_empty())
    {
        return Ok(None);
    }
    let policy = read_toolchain_policy_from_ancestors(start_dir)?;
    if policy.is_none()
        && env
            .soldr_toolchain_channel
            .as_deref()
            .is_none_or(|v| v.trim().is_empty())
    {
        return Ok(None);
    }
    let tc_manifest = read_rust_toolchain_manifest_from_ancestors(start_dir)?;
    let loaded = load_cached_or_embedded_toolchain_channels(paths);
    let host_triple = TargetTriple::host().ok();
    let inputs = ToolchainResolutionInputs {
        cli_channel: None,
        rustup_toolchain: None,
        soldr_toolchain_channel: env.soldr_toolchain_channel.clone(),
        policy,
        rust_toolchain_floor: tc_manifest.channel,
        library_dylint_nightly: detect_library_dylint_nightly(start_dir),
        requested_targets: Vec::new(),
        host_triple,
    };
    let resolved = resolve_toolchain(&inputs, &loaded.manifest, &loaded.sha256, loaded.source)?;
    if let Some(ref warning) = resolved.unblessed_warning {
        emit_unblessed_warning(warning);
    }
    Ok(Some(resolved.resolved_rust_channel))
}

/// Resolve a floating Dylint nightly + bundle when `[workspace.metadata.soldr.toolchain]`
/// (or `[package.metadata.soldr.toolchain]` / `soldr.toml` `[toolchain]`) is declared on
/// `workspace_root`.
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
    let host_triple = TargetTriple::host().ok();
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
        requested_targets: Vec::new(),
        host_triple,
    };
    let resolved = resolve_toolchain(&inputs, &loaded.manifest, &loaded.sha256, loaded.source)?;
    if let Some(ref warning) = resolved.unblessed_warning {
        emit_unblessed_warning(warning);
    }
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

/// Enforce `POL-TOOLCHAIN-STRICT-Q1-2027` (expires `2027-03-31`, soldr#5469)
/// for a resolved Dylint nightly channel (and optional explicit version).
///
/// Under [`ToolchainConformanceMode::StrictBlessed`] (default), returns
/// [`SoldrError::UnblessedToolchain`] immediately when no active pre-compiled
/// bundle matches for the host triple. Under [`ToolchainConformanceMode::AllowUnblessed`],
/// emits the loud yellow warning banner and returns `Ok(true)` (warning emitted).
pub(crate) fn enforce_blessed_dylint_channel(
    workspace_root: &Path,
    channel: &str,
    paths: &SoldrPaths,
) -> Result<bool, SoldrError> {
    enforce_blessed_dylint_channel_and_version(workspace_root, channel, None, paths)
}

pub(crate) fn enforce_blessed_dylint_channel_and_version(
    workspace_root: &Path,
    channel: &str,
    expected_version: Option<&str>,
    paths: &SoldrPaths,
) -> Result<bool, SoldrError> {
    let conformance = workspace_conformance_mode(workspace_root)?;
    let loaded = load_cached_or_embedded_toolchain_channels(paths);
    let host_triple = TargetTriple::host().ok();
    let bundle_name = loaded
        .manifest
        .bundle_for_nightly(channel)
        .map(|(name, _)| name.clone());
    let requested_label = match (expected_version, bundle_name.as_ref()) {
        (Some(ver), _) => format!("dylint {ver} ({})", canonical_dated_nightly(channel)),
        (None, Some(name)) => name.to_string(),
        (None, None) => canonical_dated_nightly(channel).to_string(),
    };
    if let Some(warning) = check_blessed_dylint_selection(
        &requested_label,
        bundle_name.as_ref(),
        expected_version,
        host_triple,
        conformance,
        &loaded.manifest,
    )? {
        emit_unblessed_warning(&warning);
        return Ok(true);
    }
    Ok(false)
}

/// Build an [`UnblessedToolchainDiagnostic`] for a missing pre-compiled Dylint
/// driver asset on the current host (when catalogue lookup missed and a cold
/// source compile would otherwise be attempted, soldr#5469).
pub(crate) fn missing_prebuilt_dylint_diagnostic(
    channel: &str,
    version: &str,
    paths: &SoldrPaths,
) -> UnblessedToolchainDiagnostic {
    let loaded = load_cached_or_embedded_toolchain_channels(paths);
    let host_triple = TargetTriple::host().ok();
    let host_label = host_triple.map_or("unknown-host", TargetTriple::as_str);
    UnblessedToolchainDiagnostic::new(
        UnblessedComponent::DylintBundle,
        format!(
            "dylint {version} ({} for {host_label})",
            canonical_dated_nightly(channel)
        ),
        blessed_dylint_alternatives(&loaded.manifest, host_triple),
    )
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
    let mut policy = read_toolchain_policy_from_ancestors(workspace_root).ok()??;
    // Advisory-only query: conformance enforcement runs at the resolver/driver gates.
    policy.conformance = ToolchainConformanceMode::AllowUnblessed;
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
/// coexisting bundles (for example `6.8.0-nightly-2026-11-13` and
/// `6.2.0-nightly-2026-08-15`) each stage into their own version-scoped driver
/// directory (`<soldr_root>/dylint/drivers/v<ver>/`) without clashing. Falls
/// back to [`DylintDriverVersion::pinned`] when no bundle matches.
pub(crate) fn driver_version_for_channel(
    channel: &str,
    paths: &SoldrPaths,
) -> Result<DylintDriverVersion, SoldrError> {
    let pinned = DylintDriverVersion::pinned()?;
    let loaded = load_cached_or_embedded_toolchain_channels(paths);
    // Two releases can serve one nightly; only ours matches our cargo-dylint.
    if loaded
        .manifest
        .bundle_for_nightly_and_version(channel, &pinned.to_string())
        .is_some()
    {
        return Ok(pinned);
    }
    if let Some((_, bundle)) = loaded.manifest.bundle_for_nightly(channel) {
        return DylintDriverVersion::parse(&bundle.cargo_dylint_version);
    }
    Ok(pinned)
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
