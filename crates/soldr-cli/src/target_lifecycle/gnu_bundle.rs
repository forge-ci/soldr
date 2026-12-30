//! Host-fitness policy for the catalogue GNU/Linux compiler bundle.
//!
//! Split from `target_lifecycle.rs` (soldr#3435) so the host-shape decision
//! sits beside its musl sibling and below the production file ceiling.

use crate::fetch::catalogue_linux_host::{BundleHostFitness, GNU_BUNDLE_HOST};

/// What to do about the catalogue GNU/Linux bundle for one prepare call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GnuBundleDecision {
    /// Fetch the bundle and export its compiler/sysroot environment.
    UseCatalogue,
    /// The bundle cannot execute here, but the host's own GNU toolchain
    /// already targets this triple. Export nothing and let cc-rs and rustc
    /// find the host `cc`, exactly as they would without soldr in the
    /// picture.
    UseHostCompiler,
    /// Refuse, with a message that names both shapes.
    Reject(String),
}

/// Decide, from host shape and target shape, whether the catalogue GNU
/// bundle applies.
///
/// Both catalogue GNU bundles are x86_64-glibc-hosted (including the ARM64
/// cross-compiler), so host OS, architecture, and libc fitness must all be
/// verified before selecting the bundle — otherwise non-x86_64 or non-glibc
/// hosts fail later with `Exec format error`.
///
/// `force_runnable` reuses the `SOLDR_WINDOWS_LINUX_CROSS_GUARD=off` test seam
/// so tests seeding fake `#!/bin/sh` bundles (`cli_build_fetch_overlap`,
/// `prepare_env_contract_tests`) can exercise the catalogue path on macOS,
/// Windows, or native ARM64 runners without a second override flag.
///
/// Pure and parameterized by `fitness` (computed at the impure edge via
/// [`catalogue_linux_host::bundle_host_fitness`](crate::fetch::catalogue_linux_host::bundle_host_fitness)
/// and [`GNU_BUNDLE_HOST`]) so native ARM64 and Alpine decisions are testable
/// on any host.
pub(crate) fn decide_gnu_bundle(
    fitness: BundleHostFitness,
    host_triple: &str,
    target: &str,
    base: &str,
    glibc_floor: Option<&str>,
    force_runnable: bool,
) -> GnuBundleDecision {
    if force_runnable || fitness.is_runnable() {
        return GnuBundleDecision::UseCatalogue;
    }
    if let Some(floor) = glibc_floor {
        // An explicit floor is a request for the pinned sysroot
        // specifically. Building against the host's own newer glibc would
        // produce an artifact that claims a floor it does not have, which is
        // worse than refusing.
        return GnuBundleDecision::Reject(gnu_bundle_host_message(
            fitness,
            target,
            host_triple,
            Some(floor),
        ));
    }
    if base == host_triple {
        GnuBundleDecision::UseHostCompiler
    } else {
        // A cross-build that needs the bundle, from a host that cannot run
        // it. Nothing stands in.
        GnuBundleDecision::Reject(gnu_bundle_host_message(fitness, target, host_triple, None))
    }
}

