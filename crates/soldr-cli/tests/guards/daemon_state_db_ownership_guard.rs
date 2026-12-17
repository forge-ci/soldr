//! Source-policy guard for daemon-owned state DB access (soldr#2252, soldr#5130).
//!
//! The daemon is the production owner of the split SQLite state stores.
//! A CLI fallback may touch them only through `daemon::offline_state_db::*`
//! presenting a `StateDbOwnerProof` minted from a live `&RootOwnershipGuard`.
//!
//! `ban_direct_state_db_open_in_cli` in `soldr_dylints` enforces this at HIR
//! resolution time; this integration guard adds a fast text-level check across
//! every CLI crate (`soldr-cli`, `soldr-cli-build`, `soldr-cli-diagnostics`,
//! `soldr-cli-remote`) and ensures the retired `soldr-state-db: offline-root-owner`
//! comment marker cannot be reintroduced.

use std::fs;
use std::path::{Path, PathBuf};

use crate::common;

const RETIRED_COMMENT_MARKER: &str = "soldr-state-db: offline-root-owner";
const FORBIDDEN_OPENERS: &[&str] = &[
    "TargetRegistry::open(",
    "TargetRegistry::open_best_effort(",
    "TargetInventory::open(",
    "TargetInventory::open_best_effort(",
    "StateDb::open(",
    "state_store::open_db(",
    "state_store::open_db_best_effort(",
    "state_store::open_builds_db(",
    "state_store::open_builds_db_best_effort(",
    "state_store::open_events_db(",
    "state_store::open_events_db_best_effort(",
    "state_store::open_targets_db(",
    "state_store::open_targets_db_best_effort(",
    "state_store::open_cook_db(",
    "state_store::open_cli_state_db(",
    "state_store::open_state_db(",
    "state_store::open_state_db_best_effort(",
    "state_store::reclaim_pages(",
    "state_store_retention::reclaim_pages(",
    "cook_index::open_handle(",
    "cook_index::ensure_initialized(",
    "cook_index::upsert(",
    "cook_index::lookup(",
    "cook_index::lookup_origin_fallback(",
    "cook_index::drift_recipe_hashes(",
    "cook_index::list_all(",
    "cook_index::remove_many(",
    "db::open_handle(",
    "db::open_events_handle(",
    "db::ensure_builds_initialized(",
    "db::ensure_events_initialized(",
    "db::ensure_initialized(",
    "db::get_build(",
    "db::aggregate_session(",
    "db::upsert_build(",
    "db::append_event(",
    "db::finalize_build(",
    "db::mark_archives_unavailable(",
    "db::clear_legacy_archive_paths(",
    "db::backfill_event_sessions(",
    "db::list_builds(",
    "db::list_slow_builds(",
    "db::list_events_for_session(",
    "db::prune_events_older_than(",
    "db_async::",
    "db_prune::prune_events_chunk(",
    "db_prune::prune_builds_chunk(",
    "cook_gc::cook_evict_pass(",
    "cook_gc::cook_evict_pass_with_absolute_age(",
    "history_gc::sweep(",
];

const CLI_CRATES: &[&str] = &[
    "soldr-cli",
    "soldr-cli-build",
    "soldr-cli-diagnostics",
    "soldr-cli-remote",
];

#[derive(Debug)]
struct FunctionRange {
    start: usize,
    end: usize,
}

fn collect_rs_files(dir: &Path, files: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_rs_files(&path, files);
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            files.push(path);
        }
    }
}

fn matching_brace(source: &str, open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (offset, byte) in source[open..].bytes().enumerate() {
        match byte {
            b'{' => depth += 1,
            b'}' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(open + offset);
                }
            }
            _ => {}
        }
    }
    None
}

