//! Unit tests for owner-death reaping of broker routes (soldr#3054).

use super::*;
use std::collections::BTreeSet;

/// Build an identified requester key. Test-only shorthand so the fixtures
/// below read as "pid 4242, born at tick 100" rather than repeating the
/// `RequesterKey::Identified(PidKey { .. })` wrapping at every call site.
fn identified(pid: u32, start_token: u64) -> RequesterKey {
    RequesterKey::Identified(PidKey { pid, start_token })
}

fn key(pid: u32, start_token: u64) -> PidKey {
    PidKey { pid, start_token }
}

/// A fixture asks for its own route exactly once and then dies. Nothing else
/// will ever ask for that route again, so it must not survive the grace
/// window. This is the leak the whole module exists to close: 63 daemons in
/// this state after one run of the suite.
#[test]
fn a_route_whose_only_requester_died_is_reaped_after_the_grace_window() {
    let mut ownership = RouteOwnership::new();
    let start = Instant::now();
    ownership.record_request("soldr-daemon-fixture", identified(4242, 1), start);

    let dead = |_key: PidKey| false;

    let during = ownership.sweep(start, DEFAULT_GRACE, dead);
    assert_eq!(
        during,
        vec![("soldr-daemon-fixture".into(), RouteVerdict::Draining)]
    );

    let after = ownership.sweep(start + DEFAULT_GRACE, DEFAULT_GRACE, dead);
    assert_eq!(
        after,
        vec![("soldr-daemon-fixture".into(), RouteVerdict::Reap)]
    );
}

/// The canonical route for the user's own root is asked for by every build,
/// and each build's process exits when it finishes. Reaping on "the last
/// requester exited" alone would therefore kill the daemon the user actually
/// wants resident, and every cold daemon start is real spawn and bringup work
/// (see `DEFAULT_GRACE`). A new requester inside the window must reset it.
#[test]
fn a_new_requester_inside_the_window_keeps_the_route() {
    let mut ownership = RouteOwnership::new();
    let start = Instant::now();
    ownership.record_request("soldr-daemon-canonical", identified(100, 1), start);

    let only_200_lives = |k: PidKey| k == key(200, 1);

    // The first build's process is gone; the route starts draining.
    let draining = ownership.sweep(start, DEFAULT_GRACE, |_| false);
    assert_eq!(draining[0].1, RouteVerdict::Draining);

    // The next build arrives before the window elapses.
    ownership.record_request("soldr-daemon-canonical", identified(200, 1), start);
    let after_window = ownership.sweep(start + DEFAULT_GRACE * 2, DEFAULT_GRACE, only_200_lives);
    assert_eq!(
        after_window,
        vec![("soldr-daemon-canonical".into(), RouteVerdict::Live)],
        "a live requester outranks any amount of elapsed time"
    );
}

/// The window is measured from when the route went empty, not from the sweep
/// that noticed it. A broker that sweeps every 30s against a 120s grace would
/// otherwise restart the clock on every tick and never reap anything.
#[test]
fn the_grace_window_runs_from_when_the_route_emptied_not_from_the_last_sweep() {
    let mut ownership = RouteOwnership::new();
    let start = Instant::now();
    ownership.record_request("soldr-daemon-fixture", identified(7, 1), start);
    let dead = |_key: PidKey| false;

    for tick in 1..4 {
        let verdicts = ownership.sweep(start + Duration::from_secs(30 * tick), DEFAULT_GRACE, dead);
        assert_eq!(verdicts[0].1, RouteVerdict::Draining, "tick {tick}");
    }
    let verdicts = ownership.sweep(start + DEFAULT_GRACE, DEFAULT_GRACE, dead);
    assert_eq!(verdicts[0].1, RouteVerdict::Reap);
}

/// A route may be shared. One requester dying is not the route dying, and the
/// dead one must still be dropped from the set so it cannot keep the route
/// alive forever after its PID is reused by something unrelated.
#[test]
fn a_dead_requester_is_dropped_while_a_live_one_holds_the_route() {
    let mut ownership = RouteOwnership::new();
    let start = Instant::now();
    ownership.record_request("soldr-daemon-shared", identified(11, 1), start);
    ownership.record_request("soldr-daemon-shared", identified(22, 1), start);
    assert_eq!(ownership.owners_of("soldr-daemon-shared").unwrap().len(), 2);

    let verdicts = ownership.sweep(Instant::now(), DEFAULT_GRACE, |k| k == key(22, 1));
    assert_eq!(verdicts[0].1, RouteVerdict::Live);
    assert_eq!(
        ownership.owners_of("soldr-daemon-shared").unwrap().len(),
        1,
        "the exited requester must not linger in the set"
    );
}

/// Recording the same requester twice is the normal case -- one process runs
/// several builds -- and must not inflate the set.
#[test]
fn the_same_requester_is_recorded_once() {
    let mut ownership = RouteOwnership::new();
    for _ in 0..5 {
        ownership.record_request("soldr-daemon-fixture", identified(99, 1), Instant::now());
    }
    assert_eq!(
        ownership.owners_of("soldr-daemon-fixture").unwrap().len(),
        1
    );
}

