//! Black-box checks of the Nextest wrapper (soldr#3453). The fuller
//! black-box suites are `tests/test_nextest_timeout_wrapper.py` and
//! `tests/test_nextest_memory_guard.py`, which drive this binary through
//! `SOLDR_NEXTEST_WRAPPER_UNDER_TEST` (soldr#3454).

use soldr_core::core::CommandEnvExt as _;
use soldr_core::core::EnvKey;
use soldr_platform::host::facts::{os, HostOs};
use soldr_platform::process::test_child::{self, TestSignal};
use std::io::Read;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

/// Cargo defines this for integration tests that build the bin; Dylint's
/// check pass does not, and Nextest also exports it at run time.
fn wrapper() -> String {
    option_env!("CARGO_BIN_EXE_soldr-nextest-wrapper")
        .map(str::to_owned)
        .or_else(|| {
            soldr_core::core::EnvFamily::CargoBinExe
                .with_segment("soldr-nextest-wrapper")
                .var()
                .ok()
        })
        .expect("CARGO_BIN_EXE_soldr-nextest-wrapper")
}

fn linux() -> bool {
    os() == HostOs::Linux
}

fn write_test_binary(dir: &Path, name: &str, script: &str) -> std::path::PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).expect("write fake test binary");
    soldr_platform::fs::permissions::make_executable(&path)
        .expect("make fake test binary executable");
    path
}

fn wrapped(script: &str, configure: impl FnOnce(&mut Command)) -> Output {
    let dir = kernal_api::fs::TemporaryDirectory::new().expect("script dir");
    let bin = write_test_binary(dir.path(), "fake-test-bin", script);
    wrapped_program(&bin, &[], configure)
}

fn wrapped_program(program: &Path, args: &[&str], configure: impl FnOnce(&mut Command)) -> Output {
    let mut command = Command::new(wrapper());
    command.arg(program).args(args);
    for name in [
        EnvKey::SoldrTestForbidToolchainInstall,
        EnvKey::RustupAutoInstall,
        EnvKey::SoldrTestForbidTargetContaining,
        EnvKey::SoldrNextestKeepTmpdir,
        EnvKey::SoldrNextestAdmissionDir,
        EnvKey::SoldrNextestTestMemoryCeilingBytes,
    ] {
        command.env_remove_key(name);
    }
    configure(&mut command);
    command.output().expect("run the native wrapper")
}

#[test]
fn output_and_exit_status_pass_through() {
    if !linux() {
        return;
    }
    let output = wrapped("echo out; echo err >&2; exit 7", |_| {});
    assert_eq!(output.status.code(), Some(7));
    assert_eq!(output.stdout, b"out\n");
    assert_eq!(output.stderr, b"err\n");
}

#[test]
fn the_test_gets_guards_and_a_private_tmpdir_that_is_removed() {
    if !linux() {
        return;
    }
    let base = kernal_api::fs::TemporaryDirectory::new().expect("tmp base");
    let script_dir = kernal_api::fs::TemporaryDirectory::new().expect("script dir");
    let bin = write_test_binary(
        script_dir.path(),
        "fake-test-bin",
        "echo \"$TMPDIR|$SOLDR_TEST_FORBID_TOOLCHAIN_INSTALL|$RUSTUP_AUTO_INSTALL|$SOLDR_TEST_FORBID_TARGET_CONTAINING|${SOLDR_NEXTEST_NATIVE_WRAPPER:-unset}|${SOLDR_NEXTEST_ADMISSION_DIR:-unset}\"; touch \"$TMPDIR/leak\"",
    );
    let output = wrapped_program(&bin, &[], |command| {
        command
            .env_key(EnvKey::Tmpdir, base.path())
            .env_key(EnvKey::SoldrNextestNativeWrapper, wrapper())
            .env_key(
                EnvKey::SoldrNextestAdmissionDir,
                base.path().join("admission"),
            );
    });
    assert!(output.status.success(), "{output:?}");
    let line = String::from_utf8(output.stdout).expect("utf8");
    let fields: Vec<&str> = line.trim().split('|').collect();
    let private = Path::new(fields[0]);
    assert_eq!(private.parent(), Some(base.path()));
    assert!(
        !private.exists(),
        "the private TMPDIR is removed afterwards"
    );
    let expected_bin = bin.to_string_lossy().into_owned();
    assert_eq!(
        &fields[1..],
        ["1", "0", expected_bin.as_str(), "unset", "unset"]
    );
}

/// soldr#3516: whatever HOME and SOLDR_CACHE_DIR the caller has, the test
/// resolves its soldr state inside its private directory, which is removed.
#[test]
fn the_test_cannot_see_the_callers_soldr_state() {
    if !linux() {
        return;
    }
    let base = kernal_api::fs::TemporaryDirectory::new().expect("tmp base");
    let caller_home = base.path().join("caller-home");
    let output = wrapped(
        "echo \"$TMPDIR|$HOME|$SOLDR_CACHE_DIR|$XDG_RUNTIME_DIR|$XDG_CONFIG_HOME|$SOLDR_TEST_ISOLATED|$CARGO_HOME\"; test -O \"$XDG_RUNTIME_DIR\" && touch \"$SOLDR_CACHE_DIR/state\"",
        |command| {
            command
                .env_key(EnvKey::Tmpdir, base.path())
                .env_key(EnvKey::Home, &caller_home)
                .env_key(EnvKey::SoldrCacheDir, caller_home.join(".soldr"))
                .env_key(EnvKey::XdgRuntimeDir, base.path().join("caller-run"))
                .env_remove_key(EnvKey::CargoHome)
                .env_remove_key(EnvKey::SoldrTestIsolated);
        },
    );
    assert!(output.status.success(), "{output:?}");
    let line = String::from_utf8(output.stdout).expect("utf8");
    let fields: Vec<&str> = line.trim().split('|').collect();
    let private = Path::new(fields[0]);
    for value in &fields[1..5] {
        assert!(
            Path::new(value).starts_with(private),
            "{value} is outside the private root {}",
            private.display()
        );
    }
    assert_eq!(fields[5], "1");
    assert_eq!(fields[6], "", "CARGO_HOME is not exported");
    assert!(!caller_home.exists(), "the caller's home was never touched");
    assert!(!private.exists(), "the private root is removed afterwards");
}

