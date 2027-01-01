//! `ban_std_pathbuf` (soldr#5839): ban `std::path::PathBuf` outside the
//! canonical `NormalizedPath` implementation and the shrink-only legacy
//! allowlist.
//!
//! Catches all four `PathBuf` leak surfaces in one pass:
//! 1. Explicit `TyKind::Path` types (`PathBuf`, `Option<PathBuf>`,
//!    `Vec<PathBuf>`, `Result<PathBuf, E>`, `HashMap<PathBuf, V>`, struct/enum
//!    fields, fn params/returns, type alias RHS).
//! 2. Semantic `rustc_middle::ty` types in fn signatures, `async fn` opaque
//!    `Future::Output`, struct/enum fields, trait required methods, and
//!    `type` aliases (including `<Path as ToOwned>::Owned` and chained aliases).
//! 3. Explicit `std::path::PathBuf::*` associated paths/calls (`PathBuf::new`,
//!    `PathBuf::from`, `PathBuf::with_capacity`, etc.).
//! 4. Inferred `PathBuf` producers via `expr_ty(expr)` (`.to_path_buf()`,
//!    `.join()`, `.with_extension()`, `.with_file_name()`, `DirEntry::path()`,
//!    `std::env::{current_dir,current_exe,temp_dir}()`,
//!    `std::fs::{canonicalize,read_link}()`, `.into()` resolving to `PathBuf`)
//!    and inferred local bindings via `check_local` (`pat_ty(local.pat)`),
//!    skipping external macros, compiler desugarings, and plain local reads.

use std::cell::RefCell;
use std::collections::HashMap;

use rustc_errors::DiagDecorator;
use rustc_hir::def::{DefKind, Res};
use rustc_hir::def_id::LocalDefId;
use rustc_hir::intravisit::FnKind;
use rustc_hir::{
    AmbigArg, AssocItemConstraintKind, Body, ExprKind, FnDecl, FnRetTy, GenericArg, Item, ItemKind,
    LetStmt, QPath, Term, TraitFn, TraitItemKind, Ty, TyKind,
};
use rustc_lint::{LateContext, LintContext};
use rustc_middle::ty;
use rustc_span::{symbol::Symbol, Span};

use crate::late_pass::{normalized_filename, ExprCtx};

crate::declare_lint! {
    /// ### What it does
    ///
    /// Rejects `std::path::PathBuf` in production `crates/*/src/` sources —
    /// including explicit types, type aliases, `<Path as ToOwned>::Owned`,
    /// `async fn` returns, `PathBuf::*` calls, and inferred `PathBuf`
    /// expressions/bindings — outside the canonical `NormalizedPath`
    /// implementation and the zero-slack legacy allowlist (soldr#5839).
    ///
    /// ### Why is this bad?
    ///
    /// Raw `std::path::PathBuf` carries no normalization or lexical-hygiene
    /// invariant across platforms (Windows verbatim `\\?\` prefixes, mixed
    /// separators, case folding, trailing slashes, and `.`/`..` segments),
    /// causing subtle cache-key splits, containment bugs, and worktree/lease
    /// mismatches.
    ///
    /// ### Known good pattern
    ///
    /// Use `soldr_core::core::NormalizedPath` (or a validated domain newtype
    /// such as `WorkspaceRoot`, `WorkspaceRelPath`, `TargetDir`, or
    /// `CargoHomeDir`), or borrow `&Path` where ownership is unnecessary.
    pub BAN_STD_PATHBUF,
    Deny,
    "use `NormalizedPath` (or a validated domain path type) instead of `std::path::PathBuf` (soldr#5839)"
}

const MAX_TY_DEPTH: usize = 8;

/// Canonical `NormalizedPath` implementations that legitimately wrap an
/// internal `std::path::PathBuf`.
const PERMANENT_EXEMPTIONS: &[&str] = &[
    "crates/soldr-core/src/core/normalized_path.rs",
    "_vender/zccache/crates/zccache-core/src/path.rs",
    "crates/zccache-core/src/path.rs",
];

