//! `soldr gc list [--json] [--kind ...] [--older-than ...] [--larger-than ...]`
//! (soldr#323, soldr#2134, soldr#3978).
//!
//! Enumerates tracked `target/` directories plus derived/primary Cargo and
//! rustup caches. For each tracked `cargo_target`, evaluates active thresholds
//! and safety guards so operators can predict `gc purge` skips before deleting
//! anything.

use crate::cache::print_json;
use crate::cache_lib::gc::{
    evaluate_target_eligibility, format_skip_reason_breakdown, group_skip_reasons, parse_duration,
    parse_size, skip_reason_counts_map, GcOptions, GcSkipReason,
};
use crate::core::{SoldrError, SoldrPaths};
use serde::Serialize;
use std::collections::BTreeMap;

use super::purge::resolve_gc_dev_roots;
use super::status::GcThresholdsOutput;
use super::walks::{absolute_path_string, fast_directory_size_and_files};
use super::{
    daemon_registry_rows, daemon_remove_registry_rows, rustup_toolchain, walks, GcListEntryOutput,
    GcListKindFilter, GcOutputMode, GC_JSON_SCHEMA_VERSION, PURGE_SAFETY_DERIVED,
};

#[derive(Serialize)]
struct GcListOutput {
    schema_version: u32,
    command: &'static str,
    mode: GcOutputMode,
    registry_path: String,
    thresholds: GcThresholdsOutput,
    entry_count: usize,
    eligible_target_count: usize,
    skipped_target_count: usize,
    skip_reasons: BTreeMap<String, usize>,
    pruned_missing: usize,
    entries: Vec<GcListEntryOutput>,
}

