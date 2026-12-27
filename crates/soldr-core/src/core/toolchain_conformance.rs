//! Blessed pre-compiled toolchain conformance policy and diagnostics
//! (soldr#5469, `POL-TOOLCHAIN-STRICT-Q1-2027`, expires `2027-03-31`).
//!
//! By default (`ToolchainConformanceMode::StrictBlessed`), Soldr refuses any
//! Rust compiler channel, cross-target `rust-std`, or Dylint bundle that lacks
//! a blessed pre-compiled artifact in `toolchain-channels.v1.json` before
//! invoking `cargo`, `rustc`, or `dylint`. Repositories may opt out explicitly
//! only via `*.toml` (`conformance = "allow-unblessed"` in
//! `[workspace.metadata.soldr.toolchain]`, `[package.metadata.soldr.toolchain]`,
//! or `soldr.toml` `[toolchain]`) — never via environment variables (soldr#2519).

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::core::canonical_targets::{is_canonical, CANONICAL_TARGETS};
use crate::core::toolchain_channel::ToolchainChannel;
use crate::core::toolchain_channels::{
    canonical_dated_nightly, DylintBundleName, DylintBundleSpec, DylintBundleStatus,
    ToolchainChannelsManifest,
};
use crate::core::{SoldrError, TargetSpec, TargetTriple};

/// Time-boxed policy identifier for blessed pre-compiled toolchain strict mode (soldr#5469).
pub const BLESSED_TOOLCHAIN_POLICY_ID: &str = "POL-TOOLCHAIN-STRICT-Q1-2027";

/// Sunset review date for [`BLESSED_TOOLCHAIN_POLICY_ID`] (soldr#5469).
pub const BLESSED_TOOLCHAIN_POLICY_EXPIRES: &str = "2027-03-31";

/// Prefix emitted on both ANSI and plain-text degenerate-toolchain warning banners.
pub const UNBLESSED_WARNING_BANNER_PREFIX: &str = "[SOLDR WARNING: DEGENERATE UNBLESSED TOOLCHAIN]";

/// Conformance mode controlling how Soldr handles unblessed (un-precompiled)
/// Rust toolchains, cross-target `rust-std`, and Dylint driver bundles
/// (`POL-TOOLCHAIN-STRICT-Q1-2027`, expires `2027-03-31`, soldr#5469).
///
/// Configurable only via `*.toml` (`Cargo.toml` `[workspace.metadata.soldr.toolchain]` /
/// `[package.metadata.soldr.toolchain]` or `soldr.toml` `[toolchain]`).
/// There is intentionally no environment-variable opt-out (consistent with soldr#2519).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ToolchainConformanceMode {
    /// Default: fail immediately with [`SoldrError::UnblessedToolchain`] when
    /// any requested Rust compiler, cross-target `rust-std`, or Dylint bundle
    /// has no blessed pre-compiled entry.
    #[default]
    StrictBlessed,
    /// Explicit `*.toml` opt-out: permit unblessed toolchains while emitting a
    /// loud bold-yellow warning banner on stderr.
    AllowUnblessed,
}

impl ToolchainConformanceMode {
    /// Parse `"strict-blessed"` (or blank -> default) or `"allow-unblessed"`.
    pub fn parse(raw: &str) -> Result<Self, SoldrError> {
        match raw.trim() {
            "" | "strict-blessed" => Ok(Self::StrictBlessed),
            "allow-unblessed" => Ok(Self::AllowUnblessed),
            other => Err(SoldrError::InvalidConfiguration {
                message: format!(
                    "invalid toolchain conformance mode {other:?} \
                     (expected \"strict-blessed\" or \"allow-unblessed\")"
                ),
            }),
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::StrictBlessed => "strict-blessed",
            Self::AllowUnblessed => "allow-unblessed",
        }
    }
}

