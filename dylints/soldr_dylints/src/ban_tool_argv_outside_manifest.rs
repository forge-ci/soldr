use rustc_errors::DiagDecorator;
use rustc_hir::def_id::LocalDefId;
use rustc_hir::intravisit::FnKind;
use rustc_hir::{Body, FnDecl};
use rustc_lint::{LateContext, LintContext};
use rustc_middle::ty;
use rustc_span::Span;

use crate::late_pass::{normalized_filename, path_ends_with, ExprCtx};

crate::declare_lint! {
    /// ### What it does
    ///
    /// Rejects compiler-resolved process constructors and argv-mutation calls
    /// (`Command::new`, `Command::arg`, `Command::args`,
    /// `tokio::process::Command::{new,arg,args}`,
    /// `ManagedCommand::{new,arg,args}`, and
    /// `running_process::CommandSpec::{Argv,Shell,new}`) across:
    /// - all 5 shipped Rust tool roots (`soldr-core/src/core/tools/<tool>/`,
    ///   `soldr-cache/src/cache_lib/tools/<tool>/`,
    ///   `soldr-fetch/src/fetch/tools/<tool>/`,
    ///   `soldr-cli-build/src/tools/<tool>/`, and
    ///   `soldr-platform/src/platform/ops/`) outside `manifest.rs` /
    ///   `*_manifest.rs`,
    /// - all production modules in `crates/soldr-cli/src/`, and
    /// - all remaining non-platform workspace production crates outside the
    ///   registered `ManagedCommand` owner (`soldr#5524`, `soldr#5660`,
    ///   `soldr#5718`, `soldr#5724`).
    ///
    /// Also rejects new public tool client methods (`pub fn` / `pub async fn`)
    /// outside `manifest.rs` / `*_manifest.rs` whose semantic return type leaks
    /// `std::process::Command`, `tokio::process::Command`, or `ManagedCommand`
    /// (enforced with a zero-slack bidirectional allowlist while `#5729` drains
    /// existing builders to `0`).
    ///
    /// ### Why is this bad?
    ///
    /// Typed tool clients must express operations through typed request enums
    /// rendered exclusively by each tool's compiled `ToolManifest` or
    /// `PlatformManifest`. Allowing `.arg(...)` / `.args(...)`,
    /// `ManagedCommand::{new,arg,args}`, `CommandSpec::Argv`, or leaked
    /// `-> Command` builders re-introduces ad-hoc stringly CLI protocols and
    /// bypasses manifest golden argv tests.
    ///
    /// ### Known good pattern
    ///
    /// Add a typed request variant in `manifest.rs` (or `*_manifest.rs`), render
    /// argv inside `ToolManifest::render` (or `PlatformManifest::render`), and
    /// expose a `pub async fn` returning a decoded domain result from the
    /// client module.
    pub BAN_TOOL_ARGV_OUTSIDE_MANIFEST,
    Deny,
    "keep process construction, argv assembly, and Command builders strictly inside tool manifest.rs / *_manifest.rs (soldr#5524, soldr#5660, soldr#5718)"
}

const MAX_TY_DEPTH: usize = 8;

const BANNED_PATHS: &[&[&str]] = &[
    &["std", "process", "Command", "new"],
    &["std", "process", "Command", "arg"],
    &["std", "process", "Command", "args"],
    &["tokio", "process", "Command", "new"],
    &["tokio", "process", "Command", "arg"],
    &["tokio", "process", "Command", "args"],
    &["ManagedCommand", "new"],
    &["ManagedCommand", "arg"],
    &["ManagedCommand", "args"],
    &["CommandSpec", "Argv"],
    &["CommandSpec", "Shell"],
    &["CommandSpec", "new"],
];

const TOOL_SUBDIR_ROOTS: &[&str] = &[
    "crates/soldr-core/src/core/tools/",
    "crates/soldr-cache/src/cache_lib/tools/",
    "crates/soldr-fetch/src/fetch/tools/",
    "crates/soldr-cli-build/src/tools/",
];

