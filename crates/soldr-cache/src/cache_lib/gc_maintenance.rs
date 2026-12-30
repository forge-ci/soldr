//! Daemon-only scan. Interactive reports still measure and explain skipped rows.

use super::{
    current_unix_seconds, effective_age_seconds, evaluate_target_eligibility,
    in_linked_git_worktree, order_candidates, snapshot_registry, GcCandidate, GcOptions,
    RegistryError,
};
use crate::cache_lib::dir_footprint::measure_yielding;
use std::path::Path;

/// Release the registry handle before sizing. `None` means a build or shutdown
/// interrupted the scan and no candidate from this pass should be deleted.
pub fn scan_candidates_yielding(
    db_path: &Path,
    options: &GcOptions,
    stop: &dyn Fn() -> bool,
) -> Result<Option<Vec<GcCandidate>>, RegistryError> {
    if stop() {
        return Ok(None);
    }
    let snapshot = snapshot_registry(db_path)?;
    let now = current_unix_seconds()?;
    let mut candidates = Vec::new();
    for row in snapshot.rows {
        if stop() {
            return Ok(None);
        }
        let age = effective_age_seconds(&row.path, row.last_used, now);
        if age < 0 || (age as u64) < options.older_than_seconds {
            continue;
        }
        let Some((size, _)) = measure_yielding(&row.path, stop) else {
            return Ok(None);
        };
        if evaluate_target_eligibility(&row.path, age, size, options, now).is_ok() {
            candidates.push(GcCandidate {
                in_worktree: in_linked_git_worktree(&row.path),
                path: row.path,
                size_bytes: size,
                age_seconds: age,
                eligible: true,
                skip_reason: None,
                reason: None,
            });
        }
    }
    order_candidates(&mut candidates);
    Ok(Some(candidates))
}
