//! Off-pressure-path SQLite target inventory reconciliation and verified local
//! git merge-evidence refresh (soldr#4227, soldr#4489 §4).
//!
//! All filesystem discovery walks, directory sizing, private-root inbox
//! draining, and local git ancestry checks live here — strictly OFF the
//! disk-pressure reclaim path.

use crate::cache_lib::target_inventory::{
    current_unix_seconds, register_private_root_globally, volume_key_or_empty, TargetBuildRecord,
    TargetInventory, TargetInventoryEntry,
};
use crate::core::SoldrPaths;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

/// Summary of one off-pressure-path inventory reconciliation pass.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct InventorySyncReport {
    pub(super) discovered_upserted: usize,
    pub(super) pruned_missing: usize,
    pub(super) inbox_private_roots_ingested: usize,
    pub(super) merge_evidence_verified: usize,
    pub(super) skipped_daemon_owned: bool,
}

/// Reconcile `target_inventory` and `private_soldr_roots` offline when no
/// daemon currently holds `root-owner.lock` on `paths`.
pub(super) fn reconcile_inventory_offline(
    paths: &SoldrPaths,
    now_unix: i64,
) -> InventorySyncReport {
    // Register this root globally in `~/.soldr/state.sqlite3` if it is an
    // unscoped private `SOLDR_CACHE_DIR` (never for with_root/scoped/default).
    let _ = register_private_root_globally(paths, now_unix, 0);

    // The root lock is taken twice, briefly; the walks, sizing and git checks
    // in between run without it (soldr#5310).
    let Some((inbox, existing)) = super::offline_inventory::with_inventory(paths, |inventory| {
        read_inventory(paths, inventory)
    }) else {
        return InventorySyncReport {
            skipped_daemon_owned: true,
            ..InventorySyncReport::default()
        };
    };
    let findings = discover(paths, &existing);
    let mut report = super::offline_inventory::with_inventory(paths, |inventory| {
        apply(inventory, &existing, &findings, now_unix)
    })
    .unwrap_or(InventorySyncReport {
        skipped_daemon_owned: true,
        ..InventorySyncReport::default()
    });
    report.inbox_private_roots_ingested = inbox;
    report
}

/// Core reconciliation against an already-opened [`TargetInventory`].
#[cfg(test)]
pub(super) fn reconcile_inventory_in(
    paths: &SoldrPaths,
    inventory: &TargetInventory,
    now_unix: i64,
) -> InventorySyncReport {
    let (inbox, existing) = read_inventory(paths, inventory);
    let findings = discover(paths, &existing);
    let mut report = apply(inventory, &existing, &findings, now_unix);
    report.inbox_private_roots_ingested = inbox;
    report
}

fn read_inventory(
    paths: &SoldrPaths,
    inventory: &TargetInventory,
) -> (usize, Vec<TargetInventoryEntry>) {
    let ingested = inventory.drain_private_root_inbox(&paths.root);
    (ingested, inventory.list().unwrap_or_default())
}

/// What the filesystem says, gathered without touching the database.
#[derive(Default)]
struct Findings {
    missing: Vec<PathBuf>,
    discovered: Vec<TargetBuildRecord>,
    sizes: Vec<(PathBuf, u64)>,
    evidence: Vec<(PathBuf, bool, Option<String>)>,
}

fn discover(paths: &SoldrPaths, existing: &[TargetInventoryEntry]) -> Findings {
    let mut findings = Findings::default();
    let mut live = Vec::new();
    let mut seen_paths: HashSet<PathBuf> = HashSet::new();

    let roots = super::discovery::resolve_inventory_discovery_roots(paths).unwrap_or_default();
    for root in &roots {
        #[cfg(test)]
        super::reclaim_remove::observe::touching(root);
        for entry in super::target_walker::walk(root, super::discovery::AUTO_GC_DISCOVERY_MAX_DEPTH)
        {
            if !seen_paths.insert(entry.target_dir.clone()) {
                continue;
            }
            live.push(entry.target_dir.clone());
            findings.discovered.push(TargetBuildRecord {
                volume_key: volume_key_or_empty(&entry.target_dir),
                last_build_unix: entry.last_modified_ms / 1000,
                allocated_bytes: entry.size_bytes,
                is_linked_worktree: crate::cache_lib::gc::in_linked_git_worktree(&entry.target_dir),
                path: entry.target_dir,
            });
        }
    }

    // Registered targets the walk did not visit (e.g. explicit
    // CARGO_TARGET_DIR entries) still need a size and merge evidence.
    for entry in existing {
        if !entry.path.is_dir() {
            findings.missing.push(entry.path.clone());
        } else if seen_paths.insert(entry.path.clone()) {
            live.push(entry.path.clone());
            if entry.allocated_bytes == 0 {
                let bytes = crate::cache_lib::target_registry::directory_size(&entry.path);
                findings.sizes.push((entry.path.clone(), bytes));
            }
        }
    }

    // Local git merge evidence, verified off the pressure path.
    for path in live {
        let workspace = crate::cache_lib::target_registry::workspace_root_for_target(&path);
        let (verified, commit) = verify_local_git_merge_evidence(&workspace);
        findings.evidence.push((path, verified, commit));
    }
    findings
}