/// Routes are independent: reaping one must not disturb another.
#[test]
fn routes_are_classified_independently() {
    let mut ownership = RouteOwnership::new();
    let start = Instant::now();
    ownership.record_request("soldr-daemon-a", identified(1, 1), start);
    ownership.record_request("soldr-daemon-b", identified(2, 1), start);

    let verdicts = ownership.sweep(start + DEFAULT_GRACE, DEFAULT_GRACE, |k| k == key(2, 1));
    let by_name: BTreeSet<(String, RouteVerdict)> = verdicts.into_iter().collect();
    assert!(by_name.contains(&("soldr-daemon-a".to_string(), RouteVerdict::Reap)));
    assert!(by_name.contains(&("soldr-daemon-b".to_string(), RouteVerdict::Live)));
}

/// After the daemon is gone the route must leave the table, or a broker that
/// runs for days accumulates an entry per fixture that ever existed.
#[test]
fn a_reaped_route_is_forgotten() {
    let mut ownership = RouteOwnership::new();
    ownership.record_request("soldr-daemon-fixture", identified(5, 1), Instant::now());
    assert_eq!(ownership.len(), 1);
    ownership.forget("soldr-daemon-fixture");
    assert_eq!(ownership.len(), 0);
    assert!(ownership.owners_of("soldr-daemon-fixture").is_none());
}

/// The production probe must agree with reality on this host, in both
/// directions. This is the one test that touches the real platform layer, and
/// it is why the module takes `is_alive` as a parameter everywhere else.
#[test]
fn the_production_probe_answers_for_real_processes() {
    let this_process = std::process::id();
    let this_token = crate::platform::process::inspect::process_start_token(this_process)
        .expect("this process must have a resolvable start token");
    assert!(
        requester_is_alive(key(this_process, this_token)),
        "this process is its own proof of liveness"
    );
    // Not a pid this host can be running: `pid_max` is far below this, and a
    // handle-based probe cannot be fooled by the signedness trap that made
    // `kill(u32::MAX as pid_t, 0)` succeed as `kill(-1, 0)`.
    assert!(!requester_is_alive(key(u32::MAX, this_token)));
    // The pid is real and alive, but the token does not match -- exactly the
    // shape a recycled pid produces. The probe must not fall back to
    // pid-only liveness.
    assert!(!requester_is_alive(key(
        this_process,
        this_token.wrapping_add(1)
    )));
}

/// The reap decision must survive a requester whose PID is reused.
///
/// The set holds `(pid, start_token)` pairs, so a probe that only asks "is
/// some process with this number alive" would keep a route alive forever
/// once the kernel recycled the PID onto something unrelated. This test
/// pins the decision logic that sits on top of the PID-Key, using an oracle
/// that reports pid 1234 as alive but under a *different* start token --
/// exactly what a recycled pid looks like from the reaper's point of view.
#[test]
fn a_recycled_pid_does_not_resurrect_a_route() {
    let mut ownership = RouteOwnership::new();
    let start = Instant::now();
    ownership.record_request("soldr-daemon-fixture", identified(1234, 100), start);

    // A number-based probe would see pid 1234 as alive and keep the route
    // alive forever. The PID-Key-aware probe below reports pid 1234 alive
    // but stamped with a different start token -- the recycled process --
    // which must not count as the original requester.
    let recycled = |k: PidKey| k.pid == 1234 && k.start_token == 200;
    let verdicts = ownership.sweep(start + DEFAULT_GRACE, DEFAULT_GRACE, recycled);
    assert_eq!(verdicts[0].1, RouteVerdict::Reap);

    // And the route is forgotten, so a later request from the recycled PID
    // starts a fresh route rather than re-entering the old one's window.
    ownership.forget("soldr-daemon-fixture");
    ownership.record_request(
        "soldr-daemon-fixture",
        identified(1234, 200),
        start + DEFAULT_GRACE,
    );
    let verdicts = ownership.sweep(start + DEFAULT_GRACE, DEFAULT_GRACE, recycled);
    assert_eq!(verdicts[0].1, RouteVerdict::Live);
}

/// A requester whose start token could not be resolved at record time must
/// never let its route reach `Reap`, no matter how long the window has been
/// open. Killing a daemon whose owner cannot be re-identified risks killing
/// something that has nothing to do with the dead requester's pid.
#[test]
fn a_route_with_an_unidentified_requester_is_never_reaped() {
    let mut ownership = RouteOwnership::new();
    let start = Instant::now();
    ownership.record_request("soldr-daemon-fixture", RequesterKey::Unidentified, start);
    assert!(ownership
        .owners_of("soldr-daemon-fixture")
        .unwrap()
        .has_unidentified_requester());

    // No identified requester was ever recorded, so the probe is never even
    // consulted for one -- but it must still report Live, not Reap, however
    // far past the grace window the clock has run.
    let far_future = start + DEFAULT_GRACE * 1000;
    let verdicts = ownership.sweep(far_future, DEFAULT_GRACE, |_| false);
    assert_eq!(
        verdicts,
        vec![("soldr-daemon-fixture".into(), RouteVerdict::Live)],
        "an unidentified requester must hold the route Live forever"
    );
}

