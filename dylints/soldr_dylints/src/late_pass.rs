//! Single merged late lint pass driving all soldr late lints (soldr#4776).
//!
//! Returns early on uninspected expression kinds, then resolves the normalized
//! source filename and callee def path at most once per expression before
//! dispatching to every registered late lint. Each lint retains its own scope
//! rules and diagnostics.

use std::cell::OnceCell;

use rustc_hir::def::Res;
use rustc_hir::def_id::LocalDefId;
use rustc_hir::intravisit::FnKind;
use rustc_hir::{AmbigArg, Body, Expr, ExprKind, FnDecl, Item, LetStmt, Ty};
use rustc_lint::{LateContext, LateLintPass, LintContext, LintPass, LintVec};
use rustc_span::{symbol::Symbol, FileName, RemapPathScopeComponents, Span};

use crate::{
    ban_direct_rustc_wrapper_env_mutation, ban_direct_state_db_open_in_cli,
    ban_proc_macro_env_read, ban_raw_command_new, ban_raw_ipc_transport, ban_raw_local_socket_name,
    ban_raw_network_access, ban_raw_pid_signal, ban_raw_process_creation,
    ban_raw_std_env_consts_cmp, ban_raw_sync_primitive, ban_raw_target_triple_string_ops,
    ban_result_err_string, ban_sqlite_open_in_loop, ban_std_pathbuf,
    ban_stringly_closed_set_struct_field, ban_swallowed_child_stdio,
    ban_tool_argv_outside_manifest, ban_unleased_remove_dir_all,
};

/// Every lint the merged pass emits. `register_lints` registers exactly this
/// list, and a unit test pins it against the late-lint modules.
pub(crate) fn late_lints() -> LintVec {
    vec![
        ban_direct_rustc_wrapper_env_mutation::BAN_DIRECT_RUSTC_WRAPPER_ENV_MUTATION,
        ban_direct_state_db_open_in_cli::BAN_DIRECT_STATE_DB_OPEN_IN_CLI,
        ban_proc_macro_env_read::BAN_PROC_MACRO_ENV_READ,
        ban_raw_command_new::BAN_RAW_COMMAND_NEW,
        ban_raw_ipc_transport::BAN_RAW_IPC_TRANSPORT,
        ban_raw_local_socket_name::BAN_RAW_LOCAL_SOCKET_NAME,
        ban_raw_network_access::BAN_RAW_NETWORK_ACCESS,
        ban_raw_pid_signal::BAN_RAW_PID_SIGNAL,
        ban_raw_process_creation::BAN_RAW_PROCESS_CREATION,
        ban_raw_std_env_consts_cmp::BAN_RAW_STD_ENV_CONSTS_CMP,
        ban_raw_sync_primitive::BAN_RAW_SYNC_PRIMITIVE,
        ban_raw_sync_primitive::BAN_PRODUCTION_BARRIER,
        ban_raw_sync_primitive::BAN_BLOCKING_IN_RAYON,
        ban_raw_sync_primitive::BAN_LONG_CHILD_INTERNAL_SYNC,
        ban_raw_sync_primitive::BAN_DISCARDED_WAIT_RESULT,
        ban_raw_sync_primitive::BAN_BLOCKING_IN_ASYNC,
        ban_raw_target_triple_string_ops::BAN_RAW_TARGET_TRIPLE_STRING_OPS,
        ban_result_err_string::BAN_RESULT_ERR_STRING,
        ban_swallowed_child_stdio::BAN_SWALLOWED_CHILD_STDIO,
        ban_sqlite_open_in_loop::BAN_SQLITE_OPEN_IN_LOOP,
        ban_std_pathbuf::BAN_STD_PATHBUF,
        ban_stringly_closed_set_struct_field::BAN_STRINGLY_CLOSED_SET_STRUCT_FIELD,
        ban_tool_argv_outside_manifest::BAN_TOOL_ARGV_OUTSIDE_MANIFEST,
        ban_unleased_remove_dir_all::BAN_UNLEASED_REMOVE_DIR_ALL,
    ]
}

#[derive(Default)]
pub(crate) struct SoldrLatePass;

