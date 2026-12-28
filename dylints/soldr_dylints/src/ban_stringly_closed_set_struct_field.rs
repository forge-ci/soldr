use rustc_errors::DiagDecorator;
use rustc_hir::{GenericArg, Item, ItemKind, QPath, Ty, TyKind, VariantData};
use rustc_lint::{LateContext, LintContext};

use crate::late_pass::normalized_filename;

crate::declare_lint! {
    /// ### What it does
    ///
    /// Rejects `String` / `&'static str` (and `Option<String>` / `Option<&str>`)
    /// struct fields whose names match closed-set domain words — either bare
    /// (`mode`, `kind`, `state`, `status`, `outcome`, `format`, `backend`,
    /// `tier`, `verdict`, `triple`) or suffixed (`_mode`, `_kind`, `_state`,
    /// `_status`, `_outcome`, `_format`, `_backend`, `_tier`, `_verdict`,
    /// `_triple`) — in production code (soldr#5420, soldr#5753).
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

const CLOSED_SET_WORDS: &[&str] = &[
    "mode", "kind", "state", "status", "outcome", "format", "backend", "tier", "verdict", "triple",
];

/// Pre-existing bare-name closed-set struct fields owned by parallel #5753
/// initiatives (zero slack — enforced bidirectionally by
/// `legacy_bare_field_allowlist_has_no_stale_or_duplicate_entries`).
///
/// Any new bare-name or `_suffix` closed-set struct field anywhere in
/// `crates/*/src/` fails Dylint immediately. Wave-1/Wave-2 PRs remove each
/// entry as they replace its field with a domain enum or `TargetTriple`.
const LEGACY_BARE_FIELD_ALLOWLIST: &[(&str, &str, &str)] = &[
    // #5753 Item #2 — cache / cook / telemetry / porcelain receipts
    (
        "crates/soldr-cache/src/cache_lib/cargo_state_audit.rs",
        "ForwardFinding",
        "kind",
    ),
    (
        "crates/soldr-cli/src/cache/report.rs",
        "SessionStatsRecord",
        "status",
    ),
    (
        "crates/soldr-cli/src/cargo_front_door/porcelain.rs",
        "PorcelainSummary",
        "status",
    ),
    (
        "crates/soldr-cli/src/cook_watchdog_dump.rs",
        "ProcessSnapshot",
        "status",
    ),
    (
        "crates/soldr-cli/src/dylint_cook.rs",
        "DylintCookOutput",
        "outcome",
    ),
    (
        "crates/soldr-cli/src/logs_timings.rs",
        "RawJournalLine",
        "outcome",
    ),
    (
        "crates/soldr-cli/src/logs_timings.rs",
        "TimingUnit",
        "outcome",
    ),
    // #5753 Item #1 / #5698 — target lifecycle
    (
        "crates/soldr-cli/src/target_lifecycle.rs",
        "PlatformPlan",
        "kind",
    ),
    // #5753 Item #3 — daemon / broker deadlines
    ("crates/soldr-cli/src/broker_deadlines.rs", "Cause", "kind"),
    // #5753 Item #5 / #6 / #12 — target triples & catalogue/wheel surfaces
    ("crates/soldr-cli/src/doctor.rs", "DoctorTarget", "triple"),
    (
        "crates/soldr-cli/src/install/plan.rs",
        "ResolvedInstall",
        "triple",
    ),
    (
        "crates/soldr-cli/src/prepare_cmd.rs",
        "TargetAttrs",
        "triple",
    ),
    ("crates/soldr-cli/src/wheel_cmd.rs", "WheelHost", "triple"),
    ("crates/soldr-cli/src/wheel_cmd.rs", "WheelPlan", "triple"),
    (
        "crates/soldr-fetch/src/fetch/forge_dispatch.rs",
        "ActionsRun",
        "status",
    ),
    (
        "crates/soldr-fetch/src/fetch/reld.rs",
        "ReleaseAsset",
        "triple",
    ),
    (
        "crates/soldr-fetch/src/fetch/stream_download/proxy/oci.rs",
        "Pull",
        "kind",
    ),
    (
        "crates/soldr-fetch/src/fetch/stream_download/proxy/routes.rs",
        "Route",
        "tier",
    ),
    // #5753 Item #7 — config/materialization mode
    (
        "crates/soldr-core/src/core/materialization_mode.rs",
        "ZccacheModeConfig",
        "mode",
    ),
    // #5734 — git tool repository models
    (
        "crates/soldr-core/src/core/tools/git/repository.rs",
        "IndexEntry",
        "mode",
    ),
    (
        "crates/soldr-core/src/core/tools/git/repository.rs",
        "StagedEntry",
        "mode",
    ),
    (
        "crates/soldr-core/src/core/tools/git/repository.rs",
        "TreeEntry",
        "kind",
    ),
    (
        "crates/soldr-core/src/core/tools/git/repository.rs",
        "TreeEntry",
        "mode",
    ),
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
    let ItemKind::Struct(struct_ident, _, VariantData::Struct { fields, .. }) = item.kind else {
        return;
    };
    let file = normalized_filename(cx, item.span);
    if !filename_is_in_scope(&file) {
        return;
    }
    let struct_name = struct_ident.name.as_str();
    for field in fields {
        let name = field.ident.name.as_str();
        let Some(word) = matched_closed_set_word(name) else {
            continue;
        };
        if name == word && is_legacy_bare_field_allowlisted(&file, struct_name, name) {
            continue;
        }
        if is_stringly_type(field.ty) {
            emit(cx, field.span, name, word);
        }
    }
}

fn is_legacy_bare_field_allowlisted(
    normalized_file: &str,
    struct_name: &str,
    field_name: &str,
) -> bool {
    LEGACY_BARE_FIELD_ALLOWLIST
        .iter()
        .any(|(file_suffix, allowed_struct, allowed_field)| {
            *allowed_struct == struct_name
                && *allowed_field == field_name
                && (normalized_file == *file_suffix
                    || normalized_file.ends_with(&format!("/{file_suffix}")))
        })
}

fn matched_closed_set_word(field_name: &str) -> Option<&'static str> {
    CLOSED_SET_WORDS.iter().copied().find(|word| {
        field_name == *word
            || field_name
                .strip_suffix(word)
                .is_some_and(|prefix| prefix.ends_with('_'))
    })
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

fn emit(cx: &LateContext<'_>, span: rustc_span::Span, field_name: &str, word: &str) {
    let hint = if word == "triple" {
        "use `soldr_core::core::TargetTriple`"
    } else {
        "use a typed domain enum (with `Serialize`/`Deserialize` if persisted or serialized)"
    };
    let message = if field_name == word {
        format!(
            "struct field `{field_name}` has closed-set name `{word}` with a stringly type; \
             {hint} (soldr#5420, soldr#5753)"
        )
    } else {
        format!(
            "struct field `{field_name}` has closed-set suffix `_{word}` with a stringly type; \
             {hint} (soldr#5420)"
        )
    };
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

#[test]
fn matched_closed_set_word_handles_bare_and_suffixed_names() {
    for (field, expected) in [
        ("mode", Some("mode")),
        ("kind", Some("kind")),
        ("state", Some("state")),
        ("status", Some("status")),
        ("outcome", Some("outcome")),
        ("format", Some("format")),
        ("backend", Some("backend")),
        ("tier", Some("tier")),
        ("verdict", Some("verdict")),
        ("triple", Some("triple")),
        ("link_mode", Some("mode")),
        ("target_triple", Some("triple")),
        ("_mode", Some("mode")),
        ("chmod", None),
        ("mankind", None),
        ("estate", None),
        ("frontier", None),
        ("reformat", None),
        ("crate_name", None),
        ("mode_flag", None),
    ] {
        assert_eq!(
            matched_closed_set_word(field),
            expected,
            "unexpected match result for `{field}`"
        );
    }
}

#[test]
fn legacy_bare_field_allowlist_has_no_stale_or_duplicate_entries() {
    use std::collections::BTreeSet;
    use std::path::Path;

    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root");

    let mut seen = BTreeSet::new();
    for &(rel_path, struct_name, field_name) in LEGACY_BARE_FIELD_ALLOWLIST {
        assert!(
            seen.insert((rel_path, struct_name, field_name)),
            "duplicate LEGACY_BARE_FIELD_ALLOWLIST entry: ({rel_path}, {struct_name}, {field_name})"
        );
        assert_eq!(
            matched_closed_set_word(field_name),
            Some(field_name),
            "allowlist entry `{field_name}` in `{rel_path}` must be a bare closed-set word"
        );
        let source = std::fs::read_to_string(repo_root.join(rel_path))
            .unwrap_or_else(|err| panic!("allowlisted file `{rel_path}` missing: {err}"));
        assert!(
            struct_has_stringly_field(&source, struct_name, field_name),
            "stale LEGACY_BARE_FIELD_ALLOWLIST entry `({rel_path}, {struct_name}, {field_name})`: \
             struct field is no longer stringly; remove it from LEGACY_BARE_FIELD_ALLOWLIST!"
        );
    }

    for drained in [
        "crates/soldr-platform/src/platform/sync.rs",
        "crates/soldr-cli/src/gc/mod.rs",
        "crates/soldr-cli/src/gc/cargo_native.rs",
        "crates/soldr-cli/src/gc/list.rs",
        "crates/soldr-cli/src/gc/purge.rs",
        "crates/soldr-cli/src/gc/rustup_toolchain.rs",
        "crates/soldr-cli/src/gc/status.rs",
        "crates/soldr-cli/src/logs_cmd.rs",
        "crates/soldr-cli/src/remote_build/server/test_outputs.rs",
    ] {
        assert!(
            !LEGACY_BARE_FIELD_ALLOWLIST
                .iter()
                .any(|(path, _, _)| *path == drained),
            "drained file `{drained}` must never be re-added to LEGACY_BARE_FIELD_ALLOWLIST"
        );
    }
}

#[cfg(test)]
fn struct_has_stringly_field(source: &str, struct_name: &str, field_name: &str) -> bool {
    let needle = format!("struct {struct_name}");
    let mut in_struct = false;
    let mut brace_depth = 0usize;
    for raw_line in source.lines() {
        let line = raw_line.split("//").next().unwrap_or("").trim();
        if !in_struct {
            if let Some(after) = line.find(&needle).map(|idx| &line[idx + needle.len()..]) {
                let boundary_ok = after
                    .chars()
                    .next()
                    .is_none_or(|ch| !ch.is_ascii_alphanumeric() && ch != '_');
                if boundary_ok {
                    in_struct = true;
                    brace_depth = line
                        .matches('{')
                        .count()
                        .saturating_sub(line.matches('}').count());
                }
            }
            continue;
        }
        if brace_depth == 1 {
            if let Some(after_colon) = extract_field_type_on_line(line, field_name) {
                let ty = after_colon.trim_end_matches(',').trim();
                if matches!(ty, "String" | "Option<String>")
                    || ty.starts_with('&') && ty.ends_with("str")
                    || ty.starts_with("Option<&") && ty.ends_with("str>")
                {
                    return true;
                }
            }
        }
        brace_depth = brace_depth
            .saturating_add(line.matches('{').count())
            .saturating_sub(line.matches('}').count());
        if brace_depth == 0 {
            in_struct = false;
        }
    }
    false
}

#[cfg(test)]
fn extract_field_type_on_line<'a>(line: &'a str, field_name: &str) -> Option<&'a str> {
    let rest = if let Some(after_pub) = line.strip_prefix("pub") {
        if let Some(after_paren) = after_pub.strip_prefix('(') {
            let (_, tail) = after_paren.split_once(')')?;
            tail.trim_start()
        } else {
            after_pub.trim_start()
        }
    } else {
        line
    };
    let after_name = rest.strip_prefix(field_name)?;
    let after_colon = after_name.trim_start().strip_prefix(':')?;
    Some(after_colon.trim())
}
