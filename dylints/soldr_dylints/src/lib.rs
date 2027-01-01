#![feature(rustc_private, default_field_values)]

extern crate rustc_ast;
#[allow(unused_extern_crates)]
extern crate rustc_driver;
extern crate rustc_errors;
extern crate rustc_hir;
extern crate rustc_lint;
extern crate rustc_lint_defs;
extern crate rustc_middle;
extern crate rustc_session;
extern crate rustc_span;
extern crate rustc_structures;

pub(crate) use rustc_lint_defs::declare_lint;

use rustc_lint::LintStore;
use rustc_session::Session;

mod ban_direct_rustc_wrapper_env_mutation;
mod ban_direct_state_db_open_in_cli;
mod ban_proc_macro_env_read;
mod ban_raw_command_new;
mod ban_raw_ipc_transport;
mod ban_raw_local_socket_name;
mod ban_raw_network_access;
mod ban_raw_pid_signal;
mod ban_raw_process_creation;
mod ban_raw_std_env_consts_cmp;
mod ban_raw_sync_primitive;
mod ban_raw_target_triple_string_ops;
mod ban_result_err_string;
mod ban_sqlite_open_in_loop;
mod ban_std_pathbuf;
mod ban_stringly_closed_set_struct_field;
mod ban_swallowed_child_stdio;
mod ban_tool_argv_outside_manifest;
mod ban_unleased_remove_dir_all;
mod late_pass;

#[cfg(test)]
mod ui_harness;
#[cfg(test)]
mod ui_harness_env;

// Ensure that changing the following environment variable causes Cargo to
// rebuild the library and invoke `dylint-link` again.
const _: Option<&str> = option_env!("DYLINT_LINK_ENABLE_COPY_LIBRARY");

const DYLINT_ABI_VERSION: &str = "0.1.0";

#[doc(hidden)]
#[no_mangle]
pub extern "C" fn dylint_version() -> *mut std::os::raw::c_char {
    std::ffi::CString::new(DYLINT_ABI_VERSION)
        .expect("DYLINT_ABI_VERSION contains no interior NUL")
        .into_raw()
}

#[no_mangle]
#[allow(clippy::no_mangle_with_rust_abi)]
pub fn register_lints(_sess: &Session, lint_store: &mut LintStore) {
    // soldr#4776: no lint reads dylint.toml, so skip the config loader, which
    // spawns a Cargo metadata query once per checked crate.
    // soldr#4776: the two whole-file text scans (platform cfg boundary, env
    // flag parsing) run in the gate over every crates/**.rs file instead:
    // .github/scripts/platform_cfg_boundary_ratchet.py and env_flag_boundary.py.
    // soldr#4776: one late pass runs every late lint, so each expression's
    // filename and callee path are resolved once instead of once per lint.
    lint_store.register_lints(&late_pass::late_lints());
    lint_store.register_late_lint_pass(Box::new(|_| Box::new(late_pass::SoldrLatePass)));
}

#[cfg(test)]
fn test_ui(lint: &str) {
    // Each fixture suite originally loaded only its own lint.
    let flags: Vec<String> = [
        "ban_direct_rustc_wrapper_env_mutation",
        "ban_direct_state_db_open_in_cli",
        "ban_proc_macro_env_read",
        "ban_raw_command_new",
        "ban_raw_ipc_transport",
        "ban_raw_local_socket_name",
        "ban_raw_network_access",
        "ban_raw_pid_signal",
        "ban_raw_process_creation",
        "ban_raw_sync_primitive",
        "ban_production_barrier",
        "ban_blocking_in_rayon",
        "ban_long_child_internal_sync",
        "ban_discarded_wait_result",
        "ban_blocking_in_async",
        "ban_swallowed_child_stdio",
        "ban_sqlite_open_in_loop",
        "ban_raw_target_triple_string_ops",
        "ban_raw_std_env_consts_cmp",
        "ban_result_err_string",
        "ban_std_pathbuf",
        "ban_stringly_closed_set_struct_field",
        "ban_tool_argv_outside_manifest",
        "ban_unleased_remove_dir_all",
    ]
    .into_iter()
    .filter(|name| *name != lint)
    .map(|name| format!("-A{name}"))
    .collect();
    ui_harness::run_ui_suite(lint, flags);
}