const PLATFORM_OPS_ROOT: &str = "crates/soldr-platform/src/platform/ops/";

const CLI_SRC_ROOT: &str = "crates/soldr-cli/src/";

const REGISTERED_MANAGED_COMMAND_OWNERS: &[&str] =
    &["crates/soldr-core/src/core/managed_command.rs"];

const WORKSPACE_NON_PLATFORM_SRC_ROOTS: &[&str] = &[
    "crates/soldr-cli/src/",
    "crates/soldr-cli-build/src/",
    "crates/soldr-cli-diagnostics/src/",
    "crates/soldr-cli-remote/src/",
    "crates/soldr-fetch/src/",
    "crates/soldr-core/src/",
    "crates/soldr-cache/src/",
    "crates/soldr-daemon/src/",
    "crates/soldr-agent/src/",
    "crates/soldr-nextest-wrapper/src/",
    "crates/soldr-ui/src/",
];

/// Drained zero-slack allowlist for direct `ManagedCommand::{new,arg,args}`
/// calls in non-platform workspace production crates outside the 5 tool roots
/// (`soldr#5718`). Must remain empty (`0` entries); never grow.
const RESIDUAL_OUTSIDE_TOOL_ROOT_MANAGED_COMMAND_ALLOWLIST: &[&str] = &[];

/// Zero-slack bidirectional allowlist for pre-existing `CommandSpec::*` sites
/// outside tool manifests (`soldr#5718`). No new site may be added; removing a
/// site requires removing its entry here.
const RESIDUAL_COMMAND_SPEC_ALLOWLIST: &[&str] = &[
    "crates/soldr-cli/src/cargo_front_door/debug_trace.rs",
    "crates/soldr-cli/src/cook_watchdog_dump.rs",
];

