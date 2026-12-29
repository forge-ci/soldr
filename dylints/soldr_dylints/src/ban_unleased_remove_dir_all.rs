use rustc_errors::DiagDecorator;
use rustc_hir::def::DefKind;
use rustc_lint::{LateContext, LintContext};

use crate::late_pass::{path_ends_with, ExprCtx};

crate::declare_lint! {
    /// ### What it does
    ///
    /// Rejects raw `std::fs::remove_dir_all` and `tokio::fs::remove_dir_all`
    /// in production `crates/*/src/` outside the blessed capability-gated owner
    /// helper `soldr_cache::cache_lib::artifact_lease::remove_dir_all_with_lease`
    /// (soldr#5753).
    ///
    /// ### Why is this bad?
    ///
    /// Unleased recursive directory deletion races concurrent builds, daemon
    /// sweeps, and cross-process cache readers. Every production recursive
    /// deletion must present a live, unforgeable `DeletionLeaseProof` minted
    /// from an exclusive lease or Cargo lock guard, or route through
    /// `artifact_lease::{delete_artifact, remove_dir_all_exclusive}` /
    /// `target_lease::delete_target`.
    pub BAN_UNLEASED_REMOVE_DIR_ALL,
    Deny,
    "use `artifact_lease::remove_dir_all_with_lease` (or `delete_artifact` / `delete_target`) with a live `DeletionLeaseProof` instead of raw `remove_dir_all`"
}

const BANNED_PATHS: &[&[&str]] = &[
    &["std", "fs", "remove_dir_all"],
    &["tokio", "fs", "remove_dir_all"],
    &["tokio", "fs", "remove_dir_all", "remove_dir_all"],
];

const BLESSED_OWNER: (&str, &str) = (
    "crates/soldr-cache/src/cache_lib/artifact_lease.rs",
    "remove_dir_all_with_lease",
);

