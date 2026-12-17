//! Read claims from other generations for root-ownership conflicts,
//! maintenance, and diagnostics (soldr#3374/#3456/#4339).
//!
//! `root-owner.lock` is exclusive per `SOLDR_CACHE_DIR` across all
//! generations, while each generation keeps its own route claim under
//! `generations/<service>/`. When a second generation cannot acquire the
//! root lock, this module names the live holder and recovery steps.

use crate::core::SoldrPaths;
use crate::daemon::verified_process::{
    ClaimSource, ExecutablePath, GenerationSlot, HolderIdentity, LockState, ProcessId,
};
use std::path::PathBuf;

/// One daemon recorded under another generation's route claim (soldr#5134).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GenerationOwner {
    /// Typed generation slot (`Legacy` or `Keyed(<broker service name>)`).
    pub slot: GenerationSlot,
    pub pid: ProcessId,
    pub exe: ExecutablePath,
}

impl GenerationOwner {
    /// Display/wire representation of the slot (`"legacy"` or service name).
    #[must_use]
    pub fn generation(&self) -> &str {
        self.slot.as_str()
    }

    /// Broker service route name when this owner sits in a keyed slot (`None`
    /// for [`GenerationSlot::Legacy`]).
    #[must_use]
    pub fn service_name(&self) -> Option<&str> {
        self.slot.service_name()
    }
}

/// Every claim recorded under `soldr-daemon/generations/*` plus the legacy
/// slot, in a stable order. Unreadable or malformed claims are skipped: this
/// only feeds a diagnostic and must never fail the caller.
pub fn recorded_generation_owners(paths: &SoldrPaths) -> Vec<GenerationOwner> {
    let daemon_dir = crate::cache_lib::soldr_daemon_dir(paths);
    let claim_file = super::backend_handle_adoption::BROKER_ROUTE_CLAIM_FILE;
    let mut owners = Vec::new();
    let mut push = |slot: GenerationSlot, path: PathBuf| {
        if let Ok(Some(unverified)) =
            super::backend_handle_adoption::read_claim_owner_identity_at(&path, slot)
        {
            owners.push(GenerationOwner {
                slot: unverified.slot().clone(),
                pid: unverified.pid(),
                exe: unverified.exe().clone(),
            });
        }
    };
    push(GenerationSlot::Legacy, daemon_dir.join(claim_file));
    if let Ok(entries) = std::fs::read_dir(daemon_dir.join("generations")) {
        let mut dirs: Vec<_> = entries
            .filter_map(Result::ok)
            .filter(|entry| entry.path().is_dir())
            .collect();
        dirs.sort_by_key(|entry| entry.file_name());
        for entry in dirs {
            let raw = entry.file_name().to_string_lossy().into_owned();
            if let Some(slot) = GenerationSlot::keyed(raw) {
                push(slot, entry.path().join(claim_file));
            }
        }
    }
    owners
}

/// Check whether `pid` is currently alive (re-exported for cross-generation
/// root-ownership stop/wait paths, soldr#4757).
pub fn pid_is_alive(pid: u32) -> bool {
    crate::daemon::lifecycle::pid_is_alive(pid)
}

/// True when `owner`'s recorded PID is still alive AND — whenever the OS lets
/// us inspect that PID's executable image — still matches the recorded daemon
/// executable. When executable inspection is unavailable (e.g. a different UID
/// process reusing the PID), rejects claims whose recorded image path does not
/// even exist on disk (such as a cross-slot path baked into a read-only cache
/// layer).
pub(crate) fn owner_is_live(owner: &GenerationOwner) -> bool {
    owner_is_live_with(
        owner,
        pid_is_alive,
        crate::platform::process::inspect::executable_path,
    )
}

fn normalized_exe_path(path: &std::path::Path) -> PathBuf {
    let stripped = path
        .to_str()
        .and_then(|raw| raw.strip_suffix(" (deleted)"))
        .map(PathBuf::from);
    let candidate = stripped.as_deref().unwrap_or(path);
    std::fs::canonicalize(candidate).unwrap_or_else(|_| candidate.to_path_buf())
}

pub(crate) fn owner_is_live_with(
    owner: &GenerationOwner,
    is_alive: impl Fn(u32) -> bool,
    exe_path: impl Fn(u32) -> Option<PathBuf>,
) -> bool {
    if !is_alive(owner.pid.get()) {
        return false;
    }
    if let Some(actual) = exe_path(owner.pid.get()) {
        return normalized_exe_path(&actual) == normalized_exe_path(owner.exe.as_path());
    }
    owner.exe.as_path().exists()
}

/// Live generation owners currently recorded under `paths` (soldr#4757).
///
/// If `root-owner.lock` exists on disk and is unlocked, no live daemon owns
/// `paths.root` and every leftover route claim is stale.
pub fn live_generation_owners(paths: &SoldrPaths) -> Vec<GenerationOwner> {
    if matches!(
        crate::daemon::lifecycle::RootOwnershipGuard::lock_status(paths),
        crate::daemon::lifecycle::RootLockStatus::Unlocked
    ) {
        return Vec::new();
    }
    recorded_generation_owners(paths)
        .into_iter()
        .filter(owner_is_live)
        .collect()
}