/// An unidentified requester recorded alongside identified ones still
/// protects the route even after every identified requester exits.
#[test]
fn an_unidentified_requester_outweighs_every_identified_requester_exiting() {
    let mut ownership = RouteOwnership::new();
    let start = Instant::now();
    ownership.record_request("soldr-daemon-mixed", identified(1, 1), start);
    ownership.record_request("soldr-daemon-mixed", RequesterKey::Unidentified, start);

    let verdicts = ownership.sweep(start + DEFAULT_GRACE * 10, DEFAULT_GRACE, |_| false);
    assert_eq!(verdicts[0].1, RouteVerdict::Live);
}

/// An empty table is the steady state on a machine doing nothing, and must
/// not produce work or panic.
#[test]
fn sweeping_an_empty_table_is_a_no_op() {
    let mut ownership = RouteOwnership::new();
    assert!(ownership
        .sweep(Instant::now(), DEFAULT_GRACE, |_| true)
        .is_empty());
    assert_eq!(ownership.len(), 0);
}

/// The sweep interval must leave room inside the grace window, or a route
/// reaches `Reap` and then waits most of another window to be noticed.
#[test]
fn the_sweep_interval_fits_inside_the_grace_window() {
    assert!(
        REAP_SWEEP_INTERVAL < DEFAULT_GRACE,
        "a sweep slower than the window makes the window meaningless"
    );
}

/// The production platform probe backing `requester_is_alive` must itself be
/// stable and non-zero for a live process, and absent for an impossible pid.
/// This pins the contract at the call site the reaper actually depends on,
/// distinct from `soldr-platform`'s own facade-level test of the same
/// contract.
#[test]
fn the_production_start_token_is_stable_and_bounded() {
    let pid = std::process::id();
    let first = crate::platform::process::inspect::process_start_token(pid);
    assert!(first.is_some());
    assert_eq!(
        first,
        crate::platform::process::inspect::process_start_token(pid)
    );
    assert_eq!(
        crate::platform::process::inspect::process_start_token(u32::MAX),
        None
    );
    assert_eq!(
        crate::platform::process::inspect::process_start_token(0),
        None
    );
}

// ── soldr#3572: route endpoint socket reclamation ───────────────────────────

fn touch_socket(dir: &std::path::Path, stem: &str, suffix: &str) -> std::path::PathBuf {
    let path = dir.join(format!("{stem}{suffix}"));
    // A plain file stands in for a socket node: the sweep's liveness probe
    // refuses to connect to it exactly as it refuses a dead socket.
    std::fs::write(&path, b"").expect("write placeholder endpoint");
    path
}

fn seed_route(dir: &std::path::Path, stem: &str) -> Vec<std::path::PathBuf> {
    [".session.sock", ".control.sock", ".handoff.sock"]
        .iter()
        .map(|suffix| touch_socket(dir, stem, suffix))
        .collect()
}

#[test]
fn dead_route_endpoints_are_removed_and_live_ones_are_not() {
    // Use a short base dir on Unix so runner TMPDIR + 32-char random suffix +
    // `.handoff.sock` never exceeds sockaddr_un's 107-byte sun_path limit.
    let dir =
        if crate::platform::host::facts::os() != crate::platform::host::facts::HostOs::Windows {
            kernal_api::fs::TemporaryDirectory::in_directory("/tmp", "br-")
        } else {
            kernal_api::fs::TemporaryDirectory::new()
        }
        .expect("tempdir");
    let dead = seed_route(dir.path(), "d-deadbeefdeadbeef");
    // A route whose daemon is still up: bind and listen so a connect succeeds.
    let live_stem = "d-cafecafecafecafe";
    let live_paths: Vec<std::path::PathBuf> = [".session.sock", ".control.sock", ".handoff.sock"]
        .iter()
        .map(|suffix| dir.path().join(format!("{live_stem}{suffix}")))
        .collect();
    // `bind_listener` returns a Tokio listener, so it needs a reactor to bind.
    // The listener keeps the underlying socket alive after the runtime ends,
    // which is all this test needs — a peer that answers `connect`.
    let mut listeners = Vec::new();
    {
        let runtime = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        let _guard = runtime.enter();
        for path in &live_paths {
            let listener = crate::platform::ipc::broker::bind_listener(&path.to_string_lossy(), 8)
                .expect("bind live endpoint");
            listeners.push(listener);
        }
    }

    let removed = crate::broker_reaper::reap_dead_route_endpoints(dir.path());

    assert_eq!(removed, vec!["d-deadbeefdeadbeef".to_owned()]);
    for path in &dead {
        assert!(
            !path.exists(),
            "dead endpoint {} should be removed",
            path.display()
        );
    }
    for path in &live_paths {
        assert!(
            path.exists(),
            "live endpoint {} must be kept",
            path.display()
        );
    }
}

#[test]
fn the_sweep_never_touches_the_broker_itself_or_unrelated_files() {
    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    // Files that share the broker directory and must survive untouched.
    let keep = [
        "soldr-broker.sock",
        "soldr-broker",
        "broker-lease-abc.sqlite3",
        "broker-spawn.log",
        "bind.lock",
        "stamp",
    ];
    for name in keep {
        std::fs::write(dir.path().join(name), b"").expect("write bystander");
    }
    // A route with only some of its sockets present is still reclaimed once
    // none of them answer.
    touch_socket(dir.path(), "d-partialpartial", ".control.sock");

    crate::broker_reaper::reap_dead_route_endpoints(dir.path());

    for name in keep {
        assert!(
            dir.path().join(name).exists(),
            "{name} must not be removed by the route sweep"
        );
    }
    assert!(!dir.path().join("d-partialpartial.control.sock").exists());
}

