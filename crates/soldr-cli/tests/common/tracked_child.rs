//! Spawned fixture child with enforceable deadlines on every OS (soldr#3128,
//! soldr#3197).
//!
//! Avoids three pipe/teardown deadlocks in `Child::kill()` + `wait_with_output()`:
//! 1. **Tree termination:** `Child::kill` kills one PID while descendants hold
//!    inherited stdio pipes. Timeouts call
//!    [`soldr_platform::process::terminate::terminate_tree`] (leaves-first on
//!    Windows; process-group signal on Unix via `configure_process_group`).
//!    Fixtures running `soldr cargo ...` should set
//!    `SOLDR_INTERNAL_INHERIT_PROCESS_GROUP=1` so cargo stays in that group.
//! 2. **Bounded drain:** background threads drain pipes into shared buffers so
//!    a lingering descendant cannot hang EOF.
//! 3. **Drain from spawn:** reading starts immediately so output past the OS
//!    pipe buffer (64 KB on Linux) cannot deadlock `write(2)` before exit;
//!    enforced by `guards/piped_child_drain_lint.rs`.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How long to keep waiting for the drain threads to see EOF after the child
/// (or its tree) is gone. Only a survivor still holding a write handle can
/// exceed this, which is exactly the condition being bounded -- so expiring
/// here is reported, not waited out.
const PIPE_DRAIN_GRACE: Duration = Duration::from_secs(5);

/// How long to wait for the direct child to be reapable after the tree kill.
const TREE_KILL_REAP_BUDGET: Duration = Duration::from_secs(10);

/// One pipe being drained by a background thread into a shared buffer.
struct DrainedPipe {
    buf: Arc<Mutex<Vec<u8>>>,
    done: Arc<AtomicBool>,
}

impl DrainedPipe {
    fn spawn<R: Read + Send + 'static>(mut reader: R) -> Self {
        let buf = Arc::new(Mutex::new(Vec::new()));
        let done = Arc::new(AtomicBool::new(false));
        let sink = Arc::clone(&buf);
        let finished = Arc::clone(&done);
        std::thread::spawn(move || {
            let mut chunk = [0u8; 8192];
            loop {
                match reader.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => {
                        let mut guard = sink.lock().unwrap_or_else(|e| e.into_inner());
                        guard.extend_from_slice(&chunk[..read]);
                    }
                }
            }
            finished.store(true, Ordering::Release);
        });
        Self { buf, done }
    }

    fn finished(&self) -> bool {
        self.done.load(Ordering::Acquire)
    }

    /// Copy out what has arrived so far. Never blocks on the child.
    fn snapshot(&self) -> Vec<u8> {
        self.buf.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

/// What a tracked child produced, and how it ended.
pub(crate) struct TrackedOutput {
    /// `None` only when the direct child could not be reaped even after the
    /// tree kill -- itself a finding worth printing.
    pub status: Option<ExitStatus>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    /// The deadline expired and the tree was terminated.
    pub timed_out: bool,
    /// Human-readable outcome of the tree kill, present iff `timed_out`.
    /// Distinguishes "the whole tree was killed" from "only the root was" --
    /// soldr#2605's weaker outcome, which must not read as a clean kill.
    pub tree_kill: Option<&'static str>,
    /// Whether both drains reached EOF within [`PIPE_DRAIN_GRACE`]. `false`
    /// means a descendant still holds a pipe write handle, so the captured
    /// output below is a partial snapshot.
    pub pipes_closed: bool,
}

impl TrackedOutput {
    pub(crate) fn stdout_lossy(&self) -> std::borrow::Cow<'_, str> {
        String::from_utf8_lossy(&self.stdout)
    }

    pub(crate) fn stderr_lossy(&self) -> std::borrow::Cow<'_, str> {
        String::from_utf8_lossy(&self.stderr)
    }

    /// A one-line description of how the wait ended, for panic messages.
    pub(crate) fn disposition(&self) -> String {
        let status = match self.status {
            Some(status) => format!("{status}"),
            None => "not reapable".to_string(),
        };
        format!(
            "timed_out={} status={status} tree_kill={} pipes_closed={}",
            self.timed_out,
            self.tree_kill.unwrap_or("n/a"),
            self.pipes_closed,
        )
    }

    /// The `std::process::Output` shape callers already assert on. Only valid
    /// where a status exists; a timed-out child has no meaningful exit code.
    pub(crate) fn into_output(self) -> std::process::Output {
        std::process::Output {
            status: self.status.expect("tracked child must have been reaped"),
            stdout: self.stdout,
            stderr: self.stderr,
        }
    }
}

