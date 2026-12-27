use super::super::report::zccache_analyze_failure_note;
use super::super::{output_snippet, ANALYZE_NOTE_LIMIT};
use super::{
    classify_compile_stats_error, clear_session_artifacts, compilation_delta,
    compute_session_stats, finalize_build_session_stats_classified,
    finalize_build_session_stats_with, key_session_stats, session_baseline_path,
    validate_session_id, CompileStatsQueryError, FinalizeStatsOutcome,
};

fn compile_stats(total_compilations: u64) -> crate::daemon::protocol::CompileStatsInfo {
    crate::daemon::protocol::CompileStatsInfo {
        total_compilations,
        ..Default::default()
    }
}

#[test]
fn scoped_stats_ignore_other_builds_but_keep_isolated_timings() {
    let mut ours = compile_stats(13);
    ours.cache_hits = 7;
    ours.non_cacheable = 6;
    let mut all = compile_stats(23);
    all.cache_hits = 7;
    all.cache_misses = 4;
    all.non_cacheable = 12;
    all.time_saved_ms = 9000;
    let baseline = compile_stats(0);
    let overlap = super::scoped_session_stats(&ours, &baseline, Some(&all)).unwrap();
    assert_eq!(overlap.hits, Some(7));
    assert_eq!(overlap.misses, Some(0));
    assert_eq!(overlap.non_cacheable, Some(6));
    assert_eq!(overlap.compilations, Some(13));
    assert_eq!(overlap.time_saved_ms, Some(0));

    all = ours.clone();
    all.time_saved_ms = 1234;
    let isolated = super::scoped_session_stats(&ours, &baseline, Some(&all)).unwrap();
    assert_eq!(isolated.time_saved_ms, Some(1234));
}

#[test]
fn session_ids_cannot_escape_baseline_or_archive_directories() {
    for invalid in [
        "",
        ".",
        "..",
        "../escape",
        "nested/path",
        r"nested\path",
        "contains space",
    ] {
        assert!(
            validate_session_id(invalid).is_err(),
            "{invalid:?} must be rejected"
        );
    }
    let root = std::path::Path::new("/cache");
    assert_eq!(
        session_baseline_path(root, "build-1.main_ok").expect("valid id"),
        root.join("logs/session-build-1.main_ok.baseline.json")
    );
}

#[test]
fn compilation_delta_accepts_monotonic_zero_and_nonzero_counts() {
    assert_eq!(
        compilation_delta(&compile_stats(41), &compile_stats(41)),
        Some(0)
    );
    assert_eq!(
        compilation_delta(&compile_stats(41), &compile_stats(44)),
        Some(3)
    );
}

#[test]
fn compilation_delta_rejects_daemon_counter_reset() {
    assert_eq!(
        compilation_delta(&compile_stats(41), &compile_stats(0)),
        None,
        "a daemon restart must be unproven, never misreported as zero compiles"
    );
}

/// soldr#3540: whatever a finalize writes must carry the id of the
/// session that finalized it — the file name is fixed, so the key is the
/// only thing that lets a later front door refuse these numbers as stale.
#[test]
fn session_stats_are_keyed_to_the_session_that_wrote_them() {
    let mut baseline = compile_stats(10);
    baseline.cache_hits = 400;
    baseline.cache_misses = 9;
    let mut current = compile_stats(460);
    current.cache_hits = 442;
    current.cache_misses = 9;
    let stats = compute_session_stats(Some(&baseline), Some(&current)).expect("stats");
    let keyed = key_session_stats(stats, "build-session-7f3a");
    assert_eq!(keyed.session_id.as_deref(), Some("build-session-7f3a"));
    assert_eq!(keyed.status.as_deref(), Some("ok"));
    assert_eq!(keyed.hits, Some(42));
    assert_eq!(keyed.misses, Some(0));
}