/// Pre-existing legacy `soldr` production files (zero slack — enforced
/// bidirectionally by unit tests in this module).
const LEGACY_ALLOWLIST: &str = include_str!("ban_std_pathbuf_allowlist.txt");

/// Pre-existing legacy `_vender/zccache` production files while `_vender/zccache`
/// remains vendored (zero slack — self-retires when `_vender/zccache` is
/// unvendored).
const LEGACY_ZCCACHE_ALLOWLIST: &str = include_str!("ban_std_pathbuf_zccache_allowlist.txt");

pub(crate) fn check_ty<'tcx>(cx: &LateContext<'tcx>, ty: &'tcx Ty<'tcx, AmbigArg>) {
    if cx.sess().is_test_crate() || should_skip_span(cx, ty.span) {
        return;
    }
    let file = callsite_filename(cx, ty.span);
    if !is_enforced_file(&file) {
        return;
    }
    if let TyKind::Path(qpath) = ty.kind {
        let res = cx.qpath_res(&qpath, ty.hir_id);
        if res_is_pathbuf(cx, res) {
            emit(cx, ty.span);
        }
    }
}

pub(crate) fn check_fn<'tcx>(
    cx: &LateContext<'tcx>,
    kind: FnKind<'tcx>,
    decl: &'tcx FnDecl<'tcx>,
    _body: &'tcx Body<'tcx>,
    span: Span,
    def_id: LocalDefId,
) {
    if cx.sess().is_test_crate() || should_skip_span(cx, span) {
        return;
    }
    if matches!(kind, FnKind::Closure) {
        return;
    }
    let file = callsite_filename(cx, span);
    if !is_enforced_file(&file) {
        return;
    }
    check_fn_sig_types(cx, def_id, decl);
}

pub(crate) fn check_item<'tcx>(cx: &LateContext<'tcx>, item: &'tcx Item<'tcx>) {
    if cx.sess().is_test_crate() || should_skip_span(cx, item.span) {
        return;
    }
    let file = callsite_filename(cx, item.span);
    if !is_enforced_file(&file) {
        return;
    }
    match item.kind {
        ItemKind::Struct(_, _, ref variant_data) => {
            for field in variant_data.fields() {
                if !should_skip_span(cx, field.ty.span)
                    && !hir_ty_explicitly_mentions_pathbuf(cx, field.ty)
                {
                    let sem_ty = cx
                        .tcx
                        .type_of(field.def_id)
                        .instantiate_identity()
                        .skip_normalization();
                    if ty_contains_pathbuf(cx, sem_ty, 0) {
                        emit(cx, field.ty.span);
                    }
                }
            }
        }
        ItemKind::Enum(_, _, ref enum_def) => {
            for variant in enum_def.variants {
                for field in variant.data.fields() {
                    if !should_skip_span(cx, field.ty.span)
                        && !hir_ty_explicitly_mentions_pathbuf(cx, field.ty)
                    {
                        let sem_ty = cx
                            .tcx
                            .type_of(field.def_id)
                            .instantiate_identity()
                            .skip_normalization();
                        if ty_contains_pathbuf(cx, sem_ty, 0) {
                            emit(cx, field.ty.span);
                        }
                    }
                }
            }
        }
        ItemKind::TyAlias(_, _, hir_ty) => {
            if !should_skip_span(cx, hir_ty.span) && !hir_ty_explicitly_mentions_pathbuf(cx, hir_ty)
            {
                let sem_ty = cx
                    .tcx
                    .type_of(item.owner_id.def_id)
                    .instantiate_identity()
                    .skip_normalization();
                if ty_contains_pathbuf(cx, sem_ty, 0) {
                    emit(cx, hir_ty.span);
                }
            }
        }
        ItemKind::Trait {
            items: trait_items, ..
        } => {
            for trait_item_ref in trait_items {
                let trait_item = cx.tcx.hir_trait_item(*trait_item_ref);
                if let TraitItemKind::Fn(sig, TraitFn::Required(_)) = trait_item.kind {
                    if !should_skip_span(cx, trait_item.span) {
                        check_fn_sig_types(cx, trait_item.owner_id.def_id, sig.decl);
                    }
                }
            }
        }
        _ => {}
    }
}

