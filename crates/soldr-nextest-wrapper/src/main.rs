//! The Nextest run-wrapper (soldr#3453, soldr#3454).
//!
//! `.config/nextest.toml` runs every Unix test through
//! `.github/scripts/nextest_wrapper.sh`, which execs this binary -- the only
//! implementation of the wrapper contract since soldr#3454 retired the
//! Python one (whose interpreter start cost ~48 ms before each of ~3,500
//! tests). For each test:
//!
//! * the test gets a private soldr state root -- `HOME`, `SOLDR_CACHE_DIR`,
//!   the XDG directories and the broker's `XDG_RUNTIME_DIR` -- or does not
//!   run (soldr#3516, `isolate`);
//! * on Linux that directory is also its `TMPDIR`; it is removed afterwards
//!   (soldr#3079), and any process still carrying it -- a daemon the test
//!   auto-started -- is terminated first (soldr#3739);
//! * it refuses toolchain downloads and names its own binary for the
//!   target-dir tripwire (soldr#3195, soldr#3203);
//! * it runs in its own session, dies with the wrapper, and may be traced;
//! * silence on both output streams triggers a thread dump and termination;
//!   external termination uses the same process-group cleanup and pipe drain;
//! * soldr#2885's memory admission and per-test ceiling apply (`guard`).

use soldr_core::core::tools::passthrough::{PassthroughCommand, PassthroughKind};
use soldr_core::core::ChildEnvPolicy;
use soldr_core::core::CommandEnvExt as _;
use soldr_core::core::EnvKey;
mod dump;
mod guard;
mod isolate;
mod memory;
mod pump;
mod reap;
mod tail;

use guard::{ProcessGuard, CONTROL_ENVS};
use soldr_platform::process::test_child::{self, TestSignal};
use soldr_platform::sync::Mutex;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::Arc;
use std::time::{Duration, Instant};

const CHILD_EXIT_GRACE_SECS: f64 = 8.0;
/// Truthy keeps a test's private TMPDIR for inspection.
const KEEP_TMPDIR_ENV: EnvKey = EnvKey::SoldrNextestKeepTmpdir;
const FORBID_TARGET_CONTAINING_ENV: EnvKey = EnvKey::SoldrTestForbidTargetContaining;
/// An explicit path to this binary for `nextest_wrapper.sh`; never inherited
/// by the test, so a nested Nextest inside a test resolves its own wrapper.
const NATIVE_WRAPPER_ENV: EnvKey = EnvKey::SoldrNextestNativeWrapper;
/// Cargo executable path restored as `CARGO` on the child, folding
/// `soldr-ci-test-runner` into this wrapper (soldr#5689). Never inherited.
const RESTORE_CARGO_ENV: EnvKey = EnvKey::SoldrNextestRestoreCargo;
/// Exit status when the test cannot be isolated (as `nextest_wrapper.sh`).
const ISOLATION_REFUSED: i32 = 97;
const OUTPUT_IDLE_LIMIT: Duration = Duration::from_secs(300);
const OUTPUT_IDLE_EXIT: i32 = 124;
const POLL: Duration = Duration::from_millis(20);
const DRAIN_SLICE: Duration = Duration::from_millis(100);

pub(crate) fn write_stderr(message: &str) {
    let mut stderr = std::io::stderr().lock();
    let _ = stderr.write_all(message.as_bytes());
    let _ = stderr.flush();
}

fn child_exit_grace() -> Duration {
    EnvKey::SoldrNextestChildExitGraceSecs
        .var()
        .ok()
        .and_then(|raw| raw.trim().parse::<f64>().ok())
        .filter(|value| *value > 0.0 && value.is_finite())
        .map_or(
            Duration::from_secs_f64(CHILD_EXIT_GRACE_SECS),
            Duration::from_secs_f64,
        )
}

fn output_idle_limit() -> Duration {
    EnvKey::SoldrNextestOutputIdleSecs
        .var()
        .ok()
        .and_then(|raw| raw.parse::<f64>().ok())
        .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
        .filter(|duration| !duration.is_zero())
        .unwrap_or(OUTPUT_IDLE_LIMIT)
}

/// This test's private directory: its soldr state root everywhere, and its
/// `TMPDIR` too on Linux.
///
/// soldr#3079: about 420 integration-test call sites create a uniquely named
/// directory under TMPDIR and never remove it; a private TMPDIR removed after
/// the test reclaims all of them at the source. TMPDIR moves on Linux only:
/// macOS's TMPDIR is already long and its `sun_path` limit is 104 bytes, so
/// extra depth risks the Unix-socket endpoints tests bind under TMPDIR. For
/// the same reason the directory sits directly under `/tmp` off Linux and
/// the name is kept short (`snt<pid hex>`).
struct PrivateDir {
    path: PathBuf,
    is_tmpdir: bool,
}

