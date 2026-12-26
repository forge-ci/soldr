//! `soldr toolchain sync [--check] [--channel <CHANNEL>] [--bump-msrv]
//! [--offline] [--json]` (soldr#5422).
//!
//! Compares and updates the concrete toolchain floor in `rust-toolchain.toml`
//! (plus optional root `Cargo.toml` `rust-version` when `--bump-msrv` is set,
//! and any local `dylints/*` `rust-toolchain.toml` / `Cargo.toml` Dylint pins)
//! while preserving comments and formatting via `toml_edit`.

use std::io::Write;
use std::path::Path;

use serde::Serialize;
use toml_edit::{value, DocumentMut, Item, TableLike};

use crate::core::{ResolutionSource, ResolvedToolchain, SoldrError};

const SCHEMA_VERSION: u32 = 1;

/// Whether `soldr toolchain sync` checks for drift only or writes updates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SyncMode {
    Apply,
    Check,
}

/// Output format for `soldr toolchain sync`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SyncOutputFormat {
    Human,
    Json,
}

/// CLI flags for `soldr toolchain sync`.
#[derive(Debug, Clone)]
pub(crate) struct ToolchainSyncArgs {
    pub mode: SyncMode,
    pub channel: Option<String>,
    pub bump_msrv: bool,
    pub offline: bool,
    pub format: SyncOutputFormat,
}

impl ToolchainSyncArgs {
    pub(crate) fn new(
        mode: SyncMode,
        channel: Option<String>,
        bump_msrv: bool,
        offline: bool,
        format: SyncOutputFormat,
    ) -> Self {
        Self {
            mode,
            channel,
            bump_msrv,
            offline,
            format,
        }
    }
}

/// One detected or applied concrete floor drift item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct SyncChange {
    pub path: String,
    pub field: String,
    pub current: Option<String>,
    pub target: String,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ToolchainSyncOutput {
    pub schema_version: u32,
    pub check: bool,
    pub in_sync: bool,
    pub updated: bool,
    pub resolved_rust_channel: String,
    pub nightly: String,
    pub dylint_version: String,
    pub resolved_dylint_bundle: Option<String>,
    pub resolution_source: ResolutionSource,
    pub changes: Vec<SyncChange>,
}

/// Entry point for `soldr toolchain sync`.
pub(crate) async fn run_toolchain_sync(args: ToolchainSyncArgs) -> Result<i32, SoldrError> {
    let cwd = std::env::current_dir()?;
    run_toolchain_sync_in(&cwd, &args, &mut std::io::stdout()).await
}

pub(crate) async fn run_toolchain_sync_in(
    workspace_root: &Path,
    args: &ToolchainSyncArgs,
    out: &mut dyn Write,
) -> Result<i32, SoldrError> {
    let resolved = crate::toolchain_floating::resolve_workspace_toolchain(
        workspace_root,
        args.channel.as_deref(),
        args.offline,
    )
    .await?;
    let check = args.mode == SyncMode::Check;
    let changes = sync_workspace_files(workspace_root, &resolved, args.bump_msrv, check)?;
    let in_sync = changes.is_empty();
    let updated = !check && !changes.is_empty();

    let output = ToolchainSyncOutput {
        schema_version: SCHEMA_VERSION,
        check,
        in_sync,
        updated,
        resolved_rust_channel: resolved.resolved_rust_channel.clone(),
        nightly: resolved.nightly.clone(),
        dylint_version: resolved.dylint_version.clone(),
        resolved_dylint_bundle: resolved
            .resolved_dylint_bundle
            .as_ref()
            .map(|b| b.as_str().to_string()),
        resolution_source: resolved.resolution_source,
        changes,
    };

    render_sync_output(&output, args.format == SyncOutputFormat::Json, out)?;
    Ok(if check && !output.in_sync { 1 } else { 0 })
}