fn apply(
    inventory: &TargetInventory,
    before: &[TargetInventoryEntry],
    findings: &Findings,
    now_unix: i64,
) -> InventorySyncReport {
    let mut report = InventorySyncReport::default();
    // A build may have recreated a target since it was found missing.
    let missing: Vec<_> = findings
        .missing
        .iter()
        .filter(|path| !path.is_dir())
        .cloned()
        .collect();
    if !missing.is_empty() {
        report.pruned_missing = inventory.remove_entries(&missing).unwrap_or(0);
    }
    for record in &findings.discovered {
        if inventory.upsert_discovered(record, now_unix).is_ok() {
            report.discovered_upserted += 1;
        }
    }
    for (path, bytes) in &findings.sizes {
        let _ = inventory.refresh_size(path, *bytes, now_unix);
    }
    let current: HashMap<_, _> = inventory
        .list()
        .unwrap_or_default()
        .into_iter()
        .map(|entry| (entry.path.clone(), entry))
        .collect();
    for (path, verified, commit) in &findings.evidence {
        let Some(entry) = current.get(path) else {
            continue;
        };
        // A build recorded during the walk reset this evidence; keep the reset.
        let walked_at = before
            .iter()
            .find(|row| &row.path == path)
            .map(|row| row.last_build_unix)
            .or_else(|| {
                let found = findings.discovered.iter().find(|row| &row.path == path);
                found.map(|row| row.last_build_unix)
            });
        if walked_at != Some(entry.last_build_unix) {
            continue;
        }
        if *verified != entry.merge_verified || *commit != entry.source_commit {
            let _ = inventory.update_merge_evidence(path, *verified, commit.as_deref(), now_unix);
        }
        if *verified {
            report.merge_evidence_verified += 1;
        }
    }
    report
}

/// Verify whether `workspace_root`'s exact `HEAD` commit is a proven local git
/// ancestor of a local base ref (`origin/main`, `origin/master`, `main`,
/// `master`).
///
/// Zero network access. Uncertain evidence (missing git, detached/unborn HEAD,
/// non-ancestor commit, command error or timeout) ALWAYS returns `false` —
/// branch names are never trusted (soldr#4227).
pub(super) fn verify_local_git_merge_evidence(workspace_root: &Path) -> (bool, Option<String>) {
    let git_marker = workspace_root.join(".git");
    if !git_marker.exists() {
        return (false, None);
    }
    let Some(head_sha) = git_rev_parse_hex(workspace_root, "HEAD") else {
        return (false, None);
    };
    const BASE_REFS: &[&str] = &[
        "refs/remotes/origin/main",
        "refs/remotes/origin/master",
        "refs/heads/main",
        "refs/heads/master",
    ];
    for base_ref in BASE_REFS {
        let Some(_base_sha) = git_rev_parse_hex(workspace_root, base_ref) else {
            continue;
        };
        let mut cmd = std::process::Command::new("git");
        cmd.args([
            "-C",
            &workspace_root.to_string_lossy(),
            "merge-base",
            "--is-ancestor",
            &head_sha,
            base_ref,
        ]);
        if let Ok(output) =
            crate::platform::wait::output_for(&mut cmd, crate::platform::wait::PROBE)
        {
            if output.status.success() {
                return (true, Some(head_sha));
            }
        }
        return (false, Some(head_sha));
    }
    (false, Some(head_sha))
}

fn git_rev_parse_hex(workspace_root: &Path, rev: &str) -> Option<String> {
    let mut cmd = std::process::Command::new("git");
    cmd.args([
        "-C",
        &workspace_root.to_string_lossy(),
        "rev-parse",
        "--verify",
        "--quiet",
        rev,
    ]);
    let output = crate::platform::wait::output_for(&mut cmd, crate::platform::wait::PROBE).ok()?;
    if !output.status.success() {
        return None;
    }
    let sha = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(sha)
    } else {
        None
    }
}

pub(super) fn now_unix_or_zero() -> i64 {
    current_unix_seconds().unwrap_or(0)
}

#[cfg(test)]
#[path = "inventory_sync_tests.rs"]
mod sync_tests;
