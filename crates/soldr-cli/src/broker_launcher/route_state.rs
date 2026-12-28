//! Typed per-route launch state machine for `SoldrBackendLauncher` (soldr#5753).

use std::collections::HashMap;
use std::path::PathBuf;

use super::image_source::FileFingerprint;
use super::LauncherProgress;

/// Typed broker route identifier (`.servicedef.v2` `service_name`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct RouteName(String);

impl RouteName {
    pub(crate) fn new(name: impl Into<String>) -> Self {
        Self(name.into())
    }
}

impl std::borrow::Borrow<str> for RouteName {
    fn borrow(&self) -> &str {
        &self.0
    }
}

/// Mutually exclusive per-route launch lifecycle state.
#[derive(Debug, Clone, Default)]
pub(crate) enum RouteLaunchState {
    #[default]
    Idle,
    Launching {
        progress: LauncherProgress,
        child_pid: Option<u32>,
    },
    Failed {
        error: String,
    },
}

pub(super) struct PlacedImage {
    pub(super) path: PathBuf,
    pub(super) placed_fingerprint: FileFingerprint,
}

/// Consolidated per-route state owned by `SoldrBackendLauncher` (replacing five
/// separate per-route maps).
#[derive(Default)]
pub(crate) struct RouteEntry {
    pub(super) deadline: Option<std::time::Instant>,
    pub(super) launch: RouteLaunchState,
    /// Verified placed daemon images keyed by expected `image_hash`.
    pub(super) placed_images: HashMap<String, PlacedImage>,
    /// Per-`image_hash` placement locks (soldr#4519 P1.2): raw `std::sync::Mutex`
    /// so slow hashing/copying neither trips the short critical-section watchdog
    /// (soldr#3836) nor blocks unrelated routes.
    pub(super) placement_locks: HashMap<String, std::sync::Arc<std::sync::Mutex<()>>>,
}

impl RouteEntry {
    pub(crate) fn note_deadline(&mut self, deadline: std::time::Instant) {
        self.deadline = Some(self.deadline.map_or(deadline, |cur| cur.max(deadline)));
    }

    pub(crate) fn note_progress(&mut self, progress: LauncherProgress) {
        let child_pid = match &self.launch {
            RouteLaunchState::Launching { child_pid, .. } => *child_pid,
            RouteLaunchState::Idle | RouteLaunchState::Failed { .. } => None,
        };
        self.launch = RouteLaunchState::Launching {
            progress,
            child_pid,
        };
    }

    pub(crate) fn note_spawned(&mut self, pid: u32) {
        if let RouteLaunchState::Launching { child_pid, .. } = &mut self.launch {
            *child_pid = Some(pid);
        }
    }

    pub(crate) fn finish_launch(&mut self, outcome: Result<(), String>) {
        self.launch = match outcome {
            Ok(()) => RouteLaunchState::Idle,
            Err(error) => RouteLaunchState::Failed { error },
        };
    }

    #[cfg(test)]
    pub(crate) fn launch_state(&self) -> &RouteLaunchState {
        &self.launch
    }
}