/// Why a host that cannot execute the catalogue GNU bundle is being told no.
///
/// soldr#2874 asks for a *precise* unsupported-host diagnostic rather than
/// the `Exec format error (os error 8)` that surfaces hundreds of megabytes
/// and one `-sys` crate later. Precise here means naming both shapes: the
/// bundle is selected by target shape and constrained by host shape, and the
/// whole defect was those two being conflated. A musl host of the right
/// architecture gets the libc reason instead (soldr#3435).
pub(super) fn gnu_bundle_host_message(
    fitness: BundleHostFitness,
    target: &str,
    host: &str,
    floor: Option<&str>,
) -> String {
    let bundle_host = GNU_BUNDLE_HOST.host;
    if fitness == BundleHostFitness::WrongLibc {
        let floor_note = floor
            .map(|floor| format!(" The glibc {floor} floor needs that bundle's pinned sysroot."))
            .unwrap_or_default();
        return format!(
            "cannot prepare `{target}`: the catalogue GNU/Linux toolchain cannot run on this \
             host: {reason}.{floor_note} Build `{target}` on an `{bundle_host}` host.",
            reason = crate::fetch::catalogue_linux_host::wrong_libc_reason(host),
        );
    }
    let root_cause = format!(
        concat!(
            "the catalogue GNU/Linux toolchain cannot run on this host: every ",
            "bundle is hosted on `{bundle_host}`, and this host is `{host}` ",
            "(soldr#2874). The bundle slug names the target shape, not the ",
            "host shape -- `linux-arm64-gnu` is an x86_64-hosted cross ",
            "compiler that emits ARM64, so executing it here would fail with ",
            "`Exec format error (os error 8)`."
        ),
        bundle_host = bundle_host,
        host = host
    );
    match floor {
        Some(floor) => format!(
            concat!(
                "cannot prepare `{target}`: {root_cause} The glibc {floor} ",
                "floor comes from that bundle's pinned sysroot, so there is no ",
                "host compiler that can stand in for it. Drop the `.{floor}` ",
                "suffix to build natively against this host's glibc, or ",
                "cross-build from an `{bundle_host}` host to keep the floor."
            ),
            target = target,
            root_cause = root_cause,
            floor = floor,
            bundle_host = bundle_host
        ),
        None => format!(
            concat!(
                "cannot prepare `{target}`: {root_cause} Cross-building ",
                "`{target}` needs that bundle, and no host compiler stands in ",
                "for it. Build on an `{bundle_host}` host, or build ",
                "`{host}` natively on this one."
            ),
            target = target,
            root_cause = root_cause,
            bundle_host = bundle_host,
            host = host
        ),
    }
}

/// Layer glibc-2.17 sysroot companion bundles (libuuid, ALSA, XCB) onto the
/// managed GNU/Linux toolchain environment; any miss is logged, never fatal.
pub(super) async fn apply_gnu_sysroot_overlays(
    paths: &crate::core::SoldrPaths,
    target_triple: crate::core::TargetTriple,
    env: &mut Vec<(String, String)>,
    prep: &mut crate::blessed_build::BlessedPrep,
) {
    let base = target_triple.as_str();
    let target_spec = crate::core::TargetSpec::Known(target_triple);
    // soldr#3771: the conda glibc 2.17 sysroot has no libuuid.
    match crate::fetch::libuuid_sysroot::ensure_libuuid_sysroot_normalized(paths, base).await {
        Ok(root) => crate::fetch::libuuid_sysroot::overlay_env(env, base, root.as_path()),
        Err(err) => eprintln!("soldr: managed libuuid unavailable for {base}: {err}"),
    }
    // Layer glibc-2.17 ALSA (libasound) and XCB (libxcb + xorgproto +
    // libXau + libXdmcp) so GUI/audio crates resolve pkg-config and linking
    // without host glibc leakage.
    match crate::fetch::alsa_sysroot::ensure_alsa_sysroot(paths, base).await {
        Ok(root) => {
            crate::fetch::alsa_sysroot::overlay_env(env, base, root.as_path());
            crate::blessed_build::prepend_pkg_config_path_for_target(
                prep,
                &target_spec,
                root.as_path(),
            );
        }
        Err(err) => eprintln!("soldr: managed alsa unavailable for {base}: {err}"),
    }
    match crate::fetch::xcb_sysroot::ensure_xcb_sysroot(paths, base).await {
        Ok(root) => {
            crate::fetch::xcb_sysroot::overlay_env(env, base, root.as_path());
            crate::blessed_build::prepend_pkg_config_path_for_target(
                prep,
                &target_spec,
                root.as_path(),
            );
        }
        Err(err) => eprintln!("soldr: managed xcb unavailable for {base}: {err}"),
    }
}
