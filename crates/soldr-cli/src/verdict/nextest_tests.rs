//! Eligibility of Nextest invocations for saved results.

use super::matched;

#[test]
fn nextest_external_inputs_and_nonworkspace_runs_stay_ungated() {
    for invocation in [
        "nextest run -p member",
        "nextest run -p member --lib",
        "nextest run --workspace --archive-file /outside/tests.tar.zst",
        "nextest run --workspace --lib --archive-file /outside/tests.tar.zst",
        "nextest run --workspace --config-file /outside/nextest.toml",
        "nextest run --workspace --tool-config-file tool:/outside/tool.toml",
    ] {
        assert_eq!(matched(invocation), None, "{invocation}");
    }
}

#[test]
fn nextest_ci_requires_execution_but_local_checks_can_reuse_a_pass() {
    for invocation in [
        "nextest run --workspace --profile ci",
        "nextest run --workspace --lib --profile=ci",
    ] {
        assert_eq!(matched(invocation), None, "{invocation}");
    }
    assert_eq!(
        matched("nextest run --workspace --profile default").as_deref(),
        Some("nextest")
    );
}

#[test]
fn nextest_compile_must_materialize_outputs_even_after_a_previous_pass() {
    for invocation in [
        "nextest run --no-run --workspace --lib",
        "nextest run --workspace --no-run",
        "nextest run --no-run --all --all-targets",
    ] {
        assert_eq!(matched(invocation), None, "{invocation}");
    }
}

#[test]
fn nextest_unit_claims_pure_lib_runs_and_leaves_tests_and_guards_to_nextest() {
    for unit_invocation in [
        "nextest run --workspace --lib",
        "nextest run --all --lib",
        "nextest run --no-fail-fast --workspace --lib --target x86_64-unknown-linux-gnu",
        "nextest run --workspace --lib -E 'not test(slow)'",
    ] {
        assert_eq!(
            matched(unit_invocation).as_deref(),
            Some("nextest-unit"),
            "{unit_invocation}"
        );
    }
    for full_invocation in [
        "nextest run --workspace",
        "nextest run --all",
        "nextest run --workspace --lib --tests",
        "nextest run --workspace --test guards",
        "nextest run --workspace --test integration",
        "nextest run --workspace --lib --all-targets",
        "nextest run --workspace --lib --bins",
        "nextest run --workspace --lib --no-tests=fail",
    ] {
        assert_eq!(
            matched(full_invocation).as_deref(),
            Some("nextest"),
            "{full_invocation}"
        );
    }
}