#[test]
fn outer_reentrancy_provenance_is_not_inherited_by_the_test() {
    if !linux() {
        return;
    }
    let output = wrapped(
        "printf '%s|%s|%s\n' \"${IN_SOLDR_PID:-unset}\" \"${IN_SOLDR_ROLE:-unset}\" \"${SOLDR_REENTRANCY_GUARD:-unset}\"",
        |command| {
            command
                .env_key(EnvKey::InSoldrPid, std::process::id().to_string())
                .env_key(EnvKey::InSoldrRole, "front-door")
                .env_key(EnvKey::SoldrReentrancyGuard, "strict");
        },
    );
    assert!(output.status.success(), "{output:?}");
    let line = String::from_utf8(output.stdout).expect("utf8");
    assert_eq!(
        line.trim(),
        "unset|unset|strict",
        "wrapper must scrub outer IN_SOLDR_PID/IN_SOLDR_ROLE while keeping SOLDR_REENTRANCY_GUARD"
    );
}

#[test]
fn sigterm_dumps_threads_and_drains_the_test_output() {
    if !linux() {
        return;
    }
    let dir = kernal_api::fs::TemporaryDirectory::new().expect("script dir");
    let bin = write_test_binary(
        dir.path(),
        "fake-sigterm-test",
        "trap 'echo drained-after-term; exit 3' TERM; echo ready; while :; do sleep 0.05; done",
    );
    let mut child = Command::new(wrapper())
        .arg(&bin)
        .env_key(EnvKey::SoldrNextestDisableDebugger, "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn wrapper");
    let mut stdout = child.stdout.take().expect("stdout");
    let mut first = [0u8; 6];
    stdout.read_exact(&mut first).expect("ready line");
    assert_eq!(&first, b"ready\n");
    test_child::signal_process(child.id(), TestSignal::Terminate);
    let started = Instant::now();
    let mut rest = String::new();
    stdout.read_to_string(&mut rest).expect("drain stdout");
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .expect("stderr")
        .read_to_string(&mut stderr)
        .expect("drain stderr");
    let status = child.wait().expect("wrapper exit");
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(status.code(), Some(3));
    assert!(rest.contains("drained-after-term"), "{rest}");
    assert!(
        stderr.contains("=== nextest timeout: thread dump for pid"),
        "{stderr}"
    );
    assert!(
        stderr.contains("=== nextest timeout: stdout/stderr drained ==="),
        "{stderr}"
    );
}

#[test]
fn a_missing_program_is_an_infrastructure_failure() {
    if !linux() {
        return;
    }
    let output = Command::new(wrapper())
        .arg("/definitely/not/a/test-binary")
        .output()
        .expect("run wrapper");
    assert_eq!(output.status.code(), Some(75));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("could not start the test process"),
        "{stderr}"
    );
}

#[test]
fn broken_stdout_pipe_reports_diagnostic_loss_and_preserves_exit_status() {
    if !linux() {
        return;
    }
    let dir = kernal_api::fs::TemporaryDirectory::new().expect("script dir");
    let bin = write_test_binary(
        dir.path(),
        "fake-broken-pipe-test",
        "trap 'echo after-term; exit 42' TERM; echo ready; while :; do sleep 0.05; done",
    );
    let mut child = Command::new(wrapper())
        .arg(&bin)
        .env_key(EnvKey::SoldrNextestDisableDebugger, "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn wrapper");
    let mut stdout = child.stdout.take().expect("stdout");
    let mut first = [0u8; 6];
    stdout.read_exact(&mut first).expect("ready line");
    assert_eq!(&first, b"ready\n");
    // Drop the reader end of the wrapper's stdout pipe before SIGTERM so the
    // child's post-SIGTERM output hits a forwarding write error (BrokenPipe).
    drop(stdout);
    test_child::signal_process(child.id(), TestSignal::Terminate);

    let mut stderr = String::new();
    child
        .stderr
        .take()
        .expect("stderr")
        .read_to_string(&mut stderr)
        .expect("drain stderr");
    let status = child.wait().expect("wrapper exit");

    assert_eq!(status.code(), Some(42), "{stderr}");
    assert!(
        !stderr.contains("stdout/stderr drained"),
        "must not claim clean drain after stdout write error: {stderr}"
    );
    assert!(
        stderr.contains("output diagnostic loss"),
        "expected diagnostic loss banner: {stderr}"
    );
    assert!(
        stderr.contains("stdout: forwarding write error"),
        "expected stdout forwarding write error: {stderr}"
    );
    assert!(
        stderr.contains("thread dump above"),
        "expected pointer to thread dump: {stderr}"
    );
}

#[test]
fn passthrough_boundary_rejects_fixed_tools() {
    if !linux() {
        return;
    }
    let output = Command::new(wrapper())
        .args(["/bin/sh", "-c", "echo should-not-run"])
        .output()
        .expect("run wrapper");
    assert_eq!(output.status.code(), Some(75));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("refuses fixed tool `sh`"),
        "expected fixed-tool passthrough rejection: {stderr}"
    );
}
