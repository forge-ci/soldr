//! History of one process's resources, and the thread that records it.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use super::report::{judge, ResourceReport, ResourceTrend};
use super::{ClosedPeerSocket, PeerState, Reading, ResourceSnapshot};

/// Following suspects costs memory, so their number is bounded. A caller may
/// act when leaks reach a share of the handle limit, so the bound must not be
/// below any such share: this is a quarter of the usual maximum, 1,048,576.
const MAX_SUSPECTS: usize = 1 << 18;

/// How to judge a process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WatchPolicy {
    /// Time between samples.
    pub interval: Duration,
    /// Samples to keep. Memory use is fixed by this.
    pub history: usize,
    /// How long a handle must look leaked before it counts. Choose more than
    /// the longest time a healthy owner takes to notice a close.
    pub persist_for: Duration,
    /// What an operator should run when the verdict is not `ok`.
    pub next_command: String,
    /// What [`Activity::active_work`] counts, in the plural. Name it exactly:
    /// open connections include the leaked ones, active requests do not.
    pub work_name: String,
}

impl WatchPolicy {
    /// One hour of history in 10 s steps; a leak is called after two minutes.
    pub fn new(next_command: impl Into<String>) -> Self {
        Self {
            interval: Duration::from_secs(10),
            history: 360,
            persist_for: Duration::from_secs(120),
            next_command: next_command.into(),
            work_name: "active requests".to_owned(),
        }
    }
}

/// What the process is doing, which only the process itself knows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Activity {
    /// Requests or jobs in progress. Handles that grow with it are not leaks.
    pub active_work: u64,
    /// Connections that are open but still wait for their first request, by an
    /// identity that is never reused. The host cannot see these: if the other
    /// end is leaked too, the socket looks healthy.
    pub waiting_connections: Vec<u64>,
}

/// One kept sample.
#[derive(Clone, Copy, Debug)]
pub(super) struct Sample {
    pub(super) at: Instant,
    pub(super) handles: Option<u64>,
    pub(super) threads: Option<u64>,
    pub(super) resident_bytes: Option<u64>,
    pub(super) active_work: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Suspect {
    Socket(ClosedPeerSocket),
    Waiting(u64),
}

/// How many handles look leaked now, and how many have for long enough.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Suspects {
    pub(super) now: u64,
    pub(super) lasting: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct SuspectCounts {
    pub(super) closed: Suspects,
    pub(super) half_closed: Suspects,
    pub(super) waiting: Suspects,
}

/// The history of one process. [`ResourceSampler`] keeps one on a thread; a
/// service with its own timer can call [`ResourceWatch::observe`] instead.
#[derive(Debug)]
pub struct ResourceWatch {
    policy: WatchPolicy,
    samples: VecDeque<Sample>,
    baseline: Option<Sample>,
    peak_handles: Option<u64>,
    first_seen: HashMap<Suspect, Instant>,
}

impl ResourceWatch {
    /// Start with no history.
    pub fn new(policy: WatchPolicy) -> Self {
        Self {
            policy,
            samples: VecDeque::new(),
            baseline: None,
            peak_handles: None,
            first_seen: HashMap::new(),
        }
    }

    /// Record one reading and judge it against the history.
    ///
    /// Readings closer together than half the interval are judged but not
    /// kept, so frequent queries cannot push the history out.
    pub fn observe(
        &mut self,
        now: Instant,
        snapshot: ResourceSnapshot,
        activity: &Activity,
    ) -> ResourceReport {
        self.follow_suspects(now, &snapshot, activity);
        let sample = Sample {
            at: now,
            handles: snapshot.open_handles.value(),
            threads: snapshot.threads.value(),
            resident_bytes: snapshot.resident_bytes.value(),
            active_work: activity.active_work,
        };
        self.peak_handles = self.peak_handles.max(sample.handles);
        let baseline = *self.baseline.get_or_insert(sample);
        let due = self
            .samples
            .back()
            .is_none_or(|last| now.saturating_duration_since(last.at) >= self.policy.interval / 2);
        if due {
            while self.samples.len() >= self.policy.history.max(1) {
                self.samples.pop_front();
            }
            self.samples.push_back(sample);
        }
        let trend = ResourceTrend::new(&self.samples, baseline, sample, self.peak_handles);
        let counts = self.count_suspects(now);
        judge(
            &self.policy,
            snapshot,
            trend,
            counts,
            activity.active_work,
            &self.samples,
        )
    }