/// Compare (and, when `!check`, update) concrete floor files on disk.
pub(crate) fn sync_workspace_files(
    workspace_root: &Path,
    resolved: &ResolvedToolchain,
    bump_msrv: bool,
    check: bool,
) -> Result<Vec<SyncChange>, SoldrError> {
    let mut changes = Vec::new();

    sync_rust_toolchain_toml(
        workspace_root,
        &workspace_root.join("rust-toolchain.toml"),
        &resolved.resolved_rust_channel,
        check,
        &mut changes,
    )?;

    if bump_msrv {
        if let Some(msrv) = resolved.msrv_train.as_deref() {
            sync_cargo_msrv(
                workspace_root,
                &workspace_root.join("Cargo.toml"),
                msrv,
                check,
                &mut changes,
            )?;
        }
    }

    for lib_dir in crate::dylint_libraries::library_directories(workspace_root)? {
        if !lib_dir.is_dir() {
            continue;
        }
        let lib_tc = lib_dir.join("rust-toolchain.toml");
        if lib_tc.is_file() {
            sync_rust_toolchain_toml(
                workspace_root,
                &lib_tc,
                &resolved.nightly,
                check,
                &mut changes,
            )?;
        }
        let lib_cargo = lib_dir.join("Cargo.toml");
        if lib_cargo.is_file() {
            sync_dylint_library_deps(
                workspace_root,
                &lib_cargo,
                &resolved.dylint_version,
                check,
                &mut changes,
            )?;
        }
    }

    Ok(changes)
}

fn sync_rust_toolchain_toml(
    workspace_root: &Path,
    path: &Path,
    target_channel: &str,
    check: bool,
    changes: &mut Vec<SyncChange>,
) -> Result<(), SoldrError> {
    let rel = relative_display(workspace_root, path);
    if !path.is_file() {
        changes.push(SyncChange {
            path: rel,
            field: "toolchain.channel".into(),
            current: None,
            target: target_channel.to_string(),
        });
        if !check {
            let content = format!("[toolchain]\nchannel = \"{target_channel}\"\n");
            std::fs::write(path, content)?;
        }
        return Ok(());
    }

    let text = std::fs::read_to_string(path).map_err(|source| SoldrError::ManifestRead {
        kind: "rust-toolchain.toml",
        path: path.to_path_buf(),
        source,
    })?;
    let mut doc: DocumentMut =
        text.parse()
            .map_err(|err: toml_edit::TomlError| SoldrError::ManifestParse {
                kind: "rust-toolchain.toml",
                path: path.to_path_buf(),
                detail: err.to_string(),
            })?;

    let current = doc
        .get("toolchain")
        .and_then(Item::as_table_like)
        .and_then(|t| t.get("channel"))
        .and_then(Item::as_str)
        .map(str::to_string);

    if current.as_deref() == Some(target_channel) {
        return Ok(());
    }

    changes.push(SyncChange {
        path: rel,
        field: "toolchain.channel".into(),
        current,
        target: target_channel.to_string(),
    });

    if !check {
        if doc.get("toolchain").and_then(Item::as_table_like).is_none() {
            doc["toolchain"] = toml_edit::table();
        }
        doc["toolchain"]["channel"] = value(target_channel);
        std::fs::write(path, doc.to_string())?;
    }
    Ok(())
}

fn sync_cargo_msrv(
    workspace_root: &Path,
    path: &Path,
    target_msrv: &str,
    check: bool,
    changes: &mut Vec<SyncChange>,
) -> Result<(), SoldrError> {
    if !path.is_file() {
        return Ok(());
    }
    let text = std::fs::read_to_string(path).map_err(|source| SoldrError::ManifestRead {
        kind: "Cargo.toml",
        path: path.to_path_buf(),
        source,
    })?;
    let mut doc: DocumentMut =
        text.parse()
            .map_err(|err: toml_edit::TomlError| SoldrError::ManifestParse {
                kind: "Cargo.toml",
                path: path.to_path_buf(),
                detail: err.to_string(),
            })?;

    let (field, current) = if let Some(val) = doc
        .get("workspace")
        .and_then(Item::as_table_like)
        .and_then(|w| w.get("package"))
        .and_then(Item::as_table_like)
        .and_then(|p| p.get("rust-version"))
        .and_then(Item::as_str)
    {
        ("workspace.package.rust-version", Some(val.to_string()))
    } else if let Some(val) = doc
        .get("package")
        .and_then(Item::as_table_like)
        .and_then(|p| p.get("rust-version"))
        .and_then(Item::as_str)
    {
        ("package.rust-version", Some(val.to_string()))
    } else {
        return Ok(());
    };

    if current.as_deref() == Some(target_msrv) {
        return Ok(());
    }

    changes.push(SyncChange {
        path: relative_display(workspace_root, path),
        field: field.into(),
        current,
        target: target_msrv.to_string(),
    });

    if !check {
        if field == "workspace.package.rust-version" {
            doc["workspace"]["package"]["rust-version"] = value(target_msrv);
        } else {
            doc["package"]["rust-version"] = value(target_msrv);
        }
        std::fs::write(path, doc.to_string())?;
    }
    Ok(())
}

