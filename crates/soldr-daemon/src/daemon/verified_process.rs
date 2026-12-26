//! Verified daemon process identity, generation slots, and lock probe outcomes
//! (soldr#5134).
//!
//! Previously five distinct PID verification levels all returned bare
//! `Option<u32>`, `GenerationOwner` conflated disk-recorded and live-checked
//! claims using `"legacy"` as a magic string, and `terminate_pid` accepted any
//! raw `u32`. This module separates unverified on-disk claims from verified
//! kill-authorized daemon handles at the type level.

use std::fmt;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};

use crate::platform::process::inspect::ProcessHolder;

/// Non-zero OS process identifier (soldr#5134).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ProcessId(NonZeroU32);

impl ProcessId {
    /// Construct from a raw `u32`, returning `None` for `0`.
    #[must_use]
    pub fn try_from_raw(raw: u32) -> Option<Self> {
        NonZeroU32::new(raw).map(Self)
    }

    /// Current process identifier.
    #[must_use]
    pub fn current() -> Self {
        // OS PID of a running process is always non-zero; fall back to 1 only
        // as an unreachable type-level witness without panicking.
        Self(NonZeroU32::new(std::process::id()).unwrap_or(NonZeroU32::MIN))
    }

    /// Underlying raw `u32` PID.
    #[must_use]
    pub fn get(self) -> u32 {
        self.0.get()
    }
}

impl fmt::Display for ProcessId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0.get())
    }
}

/// Non-empty executable path recorded on a daemon claim (soldr#5134).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ExecutablePath(PathBuf);

impl ExecutablePath {
    /// Construct from a [`PathBuf`], returning `None` if empty.
    #[must_use]
    pub fn try_new(path: PathBuf) -> Option<Self> {
        if path.as_os_str().is_empty() {
            None
        } else {
            Some(Self(path))
        }
    }

    #[must_use]
    pub fn as_path(&self) -> &Path {
        &self.0
    }

    #[must_use]
    pub fn into_path_buf(self) -> PathBuf {
        self.0
    }

    #[must_use]
    pub fn display(&self) -> std::path::Display<'_> {
        self.0.display()
    }
}

impl AsRef<Path> for ExecutablePath {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

/// Generation slot under `<root>/cache/soldr-daemon/` (soldr#5134).
///
/// Replaces the magic `"legacy"` string previously stored in
/// `GenerationOwner::generation`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum GenerationSlot {
    /// Pre-soldr#3374 version-independent root slot.
    Legacy,
    /// Per-generation broker service slot under `generations/<service>/`.
    Keyed(String),
}

impl GenerationSlot {
    /// Parse a directory/slot name (`"legacy"` -> [`Self::Legacy`], any other
    /// non-empty name -> [`Self::Keyed`]).
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        if raw.is_empty() {
            return None;
        }
        if raw == "legacy" {
            Some(Self::Legacy)
        } else {
            Some(Self::Keyed(raw.to_owned()))
        }
    }

    /// Construct a keyed broker service slot, rejecting empty strings and the
    /// reserved `"legacy"` name.
    #[must_use]
    pub fn keyed(service: impl Into<String>) -> Option<Self> {
        let s = service.into();
        if s.is_empty() || s == "legacy" {
            None
        } else {
            Some(Self::Keyed(s))
        }
    }

    #[must_use]
    pub fn is_legacy(&self) -> bool {
        matches!(self, Self::Legacy)
    }

    /// Broker service name for keyed slots; `None` for [`Self::Legacy`].
    #[must_use]
    pub fn service_name(&self) -> Option<&str> {
        match self {
            Self::Legacy => None,
            Self::Keyed(name) => Some(name.as_str()),
        }
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Legacy => "legacy",
            Self::Keyed(name) => name.as_str(),
        }
    }
}