#[test]
fn a_missing_broker_directory_is_not_an_error() {
    let missing = std::path::Path::new("/nonexistent/broker/dir/for/tests");
    assert!(crate::broker_reaper::reap_dead_route_endpoints(missing).is_empty());
}

/// Not a regression test: proves the sweep against the *measured* pileup on a
/// developer host (#3572 reported 1,725 routes, 1,724 with no listener).
/// Ignored by default because it would delete a real home's routes.
#[test]
#[ignore = "destructive: removes dead route sockets from the real broker dir"]
fn the_real_broker_directory_has_no_dead_routes_left_after_a_sweep() {
    let Ok(endpoint) = crate::broker_identity::ResolvedBrokerEndpoint::resolve() else {
        return;
    };
    let Some(dir) = endpoint
        .executable_path
        .parent()
        .map(std::path::Path::to_path_buf)
    else {
        return;
    };
    let first = crate::broker_reaper::reap_dead_route_endpoints(&dir);
    let second = crate::broker_reaper::reap_dead_route_endpoints(&dir);
    assert!(
        second.is_empty(),
        "a second sweep found more dead routes: {second:?}"
    );
    println!("swept {} dead route(s) from {}", first.len(), dir.display());
}

fn reap_candidate_table() -> (Mutex<RouteOwnership>, Instant) {
    let start = Instant::now();
    let mut ownership = RouteOwnership::new();
    ownership.record_request("soldr-daemon-a", identified(1, 1), start);
    (Mutex::new(ownership), start)
}

/// soldr#3815: the starter exited, but another session still has compiles in
/// flight. The route must survive, and its grace window must restart.
#[test]
fn requesters_gone_but_daemon_busy_is_not_reaped() {
    let (table, start) = reap_candidate_table();
    let later = start + DEFAULT_GRACE * 2;
    let candidates: Vec<String> = table
        .lock()
        .sweep(later, DEFAULT_GRACE, |_| false)
        .into_iter()
        .filter_map(|(n, v)| (v == RouteVerdict::Reap).then_some(n))
        .collect();
    assert_eq!(candidates, vec!["soldr-daemon-a".to_string()]);

    let reapable = defer_busy_candidates(&table, candidates, later, |_| DaemonLoad::Busy);
    assert!(reapable.is_empty());

    // The window restarted at `later`: still draining just after, reapable
    // only once a full idle window has passed.
    let soon = table
        .lock()
        .sweep(later + Duration::from_secs(1), DEFAULT_GRACE, |_| false);
    assert_eq!(soon[0].1, RouteVerdict::Draining);
    let idle_window = table
        .lock()
        .sweep(later + DEFAULT_GRACE, DEFAULT_GRACE, |_| false);
    assert_eq!(idle_window[0].1, RouteVerdict::Reap);
}

/// Acceptance criterion 3: an idle daemon is still reaped after the grace.
#[test]
fn requesters_gone_daemon_idle_grace_elapsed_is_reaped() {
    let (table, start) = reap_candidate_table();
    let verdict = table
        .lock()
        .sweep(start + DEFAULT_GRACE, DEFAULT_GRACE, |_| false);
    assert_eq!(verdict[0].1, RouteVerdict::Reap);
    let reapable = defer_busy_candidates(
        &table,
        vec!["soldr-daemon-a".to_string()],
        start + DEFAULT_GRACE,
        |_| DaemonLoad::Idle,
    );
    assert_eq!(reapable, vec!["soldr-daemon-a".to_string()]);
}

/// A daemon that cannot be asked is not shown idle, so it is not reaped, and
/// its window is left alone so the next sweep asks again.
#[test]
fn busy_query_failure_is_not_reaped_and_is_retried_next_sweep() {
    let (table, start) = reap_candidate_table();
    let at = start + DEFAULT_GRACE;
    let reapable = defer_busy_candidates(&table, vec!["soldr-daemon-a".to_string()], at, |_| {
        DaemonLoad::Unknown
    });
    assert!(reapable.is_empty());
    let again = table.lock().sweep(at, DEFAULT_GRACE, |_| false);
    assert_eq!(again[0].1, RouteVerdict::Reap);
}

/// soldr#3815: a daemon that never answers the busy probe must not leak
/// forever. Below the limit it is deferred; at the limit it is reaped.
#[test]
fn unanswered_busy_probe_is_reaped_after_the_limit() {
    let (table, start) = reap_candidate_table();
    let at = start + DEFAULT_GRACE;
    let route = || vec!["soldr-daemon-a".to_string()];
    for _ in 1..MAX_UNANSWERED_BUSY_PROBES {
        let reapable = defer_busy_candidates(&table, route(), at, |_| DaemonLoad::Unknown);
        assert!(reapable.is_empty(), "deferred below the limit");
    }
    let reapable = defer_busy_candidates(&table, route(), at, |_| DaemonLoad::Unknown);
    assert_eq!(reapable, route(), "reaped once the limit is reached");
}

