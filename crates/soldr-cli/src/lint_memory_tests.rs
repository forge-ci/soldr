use super::*;
use crate::ci_test::test_admission::tightest_available_with_ancestor;
use crate::platform::host::resources::HostResourceSnapshot;

const SETTING: &str = "SOLDR_LINT_MEMORY_BUDGET_MIB";

/// The plan for 12 checks on 64 CPUs: lanes, Dylint checks, and the log line.
fn planned(
    setting: Option<&str>,
    host_free: u64,
    cgroup_free: Option<u64>,
    files_in_memory: bool,
) -> LintPlan {
    let snapshot = HostResourceSnapshot {
        system_available_bytes: Some(host_free),
        ..Default::default()
    };
    let (available, source) = tightest_available_with_ancestor(&snapshot, cgroup_free, None);
    let configured = parse_budget(setting).expect("valid setting");
    let budget = lint_budget(configured, available, source, cgroup_free.is_some());
    plan(12, 64, budget, files_in_memory)
}

fn assert_plan(plan: &LintPlan, lanes: usize, dylint: usize, parts: &[&str]) {
    assert_eq!((plan.lanes, plan.dylint), (lanes, dylint), "{}", plan.note);
    for part in parts {
        assert!(plan.note.contains(part), "`{part}` not in: {}", plan.note);
    }
}

#[test]
fn unset_plans_sixteen_gib_floor_without_a_visible_limit() {
    // On moderate hosts (<= 32 GiB free), the 16 GiB floor applies.
    let disk = planned(None, 24 * GIB, None, false);
    assert_plan(
        &disk,
        4,
        2,
        &["16384 MiB", "default", "4 of 12", "2 Dylint"],
    );
    let memory = planned(None, 24 * GIB, None, true);
    assert_plan(&memory, 2, 1, &["16384 MiB", "may be in memory"]);
    // Less free memory than the default still wins.
    let low = planned(None, 8 * GIB, None, false);
    assert_plan(&low, 2, 1, &["8192 MiB", "MemAvailable"]);
}

/// forge-ci/soldr#5558 + LINT-02 (#5767): high-RAM uncapped hosts scale their
/// default lint memory budget above the 16 GiB floor while capping at a
/// multi-worktree-safe 32 GiB ceiling unless `SOLDR_LINT_MEMORY_BUDGET_MIB` or
/// a finite cgroup limit is explicit.
#[test]
fn issue_5558_high_ram_unbounded_host_scales_budget_safely_with_mem_available() {
    let host_64g_disk = planned(None, 64 * GIB, None, false);
    assert_plan(
        &host_64g_disk,
        8,
        5,
        &["32768 MiB", "scaled default", "8 of 12", "5 Dylint"],
    );
    let host_64g_mem = planned(None, 64 * GIB, None, true);
    assert_plan(
        &host_64g_mem,
        4,
        3,
        &["32768 MiB", "may be in memory", "4 of 12", "3 Dylint"],
    );
    let host_128g_disk = planned(None, 128 * GIB, None, false);
    assert_plan(
        &host_128g_disk,
        8,
        5,
        &["32768 MiB", "scaled default", "8 of 12", "5 Dylint"],
    );
    let host_128g_mem = planned(None, 128 * GIB, None, true);
    assert_plan(
        &host_128g_mem,
        4,
        3,
        &["32768 MiB", "may be in memory", "4 of 12", "3 Dylint"],
    );
}

#[test]
fn unset_uses_what_a_visible_limit_leaves() {
    let plan = planned(None, 128 * GIB, Some(64 * GIB), true);
    assert_plan(&plan, 9, 7, &["65536 MiB", "cgroup headroom"]);
}

#[test]
fn forty_eight_gib_applies_on_a_host_with_plenty_free() {
    let disk = planned(Some("49152"), 200 * GIB, None, false);
    assert_plan(&disk, 12, 8, &["49152 MiB", SETTING]);
    let memory = planned(Some("49152"), 200 * GIB, None, true);
    assert_plan(&memory, 6, 5, &["49152 MiB", SETTING]);
    // The setting can also lower the plan below a wide limit.
    let lowered = planned(Some("8192"), 200 * GIB, Some(100 * GIB), false);
    assert_plan(&lowered, 2, 1, &["8192 MiB", SETTING]);
}

#[test]
fn forty_eight_gib_never_exceeds_a_twenty_gib_cgroup() {
    let plan = planned(Some("49152"), 200 * GIB, Some(20 * GIB), false);
    assert_plan(&plan, 5, 2, &["20480 MiB", "cgroup headroom"]);
}

#[test]
fn forty_eight_gib_never_exceeds_ten_gib_free() {
    let plan = planned(Some("49152"), 10 * GIB, None, false);
    assert_plan(&plan, 2, 1, &["10240 MiB", "MemAvailable"]);
}

