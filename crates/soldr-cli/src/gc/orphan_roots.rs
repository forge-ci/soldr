//! Discover and reclaim orphaned private soldr roots (soldr#4828).
//!
//! A private root -- `SOLDR_CACHE_DIR=<dir>` or a `SOLDR_SCOPE` root under
//! `~/.soldr/scopes/<id>` -- is a complete soldr state root, roughly 6 GB
//! before its own target dirs. Every other GC pass works *inside* one root,
//! so an abandoned private root was never reclaimed (~250 GB in two days on
//! one dev box). This pass finds them through three sources:
//!
//! * the host registry under `~/.soldr/roots/` ([`super::root_registry`]),
//! * `~/.soldr/scopes/*`,
//! * a bounded discovery walk of the system temp dir (`soldr-*` entries) and
//!   agent scratch space (`~/.clud/tmp`) for roots made before the registry.
//!
//! A root is reclaimable only when every guard holds: it still looks like a
//! soldr root, it is not this process's root (or an ancestor of it, or of the
//! cwd), no live process has its cwd, executable or `SOLDR_CACHE_DIR` /
//! `SOLDR_SCOPE` inside it, no daemon owns it (root-owner lock, broker route
//! claim), no build lease is active in it, and it has been idle past the
//! threshold.
//!
//! **Idleness ignores hardlinked files.** Toolchain files in every root are
//! hardlinks into `~/.soldr/toolchain-store/objects`; rustup rewriting one of
//! them in place (observed: `multirust-channel-manifest.toml`) renews the
//! mtime seen through *every* root at once. Only regular files with a single
//! name (`nlink == 1`) count, plus the registry's `last_used` stamp.
//!
//! The automatic pass (from the auto-GC sweeper, at most hourly) only deletes
//! scopes and roots under the temp/scratch locations. A registered root
//! elsewhere (a persistent CI cache dir, say) is reported by `soldr gc roots`
//! and deleted only by an explicit `soldr gc roots --purge`.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::Serialize;

use super::root_registry::{self, RootRecord};
use crate::core::{SoldrError, SoldrPaths};

/// Default idle window before a root is reclaimable.
pub(super) const DEFAULT_IDLE_HOURS: u64 = 24;
/// The automatic pass runs at most this often (host-wide marker).
const AUTO_THROTTLE: Duration = Duration::from_secs(60 * 60);
/// Upper bound on entries the idle walk inspects per root. A root that is
/// bigger than this is left alone rather than judged on a partial sample.
const IDLE_SCAN_ENTRY_CAP: usize = 2_000_000;
/// Upper bound on directories the scratch discovery walk visits.
const DISCOVERY_DIR_CAP: usize = 50_000;
/// Depth of the scratch discovery walk below each scratch base.
const SCRATCH_MAX_DEPTH: usize = 7;
const AUTO_MARKER_NAME: &str = ".auto_gc_orphan_roots_marker";
const RECLAIM_PREFIX: &str = ".soldr-orphan-reclaim-";

/// Where a candidate root came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum RootSource {
    Registered,
    Scope,
    Discovered,
}

#[derive(Debug, Clone)]
pub(super) struct Candidate {
    pub(super) path: PathBuf,
    pub(super) source: RootSource,
    pub(super) record: Option<(PathBuf, RootRecord)>,
    /// Inside a location the automatic pass may delete from.
    pub(super) auto_eligible: bool,
}

/// The fixed inputs of one pass. Explicit so tests never touch real homes.
#[derive(Debug, Clone)]
pub(super) struct ScanContext {
    pub(super) default_root: PathBuf,
    /// Roots this process must never touch (its own root, ...).
    pub(super) protected: Vec<PathBuf>,
    /// Directories whose `soldr-*` children are checked for roots.
    pub(super) temp_dirs: Vec<PathBuf>,
    /// Agent scratch bases walked (bounded) for roots.
    pub(super) scratch_dirs: Vec<PathBuf>,
    pub(super) idle: Duration,
}

impl ScanContext {
    fn for_process(paths: &SoldrPaths, idle: Duration) -> Result<Self, SoldrError> {
        let default_root = crate::core::default_root()?;
        let mut protected = vec![paths.root.clone(), paths.unscoped_root().to_path_buf()];
        protected.extend(std::env::current_dir().ok());
        let home = crate::core::home_dir().ok();
        Ok(Self {
            default_root,
            protected,
            temp_dirs: vec![std::env::temp_dir()],
            scratch_dirs: home
                .map(|home| vec![home.join(".clud").join("tmp")])
                .unwrap_or_default(),
            idle,
        })
    }

