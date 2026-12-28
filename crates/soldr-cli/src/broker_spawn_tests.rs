//! Unit coverage for broker spawning and retirement helpers.

use super::*;

// soldr#2024-adjacent hazard: env::set_var/remove_var races across
// threads within one test binary. Share the crate-wide process-env lock
// so these tests never interleave with sibling env-mutating modules.
use crate::TEST_PROCESS_ENV_LOCK as ENV_LOCK;

#[test]
fn replacement_ready_marker_is_emitted_only_after_wait_success() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let marker = root.path().join("replacement-ready");
    let _marker_env =
        crate::EnvVarGuard::remove(crate::core::EnvKey::SoldrTestKnownBadReplacementReadyFile);

    test_mark_replacement_ready_after_wait(Ok(())).expect("unconfigured marker is a no-op");
    assert!(
        !marker.exists(),
        "a successful replacement must not create a marker without its test-only env"
    );

    let _marker_env = crate::EnvVarGuard::set(
        crate::core::EnvKey::SoldrTestKnownBadReplacementReadyFile,
        &marker,
    );
    let error = test_mark_replacement_ready_after_wait(Err(
        "stable broker did not answer readiness".to_string(),
    ))
    .expect_err("failed wait must not mark replacement readiness");
    assert!(error.contains("did not answer readiness"), "{error}");
    assert!(
        !marker.exists(),
        "a lease/stage/spawn attempt must not masquerade as a ready replacement"
    );

    test_mark_replacement_ready_after_wait(Ok(()))
        .expect("successful readiness may publish marker");
    assert_eq!(
        std::fs::read_to_string(&marker).expect("read replacement marker"),
        "ready\n"
    );
}

#[test]
fn broker_spawn_env_preserves_soldr_and_endpoint_resolver_inputs() {
    use std::ffi::OsString;

    let forwarded = filter_broker_spawn_env(vec![
        (
            OsString::from("SOLDR_CACHE_DIR"),
            OsString::from("/tmp/cache"),
        ),
        (OsString::from("HOME"), OsString::from("/mounted/home")),
        (
            OsString::from("XDG_CONFIG_HOME"),
            OsString::from("/mounted/config"),
        ),
        (
            OsString::from("XDG_RUNTIME_DIR"),
            OsString::from("/run/user/123"),
        ),
        (OsString::from("PATH"), OsString::from("/usr/bin")),
    ]);
    assert_eq!(
        forwarded,
        vec![
            (
                OsString::from("SOLDR_CACHE_DIR"),
                OsString::from("/tmp/cache")
            ),
            (OsString::from("HOME"), OsString::from("/mounted/home")),
            (
                OsString::from("XDG_CONFIG_HOME"),
                OsString::from("/mounted/config")
            ),
            (
                OsString::from("XDG_RUNTIME_DIR"),
                OsString::from("/run/user/123")
            ),
        ],
    );
}

/// soldr#3516: the broker overlays its own home identity onto every daemon
/// it launches, because `UserBaseline` would otherwise rebuild `HOME` from
/// the real account. `SOLDR_*` is deliberately left to the route's labels.
#[test]
fn daemon_home_identity_env_keeps_home_family_only() {
    use std::ffi::OsString;

    let forwarded = filter_daemon_home_identity_env(vec![
        (
            OsString::from("SOLDR_CACHE_DIR"),
            OsString::from("/broker/own/root"),
        ),
        (OsString::from("HOME"), OsString::from("/fixture/home")),
        (
            OsString::from("USERPROFILE"),
            OsString::from("/fixture/home"),
        ),
        (OsString::from("TMPDIR"), OsString::from("/fixture/tmp")),
        (OsString::from("XDG_CONFIG_HOME"), OsString::new()),
        (OsString::from("PATH"), OsString::from("/usr/bin")),
    ]);
    assert_eq!(
        forwarded,
        vec![
            (OsString::from("HOME"), OsString::from("/fixture/home")),
            (
                OsString::from("USERPROFILE"),
                OsString::from("/fixture/home")
            ),
            (OsString::from("TMPDIR"), OsString::from("/fixture/tmp")),
        ],
        "only non-empty home-identity variables cross; SOLDR_* comes from the route labels"
    );
}