/// Any answer ends the silence streak: a daemon that answers between
/// unanswered probes starts counting from zero again.
#[test]
fn a_busy_answer_resets_the_unanswered_streak() {
    let (table, start) = reap_candidate_table();
    let at = start + DEFAULT_GRACE;
    let route = || vec!["soldr-daemon-a".to_string()];
    for _ in 1..MAX_UNANSWERED_BUSY_PROBES {
        assert!(defer_busy_candidates(&table, route(), at, |_| DaemonLoad::Unknown).is_empty());
    }
    assert!(defer_busy_candidates(&table, route(), at, |_| DaemonLoad::Busy).is_empty());
    assert!(
        defer_busy_candidates(&table, route(), at, |_| DaemonLoad::Unknown).is_empty(),
        "one unanswered probe after an answer must not reap"
    );
}

/// A new request for the route also ends the streak.
#[test]
fn a_new_request_resets_the_unanswered_streak() {
    let (table, start) = reap_candidate_table();
    let at = start + DEFAULT_GRACE;
    let route = || vec!["soldr-daemon-a".to_string()];
    for _ in 1..MAX_UNANSWERED_BUSY_PROBES {
        assert!(defer_busy_candidates(&table, route(), at, |_| DaemonLoad::Unknown).is_empty());
    }
    table
        .lock()
        .record_request("soldr-daemon-a", identified(2, 2), at);
    assert!(defer_busy_candidates(&table, route(), at, |_| DaemonLoad::Unknown).is_empty());
}

#[test]
fn maintenance_work_is_busy_until_complete_and_legacy_status_is_unknown() {
    for (compiles, maintenance, resident_leases, build_lease, expected) in [
        (Some(0), Some(true), Some(0), Some(false), DaemonLoad::Busy),
        (Some(0), Some(false), Some(0), Some(false), DaemonLoad::Idle),
        (Some(0), None, Some(0), Some(false), DaemonLoad::Unknown),
        (None, Some(false), Some(0), Some(false), DaemonLoad::Unknown),
        (Some(1), None, None, None, DaemonLoad::Busy),
        (None, Some(true), None, None, DaemonLoad::Busy),
        // soldr#5665: active resident-capacity or build leases are Busy even
        // when compiles == 0 and maintenance == false, and legacy images that
        // predate lease fields decode as Unknown (fail-safe).
        (Some(0), Some(false), Some(1), Some(false), DaemonLoad::Busy),
        (Some(0), Some(false), Some(0), Some(true), DaemonLoad::Busy),
        (None, None, Some(2), None, DaemonLoad::Busy),
        (None, None, None, Some(true), DaemonLoad::Busy),
        (Some(0), Some(false), None, Some(false), DaemonLoad::Unknown),
        (Some(0), Some(false), Some(0), None, DaemonLoad::Unknown),
        (Some(0), Some(false), None, None, DaemonLoad::Unknown),
    ] {
        assert_eq!(
            daemon_load(compiles, maintenance, resident_leases, build_lease),
            expected,
            "compiles={compiles:?} maintenance={maintenance:?} resident={resident_leases:?} build={build_lease:?}"
        );
    }
}

#[test]
fn active_resident_or_build_lease_defers_reaping_until_idle_window_after_release() {
    let (table, start) = reap_candidate_table();
    let at = start + DEFAULT_GRACE * 2;
    let route = || vec!["soldr-daemon-a".to_string()];

    // Resident lease held (e.g. Nextest execution, soldr#5648/#5665).
    assert!(defer_busy_candidates(&table, route(), at, |_| {
        daemon_load(Some(0), Some(false), Some(1), Some(false))
    })
    .is_empty());

    // Build lease held (front-door build active).
    let at_build = at + DEFAULT_GRACE;
    assert!(defer_busy_candidates(&table, route(), at_build, |_| {
        daemon_load(Some(0), Some(false), Some(0), Some(true))
    })
    .is_empty());

    // Grace window restarted at `at_build`.
    let verdict = table
        .lock()
        .sweep(at_build + Duration::from_secs(1), DEFAULT_GRACE, |_| false);
    assert_eq!(verdict[0].1, RouteVerdict::Draining);

    // Once leases are released and the full idle grace window elapses, reap proceeds.
    let after = at_build + DEFAULT_GRACE;
    let verdict = table.lock().sweep(after, DEFAULT_GRACE, |_| false);
    assert_eq!(verdict[0].1, RouteVerdict::Reap);
    assert_eq!(
        defer_busy_candidates(&table, route(), after, |_| {
            daemon_load(Some(0), Some(false), Some(0), Some(false))
        }),
        route()
    );
}

#[test]
fn maintenance_probe_defers_reaping_then_reaps_after_an_idle_window() {
    let (table, start) = reap_candidate_table();
    let at = start + DEFAULT_GRACE * 2;
    let route = || vec!["soldr-daemon-a".to_string()];
    assert!(defer_busy_candidates(&table, route(), at, |_| {
        daemon_load(Some(0), Some(true), Some(0), Some(false))
    })
    .is_empty());
    let verdict = table
        .lock()
        .sweep(at + Duration::from_secs(1), DEFAULT_GRACE, |_| false);
    assert_eq!(verdict[0].1, RouteVerdict::Draining);
    let verdict = table
        .lock()
        .sweep(at + DEFAULT_GRACE, DEFAULT_GRACE, |_| false);
    assert_eq!(verdict[0].1, RouteVerdict::Reap);
    assert_eq!(
        defer_busy_candidates(&table, route(), at + DEFAULT_GRACE, |_| {
            daemon_load(Some(0), Some(false), Some(0), Some(false))
        }),
        route()
    );
}