impl fmt::Display for ToolchainConformanceMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Which pre-compiled toolchain artifact failed blessed-conformance validation
/// under [`BLESSED_TOOLCHAIN_POLICY_ID`] (`POL-TOOLCHAIN-STRICT-Q1-2027`,
/// expires `2027-03-31`, soldr#5469).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum UnblessedComponent {
    /// Rust compiler channel is not listed as a blessed channel in `toolchain-channels.v1.json`.
    RustToolchain,
    /// Pre-compiled `rust-std` for `target` is outside Soldr's canonical pre-compiled targets
    /// or paired with an unblessed compiler channel.
    RustStdlib { target: TargetSpec },
    /// Dylint bundle / nightly driver lacks an active pre-compiled entry in `dylint_bundles`
    /// for the host triple.
    DylintBundle,
}

impl fmt::Display for UnblessedComponent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RustToolchain => f.write_str("rust compiler toolchain"),
            Self::RustStdlib { target } => {
                write!(f, "pre-compiled rust-std for target `{target}`")
            }
            Self::DylintBundle => f.write_str("pre-compiled dylint driver bundle"),
        }
    }
}

/// Structured diagnostic describing an unblessed (un-precompiled) toolchain
/// component allowed via `conformance = "allow-unblessed"` (soldr#5469).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnblessedToolchainDiagnostic {
    pub component: UnblessedComponent,
    pub requested: String,
    pub blessed_alternatives: Vec<String>,
    pub policy_id: String,
    pub policy_expires: String,
    pub message: String,
}

impl UnblessedToolchainDiagnostic {
    /// Construct a diagnostic with a deterministic plain-text warning message.
    #[must_use]
    pub fn new(
        component: UnblessedComponent,
        requested: impl Into<String>,
        blessed_alternatives: Vec<String>,
    ) -> Self {
        let requested = requested.into();
        let alternatives = render_alternatives(&blessed_alternatives);
        let message = format!(
            "{UNBLESSED_WARNING_BANNER_PREFIX} unblessed {component} requested ({requested:?}) \
             via `conformance = \"allow-unblessed\"` — builds may incur cold un-precompiled \
             fallbacks [{BLESSED_TOOLCHAIN_POLICY_ID} (expires {BLESSED_TOOLCHAIN_POLICY_EXPIRES})]. \
             Blessed pre-compiled alternatives: {alternatives}."
        );
        Self {
            component,
            requested,
            blessed_alternatives,
            policy_id: BLESSED_TOOLCHAIN_POLICY_ID.to_string(),
            policy_expires: BLESSED_TOOLCHAIN_POLICY_EXPIRES.to_string(),
            message,
        }
    }

    /// Convert this diagnostic into the hard typed [`SoldrError::UnblessedToolchain`].
    #[must_use]
    pub fn into_error(self) -> SoldrError {
        SoldrError::UnblessedToolchain {
            component: self.component,
            requested: self.requested,
            blessed_alternatives: self.blessed_alternatives,
        }
    }
}

/// Format the Display message for [`SoldrError::UnblessedToolchain`].
#[must_use]
pub fn format_unblessed_error(
    component: &UnblessedComponent,
    requested: &str,
    blessed_alternatives: &[String],
) -> String {
    let alternatives = render_alternatives(blessed_alternatives);
    format!(
        "unblessed {component} requested ({requested:?}) has no blessed pre-compiled artifact \
         [{BLESSED_TOOLCHAIN_POLICY_ID} (expires {BLESSED_TOOLCHAIN_POLICY_EXPIRES})]. \
         Blessed pre-compiled alternatives: {alternatives}. \
         To opt out explicitly for this repository, set `conformance = \"allow-unblessed\"` \
         under `[workspace.metadata.soldr.toolchain]` (or `[package.metadata.soldr.toolchain]` \
         in Cargo.toml, or `[toolchain]` in soldr.toml)."
    )
}