#[test]
fn session_stats_diff_phase_profile_counters() {
    let mut baseline = compile_stats(10);
    baseline.staged_profile = Some(crate::daemon::protocol::StagedProfileInfo {
        counters: [("published".to_string(), 3)].into(),
        timings_ns: [("publish".to_string(), 100)].into(),
        bytes: [("copied".to_string(), 20)].into(),
        failures: Default::default(),
    });
    let mut current = compile_stats(15);
    current.staged_profile = Some(crate::daemon::protocol::StagedProfileInfo {
        counters: [("published".to_string(), 7), ("salvaged".to_string(), 1)].into(),
        timings_ns: [("publish".to_string(), 160)].into(),
        bytes: [("copied".to_string(), 45)].into(),
        failures: [("copy".to_string(), 1)].into(),
    });

    let stats = compute_session_stats(Some(&baseline), Some(&current)).expect("stats");
    let staged = stats
        .phase_profile
        .as_ref()
        .and_then(|profile| profile.staged.as_ref())
        .expect("staged profile");
    assert_eq!(staged.counters.get("published").copied(), Some(4));
    assert_eq!(staged.counters.get("salvaged").copied(), Some(1));
    assert_eq!(staged.timings_ns.get("publish").copied(), Some(60));
    assert_eq!(staged.bytes.get("copied").copied(), Some(25));
    assert_eq!(staged.failures.get("copy").copied(), Some(1));
}

#[test]
fn clear_session_artifacts_removes_existing_files_only() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let zccache_dir = tmp.path();
    std::fs::create_dir_all(zccache_dir.join("logs")).expect("logs dir");

    // Only the log file exists; the journal and stats files are absent.
    let log = crate::cache_lib::session_log_path(zccache_dir);
    std::fs::write(&log, b"hello").expect("write log");

    let removed = clear_session_artifacts(zccache_dir).expect("clear");
    assert!(removed, "expected at least one file to be removed");
    assert!(!log.exists(), "log file should be gone");

    // Calling again on an empty state must succeed and report nothing
    // removed (idempotency contract for `session-end --clear`).
    let removed_again = clear_session_artifacts(zccache_dir).expect("clear-twice");
    assert!(!removed_again, "second clear should be a no-op");
}

#[test]
fn output_snippet_omits_empty_output() {
    assert_eq!(output_snippet(b""), None);
    assert_eq!(output_snippet(b" \n\t "), None);
}

#[test]
fn output_snippet_compacts_whitespace() {
    assert_eq!(
        output_snippet(b"  first line\n\nsecond\tline  ").as_deref(),
        Some("first line second line")
    );
}

#[test]
fn output_snippet_truncates_long_output() {
    let output = "x".repeat(ANALYZE_NOTE_LIMIT + 10);
    let snippet = output_snippet(output.as_bytes()).unwrap();
    assert_eq!(snippet.chars().count(), ANALYZE_NOTE_LIMIT + 3);
    assert!(snippet.ends_with("..."));
}

#[test]
fn zccache_analyze_failure_note_includes_stdout_and_stderr() {
    let note = zccache_analyze_failure_note(
        Some(1),
        br#"{"status":"error","error":"bad input"}"#,
        b"expected compile journal JSONL\n",
    );
    assert!(note.contains("rollups: zccache analyze exited with status Some(1)"));
    assert!(note.contains("stderr: expected compile journal JSONL"));
    assert!(note.contains(r#"stdout: {"status":"error","error":"bad input"}"#));
}

/// soldr#4982: `finalize_build_session_stats` must diagnose unreachable daemon
/// / missing scoped stats loudly instead of returning silently with no
/// `last-session-stats.json`.
#[test]
fn finalize_build_session_stats_reports_unreachable_daemon_loudly() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let logs = tmp.path().join("logs");
    std::fs::create_dir_all(&logs).expect("logs dir");
    let session = crate::build_cache_session::BuildCacheSession {
        cache_dir: tmp.path().to_path_buf(),
        session_id: "sess-4982".to_string(),
        session_log_path: logs.join("session.log"),
        session_stats_path: logs.join("last-session-stats.json"),
        journal_path: logs.join("compile_journal.jsonl"),
        fresh_units: Default::default(),
        final_stats: std::sync::OnceLock::new(),
    };

    let err = finalize_build_session_stats_with(&session, None, || {
        Err("daemon socket /tmp/missing.sock unreachable: NotRunning".to_string())
    })
    .expect_err("missing scoped stats must surface a diagnostic");
    assert!(
        err.contains("last-session-stats.json") && err.contains("NotRunning"),
        "expected loud daemon-unreachable diagnostic, got: {err}"
    );
    assert!(!session.session_stats_path.exists());
}

/// soldr#5437: when the daemon IS reachable and `BuildSessionEnd` returned no
/// compile stats (e.g., zero-compile / non-compiler / nested dylint session),
/// do not emit a stderr warning.
#[test]
fn finalize_build_session_stats_is_silent_when_daemon_reachable_without_scoped_stats() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let logs = tmp.path().join("logs");
    std::fs::create_dir_all(&logs).expect("logs dir");
    let session = crate::build_cache_session::BuildCacheSession {
        cache_dir: tmp.path().to_path_buf(),
        session_id: "sess-5437-empty".to_string(),
        session_log_path: logs.join("session.log"),
        session_stats_path: logs.join("last-session-stats.json"),
        journal_path: logs.join("compile_journal.jsonl"),
        fresh_units: Default::default(),
        final_stats: std::sync::OnceLock::new(),
    };

    finalize_build_session_stats_with(&session, None, || Ok(compile_stats(0)))
        .expect("reachable daemon returning no scoped stats must not warn");
    assert!(!session.session_stats_path.exists());
}

