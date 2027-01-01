use super::*;
use crate::platform::host::pressure::{MemoryBoundary, Pressure};

fn cgroup_cap(limit_bytes: u64, headroom_bytes: Option<u64>) -> MemoryBoundary {
    MemoryBoundary::CgroupCapped {
        limit_bytes,
        headroom_bytes,
    }
}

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
        cpu: Some(Pressure {
            some: 2.0,
            full: 0.0,
        }),
        memory: Some(Pressure::default()),
        io: Some(Pressure::default()),
        cgroup_memory: None,
        available_bytes: Some(128 * GIB),
        effective_memory_limit_bytes: None,
        memory_boundary: MemoryBoundary::UnboundedHost,
        cpu_throttled: None,
    }
}

fn decide(target: Target, signals: Option<HostPressure>, slots: usize, seconds: u64) -> Decision {
    admission(
        target,
        signals,
        History {
            limit: CompileLimit::new(slots, target),
            dwell: Duration::from_secs(seconds),
            quiet_for: if signals.is_some_and(low_pressure) {
                Duration::from_secs(seconds)
            } else {
                Duration::ZERO
            },
        },
    )
}

#[test]
fn idle_grows_with_dwell_and_stops_at_the_ceiling() {
    assert_eq!(decide(target(), Some(idle()), 10, 2).limit.slots(), 10);
    assert!(decide(target(), Some(idle()), 10, 5).limit.slots() > 10);
    assert_eq!(decide(target(), Some(idle()), 63, 5).limit.slots(), 64);
    assert_eq!(decide(target(), Some(idle()), 64, 5).limit.slots(), 64);
}

#[test]
fn cpu_io_and_memory_pressure_shrink_without_crossing_the_floor() {
    for signals in [
        HostPressure {
            cpu_busy: 95.0,
            ..idle()
        },
        HostPressure {
            cpu: Some(Pressure {
                some: 35.0,
                full: 0.0,
            }),
            ..idle()
        },
        HostPressure {
            cpu: Some(Pressure {
                some: 2.0,
                full: 5.0,
            }),
            ..idle()
        },
        HostPressure {
            io: Some(Pressure {
                some: 15.0,
                full: 0.0,
            }),
            ..idle()
        },
        HostPressure {
            io: Some(Pressure {
                some: 5.0,
                full: 5.0,
            }),
            ..idle()
        },
    ] {
        assert_eq!(decide(target(), Some(signals), 20, 2).limit.slots(), 20);
        assert!(decide(target(), Some(signals), 20, 5).limit.slots() < 20);
        assert_ne!(
            decide(target(), Some(signals), 20, 5).reason,
            "minimum dwell"
        );
        assert_eq!(decide(target(), Some(signals), 11, 5).limit.slots(), 10);
        assert_eq!(decide(target(), Some(signals), 10, 5).limit.slots(), 10);
    }

    // soldr#4858: memory PSI shrinks toward the floor but never below it.
    for signals in [
        HostPressure {
            memory: Some(Pressure {
                some: 5.0,
                full: 0.0,
            }),
            ..idle()
        },
        HostPressure {
            memory: Some(Pressure {
                some: 2.0,
                full: 2.0,
            }),
            ..idle()
        },
    ] {
        assert_eq!(decide(target(), Some(signals), 20, 2).limit.slots(), 20);
        assert_eq!(decide(target(), Some(signals), 20, 5).limit.slots(), 15);
        assert_eq!(decide(target(), Some(signals), 10, 5).limit.slots(), 10);
        // A limit already stuck below the floor recovers to it.
        assert_eq!(decide(target(), Some(signals), 2, 5).limit.slots(), 10);
        assert_eq!(decide(target(), Some(signals), 1, 5).limit.slots(), 10);
        assert_eq!(decide(target(), Some(signals), 1, 0).limit.slots(), 10);
    }
}