/// Remove stale `broker-route-claim.pb` files from every generation other than
/// `own_generation` once the caller holds the exclusive `root-owner.lock`.
///
/// Because `root-owner.lock` is exclusive across all generations on a root,
/// any claim left behind under another generation (for example from a prior
/// container baked into a read-only cache layer or a crashed predecessor) is
/// guaranteed stale and would otherwise accumulate across cache generations.
pub(crate) fn prune_foreign_generation_claims(paths: &SoldrPaths, own_generation: Option<&str>) {
    let daemon_dir = crate::cache_lib::soldr_daemon_dir(paths);
    let claim_file = super::backend_handle_adoption::BROKER_ROUTE_CLAIM_FILE;
    if own_generation.is_some() {
        let _ = std::fs::remove_file(daemon_dir.join(claim_file));
    }
    let generations_dir = daemon_dir.join("generations");
    let Ok(entries) = std::fs::read_dir(&generations_dir) else {
        return;
    };
    for entry in entries.flatten() {
        if !entry.file_type().ok().is_some_and(|ft| ft.is_dir()) {
            continue;
        }
        let path = entry.path();
        let name = entry.file_name();
        if own_generation.is_some_and(|own| name == own) {
            continue;
        }
        let _ = std::fs::remove_file(path.join(claim_file));
        let _ = std::fs::remove_dir(&path);
    }
}

/// First live owner recorded under a different keyed generation route than
/// `own_service` for `paths` (soldr#4757, soldr#5134).
pub fn active_foreign_generation_owner(
    paths: &SoldrPaths,
    own_service: Option<&str>,
) -> Option<GenerationOwner> {
    live_generation_owners(paths).into_iter().find(|owner| {
        let Some(service) = owner.slot.service_name() else {
            return false;
        };
        own_service != Some(service)
    })
}

/// Classify who currently holds `root-owner.lock` (soldr#5006, soldr#5127,
/// soldr#5134), distinguishing an identified holder, a lock that released
/// during the probe, and a genuinely unattributed held lock.
pub fn probe_lock_state_with_holders(
    paths: &SoldrPaths,
    owners: &[GenerationOwner],
    holders: &[crate::platform::process::inspect::ProcessHolder],
    is_alive: impl Fn(u32) -> bool,
) -> LockState {
    if !holders.is_empty() {
        return LockState::Held(HolderIdentity::OsHolders(holders.to_vec()));
    }
    if let Some(owner) = owners.iter().find(|owner| is_alive(owner.pid.get())) {
        return LockState::Held(HolderIdentity::RecordedOwner(owner.clone()));
    }
    if matches!(
        crate::daemon::lifecycle::RootOwnershipGuard::is_lock_held_if_present(paths),
        Ok(false)
    ) {
        return LockState::ReleasedDuringProbe;
    }
    LockState::HeldUnidentified
}

/// The ownership-conflict text when this route has no recorded daemon.
/// Inspects live OS holders of `root-owner.lock` first (soldr#4204), then
/// names any live owner from another generation holding the per-root lock
/// (soldr#4339) together with documented recovery steps.
pub(crate) fn describe_unrecorded_owner(
    paths: &SoldrPaths,
    owners: &[GenerationOwner],
    is_alive: impl Fn(u32) -> bool,
) -> String {
    let lock = crate::daemon::lifecycle::root_owner_lock_path(paths);
    let holders = crate::platform::process::inspect::find_file_holders(&lock);
    describe_unrecorded_owner_with_holders(paths, owners, &holders, is_alive)
}

pub(crate) fn describe_unrecorded_owner_with_holders(
    paths: &SoldrPaths,
    owners: &[GenerationOwner],
    holders: &[crate::platform::process::inspect::ProcessHolder],
    is_alive: impl Fn(u32) -> bool,
) -> String {
    let root = paths.root.display();
    let lock = crate::daemon::lifecycle::root_owner_lock_path(paths);
    let remedies = format!(
        "soldr: root lock is {} (one daemon owns a root at a time, soldr#4339).\n\
         soldr: run `soldr daemon status` / `soldr status` and `soldr logs paths` to inspect the active daemon.\n\
         soldr: run `soldr daemon stop` to stop that root's owner cleanly, use SOLDR_CACHE_DIR=<scratch dir> for an isolated root, or run `soldr broker remove`.",
        lock.display()
    );
    match probe_lock_state_with_holders(paths, owners, holders, is_alive) {
        LockState::Held(HolderIdentity::OsHolders(os_holders)) => {
            let mut details = String::new();
            for (i, holder) in os_holders.iter().enumerate() {
                details.push_str(&format!(
                    "  {}: PID {} image {}\n",
                    i + 1,
                    holder.pid,
                    holder.exe.display()
                ));
            }
            format!(
                "soldr root ownership is busy: {root} -- this route's lock is held by:\n{details}{remedies}"
            )
        }
        LockState::Held(HolderIdentity::RecordedOwner(owner)) => format!(
            "soldr root ownership is busy: {root} (held by another generation {} PID {}, image {}).\n{remedies}",
            owner.slot,
            owner.pid,
            owner.exe.display(),
        ),
        LockState::ReleasedDuringProbe => format!(
            "soldr root ownership was busy: {root} (no daemon route claim; root lock released during probe — retry).\n{remedies}"
        ),
        LockState::HeldUnidentified => format!(
            "soldr root ownership is busy: {root} (no daemon route claim to name the lock holder).\n{remedies}"
        ),
    }
}

#[cfg(test)]
#[path = "other_generations_tests.rs"]
mod tests;
