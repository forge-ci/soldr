use rustc_errors::DiagDecorator;
use rustc_hir::def_id::LocalDefId;
use rustc_hir::intravisit::FnKind;
use rustc_hir::{Body, FnDecl, Item, ItemKind, TraitFn, TraitItemKind};
use rustc_lint::{LateContext, LintContext};
use rustc_middle::ty;
use rustc_span::Span;

use crate::late_pass::{normalized_filename, path_ends_with};

crate::declare_lint! {
    /// ### What it does
    ///
    /// Rejects new production functions and methods in `crates/*/src/`
    /// returning `Result<_, String>` (including `std::result::Result<_, String>`,
    /// `core::result::Result<_, String>`, type aliases expanding to
    /// `Result<_, String>`, and `async fn` returning `Result<_, String>`)
    /// (soldr#5753).
    ///
    /// ### Why is this bad?
    ///
    /// Stringly error returns collapse distinct failure modes into opaque text,
    /// prevent exhaustive matching and structured exit-code mapping, and force
    /// callers to string-match error messages.
    ///
    /// ### Known good pattern
    ///
    /// Define a small typed error enum (with `thiserror::Error` or manual
    /// `Display` + `std::error::Error`) or reuse `SoldrError` / domain errors.
    pub BAN_RESULT_ERR_STRING,
    Deny,
    "use a typed error enum instead of returning `Result<_, String>`"
}

