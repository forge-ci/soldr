//! Embedded artifact-budget configuration (split out of zccache_embedded.rs).

use std::num::NonZeroU64;
use std::path::Path;

use super::{DiskCacheLimits, EmbeddedDiskPolicy, EmbeddedServiceError};

/// Artifact-budget env names (upstream's are `pub(crate)`); the daemon spawn
/// allowlist forwards them by path (soldr#3503).
pub(crate) const CACHE_SIZE_BYTES_ENV: &str = "ZCCACHE_CACHE_SIZE_BYTES";
pub(crate) const CACHE_SIZE_PERCENT_ENV: &str = "ZCCACHE_CACHE_SIZE_PERCENT";

const GIB: u64 = 1024 * 1024 * 1024;
const DYNAMIC_MIN_BYTES: u64 = 40 * GIB;
const DYNAMIC_MAX_BYTES: u64 = 200 * GIB;
const DYNAMIC_BTRFS_MIN_BYTES: u64 = 20 * GIB;
const DYNAMIC_BTRFS_MAX_BYTES: u64 = 150 * GIB;
const MULTI_DAEMON_FLOOR_BYTES: u64 = 8 * GIB;

/// Positive, non-zero cache budget in bytes (soldr#5833, Adv-6.13).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct BudgetBytes(NonZeroU64);

impl BudgetBytes {
    #[must_use]
    pub(crate) fn saturating_new(bytes: u64) -> Self {
        Self(NonZeroU64::new(bytes.max(1)).unwrap_or(NonZeroU64::MIN))
    }

    #[must_use]
    pub(crate) const fn get(self) -> u64 {
        self.0.get()
    }
}

/// Filesystem space probe accounting for Btrfs DUP metadata / qgroup headroom
/// (soldr#5833, Adv-6.12).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct VolumeSpaceProbe {
    pub statvfs_total_bytes: u64,
    pub statvfs_free_bytes: u64,
    pub is_btrfs: bool,
    pub btrfs_metadata_free_bytes: Option<u64>,
    pub qgroup_remaining_bytes: Option<u64>,
}

impl VolumeSpaceProbe {
    /// Probe `path` using `statvfs` + Linux Btrfs filesystem detection.
    pub(crate) fn probe(path: &Path) -> Option<Self> {
        let total = kernal_api::platform::resources::total_space(path).ok()?;
        let free = kernal_api::platform::resources::available_space(path).ok()?;
        let is_btrfs = soldr_platform::fs::page_cache::is_btrfs_path(path);
        Some(Self {
            statvfs_total_bytes: total,
            statvfs_free_bytes: free,
            is_btrfs,
            btrfs_metadata_free_bytes: None,
            qgroup_remaining_bytes: None,
        })
    }

    /// Effective volume capacity applying a conservative 3/4 headroom factor
    /// on Btrfs volumes to account for DUP metadata chunks and CoW overhead.
    #[must_use]
    pub(crate) fn effective_capacity_bytes(self) -> u64 {
        if self.is_btrfs {
            self.statvfs_total_bytes.saturating_mul(3) / 4
        } else {
            self.statvfs_total_bytes
        }
    }

    /// Effective usable free space as the minimum of `statvfs_free_bytes`
    /// (scaled by 3/4 on Btrfs), `btrfs_metadata_free_bytes`, and
    /// `qgroup_remaining_bytes`.
    #[must_use]
    pub(crate) fn effective_free_bytes(self) -> u64 {
        let mut effective = if self.is_btrfs {
            self.statvfs_free_bytes.saturating_mul(3) / 4
        } else {
            self.statvfs_free_bytes
        };
        if let Some(meta_free) = self.btrfs_metadata_free_bytes {
            effective = effective.min(meta_free);
        }
        if let Some(qgroup_rem) = self.qgroup_remaining_bytes {
            effective = effective.min(qgroup_rem);
        }
        effective
    }
}

