use super::*;

#[test]
fn non_strict_always_allows() {
    // Reached only via the explicit hatch since soldr#2739, but the hatch
    // exists, so the permissive path still needs coverage.
    assert_eq!(
        decide(false, Some("123"), 456, false, false, &[], None),
        GuardDecision::Allow
    );
}

#[test]
fn a_relocated_self_is_a_sanctioned_edge() {
    // soldr#2739: the relocated child runs from ~/.soldr/runtime/ with a
    // fresh pid and no other edge variable. Before this it was rejected as
    // an ordinary front-door re-entry, which broke every fixture that
    // exercises relocation the moment enforcement became the default.
    assert_eq!(
        decide(
            true,
            Some("123"),
            456,
            false,
            false,
            &[soldr_core::self_relocate::SELF_SPAWN_EDGE_ENV_VAR],
            Some(Role::FrontDoor),
        ),
        GuardDecision::Allow
    );
}

#[test]
fn a_broker_may_still_relocate_itself() {
    // Only the global-version probe is role-restricted; relocation is a
    // first-party hand-off any role may perform.
    assert_eq!(
        decide(
            true,
            Some("123"),
            456,
            false,
            false,
            &[soldr_core::self_relocate::SELF_SPAWN_EDGE_ENV_VAR],
            Some(Role::Broker),
        ),
        GuardDecision::Allow
    );
}

/// soldr#2739: every first-party `Command::new(current_exe())` site must
/// carry the edge marker, or default-on enforcement rejects it.
///
/// Found the hard way. The flip broke 25 tests; relocation was the
/// obvious culprit and fixing it left four still failing, all retries.
/// The list exists so the next self-spawn site is added deliberately
/// rather than discovered by a red suite.
#[test]
fn every_first_party_self_spawn_site_is_covered() {
    // Sites, and the sentinel that already bounds each against recursion:
    //   self_relocate::maybe_reexec_from_runtime   SOLDR_RELOCATED_EXE
    //   output_capture::retry_zthreads_without_flag
    //                        SOLDR_INTERNAL_ZTHREADS_FALLBACK_ATTEMPTED
    //   history_and_timeout::retry_timed_out_cargo_without_cache
    //                        CARGO_TIMEOUT_RETRY_DISABLE_ENV_VAR
    // All three pass the same one-hop edge marker, so one entry covers
    // them; the sentinels stay distinct because they mean different things.
    assert!(
        SANCTIONED_EDGE_ENV_VARS
            .iter()
            .any(|key| key.name() == soldr_core::self_relocate::SELF_SPAWN_EDGE_ENV_VAR),
        "the self-spawn edge must stay sanctioned or every internal retry \
         and relocation is rejected under default-on enforcement"
    );
}

#[test]
fn the_persistent_relocation_marker_is_not_an_edge() {
    // Regression guard for a bug introduced and caught while writing
    // soldr#2739. `SOLDR_RELOCATED_EXE` is deliberately persistent so
    // `relocation_guard_active` will not relocate twice, which means every
    // descendant inherits it. Sanctioning on it exempted the entire
    // subtree beneath a relocated soldr, and the canary caught it by
    // exiting 0 where it must exit 1.
    assert!(
        !SANCTIONED_EDGE_ENV_VARS
            .iter()
            .any(|key| key.name() == "SOLDR_RELOCATED_EXE"),
        "the persistent relocation marker must never sanction an edge; \
         use the one-hop SELF_SPAWN_EDGE_ENV_VAR, which is consumed after \
         judgment"
    );
    // `decide` trusts its caller to have filtered the environment against
    // SANCTIONED_EDGE_ENV_VARS, so the membership check above is the real
    // guarantee. What it buys is this: a process carrying only the
    // persistent marker presents `decide` with an *empty* edge list, and
    // an empty list rejects.
    assert_eq!(
        decide(
            true,
            Some("123"),
            456,
            false,
            false,
            &[],
            Some(Role::FrontDoor)
        ),
        GuardDecision::Reject {
            inherited_pid: 123,
            reason: RejectReason::UnsanctionedEntry,
        }
    );
}