/// A spawned child with both pipes already draining.
pub(crate) struct TrackedChild {
    child: Child,
    stdout: DrainedPipe,
    stderr: DrainedPipe,
}

/// Spawn `command` with piped stdio, both pipes draining from the first
/// instant, and (on Unix) its own process group so the deadline path can
/// signal the whole tree.
///
/// The caller keeps ownership of every other `Command` setting; only stdio and
/// the process group are imposed here.
pub(crate) fn spawn_tracked(command: &mut Command) -> std::io::Result<TrackedChild> {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    soldr_platform::process::command::configure_process_group(command);
    let mut child = super::spawn_staged(command)?;
    let stdout = DrainedPipe::spawn(child.stdout.take().expect("piped stdout"));
    let stderr = DrainedPipe::spawn(child.stderr.take().expect("piped stderr"));
    Ok(TrackedChild {
        child,
        stdout,
        stderr,
    })
}

impl TrackedChild {
    pub(crate) fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Reap the direct child if it has exited, without blocking. Safe to poll:
    /// both pipes are already draining, so the child can never be parked on a
    /// full pipe while the caller waits for it.
    pub(crate) fn try_status(&mut self) -> Option<ExitStatus> {
        self.child.try_wait().ok().flatten()
    }

    /// Wait up to `timeout` for the direct child only, leaving it running if it
    /// has not exited. For callers that time the exit itself -- the snapshot in
    /// [`Self::wait_bounded`] would add the drain grace to the measurement --
    /// or that must keep the handle. Finish with `wait_bounded`.
    pub(crate) fn wait_for_exit(&mut self, timeout: Duration) -> Option<ExitStatus> {
        soldr_platform::wait::try_wait_for(&mut self.child, timeout)
            .ok()
            .flatten()
    }

