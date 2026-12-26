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

/// What a listed function removes. There is no kind for "a whole `target/`,
/// that is fine": a new deleter of one calls `target_lease::delete_target`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Removes {
    /// A cache, store, staging or temporary folder.
    NotATarget,
    /// Parts of a `target/`, never the folder itself.
    InsideATarget,
    /// A soldr root, after `target_lease::lock_root_for_deletion` moved it aside.
    LeasedSoldrRoot,
    /// A whole `target/` that still goes without `delete_target` (soldr#5327).
    /// [`WHOLE_TARGETS_LEFT`] pins these: the list only shrinks.
    WholeTarget,
}
use Removes::{InsideATarget, LeasedSoldrRoot, NotATarget, WholeTarget};

struct Unleased(&'static str, &'static str, Removes);

/// Production users that do not delete through the lease module.
const NOT_YET_LEASED: &[Unleased] = &[
    Unleased(
        "crates/soldr-cache/src/cache_lib/cargo_target_gc.rs",
        "sweep_candidate",
        WholeTarget,
    ),
    Unleased(
        "crates/soldr-cache/src/cache_lib/cook_gc.rs",
        "remove_unpacked_base",
        NotATarget,
    ),
    Unleased(
        "crates/soldr-cache/src/cache_lib/dylint_libraries_gc.rs",
        "evict_entry",
        NotATarget,
    ),
    Unleased(
        "crates/soldr-cache/src/cache_lib/dylint_libraries_gc.rs",
        "evict_inner_variant_dir",
        NotATarget,
    ),
    Unleased(
        "crates/soldr-cache/src/cache_lib/load_replay.rs",
        "apply_cache_tombstones",
        NotATarget,
    ),
    Unleased(
        "crates/soldr-cache/src/cache_lib/pep517_gc.rs",
        "sweep_root",
        WholeTarget,
    ),
    Unleased(
        "crates/soldr-cache/src/cache_lib/prune_target.rs",
        "delete_entry",
        InsideATarget,
    ),
    Unleased(
        "crates/soldr-cache/src/cache_lib/retired_versions_gc.rs",
        "evict_retired_dir",
        NotATarget,
    ),
    Unleased(
        "crates/soldr-cache/src/cache_lib/snapshot_store.rs",
        "gc",
        NotATarget,
    ),
    Unleased(
        "crates/soldr-cache/src/cache_lib/strip_target.rs",
        "delete_entry",
        InsideATarget,
    ),
    Unleased(
        "crates/soldr-cache/src/cache_lib/trash_gc.rs",
        "sweep_trash",
        NotATarget,
    ),
    Unleased(
        "crates/soldr-cli/src/blessed_build.rs",
        "sweep_mismatched_cmake_build_dirs",
        InsideATarget,
    ),
    Unleased(
        "crates/soldr-cli/src/broker_daemon_disk.rs",
        "remove_entry",
        NotATarget,
    ),
    Unleased(
        "crates/soldr-cli/src/build_from_source_cmd.rs",
        "execute_plan",
        NotATarget,
    ),
    Unleased(
        "crates/soldr-cli/src/cc_clang_cross.rs",
        "write_drivers",
        NotATarget,
    ),
    Unleased(
        "crates/soldr-cli/src/dylint_library_store.rs",
        "link_libraries_dir",
        NotATarget,
    ),
    Unleased(
        "crates/soldr-cli/src/dylint_library_store.rs",
        "retire_duplicate_real_variant_dir",
        NotATarget,
    ),
    Unleased(
        "crates/soldr-cli/src/dylint_library_store.rs",
        "scrub_promoted_build_script_fingerprints",
        NotATarget,
    ),
    Unleased(
        "crates/soldr-cli/src/dylint_library_store_gc.rs",
        "prune_with_decisions",
        NotATarget,
    ),
    Unleased(
        "crates/soldr-cli/src/lint_steps_parallel.rs",
        "prune_ephemeral_target_dir",
        WholeTarget,
    ),
    Unleased(
        "crates/soldr-cli/src/logs_retention.rs",
        "prune_history",
        NotATarget,
    ),
    Unleased("crates/soldr-cli/src/shim_dir.rs", "drop", NotATarget),
    Unleased(
        "crates/soldr-cli/src/shim_dir.rs",
        "prune_stale_sibling_shim_dirs",
        NotATarget,
    ),
    Unleased(
        "crates/soldr-cli/src/cache/mod.rs",
        "clear_zccache_cache_in",
        NotATarget,
    ),
    Unleased(
        "crates/soldr-cli/src/cache/mod.rs",
        "remove_soldr_artifact_dir",
        NotATarget,
    ),
    Unleased(
        "crates/soldr-cli/src/cache/release_worktree.rs",
        "release_worktree",
        WholeTarget,
    ),
    Unleased(
        "crates/soldr-cli/src/cache/trim.rs",
        "remove_incremental_dirs",
        InsideATarget,
    ),
    Unleased(
        "crates/soldr-cli/src/cargo_front_door/cook_sibling_seed.rs",
        "cleanup_stale_staging_dirs",
        NotATarget,
    ),
    Unleased(
        "crates/soldr-cli/src/cargo_front_door/environment_and_cleanup.rs",
        "cleanup_target_incremental_dirs_after_aborted_build",
        InsideATarget,
    ),
    Unleased(
        "crates/soldr-cli/src/ci_test/test_pressure.rs",
        "remove_dir",
        NotATarget,
    ),
    Unleased(
        "crates/soldr-cli/src/gc/auto.rs",
        "sweep_stale_scratch",
        NotATarget,
    ),
    Unleased(
        "crates/soldr-cli/src/gc/orphan_roots.rs",
        "reclaim",
        LeasedSoldrRoot,
    ),
    Unleased(
        "crates/soldr-cli/src/gc/purge.rs",
        "run_gc_purge_registry_src_command",
        NotATarget,
    ),
    Unleased(
        "crates/soldr-cli/src/gc/purge.rs",
        "run_gc_purge_git_checkouts_command",
        NotATarget,
    ),
    Unleased(
        "crates/soldr-cli/src/gc/purge.rs",
        "delete_path_within_target",
        InsideATarget,
    ),
    Unleased(
        "crates/soldr-cli/src/gc/purge.rs",
        "delete_path",
        InsideATarget,
    ),
    Unleased(
        "crates/soldr-cli/src/gc/stale_versions.rs",
        "sweep_stale_versions",
        NotATarget,
    ),
    Unleased(
        "crates/soldr-cli/src/install/cache.rs",
        "sweep_expired",
        NotATarget,
    ),
    Unleased("crates/soldr-cli/src/install/fill.rs", "drop", NotATarget),
    Unleased("crates/soldr-cli/src/install/fill.rs", "begin", NotATarget),
    Unleased(
        "crates/soldr-cli-remote/src/attest_snapshot.rs",
        "remove_tree",
        NotATarget,
    ),
    Unleased(
        "crates/soldr-cli-remote/src/retention.rs",
        "collect",
        NotATarget,
    ),
    Unleased(
        "crates/soldr-core/src/self_relocate.rs",
        "purge_stale_runtime_copies",
        NotATarget,
    ),
    Unleased(
        "crates/soldr-daemon/src/zccache_embedded_legacy.rs",
        "remove_retired_store",
        NotATarget,
    ),
    Unleased(
        "crates/soldr-daemon/src/daemon/history_gc.rs",
        "publish_or_discard",
        NotATarget,
    ),
    Unleased(
        "crates/soldr-daemon/src/daemon/history_gc.rs",
        "sweep_with_ops",
        NotATarget,
    ),
    Unleased(
        "crates/soldr-daemon/src/daemon/unit_memory_kv.rs",
        "open_or_recover",
        NotATarget,
    ),
    Unleased(
        "crates/soldr-fetch/src/fetch/apple_sdk.rs",
        "fetch_managed_sdk",
        NotATarget,
    ),
    Unleased(
        "crates/soldr-fetch/src/fetch/archive.rs",
        "promote_staged_tool_dir",
        NotATarget,
    ),
    Unleased(
        "crates/soldr-fetch/src/fetch/gnu_linux_toolchain.rs",
        "ensure",
        NotATarget,
    ),
    Unleased(
        "crates/soldr-fetch/src/fetch/llvm.rs",
        "clear_install_path",
        NotATarget,
    ),
    Unleased(
        "crates/soldr-fetch/src/fetch/llvm.rs",
        "promote_llvm_tree",
        NotATarget,
    ),
    Unleased(
        "crates/soldr-fetch/src/fetch/toolchain_packaged.rs",
        "evict_cached_dylint_driver",
        NotATarget,
    ),
    Unleased(
        "crates/soldr-fetch/src/fetch/uv_env.rs",
        "provision_pypi_tool_via_uv",
        NotATarget,
    ),
    Unleased(
        "crates/soldr-fetch/src/fetch/zig.rs",
        "install_pinned_zig",
        NotATarget,
    ),
    Unleased(
        "crates/soldr-fetch/src/fetch/zig.rs",
        "install_zig_archive",
        NotATarget,
    ),
    Unleased(
        "crates/soldr-fetch/src/fetch/extract_cache/maintenance.rs",
        "remove_entry",
        NotATarget,
    ),
    Unleased(
        "crates/soldr-fetch/src/fetch/stream_download/proxy/actions_cache.rs",
        "local",
        NotATarget,
    ),
    Unleased(
        "crates/soldr-nextest-wrapper/src/main.rs",
        "remove_private_dir",
        NotATarget,
    ),
    Unleased(
        "crates/soldr-platform/src/platform_win/fs/links.rs",
        "materialize",
        NotATarget,
    ),
    Unleased(
        "crates/soldr-cli/src/gc/reclaim_remove.rs",
        "remove_reclaimed_dir",
        LeasedSoldrRoot,
    ),
    Unleased(
        "crates/soldr-daemon/src/daemon/history_gc.rs",
        "sweep_presized",
        NotATarget,
    ),
];

