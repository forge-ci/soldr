//! Build-scoped compiler outcomes for managed Cargo sessions (soldr#4966).

use super::{AdmissionDisposition, CacheOutcome, CompileStatsInfo};
use crate::daemon::protocol::CompileLifecycle;
use std::collections::HashMap;

/// Count each completed request with a build lifecycle, including
/// native jobs from build scripts. Count here before replying to the wrapper.
/// The daemon-wide counter delta also includes unrelated simultaneous builds.
pub(super) struct BuildOutcomes {
    sessions: crate::platform::sync::Mutex<HashMap<u64, (i64, CompileStatsInfo)>>,
}

impl Default for BuildOutcomes {
    fn default() -> Self {
        Self {
            sessions: crate::platform::sync::Mutex::new(HashMap::new()),
        }
    }
}

impl BuildOutcomes {
    pub(super) fn record(
        &self,
        lifecycle: &CompileLifecycle,
        outcome: CacheOutcome,
        admission: AdmissionDisposition,
    ) {
        let mut sessions = self.sessions.lock();
        let (last_seen, stats) = sessions
            .entry(lifecycle.session_id)
            .or_insert_with(|| (lifecycle.started_at_ms, CompileStatsInfo::default()));
        *last_seen = (*last_seen).max(lifecycle.started_at_ms);
        stats.total_compilations += 1;
        match (outcome, admission) {
            (CacheOutcome::Hit, _) => stats.cache_hits += 1,
            // soldr#5798: match zccache-daemon-core's `request_prep.rs`
            // accounting: skipped (non-cacheable) passthroughs record
            // `non_cacheable`, never `compile_errors`, even on non-zero exit
            // (e.g. expected autocfg/feature-probe exits).
            (_, AdmissionDisposition::Skipped) => stats.non_cacheable += 1,
            (CacheOutcome::Error, AdmissionDisposition::Admitted) => stats.compile_errors += 1,
            (CacheOutcome::Miss, AdmissionDisposition::Admitted) => stats.cache_misses += 1,
        }
        // Mirror the event batcher's upper bound for abandoned sessions.
        if sessions.len() > crate::daemon::event_batcher::MAX_TRACKED_SESSIONS {
            if let Some(id) = sessions
                .iter()
                .min_by_key(|(_, (at, _))| *at)
                .map(|(&id, _)| id)
            {
                sessions.remove(&id);
            }
        }
    }

    /// Withhold a partial summary after eviction, daemon replacement or
    /// an infrastructure error. An empty session is still a valid report.
    pub(super) fn finish(&self, id: u64, completed: u32) -> Option<CompileStatsInfo> {
        let stats = self
            .sessions
            .lock()
            .remove(&id)
            .map(|(_, stats)| stats)
            .unwrap_or_default();
        (stats.total_compilations == u64::from(completed)).then_some(stats)
    }
}

#[test]
fn overlapping_builds_keep_native_and_rust_cache_outcomes_separate() {
    let counts = BuildOutcomes::default();
    let native = CompileLifecycle {
        session_id: 101,
        crate_name: "cc".into(),
        target_dir: "/target".into(),
        started_at_ms: 0,
    };
    let rust = CompileLifecycle {
        crate_name: "consumer".into(),
        ..native.clone()
    };
    let other = CompileLifecycle {
        session_id: 202,
        ..rust.clone()
    };
    counts.record(&native, CacheOutcome::Miss, AdmissionDisposition::Admitted);
    counts.record(&other, CacheOutcome::Hit, AdmissionDisposition::Admitted);
    counts.record(&rust, CacheOutcome::Miss, AdmissionDisposition::Skipped);
    counts.record(&native, CacheOutcome::Hit, AdmissionDisposition::Admitted);
    assert_eq!(
        counts.finish(101, 3),
        Some(CompileStatsInfo {
            total_compilations: 3,
            cache_hits: 1,
            cache_misses: 1,
            non_cacheable: 1,
            ..CompileStatsInfo::default()
        })
    );
    assert_eq!(counts.finish(101, 3), None);
    assert_eq!(counts.finish(202, 1).unwrap().cache_hits, 1);
}

#[test]
fn incomplete_session_is_distinct_from_empty_session() {
    let counts = BuildOutcomes::default();
    assert_eq!(counts.finish(101, 1), None);
    assert_eq!(counts.finish(202, 0), Some(CompileStatsInfo::default()));
}

/// soldr#5798: a skipped (non-cacheable) invocation that exits non-zero (such
/// as a failing `autocfg` probe) must count as `non_cacheable` to match
/// `zccache-daemon-core`, while an admitted failing compile still counts as a
/// `compile_errors`.
#[test]
fn skipped_non_cacheable_nonzero_exit_counts_as_non_cacheable_not_compile_error() {
    let counts = BuildOutcomes::default();
    let unit = CompileLifecycle {
        session_id: 303,
        crate_name: "autocfg_probe".into(),
        target_dir: "/target".into(),
        started_at_ms: 0,
    };
    counts.record(&unit, CacheOutcome::Error, AdmissionDisposition::Skipped);
    counts.record(&unit, CacheOutcome::Error, AdmissionDisposition::Admitted);
    assert_eq!(
        counts.finish(303, 2),
        Some(CompileStatsInfo {
            total_compilations: 2,
            non_cacheable: 1,
            compile_errors: 1,
            ..CompileStatsInfo::default()
        })
    );
}