    fn is_auto_location(&self, path: &Path) -> bool {
        path.starts_with(self.default_root.join(crate::core::scope::SCOPES_DIR_NAME))
            || self.temp_dirs.iter().any(|dir| path.starts_with(dir))
            || self.scratch_dirs.iter().any(|dir| path.starts_with(dir))
    }
}

fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| {
        meta.is_dir() && !crate::cache_lib::path_safety::is_link_or_reparse(&meta)
    })
}

/// A complete soldr state root: the state DB or the daemon bring-up journal,
/// plus a `cache/` dir or a per-release `v<X.Y.Z>/` dir.
pub(super) fn looks_like_root(dir: &Path) -> bool {
    if !real_dir(dir) {
        return false;
    }
    let has_state = dir.join("state.sqlite3").is_file()
        || dir.join("builds.sqlite3").is_file()
        || dir.join("events.sqlite3").is_file()
        || dir.join("targets.sqlite3").is_file()
        || dir.join("daemon-bringup.jsonl").is_file();
    has_state && (real_dir(&dir.join("cache")) || has_version_dir(dir))
}

fn has_version_dir(dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        name.strip_prefix('v')
            .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
            && entry.file_type().is_ok_and(|t| t.is_dir())
    })
}

/// Every candidate root, deduplicated by canonical path, minus protected
/// roots and their ancestors.
pub(super) fn collect_candidates(ctx: &ScanContext) -> Vec<Candidate> {
    let mut found: Vec<Candidate> = Vec::new();
    for (file, record) in root_registry::list_records(&ctx.default_root) {
        if !real_dir(&record.path) {
            root_registry::forget(&file);
            continue;
        }
        found.push(Candidate {
            path: record.path.clone(),
            source: RootSource::Registered,
            record: Some((file, record)),
            auto_eligible: false,
        });
    }
    let scopes = ctx.default_root.join(crate::core::scope::SCOPES_DIR_NAME);
    for path in child_dirs(&scopes) {
        found.push(discovered(path, RootSource::Scope));
    }
    for temp in &ctx.temp_dirs {
        for path in child_dirs(temp) {
            let soldr_named = path
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with("soldr-"));
            if soldr_named && looks_like_root(&path) {
                found.push(discovered(path, RootSource::Discovered));
            }
        }
    }
    for base in &ctx.scratch_dirs {
        for path in discover_under(base, SCRATCH_MAX_DEPTH, DISCOVERY_DIR_CAP) {
            found.push(discovered(path, RootSource::Discovered));
        }
    }
    finalize(found, ctx)
}

fn discovered(path: PathBuf, source: RootSource) -> Candidate {
    Candidate {
        path,
        source,
        record: None,
        auto_eligible: false,
    }
}

fn finalize(found: Vec<Candidate>, ctx: &ScanContext) -> Vec<Candidate> {
    let default_root = canonical(&ctx.default_root);
    let protected: Vec<PathBuf> = ctx.protected.iter().map(|p| canonical(p)).collect();
    let mut out: Vec<Candidate> = Vec::new();
    for mut candidate in found {
        candidate.path = canonical(&candidate.path);
        let path = &candidate.path;
        // Never the default root, never a root that holds (or is) a
        // protected path: deleting an ancestor deletes the protected root.
        if *path == default_root
            || default_root.starts_with(path)
            || protected.iter().any(|p| p.starts_with(path))
        {
            continue;
        }
        if let Some(existing) = out.iter_mut().find(|c| c.path == candidate.path) {
            if existing.record.is_none() {
                existing.record = candidate.record;
            }
            continue;
        }
        candidate.auto_eligible = ctx.is_auto_location(&candidate.path)
            || ctx.is_auto_location(&canonical(&candidate.path));
        out.push(candidate);
    }
    out
}

fn child_dirs(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|t| t.is_dir()))
        .map(|entry| entry.path())
        .filter(|path| {
            !path
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with(RECLAIM_PREFIX))
        })
        .collect()
}