#[test]
fn wrapper_invocation_is_never_eligible() {
    let _guard = ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let raw_args = vec!["soldr".to_string(), "/usr/bin/rustc".to_string()];
    assert!(crate::wrapper::is_wrapper_invocation(&raw_args[1]));
    assert!(!front_door_broker_spawn_eligible(&raw_args));
}

#[test]
fn bare_native_compiler_commands_are_broker_eligible() {
    let _guard = ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for tool in ["rustc", "clippy-driver"] {
        assert!(front_door_broker_spawn_eligible(&[
            "soldr".into(),
            tool.into()
        ]));
    }
}

#[test]
fn broker_subcommand_itself_does_not_recursively_spawn() {
    let _guard = ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let raw_args = vec![
        "soldr".to_string(),
        "broker".to_string(),
        "serve".to_string(),
    ];
    assert!(!front_door_broker_spawn_eligible(&raw_args));
}

#[test]
fn daemon_recovery_commands_skip_cold_spawn_and_recover_live_daemons() {
    let raw_args = vec![
        "soldr".to_string(),
        "cache".to_string(),
        "shutdown".to_string(),
        "--json".to_string(),
    ];
    assert_eq!(front_door_broker_need(&raw_args), BrokerFrontDoorNeed::Skip);
    assert!(is_live_daemon_recovery_command(&raw_args));

    let flags_first = vec![
        "soldr".to_string(),
        "cache".to_string(),
        "--json".to_string(),
        "shutdown".to_string(),
    ];
    assert_eq!(
        front_door_broker_need(&flags_first),
        BrokerFrontDoorNeed::Skip
    );
    assert!(is_live_daemon_recovery_command(&flags_first));

    for recovery in [
        &["soldr", "daemon", "stop"][..],
        &["soldr", "daemon", "status", "--json"][..],
        &["soldr", "cache", "flush", "--json"][..],
        &["soldr", "cache", "gc"][..],
        &["soldr", "zccache", "stop"][..],
        &["soldr", "--debug", "daemon", "stop"][..],
    ] {
        let args: Vec<String> = recovery.iter().map(|s| (*s).to_string()).collect();
        assert_eq!(
            front_door_broker_need(&args),
            BrokerFrontDoorNeed::Skip,
            "cold recovery command must skip eager spawn: {recovery:?}"
        );
        assert!(
            is_live_daemon_recovery_command(&args),
            "live-daemon recovery command must be recognized: {recovery:?}"
        );
    }

    for non_recovery in [
        &["soldr", "status"][..],
        &["soldr", "daemon", "start"][..],
        &["soldr", "daemon", "status", "--help"][..],
        &["soldr", "cache"][..],
        &["soldr", "cache", "stats"][..],
    ] {
        let args: Vec<String> = non_recovery.iter().map(|s| (*s).to_string()).collect();
        assert!(
            !is_live_daemon_recovery_command(&args),
            "command must not be classified as live-daemon recovery: {non_recovery:?}"
        );
    }
}

