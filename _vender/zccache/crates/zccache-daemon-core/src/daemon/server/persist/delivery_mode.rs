//! `ZCCACHE_MODE` delivery planning (#1683).
//!
//! [`plan_tiers`] is the pure decision: given the selected mode, whether the
//! output's delivery policy allows sharing an inode, and the probed volume
//! capabilities, it returns which tiers the executor may try. The tier order
//! is always reflink -> hardlink -> copy; copy is the unconditional last
//! resort, so every hit delivers something.
//!
//! The mode is resolved per request ([`resolve_request_mode`]): the client's
//! forwarded `ZCCACHE_MODE`, else the service default (an embedded host's
//! environment at start or its setting; a standalone daemon has none), else
//! `AUTO`.

use super::*;
use crate::core::config::MaterializationMode;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};

/// Which tiers a delivery may try, in the fixed order reflink -> hardlink;
/// a byte copy always follows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::daemon::server) struct TierPlan {
    pub(in crate::daemon::server) reflink: bool,
    pub(in crate::daemon::server) hardlink: bool,
}

/// Whether `mode` may deliver by sharing the cache file's inode. The
/// output's delivery policy must allow it too: the mode only ever *demotes*
/// an output to independent delivery, never promotes one past its policy
/// (#1683 decision D1). Needs no capability probe, so the same-inode fast
/// path can consult it for free.
pub(in crate::daemon::server) const fn hardlink_permitted(
    mode: MaterializationMode,
    hardlink_eligible: bool,
) -> bool {
    hardlink_eligible
        && matches!(
            mode,
            MaterializationMode::ReflinkOrLinkOrCopy | MaterializationMode::Link
        )
}

/// The pure tier decision. `link_count` is the cache file's current hard-link
/// count; it only matters when a hardlink is permitted.
pub(in crate::daemon::server) fn plan_tiers(
    mode: MaterializationMode,
    hardlink_eligible: bool,
    caps: VolumeCaps,
    link_count: u64,
) -> TierPlan {
    let hardlink =
        hardlink_permitted(mode, hardlink_eligible) && hardlink_below_limit(caps, link_count);
    let reflink = caps.reflink
        && match mode {
            MaterializationMode::Auto
            | MaterializationMode::ReflinkOrLinkOrCopy
            | MaterializationMode::Reflink => true,
            // LINK never clones an output it may link; an output its policy
            // keeps independent takes the reflink-else-copy ladder.
            MaterializationMode::Link => !hardlink_eligible,
            MaterializationMode::Copy => false,
        };
    TierPlan { reflink, hardlink }
}

/// Hardlink-free materialization mode for Cargo `target/` and rustc outputs
/// (`soldr#4382`, `ST-06`). Statically omits `Link` and `ReflinkOrLinkOrCopy`
/// so a `#4382` hardlink violation is unrepresentable in this type.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(in crate::daemon::server) enum TargetDeliveryMode {
    AutoReflinkOrCopy,
    Reflink,
    Copy,
}

impl TargetDeliveryMode {
    /// Demote any requested `ZCCACHE_MODE` into a hardlink-free target mode.
    #[must_use]
    pub(in crate::daemon::server) const fn from_requested(mode: MaterializationMode) -> Self {
        match mode {
            MaterializationMode::Copy => Self::Copy,
            MaterializationMode::Reflink => Self::Reflink,
            MaterializationMode::Auto
            | MaterializationMode::Link
            | MaterializationMode::ReflinkOrLinkOrCopy => Self::AutoReflinkOrCopy,
        }
    }

    /// Convert back to the underlying `MaterializationMode` (guaranteed never
    /// `Link` or `ReflinkOrLinkOrCopy`).
    #[must_use]
    pub(in crate::daemon::server) const fn into_materialization_mode(self) -> MaterializationMode {
        match self {
            Self::AutoReflinkOrCopy => MaterializationMode::Auto,
            Self::Reflink => MaterializationMode::Reflink,
            Self::Copy => MaterializationMode::Copy,
        }
    }
}