/// Bounded breadth-first search for roots under `base`. Does not descend
/// into a root it found, nor into `target`/`.git`/`node_modules` trees.
/// Each `read_dir` is drained before the next one opens (fd-safe, #4743).
pub(super) fn discover_under(base: &Path, max_depth: usize, dir_cap: usize) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let mut queue = std::collections::VecDeque::from([(base.to_path_buf(), 0_usize)]);
    let mut visited = 0_usize;
    while let Some((dir, depth)) = queue.pop_front() {
        visited += 1;
        if visited > dir_cap {
            break;
        }
        for child in child_dirs(&dir) {
            let skip = child.file_name().is_some_and(|name| {
                matches!(
                    name.to_string_lossy().as_ref(),
                    "target" | ".git" | "node_modules"
                )
            });
            if skip || !real_dir(&child) {
                continue;
            }
            if looks_like_root(&child) {
                roots.push(child);
            } else if depth + 1 < max_depth {
                queue.push_back((child, depth + 1));
            }
        }
    }
    roots
}

/// Result of the idle walk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum IdleScan {
    /// A single-name file was modified after the cutoff.
    Fresh,
    /// Nothing newer than the cutoff; newest single-name mtime, if any.
    Idle(Option<SystemTime>),
    /// The entry cap was hit before a verdict.
    Truncated,
}

/// Newest mtime among regular files with exactly one name, stopping early at
/// the first file newer than `cutoff`. Hardlinked files (`nlink > 1`, the
/// shared toolchain-store objects) are ignored: an in-place write through
/// any one of their names renews every root that links them.
pub(super) fn idle_scan(root: &Path, cutoff: SystemTime, entry_cap: usize) -> IdleScan {
    let mut stack = vec![root.to_path_buf()];
    let mut seen = 0_usize;
    let mut newest: Option<SystemTime> = None;
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            seen += 1;
            if seen > entry_cap {
                return IdleScan::Truncated;
            }
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() {
                stack.push(entry.path());
                continue;
            }
            if !file_type.is_file() {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            let shared = crate::platform::fs::identity::hardlink_identity(&meta)
                .is_some_and(|identity| identity.links > 1);
            if shared {
                continue;
            }
            let Ok(modified) = meta.modified() else {
                continue;
            };
            if modified > cutoff {
                return IdleScan::Fresh;
            }
            newest = Some(newest.map_or(modified, |n| n.max(modified)));
        }
    }
    IdleScan::Idle(newest)
}

/// A live process whose cwd or executable is inside `root`, or whose
/// environment selects it (`SOLDR_CACHE_DIR` inside it, or the scope id
/// for a scope root). Reads `/proc`; where there is none the scan finds
/// nothing and the lock/claim guards remain the protection.
pub(super) fn referencing_process(root: &Path, scope_id: Option<&str>) -> Option<u32> {
    let own = std::process::id();
    let entries = std::fs::read_dir("/proc").ok()?;
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        if pid == own {
            continue;
        }
        let proc_dir = entry.path();
        let inside =
            |link: &str| std::fs::read_link(proc_dir.join(link)).is_ok_and(|p| p.starts_with(root));
        if inside("cwd") || inside("exe") {
            return Some(pid);
        }
        if let Ok(environ) = std::fs::read(proc_dir.join("environ")) {
            if environ_references(&environ, root, scope_id) {
                return Some(pid);
            }
        }
    }
    None
}

/// Does a NUL-separated `environ` block select `root`?
pub(super) fn environ_references(environ: &[u8], root: &Path, scope_id: Option<&str>) -> bool {
    environ.split(|b| *b == 0).any(|var| {
        let var = String::from_utf8_lossy(var);
        if let Some(value) = var.strip_prefix("SOLDR_CACHE_DIR=") {
            let value = Path::new(value);
            return !value.as_os_str().is_empty()
                && (value.starts_with(root) || canonical(value).starts_with(root));
        }
        if let (Some(value), Some(id)) = (var.strip_prefix("SOLDR_SCOPE="), scope_id) {
            return crate::core::ScopeId::sanitize(value).is_some_and(|s| s.as_str() == id);
        }
        false
    })
}

/// Why a candidate was kept, or that it may go.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub(super) enum Verdict {
    Reclaimable,
    NotARoot,
    RecentlyUsed,
    ScanTruncated,
    ProcessReference { pid: u32 },
    DaemonLive { pid: u32 },
    RootOwnerBusy,
    BuildActive,
}

