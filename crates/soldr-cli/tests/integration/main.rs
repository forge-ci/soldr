//! Unified integration test binary for `soldr-cli` (soldr#5473).
//!
//! Consolidates the eight runtime/feature integration categories (`broker`,
//! `cache_gc`, `cargo_front_door`, `cook_dylint`, `daemon`, `fetch_tools`,
//! `perf`, `toolchain_env`) into one linked executable alongside `guards`.
//! Keeping source files in their category subdirectories via `#[path = ...]`
//! preserves every module path (`<module>::<test_name>`), every Nextest filter,
//! and every file-based contract while cutting 8 redundant full-graph static
//! links of `soldr_cli` + `zccache` down to 1.

#[path = "../common/mod.rs"]
mod common;

// --- broker ---
#[path = "../broker/broker_identity_pipe.rs"]
mod broker_identity_pipe;
#[path = "../broker/broker_identity_unix.rs"]
mod broker_identity_unix;
#[path = "../broker/cli_broker_accept_fault.rs"]
mod cli_broker_accept_fault;
#[path = "../broker/cli_broker_handle_leak.rs"]
mod cli_broker_handle_leak;
#[path = "../broker/cli_broker_open_file_limit.rs"]
mod cli_broker_open_file_limit;
#[path = "../broker/cli_broker_purge.rs"]
mod cli_broker_purge;
#[path = "../broker/cli_broker_resurrection.rs"]
mod cli_broker_resurrection;
#[path = "../broker/cli_broker_routes.rs"]
mod cli_broker_routes;
#[path = "../broker/cli_broker_single_instance.rs"]
mod cli_broker_single_instance;
#[path = "../broker/cli_broker_status.rs"]
mod cli_broker_status;
#[path = "../broker/cli_broker_stop.rs"]
mod cli_broker_stop;
#[path = "../broker/cli_broker_wedged_daemon.rs"]
mod cli_broker_wedged_daemon;
#[path = "../broker/cli_build_alias_parity.rs"]
mod cli_build_alias_parity;
#[path = "../broker/cli_build_fetch_overlap.rs"]
mod cli_build_fetch_overlap;
#[path = "../broker/cli_jobs_routing.rs"]
mod cli_jobs_routing;
#[path = "../broker/cli_kill_matrix.rs"]
mod cli_kill_matrix;
#[path = "../broker/isolated_daemon_shared_copy.rs"]
mod isolated_daemon_shared_copy;

// --- cache_gc ---
#[path = "../cache_gc/agent_worktree_share.rs"]
mod agent_worktree_share;
#[path = "../cache_gc/c_out_dir_cross_target.rs"]
mod c_out_dir_cross_target;
#[path = "../cache_gc/cli_cache.rs"]
mod cli_cache;
#[path = "../cache_gc/cli_cache_prune.rs"]
mod cli_cache_prune;
#[path = "../cache_gc/cli_cache_snapshot.rs"]
mod cli_cache_snapshot;
#[path = "../cache_gc/cli_cache_snapshot_scale.rs"]
mod cli_cache_snapshot_scale;
#[path = "../cache_gc/cli_cache_trim.rs"]
mod cli_cache_trim;
#[path = "../cache_gc/cli_gc.rs"]
mod cli_gc;
#[path = "../cache_gc/cli_gc_auto_sweep.rs"]
mod cli_gc_auto_sweep;
#[path = "../cache_gc/cli_gc_extras.rs"]
mod cli_gc_extras;
#[path = "../cache_gc/cli_gc_git_checkouts.rs"]
mod cli_gc_git_checkouts;
#[path = "../cache_gc/cli_gc_observability.rs"]
mod cli_gc_observability;
#[path = "../cache_gc/cli_gc_registry_src.rs"]
mod cli_gc_registry_src;
#[path = "../cache_gc/cli_gc_report_only.rs"]
mod cli_gc_report_only;
#[path = "../cache_gc/cli_gc_roots.rs"]
mod cli_gc_roots;
#[path = "../cache_gc/cli_gc_rustup_purge.rs"]
mod cli_gc_rustup_purge;
#[path = "../cache_gc/cli_gc_target.rs"]
mod cli_gc_target;
#[path = "../cache_gc/cli_gc_target_subtrees.rs"]
mod cli_gc_target_subtrees;
#[path = "../cache_gc/cook_auto_gc.rs"]
mod cook_auto_gc;
#[path = "../cache_gc/fjall_kv_metadata.rs"]
mod fjall_kv_metadata;
#[path = "../cache_gc/out_dir_cross_worktree.rs"]
mod out_dir_cross_worktree;
#[path = "../cache_gc/target_cc_cache.rs"]
mod target_cc_cache;
#[path = "../cache_gc/windows_delete_semantics.rs"]
mod windows_delete_semantics;

