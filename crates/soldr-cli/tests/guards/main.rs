//! Repository invariant guards: source-policy lints, manifest/version lockstep,
//! binary layout, and frozen-surface contract checks.
//!
//! soldr#2934: one linked test binary per category instead of one per source
//! file. Each module below was previously its own top-level test binary, so
//! test IDs are now `<module>::<test_name>`.

#[path = "../common/mod.rs"]
mod common;

mod alias_error_surface_guard;
mod async_tool_boundary_guard;
mod ban_std_pathbuf_ratchet;
mod build_session_order_lint;
mod canonical_profile_plan;
mod canonical_targets_parity;
mod canonical_targets_sync;
mod cargo_args_parser_guard;
mod cargo_lock_kind_guard;
mod cfg_test_strip;
mod cli_ci_test;
mod cli_command_boundary_guard;
mod cli_lint;
mod cli_startup_smoke;
mod color_predicate_guard;
mod daemon_console_policy_guard;
mod daemon_env_docs_guard;
mod daemon_startup_order_lint;
mod daemon_state_db_ownership_guard;
mod dylint_fake_cdylib_guard;
mod env_lock_lint;
mod env_registry_guard;
mod feature_unification_guard;
mod front_door_path_guard;
mod headless_ui_decoupling;
mod indirect_launch_guard;
mod isolated_daemon_readiness_diagnostics;
mod linker_shared_resolver_lint;
mod msrv_doc_matches_manifest;
mod mtime_owner_workspace;
mod multicall_bin_layout;
mod no_panicking_argv_collection;
mod no_presence_only_soldr_flag_lint;
mod no_rustup_bypass_lint;
mod no_standalone_spawn_lint;
mod no_target_hardlink_lint;
mod no_timed_test_guard;
mod no_unleased_remove_dir_all_lint;
mod offline_root_guard;
mod phase5_contract;
mod piped_child_drain_lint;
mod portable_cache_key_path_guard;
mod proc_macro_env_approved_guard;
mod process_isolation_lint;
mod replay_nextest;
mod replay_nextest_windows;
mod runtime_alias_identity;
mod rust_lane_include_str_guard;
mod soldr_error_other_ratchet;
mod static_liblzma;
mod target_env_plan_guard;
mod target_hygiene;
mod tool_manifest_guard;
mod tool_registry_guard;
mod version_lockstep;
mod worktree_adversarial_guards;
mod zccache_lifecycle_retirement_lint;
