//! Workspace-scoped `-Zallow-features=` injection (soldr#4777).
//!
//! A workspace that runs on a pinned nightly still forbids `#![feature(...)]`
//! in its own crates by declaring
//!
//! ```toml
//! [workspace.metadata.soldr]
//! allow_features = []          # the unstable features members may enable
//! ```
//!
//! The flag cannot go in `RUSTFLAGS` or Cargo's `-Z allow-features`: both reach
//! every crate in the graph, and real dependencies enable nightly features
//! behind version probes (`rustls` `read_buf`, `slotmap` `doc_cfg`) while
//! Dylint libraries need `rustc_private`. So the rustc wrapper adds it per
//! unit, and only to units Cargo marks `CARGO_PRIMARY_PACKAGE` whose nearest
//! `[workspace]` ancestor is the declaring one. A nested workspace (such as
//! `dylints/soldr_dylints`) or an excluded vendored crate has its own
//! `[workspace]` table and is never touched.
//!
//! A declaration is an opt-in to nightly-only `-Z` syntax: a stable compiler
//! rejects the flag loudly rather than silently allowing features.

use std::path::{Path, PathBuf};

const PRIMARY_PACKAGE_ENV: &str = "CARGO_PRIMARY_PACKAGE";
const MANIFEST_DIR_ENV: &str = "CARGO_MANIFEST_DIR";

/// The `-Zallow-features=` argument for a unit, if one applies.
pub(crate) fn flag_for_unit(primary_package: bool, manifest_dir: Option<&Path>) -> Option<String> {
    if !primary_package {
        return None;
    }
    let features = declared_for(manifest_dir?)?;
    Some(format!("-Zallow-features={}", features.join(",")))
}

/// The current unit's flag, read from the environment Cargo gives rustc.
pub(crate) fn flag_for_current_unit() -> Option<String> {
    let primary = crate::core::EnvKey::CargoPrimaryPackage.get_os().is_some();
    let manifest_dir = crate::core::EnvKey::CargoManifestDir
        .get_os()
        .map(PathBuf::from);
    flag_for_unit(primary, manifest_dir.as_deref())
}

/// Insert the flag after the compiler path unless the unit already passes one.
pub(crate) fn inject(args: &[String], flag: Option<String>) -> Vec<String> {
    let mut out = args.to_vec();
    let Some(flag) = flag else {
        return out;
    };
    let present = args
        .iter()
        .any(|arg| arg.starts_with("-Zallow-features") || arg.starts_with("allow-features="));
    if !present && out.len() >= 2 {
        out.insert(2, flag);
    }
    out
}

/// `allow_features` from the nearest `[workspace]` ancestor of `manifest_dir`.
fn declared_for(manifest_dir: &Path) -> Option<Vec<String>> {
    for dir in manifest_dir.ancestors() {
        let manifest = dir.join("Cargo.toml");
        let Ok(body) = std::fs::read_to_string(&manifest) else {
            continue;
        };
        let Ok(parsed) = body.parse::<toml::Table>() else {
            return None;
        };
        let Some(workspace) = parsed.get("workspace") else {
            continue;
        };
        let list = workspace
            .get("metadata")?
            .get("soldr")?
            .get("allow_features")?
            .as_array()?;
        return list
            .iter()
            .map(|value| value.as_str().map(str::to_owned))
            .collect();
    }
    None
}

#[cfg(test)]
#[path = "allow_features_tests.rs"]
mod tests;
