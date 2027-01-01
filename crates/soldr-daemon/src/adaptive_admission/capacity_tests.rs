use super::*;

fn workstation() -> Target {
    Target {
        floor: 66,
        ceiling: 512,
        memory: Default::default(),
        logical_cpus: 128,
    }
}

fn calm() -> HostPressure {
    use crate::platform::host::pressure::{MemoryBoundary, Pressure};

    HostPressure {
        cpu_busy: 10.0,
        cpu: Some(Pressure::default()),
        memory: Some(Pressure::default()),
        io: Some(Pressure::default()),
        cgroup_memory: Some(Pressure::default()),
        available_bytes: Some(206 * super::super::GIB),
        effective_memory_limit_bytes: None,
        memory_boundary: MemoryBoundary::UnboundedHost,
        cpu_throttled: None,
    }
}

#[test]
fn quiet_samples_grow_the_limit_without_compiles() {
    let capacity = Capacity::new(workstation());
    let now = Instant::now();
    let calm = calm();
    let pressure = crate::platform::host::pressure::Pressure {
        some: 2.0,
        full: 0.0,
    };
    capacity.update(Some(calm), now);
    capacity.update(
        Some(HostPressure {
            cgroup_memory: Some(pressure),
            ..calm
        }),
        now + Duration::from_secs(4),
    );
    assert_eq!(capacity.status().unwrap().reason, "cgroup memory PSI");
    capacity.update(Some(calm), now + Duration::from_secs(5));
    capacity.update(Some(calm), now + Duration::from_secs(9));
    assert_eq!(capacity.current_limit(), 66);

    capacity.update(Some(calm), now + Duration::from_secs(10));
    let status = capacity.status().unwrap();
    assert_eq!(status.limit, 82);
    assert_eq!(status.held_units, 0);
    assert_eq!(status.reason, "CPU and memory headroom and low PSI");
    capacity.update(Some(calm), now + Duration::from_secs(11));
    assert_eq!(
        capacity.status().unwrap().reason,
        "low-pressure recovery dwell"
    );

    capacity.update(Some(calm), now + Duration::from_secs(15));
    assert_eq!(capacity.current_limit(), 102);
}

#[test]
fn cgroup_psi_cannot_repeat_the_17_to_1_ratchet() {
    let capacity = Capacity::new(workstation());
    let now = Instant::now();
    let cgroup = crate::platform::host::pressure::Pressure {
        some: 4.0,
        full: 0.0,
    };
    let signals = HostPressure {
        cgroup_memory: Some(cgroup),
        ..calm()
    };

    // The two limits observed before this fix are both bounded on entry.
    for previously_observed in [17, 1] {
        let limit = CompileLimit::new(previously_observed, capacity.target);
        assert_eq!(limit.slots(), 66);
    }
    capacity.state.lock().limit = CompileLimit::new(80, capacity.target);
    for seconds in (5..60).step_by(5) {
        capacity.update(Some(signals), now + Duration::from_secs(seconds));
        assert_eq!(capacity.current_limit(), 66);
    }
    assert_eq!(
        capacity.status().unwrap().reason,
        "topology floor (cgroup memory PSI)"
    );
}

#[test]
fn cache_heavy_host_replaces_stale_psi_at_the_memory_ceiling() {
    use crate::platform::host::pressure::Pressure;
    const GIB: u64 = super::super::GIB;

    let capacity = Capacity::new(workstation());
    let now = Instant::now();
    // One pressure-driven decrease from 272 reaches 204 slots.
    capacity.state.lock().limit = CompileLimit::new(272, capacity.target);
    let roomy = HostPressure {
        available_bytes: Some(400 * GIB),
        cgroup_memory: Some(Pressure {
            some: 5.0,
            full: 0.0,
        }),
        ..calm()
    };
    capacity.update(Some(roomy), now + Duration::from_secs(5));
    assert_eq!(capacity.current_limit(), 204);
    assert_eq!(capacity.status().unwrap().reason, "cgroup memory PSI");

    // The workstation snapshot leaves 206 GiB available of 251 GiB total.
    let cache_heavy = HostPressure {
        effective_memory_limit_bytes: Some(251 * GIB),
        ..calm()
    };
    capacity.update(Some(cache_heavy), now + Duration::from_secs(6));
    assert_eq!(capacity.current_limit(), 204);
    assert_eq!(capacity.status().unwrap().reason, "host memory headroom");

    let fresh = Capacity::new(workstation());
    let start = Instant::now();
    for second in (0..=60).step_by(5) {
        fresh.update(Some(cache_heavy), start + Duration::from_secs(second));
        assert!((66..=204).contains(&fresh.current_limit()));
    }
    assert_eq!(fresh.current_limit(), 204);
    assert_eq!(fresh.status().unwrap().reason, "host memory headroom");
}