// --- cargo_front_door ---
#[path = "../cargo_front_door/cli_cargo_basic.rs"]
mod cli_cargo_basic;
#[path = "../cargo_front_door/cli_cargo_canonical.rs"]
mod cli_cargo_canonical;
#[path = "../cargo_front_door/cli_cargo_clippy_fixture.rs"]
mod cli_cargo_clippy_fixture;
#[path = "../cargo_front_door/cli_cargo_doc_routes.rs"]
mod cli_cargo_doc_routes;
#[path = "../cargo_front_door/cli_cargo_dylint_link.rs"]
mod cli_cargo_dylint_link;
#[path = "../cargo_front_door/cli_cargo_linker.rs"]
mod cli_cargo_linker;
#[path = "../cargo_front_door/cli_cargo_native_cc.rs"]
mod cli_cargo_native_cc;
#[path = "../cargo_front_door/cli_cargo_nested_cargo_guard.rs"]
mod cli_cargo_nested_cargo_guard;
#[path = "../cargo_front_door/cli_cargo_parent_death.rs"]
mod cli_cargo_parent_death;
#[path = "../cargo_front_door/cli_cargo_porcelain.rs"]
mod cli_cargo_porcelain;
#[path = "../cargo_front_door/cli_cargo_pyo3.rs"]
mod cli_cargo_pyo3;
#[path = "../cargo_front_door/cli_cargo_run_trampoline.rs"]
mod cli_cargo_run_trampoline;
#[path = "../cargo_front_door/cli_cargo_signal_diagnostics.rs"]
mod cli_cargo_signal_diagnostics;
#[path = "../cargo_front_door/cli_cargo_strip_failure.rs"]
mod cli_cargo_strip_failure;
#[path = "../cargo_front_door/cli_cargo_toolchain_env.rs"]
mod cli_cargo_toolchain_env;
#[path = "../cargo_front_door/cli_cargo_trampoline_workspace.rs"]
mod cli_cargo_trampoline_workspace;
#[path = "../cargo_front_door/cli_cargo_wrappers.rs"]
mod cli_cargo_wrappers;
#[path = "../cargo_front_door/cli_cargo_zccache_mode.rs"]
mod cli_cargo_zccache_mode;
#[path = "../cargo_front_door/cli_dispatch.rs"]
mod cli_dispatch;
#[path = "../cargo_front_door/cli_dylint_parallel_checks.rs"]
mod cli_dylint_parallel_checks;
#[path = "../cargo_front_door/cli_dylint_wrapper.rs"]
mod cli_dylint_wrapper;
#[path = "../cargo_front_door/cli_exec.rs"]
mod cli_exec;
#[path = "../cargo_front_door/cli_front_door_cold_start.rs"]
mod cli_front_door_cold_start;
#[path = "../cargo_front_door/cli_lint_ci_deprecation.rs"]
mod cli_lint_ci_deprecation;
#[path = "../cargo_front_door/cli_reentrancy_guard.rs"]
mod cli_reentrancy_guard;
#[path = "../cargo_front_door/cli_reentrancy_guard_canary.rs"]
mod cli_reentrancy_guard_canary;
#[path = "../cargo_front_door/cli_toolchain_download_guard.rs"]
mod cli_toolchain_download_guard;
#[path = "../cargo_front_door/cli_wrapper.rs"]
mod cli_wrapper;
#[path = "../cargo_front_door/cli_wrapper_identity.rs"]
mod cli_wrapper_identity;
#[path = "../cargo_front_door/cli_wrapper_output_detach.rs"]
mod cli_wrapper_output_detach;
#[path = "../cargo_front_door/cli_wrapper_perf.rs"]
mod cli_wrapper_perf;
#[path = "../cargo_front_door/cold_first_compile.rs"]
mod cold_first_compile;
#[path = "../cargo_front_door/contributor_mode.rs"]
mod contributor_mode;
#[path = "../cargo_front_door/fixture_daemon_isolation.rs"]
mod fixture_daemon_isolation;
#[path = "../cargo_front_door/zccache_trampoline_gate.rs"]
mod zccache_trampoline_gate;