/// Zero-slack bidirectional allowlist for pre-existing public tool client
/// methods returning `std::process::Command` (`soldr#5718`). The cargo, dylint, rustc and
/// rustup clients were drained in `soldr#5729`. Sorted by `(file, fn_name)`.
const LEAKED_COMMAND_BUILDER_ALLOWLIST: &[(&str, &str)] = &[
    (
        "crates/soldr-cli-build/src/tools/prooft/mod.rs",
        "plan_emit",
    ),
    (
        "crates/soldr-cli-build/src/tools/prooft/mod.rs",
        "plan_probe",
    ),
    (
        "crates/soldr-cli-build/src/tools/python/mod.rs",
        "plan_command",
    ),
    (
        "crates/soldr-cli-build/src/tools/release/mod.rs",
        "plan_command",
    ),
    (
        "crates/soldr-cli-build/src/tools/soldr/mod.rs",
        "plan_command",
    ),
    ("crates/soldr-cli-build/src/tools/uv/mod.rs", "plan_command"),
    (
        "crates/soldr-core/src/core/tools/gdb/mod.rs",
        "plan_batch_backtrace_all",
    ),
    (
        "crates/soldr-core/src/core/tools/passthrough/mod.rs",
        "render_command",
    ),
    (
        "crates/soldr-core/src/core/tools/passthrough/mod.rs",
        "render_empty",
    ),
    (
        "crates/soldr-core/src/core/tools/passthrough/mod.rs",
        "render_os_strings",
    ),
    (
        "crates/soldr-core/src/core/tools/passthrough/mod.rs",
        "render_prefixed_strings",
    ),
    (
        "crates/soldr-core/src/core/tools/passthrough/mod.rs",
        "render_request",
    ),
    (
        "crates/soldr-core/src/core/tools/passthrough/mod.rs",
        "render_str_slices",
    ),
    (
        "crates/soldr-core/src/core/tools/passthrough/mod.rs",
        "render_strings",
    ),
    (
        "crates/soldr-core/src/core/tools/perf/mod.rs",
        "plan_record_pid",
    ),
    (
        "crates/soldr-core/src/core/tools/perf/mod.rs",
        "plan_script_input",
    ),
    (
        "crates/soldr-core/src/core/tools/rustfmt/mod.rs",
        "plan_command",
    ),
    (
        "crates/soldr-core/src/core/tools/soldr_ui/mod.rs",
        "plan_request",
    ),
    (
        "crates/soldr-core/src/core/tools/tailscale/mod.rs",
        "daemon_start_command",
    ),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileScope {
    OutOfScope,
    UiFixture,
    ToolClient,
    CliProduction,
    OtherWorkspaceCrate,
}

fn matches_suffix(normalized: &str, suffix: &str) -> bool {
    normalized == suffix || normalized.ends_with(&format!("/{suffix}"))
}

fn matches_prefix(normalized: &str, prefix: &str) -> bool {
    normalized.starts_with(prefix) || normalized.contains(&format!("/{prefix}"))
}

pub(crate) fn check_expr(ctx: &ExprCtx<'_, '_>) {
    let scope = classify_file_scope(&ctx.file, ctx.is_test_crate);
    if scope == FileScope::OutOfScope {
        return;
    }
    let Some(path) = ctx.def_path() else {
        return;
    };
    let effective_path = if path
        .last()
        .is_some_and(|seg| seg.as_str() == "{{constructor}}")
    {
        &path[..path.len() - 1]
    } else {
        path
    };
    let Some(banned) = BANNED_PATHS
        .iter()
        .find(|banned| path_ends_with(effective_path, banned))
    else {
        return;
    };
    if banned.first() == Some(&"CommandSpec")
        && RESIDUAL_COMMAND_SPEC_ALLOWLIST
            .iter()
            .any(|allowed| matches_suffix(&ctx.file, allowed))
    {
        return;
    }
    if scope == FileScope::OtherWorkspaceCrate
        && banned.first() == Some(&"ManagedCommand")
        && RESIDUAL_OUTSIDE_TOOL_ROOT_MANAGED_COMMAND_ALLOWLIST
            .iter()
            .any(|allowed| matches_suffix(&ctx.file, allowed))
    {
        return;
    }
    emit_expr(ctx.cx, ctx.expr.span, &banned.join("::"), scope);
}

pub(crate) fn check_fn<'tcx>(
    cx: &LateContext<'tcx>,
    kind: FnKind<'tcx>,
    decl: &'tcx FnDecl<'tcx>,
    _body: &'tcx Body<'tcx>,
    span: Span,
    def_id: LocalDefId,
) {
    if matches!(kind, FnKind::Closure)
        || span.desugaring_kind().is_some()
        || span.in_external_macro(cx.sess().source_map())
    {
        return;
    }
    let file = normalized_filename(cx, span);
    let scope = classify_file_scope(&file, cx.sess().is_test_crate());
    if !matches!(scope, FileScope::UiFixture | FileScope::ToolClient) {
        return;
    }
    if !cx.tcx.visibility(def_id).is_public() {
        return;
    }
    let ident = match kind {
        FnKind::ItemFn(ident, ..) | FnKind::Method(ident, ..) => ident,
        FnKind::Closure => return,
    };
    let fn_name = ident.name.as_str();
    let sig = cx.tcx.fn_sig(def_id).instantiate_identity().skip_binder();
    if !ty_contains_leaked_command(cx, sig.output(), 0) {
        return;
    }
    if scope == FileScope::ToolClient
        && LEAKED_COMMAND_BUILDER_ALLOWLIST
            .iter()
            .any(|(allowed_file, allowed_fn)| {
                *allowed_fn == fn_name && matches_suffix(&file, allowed_file)
            })
    {
        return;
    }
    let diag_span = if decl.output.span().is_dummy() {
        span
    } else {
        decl.output.span()
    };
    emit_leaked_command_return(cx, diag_span, fn_name);
}