/// soldr#4858 decision table: whatever the PSI, with ample memory headroom the
/// limit stays within `floor..=ceiling`.
#[test]
fn limit_stays_between_floor_and_ceiling_for_every_psi_combination() {
    let levels = [0.0, 0.5, 3.9, 4.0, 5.0, 20.0, 100.0];
    let t = target();
    for mem_some in levels {
        for mem_full in [0.0, 0.99, 1.0, 3.0, 100.0] {
            for cgroup in [false, true] {
                for (io, cpu_busy) in [(0.0, 10.0), (15.0, 10.0), (0.0, 95.0)] {
                    let p = Pressure {
                        some: mem_some,
                        full: mem_full,
                    };
                    let signals = HostPressure {
                        cpu_busy,
                        memory: Some(p),
                        cgroup_memory: cgroup.then_some(p),
                        io: Some(Pressure {
                            some: io,
                            full: 0.0,
                        }),
                        ..idle()
                    };
                    for start in [1, 2, 9, 10, 11, 32, 64] {
                        for dwell in [0, 4, 5, 600] {
                            let slots = decide(t, Some(signals), start, dwell).limit.slots();
                            assert!(
                                (t.floor..=t.ceiling).contains(&slots),
                                "start={start} dwell={dwell} mem={mem_some}/{mem_full} \
                                 cgroup={cgroup} io={io} cpu={cpu_busy} -> {slots}"
                            );
                        }
                    }
                }
            }
        }
    }
}

/// The fresh-idle-daemon report: starts at the floor, host PSI about 4%/3%.
#[test]
fn a_fresh_idle_daemon_under_low_host_psi_never_leaves_the_floor() {
    let psi = Pressure {
        some: 4.0,
        full: 3.0,
    };
    let signals = HostPressure {
        memory: Some(psi),
        cgroup_memory: Some(psi),
        ..idle()
    };
    let mut slots = target().floor;
    for _ in 0..600 {
        slots = decide(target(), Some(signals), slots, 5).limit.slots();
        assert!(slots >= 10, "limit fell to {slots}");
    }
}

#[test]
fn neutral_band_holds_and_missing_telemetry_returns_to_floor() {
    let neutral = HostPressure {
        cpu_busy: 78.0,
        ..idle()
    };
    assert_eq!(decide(target(), Some(neutral), 20, 5).limit.slots(), 20);
    assert_eq!(decide(target(), None, 20, 5).limit.slots(), 10);
}

#[test]
fn explicit_soldr_jobs_pins_even_below_the_floor() {
    let jobs = soldr_core::core::jobs::resolve_compile_jobs_from(Some("3"), Some(5), Some("7"), 10);
    let target = Target::new(jobs, true, true, 16, None);
    assert!(!target.adaptive());
    assert_eq!(decide(target, Some(idle()), 3, 5).limit.slots(), 3);
}

#[test]
fn opt_out_and_unsupported_hosts_use_the_floor() {
    let jobs = soldr_core::core::jobs::resolve_compile_jobs_from(None, None, None, 10);
    for (enabled, supported) in [(false, true), (true, false)] {
        let target = Target::new(jobs, enabled, supported, 16, Some(40));
        assert!(!target.adaptive());
        assert_eq!(decide(target, Some(idle()), 10, 5).limit.slots(), 10);
    }
}