impl fmt::Display for GenerationSlot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Provenance of an on-disk daemon claim record (soldr#5134).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ClaimSource {
    /// Authenticated/versioned broker route claim (`broker-route-claim.pb`).
    RouteClaim,
    /// Legacy PID file (`daemon.pid`): discovery-only, NEVER kill-authorized.
    LegacyPidFile,
}

/// Unverified daemon owner record read from disk (soldr#5134).
///
/// Must be promoted via [`Self::verify_killable`] before any termination
/// signal may be sent. Passing an [`UnverifiedClaimOwner`] or raw `u32` to
/// [`crate::daemon::lifecycle::terminate_verified_daemon`] fails to compile:
///
/// Enforced by `soldr-daemon/tests/daemon_integration/compile_boundaries.rs`.
///
/// ```compile_fail
/// use soldr_daemon::daemon::lifecycle::terminate_verified_daemon;
/// terminate_verified_daemon(12345_u32, None);
/// ```
///
/// ```compile_fail
/// use soldr_daemon::daemon::lifecycle::terminate_verified_daemon;
/// use soldr_daemon::daemon::verified_process::UnverifiedClaimOwner;
/// fn bad(claim: UnverifiedClaimOwner) {
///     terminate_verified_daemon(claim, None);
/// }
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnverifiedClaimOwner {
    slot: GenerationSlot,
    pid: ProcessId,
    exe: ExecutablePath,
    source: ClaimSource,
}

impl UnverifiedClaimOwner {
    /// Construct an unverified claim read from an authenticated/versioned
    /// `broker-route-claim.pb` file (soldr#5134).
    #[must_use]
    pub(crate) fn from_route_claim(
        slot: GenerationSlot,
        pid: ProcessId,
        exe: ExecutablePath,
    ) -> Self {
        Self {
            slot,
            pid,
            exe,
            source: ClaimSource::RouteClaim,
        }
    }

    /// Construct an unverified claim read from a legacy `daemon.pid` file
    /// (discovery-only; [`Self::verify_killable`] always rejects it).
    #[must_use]
    pub(crate) fn from_legacy_pid_file(pid: ProcessId, exe: ExecutablePath) -> Self {
        Self {
            slot: GenerationSlot::Legacy,
            pid,
            exe,
            source: ClaimSource::LegacyPidFile,
        }
    }

    #[must_use]
    pub fn slot(&self) -> &GenerationSlot {
        &self.slot
    }

    #[must_use]
    pub fn pid(&self) -> ProcessId {
        self.pid
    }

    #[must_use]
    pub fn exe(&self) -> &ExecutablePath {
        &self.exe
    }

    #[must_use]
    pub fn source(&self) -> ClaimSource {
        self.source
    }

    /// Verify that this claim authorizes signaling its PID.
    ///
    /// Returns `None` if:
    /// - `self.source` is [`ClaimSource::LegacyPidFile`] (legacy PID files have
    ///   no nonce or boot identity and are strictly discovery-only),
    /// - `self.pid` is the current process,
    /// - the process is not alive, or
    /// - the live executable stem is neither `soldr-daemon` nor `soldr`.
    #[must_use]
    pub fn verify_killable(&self) -> Option<VerifiedKillableDaemon> {
        self.verify_killable_with(crate::daemon::lifecycle::pid_is_soldr_daemon)
    }

    pub(crate) fn verify_killable_with(
        &self,
        is_soldr_daemon_pid: impl FnOnce(u32) -> bool,
    ) -> Option<VerifiedKillableDaemon> {
        if self.source != ClaimSource::RouteClaim {
            return None;
        }
        if self.pid == ProcessId::current() {
            return None;
        }
        if !is_soldr_daemon_pid(self.pid.get()) {
            return None;
        }
        Some(VerifiedKillableDaemon {
            pid: self.pid,
            exe: self.exe.clone(),
        })
    }
}

/// Kill-authorized daemon process handle (soldr#5134).
///
/// Private fields guarantee this token can ONLY be obtained through
/// [`UnverifiedClaimOwner::verify_killable`] (or a verified route-claim probe)
/// — never from a raw `u32` or a [`ClaimSource::LegacyPidFile`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedKillableDaemon {
    pid: ProcessId,
    exe: ExecutablePath,
}

