//! Filesystem readiness for the Dylint nightly toolchain.
//!
//! Kept separate from channel selection because this is a durable safety
//! boundary: a directory left by an interrupted manager operation must never
//! be accepted as a usable Dylint toolchain.

use std::path::{Path, PathBuf};

use crate::core::{SoldrError, TargetTriple};
use crate::toolchain_readiness::{classify_toolchain_dir, ToolchainReadiness};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DylintToolchainReadiness {
    Missing,
    Ready {
        qualified: String,
        directory: PathBuf,
    },
    Partial {
        qualified: String,
        directory: PathBuf,
        missing: Vec<&'static str>,
    },
}

/// Filesystem-only readiness probe for the Dylint nightly. A directory alone
/// is not evidence of a usable toolchain: both the channel manifest and the
/// compiler binary must be present.
pub(crate) fn dylint_toolchain_readiness_at(
    manager_home: &Path,
    channel: &str,
) -> DylintToolchainReadiness {
    let toolchains_dir = manager_home.join("toolchains");
    let mut candidates = Vec::new();
    let exact = toolchains_dir.join(channel);
    if exact.is_dir() {
        candidates.push(exact);
    }
    if let Ok(triple) = TargetTriple::host() {
        let host = toolchains_dir.join(format!("{channel}-{}", triple.triple()));
        if host.is_dir() && !candidates.contains(&host) {
            candidates.push(host);
        }
    }
    let Ok(entries) = std::fs::read_dir(&toolchains_dir) else {
        return DylintToolchainReadiness::Missing;
    };
    let prefix = format!("{channel}-");
    for entry in entries.filter_map(Result::ok) {
        let directory = entry.path();
        if entry.file_name().to_string_lossy().starts_with(&prefix)
            && directory.is_dir()
            && !candidates.contains(&directory)
        {
            candidates.push(directory);
        }
    }
    let Some(directory) = candidates.into_iter().next() else {
        return DylintToolchainReadiness::Missing;
    };
    let qualified = directory
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(channel)
        .to_string();
    match classify_toolchain_dir(&directory) {
        ToolchainReadiness::Ready => DylintToolchainReadiness::Ready {
            qualified,
            directory,
        },
        ToolchainReadiness::Partial(missing) => DylintToolchainReadiness::Partial {
            qualified,
            directory,
            missing: missing.paths(),
        },
        // The candidate was selected only after `is_dir`; a deletion race is
        // indistinguishable from no installed selected toolchain and must not
        // be reclassified as ready.
        ToolchainReadiness::Missing => DylintToolchainReadiness::Missing,
    }
}

pub(crate) fn ensure_dylint_toolchain_ready_at<F>(
    manager_home: &Path,
    channel: &str,
    install: F,
) -> Result<(), SoldrError>
where
    F: FnOnce() -> Result<i32, SoldrError>,
{
    match dylint_toolchain_readiness_at(manager_home, channel) {
        DylintToolchainReadiness::Ready { .. } => Ok(()),
        DylintToolchainReadiness::Partial {
            qualified,
            directory,
            missing,
        } => Err(partial_dylint_toolchain_error(
            &qualified, &directory, &missing,
        )),
        DylintToolchainReadiness::Missing => {
            let code = install()?;
            if code != 0 {
                return Err(SoldrError::Other(format!(
                    "manager failed to install {channel} (exit {code})"
                )));
            }
            match dylint_toolchain_readiness_at(manager_home, channel) {
                DylintToolchainReadiness::Ready { .. } => Ok(()),
                DylintToolchainReadiness::Partial {
                    qualified,
                    directory,
                    missing,
                } => Err(partial_dylint_toolchain_error(&qualified, &directory, &missing)),
                DylintToolchainReadiness::Missing => Err(SoldrError::Other(format!(
                    "manager reported successful installation of {channel}, but no toolchain directory was created"
                ))),
            }
        }
    }
}

pub(crate) fn partial_dylint_toolchain_error(
    qualified: &str,
    directory: &Path,
    missing: &[&str],
) -> SoldrError {
    let manager = ["rust", "up"].concat();
    SoldrError::Other(format!(
        "Dylint toolchain {qualified} is partial at {}: missing {}. Do not add components to this incomplete toolchain. Run `soldr {manager} toolchain uninstall {qualified}` then rerun `soldr dylint`. If the manager cannot remove it, remove the exact directory `{}` and rerun `soldr dylint`.",
        directory.display(),
        missing.join(", "),
        directory.display(),
    ))
}