fn ty_contains_leaked_command<'tcx>(
    cx: &LateContext<'tcx>,
    ty: ty::Ty<'tcx>,
    depth: usize,
) -> bool {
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
                        if ty_contains_leaked_command(cx, out_ty, depth + 1) {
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
            if path_ends_with(&path, &["std", "process", "Command"])
                || path_ends_with(&path, &["tokio", "process", "Command"])
                || path_ends_with(&path, &["ManagedCommand"])
            {
                return true;
            }
            args.types()
                .any(|arg| ty_contains_leaked_command(cx, arg, depth + 1))
        }
        ty::Ref(_, inner, _) | ty::RawPtr(inner, _) | ty::Slice(inner) | ty::Array(inner, _) => {
            ty_contains_leaked_command(cx, *inner, depth + 1)
        }
        ty::Tuple(elems) => elems
            .iter()
            .any(|elem| ty_contains_leaked_command(cx, elem, depth + 1)),
        ty::Coroutine(_, args) => {
            ty_contains_leaked_command(cx, args.as_coroutine().return_ty(), depth + 1)
        }
        ty::Alias(_, alias_ty) => alias_ty
            .args
            .types()
            .any(|arg| ty_contains_leaked_command(cx, arg, depth + 1)),
        _ => false,
    }
}

fn emit_expr(cx: &LateContext<'_>, span: Span, api: &str, scope: FileScope) {
    cx.opt_span_lint(
        BAN_TOOL_ARGV_OUTSIDE_MANIFEST,
        Some(span),
        DiagDecorator(|diag| match scope {
            FileScope::CliProduction => {
                diag.primary_message(format!(
                    "`{api}` is forbidden in `crates/soldr-cli/src/` production code; route \
                     through a typed `ToolManifest` or reviewed `PassthroughCommand` with \
                     complete pre-finalized argv (soldr#5724, soldr#5718)"
                ));
            }
            FileScope::OtherWorkspaceCrate => {
                diag.primary_message(format!(
                    "`{api}` is forbidden outside tool `manifest.rs` / `*_manifest.rs`; route \
                     through a typed `ToolManifest` / `PlatformManifest` or reviewed \
                     `PassthroughCommand` instead (soldr#5718)"
                ));
            }
            FileScope::ToolClient | FileScope::UiFixture | FileScope::OutOfScope => {
                diag.primary_message(format!(
                    "`{api}` is forbidden inside typed tool modules outside `manifest.rs` / \
                     `*_manifest.rs`; render argv inside `ToolManifest::render` or \
                     `PlatformManifest::render` (soldr#5524, soldr#5660)"
                ));
            }
        }),
    );
}

fn emit_leaked_command_return(cx: &LateContext<'_>, span: Span, fn_name: &str) {
    cx.opt_span_lint(
        BAN_TOOL_ARGV_OUTSIDE_MANIFEST,
        Some(span),
        DiagDecorator(|diag| {
            diag.primary_message(format!(
                "public tool client method `{fn_name}` leaks a raw `Command` builder outside \
                 `manifest.rs` / `*_manifest.rs`; expose a `pub async fn` returning a typed \
                 result instead (soldr#5718)"
            ));
        }),
    );
}