/// Compute a volume- and multi-daemon-aware dynamic cache budget (soldr#5833,
/// Adv-6.12 / Adv-6.13).
///
/// - On Btrfs, scales the aggregate volume target by a conservative 3/4
///   metadata/DUP headroom factor (`[20 GiB, 150 GiB]`) and caps to 50% of
///   `effective_free_bytes()` when free space is tighter.
/// - When multiple isolated `SOLDR_CACHE_DIR` daemons share one volume, divides
///   the aggregate host volume budget across `active_sibling_daemons` (with a
///   per-daemon floor of `8 GiB` bounded by `effective_free_bytes()`) so N
///   daemons cannot independently claim `N × 200 GiB`.
#[must_use]
pub(crate) fn compute_dynamic_budget(
    probe: VolumeSpaceProbe,
    active_sibling_daemons: usize,
) -> BudgetBytes {
    let siblings = active_sibling_daemons.max(1) as u64;
    let five_percent = probe.effective_capacity_bytes() / 20;
    let (min_bytes, max_bytes) = if probe.is_btrfs {
        (DYNAMIC_BTRFS_MIN_BYTES, DYNAMIC_BTRFS_MAX_BYTES)
    } else {
        (DYNAMIC_MIN_BYTES, DYNAMIC_MAX_BYTES)
    };
    let mut aggregate = five_percent.clamp(min_bytes, max_bytes);
    let effective_free = probe.effective_free_bytes();
    if probe.is_btrfs || probe.qgroup_remaining_bytes.is_some() {
        let half_free = (effective_free / 2).max(GIB);
        aggregate = aggregate.min(half_free);
    }
    let per_daemon = if siblings > 1 {
        let share = aggregate / siblings;
        let floor = MULTI_DAEMON_FLOOR_BYTES.min(effective_free.max(GIB));
        share.max(floor).min(aggregate)
    } else {
        aggregate
    };
    BudgetBytes::saturating_new(per_daemon)
}

/// Resolve the dynamic artifact budget for `root` when neither env overrides
/// nor `config.toml` `[zccache].max_size_gb` set an explicit limit.
///
/// On single-daemon non-Btrfs volumes this preserves zccache's built-in
/// `"dynamic_5_percent_clamped_40_200_gib"` delegation; on Btrfs volumes or
/// when multiple isolated daemons share the same volume, it emits an explicit
/// headroom-adjusted [`BudgetBytes`] cap.
pub(super) fn resolve_volume_aware_limits(
    root: &Path,
    config_max_bytes: Option<u64>,
    active_sibling_daemons: usize,
) -> Result<(DiskCacheLimits, EmbeddedDiskPolicy), EmbeddedServiceError> {
    let (limits, policy) = disk_cache_limits_from_env(config_max_bytes)?;
    if limits.max_cache_bytes.is_some() || limits.max_cache_percent.is_some() {
        return Ok((limits, policy));
    }
    let Some(probe) = VolumeSpaceProbe::probe(root) else {
        return Ok((limits, policy));
    };
    if !probe.is_btrfs && active_sibling_daemons <= 1 {
        return Ok((limits, policy));
    }
    let budget = compute_dynamic_budget(probe, active_sibling_daemons);
    let source = if probe.is_btrfs && active_sibling_daemons > 1 {
        "dynamic_btrfs_shared_volume_budget"
    } else if probe.is_btrfs {
        "dynamic_btrfs_headroom_budget"
    } else {
        "dynamic_shared_volume_budget"
    };
    Ok((
        DiskCacheLimits {
            max_cache_bytes: Some(budget.get()),
            max_cache_percent: None,
        },
        EmbeddedDiskPolicy {
            source: source.to_string(),
            max_cache_bytes: Some(budget.get()),
            max_cache_percent: None,
        },
    ))
}

fn count_live_roots_in_inventory(
    targets_db: &std::path::Path,
    my_vol: Option<&str>,
    seen_roots: &mut std::collections::HashSet<std::path::PathBuf>,
) -> usize {
    if !targets_db.exists() {
        return 0;
    }
    let Ok(inventory) =
        crate::cache_lib::target_inventory::TargetInventory::open_best_effort(targets_db)
    else {
        return 0;
    };
    let Ok(entries) = inventory.list_private_roots() else {
        return 0;
    };
    let mut live_same_vol = 0usize;
    for entry in entries {
        if !seen_roots.insert(entry.root_path.clone()) {
            continue;
        }
        if my_vol.is_some()
            && soldr_platform::fs::volume::identity(&entry.root_path).as_deref() != my_vol
        {
            continue;
        }
        let sibling_paths = crate::core::SoldrPaths::with_root(entry.root_path);
        if crate::daemon::lifecycle::claimed_process_live(&sibling_paths).is_some() {
            live_same_vol = live_same_vol.saturating_add(1);
        }
    }
    live_same_vol
}

/// Count live isolated `soldr` daemon roots sharing the same filesystem volume
/// as `paths.root` by probing active route claims across known private roots
/// (always >= 1).
pub(super) fn count_active_volume_daemons(paths: &crate::core::SoldrPaths) -> usize {
    let my_vol = soldr_platform::fs::volume::identity(&paths.root);
    let primary_targets_db = crate::cache_lib::targets_db_path(paths);
    let home_targets_db = crate::core::user_home_dir()
        .map(|home| home.join(".soldr"))
        .ok()
        .filter(|default_root| default_root != &paths.root)
        .map(|default_root| {
            let home_paths = crate::core::SoldrPaths::with_root(default_root);
            crate::cache_lib::targets_db_path(&home_paths)
        });
    let mut seen_roots = std::collections::HashSet::new();
    seen_roots.insert(paths.root.clone());
    let mut live_same_vol =
        count_live_roots_in_inventory(&primary_targets_db, my_vol.as_deref(), &mut seen_roots);
    if let Some(home_db) = home_targets_db.as_deref() {
        live_same_vol = live_same_vol.saturating_add(count_live_roots_in_inventory(
            home_db,
            my_vol.as_deref(),
            &mut seen_roots,
        ));
    }
    live_same_vol.saturating_add(1)
}