pub(crate) fn check_expr(ctx: &ExprCtx<'_, '_>) {
    if ctx.is_test_crate || should_skip_span(ctx.cx, ctx.expr.span) {
        return;
    }
    let (cx, expr) = (ctx.cx, ctx.expr);
    let callsite_file;
    let file = if expr.span.from_expansion() {
        callsite_file = callsite_filename(cx, expr.span);
        callsite_file.as_str()
    } else {
        ctx.file.as_str()
    };
    if !is_enforced_file(file) {
        return;
    }
    match expr.kind {
        ExprKind::Path(_) => {
            if let Some(path) = ctx.def_path() {
                if is_pathbuf_assoc_def_path(path) {
                    emit(cx, expr.span);
                }
            }
        }
        ExprKind::Call(callee, _) => {
            if let ExprKind::Path(qpath) = callee.kind {
                if let QPath::TypeRelative(self_ty, _) = qpath {
                    if hir_ty_explicitly_mentions_pathbuf(cx, self_ty) {
                        // Already diagnosed at `PathBuf` via `check_ty`.
                        return;
                    }
                }
                let res = cx.qpath_res(&qpath, callee.hir_id);
                if let Res::Def(def_kind, def_id) = res {
                    if matches!(def_kind, DefKind::Ctor(..)) {
                        // Tuple/variant constructors like `Ok(p)` / `Some(p)` only wrap
                        // an inner value that was already diagnosed at its origin.
                        return;
                    }
                    if cx.tcx.lang_items().from_residual_fn() == Some(def_id) {
                        return;
                    }
                    let path = cx.get_def_path(def_id);
                    if is_pathbuf_assoc_def_path(&path) {
                        // Already diagnosed at `callee` via the `ExprKind::Path` arm.
                        return;
                    }
                }
            }
            let expr_ty = cx.typeck_results().expr_ty(expr);
            if ty_contains_pathbuf(cx, expr_ty, 0) {
                emit(cx, expr.span);
            }
        }
        ExprKind::MethodCall(..) => {
            let expr_ty = cx.typeck_results().expr_ty(expr);
            if ty_contains_pathbuf(cx, expr_ty, 0) {
                emit(cx, expr.span);
            }
        }
        _ => {}
    }
}

pub(crate) fn check_local<'tcx>(cx: &LateContext<'tcx>, local: &'tcx LetStmt<'tcx>) {
    if cx.sess().is_test_crate()
        || should_skip_span(cx, local.span)
        || should_skip_span(cx, local.pat.span)
    {
        return;
    }
    let file = callsite_filename(cx, local.span);
    if !is_enforced_file(&file) {
        return;
    }
    if let Some(hir_ty) = local.ty {
        if hir_ty_explicitly_mentions_pathbuf(cx, hir_ty) {
            return;
        }
    }
    let pat_ty = cx.typeck_results().pat_ty(local.pat);
    if ty_contains_pathbuf(cx, pat_ty, 0) {
        emit(cx, local.pat.span);
    }
}

fn check_fn_sig_types<'tcx>(cx: &LateContext<'tcx>, def_id: LocalDefId, decl: &'tcx FnDecl<'tcx>) {
    let sig = cx.tcx.fn_sig(def_id).instantiate_identity().skip_binder();
    for (hir_ty, &sem_ty) in decl.inputs.iter().zip(sig.inputs().iter()) {
        if !should_skip_span(cx, hir_ty.span)
            && !hir_ty_explicitly_mentions_pathbuf(cx, hir_ty)
            && ty_contains_pathbuf(cx, sem_ty, 0)
        {
            emit(cx, hir_ty.span);
        }
    }
    if let FnRetTy::Return(ret_hir_ty) = decl.output {
        if !ret_hir_ty.span.in_external_macro(cx.sess().source_map())
            && !hir_ty_explicitly_mentions_pathbuf(cx, ret_hir_ty)
            && ty_contains_pathbuf(cx, sig.output(), 0)
        {
            emit(cx, decl.output.span());
        }
    }
}

