//! CLI facade over [`soldr_cache::toolchain_store`] plus `soldr toolchain dedupe`.

use serde::Serialize;
use std::path::{Path, PathBuf};

use crate::core::SoldrPaths;

pub(crate) use soldr_cache::toolchain_store::{
    gc_unreferenced_objects, home_used_within, last_used, link_fresh, link_rustup_home,
    link_toolchain_dir, note_use, record_home_use, record_use, store_root, unused_for, LinkStats,
};

#[derive(Debug, PartialEq, Eq, Serialize)]
struct DedupeHomeReport {
    rustup_home: PathBuf,
    stats: LinkStats,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
struct DedupeReport {
    schema_version: u32,
    store: PathBuf,
    homes: Vec<DedupeHomeReport>,
    total: LinkStats,
    removed_objects: u64,
    removed_bytes: u64,
}

/// Path equality with a best-effort canonicalization so a symlinked or
/// differently-spelled `--extra` path cannot make one physical home walk twice.
fn same_home(a: &Path, b: &Path) -> bool {
    a == b
        || match (a.canonicalize(), b.canonicalize()) {
            (Ok(a), Ok(b)) => a == b,
            _ => false,
        }
}

/// Combine discovered rustup homes with caller-supplied `--extra` paths,
/// skipping missing/non-directory entries and deduplicating by canonical path
/// so passing an already-enumerated home (or repeating an `--extra`) never
/// walks the same physical home twice.
fn collect_dedupe_homes(base_homes: Vec<PathBuf>, extra: &[PathBuf]) -> Vec<PathBuf> {
    let mut homes: Vec<PathBuf> = Vec::with_capacity(base_homes.len() + extra.len());
    for candidate in base_homes.into_iter().chain(extra.iter().cloned()) {
        if !candidate.is_dir() {
            continue;
        }
        if homes.iter().any(|existing| same_home(existing, &candidate)) {
            continue;
        }
        homes.push(candidate);
    }
    homes
}

fn dedupe_homes(store: &Path, base_homes: Vec<PathBuf>, extra: &[PathBuf]) -> DedupeReport {
    let mut homes = Vec::new();
    let mut total = LinkStats::default();
    for home in collect_dedupe_homes(base_homes, extra) {
        let stats = link_rustup_home(store, &home);
        total.add(&stats);
        homes.push(DedupeHomeReport {
            rustup_home: home,
            stats,
        });
    }
    let (removed_objects, removed_bytes) = gc_unreferenced_objects(store);
    DedupeReport {
        schema_version: 1,
        store: store.to_path_buf(),
        homes,
        total,
        removed_objects,
        removed_bytes,
    }
}

/// `soldr toolchain dedupe`: link the caller's, managed, and any `--extra`
/// rustup homes into the shared store, then drop unreferenced objects.
/// Missing or non-directory `--extra` entries are skipped gracefully (warned
/// in human output) so valid homes still succeed with exit 0.
pub(crate) fn run_toolchain_dedupe(
    json: bool,
    extra: &[PathBuf],
) -> Result<i32, crate::core::SoldrError> {
    let paths = SoldrPaths::new()?;
    let store = store_root(&paths);
    if !json {
        for path in extra {
            if !path.is_dir() {
                eprintln!(
                    "soldr toolchain dedupe: skipping {}: not a directory",
                    path.display()
                );
            }
        }
    }
    let report = dedupe_homes(
        &store,
        crate::gc::rustup_homes_for_store(Some(&paths)),
        extra,
    );
    if json {
        let payload = serde_json::to_string(&report)
            .map_err(|error| crate::core::SoldrError::Other(format!("dedupe JSON: {error}")))?;
        println!("{payload}");
    } else {
        for entry in &report.homes {
            eprintln!(
                "soldr toolchain dedupe: {}: {} files, {} deduplicated ({}), {} new objects, {} skipped, {} toolchains busy, {} rustup records made private, {} toolchains on read-only or overlay volumes left unlinked",
                entry.rustup_home.display(),
                entry.stats.files,
                entry.stats.deduplicated_files,
                crate::cache_lib::target_registry::human_size(entry.stats.deduplicated_bytes),
                entry.stats.new_objects,
                entry.stats.skipped_files,
                entry.stats.busy_toolchains,
                entry.stats.detached_records,
                entry.stats.read_only_toolchains
            );
        }
        eprintln!(
            "soldr toolchain dedupe: freed {} across {} homes; store {}",
            crate::cache_lib::target_registry::human_size(report.total.deduplicated_bytes),
            report.homes.len(),
            report.store.display()
        );
    }
    Ok(0)
}

#[cfg(test)]
#[path = "toolchain_store_tests.rs"]
mod tests;