/// The pure tier decision taking a typed [`crate::compiler::DeliveryPolicy`]
/// directly (`ST-06`), eliminating bare `hardlink_eligible: bool` at callers.
pub(in crate::daemon::server) fn plan_tiers_for_policy(
    mode: MaterializationMode,
    policy: crate::compiler::DeliveryPolicy,
    caps: VolumeCaps,
    link_count: u64,
) -> TierPlan {
    let hardlink_eligible = matches!(policy, crate::compiler::DeliveryPolicy::HardlinkEligible);
    plan_tiers(mode, hardlink_eligible, caps, link_count)
}

/// Return whether `path` resides inside a Cargo `target/` directory or a
/// Cargo build-script `OUT_DIR` (`.../build/<pkg>/out/...` or Cargo's
/// `-Z build-dir` `.../build/<pkg>/<hash>/out/...`) (`Adv-2-07`, `#4382`).
///
/// Nothing materialized or stored from a Cargo target tree may share a
/// read-only hardlinked inode with a cache blob — including C/C++ objects
/// compiled by build scripts (`cc::Build`, `cmake`) under `build/*/out/`.
#[must_use]
pub(in crate::daemon::server) fn is_cargo_target_output_path(path: &Path) -> bool {
    let parts: Vec<String> = path
        .components()
        .filter_map(|component| match component {
            std::path::Component::Normal(segment) => Some(segment.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    if parts.len() < 3 {
        return false;
    }
    // Check directory components only (exclude the final file name).
    let dirs = &parts[..parts.len() - 1];
    for (idx, seg) in dirs.iter().enumerate() {
        let lower = seg.to_ascii_lowercase();
        if lower == "build" {
            // Classic Cargo `OUT_DIR`: .../build/<pkg-hash>/out/...
            // New build-dir layout:    .../build/<pkg>/<hash>/out/...
            let has_out_2 = dirs
                .get(idx + 2)
                .is_some_and(|s| s.eq_ignore_ascii_case("out"));
            let has_out_3 = dirs
                .get(idx + 3)
                .is_some_and(|s| s.eq_ignore_ascii_case("out"));
            if has_out_2 || has_out_3 {
                return true;
            }
        }
        if lower == "target" {
            if let Some(next) = dirs.get(idx + 1) {
                let next_lower = next.to_ascii_lowercase();
                if matches!(
                    next_lower.as_str(),
                    "debug"
                        | "release"
                        | "deps"
                        | "build"
                        | "incremental"
                        | "examples"
                        | "lint-targets"
                        | "native"
                ) {
                    return true;
                }
                // Cross-target layout: target/<triple>/{debug,release,deps,build}/...
                if let Some(after) = dirs.get(idx + 2) {
                    let after_lower = after.to_ascii_lowercase();
                    if matches!(
                        after_lower.as_str(),
                        "debug" | "release" | "deps" | "build" | "incremental" | "examples"
                    ) {
                        return true;
                    }
                }
            }
        }
    }
    false
}

/// #1792: AUTO's never-share rule protects rustc outputs, because rustc
/// refuses to rebuild over a read-only shared output (#1791). Outputs of
/// every other compiler or tool keep the full reflink -> link -> copy chain
/// under AUTO; their delivery policies still decide whether a hit may link.
pub(in crate::daemon::server) const fn for_non_rustc_outputs(
    mode: MaterializationMode,
) -> MaterializationMode {
    match mode {
        MaterializationMode::Auto => MaterializationMode::ReflinkOrLinkOrCopy,
        other => other,
    }
}

/// Demote a non-rustc mode for a specific output path: Cargo `target/`
/// outputs (such as build-script C/C++ objects under `target/.../build/*/out/`)
/// must never hardlink (`#4382`, `Adv-2-07`), while standalone non-Cargo C/C++
/// outputs keep their configured mode.
#[must_use]
pub(in crate::daemon::server) fn for_non_rustc_output_path(
    mode: MaterializationMode,
    output: &Path,
) -> MaterializationMode {
    if is_cargo_target_output_path(output) {
        TargetDeliveryMode::from_requested(mode).into_materialization_mode()
    } else {
        mode
    }
}

/// soldr#4382: nothing zccache materializes into a cargo `target/` may share
/// an inode with a cache blob. Every rustc request therefore demotes the
/// hardlinking modes (`LINK`, `REFLINK_OR_LINK_OR_COPY`) to AUTO's
/// reflink-else-copy ladder, for delivery *and* for the store direction (a
/// hardlinked store would leave the `target/` output sharing the blob).
/// An explicit `LINK` for a Rust output therefore delivers a writable,
/// independent file. Non-rustc outputs keep their explicit opt-in.
pub(in crate::daemon::server) const fn for_rustc_outputs(
    mode: MaterializationMode,
) -> MaterializationMode {
    TargetDeliveryMode::from_requested(mode).into_materialization_mode()
}

/// Delivery policy for one C/C++ compile output on a cache hit (#1764).
///
/// A native object or PCH/module is classified `AtomicReplaceOnly`: the
/// compiler replaces the path and no consumer edits it in place, so a shared
/// inode is safe (the pre-compile detach in
/// `break_output_hardlink_before_compile` covers a rebuild). That is still
/// more sharing than AUTO promises, so only an explicit `LINK` opts in;
/// every other mode, every `MayEditInPlace`/`Unknown` output (depfiles,
/// executables, unrecognised names), and every output inside a Cargo
/// `target/` tree (including build-script `build/*/out/*.o`, `Adv-2-07` /
/// `#4382`) stays independent. All native families share one classification
/// for these extensions, so the family is not needed.
pub(in crate::daemon::server) fn native_output_delivery(
    mode: MaterializationMode,
    output: &Path,
) -> crate::compiler::DeliveryPolicy {
    use crate::compiler::{CompilerFamily, DeliveryPolicy, MutationContract, OutputClassification};
    if is_cargo_target_output_path(output) {
        return DeliveryPolicy::IndependentOnly;
    }
    let name = output
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let class = OutputClassification::for_compiler(CompilerFamily::Clang, name);
    if mode == MaterializationMode::Link
        && class.mutation == MutationContract::AtomicReplaceOnly
        && class.delivery == DeliveryPolicy::ReflinkPreferred
    {
        DeliveryPolicy::HardlinkEligible
    } else {
        DeliveryPolicy::IndependentOnly
    }
}

/// Tiers the *store* direction (compiler output -> cache blob) may try. The
/// store has no delivery policy of its own: REFLINK_OR_LINK_OR_COPY and LINK
/// may hardlink, but a hardlinked store leaves the build output sharing the
/// cache blob's inode, which AUTO, COPY and REFLINK forbid (#1792).
pub(in crate::daemon::server) const fn plan_store_tiers(mode: MaterializationMode) -> TierPlan {
    let tiers = mode.tiers_for_shareable();
    TierPlan {
        reflink: tiers.reflink,
        hardlink: tiers.hardlink,
    }
}

/// Capabilities the executor plans against. `COPY` never probes the volume.
pub(in crate::daemon::server) fn delivery_caps(
    mode: MaterializationMode,
    cache_file: &Path,
    out_path: &Path,
) -> VolumeCaps {
    if mode == MaterializationMode::Copy {
        return VolumeCaps::copy_only();
    }
    caps_for_mode(mode, fs_caps_raw(cache_file, out_path))
}

/// The pure half of [`delivery_caps`].
pub(in crate::daemon::server) fn caps_for_mode(
    mode: MaterializationMode,
    probed: VolumeCaps,
) -> VolumeCaps {
    if mode == MaterializationMode::Copy {
        return VolumeCaps::copy_only();
    }
    probed
}

static REFLINK_FALLBACK_WARNED: AtomicBool = AtomicBool::new(false);

/// Outputs delivered per tier since process start: reflink, hardlink, copy,
/// and REFLINK -> copy fallbacks. Process-wide, like the capability cache.
static DELIVERED: [AtomicU64; 4] = [
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
];

/// Count delivered outputs by tier for `zccache status` (#1683).
pub(in crate::daemon::server) fn record_delivery(reflink: u64, hardlink: u64, copy: u64) {
    for (slot, count) in DELIVERED.iter().zip([reflink, hardlink, copy]) {
        if count > 0 {
            slot.fetch_add(count, Ordering::Relaxed);
        }
    }
}

/// Status snapshot: the service-default mode and the per-tier counters.
pub(in crate::daemon::server) fn materialization_status(
    service_default: Option<MaterializationMode>,
) -> crate::protocol::MaterializationStatus {
    let [reflink, hardlink, copy, reflink_fallbacks] = DELIVERED
        .each_ref()
        .map(|slot| slot.load(Ordering::Relaxed));
    crate::protocol::MaterializationStatus {
        mode: service_default.unwrap_or_default().as_str().to_string(),
        reflink,
        hardlink,
        copy,
        reflink_fallbacks,
    }
}

/// `REFLINK` could not clone and delivered a copy instead (#1683 decision
/// D2). The copy is semantically identical, so this is a one-time warning
/// rather than an error.
pub(in crate::daemon::server) fn note_reflink_fallback(cache_file: &Path, out_path: &Path) {
    DELIVERED[3].fetch_add(1, Ordering::Relaxed);
    if !REFLINK_FALLBACK_WARNED.swap(true, Ordering::Relaxed) {
        tracing::warn!(
            event = "materialization_reflink_fallback",
            cache_file = %cache_file.display(),
            out_path = %out_path.display(),
            "ZCCACHE_MODE=REFLINK: the volume cannot reflink here; delivering independent copies instead"
        );
    }
}

/// Service-wide default mode: an embedded host's `ZCCACHE_MODE` at start or
/// its explicit setting. A standalone daemon has none — it is spawned lazily
/// from whichever shell ran first, so its own environment says nothing about
/// later clients. `None` means "AUTO unless a request says otherwise".
#[derive(Debug)]
pub(in crate::daemon::server) struct MaterializationModeDefault(AtomicU8);

const NO_DEFAULT: u8 = u8::MAX;

impl MaterializationModeDefault {
    pub(in crate::daemon::server) fn new(mode: Option<MaterializationMode>) -> Self {
        Self(AtomicU8::new(encode(mode)))
    }

    pub(in crate::daemon::server) fn get(&self) -> Option<MaterializationMode> {
        decode(self.0.load(Ordering::Relaxed))
    }

    pub(in crate::daemon::server) fn set(&self, mode: Option<MaterializationMode>) {
        self.0.store(encode(mode), Ordering::Relaxed);
    }
}

fn encode(mode: Option<MaterializationMode>) -> u8 {
    mode.map_or(NO_DEFAULT, |mode| {
        MaterializationMode::ALL
            .iter()
            .position(|candidate| *candidate == mode)
            .map_or(NO_DEFAULT, |index| index as u8)
    })
}

fn decode(raw: u8) -> Option<MaterializationMode> {
    MaterializationMode::ALL.get(usize::from(raw)).copied()
}

/// Resolve one request's mode: a valid client `ZCCACHE_MODE` wins, then the
/// service default, then `AUTO`. A non-empty unrecognised client value is an
/// error, never a fallback (#1797): the wrapper rejects it before dispatch,
/// and request handlers reject it via [`SharedState::check_request_mode`].
pub(in crate::daemon::server) fn resolve_request_mode(
    client_env: Option<&[(String, String)]>,
    service_default: Option<MaterializationMode>,
) -> Result<MaterializationMode, crate::core::config::InvalidMaterializationMode> {
    Ok(
        crate::core::config::materialization_mode_from_client_env(client_env)?
            .or(service_default)
            .unwrap_or_default(),
    )
}

impl SharedState {
    /// The mode for a request whose outputs come from a compiler or tool
    /// other than rustc (see [`for_non_rustc_outputs`]).
    pub(in crate::daemon::server) fn non_rustc_materialization_mode(
        &self,
        client_env: Option<&[(String, String)]>,
    ) -> MaterializationMode {
        for_non_rustc_outputs(self.requested_materialization_mode(client_env))
    }

    /// The mode for a rustc request: the requested mode with every
    /// hardlinking tier removed ([`for_rustc_outputs`], soldr#4382).
    pub(in crate::daemon::server) fn materialization_mode(
        &self,
        client_env: Option<&[(String, String)]>,
    ) -> MaterializationMode {
        for_rustc_outputs(self.requested_materialization_mode(client_env))
    }

    /// The materialization mode a request asked for (see [`resolve_request_mode`]).
    /// Handlers call [`Self::check_request_mode`] on entry, so an invalid
    /// value never reaches here; the default is only a defensive floor.
    pub(in crate::daemon::server) fn requested_materialization_mode(
        &self,
        client_env: Option<&[(String, String)]>,
    ) -> MaterializationMode {
        resolve_request_mode(client_env, self.materialization_mode_default.get())
            .unwrap_or_default()
    }

    /// Reject a request whose forwarded env carries an invalid
    /// `ZCCACHE_MODE` with an error response (#1797).
    pub(in crate::daemon::server) fn check_request_mode(
        &self,
        client_env: Option<&[(String, String)]>,
    ) -> Option<Response> {
        resolve_request_mode(client_env, None)
            .err()
            .map(|error| Response::Error {
                message: error.to_string(),
            })
    }
}

impl DaemonServer {
    /// Set the mode for requests that carry no `ZCCACHE_MODE` of their own
    /// (e.g. IPC clients that send no environment). A request's forwarded
    /// value still wins. The perf bench pins its declared mode with this
    /// (#1792).
    pub fn set_materialization_mode_default(&self, mode: Option<MaterializationMode>) {
        self.state.materialization_mode_default.set(mode);
    }
}

impl EmbeddedDaemon {
    /// Replace the service-wide mode default (see
    /// [`crate::embedded::ZccacheService::set_materialization_mode`]).
    pub(crate) fn set_materialization_mode_default(&self, mode: Option<MaterializationMode>) {
        self.state.materialization_mode_default.set(mode);
    }

    pub(crate) fn materialization_mode_default(&self) -> Option<MaterializationMode> {
        self.state.materialization_mode_default.get()
    }
}

#[cfg(test)]
#[path = "delivery_mode_tests.rs"]
mod tests;

#[cfg(test)]
mod cargo_target_policy_tests {
    use super::*;

    #[test]
    fn target_delivery_mode_never_produces_hardlink_modes() {
        for mode in MaterializationMode::ALL {
            let narrowed = TargetDeliveryMode::from_requested(mode).into_materialization_mode();
            assert!(!hardlink_permitted(narrowed, true), "{mode} -> {narrowed}");
            assert!(!plan_store_tiers(narrowed).hardlink, "{mode} -> {narrowed}");
        }
    }

    #[test]
    fn cargo_target_and_build_script_out_paths_are_always_independent() {
        let cargo_paths = [
            "/ws/target/debug/build/cc-sys-deadbeef/out/foo.o",
            "/ws/target/x86_64-unknown-linux-gnu/release/build/ring-1234/out/aes.o",
            "/ws/target/debug/build/demo/0123456789abcdef/out/bar.obj",
            "/ws/target/lint-targets/clippy/debug/build/zstd-sys/abcd/out/zstd.o",
            "/custom-target/debug/build/openssl-sys-9999/out/ssl.o",
            "/ws/target/debug/deps/libfoo.rlib",
        ];
        for path in cargo_paths {
            let p = Path::new(path);
            assert!(
                is_cargo_target_output_path(p),
                "expected Cargo target: {path}"
            );
            for mode in MaterializationMode::ALL {
                assert_eq!(
                    native_output_delivery(mode, p),
                    crate::compiler::DeliveryPolicy::IndependentOnly,
                    "Adv-2-07: {path} under {mode} must be IndependentOnly"
                );
                let store_mode = for_non_rustc_output_path(mode, p);
                assert!(
                    !plan_store_tiers(store_mode).hardlink,
                    "Adv-2-07: store mode for {path} under {mode} must never hardlink"
                );
            }
        }
        // Standalone non-Cargo C/C++ outputs keep explicit LINK eligibility.
        assert!(!is_cargo_target_output_path(Path::new(
            "/tmp/project/build/foo.o"
        )));
        assert_eq!(
            native_output_delivery(
                MaterializationMode::Link,
                Path::new("/tmp/project/build/foo.o")
            ),
            crate::compiler::DeliveryPolicy::HardlinkEligible
        );
    }
}
