//! One manifest-driven check of an installed rustup toolchain directory
//! (soldr#4840).
//!
//! rustup records what it installed in `lib/rustlib/`: `components` lists
//! each component, `manifest-<component>` lists that component's files, and
//! `multirust-config.toml` marks the install as complete. An interrupted or
//! concurrent install leaves those out of step with each other and with the
//! files on disk, while `rustup` still reports the toolchain as installed.
//! Every readiness predicate asks this module, so they cannot disagree.
//!
//! Those records are judged only where rustup's record system is in use:
//! a `components` file plus at least one `manifest-*` file or
//! `multirust-config.toml`. rustup writes a component's `components` line and
//! its manifest in one transaction, so a real install, however interrupted,
//! never has the list with no manifest at all. A custom or linked toolchain
//! without those records is checked for its compiler and channel manifest
//! only.

use std::path::Path;

use serde::Serialize;

/// rustup's per-toolchain metadata directory, relative to the toolchain.
const RUSTLIB: &str = "lib/rustlib";
/// The channel manifest rustup writes last on a successful install.
pub const CHANNEL_MANIFEST: &str = "lib/rustlib/multirust-channel-manifest.toml";
/// rustup's per-toolchain install record.
pub const INSTALL_CONFIG: &str = "lib/rustlib/multirust-config.toml";
/// Deep verification stops listing after this many defects.
const MAX_DEFECTS: usize = 50;

/// How much of the toolchain to check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerifyDepth {
    /// Binaries, config files, and one manifest per listed component: a few
    /// dozen `stat` calls. For hot paths.
    Shallow,
    /// Shallow, plus every `file:` and `dir:` entry of every manifest.
    Deep,
}

/// One thing wrong with a toolchain directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ToolchainDefect {
    /// A binary the installed components provide is absent.
    MissingBinary { path: String },
    /// A rustup metadata file is absent.
    MissingConfig { path: String },
    /// `components` lists a component that has no `manifest-<component>`.
    MissingManifest { component: String },
    /// A component's manifest lists a path that is absent.
    MissingPayload { component: String, path: String },
}

impl std::fmt::Display for ToolchainDefect {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingBinary { path } => write!(f, "missing binary {path}"),
            Self::MissingConfig { path } => write!(f, "missing {path}"),
            Self::MissingManifest { component } => {
                write!(f, "component {component} is listed but has no manifest")
            }
            Self::MissingPayload { component, path } => {
                write!(f, "component {component} is missing {path}")
            }
        }
    }
}

fn exe(name: &str) -> String {
    if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
        format!("bin/{name}.exe")
    } else {
        format!("bin/{name}")
    }
}

/// The component names `lib/rustlib/components` lists, or `None` when the
/// file does not exist (not a rustup-managed install).
#[must_use]
pub fn listed_components(toolchain_dir: &Path) -> Option<Vec<String>> {
    let text = std::fs::read_to_string(toolchain_dir.join(RUSTLIB).join("components")).ok()?;
    Some(
        text.lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect(),
    )
}

/// Paths (relative to the toolchain) that `component`'s manifest lists, or
/// `None` when it has no manifest. `component` is a `components` line.
#[must_use]
pub fn component_manifest_paths(toolchain_dir: &Path, component: &str) -> Option<Vec<String>> {
    let manifest = toolchain_dir
        .join(RUSTLIB)
        .join(format!("manifest-{component}"));
    let text = std::fs::read_to_string(manifest).ok()?;
    Some(
        text.lines()
            .filter_map(|line| {
                line.strip_prefix("file:")
                    .or_else(|| line.strip_prefix("dir:"))
            })
            .map(|path| path.trim().to_owned())
            .filter(|path| !path.is_empty())
            .collect(),
    )
}

/// Whether rustup's per-component records exist here at all (see the module
/// docs): the install config, or any component manifest.
fn uses_rustup_records(toolchain_dir: &Path) -> bool {
    toolchain_dir.join(INSTALL_CONFIG).is_file()
        || std::fs::read_dir(toolchain_dir.join(RUSTLIB)).is_ok_and(|entries| {
            entries
                .flatten()
                .any(|entry| entry.file_name().to_string_lossy().starts_with("manifest-"))
        })
}

/// Every defect of `toolchain_dir` at `depth`. Empty means the directory is a
/// complete install as far as that depth can tell; a directory that does not
/// exist has no defects (the caller decides what a missing toolchain means).
/// The host's standard library is not judged here: whether it is required
/// depends on the host the caller is building for.
#[must_use]
pub fn verify_toolchain_dir(toolchain_dir: &Path, depth: VerifyDepth) -> Vec<ToolchainDefect> {
    let mut defects = Vec::new();
    if !toolchain_dir.is_dir() {
        return defects;
    }
    let missing_file = |relative: &str| !toolchain_dir.join(relative).is_file();
    if missing_file(CHANNEL_MANIFEST) {
        defects.push(ToolchainDefect::MissingConfig {
            path: CHANNEL_MANIFEST.to_owned(),
        });
    }
    let rustc = exe("rustc");
    if missing_file(&rustc) {
        defects.push(ToolchainDefect::MissingBinary { path: rustc });
    }
    let Some(components) = listed_components(toolchain_dir) else {
        return defects;
    };
    if !uses_rustup_records(toolchain_dir) {
        return defects;
    }
    if missing_file(INSTALL_CONFIG) {
        defects.push(ToolchainDefect::MissingConfig {
            path: INSTALL_CONFIG.to_owned(),
        });
    }
    let cargo = exe("cargo");
    if components.iter().any(|name| name.starts_with("cargo-")) && missing_file(&cargo) {
        defects.push(ToolchainDefect::MissingBinary { path: cargo });
    }
    for component in &components {
        let Some(paths) = component_manifest_paths(toolchain_dir, component) else {
            defects.push(ToolchainDefect::MissingManifest {
                component: component.clone(),
            });
            continue;
        };
        if depth == VerifyDepth::Shallow {
            continue;
        }
        for path in paths {
            if defects.len() >= MAX_DEFECTS {
                return defects;
            }
            if !toolchain_dir.join(&path).exists() {
                defects.push(ToolchainDefect::MissingPayload {
                    component: component.clone(),
                    path,
                });
            }
        }
    }
    defects
}

/// Whether the files of `component` (a name such as `rustc-dev` or
/// `llvm-tools-preview`, with or without a host suffix) are all on disk,
/// judged from its manifest. `None` when no manifest for it exists, so the
/// caller can fall back to another check.
#[must_use]
pub fn component_payload_complete(toolchain_dir: &Path, component: &str) -> Option<bool> {
    let wanted = component.trim_end_matches("-preview");
    let matches = |line: &str| {
        [component, wanted].iter().any(|name| {
            line == *name
                || line
                    .strip_prefix(name)
                    .is_some_and(|rest| rest.starts_with('-'))
        })
    };
    let mut found = false;
    for line in listed_components(toolchain_dir)? {
        if !matches(&line) {
            continue;
        }
        let paths = component_manifest_paths(toolchain_dir, &line)?;
        found = true;
        if paths.iter().any(|path| !toolchain_dir.join(path).exists()) {
            return Some(false);
        }
    }
    found.then_some(true)
}

#[cfg(test)]
#[path = "toolchain_verify_tests.rs"]
mod tests;
