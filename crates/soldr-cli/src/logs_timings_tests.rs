use super::{build_timings_report, estimate_critical_path, TimingUnit};

#[test]
fn build_timings_report_extracts_units_counts_and_estimated_critical_path() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let journal = tmp.path().join("compile_journal.jsonl");
    let lines = [
        serde_json::json!({
            "args": ["--crate-name", "dep_a", "--crate-type", "lib", "src/lib.rs"],
            "ts": "2026-12-15T10:00:01.000Z",
            "latency_ns": 1_000_000_000u64,
            "admission_wait_ns": 5_000_000u64,
            "outcome": "hit",
            "exit_code": 0
        }),
        serde_json::json!({
            "args": ["--crate-name", "dep_b", "--crate-type", "lib", "src/lib.rs"],
            "ts": "2026-12-15T10:00:00.800Z",
            "latency_ns": 800_000_000u64,
            "outcome": "hit",
            "exit_code": 0
        }),
        serde_json::json!({
            "args": ["--crate-name", "app_bin", "--crate-type", "bin", "src/main.rs"],
            "ts": "2026-12-15T10:00:03.500Z",
            "latency_ns": 2_500_000_000u64,
            "outcome": "miss",
            "miss_reason": "context_not_found",
            "exit_code": 0
        }),
        // soldr#5211: a session record is not a compile unit.
        serde_json::json!({
            "event": "session_fresh_units",
            "session_id": "s",
            "fresh_units": 7
        }),
    ];
    let body = lines
        .iter()
        .map(|v| serde_json::to_string(v).expect("json"))
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(&journal, body).expect("write journal");

    let report = build_timings_report(Some("launch-4638".into()), &journal, 2).expect("report");
    assert_eq!(report.unit_count, 3);
    assert_eq!(report.hits, 2);
    assert_eq!(report.misses, 1);
    assert!(
        (report.wall_ms - 3500.0).abs() < 1.0,
        "wall={}",
        report.wall_ms
    );
    assert_eq!(report.slowest_units.len(), 2);
    assert_eq!(report.slowest_units[0].crate_name, "app_bin");
    assert_eq!(report.slowest_units[1].crate_name, "dep_a");
    assert!(report.estimated_critical_path.estimated);
    let cp_names: Vec<&str> = report
        .estimated_critical_path
        .units
        .iter()
        .map(|u| u.crate_name.as_str())
        .collect();
    assert_eq!(cp_names, vec!["dep_a", "app_bin"]);
    assert!((report.estimated_critical_path.total_ms - 3500.0).abs() < 1.0);
    let dep_a = report
        .units
        .iter()
        .find(|u| u.crate_name == "dep_a")
        .expect("dep_a unit");
    assert!((dep_a.queue_wait_ms - 5.0).abs() < 0.01);
}

#[test]
fn estimate_critical_path_handles_empty_input() {
    let summary = estimate_critical_path(&[]);
    assert!(summary.estimated);
    assert_eq!(summary.unit_count, 0);
    assert_eq!(summary.total_ms, 0.0);
}

#[test]
fn estimate_critical_path_picks_heavier_non_overlapping_chain() {
    let units = vec![
        TimingUnit {
            crate_name: "short_early".into(),
            crate_type: Some("lib".into()),
            outcome: "hit".into(),
            miss_reason: None,
            start_ms: 0.0,
            end_ms: 100.0,
            duration_ms: 100.0,
            queue_wait_ms: 0.0,
            exit_code: Some(0),
            peak_rss_bytes: None,
        },
        TimingUnit {
            crate_name: "long_overlap".into(),
            crate_type: Some("lib".into()),
            outcome: "miss".into(),
            miss_reason: None,
            start_ms: 50.0,
            end_ms: 600.0,
            duration_ms: 550.0,
            queue_wait_ms: 0.0,
            exit_code: Some(0),
            peak_rss_bytes: None,
        },
        TimingUnit {
            crate_name: "after_early".into(),
            crate_type: Some("lib".into()),
            outcome: "hit".into(),
            miss_reason: None,
            start_ms: 100.0,
            end_ms: 250.0,
            duration_ms: 150.0,
            queue_wait_ms: 0.0,
            exit_code: Some(0),
            peak_rss_bytes: None,
        },
    ];
    let summary = estimate_critical_path(&units);
    assert!(summary.estimated);
    assert_eq!(summary.units.len(), 1);
    assert_eq!(summary.units[0].crate_name, "long_overlap");
    assert!((summary.total_ms - 550.0).abs() < 0.01);
}