impl LintPass for SoldrLatePass {
    fn name(&self) -> &'static str {
        "SoldrLatePass"
    }

    fn get_lints(&self) -> LintVec {
        late_lints()
    }
}

/// What every late lint needs to know about one expression.
pub(crate) struct ExprCtx<'a, 'tcx> {
    pub cx: &'a LateContext<'tcx>,
    pub expr: &'tcx Expr<'tcx>,
    /// The expression's source filename with `\` normalized to `/`.
    pub file: String,
    /// Whether this is a `--test` harness build.
    pub is_test_crate: bool,
    def_path: OnceCell<Option<Vec<Symbol>>>,
}

impl ExprCtx<'_, '_> {
    /// The def path of a method call's or a path expression's target,
    /// resolved once and shared by every lint.
    pub fn def_path(&self) -> Option<&[Symbol]> {
        self.def_path
            .get_or_init(|| {
                let def_id = match self.expr.kind {
                    ExprKind::MethodCall(..) => self
                        .cx
                        .typeck_results()
                        .type_dependent_def_id(self.expr.hir_id),
                    ExprKind::Path(qpath) => match self.cx.qpath_res(&qpath, self.expr.hir_id) {
                        Res::Def(_, def_id) => Some(def_id),
                        _ => None,
                    },
                    _ => None,
                };
                def_id.map(|def_id| self.cx.get_def_path(def_id).to_vec())
            })
            .as_deref()
    }
}

/// Whether any late lint can act on an expression of this kind. Every lint
/// matches a method call or a resolved path; `ban_swallowed_child_stdio`
/// also matches struct literals, and `ban_long_child_internal_sync`
/// inspects the arguments of a call.
pub(crate) fn kind_is_linted(kind: &ExprKind<'_>) -> bool {
    matches!(
        kind,
        ExprKind::MethodCall(..)
            | ExprKind::Path(..)
            | ExprKind::Struct(..)
            | ExprKind::Call(..)
            | ExprKind::Binary(..)
            | ExprKind::Match(..)
    )
}

impl<'tcx> LateLintPass<'tcx> for SoldrLatePass {
    fn check_crate(&mut self, cx: &LateContext<'tcx>) {
        ban_sqlite_open_in_loop::check_crate(cx);
    }

    fn check_expr(&mut self, cx: &LateContext<'tcx>, expr: &'tcx Expr<'tcx>) {
        if !kind_is_linted(&expr.kind) {
            return;
        }
        let ctx = ExprCtx {
            cx,
            expr,
            file: normalized_filename(cx, expr.span),
            is_test_crate: cx.sess().is_test_crate(),
            def_path: OnceCell::new(),
        };
        // Before the vendored return: this ban covers zccache's macros too.
        ban_proc_macro_env_read::check_expr(&ctx);
        if is_vendored_zccache_file(&ctx.file) {
            ban_std_pathbuf::check_expr(&ctx);
            return;
        }
        ban_direct_rustc_wrapper_env_mutation::check_expr(&ctx);
        ban_direct_state_db_open_in_cli::check_expr(&ctx);
        ban_raw_command_new::check_expr(&ctx);
        ban_raw_ipc_transport::check_expr(&ctx);
        ban_raw_local_socket_name::check_expr(&ctx);
        ban_raw_network_access::check_expr(&ctx);
        ban_raw_pid_signal::check_expr(&ctx);
        ban_raw_process_creation::check_expr(&ctx);
        ban_raw_std_env_consts_cmp::check_expr(&ctx);
        ban_raw_sync_primitive::check_expr(&ctx);
        ban_raw_target_triple_string_ops::check_expr(&ctx);
        ban_swallowed_child_stdio::check_expr(&ctx);
        ban_sqlite_open_in_loop::check_expr(&ctx);
        ban_std_pathbuf::check_expr(&ctx);
        ban_tool_argv_outside_manifest::check_expr(&ctx);
        ban_unleased_remove_dir_all::check_expr(&ctx);
    }