/// Guards that need no lock: marker, registry stamp, idle walk, processes.
pub(super) fn evaluate_passive(
    candidate: &Candidate,
    ctx: &ScanContext,
    now: SystemTime,
) -> Verdict {
    if candidate.source != RootSource::Scope && !looks_like_root(&candidate.path) {
        return Verdict::NotARoot;
    }
    let cutoff = now.checked_sub(ctx.idle).unwrap_or(SystemTime::UNIX_EPOCH);
    let registry_fresh = candidate
        .record
        .as_ref()
        .is_some_and(|(_, record)| record.last_used_ms > root_registry::unix_ms(cutoff));
    if registry_fresh {
        return Verdict::RecentlyUsed;
    }
    match idle_scan(&candidate.path, cutoff, IDLE_SCAN_ENTRY_CAP) {
        IdleScan::Fresh => return Verdict::RecentlyUsed,
        IdleScan::Truncated => return Verdict::ScanTruncated,
        IdleScan::Idle(_) => {}
    }
    let scope_id = scope_id_of(candidate);
    if let Some(pid) = referencing_process(&candidate.path, scope_id.as_deref()) {
        return Verdict::ProcessReference { pid };
    }
    Verdict::Reclaimable
}

fn scope_id_of(candidate: &Candidate) -> Option<String> {
    if candidate.source != RootSource::Scope {
        return None;
    }
    candidate
        .path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
}

/// Whether the root was used since it was judged: a build leaves a lease, a
/// front door stamps the registry.
fn used_since_judged(
    candidate: &Candidate,
    paths: &SoldrPaths,
    had_leases: bool,
    ctx: &ScanContext,
    now: SystemTime,
) -> bool {
    let cutoff = now.checked_sub(ctx.idle).unwrap_or(SystemTime::UNIX_EPOCH);
    let leased = had_leases
        && crate::cache_lib::build_active::last_lease_change(paths).is_none_or(|at| at > cutoff);
    leased
        || root_registry::list_records(&ctx.default_root)
            .iter()
            .any(|(_, record)| {
                record.path == candidate.path
                    && record.last_used_ms > root_registry::unix_ms(cutoff)
            })
}

/// Re-check the live guards under the root's ownership lock, shut builds out,
/// and move the root aside atomically (a soldr starting there now gets a fresh
/// root, never a half-deleted one). Returns where it went.
fn move_aside_if_unused(
    candidate: &Candidate,
    ctx: &ScanContext,
    now: SystemTime,
) -> Result<PathBuf, Verdict> {
    use crate::daemon::lifecycle::OfflineRootGuard;

    let paths = SoldrPaths::with_root(candidate.path.clone());
    if let Some(pid) = crate::daemon::lifecycle::claimed_daemon_occupies_route(&paths) {
        return Err(Verdict::DaemonLive { pid });
    }
    // Before a check can create the lease directory.
    let had_leases = crate::cache_lib::build_active::last_lease_change(&paths).is_some();
    let Ok(Some(owner_guard)) = OfflineRootGuard::try_acquire(&paths) else {
        return Err(Verdict::RootOwnerBusy);
    };
    if crate::cache_lib::build_active::any_active(&paths).unwrap_or(true) {
        return Err(Verdict::BuildActive);
    }
    // Held over the rename: no build starts in the root meanwhile.
    let Ok(Some(build_lease)) =
        crate::cache_lib::build_active::MaintenanceLease::try_acquire_unrecorded(&paths)
    else {
        return Err(Verdict::BuildActive);
    };
    if used_since_judged(candidate, &paths, had_leases, ctx, now) {
        return Err(Verdict::RecentlyUsed);
    }

    let Ok(root_lease) = crate::cache_lib::target_lease::lock_root_for_deletion(&paths) else {
        return Err(Verdict::BuildActive);
    };
    super::reclaim_remove::step("committing");
    if OfflineRootGuard::daemon_is_waiting(&paths) {
        return Err(Verdict::RootOwnerBusy);
    }
    let held = (build_lease, root_lease, owner_guard);
    super::reclaim_remove::move_aside(&candidate.path, RECLAIM_PREFIX, held)
        .ok_or(Verdict::RootOwnerBusy)
}

/// Move the root aside, then delete it.
fn reclaim(candidate: &Candidate, ctx: &ScanContext, now: SystemTime) -> Result<(), Verdict> {
    super::reclaim_remove::step("checking");
    let aside = move_aside_if_unused(candidate, ctx, now)?;
    let _ = std::fs::remove_dir_all(&aside);
    if let Some((file, _)) = &candidate.record {
        root_registry::forget(file);
    }
    Ok(())
}

/// One row of `soldr gc roots`.
#[derive(Debug, Serialize)]
pub(super) struct RootReport {
    pub(super) path: PathBuf,
    pub(super) source: RootSource,
    pub(super) auto_eligible: bool,
    #[serde(flatten)]
    pub(super) verdict: Verdict,
    pub(super) reclaimed: bool,
}

