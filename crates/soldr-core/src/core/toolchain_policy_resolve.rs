//! Pure precedence resolver combining CLI overrides, env overrides,
//! `[workspace.metadata.soldr.toolchain]` policy, `toolchain-channels.v1.json`,
//! and `rust-toolchain.toml` floors (soldr#5422).

use super::{
    blessed_dylint_alternatives, check_blessed_dylint_selection, check_blessed_rust_channel,
    check_blessed_rust_std, AxisOverride, DylintChannelPolicy, EffectiveChannelMode,
    ManifestSource, ResolutionSource, ResolvedToolchain, ToolchainChannelMode,
    ToolchainConformanceMode, ToolchainResolutionInputs, UnblessedComponent,
    SOLDR_TOOLCHAIN_CHANNEL_ENV_VAR, SOLDR_TOOLCHAIN_CHANNEL_SHA256_ENV_VAR,
};
use crate::core::toolchain_channels::{
    canonical_dated_nightly, major_minor_train, max_semver_channel, ChannelSpec, DylintBundleName,
    DylintBundleSpec, ToolchainChannelsManifest,
};
use crate::core::SoldrError;

/// Environment overrides affecting toolchain channel resolution.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolchainEnvOverrides {
    pub rustup_toolchain: Option<String>,
    pub soldr_toolchain_channel: Option<String>,
    pub soldr_toolchain_channel_sha256: Option<String>,
}

impl ToolchainEnvOverrides {
    /// Snapshot the relevant environment variables from the current process.
    #[must_use]
    pub fn from_process() -> Self {
        let rustup_toolchain = crate::core::EnvKey::RustupToolchain
            .var()
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());
        let mut soldr_toolchain_channel = None;
        let mut soldr_toolchain_channel_sha256 = None;
        for (key, value) in crate::core::snapshot_vars_os() {
            let Some(key_str) = key.to_str() else {
                continue;
            };
            if key_str == SOLDR_TOOLCHAIN_CHANNEL_ENV_VAR {
                soldr_toolchain_channel = value
                    .to_str()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .map(str::to_string);
            } else if key_str == SOLDR_TOOLCHAIN_CHANNEL_SHA256_ENV_VAR {
                soldr_toolchain_channel_sha256 = value
                    .to_str()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .map(str::to_string);
            }
        }
        Self {
            rustup_toolchain,
            soldr_toolchain_channel,
            soldr_toolchain_channel_sha256,
        }
    }
}

