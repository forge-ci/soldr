//! soldr#5211: where a session's fresh-unit count is kept.

/// soldr#5211: the journal record beside the per-compile ones. It has an
/// `event` and no `outcome`, so it is never counted as a compile.
pub(super) fn record_fresh_units_in_journal(
    journal: &std::path::Path,
    session: &crate::build_cache_session::BuildCacheSession,
) {
    use std::io::Write as _;
    let Some(count) = session.fresh_units.get() else {
        return;
    };
    let line = format!(
        "{}\n",
        serde_json::json!({
            "event": "session_fresh_units",
            "session_id": session.session_id,
            "fresh_units": count,
        })
    );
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
    previous: Option<&serde_json::Value>,
    next: &mut serde_json::Value,
) {
    let Some(previous) = previous.filter(|body| body.get("session_id") == next.get("session_id"))
    else {
        return;
    };
    if let Some(count) = previous.get("fresh_units") {
        next["fresh_units"] = count.clone();
    }
}

/// soldr#5211: add the count to this session's report, when it is known.
pub(super) fn stamp_fresh_units(
    stats: &mut serde_json::Value,
    session: &crate::build_cache_session::BuildCacheSession,
) {
    if let Some(count) = session.fresh_units.get() {
        stats["fresh_units"] = serde_json::json!(count);
    }
}