/// Resolve the artifact budget: env override, then `config.toml`
/// `[zccache].max_size_gb`, then zccache's volume-aware dynamic budget
/// (soldr#4028, soldr#5768).
pub(super) fn disk_cache_limits_from_env(
    config_max_bytes: Option<u64>,
) -> Result<(DiskCacheLimits, EmbeddedDiskPolicy), EmbeddedServiceError> {
    let bytes_raw = soldr_core::core::EnvKey::ZccacheCacheSizeBytes
        .var()
        .ok()
        .filter(|value| !value.trim().is_empty());
    let percent_raw = soldr_core::core::EnvKey::ZccacheCacheSizePercent
        .var()
        .ok()
        .filter(|value| !value.trim().is_empty());
    if bytes_raw.is_none() && percent_raw.is_none() {
        return Ok(disk_cache_limits_from_config(config_max_bytes));
    }
    disk_cache_limits_from_values(bytes_raw.as_deref(), percent_raw.as_deref())
}

/// Budget from `[zccache].max_size_gb` (already defaulted by the config
/// layer). `None` defers to zccache's dynamic disk-relative default.
pub(super) fn disk_cache_limits_from_config(
    config_max_bytes: Option<u64>,
) -> (DiskCacheLimits, EmbeddedDiskPolicy) {
    let source = match config_max_bytes {
        Some(_) => "config_max_size_gb",
        None => "dynamic_5_percent_clamped_40_200_gib",
    };
    (
        DiskCacheLimits {
            max_cache_bytes: config_max_bytes,
            max_cache_percent: None,
        },
        EmbeddedDiskPolicy {
            source: source.to_string(),
            max_cache_bytes: config_max_bytes,
            max_cache_percent: None,
        },
    )
}

pub(super) fn disk_cache_limits_from_values(
    bytes_raw: Option<&str>,
    percent_raw: Option<&str>,
) -> Result<(DiskCacheLimits, EmbeddedDiskPolicy), EmbeddedServiceError> {
    if bytes_raw.is_some() && percent_raw.is_some() {
        return Err(EmbeddedServiceError::Start(format!(
            "{CACHE_SIZE_BYTES_ENV} and {CACHE_SIZE_PERCENT_ENV} are mutually exclusive"
        )));
    }
    let max_cache_bytes = bytes_raw
        .map(|value| {
            value.parse::<u64>().map_err(|_| {
                EmbeddedServiceError::Start(format!(
                    "{CACHE_SIZE_BYTES_ENV} must be a positive integer byte count"
                ))
            })
        })
        .transpose()?;
    if max_cache_bytes == Some(0) {
        return Err(EmbeddedServiceError::Start(format!(
            "{CACHE_SIZE_BYTES_ENV} must be greater than zero"
        )));
    }
    let max_cache_percent = percent_raw
        .map(|value| {
            value.parse::<u8>().map_err(|_| {
                EmbeddedServiceError::Start(format!(
                    "{CACHE_SIZE_PERCENT_ENV} must be an integer from 1 through 100"
                ))
            })
        })
        .transpose()?;
    if max_cache_percent.is_some_and(|percent| !(1..=100).contains(&percent)) {
        return Err(EmbeddedServiceError::Start(format!(
            "{CACHE_SIZE_PERCENT_ENV} must be an integer from 1 through 100"
        )));
    }
    let source = if max_cache_bytes.is_some() {
        "explicit_bytes"
    } else if max_cache_percent.is_some() {
        "explicit_percent"
    } else {
        "dynamic_5_percent_clamped_40_200_gib"
    };
    Ok((
        DiskCacheLimits {
            max_cache_bytes,
            max_cache_percent,
        },
        EmbeddedDiskPolicy {
            source: source.to_string(),
            max_cache_bytes,
            max_cache_percent,
        },
    ))
}

#[cfg(test)]
mod disk_limit_tests {
    use super::*;

