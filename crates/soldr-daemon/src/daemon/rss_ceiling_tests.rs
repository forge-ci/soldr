//! Unit tests for [`super`] (the daemon/broker RSS ceiling watchdog). Lives in
//! a sibling file referenced via `#[path]` so `rss_ceiling.rs` stays under the
//! 1000-LOC production ceiling.

use super::*;

#[test]
fn ceiling_parser_accepts_only_positive_integers() {
    assert_eq!(parse_ceiling_bytes(Some("536870912")), Some(536_870_912));
    assert_eq!(parse_ceiling_bytes(Some("  1024  ")), Some(1024));
}

#[test]
fn ceiling_parser_rejects_unset_zero_and_garbage() {
    assert_eq!(
        parse_ceiling_bytes(None),
        None,
        "unset must mean no ceiling"
    );
    assert_eq!(
        parse_ceiling_bytes(Some("0")),
        None,
        "a 0 ceiling is not a useful ceiling"
    );
    assert_eq!(parse_ceiling_bytes(Some("")), None);
    assert_eq!(parse_ceiling_bytes(Some("not-a-number")), None);
    assert_eq!(
        parse_ceiling_bytes(Some("-5")),
        None,
        "negative bytes cannot parse as u64"
    );
}

#[test]
fn status_round_trips_through_json() {
    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let paths = SoldrPaths::with_root(dir.path().to_path_buf());
    assert!(read_status(&paths).is_none(), "no status written yet");

    let status = RssCeilingStatus {
        schema_version: SCHEMA_VERSION,
        pid: 4242,
        ceiling_bytes: 512 << 20,
        last_rss_bytes: 100 << 20,
        peak_rss_bytes: 150 << 20,
        sample_count: 7,
        breached: false,
        first_breach_at_ms: None,
        mimalloc_heap_committed_bytes: Some(90 << 20),
        mimalloc_stats_detailed: false,
        updated_at_ms: 1_700_000_000_000,
        vm_rss_bytes: Some(200 << 20),
        rss_anon_bytes: Some(100 << 20),
        rss_file_bytes: Some(100 << 20),
        rss_shmem_bytes: Some(0),
    };
    write_status(&paths, &status).expect("write status");
    assert_eq!(read_status(&paths), Some(status));

    // Backwards compatibility: a pre-#5009 status JSON without vm_rss_bytes /
    // rss_* breakdown fields still deserializes cleanly with `None`.
    let legacy_json = r#"{
        "schema_version": 1,
        "pid": 4242,
        "ceiling_bytes": 536870912,
        "last_rss_bytes": 104857600,
        "peak_rss_bytes": 157286400,
        "sample_count": 7,
        "breached": false,
        "first_breach_at_ms": null,
        "mimalloc_heap_committed_bytes": 94371840,
        "mimalloc_stats_detailed": false,
        "updated_at_ms": 1700000000000
    }"#;
    let legacy: RssCeilingStatus =
        serde_json::from_str(legacy_json).expect("legacy RssCeilingStatus deserializes");
    assert_eq!(legacy.vm_rss_bytes, None);
    assert_eq!(legacy.rss_anon_bytes, None);
    assert_eq!(legacy.rss_file_bytes, None);
    assert_eq!(legacy.rss_shmem_bytes, None);
}

/// Exercises the real sampling logic end to end -- detection, mimalloc
/// counter attachment, and the one-shot `!status.breached` guard --
/// without ever reaching `die_on_breach`'s `std::process::exit`. A
/// 1-byte ceiling breaches on the very first readable sample (any live
/// process holds more than one byte of RSS).
#[test]
fn sample_tick_detects_a_breach_and_attaches_mimalloc_counters() {
    let pid = std::process::id();
    let mut status = RssCeilingStatus {
        schema_version: SCHEMA_VERSION,
        pid,
        ceiling_bytes: 1,
        ..Default::default()
    };

    let first = sample_tick(pid, 1, &mut status);
    assert!(
        matches!(first, Tick::Breach { .. }),
        "a 1-byte ceiling must breach on the first readable sample"
    );
    assert!(status.breached);
    assert!(status.first_breach_at_ms.is_some());
    assert!(status.sample_count >= 1);
    assert!(
        status.peak_rss_bytes > 1,
        "peak RSS must exceed the 1-byte ceiling: {status:?}"
    );
    assert!(
        status.mimalloc_heap_committed_bytes.is_some(),
        "mimalloc counters must be attached even though the sampled profiler \
         was never started: {status:?}"
    );

    // The second tick must not re-report a breach: `!status.breached`
    // in `run_watchdog` guards `die_on_breach`
    // from being invoked twice for the same watchdog's lifetime.
    let second = sample_tick(pid, 1, &mut status);
    assert!(
        matches!(second, Tick::Continue),
        "a second tick past the first breach must not report Breach again"
    );
}

