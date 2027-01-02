//! What a process holds right now: handles, threads, memory and CPU.
//!
//! One [`snapshot`] answers "is this process running out of something". A
//! [`ResourceSampler`] adds history, so that one later query also answers "is
//! it getting worse", and names a leak while it is still harmless.
//!
//! A value the host cannot give is [`Reading::Unsupported`], never zero: zero
//! leaked sockets and "cannot see leaked sockets" call for different responses.

use std::io;
use std::time::{Duration, SystemTime};

mod report;
mod watch;

pub use report::{ResourceReport, ResourceTrend, Verdict};
pub use watch::{Activity, ResourceSampler, ResourceWatch, WatchPolicy};

/// One measured value, or why there is none.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reading<T> {
    /// What the host reported.
    Value(T),
    /// This host has no such value, or no way to read it for this process.
    Unsupported,
    /// The host has the value but refused it this time, for example because
    /// the process belongs to another user.
    Unavailable,
}

impl<T> Reading<T> {
    /// The value, if there is one.
    pub fn value(self) -> Option<T> {
        match self {
            Self::Value(value) => Some(value),
            Self::Unsupported | Self::Unavailable => None,
        }
    }

    /// Borrow the value.
    pub fn as_ref(&self) -> Reading<&T> {
        match self {
            Self::Value(value) => Reading::Value(value),
            Self::Unsupported => Reading::Unsupported,
            Self::Unavailable => Reading::Unavailable,
        }
    }

    /// Convert the value, keeping the reason when there is none.
    pub fn map<U>(self, convert: impl FnOnce(T) -> U) -> Reading<U> {
        match self {
            Self::Value(value) => Reading::Value(convert(value)),
            Self::Unsupported => Reading::Unsupported,
            Self::Unavailable => Reading::Unavailable,
        }
    }

    pub(crate) fn or_unavailable(value: Option<T>) -> Self {
        value.map_or(Self::Unavailable, Self::Value)
    }
}

/// How many handles a process may hold. `None` means no limit is set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HandleLimit {
    /// The limit in force.
    pub soft: Option<u64>,
    /// How far the process may raise it.
    pub hard: Option<u64>,
}

/// Open handles by kind.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HandleKinds {
    /// Sockets of any family.
    pub sockets: u64,
    /// Unnamed pipes.
    pub pipes: u64,
    /// Files, directories and devices.
    pub files: u64,
    /// Everything else, such as event queues and timers.
    pub other: u64,
}

/// How much of a connection the other end has closed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PeerState {
    /// Both directions are closed. Nothing can use this socket again.
    Closed,
    /// The peer sends nothing more, but may still read. A short-lived state in
    /// most protocols; TCP also shows it when the peer has closed completely.
    HalfClosed,
}

/// An open socket of this process whose other end has closed.
///
/// A healthy owner closes such a socket at once, so one that stays is leaked.
/// A socket that was never connected can look the same on some hosts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ClosedPeerSocket {
    /// The descriptor number.
    pub handle: u64,
    /// The host's identity of the socket, which tells a reused descriptor apart.
    pub object: u64,
    /// How much of the connection is closed.
    pub state: PeerState,
}

/// What one process held when it was read.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ResourceSnapshot {
    /// The process that was read.
    pub pid: u32,
    /// Handles of every kind.
    pub open_handles: Reading<u64>,
    /// The limit on `open_handles`. Windows has none to report.
    pub handle_limit: Reading<HandleLimit>,
    /// `open_handles` by kind.
    pub handle_kinds: Reading<HandleKinds>,
    /// Sockets whose peer closed. Only a process can see its own.
    pub closed_peers: Reading<Vec<ClosedPeerSocket>>,
    /// Live threads.
    pub threads: Reading<u64>,
    /// Resident memory in bytes.
    pub resident_bytes: Reading<u64>,
    /// The most resident memory the process has held, in bytes.
    pub peak_resident_bytes: Reading<u64>,
    /// User plus system time.
    pub cpu_time: Reading<Duration>,
    /// Context switches. For another Linux process, those of its live threads.
    pub context_switches: Reading<u64>,
    /// When the process started.
    pub started_at: Reading<SystemTime>,
}

impl ResourceSnapshot {
    /// Open handles as a percentage of the soft limit.
    pub fn handle_percent_used(&self) -> Reading<f64> {
        let open = match self.open_handles {
            Reading::Value(open) => open,
            Reading::Unsupported => return Reading::Unsupported,
            Reading::Unavailable => return Reading::Unavailable,
        };
        match self.handle_limit {
            Reading::Value(HandleLimit {
                soft: Some(soft), ..
            }) if soft > 0 => Reading::Value(open as f64 * 100.0 / soft as f64),
            Reading::Unavailable => Reading::Unavailable,
            Reading::Value(_) | Reading::Unsupported => Reading::Unsupported,
        }
    }
}

/// Read what `pid` holds. Values the caller may not see are
/// [`Reading::Unavailable`].
///
/// # Errors
/// Reports a process that does not exist or cannot be read at all.
pub fn snapshot(pid: u32) -> io::Result<ResourceSnapshot> {
    crate::process_resource_snapshot(pid)
}

/// Read what this process holds.
///
/// # Errors
/// Reports a host that refuses even this.
pub fn current() -> io::Result<ResourceSnapshot> {
    snapshot(std::process::id())
}