    #[test]
    fn disk_limit_overrides_are_validated_and_mutually_exclusive() {
        let (_, dynamic) = disk_cache_limits_from_values(None, None).unwrap();
        assert_eq!(dynamic.source, "dynamic_5_percent_clamped_40_200_gib");
        let (_, bytes) = disk_cache_limits_from_values(Some("42949672960"), None).unwrap();
        assert_eq!(bytes.max_cache_bytes, Some(40 * 1024 * 1024 * 1024));
        let (_, percent) = disk_cache_limits_from_values(None, Some("7")).unwrap();
        assert_eq!(percent.max_cache_percent, Some(7));
        assert!(disk_cache_limits_from_values(Some("1"), Some("5")).is_err());
        assert!(disk_cache_limits_from_values(Some("0"), None).is_err());
        assert!(disk_cache_limits_from_values(None, Some("101")).is_err());
    }

    #[test]
    fn config_cap_applies_when_env_is_unset() {
        let (limits, policy) = disk_cache_limits_from_config(Some(25 << 30));
        assert_eq!(limits.max_cache_bytes, Some(25 << 30));
        assert_eq!(policy.source, "config_max_size_gb");
        let (limits, policy) = disk_cache_limits_from_config(None);
        assert_eq!(limits.max_cache_bytes, None);
        assert_eq!(policy.source, "dynamic_5_percent_clamped_40_200_gib");
    }

    /// RED -> GREEN for soldr#5768 (T6-7): an empty `config.toml` delegates
    /// to zccache's volume-aware dynamic default (`None`, 5% clamped to
    /// 40–200 GiB) rather than crushing large disks to 25 GiB, while an
    /// explicit `max_size_gb` in `config.toml` still takes precedence.
    #[test]
    fn empty_config_delegates_to_dynamic_volume_budget_while_explicit_cap_wins() {
        let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let paths = crate::core::SoldrPaths::with_root(dir.path().join("soldr"));
        std::fs::create_dir_all(&paths.root).expect("root");

        let default_cfg = paths.load_config().unwrap_or_default();
        let (limits, policy) = disk_cache_limits_from_config(default_cfg.zccache.max_size_bytes());
        assert_eq!(limits.max_cache_bytes, None);
        assert_eq!(policy.source, "dynamic_5_percent_clamped_40_200_gib");

        std::fs::write(
            paths.root.join("config.toml"),
            "[zccache]\nmax_size_gb = 64\n",
        )
        .expect("write config");
        let explicit = paths.load_config().expect("parse config");
        let (limits, policy) = disk_cache_limits_from_config(explicit.zccache.max_size_bytes());
        assert_eq!(limits.max_cache_bytes, Some(64 << 30));
        assert_eq!(policy.source, "config_max_size_gb");
    }

    /// RED -> GREEN for soldr#5833 (Adv-6.12 / Adv-6.13): Btrfs volumes apply
    /// a conservative 3/4 metadata/DUP headroom factor and qgroup limits, and
    /// N concurrent daemons on one 4 TiB volume divide the aggregate budget
    /// instead of claiming `N × 200 GiB`.
    #[test]
    fn btrfs_headroom_and_multi_daemon_aggregate_budget_are_bounded() {
        let ext4_4tb = VolumeSpaceProbe {
            statvfs_total_bytes: 4096 * GIB,
            statvfs_free_bytes: 2048 * GIB,
            is_btrfs: false,
            btrfs_metadata_free_bytes: None,
            qgroup_remaining_bytes: None,
        };
        assert_eq!(compute_dynamic_budget(ext4_4tb, 1).get(), 200 * GIB);
        // 8 isolated daemons on one 4 TiB ext4 volume: 25 GiB each (200 GiB total,
        // never 8 × 200 GiB = 1.6 TiB).
        let per_8_ext4 = compute_dynamic_budget(ext4_4tb, 8).get();
        assert_eq!(per_8_ext4, 25 * GIB);
        assert_eq!(per_8_ext4 * 8, 200 * GIB);

        // Btrfs 4 TiB volume caps aggregate to 150 GiB (3/4 headroom).
        let btrfs_4tb = VolumeSpaceProbe {
            is_btrfs: true,
            ..ext4_4tb
        };
        assert_eq!(compute_dynamic_budget(btrfs_4tb, 1).get(), 150 * GIB);
        assert!(compute_dynamic_budget(btrfs_4tb, 8).get() * 8 <= 150 * GIB);

        // Btrfs subvolume with a 30 GiB qgroup limit on a 4 TiB disk must cap
        // to half of remaining qgroup space (15 GiB), never 200 GiB.
        let btrfs_qgroup = VolumeSpaceProbe {
            qgroup_remaining_bytes: Some(30 * GIB),
            ..btrfs_4tb
        };
        assert_eq!(btrfs_qgroup.effective_free_bytes(), 30 * GIB);
        assert_eq!(compute_dynamic_budget(btrfs_qgroup, 1).get(), 15 * GIB);
    }
}