/// Pre-existing `Result<_, String>` production functions/methods (zero slack —
/// enforced bidirectionally by
/// `legacy_result_err_string_allowlist_has_no_stale_or_duplicate_entries`).
///
/// Burned-down crates (`soldr-platform`, `soldr-core`, `soldr-ui`,
/// `soldr-nextest-wrapper`, `soldr-cli-build`) are pinned to **0** entries.
const LEGACY_RESULT_ERR_STRING_ALLOWLIST: &[(&str, &str)] = &[
    // soldr-cache
    ("crates/soldr-cache/src/cache_lib/gc.rs", "parse_duration"),
    ("crates/soldr-cache/src/cache_lib/gc.rs", "parse_size"),
    (
        "crates/soldr-cache/src/cache_lib/load_replay.rs",
        "restore_one_symlink",
    ),
    (
        "crates/soldr-cache/src/cache_lib/tools/archive/manifest.rs",
        "new",
    ),
    (
        "crates/soldr-cache/src/cache_lib/tools/archive/manifest.rs",
        "parse",
    ),
    (
        "crates/soldr-cache/src/cache_lib/tools/erofs/manifest.rs",
        "new",
    ),
    (
        "crates/soldr-cache/src/cache_lib/tools/native/manifest.rs",
        "new",
    ),
    (
        "crates/soldr-cache/src/cache_lib/tools/native/manifest.rs",
        "parse",
    ),
    (
        "crates/soldr-cache/src/cache_lib/zstd_level.rs",
        "parse_zstd_level",
    ),
    // soldr-cli
    (
        "crates/soldr-cli/src/blessed_build/links_provider.rs",
        "links_map",
    ),
    (
        "crates/soldr-cli/src/blessed_build/links_provider.rs",
        "links_map_from_metadata_json",
    ),
    (
        "crates/soldr-cli/src/blessed_build/links_provider.rs",
        "probe_links_map",
    ),
    (
        "crates/soldr-cli/src/blessed_build/links_provider.rs",
        "run_metadata_probe",
    ),
    (
        "crates/soldr-cli/src/broker_launcher.rs",
        "adopt_existing_control_route",
    ),
    (
        "crates/soldr-cli/src/broker_launcher.rs",
        "adopt_existing_control_route_keyed",
    ),
    (
        "crates/soldr-cli/src/broker_spawn.rs",
        "broker_endpoint_diagnostics",
    ),
    (
        "crates/soldr-cli/src/broker_spawn.rs",
        "ensure_stable_broker_ready",
    ),
    (
        "crates/soldr-cli/src/broker_spawn.rs",
        "retire_admission_endpoint",
    ),
    (
        "crates/soldr-cli/src/broker_spawn.rs",
        "retire_mismatched_broker",
    ),
    (
        "crates/soldr-cli/src/broker_spawn.rs",
        "test_mark_replacement_ready_after_wait",
    ),
    (
        "crates/soldr-cli/src/broker_spawn.rs",
        "test_pause_after_lease_acquired",
    ),
    (
        "crates/soldr-cli/src/broker_spawn.rs",
        "wait_for_stable_broker",
    ),
    (
        "crates/soldr-cli/src/broker_spawn.rs",
        "write_test_replacement_ready_marker",
    ),
    ("crates/soldr-cli/src/broker_spawn_staging.rs", "copy"),
    (
        "crates/soldr-cli/src/broker_spawn_staging.rs",
        "materialize_staged_image",
    ),
    (
        "crates/soldr-cli/src/broker_spawn_staging.rs",
        "same_file_contents",
    ),
    (
        "crates/soldr-cli/src/broker_spawn_staging.rs",
        "stage_broker_image",
    ),
    (
        "crates/soldr-cli/src/gc/auto.rs",
        "run_offline_daemon_event_prune",
    ),
    (
        "crates/soldr-cli/src/gc/rustup_toolchain.rs",
        "uninstall_toolchain",
    ),
    ("crates/soldr-cli/src/linker_shim.rs", "pick_after_managed"),
    (
        "crates/soldr-cli/src/llvm_fetch_wait.rs",
        "gate_linking_compile",
    ),
    ("crates/soldr-cli/src/llvm_fetch_wait.rs", "gate_with"),
    ("crates/soldr-cli/src/proxy_cmd.rs", "parse_size"),
    (
        "crates/soldr-cli/src/pyo3_detect.rs",
        "detect_from_metadata_json",
    ),
    (
        "crates/soldr-cli/src/pyo3_detect.rs",
        "detect_workspace_pyo3",
    ),
    (
        "crates/soldr-cli/src/reentrancy_guard/mode.rs",
        "from_env_value",
    ),
    ("crates/soldr-cli/src/save_load.rs", "absolute_lexical_path"),
    (
        "crates/soldr-cli/src/save_load.rs",
        "apply_private_session_cache_dir_default",
    ),
    (
        "crates/soldr-cli/src/save_load.rs",
        "apply_private_session_cache_dir_default_load",
    ),
    (
        "crates/soldr-cli/src/save_load.rs",
        "archive_contains_embedded_cache",
    ),
    ("crates/soldr-cli/src/save_load.rs", "path_for_containment"),
    (
        "crates/soldr-cli/src/save_load.rs",
        "quiesce_embedded_daemon",
    ),
    (
        "crates/soldr-cli/src/save_load.rs",
        "quiesce_embedded_state_before_save",
    ),
    ("crates/soldr-cli/src/save_load.rs", "resolve_save_profile"),
    (
        "crates/soldr-cli/src/save_load_snapshot.rs",
        "archive_cache_prefix",
    ),
    ("crates/soldr-cli/src/save_load_snapshot.rs", "prepare"),
    ("crates/soldr-cli/src/save_load_snapshot.rs", "restore"),
    (
        "crates/soldr-cli/src/shim_materialize.rs",
        "require_relocatable",
    ),
    ("crates/soldr-cli/src/soldr_main.rs", "collect_utf8_args"),
    (
        "crates/soldr-cli/src/toolchain_doctor.rs",
        "parse_rustc_sysroot_stdout",
    ),
    (
        "crates/soldr-cli/src/toolchain_doctor.rs",
        "query_rustc_sysroot",
    ),
    (
        "crates/soldr-cli/src/trampoline.rs",
        "build_and_write_sidecar",
    ),
    ("crates/soldr-cli/src/verdict/context.rs", "derive"),
    ("crates/soldr-cli/src/verdict/context.rs", "derive_crates"),
    ("crates/soldr-cli/src/verdict/context.rs", "derive_with_env"),
    ("crates/soldr-cli/src/verdict/context.rs", "discover"),
    ("crates/soldr-cli/src/verdict/crates.rs", "merkle"),
    ("crates/soldr-cli/src/verdict/crates.rs", "parse_metadata"),
    ("crates/soldr-cli/src/verdict/crates.rs", "visit"),
    (
        "crates/soldr-cli/src/verdict/gate.rs",
        "derive_crates_for_gate",
    ),
    ("crates/soldr-cli/src/verdict/key.rs", "common"),
    ("crates/soldr-cli/src/verdict/key.rs", "cwd_relative"),
    ("crates/soldr-cli/src/verdict/key.rs", "derive"),
    ("crates/soldr-cli/src/verdict/key.rs", "derive_crates"),
    ("crates/soldr-cli/src/verdict/key.rs", "discover"),
    ("crates/soldr-cli/src/verdict/key.rs", "globset"),
    ("crates/soldr-cli/src/verdict/key.rs", "identity_components"),
    ("crates/soldr-cli/src/verdict/key.rs", "input_entries"),
    ("crates/soldr-cli/src/verdict/key.rs", "new"),
    ("crates/soldr-cli/src/verdict/key.rs", "probe"),
    ("crates/soldr-cli/src/verdict/key.rs", "probe_command"),
    ("crates/soldr-cli/src/verdict/key.rs", "run_probe"),
    ("crates/soldr-cli/src/verdict/key.rs", "toolchain_identity"),
    ("crates/soldr-cli/src/verdict/profiles.rs", "check_rules"),
    ("crates/soldr-cli/src/wheel_bundle.rs", "read_bundle_config"),
    ("crates/soldr-cli/src/wrapper_role.rs", "capture"),
    // soldr-cli-remote
    (
        "crates/soldr-cli-remote/src/attestation_v2.rs",
        "verify_envelope",
    ),
    ("crates/soldr-cli-remote/src/cache_dag.rs", "assemble_bytes"),
    (
        "crates/soldr-cli-remote/src/cache_dag.rs",
        "compute_block_id",
    ),
    (
        "crates/soldr-cli-remote/src/cache_dag.rs",
        "delete_block_and_gc",
    ),
    ("crates/soldr-cli-remote/src/cache_dag.rs", "get_block"),
    ("crates/soldr-cli-remote/src/cache_dag.rs", "open"),
    ("crates/soldr-cli-remote/src/cache_dag.rs", "put_block"),
    ("crates/soldr-cli-remote/src/cache_dag.rs", "resolve_base"),
    ("crates/soldr-cli-remote/src/cache_dag.rs", "seal"),
    ("crates/soldr-cli-remote/src/cache_dag.rs", "verify"),
    (
        "crates/soldr-cli-remote/src/cache_dag.rs",
        "verify_for_block",
    ),
    ("crates/soldr-cli-remote/src/cache_peer_engine.rs", "accept"),
    ("crates/soldr-cli-remote/src/cache_peer_engine.rs", "verify"),
    (
        "crates/soldr-cli-remote/src/cache_wormhole.rs",
        "receive_once",
    ),
    (
        "crates/soldr-cli-remote/src/cache_wormhole.rs",
        "serve_once",
    ),
    ("crates/soldr-cli-remote/src/http_server.rs", "query_fields"),
    // soldr-daemon
    (
        "crates/soldr-daemon/src/daemon/build_session_ops.rs",
        "finalize_build_session",
    ),
    (
        "crates/soldr-daemon/src/daemon/event_batcher.rs",
        "checkpoint",
    ),
    (
        "crates/soldr-daemon/src/daemon/event_batcher.rs",
        "flush_batch",
    ),
    (
        "crates/soldr-daemon/src/daemon/event_batcher.rs",
        "settle_flush",
    ),
    ("crates/soldr-daemon/src/daemon/event_batcher.rs", "write"),
    (
        "crates/soldr-daemon/src/daemon/maintenance.rs",
        "run_manual_root",
    ),
    (
        "crates/soldr-daemon/src/daemon/target_touch_batcher.rs",
        "flush",
    ),
    (
        "crates/soldr-daemon/src/daemon/target_touch_batcher.rs",
        "flush_pending",
    ),
    (
        "crates/soldr-daemon/src/daemon/target_touch_batcher.rs",
        "shutdown",
    ),
    (
        "crates/soldr-daemon/src/daemon/target_touch_batcher.rs",
        "write",
    ),
    (
        "crates/soldr-daemon/src/daemon/unit_memory_history.rs",
        "flush",
    ),
    (
        "crates/soldr-daemon/src/daemon/unit_memory_history.rs",
        "ready",
    ),
    (
        "crates/soldr-daemon/src/daemon/unit_memory_history.rs",
        "shutdown",
    ),
    (
        "crates/soldr-daemon/src/daemon/unit_memory_history.rs",
        "write_batch",
    ),
    // soldr-fetch (owned by W2-3)
    (
        "crates/soldr-fetch/src/fetch/catalogue_json.rs",
        "reject_duplicate_json_keys",
    ),
    (
        "crates/soldr-fetch/src/fetch/catalogue_model.rs",
        "entry_from_v1_wire",
    ),
    (
        "crates/soldr-fetch/src/fetch/catalogue_model.rs",
        "entry_from_v2_wire",
    ),
    (
        "crates/soldr-fetch/src/fetch/catalogue_model.rs",
        "validate_part_urls",
    ),
    (
        "crates/soldr-fetch/src/fetch/catalogue_model.rs",
        "validate_publication_state_url",
    ),
    (
        "crates/soldr-fetch/src/fetch/catalogue_model.rs",
        "validate_unique_logical_rows",
    ),
    (
        "crates/soldr-fetch/src/fetch/catalogue_model.rs",
        "validate_url",
    ),
    (
        "crates/soldr-fetch/src/fetch/catalogue_model.rs",
        "validate_urls",
    ),
    (
        "crates/soldr-fetch/src/fetch/catalogue_model.rs",
        "validate_v2_direct_urls",
    ),
    (
        "crates/soldr-fetch/src/fetch/rustup_preseed.rs",
        "catalogue_manifest",
    ),
    (
        "crates/soldr-fetch/src/fetch/rustup_preseed.rs",
        "seed_from_catalogue",
    ),
    (
        "crates/soldr-fetch/src/fetch/segmented_download.rs",
        "fetch_segment_with_retries",
    ),
    (
        "crates/soldr-fetch/src/fetch/segmented_download.rs",
        "resolve_redirect_url",
    ),
    (
        "crates/soldr-fetch/src/fetch/segmented_download.rs",
        "run_all_segments",
    ),
    (
        "crates/soldr-fetch/src/fetch/segmented_download.rs",
        "send_with_hop_timeout",
    ),
    (
        "crates/soldr-fetch/src/fetch/segmented_download.rs",
        "validate_content_range",
    ),
    (
        "crates/soldr-fetch/src/fetch/stream_download/download_mirror.rs",
        "configured_mirror",
    ),
    (
        "crates/soldr-fetch/src/fetch/stream_download/download_mirror.rs",
        "parse_mirror",
    ),
    (
        "crates/soldr-fetch/src/fetch/stream_download/proxy/policy.rs",
        "parse",
    ),
    (
        "crates/soldr-fetch/src/fetch/stream_download/proxy/policy.rs",
        "parse_routes",
    ),
    (
        "crates/soldr-fetch/src/fetch/stream_download/proxy/routes.rs",
        "load",
    ),
    (
        "crates/soldr-fetch/src/fetch/stream_download/proxy/routes.rs",
        "parse",
    ),
    (
        "crates/soldr-fetch/src/fetch/toolchain_origin.rs",
        "parse_redirect_manifest",
    ),
    (
        "crates/soldr-fetch/src/fetch/toolchain_origin.rs",
        "validate_origin",
    ),
    (
        "crates/soldr-fetch/src/fetch/tools/aria2/manifest.rs",
        "new",
    ),
    ("crates/soldr-fetch/src/fetch/tools/curl/manifest.rs", "new"),
    (
        "crates/soldr-fetch/src/fetch/tools/uv_env/manifest.rs",
        "new",
    ),
    (
        "crates/soldr-fetch/src/fetch/tools/uv_env/manifest.rs",
        "parse",
    ),
    (
        "crates/soldr-fetch/src/fetch/tools/uv_env/manifest.rs",
        "validate_pypi_token",
    ),
];