/// Evaluate every candidate; with `purge`, delete the reclaimable ones
/// (`auto_only` limits deletion to auto-eligible locations).
pub(super) fn run_pass(
    ctx: &ScanContext,
    now: SystemTime,
    purge: bool,
    auto_only: bool,
) -> Vec<RootReport> {
    collect_candidates(ctx)
        .into_iter()
        .map(|candidate| {
            let mut verdict = evaluate_passive(&candidate, ctx, now);
            let mut reclaimed = false;
            let allowed = !auto_only || candidate.auto_eligible;
            if purge && allowed && verdict == Verdict::Reclaimable {
                match reclaim(&candidate, ctx, now) {
                    Ok(()) => reclaimed = true,
                    Err(kept) => verdict = kept,
                }
            }
            RootReport {
                path: candidate.path,
                source: candidate.source,
                auto_eligible: candidate.auto_eligible,
                verdict,
                reclaimed,
            }
        })
        .collect()
}

/// Idle window from `SOLDR_ORPHAN_ROOT_GC_HOURS`; `0` disables the auto pass.
pub(super) fn idle_hours_from_env() -> u64 {
    crate::core::env::EnvKey::SoldrOrphanRootGcHours
        .get::<u64>()
        .ok()
        .flatten()
        .unwrap_or(DEFAULT_IDLE_HOURS)
}

fn hours(n: u64) -> Duration {
    Duration::from_secs(n.saturating_mul(60 * 60))
}

/// Auto-GC hook: at most hourly per host, reclaim orphaned roots in the
/// temp/scratch/scope locations and log what went.
pub(super) fn run_and_log(paths: &SoldrPaths, log_path: &Path) {
    let idle_hours = idle_hours_from_env();
    if idle_hours == 0 {
        return;
    }
    let Ok(ctx) = ScanContext::for_process(paths, hours(idle_hours)) else {
        return;
    };
    let now = SystemTime::now();
    if !claim_auto_marker(&ctx.default_root, now) {
        return;
    }
    let reclaimed: Vec<String> = run_pass(&ctx, now, true, true)
        .into_iter()
        .filter(|row| row.reclaimed)
        .map(|row| row.path.display().to_string())
        .collect();
    if !reclaimed.is_empty() {
        let _ = super::auto::append_auto_gc_log_line(
            log_path,
            &format!("auto-gc tier=0 orphan_roots_reclaimed={reclaimed:?}"),
        );
    }
}

/// True (and the marker renewed) when the hourly window has elapsed. Only a
/// host with an existing default root runs the auto pass.
fn claim_auto_marker(default_root: &Path, now: SystemTime) -> bool {
    if !default_root.is_dir() {
        return false;
    }
    let marker = default_root.join(AUTO_MARKER_NAME);
    let recent = std::fs::metadata(&marker)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|modified| now.duration_since(modified).ok())
        .is_some_and(|age| age < AUTO_THROTTLE);
    !recent && std::fs::write(&marker, []).is_ok()
}

/// `soldr gc roots [--purge] [--idle-hours N] [--json]`.
pub(crate) fn run_gc_roots_command(
    purge: bool,
    idle_hours: Option<u64>,
    json: bool,
) -> Result<(), SoldrError> {
    let paths = SoldrPaths::new()?;
    let idle_hours = idle_hours.unwrap_or(DEFAULT_IDLE_HOURS).max(1);
    let ctx = ScanContext::for_process(&paths, hours(idle_hours))?;
    let rows = run_pass(&ctx, SystemTime::now(), purge, false);
    if json {
        return crate::cache::print_json(&serde_json::json!({
            "schema_version": 1,
            "command": "gc",
            "mode": "roots",
            "idle_hours": idle_hours,
            "purge": purge,
            "roots": rows,
        }));
    }
    println!("soldr gc roots (idle threshold {idle_hours}h):");
    for row in &rows {
        let verdict = serde_json::to_value(&row.verdict)
            .ok()
            .and_then(|v| v.get("verdict").and_then(|v| v.as_str()).map(str::to_owned))
            .unwrap_or_default();
        let action = if row.reclaimed { " RECLAIMED" } else { "" };
        println!(
            "  [{:?}] {}  {verdict}{action}",
            row.source,
            row.path.display()
        );
    }
    if !purge && rows.iter().any(|row| row.verdict == Verdict::Reclaimable) {
        println!("  re-run with --purge to delete the reclaimable roots");
    }
    Ok(())
}

#[cfg(test)]
#[path = "orphan_roots_tests.rs"]
mod tests;