fn private_dir() -> std::io::Result<PrivateDir> {
    let is_tmpdir = memory::is_linux();
    let base = EnvKey::Tmpdir
        .get_os()
        .filter(|value| is_tmpdir && !value.is_empty())
        .map_or_else(|| PathBuf::from("/tmp"), PathBuf::from);
    let stem = format!("snt{:x}", std::process::id());
    let mut last = None;
    for attempt in 0..16 {
        let path = base.join(if attempt == 0 {
            stem.clone()
        } else {
            format!("{stem}-{attempt}")
        });
        match test_child::create_private_dir(&path) {
            Ok(()) => return Ok(PrivateDir { path, is_tmpdir }),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => last = Some(error),
            Err(error) => return Err(error),
        }
    }
    Err(last.unwrap_or_else(|| std::io::Error::other("no free private directory name")))
}

fn remove_private_dir(private: &PrivateDir, cgroup_dir: Option<&std::path::Path>) {
    // soldr#3739 / soldr#5689: stop daemons the test auto-started before
    // deleting the directory their state lives in. Prefer the per-test
    // cgroup v2 leaf or clean-root fast path to avoid a host-wide `/proc`
    // scan on every test.
    if private.is_tmpdir {
        reap::reap_private_root(&private.path, cgroup_dir);
    }
    if !KEEP_TMPDIR_ENV.flag() {
        let _ = std::fs::remove_dir_all(&private.path);
    }
}

fn set_default(command: &mut Command, name: EnvKey, value: impl AsRef<std::ffi::OsStr>) {
    if name.get_os().is_none() {
        command.env_key(name, value);
    }
}

/// The first SIGTERM/SIGINT: dump threads (SIGTERM only), then forward the
/// signal to the test's process group.
struct Termination {
    started: Option<Instant>,
    idle: bool,
    thread_dumped: bool,
}

impl Termination {
    fn poll(&mut self, pid: u32, last_output: &Mutex<Instant>, idle_limit: Duration) {
        if self.started.is_some() {
            return;
        }
        let signal = match test_child::received_termination() {
            Some(signal) => signal,
            None => {
                let idle = last_output.lock().elapsed();
                if idle < idle_limit {
                    return;
                }
                self.idle = true;
                write_stderr(&format!(
                    "nextest hang: no stdout or stderr for {:.1}s; terminating test\n",
                    idle.as_secs_f64()
                ));
                TestSignal::Terminate
            }
        };
        if signal == TestSignal::Terminate {
            dump::dump_threads(pid);
            self.thread_dumped = true;
        }
        self.started = Some(Instant::now());
        test_child::signal_group(pid, signal);
    }

    fn remaining(&self, grace: Duration) -> Option<Duration> {
        self.started
            .map(|started| grace.saturating_sub(started.elapsed()))
    }
}