#[test]
fn metadata_is_cheaper_without_discarding_memory_weight() {
    let capacity = capacity::Capacity::new(Target {
        floor: 4,
        ceiling: 8,
        memory: Default::default(),
        logical_cpus: 16,
    });
    // Half of the 16 ceiling units is half of the 8 units granted now.
    for (weight, metadata, units) in [(1, true, 1), (1, false, 2), (8, true, 4), (8, false, 4)] {
        let demand = capacity::Demand::compile(compile_cost(metadata, true, 2), weight);
        assert_eq!(capacity.units_for(demand), units, "{weight} {metadata}");
    }
    assert_eq!(compile_cost(true, false, 2), 1);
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
fn cgroup_headroom_shrinks_to_the_floor_with_idle_host() {
    // 16-thread host (floor=10) inside a tight cgroup with only 3 GiB free:
    // The raw estimate is 1 slot. The compile limit still stops at 10.
    let mut signals = idle();
    signals.available_bytes = Some(3 * GIB);
    signals.effective_memory_limit_bytes = Some(8 * GIB);
    signals.memory_boundary = cgroup_cap(8 * GIB, Some(3 * GIB));
    let throttled = decide(target(), Some(signals), 20, 0);
    assert_eq!(throttled.limit.slots(), 10);
    assert_eq!(throttled.reason, "topology floor (cgroup memory headroom)");

    // Growth is also blocked when available < 15% of effective limit even when
    // slots_max would allow more slots (e.g. 12 GiB free of 100 GiB limit).
    let mut pct_blocked = idle();
    pct_blocked.available_bytes = Some(12 * GIB);
    pct_blocked.effective_memory_limit_bytes = Some(100 * GIB);
    pct_blocked.memory_boundary = cgroup_cap(100 * GIB, Some(12 * GIB));
    let blocked = decide(target(), Some(pct_blocked), 10, 5);
    assert_eq!(blocked.limit.slots(), 10);
    assert!(blocked.reason.contains("cgroup memory headroom"));
}

#[test]
fn critical_cgroup_headroom_bypasses_dwell_and_stops_at_the_floor() {
    let signals = HostPressure {
        available_bytes: Some(GIB),
        effective_memory_limit_bytes: Some(32 * GIB),
        memory_boundary: cgroup_cap(32 * GIB, Some(GIB)),
        ..idle()
    };
    assert_eq!(decide(target(), Some(signals), 20, 0).limit.slots(), 10);
    assert_eq!(decide(target(), Some(signals), 10, 0).limit.slots(), 10);
}

#[test]
fn headroom_bounds_total_slots_without_double_counting_floor() {
    // The 3-slot estimate from headroom is bounded by the topology floor.
    let mut tight = idle();
    tight.available_bytes = Some(5 * GIB);
    assert_eq!(decide(target(), Some(tight), 11, 5).limit.slots(), 10);
    assert_eq!(decide(target(), Some(tight), 20, 0).limit.slots(), 10);

    // 15 GiB available fits 13 total slots: grows from 11 to 13, shrinks 20 -> 13.
    let mut roomy = idle();
    roomy.available_bytes = Some(15 * GIB);
    assert_eq!(decide(target(), Some(roomy), 11, 5).limit.slots(), 13);
    assert_eq!(decide(target(), Some(roomy), 20, 0).limit.slots(), 13);

    // Total memory limit also caps total slots (16 GiB limit -> max 14 slots).
    let mut limited = idle();
    limited.available_bytes = Some(16 * GIB);
    limited.effective_memory_limit_bytes = Some(16 * GIB);
    assert_eq!(decide(target(), Some(limited), 13, 5).limit.slots(), 14);
    limited.available_bytes = Some(20 * GIB);
    assert_eq!(decide(target(), Some(limited), 13, 5).limit.slots(), 14);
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
    assert_eq!(decision.limit.slots(), 10);
    assert!(decision.reason.contains("host memory headroom"));
}

#[test]
fn configured_and_effective_memory_limits_cannot_override_the_floor() {
    let effective_limit = HostPressure {
        effective_memory_limit_bytes: Some(3 * GIB),
        ..idle()
    };
    let limited = decide(target(), Some(effective_limit), 20, 0);
    assert_eq!(limited.limit.slots(), 10);
    assert_eq!(limited.reason, "topology floor (effective memory limit)");

    let mut target = target();
    target.memory.limit_bytes = Some(16 * GIB);
    target.memory.reserve_bytes = 8 * GIB;
    target.memory.per_slot_bytes = 2 * GIB;
    let limited = decide(target, Some(idle()), 20, 5);
    assert_eq!(limited.limit.slots(), 10);
    assert_eq!(limited.reason, "topology floor (configured memory budget)");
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
    assert_eq!(compile_cost(true, true, codegen_cost(&many, 16)), 1);
    assert_eq!(compile_cost(false, false, codegen_cost(&many, 16)), 1);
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
    assert_eq!(decide(disabled, Some(idle()), 20, 5).limit.slots(), 10);
}

#[test]
fn cgroup_memory_psi_is_named_in_the_decision() {
    let memory = Pressure {
        some: 5.0,
        full: 0.0,
    };
    let signals = HostPressure {
        memory: Some(memory),
        cgroup_memory: Some(memory),
        ..idle()
    };
    let shrink = decide(target(), Some(signals), 20, 5);
    assert_eq!(shrink.limit.slots(), 15);
    assert_eq!(shrink.reason, "cgroup memory PSI");
}

/// soldr#4740 item 1 (covered by #4895): calm memory + heavy I/O PSI recovers
/// from 1 slot to the floor, but never bursts above it.
#[test]
fn heavy_io_psi_cannot_latch_below_floor_or_burst_above_it() {
    let signals = HostPressure {
        io: Some(Pressure {
            some: 80.0,
            full: 70.0,
        }),
        ..idle()
    };
    assert_eq!(decide(target(), Some(signals), 1, 5).limit.slots(), 10);
    assert_eq!(decide(target(), Some(signals), 10, 5).limit.slots(), 10);
}

/// soldr#4740 item 3: at limit 2 two standard 16-CGU compiles fit together.
#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn two_standard_compiles_run_concurrently_at_limit_two() {
    use std::sync::Arc;

    let capacity = Arc::new(capacity::Capacity::new(Target {
        floor: 2,
        ceiling: 4,
        memory: Default::default(),
        logical_cpus: 16,
    }));
    assert_eq!(capacity.current_limit(), 2);
    let args = ["-Ccodegen-units=16".to_string()];
    let units = || {
        let codegen = cap_codegen_at_low_limit(
            codegen_cost(&args, 16),
            capacity.current_limit(),
            capacity.units_per_slot(),
        );
        compile_cost(false, true, codegen)
    };
    // RED without the cap: the uncapped cost takes the whole 4-unit budget.
    assert!(codegen_cost(&args, 16) >= 3);
    let first = capacity.acquire(units(), false).await;
    let second = kernal_api::rt::tokio::time::timeout(
        Duration::from_secs(2),
        capacity.acquire(units(), false),
    )
    .await
    .expect("second compile must fit at limit 2");
    assert_eq!(capacity.status().unwrap().held_units, 4);
    drop((first, second));
    // Above two slots the CPU weight is untouched.
    assert_eq!(cap_codegen_at_low_limit(4, 3, 2), 4);
}