/// soldr#4982: when scoped stats are present but auxiliary `compile_stats`
/// fails, `last-session-stats.json` is still persisted AND the daemon query
/// failure is reported rather than swallowed.
#[test]
fn finalize_build_session_stats_persists_scoped_and_reports_daemon_stats_error() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let logs = tmp.path().join("logs");
    std::fs::create_dir_all(&logs).expect("logs dir");
    let session = crate::build_cache_session::BuildCacheSession {
        cache_dir: tmp.path().to_path_buf(),
        session_id: "sess-4982-scoped".to_string(),
        session_log_path: logs.join("session.log"),
        session_stats_path: logs.join("last-session-stats.json"),
        journal_path: logs.join("compile_journal.jsonl"),
        fresh_units: Default::default(),
        final_stats: std::sync::OnceLock::new(),
    };
    let mut scoped = compile_stats(12);
    scoped.cache_hits = 10;
    scoped.cache_misses = 2;

    let warning = finalize_build_session_stats_with(&session, Some(scoped), || {
        Err("compile_stats RPC failed: connection refused".to_string())
    })
    .expect_err("auxiliary daemon compile_stats failure must be diagnosed");
    assert!(
        warning.contains("compile_stats") && warning.contains("connection refused"),
        "unexpected warning: {warning}"
    );
    assert!(
        session.session_stats_path.exists(),
        "scoped stats must still be persisted to last-session-stats.json"
    );
    let written: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(&session.session_stats_path).expect("read stats"),
    )
    .expect("json");
    assert_eq!(written["hits"], 10);
    assert_eq!(written["misses"], 2);
}

#[test]
fn cache_shutdown_persists_live_stats_and_attributes_session_id_before_archive() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let zccache_dir = tmp.path();
    std::fs::create_dir_all(zccache_dir.join("logs")).expect("logs dir");

    // Case 1 (soldr#4615): ZCCACHE_SESSION_ID is unset, last-session-stats.json is
    // missing/zero, and the live daemon served compiles. Shutdown must persist the
    // live stats and assign a real session id instead of leaving 0/0 under `no-session`.
    let mut live = compile_stats(15);
    live.cache_hits = 11;
    live.cache_misses = 4;
    let mut notes = Vec::new();
    let session_id = crate::cache::session::resolve_shutdown_session_and_persist_stats(
        zccache_dir,
        None,
        Some(&live),
        &mut notes,
    )
    .expect("persist shutdown stats")
    .expect("shutdown must attribute a non-empty session id");
    assert_ne!(session_id, "no-session");

    let stats_path = crate::cache_lib::session_stats_path(zccache_dir);
    let written: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&stats_path).expect("read stats"))
            .expect("json");
    assert_eq!(written["hits"], 11);
    assert_eq!(written["misses"], 4);
    assert_eq!(written["compilations"], 15);
    assert_eq!(written["session_id"], session_id);
}

