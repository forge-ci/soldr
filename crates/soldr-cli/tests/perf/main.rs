//! Explicit-only performance proof tests (`perf` test category).
//!
//! Every test in this binary MUST be annotated with
//! `#[ignore = "perf: explicit execution only"]` so ordinary `cargo test`,
//! `cargo nextest run`, and `soldr ci-test` never execute them automatically.
//!
//! Run explicitly with:
//! ```bash
//! soldr cargo test -p soldr-cli --test perf -- --ignored --nocapture
//! # or:
//! soldr cargo nextest run --profile perf
//! ```

mod daemon_exclusive_db_perf;
mod fjall_kv_perf;
mod read_through_perf;
mod remote_transport_perf;
mod sibling_seed_perf;
mod single_repo_shard_perf;
mod snapshot_plane_perf;
mod snapshot_scale_perf;
mod state_db_purge_perf;