    fn check_fn(
        &mut self,
        cx: &LateContext<'tcx>,
        kind: FnKind<'tcx>,
        decl: &'tcx FnDecl<'tcx>,
        body: &'tcx Body<'tcx>,
        span: Span,
        def_id: LocalDefId,
    ) {
        if is_vendored_zccache_file(&normalized_filename(cx, span)) {
            ban_std_pathbuf::check_fn(cx, kind, decl, body, span, def_id);
            return;
        }
        ban_result_err_string::check_fn(cx, kind, decl, body, span, def_id);
        ban_std_pathbuf::check_fn(cx, kind, decl, body, span, def_id);
        ban_tool_argv_outside_manifest::check_fn(cx, kind, decl, body, span, def_id);
    }

    fn check_item(&mut self, cx: &LateContext<'tcx>, item: &'tcx Item<'tcx>) {
        if is_vendored_zccache_file(&normalized_filename(cx, item.span)) {
            ban_std_pathbuf::check_item(cx, item);
            return;
        }
        ban_raw_process_creation::check_item(cx, item);
        ban_result_err_string::check_item(cx, item);
        ban_std_pathbuf::check_item(cx, item);
        ban_stringly_closed_set_struct_field::check_item(cx, item);
    }

    fn check_local(&mut self, cx: &LateContext<'tcx>, local: &'tcx LetStmt<'tcx>) {
        if is_vendored_zccache_file(&normalized_filename(cx, local.span)) {
            ban_std_pathbuf::check_local(cx, local);
            return;
        }
        ban_raw_sync_primitive::check_local(cx, local);
        ban_std_pathbuf::check_local(cx, local);
    }

    fn check_ty(&mut self, cx: &LateContext<'tcx>, ty: &'tcx Ty<'tcx, AmbigArg>) {
        ban_std_pathbuf::check_ty(cx, ty);
    }
}

/// Whether `normalized` belongs to the vendored `_vender/zccache` workspace,
/// where only cross-workspace lints (`ban_std_pathbuf`) apply (soldr#5839).
pub(crate) fn is_vendored_zccache_file(normalized: &str) -> bool {
    normalized.contains("/_vender/zccache/")
        || normalized.starts_with("_vender/zccache/")
        || normalized.contains("/crates/zccache")
        || normalized.starts_with("crates/zccache")
}

/// The source filename of `span`, with `\` normalized to `/`.
pub(crate) fn normalized_filename(cx: &LateContext<'_>, span: Span) -> String {
    let filename = match cx.sess().source_map().span_to_filename(span) {
        FileName::Real(real_filename) => real_filename
            .local_path()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_else(|| {
                real_filename
                    .path(RemapPathScopeComponents::DIAGNOSTICS)
                    .to_string_lossy()
                    .into_owned()
            }),
        filename => filename
            .display(RemapPathScopeComponents::DIAGNOSTICS)
            .to_string(),
    };
    filename.replace('\\', "/")
}

/// Whether `path` ends with the segments in `expected`. Compares symbol text,
/// so nothing is interned per call.
pub(crate) fn path_ends_with(path: &[Symbol], expected: &[&str]) -> bool {
    path.len() >= expected.len()
        && path[path.len() - expected.len()..]
            .iter()
            .zip(expected)
            .all(|(actual, expected)| actual.as_str() == *expected)
}

/// Every `src/<lint>.rs` module that declares a late lint.
#[cfg(test)]
const LATE_LINT_MODULES: &[&str] = &[
    "ban_direct_rustc_wrapper_env_mutation",
    "ban_direct_state_db_open_in_cli",
    "ban_proc_macro_env_read",
    "ban_raw_command_new",
    "ban_raw_ipc_transport",
    "ban_raw_local_socket_name",
    "ban_raw_network_access",
    "ban_raw_pid_signal",
    "ban_raw_process_creation",
    "ban_raw_std_env_consts_cmp",
    "ban_raw_sync_primitive",
    "ban_raw_target_triple_string_ops",
    "ban_result_err_string",
    "ban_sqlite_open_in_loop",
    "ban_std_pathbuf",
    "ban_stringly_closed_set_struct_field",
    "ban_swallowed_child_stdio",
    "ban_tool_argv_outside_manifest",
    "ban_unleased_remove_dir_all",
];