/// Resolve the effective Rust channel and Dylint bundle according to the
/// precedence chain:
///
/// 1. CLI `--channel` / `+toolchain`
/// 2. `RUSTUP_TOOLCHAIN`
/// 3. `SOLDR_TOOLCHAIN_CHANNEL`
/// 4. `[workspace.metadata.soldr.toolchain]` (or `[package.metadata.soldr.toolchain]`)
/// 5. `rust-toolchain.toml` concrete floor (when no policy table exists)
pub fn resolve_toolchain(
    inputs: &ToolchainResolutionInputs,
    manifest: &ToolchainChannelsManifest,
    manifest_sha256: &str,
    manifest_source: ManifestSource,
) -> Result<ResolvedToolchain, SoldrError> {
    let conformance = inputs
        .policy
        .as_ref()
        .map_or(ToolchainConformanceMode::StrictBlessed, |p| p.conformance);

    let selection = select_rust_channel(inputs, manifest, manifest_source)?;
    let mut unblessed_warning =
        check_blessed_rust_channel(&selection.resolved_rust_channel, conformance, manifest)?;

    for target in &inputs.requested_targets {
        if let Some(diag) = check_blessed_rust_std(
            target,
            &selection.resolved_rust_channel,
            conformance,
            manifest,
        )? {
            if unblessed_warning.is_none() {
                unblessed_warning = Some(diag);
            }
        }
    }

    let dylint = select_dylint_axis(inputs, manifest, selection.base_channel, conformance)?;
    let dylint_label = dylint.bundle_name.as_ref().map_or_else(
        || format!("{} (dylint {})", dylint.nightly, dylint.dylint_version),
        ToString::to_string,
    );
    if let Some(diag) = check_blessed_dylint_selection(
        &dylint_label,
        dylint.bundle_name.as_ref(),
        Some(&dylint.dylint_version),
        inputs.host_triple.as_deref(),
        conformance,
        manifest,
    )? {
        if unblessed_warning.is_none() {
            unblessed_warning = Some(diag);
        }
    }

    let dylint_bundles = match inputs
        .policy
        .as_ref()
        .and_then(|policy| policy.dylint_bundles.as_ref())
    {
        Some(explicit) => explicit.clone(),
        None => manifest.bundle_names(),
    };

    Ok(ResolvedToolchain {
        requested_channel: selection.requested_channel,
        channel_mode: selection.channel_mode,
        conformance_mode: conformance,
        stable: selection.resolved_rust_channel.clone(),
        resolved_rust_channel: selection.resolved_rust_channel,
        nightly: dylint.nightly,
        dylint_version: dylint.dylint_version,
        resolved_dylint_bundle: dylint.bundle_name,
        dylint_bundles,
        resolution_source: selection.resolution_source,
        channel_manifest_sha256: manifest_sha256.to_string(),
        channel_manifest_revision: manifest.revision.clone(),
        rust_toolchain_floor: inputs.rust_toolchain_floor.clone(),
        policy_source: inputs
            .policy
            .as_ref()
            .map(|p| p.source.as_str().to_string()),
        msrv_train: selection.msrv_train,
        dylint_advisory: dylint.advisory,
        unblessed_warning,
    })
}

struct RustSelection<'a> {
    requested_channel: String,
    channel_mode: EffectiveChannelMode,
    resolved_rust_channel: String,
    resolution_source: ResolutionSource,
    msrv_train: Option<String>,
    base_channel: &'a ChannelSpec,
}

fn select_rust_channel<'a>(
    inputs: &ToolchainResolutionInputs,
    manifest: &'a ToolchainChannelsManifest,
    manifest_source: ManifestSource,
) -> Result<RustSelection<'a>, SoldrError> {
    let default_entry = manifest.channel(&manifest.default_channel).ok_or_else(|| {
        SoldrError::InvalidConfiguration {
            message: format!(
                "manifest default_channel {:?} is missing",
                manifest.default_channel
            ),
        }
    })?;

    if let Some(cli) = trimmed_opt(inputs.cli_channel.as_deref()) {
        return resolve_mode_choice(
            ToolchainChannelMode::parse(cli)?,
            manifest,
            manifest_source,
            inputs.rust_toolchain_floor.as_deref(),
            default_entry,
        );
    }

    if let Some(rustup_tc) = trimmed_opt(inputs.rustup_toolchain.as_deref()) {
        return Ok(RustSelection {
            requested_channel: rustup_tc.to_string(),
            channel_mode: EffectiveChannelMode::Pinned,
            resolved_rust_channel: rustup_tc.to_string(),
            resolution_source: ResolutionSource::Pinned,
            msrv_train: major_minor_train(rustup_tc),
            base_channel: default_entry,
        });
    }

    if let Some(env_ch) = trimmed_opt(inputs.soldr_toolchain_channel.as_deref()) {
        return resolve_mode_choice(
            ToolchainChannelMode::parse(env_ch)?,
            manifest,
            manifest_source,
            inputs.rust_toolchain_floor.as_deref(),
            default_entry,
        );
    }

    if let Some(policy) = inputs.policy.as_ref() {
        let mut selection = resolve_mode_choice(
            policy.channel.clone(),
            manifest,
            manifest_source,
            inputs.rust_toolchain_floor.as_deref(),
            default_entry,
        )?;
        if let AxisOverride::Pin(ref stable_pin) = policy.stable {
            let pinned = stable_pin.to_string();
            selection.requested_channel = pinned.clone();
            selection.channel_mode = EffectiveChannelMode::Pinned;
            selection.msrv_train = major_minor_train(&pinned);
            selection.resolved_rust_channel = pinned;
            selection.resolution_source = ResolutionSource::Pinned;
        }
        return Ok(selection);
    }

    if let Some(floor) = trimmed_opt(inputs.rust_toolchain_floor.as_deref()) {
        return Ok(RustSelection {
            requested_channel: floor.to_string(),
            channel_mode: EffectiveChannelMode::Pinned,
            resolved_rust_channel: floor.to_string(),
            resolution_source: ResolutionSource::RustToolchainFloor,
            msrv_train: major_minor_train(floor),
            base_channel: default_entry,
        });
    }

    resolve_mode_choice(
        ToolchainChannelMode::default(),
        manifest,
        manifest_source,
        None,
        default_entry,
    )
}