/// soldr#4153: the reaper stops an idle daemon with a graceful `Shutdown`
/// request, which flushes its compile cache, and never signals it when the
/// request is taken. A SIGTERM takes the fast-exit path (soldr#3059), which
/// skips that flush, so every reaped session lost its compile contexts.
#[test]
fn an_idle_daemon_that_takes_the_shutdown_request_is_not_signalled() {
    use crate::daemon::protocol::{Request, Response, ShutdownAck};
    use kernal_api::ipc::raw::local_socket::traits::tokio::Listener as _;

    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let endpoint = temp.path().join("control.sock").display().to_string();
    let runtime = kernal_api::rt::tokio::runtime::Runtime::new().unwrap();
    let listener = runtime
        .block_on(async { crate::daemon::session_endpoint::bind_session_listener(&endpoint) })
        .unwrap();
    let server = runtime.spawn(async move {
        let mut stream = listener.accept().await.unwrap();
        let request: Request = crate::daemon::ipc::read_frame_async(&mut stream)
            .await
            .unwrap();
        let ack = Response::ShuttingDown(ShutdownAck {
            pid: 4242,
            generation: 7,
        });
        crate::daemon::ipc::write_frame_async(&mut stream, &ack)
            .await
            .unwrap();
        request
    });

    let mut signalled = false;
    let graceful = stop_idle_daemon(4242, &endpoint, |_| signalled = true);

    assert!(graceful, "the daemon acked the shutdown request");
    assert!(!signalled, "an acked daemon must not also be signalled");
    let request = runtime.block_on(server).unwrap();
    assert!(matches!(request, Request::Shutdown), "{request:?}");
}

#[test]
fn a_daemon_that_cannot_take_the_shutdown_request_is_signalled() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let endpoint = temp.path().join("absent.sock").display().to_string();
    let mut signalled = None;
    let graceful = stop_idle_daemon(4242, &endpoint, |pid| signalled = Some(pid));
    assert!(!graceful);
    assert_eq!(signalled, Some(4242));
}

/// soldr#4198: the liveness probe reads `/proc` and must run with the route
/// table lock released -- that lock is a watchdog-bounded critical section
/// every route request needs. `try_lock` from inside the probe fails if the
/// sweep still holds it, so this is deterministic, not timed.
#[test]
fn the_sweep_probes_requester_liveness_with_the_table_lock_released() {
    let start = Instant::now();
    let owners = Mutex::new(RouteOwnership::new());
    owners
        .lock()
        .record_request("soldr-daemon-a", identified(1, 1), start);
    owners
        .lock()
        .record_request("soldr-daemon-b", identified(2, 1), start);
    let mut probed = Vec::new();
    let verdicts = sweep_routes(&owners, start + DEFAULT_GRACE, DEFAULT_GRACE, |k| {
        assert!(
            owners.try_lock().is_some(),
            "liveness probe ran under the route table lock"
        );
        probed.push(k);
        k == key(2, 1)
    });
    assert_eq!(probed, vec![key(1, 1), key(2, 1)]);
    assert_eq!(
        verdicts,
        vec![
            ("soldr-daemon-a".into(), RouteVerdict::Reap),
            ("soldr-daemon-b".into(), RouteVerdict::Live),
        ]
    );
}

#[test]
fn wait_for_reaped_daemon_exit_does_not_escalate_when_graceful_drain_finishes() {
    let mut waits = Vec::new();
    let mut escalated = false;
    let exited = wait_for_reaped_daemon_exit(
        4242,
        true,
        Duration::from_secs(15),
        Duration::from_secs(5),
        |pid, timeout| {
            waits.push((pid, timeout));
            true
        },
        |_| escalated = true,
    );
    assert!(exited);
    assert!(!escalated);
    assert_eq!(waits, vec![(4242, Duration::from_secs(15))]);
}

#[test]
fn wait_for_reaped_daemon_exit_escalates_when_graceful_drain_times_out() {
    let mut waits = Vec::new();
    let mut escalated = None;
    let exited = wait_for_reaped_daemon_exit(
        4242,
        true,
        Duration::from_secs(15),
        Duration::from_secs(5),
        |pid, timeout| {
            waits.push((pid, timeout));
            waits.len() == 2
        },
        |pid| escalated = Some(pid),
    );
    assert!(exited);
    assert_eq!(escalated, Some(4242));
    assert_eq!(
        waits,
        vec![
            (4242, Duration::from_secs(15)),
            (4242, Duration::from_secs(5))
        ]
    );
}

#[test]
fn wait_for_reaped_daemon_exit_waits_after_fallback_terminate() {
    let mut waits = Vec::new();
    let mut escalated = false;
    let exited = wait_for_reaped_daemon_exit(
        4242,
        false,
        Duration::from_secs(15),
        Duration::from_secs(5),
        |pid, timeout| {
            waits.push((pid, timeout));
            true
        },
        |_| escalated = true,
    );
    assert!(exited);
    assert!(!escalated);
    assert_eq!(waits, vec![(4242, Duration::from_secs(5))]);
}