/// A lint left out of the merged pass is registered nowhere, so its UI tests
/// would fail -- but only if someone also remembered its UI test. This pins
/// the merged pass to the lint declarations directly.
#[test]
fn merged_pass_carries_every_late_lint() {
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut declared = Vec::new();
    for entry in std::fs::read_dir(&src).expect("read src/") {
        let path = entry.expect("dir entry").path();
        let text = std::fs::read_to_string(&path).expect("read lint source");
        if path.file_name().is_some_and(|name| name != "late_pass.rs")
            && (text.contains("pub(crate) fn check_expr(ctx: &ExprCtx")
                || text.contains("pub(crate) fn check_item<'tcx>(")
                || text.contains("pub(crate) fn check_fn<'tcx>("))
        {
            declared.push(
                path.file_stem()
                    .and_then(|stem| stem.to_str())
                    .expect("utf-8 file stem")
                    .to_string(),
            );
        }
    }
    declared.sort();
    assert_eq!(declared, LATE_LINT_MODULES, "late-lint modules drifted");

    // Every lint each late module declares must be registered by the merged
    // pass. A module may declare several (ban_raw_sync_primitive declares six).
    let mut expected: Vec<String> = Vec::new();
    for module in LATE_LINT_MODULES {
        let text =
            std::fs::read_to_string(src.join(format!("{module}.rs"))).expect("read lint module");
        for block in text.split("crate::declare_lint! {").skip(1) {
            let name = block
                .lines()
                .map(str::trim)
                .find_map(|line| line.strip_prefix("pub ")?.strip_suffix(','))
                .expect("declare_lint! names a `pub NAME,`");
            expected.push(name.to_ascii_lowercase());
        }
    }
    expected.sort();
    let mut registered: Vec<String> = late_lints().iter().map(|lint| lint.name_lower()).collect();
    registered.sort();
    assert_eq!(registered, expected, "merged pass lint list drifted");

    let pass = std::fs::read_to_string(src.join("late_pass.rs")).expect("read late_pass.rs");
    for module in LATE_LINT_MODULES {
        let text =
            std::fs::read_to_string(src.join(format!("{module}.rs"))).expect("read lint module");
        if text.contains("pub(crate) fn check_expr(ctx: &ExprCtx") {
            assert!(
                pass.contains(&format!("{module}::check_expr(&ctx);")),
                "SoldrLatePass::check_expr does not call {module}"
            );
        }
        if text.contains("pub(crate) fn check_item<'tcx>(") {
            assert!(
                pass.contains(&format!("{module}::check_item(cx, item);")),
                "SoldrLatePass::check_item does not call {module}"
            );
        }
        if text.contains("pub(crate) fn check_fn<'tcx>(") {
            assert!(
                pass.contains(&format!(
                    "{module}::check_fn(cx, kind, decl, body, span, def_id);"
                )),
                "SoldrLatePass::check_fn does not call {module}"
            );
        }
    }
    assert!(
        pass.contains("ban_raw_sync_primitive::check_local(cx, local);"),
        "SoldrLatePass::check_local does not call ban_raw_sync_primitive"
    );
    assert!(
        pass.contains("ban_std_pathbuf::check_local(cx, local);"),
        "SoldrLatePass::check_local does not call ban_std_pathbuf"
    );
    assert!(
        pass.contains("ban_std_pathbuf::check_ty(cx, ty);"),
        "SoldrLatePass::check_ty does not call ban_std_pathbuf"
    );
}

#[test]
fn only_linted_kinds_reach_the_lints() {
    let pass = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/late_pass.rs"),
    )
    .expect("read late_pass.rs");
    let check_expr = pass
        .split("fn check_expr(&mut self")
        .nth(1)
        .expect("SoldrLatePass::check_expr");
    let gate = check_expr.find("kind_is_linted").expect("kind gate");
    let lookup = check_expr
        .find("normalized_filename")
        .expect("filename lookup");
    assert!(
        gate < lookup,
        "the expression-kind gate must run before the source-file lookup"
    );
}