#[test]
fn cache_shutdown_reuses_existing_session_id_from_stats_file_when_env_unset() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let zccache_dir = tmp.path();
    let stats_path = crate::cache_lib::session_stats_path(zccache_dir);
    std::fs::create_dir_all(stats_path.parent().unwrap()).expect("logs dir");
    std::fs::write(
        &stats_path,
        r#"{"status":"ok","session_id":"job-session-4615","hits":7,"misses":3,"compilations":10}"#,
    )
    .expect("write existing stats");

    let mut notes = Vec::new();
    let session_id = crate::cache::session::resolve_shutdown_session_and_persist_stats(
        zccache_dir,
        None,
        None,
        &mut notes,
    )
    .expect("resolve shutdown session");
    assert_eq!(
        session_id.as_deref(),
        Some("job-session-4615"),
        "soldr#4615: shutdown archive must reuse existing session_id instead of no-session"
    );
}

#[test]
fn cache_shutdown_computes_baseline_delta_and_removes_baseline() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let zccache_dir = tmp.path();
    let mut base = compile_stats(5);
    base.cache_hits = 4;
    base.cache_misses = 1;
    super::write_session_baseline(zccache_dir, "sess-base-4615", &base).expect("write baseline");

    let mut live = compile_stats(12);
    live.cache_hits = 9;
    live.cache_misses = 3;
    let mut notes = Vec::new();
    let session_id = crate::cache::session::resolve_shutdown_session_and_persist_stats(
        zccache_dir,
        Some("sess-base-4615"),
        Some(&live),
        &mut notes,
    )
    .expect("persist delta");
    assert_eq!(session_id.as_deref(), Some("sess-base-4615"));
    assert!(
        super::read_session_baseline(zccache_dir, "sess-base-4615").is_none(),
        "baseline must be consumed on shutdown"
    );
    let stats_path = crate::cache_lib::session_stats_path(zccache_dir);
    let written: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&stats_path).expect("read stats"))
            .expect("json");
    assert_eq!(written["hits"], 5);
    assert_eq!(written["misses"], 2);
    assert_eq!(written["compilations"], 7);
    assert_eq!(written["session_id"], "sess-base-4615");
    assert!(written.get("fresh_units").is_none());
}

#[test]
fn finalize_and_shutdown_preserve_typed_fresh_units() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let logs = tmp.path().join("logs");
    std::fs::create_dir_all(&logs).expect("logs dir");
    let session = crate::build_cache_session::BuildCacheSession {
        cache_dir: tmp.path().to_path_buf(),
        session_id: "sess-5211-fresh".to_string(),
        session_log_path: logs.join("session.log"),
        session_stats_path: logs.join("last-session-stats.json"),
        journal_path: logs.join("compile_journal.jsonl"),
        fresh_units: std::sync::OnceLock::from(9),
        final_stats: std::sync::OnceLock::new(),
    };
    finalize_build_session_stats_with(&session, Some(compile_stats(0)), || Ok(compile_stats(0)))
        .expect("finalize fresh session");
    let written: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(&session.session_stats_path).expect("read stats"),
    )
    .expect("json");
    assert_eq!(written["fresh_units"], 9);

    let mut live = compile_stats(2);
    live.cache_hits = 2;
    let mut notes = Vec::new();
    let _ = crate::cache::session::resolve_shutdown_session_and_persist_stats(
        tmp.path(),
        Some("sess-5211-fresh"),
        Some(&live),
        &mut notes,
    )
    .expect("shutdown carries fresh_units");
    let after: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(&session.session_stats_path).expect("read stats after shutdown"),
    )
    .expect("json");
    assert_eq!(after["fresh_units"], 9);
}

