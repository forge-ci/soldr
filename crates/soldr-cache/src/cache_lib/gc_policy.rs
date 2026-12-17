//! Shared GC decisions for the CLI sweeper and daemon maintenance loop.
//!
//! The policy is deliberately a small, pure planning layer.  The callers
//! still own locks, database handles, filesystem work, and result mapping;
//! this module owns the category registry, retention constants, gates, and
//! cross-category order (soldr#2312).

use crate::core::SoldrConfig;
use std::time::Duration;

/// The maintenance cadence selected by a driver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TickKind {
    Pressure,
    Full,
}

/// Which executor is asking for a plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Driver {
    Cli,
    Daemon,
    Both,
}

/// Static cost-to-restore ordering. Lower tiers are evicted first.
///
/// `LegacyRoot` is the lowest tier: retired/legacy zccache stores are never
/// read again, so they have zero restore value and are evicted before
/// everything else, including scratch space and the live compile cache
/// (soldr#3329).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum CostTier {
    LegacyRoot,
    Scratch,
    Trash,
    NetworkRefetch,
    EventLog,
    BuildHistory,
    Pep517Build,
    CookArtifact,
    WorkspaceTarget,
    CompileCache,
}

/// Where a category records its last use. This is descriptive in v1; the
/// executor remains responsible for reading the corresponding source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LastUseSource {
    Mtime,
    DbField,
    Registry,
    Internal,
}

/// Age, size, and keep-newest rules for one category.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetentionPolicy {
    pub pressure_age: Option<Duration>,
    pub full_age: Option<Duration>,
    pub size_cap: Option<u64>,
    pub min_age_floor: Duration,
    pub keep_newest: u32,
}

/// Closed set of GC eviction categories (soldr#5136).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GcCategoryId {
    Scratch,
    Trash,
    InstallSource,
    DaemonEvents,
    Verdicts,
    History,
    Pep517Targets,
    Pep517Wheels,
    Cook,
    WorkspaceTargets,
    ZccacheCompile,
    LegacyZccache,
}

impl GcCategoryId {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Scratch => "scratch",
            Self::Trash => "trash",
            Self::InstallSource => "install_source",
            Self::DaemonEvents => "daemon_events",
            Self::Verdicts => "verdicts",
            Self::History => "history",
            Self::Pep517Targets => "pep517_targets",
            Self::Pep517Wheels => "pep517_wheels",
            Self::Cook => "cook",
            Self::WorkspaceTargets => "workspace_targets",
            Self::ZccacheCompile => "zccache_compile",
            Self::LegacyZccache => "legacy_zccache",
        }
    }
}

impl std::fmt::Display for GcCategoryId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One registry entry. Adding a category is intentionally a single entry.
#[derive(Debug, Clone, Copy)]
pub struct GcCategory {
    pub id: GcCategoryId,
    pub label: &'static str,
    pub cost_tier: CostTier,
    pub retention: RetentionPolicy,
    pub last_use: LastUseSource,
    pub driver: Driver,
    pub protect: fn(&GcContext) -> bool,
}

/// Inputs used by the pure decision layer.
#[derive(Debug, Clone)]
pub struct GcContext {
    pub driver: Driver,
    pub tick: TickKind,
    pub free_by_volume: Vec<(String, u64)>,
    pub config: SoldrConfig,
    /// The CLI only owns the event database when no daemon owns the root.
    pub daemon_events_available: bool,
    pub daemon_live: bool,
}

/// A concrete decision for an executor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvictionAction {
    pub category_id: GcCategoryId,
    pub label: &'static str,
    pub cost_tier: CostTier,
    pub older_than: Option<Duration>,
    pub larger_than_bytes: u64,
    pub size_cap: Option<u64>,
    pub keep_newest: u32,
}

const DAY: u64 = 24 * 60 * 60;
const HOUR: u64 = 60 * 60;

/// How long a soldr-owned item must sit unused before reclamation may take it.
///
/// soldr#3079: 72 h is the weekend, not a round number. Someone who stops on
/// Friday evening and returns Monday morning has been away about 63 h, so a
/// shorter gate destroys a returning user's state and a much longer one stops
/// reclaiming on a machine that fills its disk in days. It was four days.
/// The embedded zccache store keeps its own ages upstream, and the 30-day
/// absolute expiry is unchanged.
pub const STALENESS_GATE: Duration = Duration::from_secs(72 * HOUR);
const MIB: u64 = 1024 * 1024;
const GIB: u64 = 1024 * 1024 * 1024;

/// `daemon_events` retention constants (soldr#4703).
pub const DAEMON_EVENTS_FULL_AGE: Duration = Duration::from_secs(7 * DAY);
pub const DAEMON_EVENTS_PRESSURE_AGE: Duration = Duration::from_secs(DAY);
pub const DAEMON_EVENTS_MAX_ROWS: u64 = 200_000;
pub const DAEMON_EVENTS_SIZE_CAP: u64 = 30 * MIB;