/// soldr#4858: with memory headroom to spare, no branch of the policy may
/// leave the limit below the topology floor, whatever limit it starts from:
/// telemetry present or missing, any PSI mix, inside or past the dwell. The
/// workstation shape (floor 66, ceiling 512) reported 22 on the growth branch.
#[test]
fn every_branch_lifts_a_below_floor_limit_when_memory_allows() {
    let psi = |some, full| Pressure { some, full };
    let mixes = [
        Some(idle()),
        Some(HostPressure {
            cpu_busy: 78.0,
            ..idle()
        }),
        Some(HostPressure {
            cpu_busy: 95.0,
            ..idle()
        }),
        Some(HostPressure {
            io: Some(psi(20.0, 0.0)),
            ..idle()
        }),
        Some(HostPressure {
            memory: Some(psi(6.0, 0.0)),
            ..idle()
        }),
        Some(HostPressure {
            cgroup_memory: Some(psi(0.0, 2.0)),
            ..idle()
        }),
        Some(HostPressure {
            available_bytes: None,
            ..idle()
        }),
        None,
    ];
    for (floor, ceiling) in [(10, 64), (66, 512)] {
        let jobs = soldr_core::core::jobs::resolve_compile_jobs_from(None, None, None, floor);
        let target = Target::new(jobs, true, true, 16, Some(ceiling));
        assert!(target.adaptive());
        for signals in mixes {
            for limit in 1..target.floor {
                for seconds in [0, 2, 5, 60] {
                    let got = decide(target, signals, limit, seconds).limit.slots();
                    assert!(
                        got >= target.floor,
                        "floor {} limit {limit} dwell {seconds}s signals {signals:?} stayed at {got}",
                        target.floor
                    );
                }
            }
        }
    }
}

