//! Read claims from other generations for root-ownership conflicts,
//! maintenance, and diagnostics (soldr#3374/#3456/#4339).
//!
//! `root-owner.lock` is exclusive per `SOLDR_CACHE_DIR` across all
//! generations, while each generation keeps its own route claim under
//! `generations/<service>/`. When a second generation cannot acquire the
//! root lock, this module names the live holder and recovery steps.

use crate::core::SoldrPaths;
use std::path::PathBuf;

/// One daemon recorded under another generation's route claim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GenerationOwner {
    /// The generation directory name (the broker route service name), or
    /// `"legacy"` for the pre-#3374 version-independent slot.
    pub generation: String,
    pub pid: u32,
    pub exe: PathBuf,
}

/// Every claim recorded under `soldr-daemon/generations/*` plus the legacy
/// slot, in a stable order. Unreadable or malformed claims are skipped: this
/// only feeds a diagnostic and must never fail the caller.
pub fn recorded_generation_owners(paths: &SoldrPaths) -> Vec<GenerationOwner> {
    let daemon_dir = crate::cache_lib::soldr_daemon_dir(paths);
    let claim_file = super::backend_handle_adoption::BROKER_ROUTE_CLAIM_FILE;
    let mut owners = Vec::new();
    let mut push = |generation: String, path: PathBuf| {
        if let Ok(Some((pid, exe))) =
            super::backend_handle_adoption::read_claim_owner_identity_at(&path)
        {
            owners.push(GenerationOwner {
                generation,
                pid,
                exe,
            });
        }
    };
    push("legacy".to_string(), daemon_dir.join(claim_file));
    if let Ok(entries) = std::fs::read_dir(daemon_dir.join("generations")) {
        let mut dirs: Vec<_> = entries
            .filter_map(Result::ok)
            .filter(|entry| entry.path().is_dir())
            .collect();
        dirs.sort_by_key(|entry| entry.file_name());
        for entry in dirs {
            push(
                entry.file_name().to_string_lossy().into_owned(),
                entry.path().join(claim_file),
            );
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
/// executable. Guards against recycled PIDs or cross-slot stale claims on
/// shared CI caches (`soldr-host-ci`) permanently locking out other slots.
pub(crate) fn owner_is_live(owner: &GenerationOwner) -> bool {
    if !pid_is_alive(owner.pid) {
        return false;
    }
    if crate::platform::process::inspect::executable_path(owner.pid).is_some() {
        return crate::platform::process::inspect::executable_path_matches(owner.pid, &owner.exe);
    }
    true
}

/// Live generation owners currently recorded under `paths` (soldr#4757).
///
/// If `root-owner.lock` exists on disk and is unlocked, no live daemon owns
/// `paths.root` and every leftover route claim is stale.
pub fn live_generation_owners(paths: &SoldrPaths) -> Vec<GenerationOwner> {
    if !crate::daemon::lifecycle::RootOwnershipGuard::is_lock_held_if_present(paths) {
        return Vec::new();
    }
    recorded_generation_owners(paths)
        .into_iter()
        .filter(owner_is_live)
        .collect()
}

/// First live owner recorded under a different generation route than
/// `own_service` for `paths` (soldr#4757).
pub fn active_foreign_generation_owner(
    paths: &SoldrPaths,
    own_service: &str,
) -> Option<GenerationOwner> {
    live_generation_owners(paths)
        .into_iter()
        .find(|owner| owner.generation != "legacy" && owner.generation != own_service)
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
    if !holders.is_empty() {
        let mut details = String::new();
        for (i, holder) in holders.iter().enumerate() {
            details.push_str(&format!(
                "  {}: PID {} image {}\n",
                i + 1,
                holder.pid,
                holder.exe.display()
            ));
        }
        return format!(
            "soldr root ownership is busy: {root} -- this route's lock is held by:\n{details}{remedies}"
        );
    }
    if let Some(owner) = owners.iter().find(|owner| is_alive(owner.pid)) {
        return format!(
            "soldr root ownership is busy: {root} (held by another generation {} PID {}, image {}).\n{remedies}",
            owner.generation,
            owner.pid,
            owner.exe.display(),
        );
    }
    format!(
        "soldr root ownership is busy: {root} (no daemon route claim to name the lock holder).\n{remedies}"
    )
}

#[cfg(test)]
#[path = "other_generations_tests.rs"]
mod tests;