fn function_ranges(source: &str) -> Vec<FunctionRange> {
    let mut ranges = Vec::new();
    let mut search_from = 0;
    while let Some(found) = source[search_from..].find("fn ") {
        let start = search_from + found;
        let after_fn = start + 3;
        let Some(_name) = source[after_fn..]
            .split(|character: char| !character.is_ascii_alphanumeric() && character != '_')
            .next()
            .filter(|name| !name.is_empty())
        else {
            search_from = after_fn;
            continue;
        };
        let Some(open_relative) = source[after_fn..].find('{') else {
            break;
        };
        let open = after_fn + open_relative;
        let Some(end) = matching_brace(source, open) else {
            break;
        };
        ranges.push(FunctionRange {
            start,
            end: end + 1,
        });
        search_from = end + 1;
    }
    ranges
}

fn is_cfg_test_function(
    source: &str,
    functions: &[FunctionRange],
    function: &FunctionRange,
) -> bool {
    let prior_end = functions
        .iter()
        .filter(|prior| prior.end <= function.start)
        .map(|prior| prior.end)
        .max()
        .unwrap_or(0);
    let item_prefix = &source[prior_end..function.start];
    let Some((before_attribute, after_attribute)) = item_prefix.rsplit_once("#[cfg(test)]") else {
        return false;
    };
    if !before_attribute
        .rsplit_once('\n')
        .map_or(before_attribute, |(_, line)| line)
        .trim()
        .is_empty()
    {
        return false;
    }
    let visibility = after_attribute.trim();
    visibility.is_empty()
        || visibility == "pub"
        || (visibility.starts_with("pub(") && visibility.ends_with(')'))
}

fn cfg_test_module_ranges(source: &str) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut search_from = 0;
    while let Some(attribute) = source[search_from..].find("#[cfg(test)]") {
        let attribute = search_from + attribute;
        let Some(module) = source[attribute..].find("mod ") else {
            break;
        };
        let module = attribute + module;
        let Some(open_relative) = source[module..].find('{') else {
            break;
        };
        let open = module + open_relative;
        let Some(end) = matching_brace(source, open) else {
            break;
        };
        ranges.push((open, end + 1));
        search_from = end + 1;
    }
    ranges
}

fn validate_source(path: &str, source: &str) -> Result<(), Vec<String>> {
    let functions = function_ranges(source);
    let test_modules = cfg_test_module_ranges(source);
    let mut offenders = Vec::new();
    let mut line_offset = 0usize;
    for (line_number, raw_line) in source.split_inclusive('\n').enumerate() {
        let line = raw_line.strip_suffix('\n').unwrap_or(raw_line);
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.contains(RETIRED_COMMENT_MARKER) {
            offenders.push(format!(
                "{path}:{}: retired comment marker `{RETIRED_COMMENT_MARKER}` is forbidden; \
                 use `daemon::offline_state_db::*` with `RootOwnershipGuard::state_db_proof()`",
                line_number + 1
            ));
        }
        let code = line.split_once("//").map_or(line, |(code, _)| code);
        for opener in FORBIDDEN_OPENERS {
            let Some(column) = code.find(opener) else {
                continue;
            };
            if column > 0 {
                let prev = code.as_bytes()[column - 1];
                if prev.is_ascii_alphanumeric() || prev == b'_' {
                    continue;
                }
            }
            let offset = line_offset + column;
            let function = functions
                .iter()
                .find(|function| function.start <= offset && offset < function.end);
            let in_test_source = path.ends_with("/tests.rs")
                || path.ends_with("_tests.rs")
                || test_modules
                    .iter()
                    .any(|(start, end)| *start <= offset && offset < *end);
            let allowed = in_test_source
                || function
                    .is_some_and(|function| is_cfg_test_function(source, &functions, function));
            if !allowed {
                offenders.push(format!(
                    "{path}:{}: {opener} must use daemon IPC or `daemon::offline_state_db::*` \
                     with `RootOwnershipGuard::state_db_proof()`",
                    line_number + 1
                ));
            }
        }
        line_offset += raw_line.len();
    }
    if offenders.is_empty() {
        Ok(())
    } else {
        Err(offenders)
    }
}

