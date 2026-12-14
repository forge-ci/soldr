//! Unit tests for `cache_states` (split out to keep the module under the
//! 1000-line production-file ceiling).

use super::*;
use crate::cargo_front_door::cache_annotations::DeferredCacheDrain;

fn summary(hits: u64, misses: u64) -> BuildCacheSummary {
    BuildCacheSummary {
        hits,
        misses,
        non_cacheable: 0,
        errors: 0,
        compilations: hits + misses,
        time_saved_ms: 12_300,
    }
}

#[test]
fn stats_plain_lists_hits_misses_rate_saved() {
    let msg = cache_stats_message(&summary(42, 8), false).expect("stats present");
    assert!(msg.contains("42 HIT"), "got {msg:?}");
    assert!(msg.contains("8 MISS"), "got {msg:?}");
    assert!(msg.contains("84% hit"), "got {msg:?}");
    assert!(msg.contains("saved 12.3s"), "got {msg:?}");
    assert!(!msg.contains('\u{1b}'), "plain must carry no ANSI: {msg:?}");
}

#[test]
fn stats_colors_hit_green_miss_yellow() {
    let msg = cache_stats_message(&summary(42, 8), true).expect("stats present");
    assert!(
        msg.contains("\u{1b}[32m42 HIT\u{1b}[0m"),
        "hit must be green: {msg:?}"
    );
    assert!(
        msg.contains("\u{1b}[33m8 MISS\u{1b}[0m"),
        "miss must be yellow: {msg:?}"
    );
}

#[test]
fn stats_none_when_nothing_compiled() {
    assert!(cache_stats_message(&summary(0, 0), false).is_none());
}

/// soldr#3540 part 1: `last-session-stats.json` is a fixed name, and a
/// finalize that no-ops (daemon unreachable at end of build) leaves the
/// previous invocation's numbers on disk. A file keyed to another
/// session must read as stale — never as this build's stats.
#[test]
fn stats_file_from_an_earlier_session_is_not_reported_as_this_sessions() {
    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let path = dir.path().join("last-session-stats.json");
    std::fs::write(
            &path,
            r#"{"status":"ok","session_id":"session-previous","hits":451,"misses":0,"compilations":451,"time_saved_ms":12300}"#,
        )
        .expect("write stats");

    assert!(
        matches!(
            read_build_cache_summary(&path, "session-current"),
            SessionStatsRead::Stale
        ),
        "another session's file must be stale, not this build's stats"
    );
    assert!(
        read_build_cache_summary(&path, "session-current")
            .fresh()
            .is_none(),
        "a stale file must not hand a summary to the journal-tail wait"
    );
    assert!(
        stale_stats_message().contains("no stats for this session"),
        "stale stats must be reported as such: {}",
        stale_stats_message()
    );

    // The very same file is fresh for the session that wrote it.
    assert!(
        matches!(
            read_build_cache_summary(&path, "session-previous"),
            SessionStatsRead::Fresh(summary) if summary.hits == 451 && summary.misses == 0
        ),
        "the writing session's own read must be fresh"
    );
}

/// soldr#3540: a body written before the session key existed carries no
/// attribution at all, so it is equally unreportable as this build's.
#[test]
fn an_unkeyed_stats_file_is_stale_not_this_sessions() {
    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let path = dir.path().join("last-session-stats.json");
    std::fs::write(
        &path,
        r#"{"status":"ok","hits":451,"misses":0,"compilations":451}"#,
    )
    .expect("write stats");

    assert!(matches!(
        read_build_cache_summary(&path, "session-current"),
        SessionStatsRead::Stale
    ));
}

#[test]
fn an_absent_stats_file_is_missing_not_stale() {
    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let path = dir.path().join("last-session-stats.json");
    assert!(matches!(
        read_build_cache_summary(&path, "session-current"),
        SessionStatsRead::Missing
    ));
    assert!(read_build_cache_summary(&path, "session-current")
        .fresh()
        .is_none());
}

/// A journal chunk carrying: a hit with `--crate-name X`, a miss with the
/// `--crate-name=X` spelling, a `link_hit`, an `error` (skipped), a record
/// with no crate name (skipped), and a malformed line (skipped).
const CHUNK: &str = concat!(
    r#"{"outcome":"hit","args":["--crate-name","serde","src/lib.rs"],"session_id":null}"#,
    "\n",
    r#"{"outcome":"miss","args":["--crate-name=soldr_cli","src/lib.rs"],"cwd":"C:\\repo"}"#,
    "\n",
    r#"{"outcome":"link_hit","args":["--crate-name","tokio"]}"#,
    "\n",
    r#"{"outcome":"error","args":["--crate-name","broken"]}"#,
    "\n",
    r#"{"outcome":"miss","args":["--print","cfg"]}"#,
    "\n",
    "this is not json",
    "\n",
);