fn should_skip_span(cx: &LateContext<'_>, span: Span) -> bool {
    span.desugaring_kind().is_some() || span.in_external_macro(cx.sess().source_map())
}

fn callsite_filename(cx: &LateContext<'_>, span: Span) -> String {
    normalized_filename(cx, span.source_callsite())
}

fn is_pathbuf_def_path(path: &[Symbol]) -> bool {
    path.len() == 3
        && path[0].as_str() == "std"
        && path[1].as_str() == "path"
        && path[2].as_str() == "PathBuf"
}

fn is_pathbuf_assoc_def_path(path: &[Symbol]) -> bool {
    path.len() > 3
        && path[0].as_str() == "std"
        && path[1].as_str() == "path"
        && path[2].as_str() == "PathBuf"
}

fn res_is_pathbuf(cx: &LateContext<'_>, res: Res) -> bool {
    match res {
        Res::Def(_, def_id) => is_pathbuf_def_path(&cx.get_def_path(def_id)),
        _ => false,
    }
}

fn hir_ty_explicitly_mentions_pathbuf<'tcx>(cx: &LateContext<'tcx>, ty: &'tcx Ty<'tcx>) -> bool {
    match ty.kind {
        TyKind::Path(qpath) => {
            if res_is_pathbuf(cx, cx.qpath_res(&qpath, ty.hir_id)) {
                return true;
            }
            match qpath {
                QPath::Resolved(self_ty, path) => {
                    if self_ty.is_some_and(|t| hir_ty_explicitly_mentions_pathbuf(cx, t)) {
                        return true;
                    }
                    path.segments.iter().any(|seg| {
                        seg.args.is_some_and(|args| {
                            args.args.iter().any(|arg| match arg {
                                GenericArg::Type(inner) => {
                                    hir_ty_explicitly_mentions_pathbuf(cx, inner.as_unambig_ty())
                                }
                                _ => false,
                            }) || args.constraints.iter().any(|c| match c.kind {
                                AssocItemConstraintKind::Equality {
                                    term: Term::Ty(inner),
                                } => hir_ty_explicitly_mentions_pathbuf(cx, inner),
                                _ => false,
                            })
                        })
                    })
                }
                QPath::TypeRelative(self_ty, seg) => {
                    hir_ty_explicitly_mentions_pathbuf(cx, self_ty)
                        || seg.args.is_some_and(|args| {
                            args.args.iter().any(|arg| match arg {
                                GenericArg::Type(inner) => {
                                    hir_ty_explicitly_mentions_pathbuf(cx, inner.as_unambig_ty())
                                }
                                _ => false,
                            })
                        })
                }
            }
        }
        TyKind::Ref(_, inner, _) | TyKind::Ptr(inner, _) => {
            hir_ty_explicitly_mentions_pathbuf(cx, inner)
        }
        TyKind::Slice(inner) | TyKind::Array(inner, _) => {
            hir_ty_explicitly_mentions_pathbuf(cx, inner)
        }
        TyKind::Tup(elems) => elems
            .iter()
            .any(|elem| hir_ty_explicitly_mentions_pathbuf(cx, elem)),
        TyKind::OpaqueDef(opaque) => opaque.bounds.iter().any(|bound| {
            let rustc_hir::GenericBound::Trait(poly) = bound else {
                return false;
            };
            poly.trait_ref.path.segments.iter().any(|seg| {
                seg.args.is_some_and(|args| {
                    args.args.iter().any(|arg| match arg {
                        GenericArg::Type(inner) => {
                            hir_ty_explicitly_mentions_pathbuf(cx, inner.as_unambig_ty())
                        }
                        _ => false,
                    }) || args.constraints.iter().any(|c| match c.kind {
                        AssocItemConstraintKind::Equality {
                            term: Term::Ty(inner),
                        } => hir_ty_explicitly_mentions_pathbuf(cx, inner),
                        _ => false,
                    })
                })
            })
        }),
        _ => false,
    }
}