    fn follow_suspects(&mut self, now: Instant, snapshot: &ResourceSnapshot, activity: &Activity) {
        let sockets = match &snapshot.closed_peers {
            Reading::Value(sockets) => sockets.as_slice(),
            Reading::Unsupported | Reading::Unavailable => &[],
        };
        self.first_seen = sockets
            .iter()
            .copied()
            .map(Suspect::Socket)
            .chain(
                activity
                    .waiting_connections
                    .iter()
                    .copied()
                    .map(Suspect::Waiting),
            )
            .take(MAX_SUSPECTS)
            .map(|suspect| {
                let since = self.first_seen.get(&suspect).copied().unwrap_or(now);
                (suspect, since)
            })
            .collect();
    }

    fn count_suspects(&self, now: Instant) -> SuspectCounts {
        let mut counts = SuspectCounts::default();
        for (suspect, since) in &self.first_seen {
            let kind = match suspect {
                Suspect::Socket(socket) => match socket.state {
                    PeerState::Closed => &mut counts.closed,
                    PeerState::HalfClosed => &mut counts.half_closed,
                },
                Suspect::Waiting(_) => &mut counts.waiting,
            };
            kind.now += 1;
            if now.saturating_duration_since(*since) >= self.policy.persist_for {
                kind.lasting += 1;
            }
        }
        counts
    }
}

struct Shared {
    watch: Mutex<ResourceWatch>,
    activity: Box<dyn Fn() -> Activity + Send + Sync>,
}

impl Shared {
    fn observe(&self) -> io::Result<ResourceReport> {
        let snapshot = super::current()?;
        let activity = (self.activity)();
        Ok(self.watch().observe(Instant::now(), snapshot, &activity))
    }

    fn watch(&self) -> MutexGuard<'_, ResourceWatch> {
        // The history stays usable: every update replaces whole values.
        self.watch.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Records this process's resources until it is dropped.
pub struct ResourceSampler {
    shared: Arc<Shared>,
    stop: Option<mpsc::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl std::fmt::Debug for ResourceSampler {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ResourceSampler")
            .finish_non_exhaustive()
    }
}

impl ResourceSampler {
    /// Start one sampling thread. `activity` is called for every sample and
    /// every report; it must not block.
    ///
    /// # Errors
    /// Reports a thread that could not be started.
    pub fn start(
        policy: WatchPolicy,
        activity: impl Fn() -> Activity + Send + Sync + 'static,
    ) -> io::Result<Self> {
        let interval = policy.interval.max(Duration::from_millis(1));
        let shared = Arc::new(Shared {
            watch: Mutex::new(ResourceWatch::new(policy)),
            activity: Box::new(activity),
        });
        let (stop, stopped) = mpsc::channel::<()>();
        let sampled = Arc::clone(&shared);
        let thread = std::thread::Builder::new()
            .name("resource-watch".into())
            .spawn(move || loop {
                // A failed reading leaves a gap. `report` returns the error.
                let _ = sampled.observe();
                if stopped.recv_timeout(interval) != Err(RecvTimeoutError::Timeout) {
                    return;
                }
            })?;
        Ok(Self {
            shared,
            stop: Some(stop),
            thread: Some(thread),
        })
    }

    /// Read the process now and judge it against the history. Blocking: it
    /// looks at every open handle.
    ///
    /// # Errors
    /// Reports a process that could not be read.
    pub fn report(&self) -> io::Result<ResourceReport> {
        self.shared.observe()
    }
}

impl Drop for ResourceSampler {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
#[path = "watch_tests.rs"]
mod tests;