/// soldr#4937: a 7-CPU job quota on a 32-core host sizes the ceiling to about
/// 7 + 2, not 4 x the host; no quota leaves the target alone.
#[test]
fn a_cpu_quota_caps_the_ceiling_at_quota_plus_two() {
    let resolved = soldr_core::core::jobs::resolve_compile_jobs_from(None, None, None, 6);
    let host = Target::new(resolved, true, true, 32, None);
    assert_eq!(host.ceiling, 128);
    assert_eq!(host.capped_to_cpu_quota(None).ceiling, 128);
    assert_eq!(host.capped_to_cpu_quota(Some(7.0)).ceiling, 9);
    assert_eq!(host.capped_to_cpu_quota(Some(6.5)).ceiling, 9);
    assert_eq!(host.capped_to_cpu_quota(Some(7.0)).floor, 6);
    // Never below the floor, and a quota larger than the ceiling is a no-op.
    assert_eq!(host.capped_to_cpu_quota(Some(1.0)).ceiling, 6);
    assert_eq!(host.capped_to_cpu_quota(Some(500.0)).ceiling, 128);
    assert_eq!(host.capped_to_cpu_quota(Some(f64::NAN)).ceiling, 128);
    // The capped target stops growing at 9 slots.
    let capped = host.capped_to_cpu_quota(Some(7.0));
    assert_eq!(decide(capped, Some(idle()), 9, 5).limit.slots(), 9);
    assert_eq!(decide(capped, Some(idle()), 7, 5).limit.slots(), 8);
    assert_eq!(decide(capped, Some(idle()), 8, 5).limit.slots(), 9);
}

/// soldr#4937: rising `nr_throttled` is a saturation signal like PSI: it
/// shrinks toward the floor (never below) and blocks growth.
#[test]
fn cfs_throttling_shrinks_toward_the_floor_and_blocks_growth() {
    let throttled = |share| HostPressure {
        cpu_throttled: Some(share),
        ..idle()
    };
    // 24% of periods throttled (the failing CI-full job): shrink.
    assert_eq!(
        decide(target(), Some(throttled(0.24)), 20, 5).limit.slots(),
        15
    );
    assert_eq!(
        decide(target(), Some(throttled(0.24)), 10, 5).limit.slots(),
        10
    );
    let reason = decide(target(), Some(throttled(0.24)), 20, 5).reason;
    assert!(reason.contains("throttling"), "{reason}");
    // Mild throttling: hold, do not grow.
    assert_eq!(
        decide(target(), Some(throttled(0.05)), 12, 5).limit.slots(),
        12
    );
    // None and ~0 keep the idle growth.
    assert!(decide(target(), Some(throttled(0.0)), 12, 5).limit.slots() > 12);
    assert!(decide(target(), Some(idle()), 12, 5).limit.slots() > 12);
}

