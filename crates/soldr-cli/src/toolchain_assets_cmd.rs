//! `soldr toolchain assets` / `soldr toolchain materialize`
//! (forge-ci/gh-runner#972): list and install the catalogued toolchain
//! assets a host fetches, for a read-only `SOLDR_TOOLCHAIN_LOWER` image.

use std::path::Path;

use crate::core::SoldrError;
use crate::fetch::toolchain_assets::{self, AssetSpec};

fn plain_line(spec: &AssetSpec) -> String {
    format!(
        "{} {} {} {}",
        spec.asset,
        spec.version,
        spec.target.as_deref().unwrap_or("-"),
        spec.install_rel_path
    )
}

pub(crate) fn run_assets(
    json: bool,
    host: &str,
    targets: &[String],
    all_targets: bool,
) -> Result<i32, SoldrError> {
    let assets = toolchain_assets::enumerate(host, targets, all_targets)?;
    if json {
        let payload = serde_json::json!({ "schema_version": 1, "host": host, "assets": assets });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload)
                .map_err(|e| SoldrError::Other(format!("toolchain assets JSON: {e}")))?
        );
    } else {
        for spec in &assets {
            println!("{}", plain_line(spec));
        }
    }
    Ok(0)
}

pub(crate) async fn run_materialize(
    root: &Path,
    assets_file: Option<&Path>,
    json: bool,
    host: &str,
    targets: &[String],
    all_targets: bool,
) -> Result<i32, SoldrError> {
    let specs = match assets_file {
        Some(file) => {
            let everything = toolchain_assets::enumerate(host, &[], true)?;
            let body = std::fs::read_to_string(file)?;
            toolchain_assets::select_from_file(&everything, &body)?
        }
        None => toolchain_assets::enumerate(host, targets, all_targets)?,
    };
    let installed = toolchain_assets::materialize(root, &specs).await?;
    if json {
        let payload = serde_json::json!({
            "schema_version": 1,
            "root": root,
            "installed": installed,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload)
                .map_err(|e| SoldrError::Other(format!("toolchain materialize JSON: {e}")))?
        );
    } else {
        for item in &installed {
            println!(
                "installed {} {} -> {}",
                item.asset, item.version, item.install_rel_path
            );
        }
    }
    Ok(0)
}
