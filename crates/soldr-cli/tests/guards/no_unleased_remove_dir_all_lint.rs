//! soldr#5326 (meta soldr#5325): a cache directory is removed through
//! `cache_lib::artifact_lease::delete_artifact`, which holds the lease,
//! re-checks under it and renames before it removes.
//!
//! This is a static source lint over production code: every function that
//! names `remove_dir_all` must be listed here. **Do not add to
//! [`NOT_YET_LEASED`]** for a cache, store or `target/` path; call
//! `delete_artifact`. The one honest addition is a temporary directory that
//! this process created and nobody else can name. Moving a function off the
//! list is how the sub-issues of soldr#5325 finish; a stale entry fails too.
//! The list names functions, so it is not a count that a new call could hide
//! behind in an unrelated file.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use crate::common;

/// The module that implements the guarded delete.
const GUARDED_DELETE: (&str, &str) = (
    "crates/soldr-cache/src/cache_lib/artifact_lease.rs",
    "remove_tree",
);

/// Production users that predate the lease module, as `(file, function)`.
const NOT_YET_LEASED: &[(&str, &str)] = &[
    (
        "crates/soldr-cache/src/cache_lib/cargo_target_gc.rs",
        "sweep_candidate",
    ),
    (
        "crates/soldr-cache/src/cache_lib/cook_gc.rs",
        "remove_unpacked_base",
    ),
    (
        "crates/soldr-cache/src/cache_lib/dylint_libraries_gc.rs",
        "evict_entry",
    ),
    (
        "crates/soldr-cache/src/cache_lib/dylint_libraries_gc.rs",
        "evict_inner_variant_dir",
    ),
    ("crates/soldr-cache/src/cache_lib/gc.rs", "purge_one"),
    (
        "crates/soldr-cache/src/cache_lib/gc.rs",
        "delete_candidate_dir",
    ),
    (
        "crates/soldr-cache/src/cache_lib/gc.rs",
        "detach_candidate_dir",
    ),
    (
        "crates/soldr-cache/src/cache_lib/gc.rs",
        "reclaim_detached_candidate",
    ),
    (
        "crates/soldr-cache/src/cache_lib/load_replay.rs",
        "apply_cache_tombstones",
    ),
    (
        "crates/soldr-cache/src/cache_lib/pep517_gc.rs",
        "sweep_root",
    ),
    (
        "crates/soldr-cache/src/cache_lib/prune_target.rs",
        "delete_entry",
    ),
    (
        "crates/soldr-cache/src/cache_lib/retired_versions_gc.rs",
        "evict_retired_dir",
    ),
    ("crates/soldr-cache/src/cache_lib/snapshot_store.rs", "gc"),
    (
        "crates/soldr-cache/src/cache_lib/strip_target.rs",
        "delete_entry",
    ),
    (
        "crates/soldr-cache/src/cache_lib/trash_gc.rs",
        "sweep_trash_yielding",
    ),
    (
        "crates/soldr-cli/src/blessed_build.rs",
        "sweep_mismatched_cmake_build_dirs",
    ),
    ("crates/soldr-cli/src/broker_daemon_disk.rs", "remove_entry"),
    (
        "crates/soldr-cli/src/build_from_source_cmd.rs",
        "execute_plan",
    ),
    ("crates/soldr-cli/src/cc_clang_cross.rs", "write_drivers"),
    ("crates/soldr-cli/src/cook_watchdog_dump.rs", "prune_dumps"),
    (
        "crates/soldr-cli/src/dylint_library_store.rs",
        "link_libraries_dir",
    ),
    (
        "crates/soldr-cli/src/dylint_library_store.rs",
        "retire_duplicate_real_variant_dir",
    ),
    (
        "crates/soldr-cli/src/dylint_library_store.rs",
        "scrub_promoted_build_script_fingerprints",
    ),
    (
        "crates/soldr-cli/src/dylint_library_store_gc.rs",
        "prune_with_decisions",
    ),
    (
        "crates/soldr-cli/src/dylint_library_store_handoff.rs",
        "prune",
    ),
    (
        "crates/soldr-cli/src/lint_steps_parallel.rs",
        "prune_ephemeral_target_dir",
    ),
    ("crates/soldr-cli/src/logs_retention.rs", "prune_history"),
    ("crates/soldr-cli/src/shim_dir.rs", "drop"),
    (
        "crates/soldr-cli/src/shim_dir.rs",
        "prune_stale_sibling_shim_dirs",
    ),
    (
        "crates/soldr-cli/src/cache/mod.rs",
        "clear_zccache_cache_in",
    ),
    (
        "crates/soldr-cli/src/cache/mod.rs",
        "remove_soldr_artifact_dir",
    ),
    (
        "crates/soldr-cli/src/cache/release_worktree.rs",
        "release_worktree",
    ),
    (
        "crates/soldr-cli/src/cache/trim.rs",
        "remove_incremental_dirs",
    ),
    (
        "crates/soldr-cli/src/cargo_front_door/cook_sibling_seed.rs",
        "cleanup_stale_staging_dirs",
    ),
    (
        "crates/soldr-cli/src/cargo_front_door/environment_and_cleanup.rs",
        "cleanup_target_incremental_dirs_after_aborted_build",
    ),
    (
        "crates/soldr-cli/src/ci_test/test_pressure.rs",
        "remove_dir",
    ),
    ("crates/soldr-cli/src/gc/auto.rs", "sweep_stale_scratch"),
    ("crates/soldr-cli/src/gc/mod.rs", "remove_target_dir"),
    ("crates/soldr-cli/src/gc/orphan_roots.rs", "reclaim"),
    (
        "crates/soldr-cli/src/gc/purge.rs",
        "run_gc_purge_registry_src_command",
    ),
    (
        "crates/soldr-cli/src/gc/purge.rs",
        "run_gc_purge_git_checkouts_command",
    ),
    (
        "crates/soldr-cli/src/gc/purge.rs",
        "delete_path_within_target",
    ),
    ("crates/soldr-cli/src/gc/purge.rs", "delete_path"),
    (
        "crates/soldr-cli/src/gc/reclaim_remove.rs",
        "remove_reclaimed_dir",
    ),
    (
        "crates/soldr-cli/src/gc/stale_versions.rs",
        "sweep_stale_versions",
    ),
    ("crates/soldr-cli/src/install/cache.rs", "sweep_expired"),
    ("crates/soldr-cli/src/install/fill.rs", "drop"),
    ("crates/soldr-cli/src/install/fill.rs", "begin"),
    (
        "crates/soldr-cli-remote/src/attest_snapshot.rs",
        "remove_tree",
    ),
    ("crates/soldr-cli-remote/src/retention.rs", "collect"),
    (
        "crates/soldr-core/src/self_relocate.rs",
        "purge_stale_runtime_copies",
    ),
    (
        "crates/soldr-daemon/src/zccache_embedded_legacy.rs",
        "remove_retired_store",
    ),
    (
        "crates/soldr-daemon/src/daemon/history_gc.rs",
        "publish_or_discard",
    ),
    (
        "crates/soldr-daemon/src/daemon/history_gc.rs",
        "sweep_presized",
    ),
    (
        "crates/soldr-daemon/src/daemon/history_gc.rs",
        "sweep_with_ops",
    ),
    (
        "crates/soldr-daemon/src/daemon/unit_memory_kv.rs",
        "open_or_recover",
    ),
    (
        "crates/soldr-fetch/src/fetch/apple_sdk.rs",
        "fetch_managed_sdk",
    ),
    (
        "crates/soldr-fetch/src/fetch/gnu_linux_toolchain.rs",
        "ensure",
    ),
    ("crates/soldr-fetch/src/fetch/llvm.rs", "clear_install_path"),
    ("crates/soldr-fetch/src/fetch/llvm.rs", "promote_llvm_tree"),
    (
        "crates/soldr-fetch/src/fetch/toolchain_packaged.rs",
        "evict_cached_dylint_driver",
    ),
    (
        "crates/soldr-fetch/src/fetch/uv_env.rs",
        "remove_stale_env_entry",
    ),
    ("crates/soldr-fetch/src/fetch/zig.rs", "install_pinned_zig"),
    ("crates/soldr-fetch/src/fetch/zig.rs", "install_zig_archive"),
    (
        "crates/soldr-fetch/src/fetch/extract_cache/maintenance.rs",
        "remove_entry",
    ),
    (
        "crates/soldr-fetch/src/fetch/stream_download/proxy/actions_cache.rs",
        "local",
    ),
    (
        "crates/soldr-nextest-wrapper/src/main.rs",
        "remove_private_dir",
    ),
    (
        "crates/soldr-platform/src/platform_win/fs/links.rs",
        "materialize",
    ),
];