/// soldr#5665: post-build `compile_stats` hitting `NotRunning` or
/// `UnexpectedEof` after a successful build whose daemon already exited cleanly
/// must classify as `CleanDaemonExit` (debug trace only, no forbidden
/// `soldr: warning:` tripping `#5437`), while unclean exits, protocol errors,
/// or failed builds still warn loudly (`#4982`).
#[test]
fn classify_compile_stats_error_distinguishes_clean_shutdown_from_real_failures() {
    use crate::daemon::client::ClientError;
    use crate::daemon::lifecycle::{
        append_lifecycle_event, record_daemon_exit, DaemonExitReason, DaemonExitRecord,
        LifecycleEventKind,
    };

    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let paths = crate::core::SoldrPaths::with_root(tmp.path().to_path_buf());
    let sock = tmp.path().join("soldr-daemon.sock");

    // No lifecycle journal -> must warn even on NotRunning.
    assert!(matches!(
        classify_compile_stats_error(&paths, &sock, &ClientError::NotRunning, true),
        CompileStatsQueryError::Warning(_)
    ));

    // Clean idle exit recorded -> NotRunning and UnexpectedEof on a successful
    // build classify as CleanDaemonExit.
    record_daemon_exit(
        &paths,
        &DaemonExitRecord::new(100, DaemonExitReason::IdleTimeout),
    );
    append_lifecycle_event(&paths, LifecycleEventKind::DiedIdle);
    assert!(matches!(
        classify_compile_stats_error(&paths, &sock, &ClientError::NotRunning, true),
        CompileStatsQueryError::CleanDaemonExit(_)
    ));
    let eof = ClientError::Io(std::io::Error::new(
        std::io::ErrorKind::UnexpectedEof,
        "eof",
    ));
    assert!(matches!(
        classify_compile_stats_error(&paths, &sock, &eof, true),
        CompileStatsQueryError::CleanDaemonExit(_)
    ));

    // Failed build -> still warns even after clean daemon exit.
    assert!(matches!(
        classify_compile_stats_error(&paths, &sock, &ClientError::NotRunning, false),
        CompileStatsQueryError::Warning(_)
    ));

    // Real protocol error -> still warns even on successful build.
    assert!(matches!(
        classify_compile_stats_error(
            &paths,
            &sock,
            &ClientError::Protocol("corrupt frame".into()),
            true,
        ),
        CompileStatsQueryError::Warning(_)
    ));

    // Unclean daemon exit (signal/crash) -> still warns loudly.
    append_lifecycle_event(&paths, LifecycleEventKind::Spawn);
    record_daemon_exit(
        &paths,
        &DaemonExitRecord::new(101, DaemonExitReason::Signal),
    );
    append_lifecycle_event(&paths, LifecycleEventKind::DiedSignalFast);
    assert!(matches!(
        classify_compile_stats_error(&paths, &sock, &ClientError::NotRunning, true),
        CompileStatsQueryError::Warning(_)
    ));
}

#[test]
fn finalize_build_session_stats_classified_suppresses_warning_only_on_clean_daemon_exit() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let logs = tmp.path().join("logs");
    std::fs::create_dir_all(&logs).expect("logs dir");
    let session = crate::build_cache_session::BuildCacheSession {
        cache_dir: tmp.path().to_path_buf(),
        session_id: "sess-5665-clean".to_string(),
        session_log_path: logs.join("session.log"),
        session_stats_path: logs.join("last-session-stats.json"),
        journal_path: logs.join("compile_journal.jsonl"),
        fresh_units: Default::default(),
        final_stats: std::sync::OnceLock::new(),
    };

    // Case 1: scoped=None + CleanDaemonExit -> CleanDaemonExit (no stderr warning).
    let outcome = finalize_build_session_stats_classified(&session, None, || {
        Err(CompileStatsQueryError::CleanDaemonExit("NotRunning".into()))
    });
    assert!(matches!(outcome, FinalizeStatsOutcome::CleanDaemonExit(_)));

    // Case 2: scoped=Some + CleanDaemonExit -> writes last-session-stats.json
    // AND returns CleanDaemonExit (no stderr warning).
    let mut scoped = compile_stats(4);
    scoped.cache_hits = 3;
    scoped.cache_misses = 1;
    let outcome = finalize_build_session_stats_classified(&session, Some(scoped), || {
        Err(CompileStatsQueryError::CleanDaemonExit(
            "UnexpectedEof".into(),
        ))
    });
    assert!(matches!(outcome, FinalizeStatsOutcome::CleanDaemonExit(_)));
    assert!(session.session_stats_path.exists());
    let written: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(&session.session_stats_path).expect("read stats"),
    )
    .expect("json");
    assert_eq!(written["hits"], 3);
    assert_eq!(written["misses"], 1);
}