fn ty_contains_pathbuf<'tcx>(cx: &LateContext<'tcx>, ty: ty::Ty<'tcx>, depth: usize) -> bool {
    if depth > MAX_TY_DEPTH {
        return false;
    }
    if let ty::Alias(_, alias_ty) = ty.kind() {
        if let ty::Opaque { def_id } = alias_ty.kind {
            for clause in cx
                .tcx
                .item_bounds(def_id)
                .iter_instantiated(cx.tcx, alias_ty.args)
                .map(ty::Unnormalized::skip_norm_wip)
            {
                if let ty::ClauseKind::Projection(proj) = clause.kind().skip_binder() {
                    if let Some(out_ty) = proj.term.as_type() {
                        if ty_contains_pathbuf(cx, out_ty, depth + 1) {
                            return true;
                        }
                    }
                }
            }
            return false;
        }
    }
    let normalized = cx
        .tcx
        .try_normalize_erasing_regions(cx.typing_env(), ty::Unnormalized::new(ty))
        .unwrap_or(ty);
    match normalized.kind() {
        ty::Adt(adt_def, args) => {
            let path = cx.get_def_path(adt_def.did());
            if is_pathbuf_def_path(&path) {
                return true;
            }
            args.types()
                .any(|arg| ty_contains_pathbuf(cx, arg, depth + 1))
        }
        ty::Ref(_, inner, _) | ty::RawPtr(inner, _) | ty::Slice(inner) | ty::Array(inner, _) => {
            ty_contains_pathbuf(cx, *inner, depth + 1)
        }
        ty::Tuple(elems) => elems
            .iter()
            .any(|elem| ty_contains_pathbuf(cx, elem, depth + 1)),
        ty::Coroutine(_, args) => {
            ty_contains_pathbuf(cx, args.as_coroutine().return_ty(), depth + 1)
        }
        ty::Alias(_, alias_ty) => alias_ty
            .args
            .types()
            .any(|arg| ty_contains_pathbuf(cx, arg, depth + 1)),
        _ => false,
    }
}

fn emit(cx: &LateContext<'_>, span: Span) {
    cx.opt_span_lint(
        BAN_STD_PATHBUF,
        Some(span),
        DiagDecorator(|diag| {
            diag.primary_message(
                "use `NormalizedPath` (or a validated domain path type) instead of `std::path::PathBuf` (soldr#5839)",
            );
        }),
    );
}

thread_local! {
    /// Every expression, type and binding asks about its file, and the answer
    /// walks both allowlists: without this it was 18% of checking `soldr_cli`.
    static ENFORCED_FILES: RefCell<HashMap<String, bool>> = RefCell::default();
}