/// Format the loud bold-yellow warning banner emitted on stderr when a repo
/// explicitly opts into `conformance = "allow-unblessed"` (soldr#5469).
///
/// * `use_ansi == true`: wraps in bold yellow (`\x1b[1;33m...\x1b[0m`).
/// * `use_ansi == false`: returns plain text without ANSI escapes.
#[must_use]
pub fn format_unblessed_warning(
    diagnostic: &UnblessedToolchainDiagnostic,
    use_ansi: bool,
) -> String {
    if use_ansi {
        format!("\x1b[1;33m{}\x1b[0m", diagnostic.message)
    } else {
        diagnostic.message.clone()
    }
}

fn render_alternatives(blessed_alternatives: &[String]) -> String {
    if blessed_alternatives.is_empty() {
        "<none declared in toolchain-channels.v1.json>".to_string()
    } else {
        blessed_alternatives.join(", ")
    }
}

/// Strip an optional host triple suffix from a channel string when it parses as
/// a known pinned semver or dated channel.
fn canonical_rust_channel(raw: &str) -> String {
    let trimmed = raw.trim();
    match ToolchainChannel::parse(trimmed) {
        Ok(ToolchainChannel::PinnedSemver { version, .. }) => version,
        Ok(ToolchainChannel::DatedNightly { date, .. }) => format!("nightly-{date}"),
        Ok(ToolchainChannel::DatedBeta { date, .. }) => format!("beta-{date}"),
        Ok(ToolchainChannel::DatedStable { date, .. }) => format!("stable-{date}"),
        Ok(ToolchainChannel::Moving { track, .. }) => track,
        Ok(ToolchainChannel::CustomPath(_) | ToolchainChannel::CustomName(_)) | Err(_) => {
            trimmed.to_string()
        }
    }
}

/// Deterministic human-readable list of blessed Rust channels from `manifest`
/// (default channel first, followed by remaining channels in sorted order).
#[must_use]
pub fn blessed_rust_alternatives(manifest: &ToolchainChannelsManifest) -> Vec<String> {
    let mut out = Vec::with_capacity(manifest.channels.len());
    if let Some(default_spec) = manifest.channels.get(&manifest.default_channel) {
        out.push(format!(
            "{} ({})",
            manifest.default_channel, default_spec.rust.channel
        ));
    }
    for (name, spec) in &manifest.channels {
        if name == &manifest.default_channel {
            continue;
        }
        out.push(format!("{name} ({})", spec.rust.channel));
    }
    out
}

/// True when `channel` matches either a blessed channel entry in
/// `manifest.channels` or an active blessed Dylint nightly in
/// `manifest.dylint_bundles`.
#[must_use]
pub fn is_blessed_rust_channel(channel: &str, manifest: &ToolchainChannelsManifest) -> bool {
    let canonical = canonical_rust_channel(channel);
    if manifest
        .channels
        .values()
        .any(|spec| canonical_rust_channel(&spec.rust.channel) == canonical)
    {
        return true;
    }
    if canonical.starts_with("nightly-") {
        return manifest.dylint_bundles.values().any(|bundle| {
            bundle.status == DylintBundleStatus::Active
                && canonical_dated_nightly(&bundle.nightly) == canonical
        });
    }
    false
}

/// True when `bundle` is an active blessed pre-compiled Dylint bundle for
/// `host_triple`.
///
/// * Non-active (`Legacy` / `Deprecated`) bundles are never blessed under
///   `POL-TOOLCHAIN-STRICT-Q1-2027`.
/// * When `driver_assets` is populated, `host_triple` (if known) must appear in
///   `driver_assets`.
/// * When `driver_assets` is empty (compiled-in offline manifest), `host_triple`
///   (if known) must be one of Soldr's canonical pre-compiled targets.
#[must_use]
pub fn is_bundle_blessed_for_host(
    bundle: &DylintBundleSpec,
    host_triple: Option<TargetTriple>,
) -> bool {
    if bundle.status != DylintBundleStatus::Active {
        return false;
    }
    let Some(host) = host_triple else {
        return true;
    };
    let host_str = host.as_str();
    if !bundle.driver_assets.is_empty() {
        return bundle.driver_assets.contains_key(host_str);
    }
    is_canonical(host_str)
}