#[test]
fn front_door_allowlist_spawns_only_for_compiling_and_bringup_verbs() {
    let _guard = ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let spawn_cases: &[&[&str]] = &[
        &["soldr", "cargo", "build"],
        &["soldr", "cargo", "check"],
        &["soldr", "cargo", "test"],
        &["soldr", "cargo", "test", "--", "--help"],
        &["soldr", "cargo", "clippy"],
        &["soldr", "cargo", "bench"],
        &["soldr", "cargo", "doc"],
        &["soldr", "cargo", "run"],
        &["soldr", "cargo", "run", "--", "--version"],
        &["soldr", "cargo", "install", "ripgrep"],
        &["soldr", "cargo", "rustc", "--lib"],
        &["soldr", "cargo", "nextest", "run"],
        &["soldr", "cargo", "nextest", "archive"],
        &["soldr", "cargo", "dylint", "--all"],
        &["soldr", "cargo", "fix"],
        &["soldr", "cargo", "miri", "test"],
        &["soldr", "cargo", "package"],
        &["soldr", "cargo", "publish"],
        &["soldr", "cargo", "chef", "cook"],
        &["soldr", "cargo", "+nightly", "build"],
        &["soldr", "cargo", "--color", "never", "build"],
        &["soldr", "build"],
        &["soldr", "build", "--target", "linux-x64"],
        &["soldr", "build-from-source", "crgx"],
        &["soldr", "test"],
        &["soldr", "test", "-p", "soldr-cli"],
        &["soldr", "ci-test"],
        &["soldr", "ci-test", "--no-run"],
        &["soldr", "wheel"],
        &["soldr", "wheel", "--release"],
        &["soldr", "maturin", "build"],
        &["soldr", "maturin@1.8.0", "build"],
        &["soldr", "cook", "--release"],
        &["soldr", "dylint", "--all"],
        &["soldr", "dylint", "cook"],
        &["soldr", "cc", "main.c"],
        &["soldr", "c++", "main.cpp"],
        &["soldr", "clang", "main.c"],
        &["soldr", "clang++", "main.cpp"],
        &["soldr", "ld", "main.o"],
        &["soldr", "link", "main.obj"],
        &["soldr", "rustc", "src/main.rs"],
        &["soldr", "clippy-driver", "src/main.rs"],
        &["soldr", "rustdoc", "src/lib.rs"],
        &["soldr", "rustfmt", "src/lib.rs"],
        &["soldr", "rust-analyzer"],
        &["soldr", "exec", "cargo-dylint", "dylint", "--all"],
        &["soldr", "blaze", "build"],
        &["soldr", "install", "."],
        &["soldr", "daemon", "start"],
        &["soldr", "session-start"],
        &["soldr", "check"],
        &["soldr", "clippy"],
        &["soldr", "bench"],
        &["soldr", "doc"],
        &["soldr", "run"],
        &["soldr", "nextest", "run"],
    ];
    for case in spawn_cases {
        let raw_args: Vec<String> = case.iter().map(|arg| (*arg).to_string()).collect();
        assert_eq!(
            front_door_broker_need(&raw_args),
            BrokerFrontDoorNeed::Spawn,
            "expected Spawn for {case:?}"
        );
        assert!(
            front_door_command_shape(&raw_args),
            "expected front_door_command_shape == true for {case:?}"
        );
    }
}

fn assert_all_skip(cases: &[&[&str]]) {
    for case in cases {
        let raw_args: Vec<String> = case.iter().map(|arg| (*arg).to_string()).collect();
        assert_eq!(
            front_door_broker_need(&raw_args),
            BrokerFrontDoorNeed::Skip,
            "expected Skip for {case:?}"
        );
        assert!(
            !front_door_command_shape(&raw_args),
            "expected front_door_command_shape == false for {case:?}"
        );
    }
}