fn is_enforced_file(normalized: &str) -> bool {
    ENFORCED_FILES.with_borrow_mut(|known| {
        if let Some(enforced) = known.get(normalized) {
            return *enforced;
        }
        let enforced = filename_is_in_scope(normalized) && !is_exempt_or_allowlisted(normalized);
        known.insert(normalized.to_owned(), enforced);
        enforced
    })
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

fn matches_suffix(normalized: &str, suffix: &str) -> bool {
    normalized
        .strip_suffix(suffix)
        .is_some_and(|parent| parent.is_empty() || parent.ends_with('/'))
}

fn allowlist_entries(raw: &'static str) -> impl Iterator<Item = &'static str> {
    raw.lines()
        .map(|line| line.split('#').next().unwrap_or("").trim())
        .filter(|line| !line.is_empty())
}

fn is_exempt_or_allowlisted(normalized: &str) -> bool {
    if PERMANENT_EXEMPTIONS
        .iter()
        .any(|exempt| matches_suffix(normalized, exempt))
    {
        return true;
    }
    if allowlist_entries(LEGACY_ALLOWLIST).any(|allowed| matches_suffix(normalized, allowed)) {
        return true;
    }
    allowlist_entries(LEGACY_ZCCACHE_ALLOWLIST).any(|allowed| {
        if matches_suffix(normalized, allowed) {
            return true;
        }
        allowed
            .strip_prefix("_vender/zccache/")
            .is_some_and(|sub| matches_suffix(normalized, sub))
    })
}

#[test]
fn ui() {
    crate::test_ui("ban_std_pathbuf");
}

#[test]
fn scope_and_permanent_exemptions_behave_as_expected() {
    assert!(is_enforced_file("crates/soldr-cli/src/brand_new_file.rs"));
    assert!(is_enforced_file(
        "/repo/crates/soldr-core/src/core/brand_new_file.rs"
    ));
    assert!(is_enforced_file(
        "_vender/zccache/crates/zccache-core/src/brand_new_file.rs"
    ));
    assert!(is_enforced_file("ui/ban_std_pathbuf/disallowed.rs"));
    assert!(!is_enforced_file(
        "crates/soldr-core/src/core/normalized_path.rs"
    ));
    assert!(!is_enforced_file(
        "/repo/crates/soldr-core/src/core/normalized_path.rs"
    ));
    assert!(!is_enforced_file(
        "_vender/zccache/crates/zccache-core/src/path.rs"
    ));
    assert!(!is_enforced_file("crates/zccache-core/src/path.rs"));
    assert!(!is_enforced_file("crates/soldr-cli/src/foo_tests.rs"));
    assert!(!is_enforced_file("crates/soldr-cli/src/foo_test.rs"));
    assert!(!is_enforced_file("crates/soldr-cli/src/tests.rs"));
    assert!(!is_enforced_file("crates/soldr-cli/src/tests/foo.rs"));
    assert!(!is_enforced_file("crates/soldr-cli/tests/guards/main.rs"));
}

#[cfg(test)]
pub(crate) fn strip_cfg_test_tail(source: &str) -> String {
    // Strip `#[cfg(test)]` items/modules and `//` comments so stale-entry
    // checks do not get fooled by test-only `PathBuf` usages or prose comments.
    let mut out = String::with_capacity(source.len());
    let lines: Vec<&str> = source.lines().collect();
    let mut i = 0usize;
    while i < lines.len() {
        let trimmed = lines[i].trim();
        if trimmed == "#[cfg(test)]" || trimmed.starts_with("#[cfg(test)] ") {
            // Skip attributes and the attached item (brace-delimited block or `;`-terminated).
            i += 1;
            let mut brace_depth = 0usize;
            let mut seen_brace = false;
            while i < lines.len() {
                let line = lines[i];
                let code = line.split("//").next().unwrap_or("");
                for ch in code.chars() {
                    match ch {
                        '{' => {
                            brace_depth += 1;
                            seen_brace = true;
                        }
                        '}' => {
                            brace_depth = brace_depth.saturating_sub(1);
                        }
                        ';' if !seen_brace => {
                            i += 1;
                            break;
                        }
                        _ => {}
                    }
                }
                if seen_brace && brace_depth == 0 {
                    i += 1;
                    break;
                }
                if !seen_brace && code.contains(';') {
                    break;
                }
                i += 1;
            }
            continue;
        }
        let code = lines[i].split("//").next().unwrap_or("");
        out.push_str(code);
        out.push('\n');
        i += 1;
    }
    out
}

#[cfg(test)]
fn source_has_pathbuf_signal(source: &str) -> bool {
    let prod = strip_cfg_test_tail(source);
    const SIGNALS: &[&str] = &[
        "PathBuf",
        ".to_path_buf(",
        ".into_path_buf(",
        ".join(",
        ".with_extension(",
        ".with_file_name(",
        "canonicalize(",
        "current_dir(",
        "current_exe(",
        "temp_dir(",
        "read_link(",
        ".path()",
        ".to_owned()",
        ".into()",
        "Into::into",
        "ToOwned",
    ];
    SIGNALS.iter().any(|needle| prod.contains(needle))
}

#[cfg(test)]
fn parse_allowlist_lines(raw: &'static str) -> Vec<(&'static str, Option<&'static str>)> {
    let mut out = Vec::new();
    for raw_line in raw.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((path, comment)) = trimmed.split_once('#') {
            let path = path.trim();
            let comment = comment.trim();
            let inferred = comment.strip_prefix("inferred:").map(str::trim);
            out.push((path, inferred));
        } else {
            out.push((trimmed, None));
        }
    }
    out
}

#[cfg(test)]
fn validate_allowlist(
    raw: &'static str,
    list_name: &str,
    required_prefix: &str,
    repo_root: &std::path::Path,
) {
    use std::collections::BTreeSet;

    let entries = parse_allowlist_lines(raw);
    let mut seen = BTreeSet::new();
    let mut prev: Option<&str> = None;
    for (rel_path, inferred_sym) in entries {
        assert!(
            rel_path.starts_with(required_prefix),
            "{list_name} entry must be under `{required_prefix}`: `{rel_path}`"
        );
        assert!(
            !PERMANENT_EXEMPTIONS.contains(&rel_path),
            "permanently exempt file `{rel_path}` must not be duplicated in {list_name}"
        );
        assert!(
            filename_is_in_scope(rel_path),
            "out-of-scope file `{rel_path}` must not be listed in {list_name}"
        );
        assert!(
            seen.insert(rel_path),
            "duplicate {list_name} entry: `{rel_path}`"
        );
        if let Some(prev_entry) = prev {
            assert!(
                prev_entry < rel_path,
                "{list_name} must be sorted lexicographically (`{prev_entry}` >= `{rel_path}`)"
            );
        }
        prev = Some(rel_path);

        let full = repo_root.join(rel_path);
        let source = std::fs::read_to_string(&full)
            .unwrap_or_else(|err| panic!("allowlisted file `{rel_path}` missing on disk: {err}"));
        let prod = strip_cfg_test_tail(&source);
        if let Some(sym) = inferred_sym {
            assert!(
                !sym.is_empty() && prod.contains(sym),
                "stale {list_name} inferred entry `{rel_path}` (# inferred: {sym}): \
                 production source no longer references `{sym}`; remove it!"
            );
        } else {
            assert!(
                source_has_pathbuf_signal(&source),
                "stale {list_name} entry `{rel_path}`: no production `PathBuf` \
                 or inferred-`PathBuf` producer remains; remove it!"
            );
        }
    }
}

#[test]
fn legacy_allowlist_has_no_duplicates_missing_or_stale_entries() {
    use std::path::Path;

    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root");

    validate_allowlist(
        LEGACY_ALLOWLIST,
        "ban_std_pathbuf_allowlist.txt",
        "crates/",
        repo_root,
    );
}

#[test]
fn legacy_zccache_allowlist_has_no_duplicates_missing_or_stale_entries() {
    use std::path::Path;

    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root");
    let zccache_manifest = repo_root.join("_vender/zccache/Cargo.toml");
    if !zccache_manifest.is_file() {
        assert!(
            allowlist_entries(LEGACY_ZCCACHE_ALLOWLIST).next().is_none(),
            "_vender/zccache is unvendored; empty ban_std_pathbuf_zccache_allowlist.txt!"
        );
        return;
    }

    validate_allowlist(
        LEGACY_ZCCACHE_ALLOWLIST,
        "ban_std_pathbuf_zccache_allowlist.txt",
        "_vender/zccache/crates/",
        repo_root,
    );
}
