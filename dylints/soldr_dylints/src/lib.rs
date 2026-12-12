#![feature(rustc_private)]

extern crate rustc_ast;
extern crate rustc_errors;
extern crate rustc_hir;
extern crate rustc_lint;
extern crate rustc_session;
extern crate rustc_span;

use rustc_lint::LintStore;
use rustc_session::Session;

mod ban_platform_cfg_outside_boundary;
mod ban_raw_env_flag;
mod ban_raw_ipc_transport;
mod ban_raw_local_socket_name;
mod ban_raw_network_access;
mod ban_raw_process_creation;
mod ban_raw_sync_primitive;
mod ban_swallowed_child_stdio;
mod late_pass;

dylint_linting::dylint_library!();

#[no_mangle]
#[allow(clippy::no_mangle_with_rust_abi)]
pub fn register_lints(_sess: &Session, lint_store: &mut LintStore) {
    // soldr#4776: no lint reads dylint.toml, so skip the config loader, which
    // spawns a Cargo metadata query once per checked crate.
    lint_store
        .register_lints(&[ban_platform_cfg_outside_boundary::BAN_PLATFORM_CFG_OUTSIDE_BOUNDARY]);
    lint_store.register_pre_expansion_lint_pass(Box::new(|| {
        Box::new(ban_platform_cfg_outside_boundary::BanPlatformCfgOutsideBoundary::default())
    }));
    lint_store.register_lints(&[ban_raw_env_flag::BAN_RAW_ENV_FLAG]);
    lint_store.register_pre_expansion_lint_pass(Box::new(|| {
        Box::new(ban_raw_env_flag::BanRawEnvFlag::default())
    }));
    // soldr#4776: one late pass runs every late lint, so each expression's
    // filename and callee path are resolved once instead of once per lint.
    lint_store.register_lints(&late_pass::late_lints());
    lint_store.register_late_lint_pass(Box::new(|_| Box::new(late_pass::SoldrLatePass)));
}

#[cfg(test)]
fn test_ui(lint: &str) {
    // Each fixture suite originally loaded only its own lint.
    let flags = [
        "ban_platform_cfg_outside_boundary",
        "ban_raw_env_flag",
        "ban_raw_ipc_transport",
        "ban_raw_local_socket_name",
        "ban_raw_network_access",
        "ban_raw_process_creation",
        "ban_raw_sync_primitive",
        "ban_production_barrier",
        "ban_blocking_in_rayon",
        "ban_long_child_internal_sync",
        "ban_discarded_wait_result",
        "ban_blocking_in_async",
        "ban_swallowed_child_stdio",
    ]
    .into_iter()
    .filter(|name| *name != lint)
    .map(|name| format!("-A{name}"));
    dylint_testing::ui::Test::src_base(env!("CARGO_PKG_NAME"), format!("ui/{lint}"))
        .rustc_flags(flags)
        .run();
}