#[test]
fn strict_without_marker_allows() {
    assert_eq!(
        decide(true, None, 456, false, false, &[], None),
        GuardDecision::Allow
    );
}

#[test]
fn strict_with_unparseable_marker_allows() {
    assert_eq!(
        decide(true, Some("not-a-pid"), 456, false, false, &[], None),
        GuardDecision::Allow
    );
}

#[test]
fn same_pid_exec_is_not_reentry() {
    assert_eq!(
        decide(true, Some("456"), 456, false, false, &[], None),
        GuardDecision::Allow
    );
}

#[test]
fn foreign_marker_on_plain_cli_entry_is_rejected() {
    assert_eq!(
        decide(true, Some("123"), 456, false, false, &[], None),
        GuardDecision::Reject {
            inherited_pid: 123,
            reason: RejectReason::UnsanctionedEntry
        }
    );
}

fn sample_record(raw_args: &[String], routing: &[(String, String)]) -> serde_json::Value {
    let rendered = render_rejection_record(&RejectionRecord {
        inherited_pid: 123,
        current_pid: 456,
        raw_args,
        unix_ms: 1_700_000_000_000,
        exe: Some("/opt/soldr".to_string()),
        cwd: Some("/work".to_string()),
        routing_env: routing,
        reason: RejectReason::UnsanctionedEntry,
        parent_role: Some(Role::FrontDoor),
    });
    serde_json::from_str(&rendered).expect("record must be valid JSON")
}

/// soldr#2547 item 4's regression test: the shape that motivated the
/// whole guard.
///
/// `issue_2481_...` staged an incumbent image and launched it as `soldr
/// broker serve`. Before binding its endpoint that broker entered the
/// user-facing `prefer_newer_global` policy and spawned `<global soldr>
/// --version`, which burned a core for 17 s and pushed readiness past the
/// deadline. `probe_version` sets `SOLDR_GLOBAL_DELEGATING` on that
/// child, so the flat allowlist called it sanctioned.
#[test]
fn a_broker_may_not_authorize_a_global_version_probe() {
    assert_eq!(
        decide(
            true,
            Some("123"),
            456,
            false,
            false,
            &[GLOBAL_DELEGATION_EDGE],
            Some(Role::Broker),
        ),
        GuardDecision::Reject {
            inherited_pid: 123,
            reason: RejectReason::ForbiddenRoleTransition,
        }
    );
}

#[test]
fn a_front_door_may_still_probe_the_global_version() {
    // The legitimate counterpart, and the reason the rule keys on the
    // parent's role instead of banning the edge outright.
    for parent in [Some(Role::FrontDoor), Some(Role::Wrapper), None] {
        assert_eq!(
            decide(
                true,
                Some("123"),
                456,
                false,
                false,
                &[GLOBAL_DELEGATION_EDGE],
                parent,
            ),
            GuardDecision::Allow,
            "{parent:?} must keep its probe"
        );
    }
}

#[test]
fn a_broker_may_still_launch_its_daemon() {
    // The matrix must not break what the broker legitimately does: item 4
    // says it "may launch/adopt its daemon roles".
    for edge in [
        "SOLDR_INTERNAL_DAEMON_EXE",
        "SOLDR_INTERNAL_DAEMON_REEXECED",
        "SOLDR_INTERNAL_BROKER_INSTANCE_ID",
        "SOLDR_INTERNAL_INHERIT_PROCESS_GROUP",
        "SOLDR_TRAMPOLINING",
    ] {
        assert_eq!(
            decide(
                true,
                Some("123"),
                456,
                false,
                false,
                &[edge],
                Some(Role::Broker)
            ),
            GuardDecision::Allow,
            "a broker must keep authorizing {edge}"
        );
    }
}

