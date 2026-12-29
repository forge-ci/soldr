//! Pressure-threshold evaluation and interval scheduling for daemon maintenance.

use std::time::SystemTime;

use crate::core::SoldrPaths;

use super::{MaintenanceKind, FULL_INTERVAL, PRESSURE_INTERVAL};

pub(super) fn root_below_pressure_threshold(
    paths: &SoldrPaths,
    free_bytes: Option<u64>,
    capacity_bytes: Option<u64>,
) -> bool {
    let Ok(config) = paths.load_config() else {
        return false;
    };
    let is_btrfs = soldr_platform::fs::page_cache::is_btrfs_path(&paths.root);
    let effective_free = free_bytes.map(|free| {
        if is_btrfs {
            // soldr#5833 (Adv-6.12): apply conservative 3/4 headroom on Btrfs
            // so pressure GC triggers before DUP metadata chunk exhaustion.
            free.saturating_mul(3) / 4
        } else {
            free
        }
    });
    config.auto_gc.enabled
        && effective_free.is_some_and(|free| {
            free < crate::cache_lib::auto_gc::free_space_thresholds(&config.auto_gc, capacity_bytes)
                .0
        })
}

pub fn due_kind(
    last_full: Option<SystemTime>,
    last_pressure: Option<SystemTime>,
    now: SystemTime,
) -> Option<MaintenanceKind> {
    let full_due = last_full
        .is_none_or(|last| now.duration_since(last).unwrap_or(FULL_INTERVAL) >= FULL_INTERVAL);
    if full_due {
        return Some(MaintenanceKind::Full);
    }
    let pressure_due = last_pressure.is_none_or(|last| {
        now.duration_since(last).unwrap_or(PRESSURE_INTERVAL) >= PRESSURE_INTERVAL
    });
    pressure_due.then_some(MaintenanceKind::Pressure)
}