// Exact renderer paths from the central registry. Kept as a compiled table
// so checking expressions never loads a file or parses JSON. The unit test
// below checks both directions with the registry read from the workspace.
const MANIFEST_RENDERERS: &[&str] = &[
    "crates/soldr-cache/src/cache_lib/tools/archive/manifest.rs",
    "crates/soldr-cache/src/cache_lib/tools/btrfs/manifest.rs",
    "crates/soldr-cache/src/cache_lib/tools/erofs/manifest.rs",
    "crates/soldr-cache/src/cache_lib/tools/native/manifest.rs",
    "crates/soldr-cli-build/src/tools/prooft/manifest.rs",
    "crates/soldr-cli-build/src/tools/python/manifest.rs",
    "crates/soldr-cli-build/src/tools/release/manifest.rs",
    "crates/soldr-cli-build/src/tools/soldr/manifest.rs",
    "crates/soldr-cli-build/src/tools/uv/manifest.rs",
    "crates/soldr-core/src/core/tools/cargo/manifest.rs",
    "crates/soldr-core/src/core/tools/cargo_stream/manifest.rs",
    "crates/soldr-core/src/core/tools/dylint/manifest.rs",
    "crates/soldr-core/src/core/tools/gdb/manifest.rs",
    "crates/soldr-core/src/core/tools/git/checkout_manifest.rs",
    "crates/soldr-core/src/core/tools/git/fixture_manifest.rs",
    "crates/soldr-core/src/core/tools/git/manifest.rs",
    "crates/soldr-core/src/core/tools/passthrough/manifest.rs",
    "crates/soldr-core/src/core/tools/perf/manifest.rs",
    "crates/soldr-core/src/core/tools/rustc/manifest.rs",
    "crates/soldr-core/src/core/tools/rustfmt/manifest.rs",
    "crates/soldr-core/src/core/tools/rustup/manifest.rs",
    "crates/soldr-core/src/core/tools/soldr_ui/manifest.rs",
    "crates/soldr-core/src/core/tools/tailscale/manifest.rs",
    "crates/soldr-fetch/src/fetch/tools/aria2/manifest.rs",
    "crates/soldr-fetch/src/fetch/tools/binary_probe/manifest.rs",
    "crates/soldr-fetch/src/fetch/tools/curl/manifest.rs",
    "crates/soldr-fetch/src/fetch/tools/rustup_init/manifest.rs",
    "crates/soldr-fetch/src/fetch/tools/uv_env/manifest.rs",
    "crates/soldr-fetch/src/fetch/tools/xcrun/manifest.rs",
];

fn is_allowed_manifest_filename(normalized: &str) -> bool {
    if !normalized.ends_with("manifest.rs") {
        return false;
    }
    if matches_suffix(
        normalized,
        "ui/ban_tool_argv_outside_manifest/allowed_manifest.rs",
    ) {
        return true;
    }
    let Some(start) = normalized.rfind("crates/") else {
        return false;
    };
    MANIFEST_RENDERERS
        .binary_search(&&normalized[start..])
        .is_ok()
}

fn is_test_filename(normalized: &str) -> bool {
    let base = normalized.rsplit('/').next().unwrap_or(normalized);
    base.ends_with("_tests.rs") || base == "tests.rs" || normalized.contains("/tests/")
}

fn classify_file_scope(normalized: &str, is_test_crate: bool) -> FileScope {
    if is_allowed_manifest_filename(normalized) {
        return FileScope::OutOfScope;
    }
    let is_ui_fixture = normalized.starts_with("ui/") || normalized.contains("/ui/");
    if is_ui_fixture {
        return FileScope::UiFixture;
    }
    if is_test_crate {
        return FileScope::OutOfScope;
    }
    if REGISTERED_MANAGED_COMMAND_OWNERS
        .iter()
        .any(|owner| matches_suffix(normalized, owner))
    {
        return FileScope::OutOfScope;
    }
    for prefix in TOOL_SUBDIR_ROOTS {
        if let Some(pos) = normalized.find(prefix) {
            let tail = &normalized[pos + prefix.len()..];
            // Only files inside a `<tool>/` subdirectory are tool clients;
            // root `mod.rs` and shared transport modules own `ToolManifest`
            // and `execute_async`.
            if !tail.contains('/') {
                return FileScope::OutOfScope;
            }
            return if is_test_filename(normalized) {
                FileScope::OutOfScope
            } else {
                FileScope::ToolClient
            };
        }
    }
    if let Some(pos) = normalized.find(PLATFORM_OPS_ROOT) {
        let tail = &normalized[pos + PLATFORM_OPS_ROOT.len()..];
        // `platform/ops/mod.rs` owns `InvocationPlan::to_command`;
        // test-only modules (`*_tests.rs`, `tests.rs`) are excluded.
        if tail != "mod.rs" && !is_test_filename(normalized) {
            return FileScope::ToolClient;
        }
        return FileScope::OutOfScope;
    }
    if let Some(pos) = normalized.find(CLI_SRC_ROOT) {
        let tail = &normalized[pos + CLI_SRC_ROOT.len()..];
        if !is_test_filename(normalized) && tail != "test_search_path.rs" {
            return FileScope::CliProduction;
        }
        return FileScope::OutOfScope;
    }
    if WORKSPACE_NON_PLATFORM_SRC_ROOTS
        .iter()
        .any(|prefix| matches_prefix(normalized, prefix))
        && !is_test_filename(normalized)
    {
        return FileScope::OtherWorkspaceCrate;
    }
    FileScope::OutOfScope
}

