//! Automatic memory-and-CPU-aware `NEXTEST_TEST_THREADS` admission for
//! direct `soldr cargo nextest run` invocations.
//!
//! `soldr ci-test` already resolves safe test concurrency from CPUs, cgroup
//! limits, host `MemAvailable`, and optional host caps (`test_admission.rs`).
//! External consumers (such as `obs-rust` or developers running `soldr cargo
//! nextest run`) bypass `ci-test` and previously inherited nextest's default
//! of `num-cpus` — which spawns 64 concurrent test trees on soft-quota Dell
//! containers or OOMs memory-constrained GitHub-hosted runners.
//!
//! When neither `NEXTEST_TEST_THREADS` nor an explicit `--test-threads` / `-j`
//! flag is provided by the caller, this hook computes the measured safe value
//! and exports `NEXTEST_TEST_THREADS` to the child `cargo nextest` process.

use super::subcommand::first_cargo_subcommand_index;
use super::{debug_trace, first_nextest_verb_index};
#[cfg(test)]
use crate::ci_test::test_admission::NEXTEST_TEST_THREADS_ENV;
use crate::ci_test::test_admission::{self, AdmissionInputs, TestAdmission};
use crate::core::CommandEnvExt as _;

/// Apply automatic `NEXTEST_TEST_THREADS` admission to a child `cargo nextest run`
/// command unless the caller explicitly specified test concurrency.
pub(super) fn apply(args: &[String], command: &mut std::process::Command) -> Option<TestAdmission> {
    apply_with_inputs(args, command, AdmissionInputs::from_process)
}

fn apply_with_inputs(
    args: &[String],
    command: &mut std::process::Command,
    inputs_fn: impl FnOnce() -> AdmissionInputs,
) -> Option<TestAdmission> {
    if !is_nextest_run_without_explicit_threads(args) {
        return None;
    }
    let inputs = inputs_fn();
    if inputs.explicit.is_some() {
        return None;
    }
    let admission = test_admission::resolve(&inputs);
    command.env_key(
        crate::core::EnvKey::NextestTestThreads,
        &admission.effective_test_threads,
    );
    if debug_trace::enabled() {
        eprintln!(
            "soldr: automatic nextest admission: {}",
            admission.summary()
        );
    }
    Some(admission)
}

/// Returns `true` when `args` invoke `cargo nextest run` for test execution
/// (not compile-only `--no-run`) and do not pass an explicit `--test-threads`
/// or `-j` argument to `nextest run`.
fn is_nextest_run_without_explicit_threads(args: &[String]) -> bool {
    let Some(sub_idx) = first_cargo_subcommand_index(args) else {
        return false;
    };
    if args.get(sub_idx).map(String::as_str) != Some("nextest") {
        return false;
    }
    let Some(verb_idx) = first_nextest_verb_index(args, sub_idx) else {
        return false;
    };
    if args.get(verb_idx).map(String::as_str) != Some("run") {
        return false;
    }
    let run_args = &args[verb_idx + 1..];
    !has_no_run_arg(run_args) && !has_explicit_test_threads_arg(run_args)
}

/// Returns `true` when `--no-run` appears in `nextest run` arguments before
/// `--` (compile-only invocation, where cargo-nextest warns if
/// `NEXTEST_TEST_THREADS` or `--test-threads` is set; soldr#5574).
fn has_no_run_arg(run_args: &[String]) -> bool {
    run_args
        .iter()
        .take_while(|arg| arg.as_str() != "--")
        .any(|arg| arg == "--no-run")
}

