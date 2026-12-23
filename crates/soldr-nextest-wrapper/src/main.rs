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

use soldr_core::core::CommandEnvExt as _;
use soldr_core::core::EnvKey;
mod dump;
mod guard;
mod isolate;
mod memory;
mod reap;
mod tail;

use guard::{ProcessGuard, CONTROL_ENVS};
use soldr_platform::process::test_child::{self, TestSignal};
use soldr_platform::sync::Mutex;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tail::OutputTail;

const CHILD_EXIT_GRACE_SECS: f64 = 8.0;
/// Truthy keeps a test's private TMPDIR for inspection.
const KEEP_TMPDIR_ENV: EnvKey = EnvKey::SoldrNextestKeepTmpdir;
const FORBID_TARGET_CONTAINING_ENV: EnvKey = EnvKey::SoldrTestForbidTargetContaining;
/// An explicit path to this binary for `nextest_wrapper.sh`; never inherited
/// by the test, so a nested Nextest inside a test resolves its own wrapper.
const NATIVE_WRAPPER_ENV: EnvKey = EnvKey::SoldrNextestNativeWrapper;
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

fn remove_private_dir(private: &PrivateDir) {
    // soldr#3739: stop daemons the test auto-started before deleting the
    // directory their state lives in. Only a private TMPDIR identifies them.
    if private.is_tmpdir {
        reap::reap_tmpdir_holders(private.path.as_os_str());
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

fn pump(
    mut source: impl Read,
    mut sink: impl Write,
    tail: OutputTail,
    done: mpsc::Sender<()>,
    last_output: Arc<Mutex<Instant>>,
) {
    let mut buffer = vec![0; 64 * 1024];
    while let Ok(read) = source.read(&mut buffer) {
        if read == 0 {
            break;
        }
        *last_output.lock() = Instant::now();
        let _ = sink.write_all(&buffer[..read]);
        let _ = sink.flush();
        tail.feed(&buffer[..read]);
    }
    let _ = done.send(());
}

/// The first SIGTERM/SIGINT: dump threads (SIGTERM only), then forward the
/// signal to the test's process group.
struct Termination {
    started: Option<Instant>,
    idle: bool,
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
        }
        self.started = Some(Instant::now());
        test_child::signal_group(pid, signal);
    }

    fn remaining(&self, grace: Duration) -> Option<Duration> {
        self.started
            .map(|started| grace.saturating_sub(started.elapsed()))
    }
}

fn acquire_daemon_capacity() -> Result<Option<soldr_cli::daemon::client::ResidentCapacityLease>, ()>
{
    use soldr_platform::wait::{recv_for, WaitError};

    if !soldr_core::core::flag(soldr_core::core::lint_priority::NEXTEST_DAEMON_ADMISSION_ENV) {
        return Ok(None);
    }
    let (send, receive) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = send.send(soldr_cli::acquire_nextest_test_capacity());
    });
    loop {
        if test_child::received_termination().is_some() {
            // Exiting also closes the worker's control connection if still queued.
            return Err(());
        }
        match recv_for(&receive, Duration::from_millis(25)) {
            Ok(Ok(lease)) => return Ok(lease),
            Ok(Err(error)) => {
                write_stderr(&format!(
                    "nextest: could not reserve daemon test capacity: {error}\n"
                ));
                return Ok(None);
            }
            Err(WaitError::TimedOut(_)) => {}
            Err(WaitError::Disconnected) => {
                write_stderr("nextest: daemon capacity worker disconnected\n");
                return Ok(None);
            }
        }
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
    let mut child_command = Command::new(program);
    child_command
        .args(args)
        .env_remove_key(EnvKey::SoldrNextestOutputIdleSecs)
        .env_remove_key(EnvKey::SoldrNextestDaemonAdmission)
        .env_remove_key(EnvKey::SoldrNextestStageCapacityRoot);
    for name in CONTROL_ENVS.iter().chain([&NATIVE_WRAPPER_ENV]) {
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
    let _daemon_capacity = match acquire_daemon_capacity() {
        Ok(lease) if test_child::received_termination().is_none() => lease,
        _ => {
            remove_private_dir(&private);
            return guard.finish(1, true);
        }
    };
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
            remove_private_dir(&private);
            return guard.spawn_failed(&error);
        }
    };
    let pid = child.id();
    guard.after_spawn(pid);

    let last_output = Arc::new(Mutex::new(Instant::now()));
    let (done_tx, done_rx) = mpsc::channel();
    let mut pumps = 0;
    if let Some(stdout) = child.stdout.take() {
        let (tail, done) = (guard.stdout_tail.clone(), done_tx.clone());
        let activity = Arc::clone(&last_output);
        std::thread::spawn(move || pump(stdout, std::io::stdout(), tail, done, activity));
        pumps += 1;
    }
    if let Some(stderr) = child.stderr.take() {
        let (tail, done) = (guard.stderr_tail.clone(), done_tx.clone());
        let activity = Arc::clone(&last_output);
        std::thread::spawn(move || pump(stderr, std::io::stderr(), tail, done, activity));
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
    };
    let mut forced = false;
    let mut returncode = None;
    loop {
        termination.poll(pid, &last_output, idle_limit);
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
            Ok(()) => pumps -= 1,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    if termination.started.is_some() {
        let deadline = Instant::now() + Duration::from_secs(2);
        while pumps > 0 {
            match done_rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(()) => pumps -= 1,
                Err(_) => break,
            }
        }
        write_stderr(if pumps > 0 {
            "=== nextest timeout: output drain incomplete after SIGKILL ===\n"
        } else {
            "=== nextest timeout: stdout/stderr drained ===\n"
        });
    }
    remove_private_dir(&private);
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