pub(crate) fn check_fn<'tcx>(
    cx: &LateContext<'tcx>,
    kind: FnKind<'tcx>,
    decl: &'tcx FnDecl<'tcx>,
    _body: &'tcx Body<'tcx>,
    span: Span,
    def_id: LocalDefId,
) {
    if cx.sess().is_test_crate() {
        return;
    }
    let ident = match kind {
        FnKind::ItemFn(ident, ..) | FnKind::Method(ident, ..) => ident,
        FnKind::Closure => return,
    };
    check_fn_def(cx, def_id, ident.name.as_str(), decl.output.span(), span);
}

pub(crate) fn check_item<'tcx>(cx: &LateContext<'tcx>, item: &'tcx Item<'tcx>) {
    if cx.sess().is_test_crate() {
        return;
    }
    let ItemKind::Trait {
        items: trait_items, ..
    } = item.kind
    else {
        return;
    };
    for trait_item_ref in trait_items {
        let trait_item = cx.tcx.hir_trait_item(*trait_item_ref);
        if let TraitItemKind::Fn(sig, TraitFn::Required(_)) = trait_item.kind {
            check_fn_def(
                cx,
                trait_item.owner_id.def_id,
                trait_item.ident.name.as_str(),
                sig.decl.output.span(),
                trait_item.span,
            );
        }
    }
}