#[cfg(test)]
fn filename_is_in_scope(normalized: &str, is_test_crate: bool) -> bool {
    classify_file_scope(normalized, is_test_crate) != FileScope::OutOfScope
}

#[test]
fn ui() {
    crate::test_ui("ban_tool_argv_outside_manifest");
}

#[test]
fn scope_rules_cover_all_five_tool_roots_and_allow_manifests_and_transports() {
    // Shared transports, manifests, registered owners, and test modules are allowed.
    for allowed in [
        "crates/soldr-core/src/core/managed_command.rs",
        "crates/soldr-core/src/core/tools/mod.rs",
        "crates/soldr-core/src/core/tools/async_transport.rs",
        "crates/soldr-core/src/core/tools/git/manifest.rs",
        "crates/soldr-core/src/core/tools/git/fixture_manifest.rs",
        "crates/soldr-core/src/core/tools/git/checkout_manifest.rs",
        "crates/soldr-core/src/core/tools/git/manifest_conformance_tests.rs",
        "crates/soldr-core/src/core/tools/cargo_stream/manifest.rs",
        "crates/soldr-core/src/core/tools/cargo_stream/manifest_conformance_tests.rs",
        "crates/soldr-cache/src/cache_lib/tools/mod.rs",
        "crates/soldr-cache/src/cache_lib/tools/archive/manifest.rs",
        "crates/soldr-cache/src/cache_lib/tools/btrfs/manifest.rs",
        "crates/soldr-fetch/src/fetch/tools/mod.rs",
        "crates/soldr-fetch/src/fetch/tools/curl/manifest.rs",
        "crates/soldr-fetch/src/fetch/tools/aria2/manifest.rs",
        "crates/soldr-cli-build/src/tools/mod.rs",
        "crates/soldr-cli-build/src/tools/uv/manifest.rs",
        "crates/soldr-cli-build/src/tools/release/manifest.rs",
        "crates/soldr-platform/src/platform/ops/mod.rs",
        "crates/soldr-platform/src/platform/ops/ops_tests.rs",
        "crates/soldr-platform/src/platform_linux/process/mod.rs",
        "crates/soldr-cli/src/lint_cmd_tests.rs",
        "crates/soldr-cli/src/verdict/tests.rs",
        "crates/soldr-cli/src/test_search_path.rs",
    ] {
        assert!(
            !filename_is_in_scope(allowed, false),
            "expected `{allowed}` to be out of scope"
        );
    }

    // Client modules across all 5 tool roots, soldr-cli, and every other
    // non-platform workspace crate are in scope for production builds.
    for scoped in [
        "crates/soldr-core/src/core/tools/git/mod.rs",
        "crates/soldr-core/src/core/tools/git/repository.rs",
        "crates/soldr-core/src/core/tools/git/unregistered_manifest.rs",
        "crates/soldr-cli/src/other/manifest.rs",
        "crates/soldr-core/src/core/tools/git/checkout.rs",
        "crates/soldr-core/src/core/tools/cargo_stream/mod.rs",
        "crates/soldr-core/src/core/other.rs",
        "crates/soldr-cache/src/cache_lib/tools/archive/mod.rs",
        "crates/soldr-cache/src/cache_lib/tools/btrfs/mod.rs",
        "crates/soldr-cache/src/cache_lib/tools/erofs/mod.rs",
        "crates/soldr-cache/src/cache_lib/tools/native/mod.rs",
        "crates/soldr-fetch/src/fetch/tools/aria2/mod.rs",
        "crates/soldr-fetch/src/fetch/tools/curl/mod.rs",
        "crates/soldr-fetch/src/fetch/tools/xcrun/mod.rs",
        "crates/soldr-cli-build/src/tools/prooft/mod.rs",
        "crates/soldr-cli-build/src/tools/python/mod.rs",
        "crates/soldr-cli-build/src/tools/release/mod.rs",
        "crates/soldr-cli-build/src/tools/soldr/mod.rs",
        "crates/soldr-cli-build/src/tools/uv/mod.rs",
        "crates/soldr-platform/src/platform/ops/container.rs",
        "crates/soldr-platform/src/platform/ops/host.rs",
        "crates/soldr-platform/src/platform/ops/process.rs",
        "crates/soldr-platform/src/platform/ops/shell.rs",
        "crates/soldr-platform/src/platform/ops/systemd.rs",
        "crates/soldr-platform/src/platform/ops/exec.rs",
        "crates/soldr-cli/src/cargo_front_door/fast_fmt.rs",
        "crates/soldr-cli/src/cargo_front_door/run_prepare.rs",
        "crates/soldr-cli/src/install/acquire.rs",
        "crates/soldr-cli/src/remote_build/server.rs",
        "crates/soldr-cli/src/verdict/key.rs",
        "crates/soldr-cli-diagnostics/src/lib.rs",
        "crates/soldr-cli-remote/src/snapshot.rs",
        "crates/soldr-daemon/src/daemon/breach_forensics.rs",
        "crates/soldr-agent/src/checks.rs",
        "crates/soldr-nextest-wrapper/src/main.rs",
        "crates/soldr-ui/src/process.rs",
    ] {
        assert!(
            filename_is_in_scope(scoped, false),
            "expected `{scoped}` to be in scope"
        );
        assert!(
            !filename_is_in_scope(scoped, true),
            "expected `{scoped}` to skip `--test` harness crates"
        );
    }

    // Only the named positive UI fixture can construct raw flags.
    assert!(filename_is_in_scope(
        "ui/ban_tool_argv_outside_manifest/disallowed_fn_ptr_alias.rs",
        false
    ));
    assert!(!filename_is_in_scope(
        "ui/ban_tool_argv_outside_manifest/allowed_manifest.rs",
        false
    ));
}