#[test]
fn reap_graceful_drain_timeout_covers_depgraph_flush_budget() {
    // soldr#5665: real depgraph flushes take 15.8-27.8s; drain timeout must
    // match SHUTDOWN_COMPILE_DRAIN (>= 60s) so the reaper does not SIGTERM a
    // flushing daemon mid-checkpoint.
    assert!(
        REAP_GRACEFUL_DRAIN_TIMEOUT >= Duration::from_secs(60),
        "REAP_GRACEFUL_DRAIN_TIMEOUT must be >= 60s, got {:?}",
        REAP_GRACEFUL_DRAIN_TIMEOUT
    );
}

#[expect(clippy::wildcard_enum_match_arm, reason = "test probe helper")]
fn make_verified_test_handle(
    service_name: &str,
    session_socket: &str,
) -> running_process::broker::backend_handle::BackendHandle {
    use kernal_api::ipc::raw::local_socket::traits::tokio::Listener as _;
    use kernal_api::rt::tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use running_process::broker::backend_handle::{BackendHandle, DaemonProcess};
    use running_process::broker::backend_sdk::MuxPoll;
    use running_process::broker::protocol::Endpoint;

    let runtime = kernal_api::rt::tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("tokio runtime");
    runtime.block_on(async {
        let endpoint = Endpoint {
            namespace_id: "shared".into(),
            path: session_socket.to_string(),
        };
        let daemon = DaemonProcess::current_process(endpoint.clone(), Some(30))
            .expect("current_process daemon identity");
        let mux = crate::daemon::session_endpoint::soldr_session_endpoint_mux(daemon.clone());
        let listener =
            crate::platform::ipc::broker::bind_listener(session_socket, 8).expect("bind probe");
        let (ready_tx, ready_rx) = kernal_api::rt::tokio::sync::oneshot::channel();
        let responder = kernal_api::rt::tokio::spawn(async move {
            let _ = ready_tx.send(());
            let mut stream = listener.accept().await.expect("accept probe");
            let mut buf = Vec::new();
            let mut chunk = [0_u8; 4096];
            loop {
                match mux.poll(&buf).expect("mux poll") {
                    MuxPoll::NeedMoreBytes => {
                        let n = stream.read(&mut chunk).await.expect("read probe");
                        assert!(n > 0, "probe client disconnected early");
                        buf.extend_from_slice(&chunk[..n]);
                    }
                    MuxPoll::ProbeAnswered { reply, .. } => {
                        stream.write_all(&reply).await.expect("write probe reply");
                        stream.flush().await.expect("flush probe reply");
                        break;
                    }
                    other => panic!("unexpected mux poll: {other:?}"),
                }
            }
        });
        ready_rx.await.expect("responder ready");
        let svc = service_name.to_string();
        let handle = kernal_api::rt::tokio::task::spawn_blocking(move || {
            BackendHandle::probe_with_service(svc, "0.9.99", &endpoint, &daemon)
                .expect("probe verified test backend")
        })
        .await
        .expect("probe join");
        responder.await.expect("responder join");
        handle
    })
}

fn short_test_socket_path(stem: &str) -> (kernal_api::fs::TemporaryDirectory, String) {
    let dir =
        if crate::platform::host::facts::os() != crate::platform::host::facts::HostOs::Windows {
            kernal_api::fs::TemporaryDirectory::in_directory("/tmp", "brq-")
        } else {
            kernal_api::fs::TemporaryDirectory::new()
        }
        .expect("tempdir");
    let path = dir.path().join(stem).to_string_lossy().into_owned();
    (dir, path)
}

/// soldr#5665: reaping an idle route MUST quarantine it and remove it from
/// `BackendRegistry` BEFORE sending `Shutdown`, so no new client dials a
/// stopping daemon whose accept loops are aborted.
#[test]
#[cfg_attr(
    dylint_lib = "soldr_dylints",
    expect(ban_raw_sync_primitive, reason = "reviewed soldr_dylints exception")
)]
fn reaping_idle_route_quarantines_and_removes_from_registry_before_shutdown() {
    use running_process::broker::server::BrokerInstanceKey;

    let (_dir, sock_path) = short_test_socket_path("d-reap-atomic.session.sock");
    let handle = make_verified_test_handle("soldr-daemon-a", &sock_path);
    let registry = std::sync::Mutex::new(BackendRegistry::new());
    lock_registry(&registry).insert(BrokerInstanceKey::Shared, handle);
    assert_eq!(lock_registry(&registry).len(), 1);

    let (table, start) = reap_candidate_table();
    let later = start + DEFAULT_GRACE;
    let verdicts = table.lock().sweep(later, DEFAULT_GRACE, |_| false);
    assert_eq!(verdicts[0].1, RouteVerdict::Reap);

    let mut observed_registry_empty_before_shutdown = false;
    let mut observed_quarantined_before_shutdown = false;
    let did_reap = reap_idle_candidate_with(
        &table,
        &registry,
        "soldr-daemon-a",
        later,
        DEFAULT_GRACE,
        REAP_GRACEFUL_DRAIN_TIMEOUT,
        REAP_TERMINATE_WAIT_TIMEOUT,
        |_pid, _endpoint| {
            // Assert state AT THE EXACT MOMENT `Shutdown` is about to be sent.
            observed_registry_empty_before_shutdown = lock_registry(&registry).is_empty();
            observed_quarantined_before_shutdown = table.lock().is_quarantined("soldr-daemon-a");
            true
        },
        |_pid, _timeout| true,
        |_pid| panic!("graceful exit must not escalate to SIGTERM"),
    );

    assert!(did_reap);
    assert!(
        observed_registry_empty_before_shutdown,
        "stopping backend must be removed from BackendRegistry BEFORE sending Shutdown"
    );
    assert!(
        observed_quarantined_before_shutdown,
        "route must be quarantined BEFORE sending Shutdown"
    );
    assert!(
        !table.lock().is_quarantined("soldr-daemon-a"),
        "quarantine must lift once drain finishes"
    );
    assert!(
        table.lock().owners_of("soldr-daemon-a").is_none(),
        "idle route with no new requester must be forgotten after drain"
    );
}

