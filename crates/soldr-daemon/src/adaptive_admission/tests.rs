use super::*;
use crate::platform::host::pressure::Pressure;

fn target() -> Target {
    Target::new(
        soldr_core::core::jobs::resolve_compile_jobs_from(None, None, None, 10),
        true,
        true,
        16,
        None,
    )
}

fn idle() -> HostPressure {
    HostPressure {
        cpu_busy: 23.0,
        cpu: Pressure {
            some: 2.0,
            full: 0.0,
        },
        memory: Pressure::default(),
        io: Pressure::default(),
        cgroup_memory: None,
        available_bytes: Some(128 * GIB),
        effective_memory_limit_bytes: None,
        available_is_cgroup: false,
    }
}

fn decide(target: Target, signals: Option<HostPressure>, slots: usize, seconds: u64) -> Decision {
    admission(
        target,
        signals,
        History {
            slots,
            dwell: Duration::from_secs(seconds),
        },
    )
}

#[test]
fn idle_grows_with_dwell_and_stops_at_the_ceiling() {
    assert_eq!(decide(target(), Some(idle()), 10, 2).slots, 10);
    assert!(decide(target(), Some(idle()), 10, 5).slots > 10);
    assert_eq!(decide(target(), Some(idle()), 63, 5).slots, 64);
    assert_eq!(decide(target(), Some(idle()), 64, 5).slots, 64);
}

#[test]
fn cpu_and_io_pressure_shrink_without_crossing_the_floor_while_memory_psi_can_throttle_below() {
    for signals in [
        HostPressure {
            cpu_busy: 95.0,
            ..idle()
        },
        HostPressure {
            cpu: Pressure {
                some: 35.0,
                full: 0.0,
            },
            ..idle()
        },
        HostPressure {
            cpu: Pressure {
                some: 2.0,
                full: 5.0,
            },
            ..idle()
        },
        HostPressure {
            io: Pressure {
                some: 15.0,
                full: 0.0,
            },
            ..idle()
        },
        HostPressure {
            io: Pressure {
                some: 5.0,
                full: 5.0,
            },
            ..idle()
        },
    ] {
        assert_eq!(decide(target(), Some(signals), 20, 2).slots, 20);
        assert!(decide(target(), Some(signals), 20, 5).slots < 20);
        assert_ne!(
            decide(target(), Some(signals), 20, 5).reason,
            "minimum dwell"
        );
        assert_eq!(decide(target(), Some(signals), 11, 5).slots, 10);
        assert_eq!(decide(target(), Some(signals), 10, 5).slots, 10);
    }

    // Memory PSI must be able to throttle below the CPU topology floor down to 1.
    for signals in [
        HostPressure {
            memory: Pressure {
                some: 5.0,
                full: 0.0,
            },
            ..idle()
        },
        HostPressure {
            memory: Pressure {
                some: 2.0,
                full: 2.0,
            },
            ..idle()
        },
    ] {
        assert_eq!(decide(target(), Some(signals), 20, 2).slots, 20);
        assert_eq!(decide(target(), Some(signals), 20, 5).slots, 15);
        assert_eq!(decide(target(), Some(signals), 10, 5).slots, 8);
        assert_eq!(decide(target(), Some(signals), 2, 5).slots, 1);
        assert_eq!(decide(target(), Some(signals), 1, 5).slots, 1);
    }
}

#[test]
fn neutral_band_holds_and_missing_telemetry_returns_to_floor() {
    let neutral = HostPressure {
        cpu_busy: 78.0,
        ..idle()
    };
    assert_eq!(decide(target(), Some(neutral), 20, 5).slots, 20);
    assert_eq!(decide(target(), None, 20, 5).slots, 10);
}

#[test]
fn explicit_soldr_jobs_pins_even_below_the_floor() {
    let jobs = soldr_core::core::jobs::resolve_compile_jobs_from(Some("3"), Some(5), Some("7"), 10);
    let target = Target::new(jobs, true, true, 16, None);
    assert!(!target.adaptive());
    assert_eq!(decide(target, Some(idle()), 3, 5).slots, 3);
}

#[test]
fn opt_out_and_unsupported_hosts_use_the_floor() {
    let jobs = soldr_core::core::jobs::resolve_compile_jobs_from(None, None, None, 10);
    for (enabled, supported) in [(false, true), (true, false)] {
        let target = Target::new(jobs, enabled, supported, 16, Some(40));
        assert!(!target.adaptive());
        assert_eq!(decide(target, Some(idle()), 10, 5).slots, 10);
    }
}