#[test]
fn sample_tick_skips_an_unreadable_pid_without_touching_status() {
    // PID 0 is never a real process on Linux/macOS, so the platform RSS
    // reader must return `None` rather than a bogus zero reading.
    let mut status = RssCeilingStatus {
        schema_version: SCHEMA_VERSION,
        pid: 0,
        ceiling_bytes: 1,
        ..Default::default()
    };
    let tick = sample_tick(0, 1, &mut status);
    assert!(matches!(tick, Tick::Unreadable));
    assert_eq!(status.sample_count, 0, "an unreadable tick must not count");
}

#[test]
fn file_backed_mmap_rss_does_not_breach_ceiling_but_anon_growth_does() {
    const CEILING_512_MIB: u64 = 512 << 20;
    // Exact capture from forge-ci/soldr#5009 (CI job 152230312575):
    // VmRSS = 536296 kB (523.7 MiB), RssAnon = 18884 kB (18.4 MiB),
    // RssFile = 517412 kB (505.3 MiB), RssShmem = 0 kB.
    let mmap_heavy = crate::platform::host::resources::ProcessMemoryUsage {
        vm_rss_bytes: 536_296 * 1024,
        private_bytes: 18_884 * 1024,
        rss_anon_bytes: Some(18_884 * 1024),
        rss_file_bytes: Some(517_412 * 1024),
        rss_shmem_bytes: Some(0),
    };
    let mut status = RssCeilingStatus {
        schema_version: SCHEMA_VERSION,
        pid: 12819,
        ceiling_bytes: CEILING_512_MIB,
        ..Default::default()
    };

    let tick = sample_tick_with_usage(Some(mmap_heavy), CEILING_512_MIB, &mut status);
    assert!(
        matches!(tick, Tick::Continue),
        "505 MiB RssFile with 18.4 MiB RssAnon must stay below a 512 MiB ceiling"
    );
    assert!(!status.breached);
    assert_eq!(status.last_rss_bytes, 18_884 * 1024);
    assert_eq!(status.peak_rss_bytes, 18_884 * 1024);
    assert_eq!(status.vm_rss_bytes, Some(536_296 * 1024));
    assert_eq!(status.rss_anon_bytes, Some(18_884 * 1024));
    assert_eq!(status.rss_file_bytes, Some(517_412 * 1024));
    assert_eq!(status.rss_shmem_bytes, Some(0));

    // Genuine private anonymous growth above 512 MiB must still breach.
    let anon_leak = crate::platform::host::resources::ProcessMemoryUsage {
        vm_rss_bytes: 545_000 * 1024,
        private_bytes: 530_000 * 1024,
        rss_anon_bytes: Some(530_000 * 1024),
        rss_file_bytes: Some(15_000 * 1024),
        rss_shmem_bytes: Some(0),
    };
    let breach = sample_tick_with_usage(Some(anon_leak), CEILING_512_MIB, &mut status);
    assert!(
        matches!(
            breach,
            Tick::Breach {
                rss_bytes,
                peak_rss_bytes,
                ..
            } if rss_bytes == 530_000 * 1024 && peak_rss_bytes == 530_000 * 1024
        ),
        "530000 kB RssAnon must trigger Tick::Breach at a 512 MiB ceiling"
    );
    assert!(status.breached);
}