/// RED -> GREEN for soldr#5768 (T6-9): incremental debug compiles on a 128-core
/// host must not be charged 18 units (9 slots) due to rustc's 256-CGU default;
/// they stay capped at <= 6 units while still preserving `codegen_options.units()`.
#[test]
fn incremental_debug_codegen_cost_is_capped_on_high_core_hosts() {
    let incremental = [
        "--crate-name".into(),
        "foo".into(),
        "-C".into(),
        "incremental=/tmp/inc".into(),
    ];
    let cost = codegen_cost(&incremental, 128);
    assert!(
        cost <= 6,
        "incremental debug build on 128 cores must cost <= 6 units, got {cost}"
    );
    assert_eq!(cost, 4);

    // Explicit smaller CGU count still lowers cost further.
    let small_inc = [
        "-C".into(),
        "incremental=/tmp/inc".into(),
        "-C".into(),
        "codegen-units=1".into(),
    ];
    assert_eq!(codegen_cost(&small_inc, 128), 2);
}

/// RED -> GREEN for soldr#5768 (T6-9): low writeback-induced `cgroup memory PSI`
/// (`full < 5%`) must not pin the daemon to its floor when `MemAvailable` is
/// abundant (>= 25% of effective limit) and no tight cgroup memory cap applies;
/// genuine severe PSI (`full >= 5%`) or tight cgroup caps still throttle.
#[test]
fn abundant_mem_available_prevents_false_writeback_psi_floor_pinning() {
    let workstation = Target::new(
        soldr_core::core::jobs::resolve_compile_jobs_from(None, None, None, 66),
        true,
        true,
        128,
        Some(512),
    );
    // Live workstation forensic snapshot: 251.5 GiB total, 168.8 GiB available
    // (67% free), memory.max = max (`available_is_cgroup = false`), writeback
    // page-cache reclaim PSI `some=3.62, full=3.60` (< 5%).
    let writeback_psi = Pressure {
        some: 3.62,
        full: 3.60,
    };
    let abundant = HostPressure {
        cpu_busy: 40.0,
        memory: Some(writeback_psi),
        cgroup_memory: Some(writeback_psi),
        available_bytes: Some(168 * GIB),
        effective_memory_limit_bytes: Some(251 * GIB),
        memory_boundary: MemoryBoundary::UnboundedHost,
        ..idle()
    };
    let grown = decide(workstation, Some(abundant), 66, 5);
    assert!(
        grown.limit.slots() > 66,
        "abundant MemAvailable with writeback PSI full=3.60% must grow above floor, got {} ({})",
        grown.limit.slots(),
        grown.reason
    );

    // Severe sustained stall (`full >= 5%`) STILL shrinks even with high free RAM.
    let severe_psi = Pressure {
        some: 8.0,
        full: 5.5,
    };
    let severe = HostPressure {
        memory: Some(severe_psi),
        cgroup_memory: Some(severe_psi),
        ..abundant
    };
    let shrunk = decide(workstation, Some(severe), 100, 5);
    assert!(shrunk.limit.slots() < 100, "severe PSI must still shrink");
    assert_eq!(shrunk.reason, "cgroup memory PSI");

    // Tight cgroup memory cap (`CgroupCapped`) STILL honors strict PSI.
    let cgroup_capped = HostPressure {
        memory_boundary: cgroup_cap(251 * GIB, Some(168 * GIB)),
        memory: Some(Pressure {
            some: 4.5,
            full: 1.5,
        }),
        cgroup_memory: Some(Pressure {
            some: 4.5,
            full: 1.5,
        }),
        ..abundant
    };
    let cgroup_shrunk = decide(workstation, Some(cgroup_capped), 100, 5);
    assert!(
        cgroup_shrunk.limit.slots() < 100,
        "binding cgroup memory limit must keep strict PSI thresholds"
    );
}