#[test]
fn an_invalid_setting_is_an_error_that_names_it() {
    for raw in ["48G", "0", "-1", "1.5", "18446744073709551615"] {
        let error = parse_budget(Some(raw)).expect_err(raw).to_string();
        assert!(error.contains(SETTING) && error.contains(raw), "{error}");
    }
    assert_eq!(parse_budget(None).unwrap(), None);
    assert_eq!(parse_budget(Some(" ")).unwrap(), None);
}

#[test]
fn unknown_memory_stays_near_serial_unless_a_budget_is_set() {
    let unknown = lint_budget(None, None, MemorySource::Unavailable, false);
    assert_plan(
        &plan(12, 64, unknown, false),
        2,
        1,
        &["unknown", "unavailable"],
    );
    let set = lint_budget(Some(48 * GIB), None, MemorySource::Unavailable, false);
    assert_plan(&plan(12, 64, set, false), 12, 8, &["49152 MiB", SETTING]);
}

#[test]
fn lanes_stay_serial_on_small_or_low_memory_hosts_and_scale_past_six() {
    assert_eq!(compute_lanes(1, 64, Some(64 * GIB), false), 1);
    assert_eq!(compute_lanes(6, 2, Some(64 * GIB), false), 1);
    assert_eq!(compute_lanes(6, 8, Some(7 * GIB), false), 1);
    assert_eq!(compute_lanes(6, 4, Some(16 * GIB), false), 4);
    // soldr#4778: no static cap at 6 checks; memory-bounded up to the wave.
    assert_eq!(compute_lanes(10, 64, Some(128 * GIB), false), 10);
    assert_eq!(compute_lanes(3, 64, Some(128 * GIB), false), 3);
}

/// LINT-02 (soldr#5767): an unbounded 256 GiB workstation must not let a
/// single worktree claim 50% (128 GiB / 12 lanes / 11 Dylint) by default;
/// default unbounded budgets cap at a multi-worktree-safe ceiling unless
/// `SOLDR_LINT_MEMORY_BUDGET_MIB` or a finite cgroup limit is explicit.
#[test]
fn lint_02_unbounded_high_ram_workstation_caps_single_worktree_default_budget() {
    let host_256g_disk = planned(None, 256 * GIB, None, false);
    assert!(
        host_256g_disk.lanes <= 8 && host_256g_disk.dylint <= 5,
        "256 GiB unbounded default must cap single-worktree fan-out: {}",
        host_256g_disk.note
    );
    // Explicit SOLDR_LINT_MEMORY_BUDGET_MIB still overrides upward.
    let explicit = planned(Some("49152"), 256 * GIB, None, false);
    assert_plan(&explicit, 12, 8, &["49152 MiB", SETTING]);
}

/// ADV5-09 RED -> GREEN: `wave_len == 0` must yield `lanes == 0` AND
/// `dylint == 0` (never `dylint > lanes`), `LintPlan::new` enforces
/// `dylint <= lanes`, `UnboundedMemoryPolicy::new` rejects inverted bounds,
/// and 8 concurrent worktrees divide the unbounded ceiling cleanly.
#[test]
fn adv5_09_wave_len_zero_invariants_and_eight_worktree_memory_ceiling() {
    assert_eq!(compute_lanes(0, 64, Some(32 * GIB), false), 0);
    assert_eq!(compute_dylint(0, Some(32 * GIB), false), 0);
    assert_eq!(compute_dylint(0, None, false), 0);

    let empty = plan(
        0,
        64,
        lint_budget(None, Some(64 * GIB), MemorySource::MemAvailable, false),
        false,
    );
    assert_eq!((empty.lanes, empty.dylint), (0, 0));

    let clamped = LintPlan::new(0, 5, "clamped".into());
    assert_eq!((clamped.lanes, clamped.dylint), (0, 0));

    assert!(
        UnboundedMemoryPolicy::new(32 * GIB, 16 * GIB, 1, std::num::NonZeroU64::new(2).unwrap(),)
            .is_none(),
        "floor > ceiling must be rejected"
    );

    assert_eq!(
        DEFAULT_UNBOUNDED_MEMORY_POLICY
            .default_budget_for_free(64 * GIB)
            .0,
        32 * GIB
    );
    // 8 concurrent worktrees on an uncapped 256 GiB workstation must divide
    // the unbounded 32 GiB ceiling so total planned RAM stays bounded (<= 32 GiB
    // instead of 8 * 32 = 256 GiB).
    let per_peer =
        lint_budget_for_peers(None, Some(256 * GIB), MemorySource::MemAvailable, false, 8);
    let bytes = per_peer.bytes.unwrap();
    assert!(
        bytes * 8 <= 32 * GIB,
        "8 concurrent worktrees must stay within 32 GiB total ceiling, got {} GiB each",
        bytes / GIB
    );
    let peer_plan = plan(12, 64, per_peer, false);
    assert!(peer_plan.dylint <= peer_plan.lanes);
    assert!(peer_plan.lanes <= 2);
}