// --- cook_dylint ---
#[path = "../cook_dylint/cli_cook.rs"]
mod cli_cook;
#[path = "../cook_dylint/cli_dylint_cook.rs"]
mod cli_dylint_cook;
#[path = "../cook_dylint/cook_hydrate_preflight.rs"]
mod cook_hydrate_preflight;
#[path = "../cook_dylint/cook_hydrate_reflink.rs"]
mod cook_hydrate_reflink;
#[path = "../cook_dylint/cook_writes_index.rs"]
mod cook_writes_index;
#[path = "../cook_dylint/daemon_cook_index.rs"]
mod daemon_cook_index;

// --- daemon ---
#[path = "../daemon/cli_daemon_builds.rs"]
mod cli_daemon_builds;
#[path = "../daemon/cli_daemon_flush_caches.rs"]
mod cli_daemon_flush_caches;
#[path = "../daemon/cli_daemon_lifecycle.rs"]
mod cli_daemon_lifecycle;
#[path = "../daemon/cli_daemon_offline_holder.rs"]
mod cli_daemon_offline_holder;
#[path = "../daemon/cli_daemon_single_instance.rs"]
mod cli_daemon_single_instance;
#[path = "../daemon/cli_daemon_target_touch.rs"]
mod cli_daemon_target_touch;
#[path = "../daemon/cli_debug_trace_observer.rs"]
mod cli_debug_trace_observer;
#[path = "../daemon/daemon_cache_maintenance.rs"]
mod daemon_cache_maintenance;
#[path = "../daemon/daemon_deleted_cwd_session_compile.rs"]
mod daemon_deleted_cwd_session_compile;
#[path = "../daemon/daemon_fast_sigterm.rs"]
mod daemon_fast_sigterm;
#[path = "../daemon/daemon_restart_warmth.rs"]
mod daemon_restart_warmth;
#[path = "../daemon/daemon_rss_ceiling.rs"]
mod daemon_rss_ceiling;
#[path = "../daemon/inherited_stdio_spawns_mark_spoke.rs"]
mod inherited_stdio_spawns_mark_spoke;
#[path = "../daemon/wasm32_wasip1_threads_materialization.rs"]
mod wasm32_wasip1_threads_materialization;

