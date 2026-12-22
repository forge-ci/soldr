//! `soldr-core` — shared foundation library for soldr workspace crates.
//!
//! Owns shared types, target triple resolution, `~/.soldr/` layout
//! (`SoldrPaths` / `SoldrConfig`), `SoldrError`, daemon wire schema
//! (`core::wire`), Windows Defender exclusion plumbing, binary relocation,
//! and shared test helpers (`test_util`). No network I/O; filesystem access
//! is limited to local config, state paths, and binary relocation.
//!
//! `core` is exposed as a nested module (`pub mod core`) so internal crates
//! and the `soldr-cli` facade share consistent `core::…` paths.

/// Neutral host-platform facade: OS selection lives in `soldr-platform`,
/// and this crate accesses platform APIs through `crate::platform::…`.
pub(crate) use soldr_platform as platform;

pub mod build_log_meta;
pub mod build_provenance;
pub mod cargo_args;
mod cargo_args_types;
pub mod cargo_path_check;
pub mod core;
pub mod defender;
pub mod defender_probe;
pub(crate) mod elf_origin;
pub mod fuzzy_match;
pub(crate) mod macho_loader_path;
pub mod self_relocate;
pub mod startup_profile;
/// Shared test-support helpers (leaked-daemon diagnostic, process-env lock).
/// Not cfg-gated: cargo compiles the library *without* `cfg(test)`
/// when linking it into integration tests, so a `cfg(test)` gate
/// would hide the module from `tests/`. Per-test timeouts live in
/// `.config/nextest.toml`, not here (soldr#2493).
pub mod test_util;
pub mod warning_log;