/// Deterministic list of blessed pre-compiled Dylint bundles for `host_triple`.
#[must_use]
pub fn blessed_dylint_alternatives(
    manifest: &ToolchainChannelsManifest,
    host_triple: Option<TargetTriple>,
) -> Vec<String> {
    manifest
        .dylint_bundles
        .iter()
        .filter(|(_, spec)| is_bundle_blessed_for_host(spec, host_triple))
        .map(|(name, spec)| {
            format!(
                "{name} ({}, dylint {})",
                spec.nightly, spec.cargo_dylint_version
            )
        })
        .collect()
}

/// Validate a resolved Rust compiler channel under `conformance`.
pub fn check_blessed_rust_channel(
    channel: &str,
    conformance: ToolchainConformanceMode,
    manifest: &ToolchainChannelsManifest,
) -> Result<Option<UnblessedToolchainDiagnostic>, SoldrError> {
    if is_blessed_rust_channel(channel, manifest) {
        return Ok(None);
    }
    let diagnostic = UnblessedToolchainDiagnostic::new(
        UnblessedComponent::RustToolchain,
        channel,
        blessed_rust_alternatives(manifest),
    );
    match conformance {
        ToolchainConformanceMode::StrictBlessed => Err(diagnostic.into_error()),
        ToolchainConformanceMode::AllowUnblessed => Ok(Some(diagnostic)),
    }
}

/// Validate a requested cross-target `rust-std` under `conformance`.
pub fn check_blessed_rust_std(
    target: &TargetSpec,
    rust_channel: &str,
    conformance: ToolchainConformanceMode,
    manifest: &ToolchainChannelsManifest,
) -> Result<Option<UnblessedToolchainDiagnostic>, SoldrError> {
    let triple = target.triple();
    let target_blessed = is_canonical(&triple);
    let channel_blessed = is_blessed_rust_channel(rust_channel, manifest);
    if target_blessed && channel_blessed {
        return Ok(None);
    }
    let alternatives = if !target_blessed {
        CANONICAL_TARGETS.iter().map(|t| (*t).to_string()).collect()
    } else {
        blessed_rust_alternatives(manifest)
    };
    let diagnostic = UnblessedToolchainDiagnostic::new(
        UnblessedComponent::RustStdlib {
            target: target.clone(),
        },
        format!("{rust_channel} ({triple})"),
        alternatives,
    );
    match conformance {
        ToolchainConformanceMode::StrictBlessed => Err(diagnostic.into_error()),
        ToolchainConformanceMode::AllowUnblessed => Ok(Some(diagnostic)),
    }
}

/// Validate a resolved Dylint bundle selection for `host_triple` under
/// `conformance`.
pub fn check_blessed_dylint_selection(
    requested_label: &str,
    bundle_name: Option<&DylintBundleName>,
    expected_version: Option<&str>,
    host_triple: Option<TargetTriple>,
    conformance: ToolchainConformanceMode,
    manifest: &ToolchainChannelsManifest,
) -> Result<Option<UnblessedToolchainDiagnostic>, SoldrError> {
    let is_blessed = bundle_name
        .and_then(|name| manifest.bundle(name))
        .is_some_and(|spec| {
            let version_ok = expected_version.is_none_or(|ver| spec.cargo_dylint_version == ver);
            version_ok && is_bundle_blessed_for_host(spec, host_triple)
        });
    if is_blessed {
        return Ok(None);
    }
    let diagnostic = UnblessedToolchainDiagnostic::new(
        UnblessedComponent::DylintBundle,
        requested_label,
        blessed_dylint_alternatives(manifest, host_triple),
    );
    match conformance {
        ToolchainConformanceMode::StrictBlessed => Err(diagnostic.into_error()),
        ToolchainConformanceMode::AllowUnblessed => Ok(Some(diagnostic)),
    }
}