fn resolve_mode_choice<'a>(
    mode: ToolchainChannelMode,
    manifest: &'a ToolchainChannelsManifest,
    manifest_source: ManifestSource,
    floor: Option<&str>,
    default_entry: &'a ChannelSpec,
) -> Result<RustSelection<'a>, SoldrError> {
    match mode {
        ToolchainChannelMode::Floating(track) => {
            let key = track.channel_key();
            let entry = manifest.channel(key).ok_or_else(|| {
                SoldrError::InvalidConfiguration {
                    message: format!(
                        "toolchain channel {key:?} is not defined in toolchain-channels.v1.json (available: {})",
                        manifest
                            .channels
                            .keys()
                            .cloned()
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                }
            })?;
            let mut resolved = entry.rust.channel.clone();
            let mut source = ResolutionSource::from_manifest_source(manifest_source);
            if let Some(floor_channel) = trimmed_opt(floor) {
                let floored = max_semver_channel(&resolved, floor_channel);
                if floored != resolved {
                    resolved = floored;
                    source = ResolutionSource::RustToolchainFloor;
                }
            }
            let msrv_train =
                major_minor_train(&resolved).unwrap_or_else(|| entry.rust.msrv_train.clone());
            Ok(RustSelection {
                requested_channel: key.to_string(),
                channel_mode: EffectiveChannelMode::Floating,
                resolved_rust_channel: resolved,
                resolution_source: source,
                msrv_train: Some(msrv_train),
                base_channel: entry,
            })
        }
        ToolchainChannelMode::Pinned(channel) => {
            let rendered = channel.to_string();
            Ok(RustSelection {
                requested_channel: rendered.clone(),
                channel_mode: EffectiveChannelMode::Pinned,
                resolved_rust_channel: rendered.clone(),
                resolution_source: ResolutionSource::Pinned,
                msrv_train: major_minor_train(&rendered),
                base_channel: default_entry,
            })
        }
    }
}

struct DylintSelection {
    nightly: String,
    dylint_version: String,
    bundle_name: Option<DylintBundleName>,
    advisory: Option<String>,
}