#[test]
fn restart_keeps_the_floor_with_an_exhausted_memory_budget() {
    let mut target = workstation();
    target.memory.limit_bytes = Some(super::super::GIB);
    let before_restart = Capacity::new(target);
    before_restart.update(Some(calm()), Instant::now());
    assert_eq!(before_restart.current_limit(), 66);

    // A daemon generation creates fresh capacity; limits are not persisted.
    let after_restart = Capacity::new(target);
    assert_eq!(after_restart.current_limit(), 66);
    let mut signals = calm();
    signals.available_bytes = Some(0);
    after_restart.update(Some(signals), Instant::now());
    assert_eq!(after_restart.current_limit(), 66);
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn frontend_budget_is_per_request_and_drops_with_the_compiler() {
    let capacity = Arc::new(Capacity::new(Target {
        floor: 8,
        ceiling: 16,
        memory: Default::default(),
        logical_cpus: 16,
    }));
    let mut small = capacity.acquire(2, false).await;
    assert_eq!(small.reserve_frontend(2, 8, 0), 2);
    let mut wide = capacity.acquire(2, false).await;
    assert_eq!(wide.reserve_frontend(16, 8, 0), 4);
    assert_eq!(capacity.available_permits(), 2);
    drop(small);
    let mut next = capacity.acquire(2, false).await;
    assert_eq!(next.reserve_frontend(2, 8, 0), 1);
    drop(next);
    drop(wide);
    assert_eq!(capacity.available_permits(), 8);
    let mut recovered = capacity.acquire(2, false).await;
    assert_eq!(recovered.reserve_frontend(16, 8, 0), 8);
    drop(recovered);
    assert_eq!(capacity.available_permits(), 8);
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn frontend_budget_declines_extra_workers_when_queued_or_under_pressure() {
    let capacity = Arc::new(Capacity::new(Target {
        floor: 8,
        ceiling: 16,
        memory: Default::default(),
        logical_cpus: 16,
    }));
    for (cpus, memory, queued) in [(8, 8, 1), (8, 1, 0), (1, 8, 0)] {
        let mut permit = capacity.acquire(2, false).await;
        assert_eq!(permit.reserve_frontend(cpus, memory, queued), 1);
    }
    let mut cancelled = Box::pin(async {
        let mut permit = capacity.acquire(2, false).await;
        assert_eq!(permit.reserve_frontend(8, 8, 0), 8);
        std::future::pending::<()>().await;
    });
    assert!(
        std::future::poll_fn(|cx| std::task::Poll::Ready(
            std::future::Future::poll(cancelled.as_mut(), cx).is_pending()
        ))
        .await
    );
    assert_eq!(capacity.available_permits(), 0);
    drop(cancelled);
    assert_eq!(capacity.available_permits(), 8);
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn shrink_drains_active_permits_before_granting_again() {
    let capacity = Arc::new(Capacity::new(Target {
        floor: 2,
        ceiling: 4,
        memory: Default::default(),
        logical_cpus: 16,
    }));
    capacity.state.lock().limit = CompileLimit::new(4, capacity.target);
    let first = capacity.acquire(2, false).await;
    let second = capacity.acquire(2, false).await;
    let third = capacity.acquire(2, false).await;
    capacity.update(None, Instant::now());
    let shrunk = capacity.status().expect("adaptive capacity status");
    assert_eq!(shrunk.limit, 2);
    assert_eq!(shrunk.held_units, 6);
    assert!(capacity.try_acquire(1, false).is_none());
    drop(first);
    assert!(capacity.try_acquire(1, false).is_none());
    drop(second);
    assert!(capacity.try_acquire(1, false).is_some());
    drop(third);
    assert_eq!(capacity.status().unwrap().held_units, 0);
}

#[test]
fn a_memory_share_holds_while_the_limit_moves() {
    // soldr#5284: a unit admitted at 84 slots keeps 60% of the slots when
    // the limit grows to 320, so a second 60% unit still cannot join it.
    let capacity = Arc::new(Capacity::new(Target {
        floor: 84,
        ceiling: 320,
        memory: Default::default(),
        logical_cpus: 80,
    }));
    let admit = |demand| capacity.try_acquire_locked(&mut capacity.state.lock(), demand, false, "");
    let held = || capacity.status().unwrap().held_units;
    let sixty_percent = Demand::compile(2, 384);
    let first = admit(sixty_percent).expect("an idle host admits it");
    assert_eq!((first.units, held()), (101, 101));

    capacity.state.lock().limit = CompileLimit::new(320, capacity.target);
    assert_eq!(held(), 384);
    assert!(admit(sixty_percent).is_none());
    let light = admit(2.into()).expect("the other 40% stays usable");
    assert_eq!(held(), 386);

    // A shrink scales it back instead of blocking everything else.
    capacity.state.lock().limit = CompileLimit::new(84, capacity.target);
    assert_eq!(held(), 103);
    drop((first, light));
    assert_eq!(held(), 0);
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn resident_lease_and_compiler_make_progress_at_a_one_slot_floor() {
    let capacity = Arc::new(Capacity::new(Target {
        floor: 1,
        ceiling: 12,
        memory: Default::default(),
        logical_cpus: 3,
    }));
    let signals = HostPressure {
        available_bytes: Some(0),
        effective_memory_limit_bytes: Some(7 * super::super::GIB),
        ..calm()
    };
    capacity.update(Some(signals), Instant::now());
    assert_eq!(capacity.status().unwrap().limit, 1);

    // First resident lease (e.g., rustfmt or nextest requesting 1 slot = 2 units)
    // clamps to 1 unit rather than deadlocking, leaving 1 unit for a compiler.
    let resident =
        kernal_api::rt::tokio::time::timeout(Duration::from_secs(2), capacity.acquire(2, true))
            .await
            .expect("resident lease must not deadlock at 1-slot floor");
    assert_eq!(resident.units, 1);

    // A second resident lease waits while the first holds the 1-slot budget.
    let mut second_resident = std::pin::pin!(capacity.acquire(2, true));
    assert!(
        std::future::poll_fn(|cx| {
            use std::future::Future;
            std::task::Poll::Ready(second_resident.as_mut().poll(cx).is_pending())
        })
        .await
    );

    // A compiler spawned alongside the resident lease still makes progress.
    let compiler =
        kernal_api::rt::tokio::time::timeout(Duration::from_secs(2), capacity.acquire(2, false))
            .await
            .expect("compiler must still fit beside the resident lease at 1-slot floor");
    assert_eq!(compiler.units, 1);

    drop((compiler, resident));
    let second = kernal_api::rt::tokio::time::timeout(Duration::from_secs(2), second_resident)
        .await
        .expect("queued resident lease proceeds after the first drops");
    assert_eq!(second.units, 1);
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn fair_share_prevents_one_session_burst_from_starving_another() {
    let capacity = Arc::new(Capacity::new(Target {
        floor: 2,
        ceiling: 2,
        memory: Default::default(),
        logical_cpus: 2,
    }));
    let a1 = capacity.acquire_for_session(1, false, Some("sess-a")).await;
    let a2 = capacity.acquire_for_session(1, false, Some("sess-a")).await;

    let order = Arc::new(Mutex::new(Vec::<&'static str>::new()));
    let a3 = kernal_api::rt::tokio::spawn({
        let capacity = capacity.clone();
        let order = order.clone();
        async move {
            let p = capacity.acquire_for_session(1, false, Some("sess-a")).await;
            order.lock().push("a3");
            p
        }
    });
    let a4 = kernal_api::rt::tokio::spawn({
        let capacity = capacity.clone();
        let order = order.clone();
        async move {
            let p = capacity.acquire_for_session(1, false, Some("sess-a")).await;
            order.lock().push("a4");
            p
        }
    });
    // Ensure a3 and a4 are queued before b1 arrives.
    kernal_api::rt::tokio::task::yield_now().await;
    kernal_api::rt::tokio::task::yield_now().await;

    let b1 = kernal_api::rt::tokio::spawn({
        let capacity = capacity.clone();
        let order = order.clone();
        async move {
            let p = capacity.acquire_for_session(1, false, Some("sess-b")).await;
            order.lock().push("b1");
            p
        }
    });
    kernal_api::rt::tokio::task::yield_now().await;
    kernal_api::rt::tokio::task::yield_now().await;

    // Releasing one slot from sess-a leaves sess-a with 1 active and sess-b with 0:
    // fair-share must admit b1 ahead of a3 and a4.
    drop(a1);
    let p_b1 = kernal_api::rt::tokio::time::timeout(Duration::from_secs(2), b1)
        .await
        .expect("b1 admitted promptly ahead of sess-a burst")
        .expect("b1 task ok");
    assert_eq!(order.lock().as_slice(), &["b1"]);

    drop((a2, p_b1));
    let p_a3 = kernal_api::rt::tokio::time::timeout(Duration::from_secs(2), a3)
        .await
        .expect("a3 admitted")
        .expect("a3 task ok");
    let p_a4 = kernal_api::rt::tokio::time::timeout(Duration::from_secs(2), a4)
        .await
        .expect("a4 admitted")
        .expect("a4 task ok");
    drop((p_a3, p_a4));
    assert_eq!(capacity.available_permits(), 2);
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn cancelling_selected_fair_share_waiter_wakes_next_waiter() {
    let capacity = Arc::new(Capacity::new(Target {
        floor: 1,
        ceiling: 1,
        memory: Default::default(),
        logical_cpus: 1,
    }));
    let holder = capacity.acquire_for_session(1, false, Some("sess-a")).await;

    let cancelled = kernal_api::rt::tokio::spawn({
        let capacity = capacity.clone();
        async move { capacity.acquire_for_session(1, false, Some("sess-b")).await }
    });
    kernal_api::rt::tokio::task::yield_now().await;
    let next = kernal_api::rt::tokio::spawn({
        let capacity = capacity.clone();
        async move { capacity.acquire_for_session(1, false, Some("sess-c")).await }
    });
    kernal_api::rt::tokio::task::yield_now().await;

    cancelled.abort();
    let _ = cancelled.await;
    drop(holder);

    let permit = kernal_api::rt::tokio::time::timeout(Duration::from_secs(2), next)
        .await
        .expect("next waiter must not wedge after cancellation")
        .expect("next task ok");
    drop(permit);
    assert_eq!(capacity.available_permits(), 1);
}

/// RED -> GREEN for soldr#5768 (T6-9): a continuous stream of lint waiters
/// must not starve a queued ordinary waiter — after bounded consecutive
/// lint grants (`MAX_CONSECUTIVE_LINT_GRANTS`), the ordinary waiter is
/// promoted and admitted promptly.
#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn ordinary_waiter_is_not_starved_behind_continuous_lint_stream() {
    let capacity = Arc::new(Capacity::new(Target {
        floor: 1,
        ceiling: 1,
        memory: Default::default(),
        logical_cpus: 1,
    }));
    let mut holder = capacity
        .acquire_for_session_with_priority(1, false, Some("init"), false)
        .await;

    let ordinary = kernal_api::rt::tokio::spawn({
        let capacity = capacity.clone();
        async move {
            capacity
                .acquire_for_session_with_priority(1, false, Some("ordinary"), false)
                .await
        }
    });
    kernal_api::rt::tokio::task::yield_now().await;
    kernal_api::rt::tokio::task::yield_now().await;

    // Continuously enqueue fresh lint waiters on every release.
    let mut lint_grants = 0usize;
    let mut ordinary_admitted = false;
    let mut pending_lints = Vec::new();
    for round in 0..10 {
        let cap = capacity.clone();
        let sess = format!("lint-{round}");
        pending_lints.push(kernal_api::rt::tokio::spawn(async move {
            cap.acquire_for_session_with_priority(1, false, Some(&sess), true)
                .await
        }));
        kernal_api::rt::tokio::task::yield_now().await;
        kernal_api::rt::tokio::task::yield_now().await;

        drop(holder);
        kernal_api::rt::tokio::task::yield_now().await;
        kernal_api::rt::tokio::task::yield_now().await;

        if ordinary.is_finished() {
            let p = ordinary.await.expect("ordinary task ok");
            drop(p);
            ordinary_admitted = true;
            break;
        }
        // One of the lint tasks got the slot; drain whichever finished and
        // treat it as the next holder.
        let pos = pending_lints
            .iter()
            .position(|h| h.is_finished())
            .expect("a lint task must have acquired the freed slot");
        holder = pending_lints.swap_remove(pos).await.expect("lint task ok");
        lint_grants += 1;
    }
    assert!(
        ordinary_admitted,
        "ordinary waiter must be admitted despite continuous lint arrivals"
    );
    assert!(
        lint_grants <= MAX_CONSECUTIVE_LINT_GRANTS as usize,
        "ordinary waiter should wait at most {MAX_CONSECUTIVE_LINT_GRANTS} lint grants, waited {lint_grants}"
    );
    for h in pending_lints {
        h.abort();
        let _ = h.await;
    }
    assert_eq!(capacity.available_permits(), 1);
}

/// RED -> GREEN for soldr#5768 (T6-9): an ordinary waiter aged past
/// `ORDINARY_PROMOTION_AGE` is promoted into the high-priority tier even
/// before `MAX_CONSECUTIVE_LINT_GRANTS` elapse.
#[test]
fn aged_ordinary_waiter_is_promoted_to_high_priority_tier() {
    let capacity = Capacity::new(Target {
        floor: 1,
        ceiling: 1,
        memory: Default::default(),
        logical_cpus: 1,
    });
    let now = Instant::now();
    let mut state = capacity.state.lock();
    state.compile_waiters.push(CompileWaiter {
        id: 1,
        session: "ordinary".into(),
        lint: false,
        demand: Demand::from(1),
        enqueued_at: now - ORDINARY_PROMOTION_AGE - Duration::from_secs(1),
        backfills_bypassed: 0,
        notify: Arc::new(Notify::new()),
    });
    state.compile_waiters.push(CompileWaiter {
        id: 2,
        session: "lint".into(),
        lint: true,
        demand: Demand::from(1),
        enqueued_at: now,
        backfills_bypassed: 0,
        notify: Arc::new(Notify::new()),
    });
    let (idx, bypassed) = capacity
        .pick_next_waiter_index_locked(&state, now)
        .expect("selected waiter");
    assert_eq!(state.compile_waiters[idx].id, 1);
    assert_eq!(bypassed, None);
}

/// RED -> GREEN for soldr#5768 (T6-9): a small 1-unit metadata waiter
/// backfills immediately when 12 of 132 units are free behind a queued
/// 18-unit heavy waiter, while the heavy waiter stops being bypassed after
/// `MAX_BACKFILLS_PER_HEAD` so it still makes bounded progress.
#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn small_waiter_backfills_behind_heavy_waiter_while_preserving_heavy_progress() {
    let capacity = Arc::new(Capacity::new(Target {
        floor: 66,
        ceiling: 512,
        memory: Default::default(),
        logical_cpus: 128,
    }));
    // Hold 120 of 132 units -> 12 units free.
    let mut holders = Vec::new();
    for _ in 0..60 {
        holders.push(capacity.acquire(2, false).await);
    }
    assert_eq!(capacity.status().unwrap().held_units, 120);

    // Queue an 18-unit waiter ahead of a 1-unit metadata waiter.
    let heavy = kernal_api::rt::tokio::spawn({
        let capacity = capacity.clone();
        async move {
            capacity
                .acquire_for_session_with_priority(18, false, Some("heavy"), false)
                .await
        }
    });
    kernal_api::rt::tokio::task::yield_now().await;
    kernal_api::rt::tokio::task::yield_now().await;
    assert!(
        !heavy.is_finished(),
        "18-unit waiter does not fit in 12 units"
    );

    // 1-unit metadata waiter must backfill immediately without HOL blocking!
    let small = kernal_api::rt::tokio::time::timeout(
        Duration::from_secs(2),
        capacity.acquire_for_session_with_priority(1, false, Some("meta"), false),
    )
    .await
    .expect("1-unit metadata waiter must backfill immediately around blocked 18-unit waiter");
    assert_eq!(small.units, 1);
    drop(small);

    // Once the heavy head has been bypassed `MAX_BACKFILLS_PER_HEAD` times,
    // further small waiters must NOT starve it — releasing running permits
    // admits the heavy waiter next.
    for _ in 1..MAX_BACKFILLS_PER_HEAD {
        let p = kernal_api::rt::tokio::time::timeout(
            Duration::from_secs(2),
            capacity.acquire_for_session_with_priority(1, false, Some("meta"), false),
        )
        .await
        .expect("backfill within cap");
        drop(p);
    }
    let mut blocked_small = std::pin::pin!(capacity.acquire_for_session_with_priority(
        1,
        false,
        Some("meta-after-cap"),
        false,
    ));
    assert!(
        std::future::poll_fn(|cx| {
            use std::future::Future;
            std::task::Poll::Ready(blocked_small.as_mut().poll(cx).is_pending())
        })
        .await,
        "small waiter must yield once heavy waiter reaches its backfill cap"
    );

    // Free 6 more units (total 18 free) -> heavy waiter acquires immediately!
    for _ in 0..3 {
        holders.pop();
    }
    let heavy_permit = kernal_api::rt::tokio::time::timeout(Duration::from_secs(2), heavy)
        .await
        .expect("heavy waiter must make bounded progress once 18 units are free")
        .expect("heavy task ok");
    assert_eq!(heavy_permit.units, 18);
    drop(heavy_permit);

    let after_heavy = kernal_api::rt::tokio::time::timeout(Duration::from_secs(2), blocked_small)
        .await
        .expect("small waiter proceeds after heavy waiter");
    drop((after_heavy, holders));
    assert_eq!(capacity.status().unwrap().held_units, 0);
}

fn fixed(slots: usize) -> Arc<Capacity> {
    Arc::new(Capacity::new(Target {
        floor: slots,
        ceiling: slots,
        memory: Default::default(),
        logical_cpus: slots,
    }))
}

/// Queue a compile that has already waited `age_secs`, as in a deep backlog.
async fn queue_aged(
    capacity: &Arc<Capacity>,
    units: usize,
    session: &str,
    age_secs: u64,
) -> kernal_api::rt::tokio::task::JoinHandle<Permit> {
    let before = capacity.state.lock().compile_waiters.len();
    let task = kernal_api::rt::tokio::spawn({
        let capacity = capacity.clone();
        let session = session.to_owned();
        async move {
            let mut ticket = WaiterTicket::with_age(Duration::from_secs(age_secs), 0);
            capacity
                .acquire_compile_with_ticket(units, Some(&session), false, &mut ticket)
                .await
        }
    });
    while capacity.state.lock().compile_waiters.len() == before {
        kernal_api::rt::tokio::task::yield_now().await;
    }
    task
}

/// A unit is free and the oldest waiter fits in it, so a younger, larger
/// waiter must not hold the queue for itself.
#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn a_younger_heavy_waiter_cannot_hold_free_budget_against_the_oldest() {
    let capacity = fixed(4);
    let mut running = Vec::new();
    for _ in 0..4 {
        running.push(capacity.acquire_for_session(1, false, Some("busy")).await);
    }
    let oldest = queue_aged(&capacity, 1, "busy", 30).await;
    let heavy = queue_aged(&capacity, 4, "idle", 20).await;

    running.pop();
    let permit = kernal_api::rt::tokio::time::timeout(Duration::from_secs(2), oldest)
        .await
        .expect("one unit is free and the oldest waiter needs one")
        .expect("task ok");
    assert!(!heavy.is_finished());
    heavy.abort();
    drop((permit, running));
}

/// A stream of new sessions, each holding nothing, wins every fair-share
/// comparison against a session that has a long compile running. The oldest
/// waiter must still get a turn after a bounded number of grants.
#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn the_oldest_waiter_is_overtaken_a_bounded_number_of_times() {
    let capacity = fixed(2);
    let _long = capacity.acquire_for_session(1, false, Some("long")).await;
    let mut current = capacity.acquire_for_session(1, false, Some("new-0")).await;
    let oldest = queue_aged(&capacity, 1, "long", 30).await;

    let mut overtaken = 0;
    for turn in 1..=20 {
        let newcomer = queue_aged(&capacity, 1, &format!("new-{turn}"), 20).await;
        drop(current);
        for _ in 0..10 {
            kernal_api::rt::tokio::task::yield_now().await;
        }
        if oldest.is_finished() {
            newcomer.abort();
            break;
        }
        current = kernal_api::rt::tokio::time::timeout(Duration::from_secs(2), newcomer)
            .await
            .expect("someone takes the free unit")
            .expect("task ok");
        overtaken += 1;
    }
    assert!(
        oldest.is_finished() && overtaken <= 4,
        "oldest waiter overtaken {overtaken} times"
    );
}

/// Synthetic backlog for comparing waiter selection, in real time with fake
/// compilers that only sleep. 66 slots (132 units), 400 requests from four
/// large builds and twenty small ones, then a new one-request build every
/// 2 ms. One unit in 25 needs 40 units. Run with `--ignored --nocapture`.
#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
#[ignore = "load measurement, not a check"]
async fn measure_synthetic_backlog() {
    let capacity = Arc::new(Capacity::new(Target {
        floor: 66,
        ceiling: 512,
        memory: Default::default(),
        logical_cpus: 128,
    }));
    let stats = Arc::new(Mutex::new((Vec::<Duration>::new(), 0u128, 0u128)));
    let compile = |session: String, i: u64| {
        let (capacity, stats) = (capacity.clone(), stats.clone());
        let units = match i % 25 {
            0 => 40,
            n if n % 3 == 0 => 1,
            _ => 4,
        };
        // 20 to 200 ms, and every 97th compile takes 2 s.
        let run = Duration::from_millis(if i % 97 == 0 {
            2000
        } else {
            20 + i * 37 % 181
        });
        kernal_api::rt::tokio::spawn(async move {
            let queued = Instant::now();
            let mut ticket = WaiterTicket::with_age(Duration::from_secs(20), 0);
            let permit = capacity
                .acquire_compile_with_ticket(units, Some(&session), false, &mut ticket)
                .await;
            let waited = queued.elapsed();
            kernal_api::rt::tokio::time::sleep(run).await;
            let mut stats = stats.lock();
            stats.0.push(waited);
            stats.1 += run.as_millis();
            stats.2 += run.as_millis() * permit.units as u128;
        })
    };
    let started = Instant::now();
    let mut tasks = Vec::new();
    for i in 0..400u64 {
        let session = if i % 20 == 7 {
            format!("small-{}", i / 20)
        } else {
            format!("big-{}", i % 4)
        };
        tasks.push(compile(session, i + 1));
    }
    for i in 0..600u64 {
        kernal_api::rt::tokio::time::sleep(Duration::from_millis(2)).await;
        tasks.push(compile(format!("new-{i}"), 401 + i));
    }
    for task in tasks {
        task.await.expect("compile task");
    }
    let wall = started.elapsed().as_millis();
    let mut stats = stats.lock();
    stats.0.sort();
    let done = stats.0.len();
    println!(
        "completed={done} wall_ms={wall} per_min={} wait_p50_ms={} wait_p99_ms={} \
         wait_max_ms={} mean_running={:.1} mean_units={:.1}",
        done as u128 * 60_000 / wall,
        stats.0[done / 2].as_millis(),
        stats.0[done * 99 / 100].as_millis(),
        stats.0[done - 1].as_millis(),
        stats.1 as f64 / wall as f64,
        stats.2 as f64 / wall as f64,
    );
}