fn check_fn_def<'tcx>(
    cx: &LateContext<'tcx>,
    def_id: LocalDefId,
    fn_name: &str,
    diag_span: Span,
    file_span: Span,
) {
    let file = normalized_filename(cx, file_span);
    if !filename_is_in_scope(&file) {
        return;
    }
    let output = cx
        .tcx
        .fn_sig(def_id)
        .instantiate_identity()
        .skip_binder()
        .output();
    if !ty_is_result_err_string(cx, output) {
        return;
    }
    if is_allowlisted(&file, fn_name) {
        return;
    }
    emit(cx, diag_span, fn_name);
}

fn ty_is_result_err_string<'tcx>(cx: &LateContext<'tcx>, ty: ty::Ty<'tcx>) -> bool {
    match ty.kind() {
        ty::Adt(adt_def, args) => {
            let def_path = cx.get_def_path(adt_def.did());
            if !path_ends_with(&def_path, &["result", "Result"]) {
                return false;
            }
            let Some(err_ty) = args.get(1).and_then(|arg| arg.as_type()) else {
                return false;
            };
            is_string_ty(cx, err_ty)
        }
        ty::Alias(_, alias_ty) => {
            let ty::Opaque { def_id } = alias_ty.kind else {
                return false;
            };
            for clause in cx
                .tcx
                .item_bounds(def_id)
                .iter_instantiated(cx.tcx, alias_ty.args)
                .map(ty::Unnormalized::skip_norm_wip)
            {
                if let ty::ClauseKind::Projection(proj) = clause.kind().skip_binder() {
                    if let Some(out_ty) = proj.term.as_type() {
                        if ty_is_result_err_string(cx, out_ty) {
                            return true;
                        }
                    }
                }
            }
            false
        }
        _ => false,
    }
}