#[expect(clippy::too_many_lines, reason = "baseline, zackees/ci.yml#229")]
fn run(argv: &[std::ffi::OsString]) -> i32 {
    let command: Vec<String> = argv
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let Some((program, args)) = argv.split_first() else {
        write_stderr("nextest timeout wrapper: missing test command\n");
        return 2;
    };
    let parent_pid = std::process::id();
    let grace = child_exit_grace();
    let idle_limit = output_idle_limit();
    test_child::install_termination_flag();
    let mut guard = ProcessGuard::new(&command);
    let passthrough =
        match PassthroughCommand::from_program(PassthroughKind::NextestTestBinary, program) {
            Ok(passthrough) => passthrough,
            Err(error) => {
                let io_err =
                    std::io::Error::new(std::io::ErrorKind::InvalidInput, error.to_string());
                return guard.spawn_failed(&io_err);
            }
        };
    let mut child_command = passthrough.render_os_strings(ChildEnvPolicy::Passthrough, args);
    child_command
        .env_remove_key(EnvKey::SoldrNextestOutputIdleSecs)
        .env_remove_key(EnvKey::SoldrNextestDaemonAdmission)
        .env_remove_key(EnvKey::SoldrNextestStageCapacityRoot);
    let restore_cargo = RESTORE_CARGO_ENV.get_os().filter(|value| !value.is_empty());
    for name in CONTROL_ENVS
        .iter()
        .chain([&NATIVE_WRAPPER_ENV, &RESTORE_CARGO_ENV])
    {
        child_command.env_remove_key(*name);
    }
    // soldr#3516: the test never runs against the caller's soldr state.
    let private = match private_dir()
        .and_then(|private| isolate::apply(&mut child_command, &private.path).map(|()| private))
    {
        Ok(private) => private,
        Err(error) => {
            write_stderr(&format!(
                "nextest wrapper: cannot give this test a private soldr state root ({error}); \
                 refusing to run it against the caller's ~/.soldr (soldr#3516)\n"
            ));
            return ISOLATION_REFUSED;
        }
    };
    if let Some(cargo) = restore_cargo {
        child_command.env_key(EnvKey::Cargo, cargo);
    }
    if private.is_tmpdir {
        child_command.env_key(EnvKey::Tmpdir, &private.path);
    }
    set_default(
        &mut child_command,
        EnvKey::SoldrTestForbidToolchainInstall,
        "1",
    );
    set_default(&mut child_command, EnvKey::RustupAutoInstall, "0");
    let absolute = std::path::absolute(program).unwrap_or_else(|_| PathBuf::from(program));
    set_default(&mut child_command, FORBID_TARGET_CONTAINING_ENV, absolute);

    // soldr#2885: wait here while ci-test reports memory pressure, and hold
    // an active-test slot from now until the test exits.
    guard.before_spawn();
    test_child::configure_test_child(
        &mut child_command,
        parent_pid,
        guard.cgroup_procs().as_deref(),
    );
    // Let the watchdog see libtest output as it is produced. Nextest still
    // captures the wrapper's pipes and uses its usual output display policy.
    child_command.env_key(EnvKey::RustTestNocapture, "1");
    child_command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = match child_command.spawn() {
        Ok(child) => child,
        Err(error) => {
            remove_private_dir(&private, None);
            return guard.spawn_failed(&error);
        }
    };
    let pid = child.id();
    guard.after_spawn(pid);

    let last_output = Arc::new(Mutex::new(Instant::now()));
    let (done_tx, done_rx) = mpsc::channel();
    let mut drain = pump::DrainSummary::default();
    let mut pumps = 0usize;
    if let Some(stdout) = child.stdout.take() {
        let (tail, done) = (guard.stdout_tail.clone(), done_tx.clone());
        let activity = Arc::clone(&last_output);
        drain.expect(pump::StreamKind::Stdout);
        std::thread::spawn(move || {
            pump::pump_to_channel(
                pump::StreamKind::Stdout,
                stdout,
                std::io::stdout(),
                tail,
                done,
                activity,
            );
        });
        pumps += 1;
    }
    if let Some(stderr) = child.stderr.take() {
        let (tail, done) = (guard.stderr_tail.clone(), done_tx.clone());
        let activity = Arc::clone(&last_output);
        drain.expect(pump::StreamKind::Stderr);
        std::thread::spawn(move || {
            pump::pump_to_channel(
                pump::StreamKind::Stderr,
                stderr,
                std::io::stderr(),
                tail,
                done,
                activity,
            );
        });
        pumps += 1;
    }
    drop(done_tx);
    let (status_tx, status_rx) = mpsc::channel();
    std::thread::spawn(move || {
        let code = soldr_platform::wait::wait_for(&mut child, soldr_platform::wait::LONG_CHILD)
            .map_or(1, |status| test_child::returncode(&status));
        let _ = status_tx.send(code);
    });

    let mut termination = Termination {
        started: None,
        idle: false,
        thread_dumped: false,
    };
    let mut forced = false;
    let mut returncode = None;
    loop {
        termination.poll(pid, &last_output, idle_limit);
        guard.maybe_start_monitor();
        let slice = match termination.remaining(grace) {
            Some(remaining) if remaining.is_zero() => {
                write_stderr("nextest timeout: child ignored termination; forcing exit\n");
                test_child::signal_group(pid, TestSignal::Kill);
                forced = true;
                break;
            }
            Some(remaining) => remaining.min(POLL),
            None => POLL,
        };
        match status_rx.recv_timeout(slice) {
            Ok(code) => {
                returncode = Some(code);
                break;
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    let returncode = returncode.unwrap_or_else(|| {
        soldr_platform::wait::recv_for(&status_rx, soldr_platform::wait::HELPER_JOIN).unwrap_or(1)
    });

    while pumps > 0 {
        termination.poll(pid, &last_output, idle_limit);
        let slice = match termination.remaining(grace) {
            Some(remaining) if remaining.is_zero() => {
                if !forced {
                    write_stderr(
                        "nextest timeout: descendants retained output pipes; forcing exit\n",
                    );
                    test_child::signal_group(pid, TestSignal::Kill);
                }
                break;
            }
            Some(remaining) => remaining.min(DRAIN_SLICE),
            None => DRAIN_SLICE,
        };
        match done_rx.recv_timeout(slice) {
            Ok(report) => {
                drain.record(report);
                pumps -= 1;
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    if termination.started.is_some() {
        let deadline = Instant::now() + Duration::from_secs(2);
        pump::collect_until_deadline(&done_rx, &mut drain, &mut pumps, deadline);
    }
    if let Some(diagnostic) =
        drain.format_diagnostic(termination.started.is_some(), termination.thread_dumped)
    {
        write_stderr(&diagnostic);
    }
    // Terminate any non-detached descendants still in the test's process
    // group so the clean-root fast path only needs to scan for detached
    // daemons (soldr#5689).
    test_child::signal_group(pid, TestSignal::Kill);
    remove_private_dir(&private, guard.joined_cgroup_dir());
    let returncode = if termination.idle {
        OUTPUT_IDLE_EXIT
    } else {
        returncode
    };
    guard.finish(returncode, termination.started.is_some())
}

fn main() {
    let argv: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    std::process::exit(run(&argv));
}
