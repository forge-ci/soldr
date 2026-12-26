use rustc_errors::DiagDecorator;
use rustc_hir::{GenericArg, Item, ItemKind, QPath, Ty, TyKind, VariantData};
use rustc_lint::{LateContext, LintContext};

use crate::late_pass::normalized_filename;

dylint_linting::declare_lint! {
    /// ### What it does
    ///
    /// Rejects `String` / `&'static str` (and `Option<String>` / `Option<&str>`)
    /// struct fields whose names end in closed-set domain suffixes (`_mode`,
    /// `_kind`, `_state`, `_status`, `_outcome`, `_format`, `_backend`, `_tier`,
    /// `_verdict`, `_triple`) in production code (soldr#5420).
    ///
    /// ### Why is this bad?
    ///
    /// Carrying closed-set domain discriminants or target triples as untyped
    /// strings inside structs allows silent typo drift (`"in-process"` vs
    /// `"embedded"`) and defeats exhaustive `match` checks.
    ///
    /// ### Known good pattern
    ///
    /// Use a typed domain enum (e.g. `soldr_core::core::{OutputFormat,
    /// CacheOutcome, LinkMode, ShimKind, CodegenBackend, DriverMode}`) or
    /// `soldr_core::core::TargetTriple`, with `Serialize`/`Deserialize`
    /// preserving the exact wire string.
    pub BAN_STRINGLY_CLOSED_SET_STRUCT_FIELD,
    Deny,
    "use a domain enum or TargetTriple instead of a stringly closed-set struct field"
}

const CLOSED_SET_SUFFIXES: &[&str] = &[
    "_mode", "_kind", "_state", "_status", "_outcome", "_format", "_backend", "_tier", "_verdict",
    "_triple",
];

/// Protobuf wire schemas mirrored from `.proto` files (checked by
/// `.github/scripts/check_proto_drift.py`) must match proto field types.
const PROTO_WIRE_BOUNDARY_SUFFIXES: &[&str] = &[
    "crates/soldr-core/src/core/wire_proto.rs",
    "crates/soldr-cache/src/cache_lib/save.rs",
    "crates/soldr-cli-remote/src/wire.rs",
    "crates/soldr-agent/src/status.rs",
];

pub(crate) fn check_item<'tcx>(cx: &LateContext<'tcx>, item: &'tcx Item<'tcx>) {
    if cx.sess().is_test_crate() {
        return;
    }
    let ItemKind::Struct(_, _, VariantData::Struct { fields, .. }) = item.kind else {
        return;
    };
    let file = normalized_filename(cx, item.span);
    if !filename_is_in_scope(&file) {
        return;
    }
    for field in fields {
        let name = field.ident.name.as_str();
        let Some(suffix) = CLOSED_SET_SUFFIXES
            .iter()
            .copied()
            .find(|suffix| name.ends_with(suffix))
        else {
            continue;
        };
        if is_stringly_type(field.ty) {
            emit(cx, field.span, name, suffix);
        }
    }
}

fn is_stringly_type(ty: &Ty<'_>) -> bool {
    match ty.kind {
        TyKind::Ref(_, inner, _) => is_str_ty(inner),
        TyKind::Path(QPath::Resolved(_, path)) => {
            let Some(last) = path.segments.last() else {
                return false;
            };
            match last.ident.name.as_str() {
                "String" => true,
                "Option" => last
                    .args
                    .and_then(|args| {
                        args.args.iter().find_map(|arg| match arg {
                            GenericArg::Type(inner) => Some(inner.as_unambig_ty()),
                            _ => None,
                        })
                    })
                    .is_some_and(is_stringly_type),
                _ => false,
            }
        }
        _ => false,
    }
}

fn is_str_ty(ty: &Ty<'_>) -> bool {
    match ty.kind {
        TyKind::Path(QPath::Resolved(_, path)) => path
            .segments
            .last()
            .is_some_and(|seg| seg.ident.name.as_str() == "str"),
        _ => false,
    }
}

fn emit(cx: &LateContext<'_>, span: rustc_span::Span, field_name: &str, suffix: &str) {
    let hint = if suffix == "_triple" {
        "use `soldr_core::core::TargetTriple`"
    } else {
        "use a typed domain enum (with `Serialize`/`Deserialize` if persisted or serialized)"
    };
    let message = format!(
        "struct field `{field_name}` has closed-set suffix `{suffix}` with a stringly type; \
         {hint} (soldr#5420)"
    );
    cx.opt_span_lint(
        BAN_STRINGLY_CLOSED_SET_STRUCT_FIELD,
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
    if PROTO_WIRE_BOUNDARY_SUFFIXES
        .iter()
        .any(|suffix| normalized == *suffix || normalized.ends_with(&format!("/{suffix}")))
    {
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
    crate::test_ui("ban_stringly_closed_set_struct_field");
}