/// `daemon_builds` retention constants (soldr#4703).
pub const DAEMON_BUILDS_FULL_AGE: Duration = Duration::from_secs(14 * DAY);
pub const DAEMON_BUILDS_MAX_ROWS: u64 = 5_000;

/// `unit_memory_history` retention constant (2× `MAX_IN_MEMORY_UNITS`, soldr#4703).
pub const UNIT_MEMORY_HISTORY_MAX_ROWS: u64 = 16_384;

/// `verdicts/` retention constants (soldr#4703).
pub const VERDICTS_FULL_AGE: Duration = Duration::from_secs(7 * DAY);
pub const VERDICTS_SIZE_CAP: u64 = 64 * MIB;
pub const VERDICTS_KEEP_NEWEST: u32 = 512;

fn always(_: &GcContext) -> bool {
    true
}

fn pressure_or_full(ctx: &GcContext) -> bool {
    matches!(ctx.tick, TickKind::Pressure | TickKind::Full)
}

fn daemon_events(ctx: &GcContext) -> bool {
    match ctx.driver {
        Driver::Daemon => pressure_or_full(ctx),
        Driver::Cli => ctx.daemon_events_available && !ctx.daemon_live,
        Driver::Both => true,
    }
}

fn cook(ctx: &GcContext) -> bool {
    ctx.config.cook.max_total_gb > 0 || ctx.config.cook.max_age_days > 0
}

fn workspace_targets(ctx: &GcContext) -> bool {
    ctx.config.auto_gc.enabled && pressure_or_full(ctx)
}