#[test]
fn a_permitted_edge_alongside_a_forbidden_one_still_authorizes() {
    // Matches the flat allowlist it replaced: any one sanctioned edge is
    // enough. A daemon launch that also happens to carry the delegation
    // marker is a daemon launch.
    assert_eq!(
        decide(
            true,
            Some("123"),
            456,
            false,
            false,
            &[GLOBAL_DELEGATION_EDGE, "SOLDR_INTERNAL_DAEMON_EXE"],
            Some(Role::Broker),
        ),
        GuardDecision::Allow
    );
}

#[test]
fn own_role_reads_the_invocation_shape() {
    let argv =
        |args: &[&str]| -> Vec<String> { args.iter().map(|value| (*value).to_string()).collect() };
    assert_eq!(
        own_role(&argv(&["soldr", "broker", "serve"]), false),
        Role::Broker
    );
    assert_eq!(
        own_role(&argv(&["soldr", "status"]), false),
        Role::FrontDoor
    );
    assert_eq!(
        own_role(&argv(&["soldr", "/path/rustc"]), true),
        Role::Wrapper
    );
    // A wrapper re-entry wins over the positional check, because the
    // compiler path can be anything at all.
    assert_eq!(own_role(&argv(&["soldr", "broker"]), true), Role::Wrapper);
}

#[test]
fn roles_round_trip_through_the_environment_value() {
    for role in [Role::FrontDoor, Role::Wrapper, Role::Broker] {
        assert_eq!(Role::parse(role.as_str()), Some(role));
    }
    assert_eq!(Role::parse("nonsense"), None);
    // An unknown role is `None`, i.e. unconstrained — a newer soldr
    // stamping a role this build has never heard of must not have its
    // children rejected.
    assert_eq!(
        decide(
            true,
            Some("123"),
            456,
            false,
            false,
            &[GLOBAL_DELEGATION_EDGE],
            None
        ),
        GuardDecision::Allow
    );
}

#[test]
fn the_record_names_the_reason_and_the_spawning_role() {
    let rendered = render_rejection_record(&RejectionRecord {
        inherited_pid: 123,
        current_pid: 456,
        raw_args: &[],
        unix_ms: 0,
        exe: None,
        cwd: None,
        routing_env: &[],
        reason: RejectReason::ForbiddenRoleTransition,
        parent_role: Some(Role::Broker),
    });
    let record: serde_json::Value = serde_json::from_str(&rendered).expect("valid JSON");
    assert_eq!(record["reason"], "forbidden-role-transition");
    assert_eq!(record["inherited_role"], "broker");
}

#[test]
fn record_carries_both_processes_and_the_invocation() {
    let argv = vec!["soldr".to_string(), "--version".to_string()];
    let record = sample_record(&argv, &[]);
    assert_eq!(record["schema_version"], 1);
    assert_eq!(record["event"], "reentrancy_rejected");
    assert_eq!(record["inherited_in_soldr_pid"], 123);
    assert_eq!(record["pid"], 456);
    assert_eq!(record["unix_ms"], 1_700_000_000_000u64);
    assert_eq!(record["exe"], "/opt/soldr");
    assert_eq!(record["cwd"], "/work");
    assert_eq!(record["argv"][1], "--version");
    assert_eq!(record["argv_truncated"], false);
}

#[test]
fn record_discloses_only_routing_variables() {
    // The whole point of the allowlist: this guard fires on process
    // graphs that may carry tokens elsewhere in the environment, and the
    // record is written to disk where it outlives the process.
    let routing = vec![
        ("RUSTC_WRAPPER".to_string(), "/opt/soldr".to_string()),
        ("SOLDR_TRAMPOLINING".to_string(), "1".to_string()),
    ];
    let record = sample_record(&[], &routing);
    assert_eq!(record["routing_env"]["RUSTC_WRAPPER"], "/opt/soldr");
    assert_eq!(record["routing_env"]["SOLDR_TRAMPOLINING"], "1");
    assert_eq!(
        record["routing_env"].as_object().expect("object").len(),
        2,
        "only the variables handed in may appear"
    );
    assert!(
        DISCLOSED_ROUTING_ENV_VARS.len() == 4
            && !DISCLOSED_ROUTING_ENV_VARS
                .iter()
                .any(|key| key.name() == "PATH")
            && !DISCLOSED_ROUTING_ENV_VARS
                .iter()
                .any(|key| key.name() == "HOME"),
        "the disclosure allowlist must stay narrow: {DISCLOSED_ROUTING_ENV_VARS:?}"
    );
}