/// Pre-existing unleased `remove_dir_all` sites (sibling-owned or leaf crates
/// below `soldr-cache`). Zero slack — enforced bidirectionally and kept in 1:1
/// parity with `crates/soldr-cli/tests/guards/no_unleased_remove_dir_all_lint.rs`.
const LEGACY_UNLEASED_REMOVE_DIR_ALL_ALLOWLIST: &[(&str, &str)] = &[
    ("crates/soldr-cache/src/cache_lib/snapshot_store.rs", "gc"),
    (
        "crates/soldr-cli/src/blessed_build.rs",
        "sweep_mismatched_cmake_build_dirs",
    ),
    (
        "crates/soldr-cli/src/cache/release_worktree.rs",
        "release_worktree",
    ),
    (
        "crates/soldr-core/src/self_relocate.rs",
        "purge_stale_runtime_copies",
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

pub(crate) fn check_expr(ctx: &ExprCtx<'_, '_>) {
    if !filename_is_in_scope(&ctx.file, ctx.is_test_crate) {
        return;
    }
    let Some(path) = ctx.def_path() else {
        return;
    };
    let Some(banned) = BANNED_PATHS
        .iter()
        .find(|suffix| path_ends_with(path, suffix))
    else {
        return;
    };
    let enclosing = enclosing_fn_name(ctx.cx, ctx.expr.hir_id);
    if let Some(ref fn_name) = enclosing {
        if matches_entry(&ctx.file, fn_name, BLESSED_OWNER)
            || LEGACY_UNLEASED_REMOVE_DIR_ALL_ALLOWLIST
                .iter()
                .any(|&entry| matches_entry(&ctx.file, fn_name, entry))
        {
            return;
        }
    }
    let api = if banned[0] == "tokio" {
        "tokio::fs::remove_dir_all"
    } else {
        "std::fs::remove_dir_all"
    };
    emit(ctx.cx, ctx.expr.span, api);
}

fn matches_entry(
    normalized_file: &str,
    fn_name: &str,
    (file_suffix, allowed_fn): (&str, &str),
) -> bool {
    allowed_fn == fn_name
        && (normalized_file == file_suffix || normalized_file.ends_with(&format!("/{file_suffix}")))
}

fn enclosing_fn_name(cx: &LateContext<'_>, hir_id: rustc_hir::HirId) -> Option<String> {
    let mut def_id = cx.tcx.hir_enclosing_body_owner(hir_id);
    loop {
        match cx.tcx.def_kind(def_id) {
            DefKind::Fn | DefKind::AssocFn => {
                return Some(cx.tcx.item_name(def_id.to_def_id()).as_str().to_string());
            }
            DefKind::Closure => {
                let parent = cx.tcx.local_parent(def_id);
                if parent == def_id {
                    return None;
                }
                def_id = parent;
            }
            _ => return None,
        }
    }
}

fn emit(cx: &LateContext<'_>, span: rustc_span::Span, api: &str) {
    let message = format!(
        "raw `{api}` is forbidden in production code; pass a live `DeletionLeaseProof` to \
         `artifact_lease::remove_dir_all_with_lease` (or use `remove_dir_all_exclusive`, \
         `delete_artifact`, or `target_lease::delete_target`) (soldr#5753)"
    );
    cx.opt_span_lint(
        BAN_UNLEASED_REMOVE_DIR_ALL,
        Some(span),
        DiagDecorator(move |diag| {
            diag.primary_message(message);
        }),
    );
}

fn filename_is_in_scope(normalized: &str, is_test_crate: bool) -> bool {
    if normalized.starts_with("ui/") || normalized.contains("/ui/") {
        return true;
    }
    if is_test_crate {
        return false;
    }
    let in_crates_src = (normalized.contains("/crates/") || normalized.starts_with("crates/"))
        && normalized.contains("/src/");
    if !in_crates_src {
        return false;
    }
    let is_test_file = normalized.ends_with("_tests.rs")
        || normalized.ends_with("_test.rs")
        || normalized.ends_with("/tests.rs")
        || normalized.contains("/tests/");
    !is_test_file
}

#[test]
fn ui() {
    crate::test_ui("ban_unleased_remove_dir_all");
}

#[test]
fn legacy_unleased_allowlist_has_no_stale_duplicates_and_matches_guard() {
    use std::collections::BTreeSet;
    use std::path::Path;

    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root");

    let mut seen = BTreeSet::new();
    for &(rel_path, fn_name) in LEGACY_UNLEASED_REMOVE_DIR_ALL_ALLOWLIST {
        assert!(
            seen.insert((rel_path, fn_name)),
            "duplicate LEGACY_UNLEASED_REMOVE_DIR_ALL_ALLOWLIST entry: ({rel_path}, {fn_name})"
        );
        let source = std::fs::read_to_string(repo_root.join(rel_path))
            .unwrap_or_else(|err| panic!("allowlisted file `{rel_path}` missing: {err}"));
        assert!(
            source.contains("remove_dir_all"),
            "stale LEGACY_UNLEASED_REMOVE_DIR_ALL_ALLOWLIST entry `({rel_path}, {fn_name})`: \
             file no longer calls `remove_dir_all`; remove it!"
        );
    }

    // Crates fully drained to 0 unleased remove_dir_all calls must stay at 0.
    for drained_prefix in [
        "crates/soldr-daemon/",
        "crates/soldr-cli-remote/",
        "crates/soldr-cli-diagnostics/",
        "crates/soldr-cli-build/",
        "crates/soldr-ui/",
        "crates/soldr-agent/",
    ] {
        assert!(
            !LEGACY_UNLEASED_REMOVE_DIR_ALL_ALLOWLIST
                .iter()
                .any(|(path, _)| path.starts_with(drained_prefix)),
            "drained crate `{drained_prefix}` must never re-enter LEGACY_UNLEASED_REMOVE_DIR_ALL_ALLOWLIST"
        );
    }

    // Enforce 1:1 parity with `no_unleased_remove_dir_all_lint.rs::NOT_YET_LEASED`.
    let guard_src = std::fs::read_to_string(
        repo_root.join("crates/soldr-cli/tests/guards/no_unleased_remove_dir_all_lint.rs"),
    )
    .expect("read no_unleased_remove_dir_all_lint.rs");
    let block = guard_src
        .split("const NOT_YET_LEASED: &[(&str, &str)] = &[")
        .nth(1)
        .and_then(|rest| rest.split("];").next())
        .expect("NOT_YET_LEASED array in guard");
    let mut guard_entries = BTreeSet::new();
    let mut quoted = Vec::new();
    let mut rest = block;
    while let Some(start) = rest.find('"') {
        let after = &rest[start + 1..];
        let end = after.find('"').expect("closing quote");
        quoted.push(after[..end].to_string());
        rest = &after[end + 1..];
    }
    assert_eq!(quoted.len() % 2, 0, "NOT_YET_LEASED pairs must be even");
    for pair in quoted.chunks_exact(2) {
        guard_entries.insert((pair[0].clone(), pair[1].clone()));
    }
    let dylint_entries: BTreeSet<(String, String)> = seen
        .into_iter()
        .map(|(p, f)| (p.to_string(), f.to_string()))
        .collect();
    assert_eq!(
        dylint_entries, guard_entries,
        "LEGACY_UNLEASED_REMOVE_DIR_ALL_ALLOWLIST drifted from no_unleased_remove_dir_all_lint.rs::NOT_YET_LEASED"
    );
}
