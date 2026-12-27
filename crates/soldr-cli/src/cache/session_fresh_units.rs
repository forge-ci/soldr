//! soldr#5211: where a session's fresh-unit count is kept.

use super::report::SessionStatsRecord;
use crate::build_cache_session::BuildCacheSession;
use crate::core::SoldrPaths;
use serde::Serialize;

#[derive(Serialize)]
struct SessionFreshUnitsEvent<'a> {
    event: &'static str,
    session_id: &'a str,
    fresh_units: u64,
}

/// soldr#5211: append the fresh-units session event to the embedded compile
/// journal when the count is known.
pub(super) fn record_fresh_units_in_embedded_journal(session: &BuildCacheSession) {
    if let Ok(paths) = SoldrPaths::new() {
        record_fresh_units_in_journal(
            &crate::zccache_embedded::embedded_compile_journal_path(&paths),
            session,
        );
    }
}

/// soldr#5211: the journal record beside the per-compile ones. It has an
/// `event` and no `outcome`, so it is never counted as a compile.
pub(super) fn record_fresh_units_in_journal(
    journal: &std::path::Path,
    session: &BuildCacheSession,
) {
    use std::io::Write as _;
    let Some(&count) = session.fresh_units.get() else {
        return;
    };
    let payload = SessionFreshUnitsEvent {
        event: "session_fresh_units",
        session_id: &session.session_id,
        fresh_units: count,
    };
    let Ok(serialized) = serde_json::to_string(&payload) else {
        return;
    };
    let line = format!("{serialized}\n");
    // One write to an append handle, as the daemon's journal thread does.
    let written = journal
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(journal)?
                .write_all(line.as_bytes())
        });
    if let Err(err) = written {
        kernal_api::log::tracing::warn!("fresh units not journaled: {err}");
    }
}

/// soldr#5211: rewriting a session's own report must not drop its count.
pub(super) fn carry_fresh_units(
    previous: Option<&SessionStatsRecord>,
    next: &mut SessionStatsRecord,
) {
    let Some(previous) = previous.filter(|body| body.session_id == next.session_id) else {
        return;
    };
    if let Some(count) = previous.fresh_units {
        next.fresh_units = Some(count);
    }
}

/// soldr#5211: add the count to this session's report, when it is known.
pub(super) fn stamp_fresh_units(stats: &mut SessionStatsRecord, session: &BuildCacheSession) {
    if let Some(&count) = session.fresh_units.get() {
        stats.fresh_units = Some(count);
    }
}