#[test]
fn daemon_owns_all_production_state_db_openers() {
    let crates_root = common::crate_root()
        .parent()
        .expect("crates/ directory")
        .to_path_buf();
    let mut offenders = Vec::new();
    for crate_name in CLI_CRATES {
        let source_root = crates_root.join(crate_name).join("src");
        if !source_root.is_dir() {
            continue;
        }
        let mut files = Vec::new();
        collect_rs_files(&source_root, &mut files);
        for file in files {
            let relative = file
                .strip_prefix(&crates_root)
                .expect("source path under crates root")
                .to_string_lossy()
                .replace('\\', "/");
            let source = fs::read_to_string(&file).expect("read CLI source");
            if let Err(mut found) = validate_source(&relative, &source) {
                offenders.append(&mut found);
            }
        }
    }

    assert!(
        offenders.is_empty(),
        "daemon-only state DB ownership violations (soldr#2252, soldr#5130):\n  {}",
        offenders.join("\n  ")
    );
}

#[test]
fn guard_rejects_uncoordinated_production_open_fixture() {
    let source = "fn direct_open() { TargetRegistry::open(&db_path).unwrap(); }";
    let error = validate_source("soldr-cli/src/future_fallback.rs", source)
        .expect_err("uncoordinated production direct-open fixture must fail");
    assert!(error[0].contains("must use daemon IPC"));
}

#[test]
fn guard_rejects_split_openers_and_retired_comment_markers() {
    for source in [
        "fn direct_open() { crate::daemon::db::get_build(&db_path, 1).unwrap(); }",
        "fn direct_sweep() { crate::daemon::history_gc::sweep(paths, &db_path, options); }",
        "fn direct_split() { crate::cache_lib::state_store::open_builds_db(&p).unwrap(); }",
        "fn direct_inv() { TargetInventory::open(&db_path).unwrap(); }",
        "fn legacy_marker() { // soldr-state-db: offline-root-owner\n }",
        "#[cfg(test)]\nfn prior_test() {}\nfn production() { \
         crate::daemon::db::get_build(&db_path, 1).unwrap(); }",
        "#[cfg(test)]\nconst TEST_ONLY: () = ();\nfn production() { \
         crate::daemon::db::get_build(&db_path, 1).unwrap(); }",
        "// #[cfg(test)]\nfn production() { \
         crate::daemon::db::get_build(&db_path, 1).unwrap(); }",
    ] {
        assert!(
            validate_source("soldr-cli/src/future_fallback.rs", source).is_err(),
            "fixture must be rejected: {source}"
        );
    }
}

#[test]
fn guard_permits_only_a_cfg_test_module() {
    let source = "#[cfg(test)]\nmod tests {\nfn seed() { \
                  crate::daemon::db::upsert_build(&db_path, &record).unwrap();\n}\n}";
    assert!(validate_source("soldr-cli/src/feature/prod.rs", source).is_ok());
}

#[test]
fn guard_permits_offline_state_db_with_root_ownership_proof() {
    let source = "fn offline_ok(owner: &RootOwnershipGuard) {\n\
                  let _ = crate::daemon::offline_state_db::get_build(owner.state_db_proof(), &db, 1);\n\
                  let _ = crate::daemon::offline_state_db::cook_evict_pass(owner.state_db_proof(), paths, cfg);\n\
                  }\n";
    assert!(validate_source("soldr-cli/src/gc/auto.rs", source).is_ok());
}

#[test]
fn guard_permits_split_test_leaves() {
    let source = "fn seed() { crate::daemon::db::upsert_build(&db_path, &record).unwrap(); }";
    assert!(validate_source("soldr-cli/src/logs_cmd_tests.rs", source).is_ok());
    assert!(
        validate_source("soldr-cli/src/logs_cmd.rs", source).is_err(),
        "the same opener must remain forbidden in a production leaf"
    );
}