#[test]
fn front_door_allowlist_skips_read_only_and_admin_verbs() {
    let _guard = ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    assert_all_skip(&[
        &["soldr", "version"],
        &["soldr", "version", "--json"],
        &["soldr", "--version"],
        &["soldr", "-V"],
        &["soldr", "help"],
        &["soldr", "--help"],
        &["soldr", "-h"],
        &["soldr", "doctor"],
        &["soldr", "doctor", "--json"],
        &["soldr", "config"],
        &["soldr", "config", "list"],
        &["soldr", "gc"],
        &["soldr", "gc", "list", "--json"],
        &["soldr", "purge-targets"],
        &["soldr", "toolchain", "doctor"],
        &["soldr", "toolchain", "homes"],
        &["soldr", "bootstrap", "--json"],
        &["soldr", "status"],
        &["soldr", "status", "--json"],
        &["soldr", "clean"],
        &["soldr", "purge"],
        &["soldr", "optimize"],
        &["soldr", "defender-exclusions", "check"],
        &["soldr", "cache"],
        &["soldr", "cache", "stats"],
        &["soldr", "cache", "shutdown"],
        &["soldr", "logs", "paths"],
        &["soldr", "dumps", "list"],
        &["soldr", "verdict", "ls"],
        &["soldr", "save", "--output", "a.tar.zst"],
        &["soldr", "load", "--input", "a.tar.zst"],
        &["soldr", "hydrate", "--input", "a.tar.zst"],
        &["soldr", "archive", "--input", "a.tar.zst"],
        &["soldr", "prepare", "--target", "linux-x64"],
        &["soldr", "env", "--target", "linux-x64", "--json"],
        &["soldr", "shims", "--json"],
        &["soldr", "rustup", "show"],
        &["soldr", "rust-gdb"],
        &["soldr", "rust-lldb"],
        &["soldr", "rust-analyzer", "--version"],
        &["soldr", "build-from-source", "--help"],
        &["soldr", "daemon", "stop"],
        &["soldr", "daemon", "status"],
        &["soldr", "daemon", "status", "--json"],
        &["soldr", "daemon", "builds", "list"],
        &["soldr", "daemon", "install-servicedef"],
        &["soldr", "session-end"],
        &["soldr", "zccache", "cache-root"],
        &["soldr", "broker", "status"],
        &["soldr", "replay-nextest", "--runner", "/r", "--", "list"],
        &["soldr", "lint"],
        &["soldr", "attestation", "serve"],
        &["soldr", "proxy", "status"],
        &["soldr", "tailnet", "status"],
        &["soldr", "remote", "status"],
        &["soldr", "sign", "status"],
        &["soldr", "pair"],
        &["soldr", "ui"],
        &["soldr", "agent", "capabilities", "--json"],
        &["soldr", "host-contract"],
    ]);
}

#[test]
fn front_door_allowlist_skips_non_compiling_cargo_and_flag_verbs() {
    let _guard = ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    assert_all_skip(&[
        &["soldr", "ci-test", "--explain-plan"],
        &["soldr", "ci-test", "--explain-plan", "--format", "json"],
        &["soldr", "test", "--explain-plan"],
        &["soldr", "ci-test", "--help"],
        &["soldr", "ci-test", "-h"],
        &["soldr", "test", "--version"],
        &["soldr", "build", "--help"],
        &["soldr", "wheel", "--help"],
        &["soldr", "cook", "--prepare-only"],
        &["soldr", "dylint", "store", "gc"],
        &["soldr", "dylint", "prepare"],
        &["soldr", "cc", "--print-cc"],
        &["soldr", "exec"],
        &["soldr", "exec", "--help"],
        &["soldr", "install", ".", "--dry-run"],
        &[
            "soldr",
            "install",
            "https://example.invalid/repo",
            "--prebuilt",
        ],
        &["soldr", "maturin", "--version"],
        &["soldr", "cargo"],
        &["soldr", "cargo", "--version"],
        &["soldr", "cargo", "-V"],
        &["soldr", "cargo", "--help"],
        &["soldr", "cargo", "-h"],
        &["soldr", "cargo", "build", "--help"],
        &["soldr", "cargo", "nextest", "--version"],
        &["soldr", "cargo", "nextest", "show-config"],
        &["soldr", "cargo", "fmt", "--", "--check"],
        &["soldr", "cargo", "metadata"],
        &["soldr", "cargo", "locate-project"],
        &["soldr", "cargo", "pkgid"],
        &["soldr", "cargo", "verify-project"],
        &["soldr", "cargo", "tree"],
        &["soldr", "cargo", "deny", "check"],
        &["soldr", "cargo", "audit"],
        &["soldr", "cargo", "machete"],
        &["soldr", "cargo", "update"],
        &["soldr", "cargo", "fetch"],
        &["soldr", "cargo", "generate-lockfile"],
        &["soldr", "cargo", "vendor"],
        &["soldr", "cargo", "login"],
        &["soldr", "cargo", "logout"],
        &["soldr", "cargo", "owner"],
        &["soldr", "cargo", "search", "serde"],
        &["soldr", "cargo", "yank"],
        &["soldr", "cargo", "new", "demo"],
        &["soldr", "cargo", "init"],
        &["soldr", "cargo", "chef", "prepare"],
        &["soldr", "fmt", "--", "--check"],
        &["soldr", "metadata"],
        &["soldr", "tree"],
        &["soldr", "deny", "check"],
        &["soldr", "audit"],
        &["soldr", "machete"],
        &["soldr", "--no-cache", "version"],
        &["soldr", "--allow-unpinned", "status"],
        &["soldr", "--color", "never", "ci-test", "--explain-plan"],
        &["soldr", "--no-cache", "ci-test", "--explain-plan"],
        &["soldr", "--debug", "cargo", "--version"],
        &["soldr", "--debug", "cargo", "fmt", "--", "--check"],
        &["soldr", "--jobs", "4", "doctor"],
    ]);
}

