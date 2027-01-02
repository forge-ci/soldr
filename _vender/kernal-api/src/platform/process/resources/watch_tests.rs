use super::super::{HandleKinds, HandleLimit, Verdict};
use super::*;

fn policy() -> WatchPolicy {
    WatchPolicy::new("inspect me")
}

fn reading(handles: u64, closed: &[u64]) -> ResourceSnapshot {
    ResourceSnapshot {
        pid: 7,
        open_handles: Reading::Value(handles),
        handle_limit: Reading::Value(HandleLimit {
            soft: Some(1000),
            hard: None,
        }),
        handle_kinds: Reading::Value(HandleKinds {
            sockets: handles,
            ..HandleKinds::default()
        }),
        closed_peers: Reading::Value(
            closed
                .iter()
                .map(|object| ClosedPeerSocket {
                    handle: *object,
                    object: *object,
                    state: PeerState::Closed,
                })
                .collect(),
        ),
        threads: Reading::Value(8),
        resident_bytes: Reading::Value(1 << 20),
        peak_resident_bytes: Reading::Value(1 << 20),
        cpu_time: Reading::Value(Duration::from_secs(1)),
        context_switches: Reading::Unsupported,
        started_at: Reading::Unavailable,
    }
}

fn working(active_work: u64) -> Activity {
    Activity {
        active_work,
        ..Activity::default()
    }
}

/// Feed one sample per interval and return the last report.
fn watch(samples: impl IntoIterator<Item = (ResourceSnapshot, Activity)>) -> ResourceReport {
    let policy = policy();
    let interval = policy.interval;
    let mut watch = ResourceWatch::new(policy);
    let mut now = Instant::now();
    let mut last = None;
    for (snapshot, activity) in samples {
        last = Some(watch.observe(now, snapshot, &activity));
        now += interval;
    }
    last.expect("at least one sample")
}

#[test]
fn sockets_that_stay_closed_are_a_leak_with_kind_and_count() {
    let closed: Vec<u64> = (0..218).collect();
    let report = watch((0..13).map(|_| (reading(436, &closed), working(6))));
    assert_eq!(report.verdict, Verdict::Leaking);
    assert_eq!(report.leaked_sockets, 218);
    let text = report.to_text();
    assert!(text.contains("resources: LEAKING"), "{text}");
    assert!(
        text.contains("436 sockets, 6 active requests, 218 peers closed"),
        "{text}"
    );
    assert!(text.contains("next: inspect me"), "{text}");
}

/// Each socket is closed when it is sampled, but never the same one twice.
#[test]
fn a_busy_process_that_closes_its_sockets_is_ok() {
    let report = watch((0..60_u64).map(|n| {
        let load = 400 * (n % 3);
        (reading(20 + load, &[n * 2, n * 2 + 1]), working(load))
    }));
    assert_eq!(report.verdict, Verdict::Ok, "{:?}", report.evidence);
    assert_eq!(report.next_command, None);
}

#[test]
fn handles_that_rise_with_the_load_are_ok() {
    let report = watch((0..60).map(|n| (reading(20 + 10 * n, &[]), working(n))));
    assert_eq!(report.verdict, Verdict::Ok, "{:?}", report.evidence);
}

#[test]
fn handles_that_rise_without_load_are_a_leak_of_any_kind() {
    let report = watch((0..60).map(|n| (reading(20 + 10 * n, &[]), working(n % 3))));
    assert_eq!(report.verdict, Verdict::Leaking);
    assert!(
        report.evidence[0].contains("handles that remain when work ends rose"),
        "{:?}",
        report.evidence
    );
}

#[test]
fn a_small_rise_is_only_suspect() {
    let report = watch((0..60).map(|n| (reading(40 + n / 2, &[]), working(0))));
    assert_eq!(report.verdict, Verdict::Suspect, "{:?}", report.evidence);
}

#[test]
fn a_cache_that_fills_once_is_ok() {
    let report = watch((0..60_u64).map(|n| (reading(20 + 10 * n.min(20), &[]), working(0))));
    assert_eq!(report.verdict, Verdict::Ok, "{:?}", report.evidence);
}