#[expect(clippy::too_many_lines, reason = "baseline, zackees/ci.yml#229")]
pub(crate) fn run_gc_list_command(
    json: bool,
    kind_filter: Option<GcListKindFilter>,
    older_than_arg: &str,
    larger_than_arg: &str,
) -> Result<(), SoldrError> {
    use rayon::prelude::*;

    let older_than = parse_duration(older_than_arg).map_err(SoldrError::Other)?;
    let larger_than = parse_size(larger_than_arg).map_err(SoldrError::Other)?;

    let paths = SoldrPaths::new()?;
    let config = paths.load_config().unwrap_or_default();
    let dev_roots = resolve_gc_dev_roots(&paths)?;
    let db_path = crate::cache_lib::targets_db_path(&paths);
    let options = GcOptions {
        older_than_seconds: older_than,
        larger_than_bytes: larger_than,
        dev_roots,
        dry_run: true,
    };
    let thresholds = GcThresholdsOutput::from_parts(older_than, larger_than, &config.auto_gc);

    // Scoped: the rayon sizing walk below visits every tracked target
    // tree, so the handle must not be held across it. The batched
    // `remove_many` reopens briefly once the walk is done (#1681).
    let rows = daemon_registry_rows(&paths)?;
    let now = crate::cache_lib::target_registry::current_unix_seconds()
        .map_err(|e| SoldrError::Other(format!("gc list clock error: {e}")))?;

    // Partition rows into those still on disk and those that have
    // disappeared since the registry was written. Missing rows are
    // never reported — they're swept out of the registry at the end
    // via a single batched delete.
    let (live_rows, missing_paths): (Vec<_>, Vec<_>) = rows.into_par_iter().partition_map(|row| {
        if row.path.exists() {
            rayon::iter::Either::Left(row)
        } else {
            rayon::iter::Either::Right(row.path)
        }
    });

    let include_targets =
        kind_filter.is_none() || matches!(kind_filter, Some(GcListKindFilter::CargoTarget));
    let include_registry_src =
        kind_filter.is_none() || matches!(kind_filter, Some(GcListKindFilter::CargoRegistrySrc));
    let include_git_checkouts =
        kind_filter.is_none() || matches!(kind_filter, Some(GcListKindFilter::CargoGitCheckouts));

    let mut eligible_target_count = 0usize;
    let mut skipped_target_reasons: Vec<GcSkipReason> = Vec::new();

    let mut entries: Vec<GcListEntryOutput> = if include_targets {
        let target_entries: Vec<(GcListEntryOutput, Option<GcSkipReason>)> = live_rows
            .clone()
            .into_par_iter()
            .map(|row| {
                let (size_bytes, file_count) = fast_directory_size_and_files(&row.path);
                // soldr#2134: the same age eviction uses, not the raw
                // registry stamp.
                let age_seconds =
                    crate::cache_lib::gc::effective_age_seconds(&row.path, row.last_used, now);
                let (eligible, skip_reason_typed, reason) = match evaluate_target_eligibility(
                    &row.path,
                    age_seconds,
                    size_bytes,
                    &options,
                    now,
                ) {
                    Ok(()) => (true, None, None),
                    Err((code, detail)) => (false, Some(code), Some(detail)),
                };
                let entry = GcListEntryOutput {
                    path: absolute_path_string(&row.path),
                    last_used_unix: row.last_used,
                    age_seconds,
                    age_human: crate::cache_lib::target_registry::human_age(age_seconds),
                    size_bytes,
                    size_human: crate::cache_lib::target_registry::human_size(size_bytes),
                    file_count,
                    kind: GcListKindFilter::CargoTarget,
                    purge_safety: PURGE_SAFETY_DERIVED,
                    in_worktree: Some(crate::cache_lib::gc::in_linked_git_worktree(&row.path)),
                    owner_crate: None,
                    owner_workspace: Some(
                        crate::cache_lib::target_registry::workspace_root_for_target(&row.path)
                            .display()
                            .to_string(),
                    ),
                    owner_repo: None,
                    owner_binary: None,
                    owner_toolchain: None,
                    last_used_source: None,
                    eligible: Some(eligible),
                    skip_reason: skip_reason_typed.map(GcSkipReason::as_str),
                    reason,
                };
                (entry, skip_reason_typed)
            })
            .collect();

        let mut out = Vec::with_capacity(target_entries.len());
        for (entry, skip_reason_typed) in target_entries {
            match skip_reason_typed {
                None => eligible_target_count += 1,
                Some(code) => skipped_target_reasons.push(code),
            }
            out.push(entry);
        }
        out
    } else {
        Vec::new()
    };

    if include_registry_src {
        if let Some(cargo_home) = crate::core::resolve_cargo_home() {
            entries.extend(walks::walk_cargo_registry_src(&cargo_home, now));
        }
    }

    if include_git_checkouts {
        if let Some(cargo_home) = crate::core::resolve_cargo_home() {
            entries.extend(walks::walk_cargo_git_checkouts(&cargo_home, now));
        }
    }

    entries.extend(walks::walk_cargo_target_subtrees(
        &live_rows,
        now,
        kind_filter,
    ));

    if let Some(cargo_home) = crate::core::resolve_cargo_home() {
        entries.extend(walks::walk_cargo_report_only(&cargo_home, now, kind_filter));
    }

    // Both rustup homes the purge surface operates on (soldr#3507).
    for home in rustup_toolchain::homes_for_enumeration(Some(&paths)) {
        entries.extend(walks::walk_rustup_toolchains(&home.path, now, kind_filter));
    }

    // Bounded reopen for the batched removal (#1681).
    let pruned_missing = daemon_remove_registry_rows(&paths, missing_paths)?;
    let skipped_target_count = skipped_target_reasons.len();
    let grouped_skips = group_skip_reasons(skipped_target_reasons.iter().copied());
    let skip_reasons = skip_reason_counts_map(skipped_target_reasons);

    if json {
        let output = GcListOutput {
            schema_version: GC_JSON_SCHEMA_VERSION,
            command: "gc",
            mode: GcOutputMode::List,
            registry_path: db_path.display().to_string(),
            thresholds,
            entry_count: entries.len(),
            eligible_target_count,
            skipped_target_count,
            skip_reasons,
            pruned_missing,
            entries,
        };
        print_json(&output)?;
    } else {
        println!("soldr gc list: registry: {}", db_path.display());
        println!(
            "soldr gc list: thresholds: purge_older_than={} purge_larger_than={} auto_gc_stale_target_days={} auto_gc_min_age={}",
            thresholds.purge_older_than_human,
            thresholds.purge_larger_than_human,
            thresholds.auto_gc_stale_target_days,
            thresholds.auto_gc_min_age_human,
        );
        let skip_summary = if grouped_skips.is_empty() {
            format!("{skipped_target_count} skipped")
        } else {
            format!(
                "{skipped_target_count} skipped ({})",
                format_skip_reason_breakdown(&grouped_skips)
            )
        };
        if include_targets {
            println!(
                "soldr gc list: {} tracked target dir{} ({eligible_target_count} eligible, {skip_summary})",
                entries.len(),
                if entries.len() == 1 { "" } else { "s" },
            );
        } else {
            println!(
                "soldr gc list: {} tracked target dir{}",
                entries.len(),
                if entries.len() == 1 { "" } else { "s" }
            );
        }
        for entry in &entries {
            let status_part = match (entry.eligible, entry.skip_reason) {
                (Some(true), _) => "  status=eligible".to_string(),
                (Some(false), Some(code)) => format!("  status=skipped:{code}"),
                (Some(false), None) => "  status=skipped:unknown".to_string(),
                (None, _) => String::new(),
            };
            println!(
                "  {}  size={}  files={}  age={}  kind={}{status_part}",
                entry.path, entry.size_human, entry.file_count, entry.age_human, entry.kind,
            );
        }
        if pruned_missing > 0 {
            println!(
                "soldr gc list: pruned {pruned_missing} missing row{} from registry",
                if pruned_missing == 1 { "" } else { "s" }
            );
        }
    }
    Ok(())
}