#[test]
fn toast_shape_allows_interactive_doctor_and_skips_broker_remedy_surface() {
    assert!(front_door_toast_eligible(&[
        "soldr".into(),
        "doctor".into()
    ]));
    assert!(!front_door_toast_eligible(&[
        "soldr".into(),
        "broker".into(),
        "status".into()
    ]));
    assert!(!front_door_toast_eligible(&[
        "soldr".into(),
        "--version".into()
    ]));
}

#[test]
fn no_positional_arg_is_ineligible() {
    let _guard = ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let raw_args = vec!["soldr".to_string()];
    assert!(!front_door_broker_spawn_eligible(&raw_args));
}

/// A flag first argument is not a command. `soldr --version` is the
/// load-bearing case: `global_upgrade::probe_version` runs it as a child
/// of every invocation in a `prefer_newer_global` checkout, and an
/// eligible `--version` made that probe spawn a broker under whatever
/// HOME it inherited -- including the isolated homes of the target-run
/// broker-absent tests, which then found "a broker" running.
#[test]
fn flag_first_argument_is_ineligible() {
    let _guard = ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for flag in ["--version", "-V", "--help", "-h", "--as"] {
        let raw_args = vec!["soldr".to_string(), flag.to_string()];
        assert!(
            !front_door_broker_spawn_eligible(&raw_args),
            "flag-shaped first argument {flag} must not boot broker infrastructure"
        );
    }
}

/// Global pre-verb flags must not hide the command from broker
/// bringup: `soldr --debug cargo check` against a cold root used to
/// skip the spawn entirely, so every cacheable compile died with
/// "soldr broker is unreachable".
#[test]
fn global_flags_before_the_verb_stay_eligible() {
    let _guard = ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let cases: &[&[&str]] = &[
        &["soldr", "--debug", "cargo", "check"],
        &["soldr", "--no-cache", "--debug", "cargo", "build"],
        &["soldr", "--trust-inherited-soldr-env", "cargo", "test"],
        &["soldr", "--allow-unpinned", "cargo", "build"],
        &["soldr", "--zccache", "managed", "cargo", "build"],
        &["soldr", "--zccache=managed", "cargo", "build"],
        &["soldr", "--jobs", "4", "cargo", "build"],
        &["soldr", "--zccache-mode", "copy", "cargo", "build"],
        &["soldr", "--zccache-mode=link", "cargo", "build"],
        &["soldr", "--porcelain", "cargo", "build"],
    ];
    for case in cases {
        let raw_args: Vec<String> = case.iter().map(|arg| arg.to_string()).collect();
        assert!(
            front_door_broker_spawn_eligible(&raw_args),
            "global flags before the verb must stay broker-eligible: {case:?}"
        );
    }
    // Trailing global flags with no verb at all remain ineligible.
    let raw_args = vec!["soldr".to_string(), "--debug".to_string()];
    assert!(!front_door_broker_spawn_eligible(&raw_args));
    // The wrapper and broker exclusions still see through the flags.
    let raw_args: Vec<String> = ["soldr", "--debug", "broker", "status"]
        .iter()
        .map(|arg| arg.to_string())
        .collect();
    assert!(!front_door_broker_spawn_eligible(&raw_args));
}