fn render_journal_chunk(chunk: &str, use_color: bool) -> Vec<String> {
    parse_journal_chunk(chunk)
        .iter()
        .map(|unit| render_line(&unit.crate_name, unit.outcome, use_color))
        .collect()
}

#[test]
fn journal_chunk_renders_only_hit_miss_with_a_crate_name() {
    let lines = render_journal_chunk(CHUNK, false);
    assert_eq!(
        lines,
        vec![
            "soldr[cache] serde [HIT!]".to_string(),
            "soldr[cache] soldr_cli [MISS]".to_string(),
            "soldr[cache] tokio [HIT!]".to_string(),
        ],
        "error/no-crate-name/malformed rows must be skipped"
    );
}

#[test]
fn journal_chunk_colorizes_tags() {
    let lines = render_journal_chunk(CHUNK, true);
    assert!(lines[0].contains("\u{1b}[32m[HIT!]\u{1b}[0m"), "{lines:?}");
    assert!(lines[1].contains("\u{1b}[33m[MISS]\u{1b}[0m"), "{lines:?}");
}

/// soldr#3540 part 2: zccache journals the compiles it refuses by design
/// (PGO inputs, ...) as a plain `miss` whose
/// `miss_reason` is `uncacheable_input` — zackees/zccache#1865. Printing
/// those yellow `[MISS]` claimed the cache was failing on the 17 units of
/// a `cargo test --no-run` when it was working as intended.
#[test]
fn uncacheable_passthrough_misses_render_as_not_cacheable_not_miss() {
    let chunk = concat!(
        r#"{"outcome":"miss","miss_reason":"uncacheable_input","args":["--crate-name","harness_one"]}"#,
        "\n",
        r#"{"outcome":"link_miss","miss_reason":"uncacheable_input","args":["--crate-name","harness_two"]}"#,
        "\n",
        r#"{"outcome":"miss","miss_reason":"context_not_found","args":["--crate-name","genuine_miss"]}"#,
        "\n",
    );
    let lines = render_journal_chunk(chunk, false);
    assert_eq!(
        lines,
        vec![
            "soldr[cache] harness_one [NC]".to_string(),
            "soldr[cache] harness_two [NC]".to_string(),
            "soldr[cache] genuine_miss [MISS]".to_string(),
        ],
        "a passthrough must render [NC]; only a real miss renders [MISS]"
    );
    assert!(
        !lines[0].contains("[MISS]"),
        "the passthrough line must not carry MISS: {:?}",
        lines[0]
    );
}

#[test]
fn not_cacheable_is_dim_and_miss_stays_yellow() {
    let chunk = concat!(
        r#"{"outcome":"miss","miss_reason":"uncacheable_input","args":["--crate-name","passthrough"]}"#,
        "\n",
        r#"{"outcome":"miss","miss_reason":"input_fingerprint_mismatch","args":["--crate-name","changed"]}"#,
        "\n",
    );
    let lines = render_journal_chunk(chunk, true);
    assert!(
        lines[0].contains("\u{1b}[2m[NC]\u{1b}[0m"),
        "not-cacheable must be dim: {:?}",
        lines[0]
    );
    assert!(
        lines[1].contains("\u{1b}[33m[MISS]\u{1b}[0m"),
        "a real miss must stay yellow: {:?}",
        lines[1]
    );
}

/// soldr#3540 part 2: outcome strings outside zccache's hit/miss set are
/// skipped, never folded into `[MISS]`.
#[test]
fn outcomes_outside_the_hit_miss_set_are_never_rendered_as_miss() {
    let chunk = concat!(
        r#"{"outcome":"cached_error","args":["--crate-name","cached_broken"]}"#,
        "\n",
        r#"{"outcome":"error","args":["--crate-name","failed"]}"#,
        "\n",
    );
    let lines = render_journal_chunk(chunk, false);
    assert!(lines.is_empty(), "nothing else may render: {lines:?}");
}

#[test]
fn enabled_defaults_on_and_env_disables() {
    // The env var is process-global; assert both directions without
    // leaving it set for other tests in this binary. An agent session
    // exports SOLDR_PORCELAIN, which also silences this surface.
    let _lock = crate::TEST_PROCESS_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _porcelain = crate::EnvVarGuard::remove(crate::core::EnvKey::SoldrPorcelain);
    crate::core::EnvKey::SoldrNoCacheStates.remove_var();
    assert!(enabled(), "on by default");
    crate::core::EnvKey::SoldrNoCacheStates.set_var("1");
    assert!(!enabled(), "disabled by SOLDR_NO_CACHE_STATES=1");
    crate::core::EnvKey::SoldrNoCacheStates.remove_var();
}