/// Inspect arguments after `nextest run` (stopping at `--`) for nextest's
/// `--test-threads` or `-j` concurrency flag.
fn has_explicit_test_threads_arg(run_args: &[String]) -> bool {
    let mut index = 0;
    while index < run_args.len() {
        let arg = run_args[index].as_str();
        if arg == "--" {
            break;
        }
        if arg == "--test-threads"
            || arg.starts_with("--test-threads=")
            || arg == "-j"
            || (arg.starts_with("-j") && arg.len() > 2)
        {
            return true;
        }
        index += 1;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argvec(line: &str) -> Vec<String> {
        line.split_whitespace().map(str::to_owned).collect()
    }

    #[test]
    fn detects_nextest_run_without_explicit_threads() {
        assert!(is_nextest_run_without_explicit_threads(&argvec(
            "nextest run --workspace --locked"
        )));
        assert!(is_nextest_run_without_explicit_threads(&argvec(
            "--manifest-path Cargo.toml nextest --color always run --workspace"
        )));
        // `--test-threads` after `--` belongs to the test binary, not nextest.
        assert!(is_nextest_run_without_explicit_threads(&argvec(
            "nextest run --workspace -- --test-threads 1"
        )));
    }

    #[test]
    fn skips_non_run_nextest_or_explicit_thread_flags() {
        assert!(!is_nextest_run_without_explicit_threads(&argvec(
            "nextest archive --workspace"
        )));
        assert!(!is_nextest_run_without_explicit_threads(&argvec(
            "nextest list --workspace"
        )));
        assert!(!is_nextest_run_without_explicit_threads(&argvec(
            "test --workspace"
        )));
        assert!(!is_nextest_run_without_explicit_threads(&argvec(
            "nextest run --workspace --test-threads 6"
        )));
        assert!(!is_nextest_run_without_explicit_threads(&argvec(
            "nextest run --workspace --test-threads=4"
        )));
        assert!(!is_nextest_run_without_explicit_threads(&argvec(
            "nextest run --workspace -j 2"
        )));
        assert!(!is_nextest_run_without_explicit_threads(&argvec(
            "nextest run --workspace -j4"
        )));
        // soldr#5574: `--no-run` is compile-only (`nextest-compile`); injecting
        // `NEXTEST_TEST_THREADS` causes cargo-nextest to warn
        // `ignoring --test-threads because --no-run is specified`.
        assert!(!is_nextest_run_without_explicit_threads(&argvec(
            "nextest run --workspace --no-run"
        )));
        assert!(!is_nextest_run_without_explicit_threads(&argvec(
            "nextest run --workspace --all-targets --target x86_64-unknown-linux-gnu --no-default-features --exclude soldr-ui --no-run"
        )));
        // `--no-run` after `--` belongs to the test binary, not nextest.
        assert!(is_nextest_run_without_explicit_threads(&argvec(
            "nextest run --workspace -- --no-run"
        )));
    }

    #[test]
    fn injects_measured_nextest_test_threads_only_when_unset() {
        use crate::ci_test::test_admission::{MemoryReading, MemorySource};
        const MIB: u64 = 1024 * 1024;

        let make_inputs = |explicit: Option<&str>, cpus: u64, avail_gib: u64| AdmissionInputs {
            explicit: explicit.map(str::to_owned),
            logical_cpus: cpus,
            auto_max_threads: Some(12),
            memory: MemoryReading {
                available_bytes: Some(avail_gib * 1024 * MIB),
                source: MemorySource::MemAvailable,
                limit_bytes: None,
                limit_unbounded: true,
                pids_current: None,
                pids_limit: None,
            },
            per_test_budget_bytes: 1024 * MIB,
            reserve_bytes: 2048 * MIB,
            ceiling_bytes: Some(4096 * MIB),
        };

        // 4-vCPU / 16 GiB hosted runner (~13 GiB avail) -> injects NEXTEST_TEST_THREADS=4.
        let mut cmd = std::process::Command::new("cargo");
        let admission = apply_with_inputs(&argvec("nextest run --workspace"), &mut cmd, || {
            make_inputs(None, 4, 13)
        })
        .expect("should apply automatic admission");
        assert_eq!(admission.effective_test_threads, "4");
        let env_entry = cmd
            .get_envs()
            .find(|(k, _)| *k == std::ffi::OsStr::new(NEXTEST_TEST_THREADS_ENV));
        assert_eq!(
            env_entry,
            Some((
                std::ffi::OsStr::new(NEXTEST_TEST_THREADS_ENV),
                Some(std::ffi::OsStr::new("4"))
            ))
        );

        // 64-CPU Dell soft-mode container (~90 GiB avail) -> caps at 12.
        let mut dell_cmd = std::process::Command::new("cargo");
        let dell = apply_with_inputs(&argvec("nextest run --workspace"), &mut dell_cmd, || {
            make_inputs(None, 64, 90)
        })
        .expect("should apply automatic admission on Dell");
        assert_eq!(dell.effective_test_threads, "12");

        // Explicit NEXTEST_TEST_THREADS stays untouched.
        let mut explicit_cmd = std::process::Command::new("cargo");
        assert!(apply_with_inputs(
            &argvec("nextest run --workspace"),
            &mut explicit_cmd,
            || make_inputs(Some("6"), 4, 13)
        )
        .is_none());

        // soldr#5574: compile-only `--no-run` never receives NEXTEST_TEST_THREADS.
        let mut no_run_cmd = std::process::Command::new("cargo");
        assert!(apply_with_inputs(
            &argvec(
                "nextest run --workspace --all-targets --no-default-features --exclude soldr-ui --no-run"
            ),
            &mut no_run_cmd,
            || make_inputs(None, 4, 13)
        )
        .is_none());
        assert!(no_run_cmd
            .get_envs()
            .all(|(k, _)| k != std::ffi::OsStr::new(NEXTEST_TEST_THREADS_ENV)));
    }
}