/// soldr#5665: if a fresh requester arrives AFTER `probe_daemon_load` returned
/// `Idle` (before `claim_and_quarantine_idle_backend`), the lock-protected
/// re-check must abort reaping and never stop the daemon.
#[test]
#[cfg_attr(
    dylint_lib = "soldr_dylints",
    expect(ban_raw_sync_primitive, reason = "reviewed soldr_dylints exception")
)]
fn fresh_requester_arriving_before_claim_aborts_reap() {
    use running_process::broker::server::BrokerInstanceKey;

    let (_dir, sock_path) = short_test_socket_path("d-reap-abort.session.sock");
    let handle = make_verified_test_handle("soldr-daemon-a", &sock_path);
    let registry = std::sync::Mutex::new(BackendRegistry::new());
    lock_registry(&registry).insert(BrokerInstanceKey::Shared, handle);

    let (table, start) = reap_candidate_table();
    let later = start + DEFAULT_GRACE;
    let verdicts = table.lock().sweep(later, DEFAULT_GRACE, |_| false);
    assert_eq!(verdicts[0].1, RouteVerdict::Reap);

    // Simulate a new client arriving while `probe_daemon_load` was running.
    table
        .lock()
        .record_request("soldr-daemon-a", identified(999, 77), later);

    let mut stop_called = false;
    let did_reap = reap_idle_candidate_with(
        &table,
        &registry,
        "soldr-daemon-a",
        later,
        DEFAULT_GRACE,
        REAP_GRACEFUL_DRAIN_TIMEOUT,
        REAP_TERMINATE_WAIT_TIMEOUT,
        |_pid, _endpoint| {
            stop_called = true;
            true
        },
        |_pid, _timeout| true,
        |_pid| {},
    );

    assert!(!did_reap, "fresh requester must abort reap under lock");
    assert!(
        !stop_called,
        "daemon must not be stopped when route became live"
    );
    assert_eq!(
        lock_registry(&registry).len(),
        1,
        "live backend must remain registered"
    );
    assert!(!table.lock().is_quarantined("soldr-daemon-a"));
    assert_eq!(
        table.lock().owners_of("soldr-daemon-a").unwrap().len(),
        1,
        "fresh requester must remain tracked"
    );
}

/// soldr#5665: if a fresh requester arrives DURING the daemon's graceful drain,
/// `finish_reap` must lift quarantine WITHOUT forgetting the route, keeping the
/// newly arrived requester in `route_owners`.
#[test]
#[cfg_attr(
    dylint_lib = "soldr_dylints",
    expect(ban_raw_sync_primitive, reason = "reviewed soldr_dylints exception")
)]
fn fresh_requester_arriving_during_drain_prevents_forget() {
    use running_process::broker::server::BrokerInstanceKey;

    let (_dir, sock_path) = short_test_socket_path("d-reap-drain.session.sock");
    let handle = make_verified_test_handle("soldr-daemon-a", &sock_path);
    let registry = std::sync::Mutex::new(BackendRegistry::new());
    lock_registry(&registry).insert(BrokerInstanceKey::Shared, handle);

    let (table, start) = reap_candidate_table();
    let later = start + DEFAULT_GRACE;
    let verdicts = table.lock().sweep(later, DEFAULT_GRACE, |_| false);
    assert_eq!(verdicts[0].1, RouteVerdict::Reap);

    let did_reap = reap_idle_candidate_with(
        &table,
        &registry,
        "soldr-daemon-a",
        later,
        DEFAULT_GRACE,
        REAP_GRACEFUL_DRAIN_TIMEOUT,
        REAP_TERMINATE_WAIT_TIMEOUT,
        |_pid, _endpoint| true,
        |_pid, _timeout| {
            // While waiting for the stopping daemon to finish flushing, a new
            // client arrives and registers itself as a requester for this route.
            assert!(table.lock().is_quarantined("soldr-daemon-a"));
            table.lock().record_request(
                "soldr-daemon-a",
                identified(7777, 42),
                later + Duration::from_secs(5),
            );
            true
        },
        |_pid| panic!("graceful exit must not escalate"),
    );

    assert!(did_reap);
    assert!(
        !table.lock().is_quarantined("soldr-daemon-a"),
        "quarantine must lift after drain so the waiting client can launch its replacement"
    );
    let owners = table
        .lock()
        .owners_of("soldr-daemon-a")
        .cloned()
        .expect("route must NOT be forgotten when a fresh requester arrived during drain");
    assert_eq!(owners.len(), 1);
}