/// `write_breach_dump` is the artifact soldr#3057 is actually about:
/// this proves every file it promises exists and is non-empty JSON
/// where JSON is promised, without going anywhere near
/// `std::process::exit`.
#[test]
fn write_breach_dump_produces_every_promised_artifact() {
    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let paths = SoldrPaths::with_root(dir.path().to_path_buf());
    let pid = std::process::id();

    let summary = write_breach_dump_for_test(
        &paths,
        ProcessRole::Daemon,
        pid,
        512 << 20,
        600 << 20,
        700 << 20,
    )
    .expect("write_breach_dump must succeed under a writable tempdir");

    assert_eq!(
        BREACH_SCHEMA_VERSION, 3,
        "soldr#3053 bumped the breach schema to add forensics artifacts"
    );
    assert_eq!(summary.schema_version, BREACH_SCHEMA_VERSION);
    assert_eq!(summary.pid, pid);
    assert_eq!(summary.role, ProcessRole::Daemon);
    assert!(summary
        .dump_dir
        .starts_with(paths.cache.join("soldr-daemon")));
    assert!(summary.dump_dir.is_dir(), "dump dir must exist on disk");

    // mimalloc-stats.json and summary.json are unconditional.
    let stats_body =
        std::fs::read_to_string(&summary.mimalloc_stats_path).expect("read mimalloc-stats.json");
    let _: serde_json::Value =
        serde_json::from_str(&stats_body).expect("mimalloc-stats.json must be valid JSON");

    let summary_body =
        std::fs::read_to_string(summary.dump_dir.join("summary.json")).expect("read summary.json");
    let round_tripped: BreachSummary =
        serde_json::from_str(&summary_body).expect("summary.json must round-trip");
    assert_eq!(round_tripped.pid, pid);
    assert_eq!(round_tripped.ceiling_bytes, 512 << 20);
    assert_eq!(round_tripped.peak_rss_bytes, 700 << 20);

    // /proc is Linux-only; assert the field is populated where the
    // source exists and explicitly absent (not merely unwritten)
    // everywhere else. Probed at runtime, not via `#[cfg(target_os)]`,
    // for the same soldr#2493 boundary reason as `copy_proc_snapshot`.
    if Path::new("/proc/self/status").is_file() {
        let status_path = summary.proc_status_path.expect("/proc/self/status copy");
        assert!(status_path.is_file());
    } else {
        assert!(summary.proc_status_path.is_none());
    }
    if Path::new("/proc/self/smaps_rollup").is_file() {
        let smaps_path = summary
            .proc_smaps_rollup_path
            .expect("/proc/self/smaps_rollup copy");
        assert!(smaps_path.is_file());
    } else {
        assert!(summary.proc_smaps_rollup_path.is_none());
    }

    let cgroup_path = summary
        .cgroup_path
        .clone()
        .expect("cgroup.json must be written");
    assert_eq!(cgroup_path, summary.dump_dir.join("cgroup.json"));
    assert!(cgroup_path.is_file());

    let cgroup_body = std::fs::read_to_string(&cgroup_path).expect("read cgroup.json");
    let cgroup_json: serde_json::Value =
        serde_json::from_str(&cgroup_body).expect("cgroup.json must be valid JSON");
    for key in [
        "cgroup_current_bytes",
        "cgroup_peak_bytes",
        "cgroup_limit_bytes",
        "cgroup_limit_unbounded",
        "cgroup_swap_current_bytes",
        "cgroup_swap_limit_bytes",
        "cgroup_swap_limit_unbounded",
        "cgroup_oom_kills",
        "cgroup_pids_current",
        "cgroup_pids_limit",
        "cgroup_pids_limit_unbounded",
        "system_available_bytes",
    ] {
        assert!(
            cgroup_json.get(key).is_some(),
            "cgroup.json must carry {key} even if its value is null on a host with \
             no cgroup v2: {cgroup_json}"
        );
    }
    assert!(
        cgroup_json["in_flight_compiles"].is_array(),
        "cgroup.json must carry an in_flight_compiles array: {cgroup_json}"
    );
}

