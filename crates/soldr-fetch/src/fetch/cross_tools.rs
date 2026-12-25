//! Host programs that stand in for Windows and macOS build tools on Linux
//! (soldr#5299): Wine's `widl` for `midl.exe`, and libdmg-hfsplus with
//! `mkfs.hfsplus` for `hdiutil`.
//!
//! Both bundles hold x86_64 glibc programs. They are fetched only when a
//! caller asks for them, never as part of preparing a target.

use std::path::PathBuf;

use super::catalogue_linux_host::{current_host_fitness, GNU_BUNDLE_HOST};
use super::syslib_common::ensure_syslib_bundle;
use crate::core::{SoldrError, SoldrPaths};

pub const WIDL_VERSION: &str = "13.0.0";
pub const DMG_TOOLS_VERSION: &str = "20261207-fa1f1561";

const SLUG: &str = "linux-x64-gnu";

/// The `widl` program. It finds the IDL files of its own bundle
/// (`unknwn.idl`, ...) relative to itself, so it needs no `-I`.
pub async fn ensure_widl(paths: &SoldrPaths) -> Result<PathBuf, SoldrError> {
    let bin = ensure_bin(paths, "widl", WIDL_VERSION).await?;
    Ok(bin.join("widl"))
}

/// The directory with `mkfs.hfsplus`, `hfsplus` and `dmg`.
pub async fn ensure_dmg_tools(paths: &SoldrPaths) -> Result<PathBuf, SoldrError> {
    ensure_bin(paths, "libdmg-hfsplus", DMG_TOOLS_VERSION).await
}

async fn ensure_bin(paths: &SoldrPaths, tool: &str, version: &str) -> Result<PathBuf, SoldrError> {
    if !current_host_fitness(GNU_BUNDLE_HOST).is_runnable() {
        return Err(SoldrError::UnsupportedPlatform(format!(
            "the catalogue `{tool}` programs run on {} hosts with glibc only",
            GNU_BUNDLE_HOST.host
        )));
    }
    let package = ensure_syslib_bundle(paths, tool, version, SLUG).await?;
    Ok(package.join("bin"))
}
