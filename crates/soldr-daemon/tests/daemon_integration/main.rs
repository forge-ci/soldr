//! Consolidated integration test binary for `soldr-daemon` (soldr#4775).
//!
//! Combines the four standalone integration test files into a single linked
//! binary so `--all-targets` and nextest archives link one test binary instead
//! of four.

mod compile_boundaries;
mod daemon_windows_pipe_peer;
mod daemon_zccache_embedded;
mod zccache_equivalent_root;
mod zccache_rustc_argfile;