#[test]
fn ci_diagnostics_preserve_machine_readable_output() {
    assert!(!ci_endpoint_diagnostics_eligible(&[
        "soldr".into(),
        "env".into(),
        "--json".into(),
    ]));
    assert!(!ci_endpoint_diagnostics_eligible(&[
        "soldr".into(),
        "prepare".into(),
        "--github-env=output.env".into(),
    ]));
    assert!(!ci_endpoint_diagnostics_eligible(&[
        "soldr".into(),
        "env".into(),
        "--shell-export".into(),
    ]));
    assert!(ci_endpoint_diagnostics_eligible(&[
        "soldr".into(),
        "build".into(),
    ]));
}

/// soldr#2549 acceptance criterion: "an identity mismatch emits an
/// actionable warning naming `soldr broker remove`".
#[test]
fn image_mismatch_warning_is_actionable_and_names_the_remove_command() {
    let observed = format!("soldr-0.9.0-{}", "0".repeat(64));
    let expected = format!("soldr-0.9.0-{}", "1".repeat(64));
    let warning = broker_image_mismatch_warning(&observed, &expected);

    assert!(warning.contains("0.9.0-00000000"), "{warning}");
    assert!(warning.contains("0.9.0-11111111"), "{warning}");
    assert!(warning.contains(BROKER_REMOVE_COMMAND), "{warning}");
    // soldr#3985: one line, not a five-line block.
    assert_eq!(warning.lines().count(), 1, "{warning}");
    assert_eq!(BROKER_REMOVE_COMMAND, "soldr broker remove");
    // Never promise a lifecycle action the front door no longer performs.
    for forbidden in ["replacing", "restarting", "stopping the broker"] {
        assert!(!warning.contains(forbidden), "{warning}");
    }
}

#[test]
fn ci_diagnostics_show_the_one_stable_path_derived_endpoint() {
    let diagnostics = BrokerEndpointDiagnostics {
        executable: std::path::PathBuf::from("/home/me/.soldr/broker/soldr-broker"),
        logical: "/home/me/.soldr/broker/soldr-broker.sock".into(),
        bind: "/home/me/.soldr/broker/soldr-broker.sock".into(),
        log: std::path::PathBuf::from("/home/me/.soldr/broker/broker-spawn.log"),
    };
    let rendered = render_ci_endpoint_diagnostics("github_actions", &diagnostics);
    assert!(rendered.contains("ci=github_actions"));
    assert!(rendered.contains("logical=/home/me/.soldr/broker/soldr-broker.sock"));
    assert!(rendered.contains("bind=/home/me/.soldr/broker/soldr-broker.sock"));
}

#[test]
fn known_bad_retirement_diagnostic_is_machine_readable_and_complete() {
    let crate::broker_policy::BrokerInstanceDecision::RetireKnownBadOlder(candidate) =
        crate::broker_policy::classify_broker_instance(
            &format!("soldr-0.9.0-{}", "a".repeat(64)),
            "0.9.1",
        )
    else {
        panic!("fixture must classify as the exact known-bad retirement");
    };
    let record = known_bad_broker_retirement_record(
        &candidate,
        crate::broker_cmd::KnownBadBrokerRetirementOutcome::Retired {
            broker_pid: 42,
            shutdown_path: crate::broker_cmd::BrokerShutdownPath::Cooperative,
            staged_image_removed: true,
        },
    );
    assert_eq!(record["schema_version"], 1);
    assert_eq!(record["event"], "known_bad_broker_retirement");
    assert_eq!(record["old_version"], "0.9.0");
    assert_eq!(record["new_version"], "0.9.1");
    assert_eq!(record["matched_range"], "=0.9.0");
    assert_eq!(record["shutdown_path"], "cooperative");
    assert_eq!(record["outcome"], "retired");
    assert_eq!(record["staged_image_removed"], true);
}

/// soldr#3193: the one opt-out from front-door spawning.
#[test]
fn the_autospawn_switch_is_off_only_for_an_exact_zero() {
    use std::ffi::OsStr;
    assert!(broker_enabled_for(None));
    assert!(broker_enabled_for(Some(OsStr::new(""))));
    assert!(broker_enabled_for(Some(OsStr::new("1"))));
    assert!(broker_enabled_for(Some(OsStr::new("false"))));
    assert!(!broker_enabled_for(Some(OsStr::new("0"))));
}

