//! Publication of the prepared Dylint toolchain marker.

use std::path::{Path, PathBuf};

use super::{DylintToolchainPlan, PREPARE_MARKER_SCHEMA};
use crate::core::{SoldrError, SoldrPaths};

/// `<soldr_root>/dylint/prepared/<PREPARE_MARKER_SCHEMA>/<sanitized version>.identity`
pub(super) fn prepared_marker_path(base_dir: &Path, version: &str) -> PathBuf {
    base_dir
        .join("dylint")
        .join("prepared")
        .join(PREPARE_MARKER_SCHEMA)
        .join(format!("{}.identity", sanitize_marker_key(version)))
}

/// Replace any character that is not filesystem-safe across every
/// soldr-supported host with `_`. `version` is normally a plain
/// `major.minor` string, but this also tolerates an explicit channel
/// string being threaded through in the future without risking path
/// traversal or reserved-character issues on Windows.
pub(super) fn sanitize_marker_key(value: &str) -> String {
    value
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Production entry point for persisting the warm-path marker after a
/// successful cold-path prepare. Best-effort by contract — callers must
/// not fail the run on a write error, only log it.
pub(super) fn write_prepared_marker(
    version: &str,
    plan: &DylintToolchainPlan,
    preserve_existing: bool,
) -> Result<(), SoldrError> {
    let base_dir = SoldrPaths::new()?.root;
    write_prepared_marker_at(&base_dir, version, plan, preserve_existing)
}

pub(super) fn write_prepared_marker_at(
    base_dir: &Path,
    version: &str,
    plan: &DylintToolchainPlan,
    preserve_existing: bool,
) -> Result<(), SoldrError> {
    use std::io::Write as _;

    let path = prepared_marker_path(base_dir, version);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let contents = format!("{}\n", plan.cache_identity());
    if preserve_existing {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
        {
            Ok(mut file) => file.write_all(contents.as_bytes())?,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
    } else {
        std::fs::write(path, contents)?;
    }
    Ok(())
}