/// RED -> GREEN for soldr#5833 (Adv-6.10): when PSI is absent (`None` on all
/// PSI fields), adaptive admission still grows on abundant headroom and
/// throttles on low/critical memory headroom instead of pinning to the floor.
#[test]
fn missing_psi_preserves_adaptive_growth_and_memory_headroom_throttling() {
    let no_psi_roomy = HostPressure {
        cpu_busy: 20.0,
        cpu: None,
        memory: None,
        io: None,
        cgroup_memory: None,
        available_bytes: Some(64 * GIB),
        effective_memory_limit_bytes: Some(128 * GIB),
        memory_boundary: MemoryBoundary::UnboundedHost,
        cpu_throttled: None,
    };
    assert!(
        decide(target(), Some(no_psi_roomy), 10, 5).limit.slots() > 10,
        "absent PSI with ample headroom must still grow above floor"
    );

    let no_psi_tight = HostPressure {
        available_bytes: Some(14 * GIB),
        ..no_psi_roomy
    };
    assert_eq!(
        decide(target(), Some(no_psi_tight), 20, 0).limit.slots(),
        12,
        "absent PSI must still enforce memory headroom cap (14 GiB - 2 GiB reserve = 12 slots)"
    );
}

/// RED -> GREEN for soldr#5833 (Adv-6.9): admitting a heavy compile whose
/// unclamped memory demand exceeds `total - resident` must NOT push
/// `held_units > total` in `Capacity`.
#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn clamped_heavy_demand_never_exceeds_total_held_units() {
    use std::sync::Arc;
    let capacity = Arc::new(capacity::Capacity::new(Target {
        floor: 4,
        ceiling: 8,
        memory: Default::default(),
        logical_cpus: 16,
    }));
    // Limit = 4 slots = 8 units; resident takes 2 units -> 6 compile units left.
    let resident = capacity.acquire(2, true).await;
    // Heavy compile requests 100% of ceiling (16/16 -> 8 units at limit=4),
    // clamped to 6 units (total - resident).
    let heavy = capacity
        .acquire_for_session_with_priority(capacity::Demand::compile(2, 16), false, None, false)
        .await;
    let status = capacity.status().unwrap();
    let total_units = status.limit * status.units_per_slot;
    assert_eq!(heavy.units, 6);
    assert!(
        status.held_units <= total_units,
        "clamped heavy compile must keep held_units ({}) <= total ({total_units})",
        status.held_units
    );
    drop((heavy, resident));
    assert_eq!(capacity.status().unwrap().held_units, 0);
}

/// RED -> GREEN for soldr#5833 (Adv-6.9): `Permit::reserve_frontend` must not
/// steal optional extra frontend workers while a compile waiter is queued in
/// `state.compile_waiters` (e.g. a heavy compile reserving free units).
#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn reserve_frontend_does_not_steal_units_from_queued_heavy_waiter() {
    use std::sync::Arc;
    let capacity = Arc::new(capacity::Capacity::new(Target {
        floor: 4,
        ceiling: 8,
        memory: Default::default(),
        logical_cpus: 16,
    }));
    // 1 running compile holds 2 of 8 units (6 free).
    let mut running = capacity.acquire(2, false).await;
    // Queue a heavy waiter needing all 8 units (cannot fit while `running` holds 2).
    let queued_heavy = {
        let capacity = Arc::clone(&capacity);
        kernal_api::rt::tokio::spawn(async move {
            capacity
                .acquire_for_session_with_priority(
                    capacity::Demand::compile(2, 16),
                    false,
                    Some("heavy-sess"),
                    false,
                )
                .await
        })
    };
    kernal_api::rt::tokio::task::yield_now().await;
    kernal_api::rt::tokio::time::sleep(Duration::from_millis(10)).await;
    assert!(!queued_heavy.is_finished());

    // Even when caller passes `queued == 0`, `reserve_frontend` observes
    // `state.compile_waiters` is non-empty and refuses to steal extra workers.
    assert_eq!(
        running.reserve_frontend(8, 8, 0),
        1,
        "reserve_frontend must not steal units while a compile waiter is queued"
    );
    drop(running);
    let heavy_permit = kernal_api::rt::tokio::time::timeout(Duration::from_secs(2), queued_heavy)
        .await
        .expect("queued heavy waiter acquires promptly")
        .expect("task ok");
    drop(heavy_permit);
}