#[test]
fn a_partial_trailing_line_is_held_until_its_newline() {
    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let path = dir.path().join("compile_journal.jsonl");
    std::fs::write(
        &path,
        concat!(
            r#"{"outcome":"hit","args":["--crate-name","alpha"]}"#,
            "\n",
            r#"{"outcome":"miss","args":["--crate-name","beta"]}"#, // no trailing \n
        ),
    )
    .expect("write journal");

    let mut reader = JournalReader {
        journal_path: path.clone(),
        offset: 0,
        pending: Vec::new(),
        resolved: 0,
        grace: FINAL_RECORD_GRACE,
        use_color: false,
        stamp_from: None,
        lines: ScopedLines::new(BuildScope::default()),
        sink: CacheLineSink::Stderr,
    };
    reader.drain();
    // Only the complete first record is consumed for rendering; the
    // partial `beta` line stays pending, but the offset still advances past
    // all bytes read so the next poll does not re-read them.
    assert_eq!(reader.offset, std::fs::metadata(&path).unwrap().len());
    let held = String::from_utf8_lossy(&reader.pending);
    assert!(held.contains("beta"), "partial line held: {held:?}");
    assert!(!held.contains("alpha"), "complete line drained: {held:?}");
    assert_eq!(reader.resolved, 1, "only the complete record is counted");
}

fn unit(crate_name: &str, out_dir: Option<&str>) -> JournalUnit {
    JournalUnit {
        crate_name: crate_name.to_string(),
        outcome: Outcome::Miss,
        out_dir: out_dir.map(PathBuf::from),
    }
}

fn scope(roots: &[&str]) -> BuildScope {
    BuildScope {
        roots: roots.iter().map(PathBuf::from).collect(),
    }
}

#[test]
fn a_unit_carries_its_out_dir_in_either_spelling() {
    let units = parse_journal_chunk(concat!(
        r#"{"outcome":"miss","args":["--crate-name","a","--out-dir","/ws/target/debug/deps"]}"#,
        "\n",
        r#"{"outcome":"hit","args":["--crate-name=b","--out-dir=/ws/target/debug/build/b-1/out"]}"#,
        "\n",
    ));
    assert_eq!(
        units.iter().map(|u| u.out_dir.clone()).collect::<Vec<_>>(),
        vec![
            Some(PathBuf::from("/ws/target/debug/deps")),
            Some(PathBuf::from("/ws/target/debug/build/b-1/out")),
        ]
    );
}

/// soldr#3143, as measured: a cold two-crate build printed a third `[MISS]`
/// for `running_process_platform_internal`, compiled by another repository
/// into its own `target/` on the same daemon, while the summary correctly
/// said 2 MISS.
#[test]
fn another_builds_units_are_dropped_once_this_builds_target_is_confirmed() {
    let mut lines = ScopedLines::new(scope(&["/ws/target"]));
    let foreign = unit(
        "running_process_platform_internal",
        Some("/other/target/debug/deps"),
    );
    assert_eq!(
        lines.accept(&foreign, false),
        None,
        "held before confirmation"
    );
    assert_eq!(
        lines.accept(&unit("a", Some("/ws/target/debug/deps")), false),
        Some("soldr[cache] a [MISS]".to_string())
    );
    assert_eq!(
        lines.accept(&foreign, false),
        None,
        "dropped after confirmation"
    );
    assert!(
        lines.finish().is_empty(),
        "held foreign lines are discarded"
    );
}

/// The guarantee that makes the filter safe: a scope that never matches is
/// a wrong resolution, and every held line is released at the end.
#[test]
fn a_scope_that_never_matches_loses_no_lines() {
    let mut lines = ScopedLines::new(scope(&["/ws/target"]));
    assert_eq!(
        lines.accept(&unit("a", Some("/elsewhere/deps")), false),
        None
    );
    assert_eq!(
        lines.accept(&unit("b", Some("/elsewhere/deps")), false),
        None
    );
    assert_eq!(
        lines.finish(),
        vec![
            "soldr[cache] a [MISS]".to_string(),
            "soldr[cache] b [MISS]".to_string()
        ]
    );
}