/// Fast-path check against rustup's on-disk `lib/rustlib/components` manifest
/// AND each component's on-disk payload, skipping `rustup component` calls when
/// every required Dylint component is genuinely installed (soldr#4519, #4687).
pub(crate) fn required_components_ready_on_disk(
    manager_home: &Path,
    channel: &str,
    required: &[&str],
) -> bool {
    required_components_ready_on_disk_for_host(
        manager_home,
        channel,
        crate::pyo3_detect::host_triple(),
        required,
    )
}

pub(crate) fn required_components_ready_on_disk_for_host(
    manager_home: &Path,
    channel: &str,
    host: &str,
    required: &[&str],
) -> bool {
    let DylintToolchainReadiness::Ready { directory, .. } =
        dylint_toolchain_readiness_at(manager_home, channel)
    else {
        return false;
    };
    required.iter().all(|component| {
        crate::core::scope::toolchain_manifest_has_component(&directory, component)
            && crate::core::scope::component_payload_present(&directory, host, component)
    })
}

/// Ensure every component in `required` is installed AND has its on-disk
/// payload present for `host` under `manager_home` (soldr#4687).
///
/// Must be called under the per-`RUSTUP_HOME` Dylint rustup lock.
/// - If a component's payload is missing from a stamped read-only lower
///   toolchain, fails fast with [`SoldrError::ToolchainLowerReadOnly`].
/// - If `lib/rustlib/components` already claims the component is installed on a
///   writable toolchain while its payload is missing (the poisoned/raced state),
///   invokes `remove_component` before `add_component`, then re-verifies the
///   payload before returning `Ok(())`.
pub(crate) fn ensure_dylint_components_ready_at(
    manager_home: &Path,
    channel: &str,
    host: &str,
    required: &[&str],
    remove_component: &mut dyn FnMut(&str) -> Result<i32, SoldrError>,
    add_component: &mut dyn FnMut(&str) -> Result<i32, SoldrError>,
) -> Result<(), SoldrError> {
    let directory = match dylint_toolchain_readiness_at(manager_home, channel) {
        DylintToolchainReadiness::Ready { directory, .. } => directory,
        DylintToolchainReadiness::Partial {
            qualified,
            directory,
            missing,
        } => {
            return Err(partial_dylint_toolchain_error(
                &qualified, &directory, &missing,
            ))
        }
        DylintToolchainReadiness::Missing => {
            return Err(SoldrError::Other(format!(
                "Dylint toolchain {channel} is missing under {}",
                manager_home.display()
            )))
        }
    };
    let is_stamped_lower = directory
        .join(crate::core::scope::LOWER_TOOLCHAIN_STAMP)
        .is_file();

    for component in required {
        let manifest_present =
            crate::core::scope::toolchain_manifest_has_component(&directory, component);
        let payload_present =
            crate::core::scope::component_payload_present(&directory, host, component);
        if manifest_present && payload_present {
            continue;
        }
        if is_stamped_lower {
            let lower = crate::core::toolchain_lower()
                .unwrap_or_else(|| {
                    std::fs::canonicalize(&directory).unwrap_or_else(|_| directory.clone())
                })
                .display()
                .to_string();
            return Err(SoldrError::ToolchainLowerReadOnly(
                crate::core::ReadOnlyLowerError {
                    what: format!("component {component}"),
                    channel: channel.to_string(),
                    lower,
                },
            ));
        }
        if !payload_present && manifest_present {
            if !crate::core::quiet::diagnostics_suppressed() {
                eprintln!(
                    "soldr: Dylint toolchain {channel} lists {component} in lib/rustlib/components \
                     but its payload is missing; removing and reinstalling {component} (soldr#4687)"
                );
            }
            // A failed removal is non-fatal (the component may already be half-gone);
            // still propagate hard errors like the install tripwire.
            let _ = remove_component(component)?;
        }
        let code = add_component(component)?;
        if code != 0 {
            return Err(SoldrError::Other(format!(
                "rustup failed to add {component} to {channel} (exit {code}). If rustup output above says `detected conflict`, run `soldr rustup toolchain uninstall {channel}` then rerun `soldr dylint`."
            )));
        }
        if !crate::core::scope::component_payload_present(&directory, host, component) {
            return Err(SoldrError::Other(format!(
                "rustup reported success adding {component} to {channel}, but its on-disk payload \
                 is still missing under {}",
                directory.display()
            )));
        }
    }
    Ok(())
}