#[test]
fn allowlists_are_sorted_unique_and_zero_slack() {
    use std::collections::BTreeSet;

    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("repo root");

    let registry: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(repo_root.join("crates/soldr-core/src/core/tools/registry.json"))
            .unwrap(),
    )
    .unwrap();
    let owners: BTreeSet<&str> = registry["tools"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|tool| {
            std::iter::once(&tool["owner_module"])
                .chain(tool["additional_owners"].as_array().into_iter().flatten())
        })
        .filter_map(serde_json::Value::as_str)
        .filter(|path| path.ends_with("manifest.rs"))
        .collect();
    assert_eq!(
        owners.into_iter().collect::<Vec<_>>(),
        MANIFEST_RENDERERS,
        "Dylint renderer list must match registry.json"
    );

    // 1. Direct ManagedCommand outside the 5 tool roots must remain drained at 0.
    assert!(
        RESIDUAL_OUTSIDE_TOOL_ROOT_MANAGED_COMMAND_ALLOWLIST.is_empty(),
        "RESIDUAL_OUTSIDE_TOOL_ROOT_MANAGED_COMMAND_ALLOWLIST is drained to 0; never re-add entries (soldr#5718)"
    );

    // 2. Residual CommandSpec sites: sorted, unique, exist, and still reference CommandSpec::.
    let mut prev_cs: Option<&str> = None;
    for entry in RESIDUAL_COMMAND_SPEC_ALLOWLIST {
        if let Some(prev) = prev_cs {
            assert!(
                prev < *entry,
                "RESIDUAL_COMMAND_SPEC_ALLOWLIST must be strictly sorted (`{prev}` >= `{entry}`)"
            );
        }
        prev_cs = Some(entry);
        let text = std::fs::read_to_string(repo_root.join(entry))
            .unwrap_or_else(|e| panic!("CommandSpec allowlist entry `{entry}` missing: {e}"));
        let prod = crate::ban_std_pathbuf::strip_cfg_test_tail(&text);
        assert!(
            prod.contains("CommandSpec::"),
            "stale RESIDUAL_COMMAND_SPEC_ALLOWLIST entry `{entry}` no longer references CommandSpec::; remove it!"
        );
    }

    // 3. Leaked Command builder allowlist: sorted, unique, exist, and still expose `pub fn <name> ... -> ...Command`.
    let mut seen = BTreeSet::new();
    let mut prev_leaked: Option<(&str, &str)> = None;
    for &(file, fn_name) in LEAKED_COMMAND_BUILDER_ALLOWLIST {
        assert!(
            classify_file_scope(file, false) == FileScope::ToolClient,
            "LEAKED_COMMAND_BUILDER_ALLOWLIST entry `({file}, {fn_name})` is not in ToolClient scope"
        );
        assert!(
            seen.insert((file, fn_name)),
            "duplicate LEAKED_COMMAND_BUILDER_ALLOWLIST entry `({file}, {fn_name})`"
        );
        if let Some(prev) = prev_leaked {
            assert!(
                prev < (file, fn_name),
                "LEAKED_COMMAND_BUILDER_ALLOWLIST must be strictly sorted (`{prev:?}` >= `({file}, {fn_name})`)"
            );
        }
        prev_leaked = Some((file, fn_name));

        let text = std::fs::read_to_string(repo_root.join(file))
            .unwrap_or_else(|e| panic!("leaked builder allowlist file `{file}` missing: {e}"));
        let prod = crate::ban_std_pathbuf::strip_cfg_test_tail(&text);
        let lines: Vec<&str> = prod.lines().collect();
        let needle = format!("pub fn {fn_name}");
        let async_needle = format!("pub async fn {fn_name}");
        let still_leaks = lines.iter().enumerate().any(|(i, line)| {
            let trimmed = line.split("//").next().unwrap_or("").trim();
            if !(trimmed.starts_with(&needle) || trimmed.starts_with(&async_needle)) {
                return false;
            }
            let sig: String = lines[i..(i + 12).min(lines.len())]
                .iter()
                .map(|l| l.split("//").next().unwrap_or("").trim())
                .collect::<Vec<_>>()
                .join(" ");
            let header = sig.split('{').next().unwrap_or(&sig);
            let ret = header.split("->").nth(1).unwrap_or("");
            ret.contains("Command")
        });
        assert!(
            still_leaks,
            "stale LEAKED_COMMAND_BUILDER_ALLOWLIST entry `({file}, {fn_name})`: \
             method no longer returns `Command` in production code — remove it! (soldr#5718)"
        );
    }
}

#[test]
fn workspace_cargo_toml_covers_every_non_platform_member() {
    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("repo root");
    let cargo_toml =
        std::fs::read_to_string(repo_root.join("Cargo.toml")).expect("read workspace Cargo.toml");
    let members = crate::ban_raw_command_new::parse_workspace_members(&cargo_toml);
    assert!(
        members.len() >= 12,
        "expected all workspace crates in Cargo.toml, found {}: {members:?}",
        members.len()
    );
    for member in members
        .iter()
        .filter(|m| m.as_str() != "crates/soldr-platform")
    {
        let probe_file = format!("{member}/src/lib.rs");
        assert!(
            filename_is_in_scope(&probe_file, false),
            "non-platform workspace member `{member}` is NOT covered by \
             BAN_TOOL_ARGV_OUTSIDE_MANIFEST (`filename_is_in_scope({probe_file:?}) == false`); \
             add `{member}/src/` to WORKSPACE_NON_PLATFORM_SRC_ROOTS (soldr#5718)"
        );
    }
}