/// The whole-`target/` deleters that have not moved yet. Never add one.
const WHOLE_TARGETS_LEFT: &[&str] = &[
    "prune_ephemeral_target_dir",
    "release_worktree",
    "sweep_candidate",
    "sweep_root",
];

/// Production files that may hand `delete_artifact` a re-check holding
/// nothing. A `target/` never may: use `target_lease::delete_target`. Add a
/// file only for an artifact that has no other in-use signal to hold.
const HOLDS_NOTHING_ALLOWED: &[&str] = &[];

fn holds_nothing(text: &str) -> bool {
    common::production_lines(text).iter().any(|line| {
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
    for line in common::production_lines(text) {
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
        .map(|Unleased(file, name, _)| (*file, *name))
        .chain([GUARDED_DELETE])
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
fn no_new_whole_target_deleter_is_listed() {
    let mut whole: Vec<_> = NOT_YET_LEASED
        .iter()
        .filter(|Unleased(_, _, removes)| *removes == WholeTarget)
        .map(|Unleased(_, name, _)| *name)
        .collect();
    whole.sort_unstable();
    assert_eq!(
        whole, WHOLE_TARGETS_LEFT,
        "soldr#5327: remove a whole target/ with target_lease::delete_target"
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
    let text = "pub(crate) fn a() {\n    std::fs::remove_dir_all(p)?;\n}\n// remove_dir_all\nfn b<T>() {\n    run(std::fs::remove_dir_all)\n}\n#[cfg(test)]\nmod tests {\n    fn c() { remove_dir_all(p) }\n}\n";
    let found: Vec<_> = removing_functions(text).into_iter().collect();
    assert_eq!(found, ["a", "b"]);
}
