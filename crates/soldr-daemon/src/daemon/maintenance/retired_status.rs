//! Retired embedded-store usage and reclamation in daemon maintenance.

use std::time::SystemTime;

use crate::core::SoldrPaths;

use super::{
    ComponentOutcome, MaintenanceContext, MaintenanceKind, MaintenanceStatus, FULL_STALE_AGE,
    PRESSURE_STALE_AGE,
};

/// Reclaim retired embedded stores and legacy identity roots, when the plan
/// calls for it.
pub(super) fn legacy_zccache_outcome(
    paths: &SoldrPaths,
    kind: MaintenanceKind,
    now: SystemTime,
    policy_actions: &[crate::cache_lib::gc_policy::EvictionAction],
) -> Option<ComponentOutcome> {
    let action = policy_actions.iter().find(|action| {
        action.category_id == crate::cache_lib::gc_policy::GcCategoryId::LegacyZccache
    })?;
    let default_age = if kind == MaintenanceKind::Full {
        FULL_STALE_AGE
    } else {
        PRESSURE_STALE_AGE
    };
    let legacy = crate::zccache_embedded::sweep_legacy_cache_roots(
        paths,
        now,
        action.older_than.unwrap_or(default_age),
    );
    Some(ComponentOutcome {
        items_removed: legacy.removed as u64,
        bytes_reclaimed: legacy.bytes_reclaimed,
        error: (legacy.failed > 0).then(|| format!("{} legacy roots retained", legacy.failed)),
    })
}

/// Read-only; no maintenance lease is needed.
pub(super) fn measure_retired(context: &MaintenanceContext, status: &mut MaintenanceStatus) {
    let embedded_root = crate::zccache_embedded::embedded_cache_root(&context.paths);
    let current = embedded_root.join(zccache::core::config::versioned_subdir());
    let mut usage = crate::zccache_embedded::RetiredStoresUsage::default();
    let daemon_state = context.paths.cache.join("zccache/daemon-state");
    if let Ok(entries) = std::fs::read_dir(daemon_state) {
        for entry in entries.flatten() {
            let path = entry.path();
            if entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with("embedded-v1"))
                && entry.file_type().is_ok_and(|kind| kind.is_dir())
                && crate::cache_lib::path_safety::validate_owned_directory(
                    &context.paths.root,
                    &path,
                )
                .is_ok()
            {
                let retired = crate::zccache_embedded::measure_retired_stores(&path, &current);
                usage.stores = usage.stores.saturating_add(retired.stores);
                usage.bytes = usage.bytes.saturating_add(retired.bytes);
            }
        }
    }
    status.retired_store_bytes = Some(usage.bytes);
    status.retired_store_count = Some(usage.stores);
}
