---
type: concept
title: "Integration Test Binary Explosion & Static-Link Relink Tax (OKF-008)"
description: "Why per-folder Rust integration test binaries multiply link time and disk bloat, and how RUST-037 caps crates at <= 2 binaries"
sources: "forge-ci/soldr#5471, forge-ci/soldr#5473, forge-ci/soldr#5498, forge-ci/soldr#5504, forge-ci/soldr#5510, forge-ci/ci.yml#734 RUST-037, forge-ci/ci.yml#733"
status: graduated
graduated_to: RUST-037
stale_after: 2027-06-30
---

# Integration Test Binary Explosion & Static-Link Relink Tax (`OKF-008`)

## The trap

In Cargo, every top-level `tests/<file>.rs` and subdirectory `tests/<dir>/main.rs` compiles into an independent integration test executable. In a crate that statically links a large workspace dependency graph (`soldr_cli`, `soldr-daemon`, `zccache`, `tokio`, `rusqlite`), each additional integration test binary statically relinks the full graph (`~100–130 MiB` per executable), serializing on exclusive linker slots, multiplying warm relink time, and inflating `target/` and Nextest archive I/O.

Attempting to dodge link time by switching `[lib]` to `crate-type = ["dylib"]` breaks self-contained binary invariants: `ci/check_linked_libs.py` non-system shared-library bans, static `liblzma`, musl cross-targets, and relocated multicall shims.

## How it showed up

- During the `#5471` Linux x64 compile-time investigation (`soldr#5473`), `crates/soldr-cli/tests/` had **9** separate integration test binaries (`guards`, `broker`, `cache_gc`, `cargo_front_door`, `cook_dylint`, `daemon`, `fetch_tools`, `perf`, `toolchain_env`) totaling **`997.7 MiB`** on disk and dominating incremental relink time.
- Consolidating the 8 runtime suites into one unified binary (`crates/soldr-cli/tests/integration/main.rs`) alongside `guards` in `PR #5498` (`57e6b224`) cut link targets **`9 -> 2` (`-77.8%`)**, reduced integration test binary disk footprint **`997.7 MiB -> 212.0 MiB` (`-785.7 MiB`, `-78.7%`)**, and cut incremental relink latency by **`-92.8%`** while preserving every `<module>::<test_name>` path across all **5,987** Nextest tests and keeping `soldr_cli` strictly static `rlib`-only.

## The rule

1. **Cap every Rust crate at `<= 2` integration test binaries (`RUST-037`):** count `tests/*.rs`, `tests/*/main.rs`, and explicit `[[test]]` entries. Mount new runtime integration test modules inside `crates/soldr-cli/tests/integration/main.rs` and fast static policy guards inside `crates/soldr-cli/tests/guards/main.rs`. Explicit opt-outs require `# ci-lint: allow RUST-037 <reason>`.
2. **Keep `soldr_cli` static `rlib`-only:** never add `dylib` or `cdylib` to `crates/soldr-cli/Cargo.toml`'s `[lib]` `crate-type`; share the single compiled `rlib` across `Build soldr` and `nextest-compile` via the unified feature graph (`#5472` / `PR #5489`).

## Checks

- Fleet rule `RUST-037` promoted in `forge-ci/ci.yml#734` (`4b731832`, 0 violations across 30 `soldr` crates; fleet rollout tracked in `forge-ci/ci.yml#733`) and pinned in `soldr` via `PR #5510` (`8ecea839`).
- [`crates/soldr-cli/tests/guards/target_hygiene.rs`](../../crates/soldr-cli/tests/guards/target_hygiene.rs) enforces the `soldr-cli` `["guards", "integration"]` layout and `soldr_cli_library_remains_static_rlib_only`.
- [`ci/target-run-ownership.json`](../../ci/target-run-ownership.json) and [`.config/nextest.toml`](../../.config/nextest.toml) map target-run filters onto the consolidated `integration` and `guards` binaries.
