---
type: concept
title: "Dylint Driver Eviction & Nightly Concurrency Traps"
description: "Why Dylint nightlies come only from lint libraries, why target/dylint/tests is never cached, and how driver pins stay race-free"
sources: "forge-ci/soldr#2945, forge-ci/soldr#4957, forge-ci/soldr#5393, forge-ci/soldr#5394, forge-ci/soldr#2937"
status: enforced
enforced_by: .github/scripts/check_dylint_driver_assets.py
stale_after: 2027-06-30
---

# Dylint Driver Eviction & Nightly Concurrency Traps

## The trap

Dylint couples three fragile moving parts: the `cargo-dylint` version in `known_tools.rs`, the exact dated nightly channel in `dylints/*/rust-toolchain.toml`, and the prebuilt `dylint-driver-<ver>-<nightly>-<triple>` binary in the toolchain catalogue. Deriving the nightly from stable, caching `target/dylint/tests/` across runs, or evicting/racing driver files under concurrent runs silently breaks Dylint on every host after merge.

## How it showed up

- **`soldr#2945` / `#4957`:** Deriving Dylint's nightly from the stable Rust release requested a nightly with no published prebuilt driver. Because `soldr` is binary-or-exit (refuses to source-build drivers, `#2432`/`#2484`), merging an undriven nightly broke Dylint everywhere at fetch time.
- **`soldr#5393`:** `soldr ci-test` assumed a populated Dylint analysis tree even on a `dylint-workspace` verdict-ledger hit where no analysis needed to re-materialize.
- **`soldr#5394`:** Hardcoded fake `cargo-dylint` versions in tests drifted from `known_tools.rs` whenever Dylint bumped (for example to `6.6.0`), breaking test runs on `main`.
- **Cross-run `target/dylint/tests/` caching (`soldr#2937`, Constitutional Ban `B-6`):** Caching Dylint UI test build trees or linked test products across runs bloats caches and produces stale driver/library mismatches across concurrent workers.

## The rule

1. **Lint libraries own the nightly pin:** `dylints/soldr_dylints/rust-toolchain.toml` is the sole authority for Dylint's nightly channel — never derive it from stable.
2. **Verify published driver assets before merge:** Every shipped triple in `ci/canonical-targets.json` must have an exact `dylint-driver-<ver>-<nightly>-<triple>` asset published in the catalogue before bumping Dylint or its nightly.
3. **Never cross-run cache `target/dylint/tests/` (`B-6`):** Linked test products and Dylint UI test trees stay ephemeral per run; verdict hits must not require a materialized analysis tree.
4. **Never hardcode Dylint versions in tests:** Derive test fixtures from `crates/soldr-fetch/src/fetch/known_tools.rs`.

## Checks

- [`.github/scripts/check_dylint_driver_assets.py`](../../.github/scripts/check_dylint_driver_assets.py) verifies every release-included triple has a published prebuilt driver matching `known_tools.rs` and `dylints/*/rust-toolchain.toml`.
- [`.github/scripts/check_cache_ownership.py`](../../.github/scripts/check_cache_ownership.py) bans cross-run caching of linked test products and broad `target/` snapshots.
- [`docs/CONSTITUTION.md`](../CONSTITUTION.md) codifies `B-6` (hard ban on cross-run caching `target/dylint/tests/`).