#[test]
fn metadata_is_cheaper_without_discarding_memory_weight() {
    assert_eq!(compile_cost(1, true, true, 2), 1);
    assert_eq!(compile_cost(1, false, true, 2), 2);
    assert_eq!(compile_cost(3, true, true, 2), 3);
    assert_eq!(compile_cost(3, false, true, 2), 3);
    assert_eq!(compile_cost(1, true, false, 2), 1);
}

#[test]
fn only_metadata_and_dependency_outputs_are_metadata_only() {
    for (args, metadata) in [
        (vec!["--emit=dep-info,metadata"], true),
        (vec!["--emit", "metadata=out.rmeta,dep-info"], true),
        (vec!["--emit=metadata,link"], false),
        (vec!["--emit=metadata", "--emit=obj"], false),
        (vec!["--emit=dep-info"], false),
        (vec!["--crate-type=lib"], false),
    ] {
        let args = args.into_iter().map(String::from).collect::<Vec<_>>();
        assert_eq!(metadata_only(&args), metadata, "{args:?}");
    }
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn metadata_fits_two_per_slot_and_running_count_respects_ceiling() {
    use std::sync::Arc;

    let capacity = Arc::new(capacity::Capacity::new(Target {
        floor: 2,
        ceiling: 3,
        memory: Default::default(),
        logical_cpus: 16,
    }));
    let codegen = capacity.acquire(2, false).await;
    let check = capacity.acquire(1, false).await;
    let clippy = capacity.acquire(1, false).await;
    let mut next = std::pin::pin!(capacity.acquire(1, false));
    assert!(
        std::future::poll_fn(|cx| {
            use std::future::Future;
            std::task::Poll::Ready(next.as_mut().poll(cx).is_pending())
        })
        .await
    );
    drop(clippy);
    let dylint = next.await;
    assert_eq!(capacity.status().unwrap().held_units, 4);
    drop((codegen, check, dylint));
    assert_eq!(capacity.status().unwrap().held_units, 0);
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn a_waiting_resident_lease_cannot_block_the_current_leases_compilers() {
    use std::sync::Arc;

    let capacity = Arc::new(capacity::Capacity::new(Target {
        floor: 4,
        ceiling: 4,
        memory: Default::default(),
        logical_cpus: 16,
    }));
    let resident = capacity.acquire(3, true).await;
    let mut waiting_lease = std::pin::pin!(capacity.acquire(2, true));
    assert!(
        std::future::poll_fn(|cx| {
            use std::future::Future;
            std::task::Poll::Ready(waiting_lease.as_mut().poll(cx).is_pending())
        })
        .await
    );
    // This large request is clamped after the resident reservation is known.
    let compiler =
        kernal_api::rt::tokio::time::timeout(Duration::from_secs(2), capacity.acquire(4, false))
            .await
            .expect("the current resident workload can still get compiler capacity");
    assert_eq!(compiler.units, 1);
    drop((compiler, resident));
    assert_eq!(waiting_lease.await.units, 2);
}

#[test]
fn cgroup_headroom_throttles_below_floor_with_idle_host() {
    // 16-thread host (floor=10) inside a tight cgroup with only 3 GiB free:
    // (3 GiB - 2 GiB reserve) / 1 GiB = 1 slot, not 10 slots.
    let mut signals = idle();
    signals.available_bytes = Some(3 * GIB);
    signals.effective_memory_limit_bytes = Some(8 * GIB);
    signals.available_is_cgroup = true;
    let throttled = decide(target(), Some(signals), 10, 0);
    assert_eq!(throttled.slots, 1);
    assert!(throttled.reason.contains("cgroup memory headroom 3.0 GiB"));

    // Growth is also blocked when available < 15% of effective limit even when
    // slots_max would allow more slots (e.g. 12 GiB free of 100 GiB limit).
    let mut pct_blocked = idle();
    pct_blocked.available_bytes = Some(12 * GIB);
    pct_blocked.effective_memory_limit_bytes = Some(100 * GIB);
    pct_blocked.available_is_cgroup = true;
    let blocked = decide(target(), Some(pct_blocked), 10, 5);
    assert_eq!(blocked.slots, 10);
    assert!(blocked.reason.contains("cgroup memory headroom 12.0 GiB"));
}

#[test]
fn critical_cgroup_headroom_bypasses_dwell_and_drops_to_one_slot() {
    let signals = HostPressure {
        available_bytes: Some(GIB),
        effective_memory_limit_bytes: Some(32 * GIB),
        available_is_cgroup: true,
        ..idle()
    };
    assert_eq!(decide(target(), Some(signals), 20, 0).slots, 1);
    assert_eq!(decide(target(), Some(signals), 10, 0).slots, 1);
}

#[test]
fn headroom_bounds_total_slots_without_double_counting_floor() {
    // 5 GiB available with 2 GiB reserve and 1 GiB/slot fits 3 total slots,
    // never floor (10) + 3 = 13.
    let mut tight = idle();
    tight.available_bytes = Some(5 * GIB);
    assert_eq!(decide(target(), Some(tight), 11, 5).slots, 3);
    assert_eq!(decide(target(), Some(tight), 20, 0).slots, 3);

    // 15 GiB available fits 13 total slots: grows from 11 to 13, shrinks 20 -> 13.
    let mut roomy = idle();
    roomy.available_bytes = Some(15 * GIB);
    assert_eq!(decide(target(), Some(roomy), 11, 5).slots, 13);
    assert_eq!(decide(target(), Some(roomy), 20, 0).slots, 13);

    // Total memory limit also caps total slots (16 GiB limit -> max 14 slots).
    let mut limited = idle();
    limited.available_bytes = Some(16 * GIB);
    limited.effective_memory_limit_bytes = Some(16 * GIB);
    assert_eq!(decide(target(), Some(limited), 13, 5).slots, 14);
    limited.available_bytes = Some(20 * GIB);
    assert_eq!(decide(target(), Some(limited), 13, 5).slots, 14);
}

#[test]
fn host_memory_limit_also_sets_the_growth_threshold() {
    // 12 GiB available of 100 GiB total: slots_max = 10, available < 15% (15 GiB).
    let signals = HostPressure {
        available_bytes: Some(12 * GIB),
        effective_memory_limit_bytes: Some(100 * GIB),
        ..idle()
    };
    let decision = decide(target(), Some(signals), 10, 5);
    assert_eq!(decision.slots, 10);
    assert!(decision.reason.contains("host memory headroom"));
}

#[test]
fn startup_memory_cap_throttles_before_first_psi_tick() {
    use crate::platform::host::pressure::MemoryHeadroom;

    let capacity = std::sync::Arc::new(capacity::Capacity::new(target()));
    assert_eq!(capacity.status().unwrap().limit, 10);
    capacity.apply_initial_memory_cap(MemoryHeadroom {
        available_bytes: Some(5 * GIB),
        effective_memory_limit_bytes: Some(8 * GIB),
        available_is_cgroup: true,
    });
    let status = capacity.status().unwrap();
    assert_eq!(status.limit, 3);
    assert!(status.reason.contains("cgroup memory headroom 5.0 GiB"));
}

#[test]
fn configured_budget_caps_startup_and_growth_on_an_unbounded_runner() {
    let mut target = target();
    target.memory.limit_bytes = Some(16 * GIB);
    target.memory.reserve_bytes = 8 * GIB;
    target.memory.per_slot_bytes = 2 * GIB;
    let capacity = capacity::Capacity::new(target);
    assert_eq!(capacity.status().unwrap().limit, 4);
    assert_eq!(decide(target, None, 4, 5).slots, 4);
    assert_eq!(decide(target, Some(idle()), 4, 5).slots, 4);

    let constrained = HostPressure {
        available_bytes: Some(10 * GIB),
        effective_memory_limit_bytes: Some(12 * GIB),
        available_is_cgroup: true,
        ..idle()
    };
    assert_eq!(decide(target, Some(constrained), 4, 5).slots, 1);
}

#[test]
fn llvm_fanout_and_lto_cost_more_without_charging_metadata() {
    let one = ["-C".into(), "codegen-units=1".into()];
    let many = ["-Ccodegen-units=256".into()];
    let long_many = ["--codegen=codegen-units=256".into()];
    let thin_lto = ["-Ccodegen-units=256".into(), "-Clto=thin".into()];
    let fat_lto = ["-C".into(), "codegen-units=1".into(), "-Clto".into()];
    assert!(codegen_cost(&many, 16) > codegen_cost(&one, 16));
    assert_eq!(codegen_cost(&many, 16), codegen_cost(&long_many, 16));
    assert!(codegen_cost(&thin_lto, 16) > codegen_cost(&many, 16));
    assert!(codegen_cost(&fat_lto, 16) > codegen_cost(&one, 16));
    assert_eq!(codegen_cost(&many, 1), codegen_cost(&one, 1));
    let release = ["-Copt-level=3".into()];
    let incremental = ["-C".into(), "incremental=/tmp/incremental".into()];
    assert_eq!(
        crate::memory_estimate::codegen_options(&release).units(),
        16
    );
    assert_eq!(
        crate::memory_estimate::codegen_options(&incremental).units(),
        256
    );
    assert_eq!(compile_cost(1, true, true, codegen_cost(&many, 16)), 1);
    assert_eq!(compile_cost(1, false, false, codegen_cost(&many, 16)), 1);
}

#[test]
fn adaptive_env_opt_out_pins_default_floor() {
    let jobs = soldr_core::core::jobs::resolve_compile_jobs_from(None, None, None, 10);
    let disabled = Target::new(
        jobs,
        adaptive_enabled(Some("0"), Some(true)),
        true,
        16,
        None,
    );
    assert_eq!(decide(disabled, Some(idle()), 20, 5).slots, 10);
}

#[test]
fn cgroup_memory_psi_is_named_in_the_decision() {
    let memory = Pressure {
        some: 5.0,
        full: 0.0,
    };
    let signals = HostPressure {
        memory,
        cgroup_memory: Some(memory),
        ..idle()
    };
    let shrink = decide(target(), Some(signals), 20, 5);
    assert_eq!(shrink.slots, 15);
    assert_eq!(shrink.reason, "cgroup memory PSI");
}

#[test]
fn recovery_below_floor_ignores_host_io_psi_and_cpu_busy_without_bursting_above_floor() {
    let tgt = target();
    let floor = tgt.startup_floor();
    assert_eq!(floor, 10);

    for signals in [
        HostPressure {
            available_bytes: Some(32 * GIB),
            memory: Pressure::default(),
            cgroup_memory: Some(Pressure::default()),
            io: Pressure {
                some: 80.0,
                full: 70.0,
            },
            ..idle()
        },
        HostPressure {
            available_bytes: Some(32 * GIB),
            memory: Pressure::default(),
            cgroup_memory: Some(Pressure::default()),
            cpu_busy: 95.0,
            io: Pressure {
                some: 80.0,
                full: 70.0,
            },
            ..idle()
        },
    ] {
        // Starting latched at 1 slot with calm memory must recover toward floor
        // even under heavy host I/O PSI and CPU saturation.
        let mut slots = 1;
        let first = decide(tgt, Some(signals), slots, 5);
        assert!(
            first.slots > 1,
            "expected recovery from 1 slot under calm memory, got {} ({})",
            first.slots,
            first.reason
        );
        for _ in 0..16 {
            slots = decide(tgt, Some(signals), slots, 5).slots;
        }
        assert_eq!(
            slots, floor,
            "recovery must reach startup_floor ({floor}) without bursting above it"
        );
        // Once at floor, heavy I/O or CPU pressure must prevent bursting above floor.
        assert_eq!(decide(tgt, Some(signals), floor, 5).slots, floor);
    }

    // Active memory PSI must still prevent recovery and keep OOM safeguard active.
    let mem_pressure = HostPressure {
        available_bytes: Some(32 * GIB),
        memory: Pressure {
            some: 5.0,
            full: 0.0,
        },
        ..idle()
    };
    assert_eq!(decide(tgt, Some(mem_pressure), 1, 5).slots, 1);
    assert_eq!(decide(tgt, Some(mem_pressure), 2, 5).slots, 1);
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn two_standard_sixteen_cgu_compiles_run_concurrently_at_limit_two() {
    use std::sync::Arc;

    let capacity = Arc::new(capacity::Capacity::new(Target {
        floor: 2,
        ceiling: 8,
        memory: Default::default(),
        logical_cpus: 16,
    }));
    assert_eq!(capacity.current_limit(), 2);

    let args = vec!["-Ccodegen-units=16".to_string()];
    let units = compile_cost(1, false, true, codegen_cost(&args, 16));
    assert_eq!(units, 4);

    let first = capacity.acquire(units, false).await;
    let second = kernal_api::rt::tokio::time::timeout(
        Duration::from_millis(250),
        capacity.acquire(units, false),
    )
    .await
    .expect("two standard 16-CGU compiles must acquire concurrently at limit=2");
    assert_eq!(capacity.running_compiles(), 2);

    let mut third = std::pin::pin!(capacity.acquire(units, false));
    assert!(
        std::future::poll_fn(|cx| {
            use std::future::Future;
            std::task::Poll::Ready(third.as_mut().poll(cx).is_pending())
        })
        .await
    );
    drop((first, second));
    let _third = third.await;
}
