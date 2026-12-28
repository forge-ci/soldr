// Post-build session stats finalization and clean-shutdown classification
// (soldr#4982, soldr#5437, soldr#5665).
//
// Included from `cache/session.rs` to keep both files under the 1,000-line
// production ceiling.

#[derive(Debug, Clone, PartialEq, Eq)]
enum CompileStatsQueryError {
    /// Post-build `compile_stats` observed `NotRunning` / `UnexpectedEof`
    /// after a successful build whose daemon already exited cleanly (or is
    /// draining a graceful shutdown) (soldr#5665). Logged at debug level so
    /// an otherwise-passing `soldr ci-test` stage does not trip `#5437`.
    CleanDaemonExit(String),
    /// Unexplained or unclean daemon stats error; logged loudly to stderr
    /// (soldr#4982).
    Warning(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum FinalizeStatsOutcome {
    Ok,
    CleanDaemonExit(String),
    Warning(String),
}

fn is_clean_disconnect_error(err: &crate::daemon::client::ClientError) -> bool {
    use crate::daemon::client::ClientError;
    match err {
        ClientError::NotRunning => true,
        ClientError::Io(io_err) => io_err.kind() == std::io::ErrorKind::UnexpectedEof,
        ClientError::Protocol(_)
        | ClientError::Busy(_)
        | ClientError::Contention(_)
        | ClientError::VersionMismatch(_) => false,
    }
}

fn classify_compile_stats_error(
    paths: &SoldrPaths,
    sock: &std::path::Path,
    err: &crate::daemon::client::ClientError,
    build_succeeded: bool,
) -> CompileStatsQueryError {
    let detail = format!(
        "soldr-daemon compile_stats failed at {}: {err:?}",
        sock.display()
    );
    if build_succeeded
        && is_clean_disconnect_error(err)
        && crate::daemon::lifecycle::daemon_lifecycle_shows_clean_shutdown(paths)
    {
        CompileStatsQueryError::CleanDaemonExit(detail)
    } else {
        CompileStatsQueryError::Warning(detail)
    }
}

/// Query the soldr-daemon embedded zccache service for its cumulative
/// compile counters, preserving the failure classification for callers that
/// diagnose unreachable daemons (soldr#4982, soldr#5665).
fn embedded_compile_stats_classified(
    paths: &SoldrPaths,
    build_succeeded: bool,
) -> Result<CompileStatsInfo, CompileStatsQueryError> {
    let sock = crate::daemon::server::server_sock_path(paths);
    crate::daemon::client::compile_stats(&sock)
        .map_err(|err| classify_compile_stats_error(paths, &sock, &err, build_succeeded))
}

/// Publish the latest report atomically, retaining our own copy across
/// concurrent finalization by other Cargo invocations (soldr#4966).
///
/// soldr#4982: never silently drop `last-session-stats.json` when the daemon
/// is unreachable or fails to return compile statistics — log loudly so
/// benchmark and CI consumers see why stats were not captured.
pub(crate) fn finalize_build_session_stats(
    session: &crate::build_cache_session::BuildCacheSession,
    scoped: Option<CompileStatsInfo>,
    build_succeeded: bool,
) {
    let outcome = finalize_build_session_stats_classified(session, scoped, || {
        let paths = SoldrPaths::new().map_err(|err| {
            CompileStatsQueryError::Warning(format!("SoldrPaths::new failed: {err}"))
        })?;
        embedded_compile_stats_classified(&paths, build_succeeded)
    });
    record_fresh_units_in_embedded_journal(session);
    match outcome {
        FinalizeStatsOutcome::Ok => {}
        FinalizeStatsOutcome::CleanDaemonExit(reason) => {
            // soldr#5665: daemon exited cleanly (or entered graceful shutdown)
            // after a successful build; trace at debug level rather than
            // emitting a forbidden `soldr: warning:` line on stderr (#5437).
            kernal_api::log::tracing::debug!(
                session_id = %session.session_id,
                stats_path = %session.session_stats_path.display(),
                "{reason}"
            );
        }
        FinalizeStatsOutcome::Warning(reason) => {
            kernal_api::log::tracing::warn!(
                session_id = %session.session_id,
                stats_path = %session.session_stats_path.display(),
                "{reason}"
            );
            eprintln!("soldr: warning: {reason}");
        }
    }
}

#[cfg(test)]
fn finalize_build_session_stats_with(
    session: &crate::build_cache_session::BuildCacheSession,
    scoped: Option<CompileStatsInfo>,
    query_current: impl FnOnce() -> Result<CompileStatsInfo, String>,
) -> Result<(), String> {
    match finalize_build_session_stats_classified(session, scoped, || {
        query_current().map_err(CompileStatsQueryError::Warning)
    }) {
        FinalizeStatsOutcome::Ok | FinalizeStatsOutcome::CleanDaemonExit(_) => Ok(()),
        FinalizeStatsOutcome::Warning(reason) => Err(reason),
    }
}

fn finalize_build_session_stats_classified(
    session: &crate::build_cache_session::BuildCacheSession,
    scoped: Option<CompileStatsInfo>,
    query_current: impl FnOnce() -> Result<CompileStatsInfo, CompileStatsQueryError>,
) -> FinalizeStatsOutcome {
    use std::io::Write as _;
    let (root, id) = (&session.cache_dir, &session.session_id);
    let path = match session_baseline_path(root, id) {
        Ok(path) => path,
        Err(err) => {
            return FinalizeStatsOutcome::Warning(format!(
                "cannot resolve baseline path for session {id}: {err}"
            ));
        }
    };
    let baseline = read_session_baseline(root, id).unwrap_or_default();
    let _ = std::fs::remove_file(path);
    let Some(scoped) = scoped else {
        match query_current() {
            // soldr#5437: the daemon is reachable and answered `BuildSessionEnd`
            // without scoped compile stats (e.g., zero-compile / non-compiler
            // stage or nested dylint session). Log at debug level instead of
            // emitting a noisy stderr warning.
            Ok(_) => {
                kernal_api::log::tracing::debug!(
                    session_id = %id,
                    "last-session-stats.json not written: daemon reachable, BuildSessionEnd returned no compile stats"
                );
                return FinalizeStatsOutcome::Ok;
            }
            Err(CompileStatsQueryError::CleanDaemonExit(err)) => {
                return FinalizeStatsOutcome::CleanDaemonExit(format!(
                    "last-session-stats.json not written for session {id} after clean daemon shutdown: {err}"
                ));
            }
            Err(CompileStatsQueryError::Warning(err)) => {
                return FinalizeStatsOutcome::Warning(format!(
                    "last-session-stats.json not written for session {id}: {err}"
                ));
            }
        }
    };
    let (current, current_error) = match query_current() {
        Ok(stats) => (Some(stats), None),
        Err(err) => (None, Some(err)),
    };
    let Some(stats) = scoped_session_stats(&scoped, &baseline, current.as_ref()) else {
        return FinalizeStatsOutcome::Warning(format!(
            "last-session-stats.json not written for session {id}: failed to compute scoped stats"
        ));
    };
    let mut stats = key_session_stats(stats, id);
    stamp_fresh_units(&mut stats, session);
    let json = match serde_json::to_string(&stats) {
        Ok(json) => json,
        Err(err) => {
            return FinalizeStatsOutcome::Warning(format!(
                "failed to serialize last-session-stats.json: {err}"
            ));
        }
    };
    let json = session.final_stats.get_or_init(|| json);
    let Some(parent) = session.session_stats_path.parent() else {
        return FinalizeStatsOutcome::Warning(format!(
            "last-session-stats.json path has no parent directory: {}",
            session.session_stats_path.display()
        ));
    };
    let mut temp = match kernal_api::fs::TemporaryFile::new_in(parent) {
        Ok(temp) => temp,
        Err(err) => {
            return FinalizeStatsOutcome::Warning(format!(
                "failed to create temp file for {}: {err}",
                session.session_stats_path.display()
            ));
        }
    };
    if let Err(err) = temp.write_all(json.as_bytes()) {
        return FinalizeStatsOutcome::Warning(format!(
            "failed to write {}: {err}",
            session.session_stats_path.display()
        ));
    }
    if let Err(err) = temp.persist(&session.session_stats_path) {
        return FinalizeStatsOutcome::Warning(format!(
            "failed to persist {}: {err}",
            session.session_stats_path.display()
        ));
    }
    match current_error {
        Some(CompileStatsQueryError::CleanDaemonExit(detail)) => {
            FinalizeStatsOutcome::CleanDaemonExit(format!(
                "wrote scoped {} without auxiliary daemon timings after clean daemon shutdown: {detail}",
                session.session_stats_path.display()
            ))
        }
        Some(CompileStatsQueryError::Warning(warning)) => FinalizeStatsOutcome::Warning(format!(
            "wrote scoped {} without auxiliary daemon timings: {warning}",
            session.session_stats_path.display()
        )),
        None => FinalizeStatsOutcome::Ok,
    }
}