/// The one source of truth for category metadata and ordering.
#[expect(clippy::too_many_lines, reason = "baseline, zackees/ci.yml#229")]
pub fn registry() -> Vec<GcCategory> {
    vec![
        GcCategory {
            id: GcCategoryId::Scratch,
            label: "scratch tmp",
            cost_tier: CostTier::Scratch,
            retention: RetentionPolicy {
                pressure_age: Some(Duration::from_secs(DAY)),
                full_age: Some(Duration::from_secs(DAY)),
                size_cap: None,
                min_age_floor: Duration::ZERO,
                keep_newest: 0,
            },
            last_use: LastUseSource::Mtime,
            driver: Driver::Cli,
            protect: always,
        },
        GcCategory {
            id: GcCategoryId::Trash,
            label: "release-worktree trash",
            cost_tier: CostTier::Trash,
            retention: RetentionPolicy {
                pressure_age: None,
                full_age: None,
                size_cap: None,
                min_age_floor: Duration::ZERO,
                keep_newest: 0,
            },
            last_use: LastUseSource::Mtime,
            driver: Driver::Both,
            protect: always,
        },
        GcCategory {
            id: GcCategoryId::InstallSource,
            label: "install source cache",
            cost_tier: CostTier::NetworkRefetch,
            retention: RetentionPolicy {
                pressure_age: Some(Duration::from_secs(HOUR)),
                full_age: Some(Duration::from_secs(2 * DAY)),
                size_cap: None,
                min_age_floor: Duration::from_secs(HOUR),
                keep_newest: 0,
            },
            last_use: LastUseSource::Mtime,
            driver: Driver::Cli,
            protect: always,
        },
        GcCategory {
            id: GcCategoryId::DaemonEvents,
            label: "daemon events",
            cost_tier: CostTier::EventLog,
            retention: RetentionPolicy {
                pressure_age: Some(DAEMON_EVENTS_PRESSURE_AGE),
                full_age: Some(DAEMON_EVENTS_FULL_AGE),
                size_cap: Some(DAEMON_EVENTS_SIZE_CAP),
                min_age_floor: Duration::ZERO,
                keep_newest: 0,
            },
            last_use: LastUseSource::DbField,
            driver: Driver::Both,
            protect: daemon_events,
        },
        GcCategory {
            id: GcCategoryId::Verdicts,
            label: "verdict store",
            cost_tier: CostTier::EventLog,
            retention: RetentionPolicy {
                pressure_age: Some(STALENESS_GATE),
                full_age: Some(VERDICTS_FULL_AGE),
                size_cap: Some(VERDICTS_SIZE_CAP),
                min_age_floor: Duration::ZERO,
                keep_newest: VERDICTS_KEEP_NEWEST,
            },
            last_use: LastUseSource::Mtime,
            driver: Driver::Daemon,
            protect: pressure_or_full,
        },
        GcCategory {
            id: GcCategoryId::History,
            label: "build history",
            cost_tier: CostTier::BuildHistory,
            retention: RetentionPolicy {
                pressure_age: Some(STALENESS_GATE),
                full_age: Some(STALENESS_GATE),
                size_cap: Some(GIB),
                min_age_floor: Duration::ZERO,
                keep_newest: 0,
            },
            last_use: LastUseSource::Mtime,
            driver: Driver::Daemon,
            protect: always,
        },
        GcCategory {
            id: GcCategoryId::Pep517Targets,
            label: "pep517 targets",
            cost_tier: CostTier::Pep517Build,
            retention: RetentionPolicy {
                pressure_age: Some(STALENESS_GATE),
                full_age: Some(Duration::from_secs(30 * DAY)),
                size_cap: None,
                min_age_floor: Duration::ZERO,
                keep_newest: 3,
            },
            last_use: LastUseSource::Mtime,
            driver: Driver::Daemon,
            protect: pressure_or_full,
        },
        GcCategory {
            id: GcCategoryId::Pep517Wheels,
            label: "pep517 wheels",
            cost_tier: CostTier::Pep517Build,
            retention: RetentionPolicy {
                pressure_age: Some(STALENESS_GATE),
                full_age: Some(Duration::from_secs(30 * DAY)),
                size_cap: None,
                min_age_floor: Duration::ZERO,
                keep_newest: 3,
            },
            last_use: LastUseSource::Mtime,
            driver: Driver::Daemon,
            protect: pressure_or_full,
        },
        GcCategory {
            id: GcCategoryId::Cook,
            label: "cook artifacts",
            cost_tier: CostTier::CookArtifact,
            retention: RetentionPolicy {
                pressure_age: None,
                full_age: Some(Duration::from_secs(30 * DAY)),
                size_cap: Some(10 * GIB),
                min_age_floor: Duration::ZERO,
                keep_newest: 3,
            },
            last_use: LastUseSource::DbField,
            driver: Driver::Both,
            protect: cook,
        },
        GcCategory {
            id: GcCategoryId::WorkspaceTargets,
            label: "workspace target dirs",
            cost_tier: CostTier::WorkspaceTarget,
            retention: RetentionPolicy {
                pressure_age: Some(STALENESS_GATE),
                full_age: Some(Duration::from_secs(30 * DAY)),
                size_cap: None,
                min_age_floor: Duration::from_secs(60 * 60),
                keep_newest: 0,
            },
            last_use: LastUseSource::Registry,
            driver: Driver::Both,
            protect: workspace_targets,
        },
        GcCategory {
            id: GcCategoryId::ZccacheCompile,
            label: "embedded compile cache",
            cost_tier: CostTier::CompileCache,
            retention: RetentionPolicy {
                pressure_age: None,
                full_age: None,
                size_cap: None,
                min_age_floor: Duration::ZERO,
                keep_newest: 0,
            },
            last_use: LastUseSource::Internal,
            driver: Driver::Daemon,
            protect: always,
        },
        GcCategory {
            id: GcCategoryId::LegacyZccache,
            label: "legacy cache roots",
            cost_tier: CostTier::LegacyRoot,
            retention: RetentionPolicy {
                pressure_age: Some(STALENESS_GATE),
                full_age: Some(Duration::from_secs(30 * DAY)),
                size_cap: None,
                min_age_floor: Duration::ZERO,
                keep_newest: 0,
            },
            last_use: LastUseSource::Mtime,
            driver: Driver::Daemon,
            protect: pressure_or_full,
        },
    ]
}