#[test]
fn archived_replay_never_starts_broker() {
    for args in [
        vec![
            "soldr",
            "replay-nextest",
            "--runner",
            "/runner",
            "--",
            "nextest",
            "--version",
        ],
        vec![
            "soldr",
            "--as",
            "0.0.1",
            "replay-nextest",
            "--runner",
            "/runner",
            "--",
            "nextest",
            "--version",
        ],
    ] {
        let raw: Vec<String> = args.into_iter().map(str::to_owned).collect();
        assert!(!front_door_command_shape(&raw));
    }
}

/// soldr#3985: the notice prints once per broker generation. The marker
/// records the (broker, front door) pair; a new pair warns again.
#[test]
fn skew_marker_suppresses_repeat_notice_for_the_same_generation() {
    let root = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let marker = root.path().join(BROKER_SKEW_MARKER);
    let old = format!("soldr-0.9.44-{}", "a".repeat(64));
    let new = format!("soldr-0.9.46-{}", "b".repeat(64));
    let newer = format!("soldr-0.9.47-{}", "c".repeat(64));
    assert!(!skew_already_warned(&marker, &old, &new));
    std::fs::write(&marker, skew_marker_content(&old, &new)).expect("write marker");
    assert!(skew_already_warned(&marker, &old, &new));
    assert!(!skew_already_warned(&marker, &old, &newer));
    assert!(!skew_already_warned(&marker, &newer, &new));
}

#[test]
fn short_broker_identity_keeps_version_and_digest_prefix() {
    assert_eq!(
        short_broker_identity(&format!("soldr-0.9.44-feecbd53{}", "0".repeat(56))),
        "0.9.44-feecbd53"
    );
    assert_eq!(short_broker_identity("opaque"), "opaque");
}

#[test]
fn durable_cwd_candidates_prioritize_preferred_then_temp_then_root() {
    let preferred = std::path::PathBuf::from("/opt/forge/soldr");
    let with_pref = crate::platform::process::spawn::durable_cwd_candidates(Some(&preferred));
    assert_eq!(with_pref[0], preferred);
    assert_eq!(with_pref[1], std::env::temp_dir());
    let expect_unix_root = !matches!(
        crate::platform::host::facts::os(),
        crate::platform::host::facts::HostOs::Windows
    );
    if expect_unix_root {
        assert_eq!(with_pref.last(), Some(&std::path::PathBuf::from("/")));
    }

    let without_pref = crate::platform::process::spawn::durable_cwd_candidates(None);
    assert_eq!(without_pref[0], std::env::temp_dir());
    if expect_unix_root {
        assert_eq!(without_pref.last(), Some(&std::path::PathBuf::from("/")));
    }
}

#[test]
fn spawn_and_resurrection_wait_budgets_stretch_under_pressure() {
    let deadlines = crate::broker_deadlines::BrokerDeadlines::defaults();
    let calm = crate::broker_deadlines::PressureReading::default();
    assert_eq!(spawn_wait_budget(&deadlines, calm), SPAWN_WAIT_TIMEOUT);
    assert_eq!(
        resurrection_wait_budget(&deadlines, calm),
        RESURRECTION_WAIT_TIMEOUT
    );

    let throttled = crate::broker_deadlines::PressureReading {
        cpu_throttled: Some(0.24),
        ..crate::broker_deadlines::PressureReading::default()
    };
    let stretched_spawn = spawn_wait_budget(&deadlines, throttled);
    let stretched_resurrection = resurrection_wait_budget(&deadlines, throttled);
    assert!(
        stretched_spawn > SPAWN_WAIT_TIMEOUT && stretched_spawn < deadlines.route_ceiling,
        "expected stretched spawn wait budget between 5s and route ceiling, got {stretched_spawn:?}"
    );
    assert!(
        stretched_resurrection > RESURRECTION_WAIT_TIMEOUT
            && stretched_resurrection < deadlines.route_ceiling,
        "expected stretched resurrection wait budget between 12s and route ceiling, got {stretched_resurrection:?}"
    );
}