#[test]
fn a_connection_without_a_request_is_a_leak() {
    let waiting = Activity {
        active_work: 0,
        waiting_connections: vec![1, 2],
    };
    let report = watch((0..13).map(|_| (reading(20, &[]), waiting.clone())));
    assert_eq!(report.verdict, Verdict::Leaking);
    assert_eq!(report.leaked_waiting_connections, 2);
}

#[test]
fn a_peer_that_only_stopped_sending_is_not_called_a_leak() {
    let mut snapshot = reading(20, &[5]);
    snapshot.closed_peers = Reading::Value(vec![ClosedPeerSocket {
        handle: 5,
        object: 5,
        state: PeerState::HalfClosed,
    }]);
    let report = watch((0..13).map(|_| (snapshot.clone(), working(1))));
    assert_eq!(report.verdict, Verdict::Suspect);
}

#[test]
fn too_little_evidence_is_unknown_and_never_ok() {
    let fresh = watch([(reading(20, &[]), working(0))]);
    assert_eq!(fresh.verdict, Verdict::Unknown);

    let mut blind = reading(20, &[]);
    blind.open_handles = Reading::Unavailable;
    let blind = watch((0..60).map(|_| (blind.clone(), working(0))));
    assert_eq!(blind.verdict, Verdict::Unknown);
}

/// Without closed-peer support the history alone decides, once it is long enough.
#[test]
fn a_host_that_cannot_see_closed_peers_still_judges_growth() {
    let without = |handles| {
        let mut snapshot = reading(handles, &[]);
        snapshot.closed_peers = Reading::Unsupported;
        snapshot.handle_kinds = Reading::Unsupported;
        snapshot.handle_limit = Reading::Unsupported;
        snapshot
    };
    let steady = watch((0..60).map(|_| (without(20), working(0))));
    assert_eq!(steady.verdict, Verdict::Ok, "{:?}", steady.evidence);
    let json = steady.to_json();
    assert!(json.contains(r#""closed_peers":"unsupported""#), "{json}");
    assert!(json.contains(r#""soft_limit":"unsupported""#), "{json}");
    assert!(steady.to_text().contains("unsupported peers closed"));

    let rising = watch((0..60).map(|n| (without(20 + 10 * n), working(0))));
    assert_eq!(rising.verdict, Verdict::Leaking);
}

#[test]
fn history_is_bounded_and_queries_do_not_push_it_out() {
    let mut watch = ResourceWatch::new(WatchPolicy {
        history: 5,
        ..policy()
    });
    let start = Instant::now();
    for n in 0..50 {
        watch.observe(
            start + Duration::from_secs(10 * n),
            reading(n, &[]),
            &working(0),
        );
    }
    assert_eq!(watch.samples.len(), 5);
    let now = start + Duration::from_secs(491);
    let report = watch.observe(now, reading(3, &[]), &working(9));
    assert_eq!(watch.samples.len(), 5);
    assert_eq!(
        watch.samples.back().and_then(|sample| sample.handles),
        Some(49)
    );
    assert_eq!(report.active_work, 9, "the query's own reading is reported");
    assert_eq!(report.trend.baseline_handles, Some(0));
    assert_eq!(report.trend.peak_handles, Some(49));
}

/// A service that exits at a quarter of its limit must be able to get there.
#[test]
fn a_very_large_leak_is_counted_in_full() {
    let quarter_of_the_limit = 1_048_576 / 4;
    let closed: Vec<u64> = (0..quarter_of_the_limit).collect();
    let mut watch = ResourceWatch::new(policy());
    let start = Instant::now();
    let snapshot = reading(quarter_of_the_limit, &closed);
    watch.observe(start, snapshot.clone(), &working(0));
    let report = watch.observe(start + Duration::from_secs(120), snapshot, &working(0));
    assert_eq!(report.leaked_sockets, quarter_of_the_limit);
}

#[test]
fn a_rate_needs_enough_history() {
    let after = |samples: u64| watch((0..samples).map(|n| (reading(20 + n, &[]), working(0))));
    assert_eq!(after(4).trend.handles_per_hour, None);
    let rate = after(13).trend.handles_per_hour.expect("two minutes");
    assert!((rate - 360.0).abs() < 1.0, "one handle per 10 s: {rate}");
}