/// The registry backing `in_flight_compiles` is process-global and this
/// binary's tests run in parallel threads under nextest, so this test
/// asserts only presence/absence of ITS OWN unique `unit_key` -- never
/// the array's length, and never that it is empty -- to avoid racing
/// against other tests that register their own in-flight compiles at the
/// same time.
#[test]
fn breach_dump_names_the_compiles_that_were_in_flight() {
    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let paths = SoldrPaths::with_root(dir.path().to_path_buf());
    let pid = std::process::id();

    let _guard = crate::daemon::inflight_compiles::register(
        Some("rss-ceiling-fixture/deadbeef".to_string()),
        Some("rss_ceiling_fixture".to_string()),
    );

    let summary = write_breach_dump_for_test(&paths, ProcessRole::Daemon, pid, 1, 2, 3)
        .expect("write_breach_dump must succeed under a writable tempdir");
    let cgroup_body =
        std::fs::read_to_string(summary.cgroup_path.expect("cgroup.json must be written"))
            .expect("read cgroup.json");
    let cgroup_json: serde_json::Value =
        serde_json::from_str(&cgroup_body).expect("cgroup.json must be valid JSON");
    let in_flight = cgroup_json["in_flight_compiles"]
        .as_array()
        .expect("in_flight_compiles must be an array");
    assert!(
        in_flight
            .iter()
            .any(|entry| entry["unit_key"] == "rss-ceiling-fixture/deadbeef"
                && entry["crate_name"] == "rss_ceiling_fixture"
                && entry["elapsed_ms"].is_number()),
        "in_flight_compiles must name this test's registered compile: {in_flight:?}"
    );

    drop(_guard);

    let summary2 = write_breach_dump_for_test(&paths, ProcessRole::Daemon, pid, 1, 2, 3)
        .expect("write_breach_dump must succeed under a writable tempdir");
    let cgroup_body2 =
        std::fs::read_to_string(summary2.cgroup_path.expect("cgroup.json must be written"))
            .expect("read cgroup.json");
    let cgroup_json2: serde_json::Value =
        serde_json::from_str(&cgroup_body2).expect("cgroup.json must be valid JSON");
    let in_flight2 = cgroup_json2["in_flight_compiles"]
        .as_array()
        .expect("in_flight_compiles must be an array");
    assert!(
        !in_flight2
            .iter()
            .any(|entry| entry["unit_key"] == "rss-ceiling-fixture/deadbeef"),
        "the dropped guard's compile must no longer be in flight: {in_flight2:?}"
    );
}

#[test]
fn legible_breach_message_names_role_ceiling_peak_and_dump_path() {
    let summary = BreachSummary {
        schema_version: BREACH_SCHEMA_VERSION,
        pid: 4242,
        role: ProcessRole::Broker,
        ceiling_bytes: 512 << 20,
        last_rss_bytes: 600 << 20,
        peak_rss_bytes: 700 << 20,
        created_at_ms: 1_700_000_000_000,
        dump_dir: PathBuf::from("/tmp/example/memory-breach-1700000000000-4242"),
        heap_profile_path: Some(PathBuf::from(
            "/tmp/example/memory-breach-1700000000000-4242/heap.pprof",
        )),
        heap_profile_error: None,
        mimalloc_stats_path: PathBuf::from(
            "/tmp/example/memory-breach-1700000000000-4242/mimalloc-stats.json",
        ),
        proc_status_path: None,
        proc_smaps_rollup_path: None,
        cgroup_path: None,
        kill_decisions_path: None,
        on_cpu_profile: None,
        off_cpu_profile: None,
        task_inventory: None,
        vm_rss_bytes: Some(720 << 20),
        rss_anon_bytes: Some(600 << 20),
        rss_file_bytes: Some(120 << 20),
        rss_shmem_bytes: Some(0),
    };
    let message = legible_breach_message(&summary);
    assert!(message.contains("broker"), "{message}");
    assert!(message.contains("4242"), "{message}");
    assert!(message.contains("512.0 MiB"), "{message}");
    assert!(message.contains("700.0 MiB"), "{message}");
    assert!(message.contains("VmRSS 720.0 MiB"), "{message}");
    assert!(message.contains("RssAnon 600.0 MiB"), "{message}");
    assert!(message.contains("RssFile 120.0 MiB"), "{message}");
    assert!(
        message.contains("memory-breach-1700000000000-4242"),
        "{message}"
    );
    assert!(message.contains(RSS_CEILING_ENV_VAR), "{message}");
}