/// Build actions in canonical cost-to-restore order.
pub fn plan(categories: &[GcCategory], ctx: &GcContext) -> Vec<EvictionAction> {
    let mut actions: Vec<_> = categories
        .iter()
        .filter(|category| category.driver == ctx.driver || category.driver == Driver::Both)
        .filter(|category| (category.protect)(ctx))
        .map(|category| {
            let raw_age = match ctx.tick {
                TickKind::Pressure => category.retention.pressure_age,
                TickKind::Full => category.retention.full_age,
            };
            EvictionAction {
                category_id: category.id,
                label: category.label,
                cost_tier: category.cost_tier,
                older_than: raw_age.map(|age| age.max(category.retention.min_age_floor)),
                larger_than_bytes: if category.id == GcCategoryId::WorkspaceTargets {
                    256 * 1024 * 1024
                } else {
                    0
                },
                size_cap: category.retention.size_cap,
                keep_newest: category.retention.keep_newest,
            }
        })
        .collect();
    actions.sort_by_key(|action| action.cost_tier);
    actions
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context(driver: Driver, tick: TickKind) -> GcContext {
        GcContext {
            driver,
            tick,
            free_by_volume: Vec::new(),
            config: SoldrConfig::default(),
            daemon_events_available: true,
            daemon_live: false,
        }
    }

    #[test]
    fn plan_full_tick_matches_registry_order() {
        let actions = plan(&registry(), &context(Driver::Daemon, TickKind::Full));
        let ids: Vec<_> = actions.iter().map(|action| action.category_id).collect();
        assert_eq!(
            ids,
            vec![
                GcCategoryId::LegacyZccache,
                GcCategoryId::Trash,
                GcCategoryId::DaemonEvents,
                GcCategoryId::Verdicts,
                GcCategoryId::History,
                GcCategoryId::Pep517Targets,
                GcCategoryId::Pep517Wheels,
                GcCategoryId::Cook,
                GcCategoryId::WorkspaceTargets,
                GcCategoryId::ZccacheCompile,
            ]
        );
    }

    #[test]
    fn plan_encodes_current_constants_exactly() {
        let actions = plan(&registry(), &context(Driver::Daemon, TickKind::Full));
        let by = |id: GcCategoryId| {
            actions
                .iter()
                .find(|action| action.category_id == id)
                .unwrap()
        };
        // soldr#3079: soldr-owned reclamation is gated at 72 h, the weekend.
        assert_eq!(by(GcCategoryId::History).older_than, Some(STALENESS_GATE));
        assert_eq!(STALENESS_GATE, Duration::from_secs(72 * HOUR));
        assert_eq!(by(GcCategoryId::History).size_cap, Some(GIB));
        assert_eq!(
            by(GcCategoryId::Pep517Targets).older_than,
            Some(Duration::from_secs(30 * DAY))
        );
        assert_eq!(by(GcCategoryId::Pep517Targets).keep_newest, 3);
        assert_eq!(
            by(GcCategoryId::DaemonEvents).older_than,
            Some(DAEMON_EVENTS_FULL_AGE)
        );
        assert_eq!(
            by(GcCategoryId::DaemonEvents).size_cap,
            Some(DAEMON_EVENTS_SIZE_CAP)
        );
        assert_eq!(
            by(GcCategoryId::Verdicts).older_than,
            Some(VERDICTS_FULL_AGE)
        );
        assert_eq!(by(GcCategoryId::Verdicts).size_cap, Some(VERDICTS_SIZE_CAP));
        assert_eq!(by(GcCategoryId::Verdicts).keep_newest, VERDICTS_KEEP_NEWEST);
        assert_eq!(
            by(GcCategoryId::WorkspaceTargets).older_than,
            Some(Duration::from_secs(30 * DAY))
        );
        assert_eq!(
            by(GcCategoryId::WorkspaceTargets).larger_than_bytes,
            256 * 1024 * 1024
        );
    }

    #[test]
    fn plan_pressure_tick_uses_pressure_ages() {
        let actions = plan(&registry(), &context(Driver::Daemon, TickKind::Pressure));
        let by = |id: GcCategoryId| {
            actions
                .iter()
                .find(|action| action.category_id == id)
                .unwrap()
        };
        for id in [
            GcCategoryId::Verdicts,
            GcCategoryId::History,
            GcCategoryId::Pep517Targets,
            GcCategoryId::Pep517Wheels,
            GcCategoryId::WorkspaceTargets,
            GcCategoryId::LegacyZccache,
        ] {
            assert_eq!(by(id).older_than, Some(STALENESS_GATE), "{id}");
        }
        assert_eq!(
            by(GcCategoryId::DaemonEvents).older_than,
            Some(DAEMON_EVENTS_PRESSURE_AGE)
        );
    }

    #[test]
    fn plan_gates_workspace_targets_when_auto_gc_is_disabled() {
        let mut ctx = context(Driver::Daemon, TickKind::Full);
        ctx.config.auto_gc.enabled = false;
        assert!(plan(&registry(), &ctx)
            .iter()
            .all(|action| action.category_id != GcCategoryId::WorkspaceTargets));
    }

    #[test]
    fn plan_cli_keeps_event_and_install_order() {
        let actions = plan(&registry(), &context(Driver::Cli, TickKind::Pressure));
        let ids: Vec<_> = actions.iter().map(|action| action.category_id).collect();
        assert_eq!(
            ids,
            vec![
                GcCategoryId::Scratch,
                GcCategoryId::Trash,
                GcCategoryId::InstallSource,
                GcCategoryId::DaemonEvents,
                GcCategoryId::Cook,
                GcCategoryId::WorkspaceTargets,
            ]
        );
    }

    #[test]
    fn legacy_root_is_evicted_before_live_compile_cache() {
        assert!(CostTier::LegacyRoot < CostTier::CompileCache);
        assert!(CostTier::LegacyRoot < CostTier::Scratch);
        let mut categories = registry();
        categories.sort_by_key(|category| category.cost_tier);
        assert_eq!(categories[0].id, GcCategoryId::LegacyZccache);
    }
}