#[test]
fn an_unscoped_or_unattributable_unit_prints_immediately() {
    let mut unscoped = ScopedLines::new(BuildScope::default());
    assert!(unscoped
        .accept(&unit("a", Some("/anywhere/deps")), false)
        .is_some());
    let mut scoped = ScopedLines::new(scope(&["/ws/target"]));
    assert!(scoped.accept(&unit("b", None), false).is_some());
    assert!(
        !scoped.confirmed,
        "an unattributable unit proves nothing about the scope"
    );
}

/// A deferred-sink tail over `journal` with a grace so long that only the
/// expected-record count can end the final drain inside a test's lifetime.
fn tail_with_long_grace(
    journal: &Path,
) -> (
    TailEnv,
    CacheStateTail,
    crate::cargo_front_door::cache_annotations::DeferredCacheLines,
) {
    let lock = crate::TEST_PROCESS_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let guards = vec![
        crate::EnvVarGuard::remove(crate::core::EnvKey::SoldrPorcelain),
        crate::EnvVarGuard::remove(crate::core::EnvKey::SoldrNoCacheStates),
    ];
    let sink = CacheLineSink::for_capture(true);
    let buffer = sink.deferred().expect("porcelain defers");
    let tail = CacheStateTail::start_with_grace(
        journal.to_path_buf(),
        0,
        None,
        BuildScope::default(),
        sink,
        Duration::from_secs(600),
    )
    .expect("tail started");
    ((guards, lock), tail, buffer)
}

/// The env guards a test tail needs, restored before the lock is released.
type TailEnv = (Vec<crate::EnvVarGuard>, std::sync::MutexGuard<'static, ()>);

/// soldr#4633 RED -> GREEN: a session that resolved no compiles (a no-op
/// build) owes the tail nothing, so the join after Cargo exits must not wait
/// out a grace period. Before soldr#4633 the stop always cost a poll interval
/// plus a fixed 100 ms grace; with a 600 s grace the old shape would hang here.
#[test]
fn a_session_with_no_compiles_finishes_without_the_grace() {
    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let journal = dir.path().join("compile_journal.jsonl");
    std::fs::write(&journal, "").expect("write journal");
    let (_guards, tail, _buffer) = tail_with_long_grace(&journal);
    let started = Instant::now();
    tail.request_stop();
    tail.finish(Some(0));
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(10),
        "a no-op session must not wait for the final-record grace: {elapsed:?}"
    );
}

/// The point of the grace survives: the daemon journals asynchronously, so a
/// record that lands after Cargo exited is still read and printed before the
/// tail finishes, and the expected count is what ends the wait.
#[test]
fn a_record_landing_after_the_stop_is_still_printed() {
    use std::io::Write as _;
    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let journal = dir.path().join("compile_journal.jsonl");
    std::fs::write(
        &journal,
        concat!(r#"{"outcome":"hit","args":["--crate-name","early"]}"#, "\n"),
    )
    .expect("write journal");
    let (_guards, tail, buffer) = tail_with_long_grace(&journal);
    tail.request_stop();
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&journal)
        .expect("open journal");
    file.write_all(
        concat!(r#"{"outcome":"miss","args":["--crate-name","late"]}"#, "\n").as_bytes(),
    )
    .expect("append late record");
    drop(file);
    let started = Instant::now();
    tail.finish(Some(2));
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "the expected count, not the 600 s grace, must end the wait"
    );
    let plain: Vec<String> = buffer
        .drain()
        .lines
        .iter()
        .map(|line| super::super::porcelain_errors::without_ansi(line).into_owned())
        .collect();
    assert_eq!(
        plain,
        vec![
            "soldr[cache] early [HIT!]".to_string(),
            "soldr[cache] late [MISS]".to_string(),
        ]
    );
}

/// Records without a crate name (version probes) and passthroughs still count
/// toward the session total; errors and unknown outcomes do not.
#[test]
fn the_resolved_count_matches_the_session_summary_buckets() {
    let (units, resolved) = parse_journal_chunk_counted(concat!(
        r#"{"outcome":"hit","args":["--crate-name","a"]}"#,
        "\n",
        r#"{"outcome":"miss","miss_reason":"uncacheable_input","args":["--crate-name","b"]}"#,
        "\n",
        r#"{"outcome":"link_miss","args":["--print","cfg"]}"#,
        "\n",
        r#"{"outcome":"error","args":["--crate-name","c"]}"#,
        "\n",
    ));
    assert_eq!(units.len(), 2);
    assert_eq!(resolved, 3);
    let summary = BuildCacheSummary {
        hits: 1,
        misses: 1,
        non_cacheable: 1,
        errors: 1,
        compilations: 4,
        time_saved_ms: 0,
    };
    assert_eq!(expected_records(&summary), 3);
}