    /// Poll the drained stdout until it contains `needle`. Returns `false` at
    /// `deadline`, or once the child has exited without printing it. The pipes
    /// keep draining afterwards, unlike a reader thread that stops at the match.
    /// [`Self::wait_for_stdout`] for stderr.
    pub(crate) fn wait_for_stderr(&mut self, needle: &str, deadline: Instant) -> bool {
        loop {
            if String::from_utf8_lossy(&self.stderr.snapshot()).contains(needle) {
                return true;
            }
            if self.try_status().is_some() || Instant::now() >= deadline {
                // One last look: the drain may still have been behind the exit.
                self.await_pipes(Duration::from_secs(1));
                return String::from_utf8_lossy(&self.stderr.snapshot()).contains(needle);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// SIGKILL (or its platform equivalent) and reap.
    pub(crate) fn kill_now(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    pub(crate) fn wait_for_stdout(&mut self, needle: &str, deadline: Instant) -> bool {
        loop {
            if String::from_utf8_lossy(&self.stdout.snapshot()).contains(needle) {
                return true;
            }
            if self.try_status().is_some() {
                self.await_pipes(PIPE_DRAIN_GRACE);
                return String::from_utf8_lossy(&self.stdout.snapshot()).contains(needle);
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// The socket a `soldr broker serve` child bound, read from its own output.
    /// Under a long home it binds a short fallback, not `~/.soldr/broker`.
    pub(crate) fn wait_for_broker_socket(&mut self, deadline: Instant) -> Option<PathBuf> {
        if !self.wait_for_stdout(" (admin+hello+session)", deadline) {
            return None;
        }
        let stdout = String::from_utf8_lossy(&self.stdout.snapshot()).into_owned();
        let (_, bound) = stdout.split_once("stable endpoint bound at ")?;
        let (socket, _) = bound.split_once(" (admin+hello+session)")?;
        Some(PathBuf::from(socket))
    }

    /// Wait up to `timeout` for the child, then return regardless.
    ///
    /// This call is bounded by construction: at worst it costs
    /// `timeout + TREE_KILL_REAP_BUDGET + PIPE_DRAIN_GRACE`, whatever any
    /// descendant does. That property is the whole point -- the caller's
    /// diagnostic panic has to be reachable.
    pub(crate) fn wait_bounded(mut self, timeout: Duration) -> TrackedOutput {
        let settled = soldr_platform::wait::try_wait_for(&mut self.child, timeout)
            .expect("wait for tracked child");
        self.finish(settled)
    }

    /// [`Self::wait_bounded`] for a child that announces the event under test
    /// by writing `marker`: the run then has `after_event` to exit, however
    /// long it took to get there (a loaded host stretches the build before the
    /// event, not the behaviour under test). `ceiling` only stops a run that
    /// never reaches the event.
    pub(crate) fn wait_bounded_after_marker(
        mut self,
        marker: &Path,
        after_event: Duration,
        ceiling: Duration,
    ) -> TrackedOutput {
        let started = Instant::now();
        let mut observed_at = None;
        let settled = loop {
            let settled =
                soldr_platform::wait::try_wait_for(&mut self.child, Duration::from_millis(100))
                    .expect("wait for tracked child");
            if settled.is_some() {
                break settled;
            }
            if observed_at.is_none() && marker.exists() {
                // Switch clocks once, even if the marker later disappears.
                observed_at = Some(Instant::now());
                eprintln!("event reached after {:?}", started.elapsed());
            }
            let (start, budget) = match observed_at {
                Some(event) => (event, after_event),
                None => (started, ceiling),
            };
            if start.elapsed() >= budget {
                break None;
            }
        };
        self.finish(settled)
    }

    /// Collect a settled child, or kill the tree of one that did not settle.
    fn finish(mut self, settled: Option<ExitStatus>) -> TrackedOutput {
        if let Some(status) = settled {
            let pipes_closed = self.await_pipes(PIPE_DRAIN_GRACE);
            return TrackedOutput {
                status: Some(status),
                stdout: self.stdout.snapshot(),
                stderr: self.stderr.snapshot(),
                timed_out: false,
                tree_kill: None,
                pipes_closed,
            };
        }

        let tree_kill = match soldr_platform::process::terminate::terminate_tree(&mut self.child) {
            Ok(soldr_platform::process::terminate::TreeKill::TreeKilled) => "tree killed",
            Ok(soldr_platform::process::terminate::TreeKill::ProcessKilled) => {
                "root killed (descendants may have survived)"
            }
            Err(_) => "tree kill failed",
        };
        let status = soldr_platform::wait::try_wait_for(&mut self.child, TREE_KILL_REAP_BUDGET)
            .ok()
            .flatten();
        let pipes_closed = self.await_pipes(PIPE_DRAIN_GRACE);
        TrackedOutput {
            status,
            stdout: self.stdout.snapshot(),
            stderr: self.stderr.snapshot(),
            timed_out: true,
            tree_kill: Some(tree_kill),
            pipes_closed,
        }
    }

    /// Give both drains up to `grace` to reach EOF so the snapshot below is
    /// complete when nothing survives. Returns whether both closed.
    fn await_pipes(&self, grace: Duration) -> bool {
        let deadline = Instant::now() + grace;
        loop {
            if self.stdout.finished() && self.stderr.finished() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}