impl VerifiedKillableDaemon {
    #[must_use]
    pub fn pid(&self) -> ProcessId {
        self.pid
    }

    #[must_use]
    pub fn raw_pid(&self) -> u32 {
        self.pid.get()
    }

    #[must_use]
    pub fn exe(&self) -> &ExecutablePath {
        &self.exe
    }
}

/// Identified holder of `root-owner.lock` during a lock contention probe
/// (soldr#5006, soldr#5127, soldr#5134).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HolderIdentity {
    /// One or more live OS processes holding an open file description on
    /// `root-owner.lock`.
    OsHolders(Vec<ProcessHolder>),
    /// Live daemon generation recorded under `soldr-daemon/`.
    RecordedOwner(crate::daemon::other_generations::GenerationOwner),
}

/// Explicit outcome of probing who holds `root-owner.lock` (soldr#5006,
/// soldr#5127, soldr#5134).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LockState {
    /// Lock is held by an identified process or generation owner.
    Held(HolderIdentity),
    /// Lock was released before or during the holder probe.
    ReleasedDuringProbe,
    /// Lock remained held, but neither OS inspection nor route claims could
    /// attribute the holder.
    HeldUnidentified,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_pid_file_claim_is_never_killable_even_when_pid_matches_daemon_stem() {
        let claim = UnverifiedClaimOwner::from_legacy_pid_file(
            ProcessId::try_from_raw(999_999).expect("non-zero"),
            ExecutablePath::try_new(PathBuf::from("/opt/bin/soldr-daemon")).expect("non-empty"),
        );
        assert_eq!(claim.source(), ClaimSource::LegacyPidFile);
        assert_eq!(
            claim.verify_killable_with(|_| true),
            None,
            "LegacyPidFile must never verify as killable even for a live matching PID"
        );
    }

    #[test]
    fn route_claim_rejects_self_pid_and_accepts_verified_remote_daemon() {
        let self_claim = UnverifiedClaimOwner::from_route_claim(
            GenerationSlot::keyed("soldr-daemon-abc").expect("keyed"),
            ProcessId::current(),
            ExecutablePath::try_new(PathBuf::from("/opt/bin/soldr-daemon")).expect("non-empty"),
        );
        assert_eq!(
            self_claim.verify_killable_with(|_| true),
            None,
            "current process PID must never verify as killable"
        );

        let foreign_pid = std::process::id().wrapping_add(1).max(1);
        let remote_claim = UnverifiedClaimOwner::from_route_claim(
            GenerationSlot::keyed("soldr-daemon-abc").expect("keyed"),
            ProcessId::try_from_raw(foreign_pid).expect("non-zero"),
            ExecutablePath::try_new(PathBuf::from("/opt/bin/soldr-daemon")).expect("non-empty"),
        );
        let verified = remote_claim
            .verify_killable_with(|_| true)
            .expect("verified route claim must succeed");
        assert_eq!(verified.raw_pid(), foreign_pid);
        assert_eq!(verified.exe().as_path(), Path::new("/opt/bin/soldr-daemon"));
    }

    #[test]
    fn generation_slot_parses_legacy_and_keyed_and_rejects_empty() {
        assert_eq!(GenerationSlot::parse(""), None);
        assert_eq!(
            GenerationSlot::parse("legacy"),
            Some(GenerationSlot::Legacy)
        );
        assert!(GenerationSlot::Legacy.is_legacy());
        assert_eq!(GenerationSlot::Legacy.service_name(), None);
        assert_eq!(GenerationSlot::keyed("legacy"), None);
        assert_eq!(GenerationSlot::keyed(""), None);
        let keyed = GenerationSlot::keyed("soldr-daemon-abc").expect("keyed");
        assert!(!keyed.is_legacy());
        assert_eq!(keyed.service_name(), Some("soldr-daemon-abc"));
    }
}