fn is_string_ty<'tcx>(cx: &LateContext<'tcx>, ty: ty::Ty<'tcx>) -> bool {
    let ty::Adt(adt_def, _) = ty.kind() else {
        return false;
    };
    let def_path = cx.get_def_path(adt_def.did());
    path_ends_with(&def_path, &["string", "String"])
}

fn is_allowlisted(normalized_file: &str, fn_name: &str) -> bool {
    LEGACY_RESULT_ERR_STRING_ALLOWLIST
        .iter()
        .any(|(file_suffix, allowed_fn)| {
            *allowed_fn == fn_name
                && (normalized_file == *file_suffix
                    || normalized_file.ends_with(&format!("/{file_suffix}")))
        })
}

fn emit(cx: &LateContext<'_>, span: Span, fn_name: &str) {
    let message = format!(
        "function `{fn_name}` returns `Result<_, String>`; define a typed error enum or use a \
         domain error type instead (soldr#5753)"
    );
    cx.opt_span_lint(
        BAN_RESULT_ERR_STRING,
        Some(span),
        DiagDecorator(move |diag| {
            diag.primary_message(message);
        }),
    );
}

fn filename_is_in_scope(normalized: &str) -> bool {
    if normalized.starts_with("ui/") || normalized.contains("/ui/") {
        return true;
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
    crate::test_ui("ban_result_err_string");
}

#[test]
fn legacy_result_err_string_allowlist_has_no_stale_or_duplicate_entries() {
    use std::collections::BTreeSet;
    use std::path::Path;

    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root");

    let mut seen = BTreeSet::new();
    for &(rel_path, fn_name) in LEGACY_RESULT_ERR_STRING_ALLOWLIST {
        assert!(
            seen.insert((rel_path, fn_name)),
            "duplicate LEGACY_RESULT_ERR_STRING_ALLOWLIST entry: ({rel_path}, {fn_name})"
        );
        let source = std::fs::read_to_string(repo_root.join(rel_path))
            .unwrap_or_else(|err| panic!("allowlisted file `{rel_path}` missing: {err}"));
        assert!(
            fn_has_result_err_string_sig(&source, fn_name),
            "stale LEGACY_RESULT_ERR_STRING_ALLOWLIST entry `({rel_path}, {fn_name})`: \
             function no longer returns `Result<_, String>`; remove it!"
        );
    }

    // Burned-down and clean crates pinned strictly to 0.
    for drained_prefix in [
        "crates/soldr-platform/",
        "crates/soldr-core/",
        "crates/soldr-ui/",
        "crates/soldr-nextest-wrapper/",
        "crates/soldr-cli-build/",
        "crates/soldr-cli-diagnostics/",
        "crates/soldr-agent/",
    ] {
        assert!(
            !LEGACY_RESULT_ERR_STRING_ALLOWLIST
                .iter()
                .any(|(path, _)| path.starts_with(drained_prefix)),
            "drained crate `{drained_prefix}` must stay pinned at 0 in LEGACY_RESULT_ERR_STRING_ALLOWLIST"
        );
    }
}

#[cfg(test)]
fn fn_has_result_err_string_sig(source: &str, fn_name: &str) -> bool {
    let needle = format!("fn {fn_name}");
    let mut rest = source;
    while let Some(idx) = rest.find(&needle) {
        let after = &rest[idx + needle.len()..];
        let boundary_ok = after
            .chars()
            .next()
            .is_some_and(|ch| matches!(ch, '(' | '<' | ' ' | '\t' | '\n' | '\r'));
        if boundary_ok {
            let mut paren = 0usize;
            let mut bracket = 0usize;
            let mut sig_end = after.len();
            for (pos, ch) in after.char_indices() {
                match ch {
                    '(' => paren += 1,
                    ')' => paren = paren.saturating_sub(1),
                    '[' => bracket += 1,
                    ']' => bracket = bracket.saturating_sub(1),
                    '{' | ';' if paren == 0 && bracket == 0 => {
                        sig_end = pos;
                        break;
                    }
                    _ => {}
                }
            }
            let sig = &after[..sig_end];
            if sig.contains("Result<") && sig.contains("String>") {
                return true;
            }
        }
        rest = after;
    }
    false
}