fn sync_dylint_library_deps(
    workspace_root: &Path,
    path: &Path,
    dylint_version: &str,
    check: bool,
    changes: &mut Vec<SyncChange>,
) -> Result<(), SoldrError> {
    let text = std::fs::read_to_string(path).map_err(|source| SoldrError::ManifestRead {
        kind: "Cargo.toml",
        path: path.to_path_buf(),
        source,
    })?;
    let mut doc: DocumentMut =
        text.parse()
            .map_err(|err: toml_edit::TomlError| SoldrError::ManifestParse {
                kind: "Cargo.toml",
                path: path.to_path_buf(),
                detail: err.to_string(),
            })?;

    let target_req = format!("={dylint_version}");
    let rel = relative_display(workspace_root, path);
    let mut dirty = false;

    for (section, dep_name) in [
        ("dependencies", "dylint_linting"),
        ("dev-dependencies", "dylint_testing"),
        ("dependencies", "dylint_testing"),
    ] {
        let Some(table) = doc.get_mut(section).and_then(Item::as_table_like_mut) else {
            continue;
        };
        let Some(item) = table.get_mut(dep_name) else {
            continue;
        };
        let current = extract_dep_version(item);
        if current.as_deref() == Some(target_req.as_str()) {
            continue;
        }
        changes.push(SyncChange {
            path: rel.clone(),
            field: format!("{section}.{dep_name}"),
            current,
            target: target_req.clone(),
        });
        if !check {
            update_dep_version(item, &target_req);
            dirty = true;
        }
    }

    if dirty {
        std::fs::write(path, doc.to_string())?;
    }
    Ok(())
}

fn extract_dep_version(item: &Item) -> Option<String> {
    if let Some(s) = item.as_str() {
        return Some(s.to_string());
    }
    item.as_table_like()
        .and_then(|t| t.get("version"))
        .and_then(Item::as_str)
        .map(str::to_string)
}

fn update_dep_version(item: &mut Item, target_req: &str) {
    if item.is_str() {
        *item = value(target_req);
    } else if let Some(table) = item.as_table_like_mut() {
        table.insert("version", value(target_req));
    }
}

fn render_sync_output(
    output: &ToolchainSyncOutput,
    json: bool,
    out: &mut dyn Write,
) -> Result<(), SoldrError> {
    if json {
        let encoded =
            serde_json::to_string_pretty(output).map_err(|source| SoldrError::JsonSerialize {
                context: "toolchain sync output",
                source,
            })?;
        writeln!(out, "{encoded}")?;
        out.flush()?;
        return Ok(());
    }

    if output.in_sync {
        writeln!(
            out,
            "soldr toolchain sync: in sync (rust={}, nightly={}, dylint={})",
            output.resolved_rust_channel, output.nightly, output.dylint_version
        )?;
    } else {
        let verb = if output.check { "drift" } else { "updated" };
        for change in &output.changes {
            let before = change.current.as_deref().unwrap_or("<missing>");
            writeln!(
                out,
                "soldr toolchain sync ({verb}): {} [{}] {} -> {}",
                change.path, change.field, before, change.target
            )?;
        }
    }
    out.flush()?;
    Ok(())
}

fn relative_display(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

#[cfg(test)]
#[path = "toolchain_sync_cmd_tests.rs"]
mod tests;