// --- fetch_tools ---
#[path = "../fetch_tools/cli_build_from_source.rs"]
mod cli_build_from_source;
#[path = "../fetch_tools/cli_cc.rs"]
mod cli_cc;
#[path = "../fetch_tools/cli_cc_cross.rs"]
mod cli_cc_cross;
#[path = "../fetch_tools/cli_cross_tools.rs"]
mod cli_cross_tools;
#[path = "../fetch_tools/cli_global_upgrade.rs"]
mod cli_global_upgrade;
#[path = "../fetch_tools/cli_ld_link.rs"]
mod cli_ld_link;
#[path = "../fetch_tools/cli_maturin.rs"]
mod cli_maturin;
#[path = "../fetch_tools/cli_rust_analyzer.rs"]
mod cli_rust_analyzer;
#[path = "../fetch_tools/cli_wheel.rs"]
mod cli_wheel;
#[path = "../fetch_tools/embed_first_resolver.rs"]
mod embed_first_resolver;
#[path = "../fetch_tools/fetch_crgx.rs"]
mod fetch_crgx;
#[path = "../fetch_tools/forge_shared_host_units.rs"]
mod forge_shared_host_units;
#[path = "../fetch_tools/forge_staticlib_lto.rs"]
mod forge_staticlib_lto;
#[path = "../fetch_tools/manifest_lookup.rs"]
mod manifest_lookup;
#[path = "../fetch_tools/manifest_lookup_disable.rs"]
mod manifest_lookup_disable;
#[path = "../fetch_tools/manifest_lookup_url_override.rs"]
mod manifest_lookup_url_override;
#[path = "../fetch_tools/proxy_auth.rs"]
mod proxy_auth;
#[path = "../fetch_tools/toolchain_redirect.rs"]
mod toolchain_redirect;

// --- perf (explicit-only #[ignore]d benchmarks) ---
#[path = "../perf/daemon_exclusive_db_perf.rs"]
mod daemon_exclusive_db_perf;
#[path = "../perf/fjall_kv_perf.rs"]
mod fjall_kv_perf;
#[path = "../perf/read_through_perf.rs"]
mod read_through_perf;
#[path = "../perf/remote_transport_perf.rs"]
mod remote_transport_perf;
#[path = "../perf/sibling_seed_perf.rs"]
mod sibling_seed_perf;
#[path = "../perf/single_repo_shard_perf.rs"]
mod single_repo_shard_perf;
#[path = "../perf/snapshot_plane_perf.rs"]
mod snapshot_plane_perf;
#[path = "../perf/snapshot_scale_perf.rs"]
mod snapshot_scale_perf;
#[path = "../perf/state_db_purge_perf.rs"]
mod state_db_purge_perf;

// --- toolchain_env ---
#[path = "../toolchain_env/cargo_target_dir_parity.rs"]
mod cargo_target_dir_parity;
#[path = "../toolchain_env/cli_doctor.rs"]
mod cli_doctor;
#[path = "../toolchain_env/cli_optimize.rs"]
mod cli_optimize;
#[path = "../toolchain_env/cli_save.rs"]
mod cli_save;
#[path = "../toolchain_env/cli_toolchain.rs"]
mod cli_toolchain;
#[path = "../toolchain_env/cli_toolchain_doctor.rs"]
mod cli_toolchain_doctor;
#[path = "../toolchain_env/cli_toolchain_floating.rs"]
mod cli_toolchain_floating;
#[path = "../toolchain_env/cli_toolchain_home_boundary.rs"]
mod cli_toolchain_home_boundary;
#[path = "../toolchain_env/doctor_standalone_zccache.rs"]
mod doctor_standalone_zccache;
#[path = "../toolchain_env/msvc_host_discovery_windows.rs"]
mod msvc_host_discovery_windows;
#[path = "../toolchain_env/python_compat_sysroot.rs"]
mod python_compat_sysroot;
#[path = "../toolchain_env/rustup_catalogue_origin.rs"]
mod rustup_catalogue_origin;
#[path = "../toolchain_env/rustup_child_exit_guard.rs"]
mod rustup_child_exit_guard;
#[path = "../toolchain_env/rustup_run_path.rs"]
mod rustup_run_path;
#[path = "../toolchain_env/rustup_tree_reuse.rs"]
mod rustup_tree_reuse;
#[path = "../toolchain_env/save_auto_defender_exclude.rs"]
mod save_auto_defender_exclude;
#[path = "../toolchain_env/save_bench.rs"]
mod save_bench;
#[path = "../toolchain_env/save_roundtrip.rs"]
mod save_roundtrip;
#[path = "../toolchain_env/scope_isolation.rs"]
mod scope_isolation;
#[path = "../toolchain_env/source_mtime_freshness.rs"]
mod source_mtime_freshness;
