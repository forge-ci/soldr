//! `soldr toolchain resolve [--json] [--channel <CHANNEL>] [--offline]`
//! (soldr#5422).
//!
//! Resolves and reports the effective Rust channel, Dylint nightly, Dylint
//! version, Dylint bundles, resolution source, and effective channel mode.

use std::io::Write;
use std::path::Path;

use serde::Serialize;

use crate::core::{ResolvedToolchain, SoldrError};

const SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ToolchainResolveOutput {
    pub schema_version: u32,
    #[serde(flatten)]
    pub resolved: ResolvedToolchain,
}

/// Entry point for `soldr toolchain resolve`.
pub(crate) async fn run_toolchain_resolve(
    json: bool,
    channel: Option<String>,
    offline: bool,
) -> Result<i32, SoldrError> {
    let cwd = std::env::current_dir()?;
    run_toolchain_resolve_in(
        &cwd,
        json,
        channel.as_deref(),
        offline,
        &mut std::io::stdout(),
    )
    .await
}

pub(crate) async fn run_toolchain_resolve_in(
    workspace_root: &Path,
    json: bool,
    channel: Option<&str>,
    offline: bool,
    out: &mut dyn Write,
) -> Result<i32, SoldrError> {
    let resolved =
        crate::toolchain_floating::resolve_workspace_toolchain(workspace_root, channel, offline)
            .await?;
    render_resolve_output(&resolved, json, out)?;
    Ok(0)
}

pub(crate) fn render_resolve_output(
    resolved: &ResolvedToolchain,
    json: bool,
    out: &mut dyn Write,
) -> Result<(), SoldrError> {
    if json {
        let payload = ToolchainResolveOutput {
            schema_version: SCHEMA_VERSION,
            resolved: resolved.clone(),
        };
        let encoded =
            serde_json::to_string_pretty(&payload).map_err(|source| SoldrError::JsonSerialize {
                context: "toolchain resolve output",
                source,
            })?;
        writeln!(out, "{encoded}")?;
        out.flush()?;
        return Ok(());
    }

    writeln!(out, "channel_mode: {}", resolved.channel_mode.as_str())?;
    writeln!(
        out,
        "conformance_mode: {}",
        resolved.conformance_mode.as_str()
    )?;
    writeln!(out, "requested_channel: {}", resolved.requested_channel)?;
    writeln!(out, "stable: {}", resolved.stable)?;
    writeln!(out, "nightly: {}", resolved.nightly)?;
    writeln!(out, "dylint_version: {}", resolved.dylint_version)?;
    if let Some(bundle) = resolved.resolved_dylint_bundle.as_ref() {
        writeln!(out, "dylint_bundle: {bundle}")?;
    }
    let bundles = resolved
        .dylint_bundles
        .iter()
        .map(|b| b.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    writeln!(out, "dylint_bundles: {bundles}")?;
    writeln!(
        out,
        "resolution_source: {}",
        resolved.resolution_source.as_str()
    )?;
    if let Some(floor) = resolved.rust_toolchain_floor.as_deref() {
        writeln!(out, "rust_toolchain_floor: {floor}")?;
    }
    if let Some(policy) = resolved.policy_source.as_deref() {
        writeln!(out, "policy_source: {policy}")?;
    }
    if let Some(advisory) = resolved.dylint_advisory.as_deref() {
        writeln!(out, "advisory: {advisory}")?;
    }
    if let Some(warning) = resolved.unblessed_warning.as_ref() {
        writeln!(out, "unblessed_warning: {}", warning.message)?;
    }
    out.flush()?;
    Ok(())
}

#[cfg(test)]
#[path = "toolchain_resolve_cmd_tests.rs"]
mod tests;