/// Production files that may hand `delete_artifact` a re-check holding
/// nothing. A `target/` never may: use `target_lease::delete_target`. Add a
/// file only for an artifact that has no other in-use signal to hold.
const HOLDS_NOTHING_ALLOWED: &[&str] = &[];

fn holds_nothing(text: &str) -> bool {
    crate::cfg_test_strip::strip_cfg_test_items(text)
        .lines()
        .any(|line| {
            let line = line.trim();
            !line.starts_with("//") && line.contains("Recheck::Delete(())")
        })
}

fn walk_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if path.is_dir() {
            if !matches!(
                name.as_str(),
                "tests" | "target" | "benches" | "fixtures" | "examples"
            ) {
                walk_rs_files(&path, out);
            }
        } else if name.ends_with(".rs")
            && name != "tests.rs"
            && !name.ends_with("_tests.rs")
            && !name.ends_with("_test.rs")
        {
            out.push(path);
        }
    }
}

/// The name of the function a `fn` line declares.
fn declared_fn(line: &str) -> Option<&str> {
    let mut words = line.split_whitespace();
    loop {
        match words.next()? {
            "fn" => break,
            "const" | "async" | "unsafe" | "extern" | "\"C\"" => {}
            word if word.starts_with("pub") || word.ends_with(')') => {}
            _ => return None,
        }
    }
    let name = words.next()?;
    let end = name.find(|c: char| !c.is_alphanumeric() && c != '_');
    Some(&name[..end.unwrap_or(name.len())])
}