fn select_dylint_axis(
    inputs: &ToolchainResolutionInputs,
    manifest: &ToolchainChannelsManifest,
    base_channel: &ChannelSpec,
    conformance: ToolchainConformanceMode,
) -> Result<DylintSelection, SoldrError> {
    let default_bundle = manifest
        .bundle(&base_channel.dylint_bundle)
        .ok_or_else(|| SoldrError::InvalidConfiguration {
            message: format!(
                "channel dylint_bundle {:?} missing from dylint_bundles",
                base_channel.dylint_bundle.as_str()
            ),
        })?;

    if let Some(AxisOverride::Pin(ref nightly_pin)) = inputs.policy.as_ref().map(|p| &p.nightly) {
        let pinned_nightly = nightly_pin.to_string();
        let matched = manifest.bundle_for_nightly(&pinned_nightly);
        return Ok(DylintSelection {
            nightly: pinned_nightly,
            dylint_version: matched
                .map(|(_, b)| b.cargo_dylint_version.clone())
                .unwrap_or_else(|| default_bundle.cargo_dylint_version.clone()),
            bundle_name: matched.map(|(n, _)| n.clone()),
            advisory: None,
        });
    }

    let dylint_policy = inputs
        .policy
        .as_ref()
        .map(|p| &p.dylint)
        .unwrap_or(&DylintChannelPolicy::Floating);

    match dylint_policy {
        DylintChannelPolicy::PinnedBundle(bundle_id) => {
            match lookup_explicit_bundle(manifest, bundle_id) {
                Some((name, spec)) => Ok(DylintSelection {
                    nightly: spec.nightly.clone(),
                    dylint_version: spec.cargo_dylint_version.clone(),
                    bundle_name: Some(name),
                    advisory: None,
                }),
                None => match conformance {
                    ToolchainConformanceMode::StrictBlessed => {
                        Err(SoldrError::UnblessedToolchain {
                            component: UnblessedComponent::DylintBundle,
                            requested: bundle_id.to_string(),
                            blessed_alternatives: blessed_dylint_alternatives(
                                manifest,
                                inputs.host_triple.as_deref(),
                            ),
                        })
                    }
                    ToolchainConformanceMode::AllowUnblessed => {
                        let (version, nightly) =
                            parse_unlisted_bundle_hint(bundle_id.as_str(), &default_bundle.nightly);
                        Ok(DylintSelection {
                            nightly,
                            dylint_version: version,
                            bundle_name: None,
                            advisory: None,
                        })
                    }
                },
            }
        }
        DylintChannelPolicy::LibraryPin | DylintChannelPolicy::Floating => {
            if let Some(lib_nightly) = trimmed_opt(inputs.library_dylint_nightly.as_deref()) {
                let canonical = canonical_dated_nightly(lib_nightly);
                let matched = manifest.bundle_for_nightly(canonical);
                let advisory = build_dylint_advisory(
                    canonical,
                    matched.map(|(n, _)| n),
                    &base_channel.dylint_bundle,
                    default_bundle,
                );
                return Ok(DylintSelection {
                    nightly: canonical.to_string(),
                    dylint_version: matched
                        .map(|(_, b)| b.cargo_dylint_version.clone())
                        .unwrap_or_else(|| default_bundle.cargo_dylint_version.clone()),
                    bundle_name: matched.map(|(n, _)| n.clone()),
                    advisory,
                });
            }
            Ok(DylintSelection {
                nightly: default_bundle.nightly.clone(),
                dylint_version: default_bundle.cargo_dylint_version.clone(),
                bundle_name: Some(base_channel.dylint_bundle.clone()),
                advisory: None,
            })
        }
    }
}

fn lookup_explicit_bundle<'a>(
    manifest: &'a ToolchainChannelsManifest,
    requested: &DylintBundleName,
) -> Option<(DylintBundleName, &'a DylintBundleSpec)> {
    if let Some(spec) = manifest.bundle(requested) {
        return Some((requested.clone(), spec));
    }
    if let Some((name, spec)) = manifest.bundle_for_dylint_version(requested.as_str()) {
        return Some((name.clone(), spec));
    }
    None
}

fn parse_unlisted_bundle_hint(raw: &str, fallback_nightly: &str) -> (String, String) {
    if let Some((ver, nightly_tail)) = raw.split_once("-nightly-") {
        return (
            ver.trim_start_matches('v').to_string(),
            format!("nightly-{nightly_tail}"),
        );
    }
    (
        raw.trim_start_matches('v').to_string(),
        fallback_nightly.to_string(),
    )
}

fn build_dylint_advisory(
    lib_nightly: &str,
    matched_bundle: Option<&DylintBundleName>,
    floating_bundle_name: &DylintBundleName,
    floating_bundle: &DylintBundleSpec,
) -> Option<String> {
    if canonical_dated_nightly(&floating_bundle.nightly) == lib_nightly
        && matched_bundle == Some(floating_bundle_name)
    {
        return None;
    }
    Some(format!(
        "local dylints/* pin {lib_nightly}, while floating channel offers bundle {floating_bundle_name} ({}); run `soldr toolchain sync` to update",
        floating_bundle.nightly
    ))
}

fn trimmed_opt(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|v| !v.is_empty())
}