/// RED -> GREEN for soldr#5833 (Adv-6.9): `WaiterTicket` preserves original
/// `enqueued_at` age across retries so an ordinary waiter promoted past
/// `ORDINARY_PROMOTION_AGE` beats a newly-arriving lint waiter on re-queue.
#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn waiter_ticket_preserves_promotion_age_across_host_slot_retries() {
    use std::sync::Arc;
    let capacity = Arc::new(capacity::Capacity::new(Target {
        floor: 1,
        ceiling: 2,
        memory: Default::default(),
        logical_cpus: 4,
    }));
    // Saturate the 1-slot (2-unit) budget.
    let holder = capacity.acquire(2, false).await;

    // An aged ordinary waiter (re-entering after a host-slot retry with a
    // 20-second-old ticket) enqueues alongside a fresh lint waiter.
    let aged_ordinary = {
        let capacity = Arc::clone(&capacity);
        kernal_api::rt::tokio::spawn(async move {
            let mut ticket = capacity::WaiterTicket::with_age(Duration::from_secs(20), 0);
            let permit = capacity
                .acquire_compile_with_ticket(2, Some("ordinary"), false, &mut ticket)
                .await;
            (permit, ticket)
        })
    };
    kernal_api::rt::tokio::time::sleep(Duration::from_millis(10)).await;
    let fresh_lint = {
        let capacity = Arc::clone(&capacity);
        kernal_api::rt::tokio::spawn(async move {
            let mut ticket = capacity::WaiterTicket::new();
            capacity
                .acquire_compile_with_ticket(2, Some("lint"), true, &mut ticket)
                .await
        })
    };
    kernal_api::rt::tokio::time::sleep(Duration::from_millis(10)).await;

    // Release 1 slot: the aged ordinary waiter (promoted via preserved ticket
    // age >= 15s and enqueued earlier) MUST win ahead of the fresh lint waiter.
    drop(holder);
    let (ordinary_permit, _ticket) =
        kernal_api::rt::tokio::time::timeout(Duration::from_secs(1), aged_ordinary)
            .await
            .expect("aged ordinary waiter must win via preserved WaiterTicket age")
            .expect("task ok");
    assert!(
        !fresh_lint.is_finished(),
        "fresh lint waiter must wait while aged ordinary waiter holds the slot"
    );
    drop(ordinary_permit);
    let lint_permit = kernal_api::rt::tokio::time::timeout(Duration::from_secs(1), fresh_lint)
        .await
        .expect("lint waiter acquires next")
        .expect("task ok");
    drop(lint_permit);
}

/// Dependencies built with `-C codegen-units=256` and no incremental directory
/// were charged for every core: 18 units on 128 cores, so the 66-slot floor
/// held seven of them while dozens of requests waited and cores sat idle.
#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn many_codegen_units_do_not_charge_a_compile_for_every_core() {
    let args: [String; 4] = [
        "--crate-name".into(),
        "serde_derive".into(),
        "-C".into(),
        "codegen-units=256".into(),
    ];
    let cost = codegen_cost(&args, 128);
    assert_eq!(
        cost,
        codegen_cost(&[], 128),
        "256 units cost like the default"
    );

    let capacity = std::sync::Arc::new(capacity::Capacity::new(Target {
        floor: 66,
        ceiling: 512,
        memory: Default::default(),
        logical_cpus: 128,
    }));
    let mut running = Vec::new();
    for started in 0..30 {
        running.push(
            kernal_api::rt::tokio::time::timeout(
                std::time::Duration::from_secs(1),
                capacity.acquire(cost, false),
            )
            .await
            .unwrap_or_else(|_| panic!("compile {started} queued behind {cost} units each")),
        );
    }
}