#[test]
fn long_argv_is_bounded_and_says_so() {
    let argv: Vec<String> = (0..40).map(|index| format!("--arg{index}")).collect();
    let record = sample_record(&argv, &[]);
    assert_eq!(
        record["argv"].as_array().expect("array").len(),
        RECORDED_ARGV_LIMIT
    );
    assert_eq!(record["argv_truncated"], true);
}

#[test]
fn a_missing_exe_or_cwd_records_null_rather_than_failing() {
    let rendered = render_rejection_record(&RejectionRecord {
        inherited_pid: 1,
        current_pid: 2,
        raw_args: &[],
        unix_ms: 0,
        exe: None,
        cwd: None,
        routing_env: &[],
        reason: RejectReason::UnsanctionedEntry,
        parent_role: None,
    });
    let record: serde_json::Value = serde_json::from_str(&rendered).expect("valid JSON");
    assert!(record["exe"].is_null());
    assert!(record["cwd"].is_null());
}

#[test]
fn each_sanctioned_edge_passes() {
    for (shim, wrapper, env) in [
        (true, false, false),
        (false, true, false),
        (false, false, true),
    ] {
        assert_eq!(
            decide(
                true,
                Some("123"),
                456,
                shim,
                wrapper,
                if env { &["SOLDR_TRAMPOLINING"] } else { &[] },
                None
            ),
            GuardDecision::Allow,
            "edge (shim={shim}, wrapper={wrapper}, env={env}) must be sanctioned"
        );
    }
}

// soldr#2785: the test harness needs the global-delegation *probe* off,
// and the obvious lever -- setting `SOLDR_GLOBAL_DELEGATING` -- also
// appears in SANCTIONED_EDGE_ENV_VARS above. Setting it suite-wide
// exempted every fixture from re-entrancy enforcement, which is the whole
// point of soldr#2566. Two guard tests caught it.
//
// The opt-out therefore has its own variable, and this pins the
// separation: sanctioning must never be a side effect of asking soldr not
// to probe.
#[test]
fn the_delegation_opt_out_is_not_a_sanctioned_edge() {
    assert!(
        !SANCTIONED_EDGE_ENV_VARS
            .iter()
            .any(|key| key.name() == crate::global_upgrade::GLOBAL_DELEGATION_DISABLE_ENV_VAR),
        "opting out of the delegation probe must not sanction re-entrancy"
    );
    assert_ne!(
        crate::global_upgrade::GLOBAL_DELEGATION_DISABLE_ENV_VAR,
        GLOBAL_DELEGATION_EDGE,
        "the opt-out and the edge marker must stay distinct variables"
    );
}

#[test]
fn ui_children_have_a_scoped_consumed_edge() {
    assert!(SANCTIONED_EDGE_ENV_VARS
        .iter()
        .any(|key| key.name() == UI_COMMAND_EDGE));
    assert!(edge_permitted(Some(Role::FrontDoor), UI_COMMAND_EDGE));
    assert!(!edge_permitted(Some(Role::Broker), UI_COMMAND_EDGE));
    assert!(!edge_permitted(Some(Role::Wrapper), UI_COMMAND_EDGE));
    assert!(!edge_permitted(None, UI_COMMAND_EDGE));
    #[cfg(feature = "ui")]
    assert_eq!(UI_COMMAND_EDGE, soldr_ui::COMMAND_EDGE_ENV);
}