/// Functions in the production part of `text` that name `remove_dir_all`,
/// whether they call it or pass it along.
fn removing_functions(text: &str) -> BTreeSet<String> {
    let mut current = "<file>";
    let mut found = BTreeSet::new();
    let production = crate::cfg_test_strip::strip_cfg_test_items(text);
    for line in production.lines() {
        let line = line.trim();
        if line.starts_with("//") {
            continue;
        }
        if let Some(name) = declared_fn(line) {
            current = name;
        }
        if line.contains("remove_dir_all") {
            found.insert(current.to_string());
        }
    }
    found
}

fn production_sources() -> Vec<(String, String)> {
    let root = common::workspace_root();
    let mut files = Vec::new();
    walk_rs_files(&root.join("crates"), &mut files);
    assert!(!files.is_empty(), "found no sources to scan");
    files
        .into_iter()
        .map(|path| {
            let rel = path
                .strip_prefix(&root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            (rel, fs::read_to_string(&path).unwrap())
        })
        .collect()
}

fn production_users() -> BTreeSet<(String, String)> {
    let mut users = BTreeSet::new();
    for (rel, text) in production_sources() {
        for name in removing_functions(&text) {
            users.insert((rel.clone(), name));
        }
    }
    users
}

#[test]
fn a_deletion_that_holds_nothing_is_refused() {
    let found: Vec<_> = production_sources()
        .into_iter()
        .filter(|(_, text)| holds_nothing(text))
        .map(|(rel, _)| rel)
        .filter(|rel| !HOLDS_NOTHING_ALLOWED.contains(&rel.as_str()))
        .collect();
    assert!(
        found.is_empty(),
        "soldr#5326: a re-check must hold what marks the artifact in use; for a \
         target/ call target_lease::delete_target: {found:#?}"
    );
    assert!(holds_nothing("fn a() {\n    Ok(Recheck::Delete(()))\n}\n"));
    assert!(!holds_nothing(
        "// Recheck::Delete(())\nRecheck::Delete(guard)\n"
    ));
}

fn listed() -> BTreeSet<(String, String)> {
    NOT_YET_LEASED
        .iter()
        .chain([&GUARDED_DELETE])
        .map(|(file, name)| (file.to_string(), name.to_string()))
        .collect()
}

#[test]
fn a_new_remove_dir_all_user_is_refused() {
    let listed = listed();
    let users = production_users();
    let new: Vec<_> = users.difference(&listed).collect();
    assert!(
        new.is_empty(),
        "soldr#5326: remove cache directories with \
         cache_lib::artifact_lease::delete_artifact, not remove_dir_all: {new:#?}"
    );
}

#[test]
fn the_list_has_no_stale_entries() {
    let listed = listed();
    let users = production_users();
    let stale: Vec<_> = listed.difference(&users).collect();
    assert!(stale.is_empty(), "drop these from the list: {stale:#?}");
}

#[test]
fn the_scan_sees_calls_and_passed_functions_but_not_test_modules() {
    let text = "\
#[cfg(test)]
fn early_helper() { std::fs::remove_dir_all(p); }

pub(crate) fn a() {
    std::fs::remove_dir_all(p)?;
}
// remove_dir_all
fn b<T>() {
    run(std::fs::remove_dir_all)
}
#[cfg(test)]
mod tests {
    fn c() { remove_dir_all(p) }
}
";
    let found: Vec<_> = removing_functions(text).into_iter().collect();
    assert_eq!(found, ["a", "b"]);
}
