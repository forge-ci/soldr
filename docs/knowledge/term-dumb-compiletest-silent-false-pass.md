---
type: concept
title: "TERM=dumb compiletest_rs Silent False-Pass & dylint_testing Retirement (OKF-009)"
description: "Why compiletest_rs/dylint_testing exit 0 silently on ColorOutOfRange under TERM=dumb and how soldr_dylints retired dylint_testing"
sources: "forge-ci/soldr#5466, forge-ci/soldr#5494, forge-ci/soldr#5505, forge-ci/soldr#5509"
status: enforced
enforced_by: tests/test_process_boundary_dylint.py, dylints/soldr_dylints/src/ui_harness.rs
stale_after: 2027-06-30
---

# `TERM=dumb` `compiletest_rs` Silent False-Pass & `dylint_testing` Retirement (`OKF-009`)

## The trap

Two compounding Dylint UI-test hazards silently degrade build speed and test truthfulness:

1. **`dylint_testing` native build bloat:** `dylint_testing` + `dylint_linting` pull in `git2` and `libgit2-sys`, triggering redundant native C compiles (`206x` duplicate `libgit2-sys` builds and `~1.9 GiB` bloat across CI) merely to run UI fixtures against a lint library that is already built.
2. **`TERM=dumb` `ColorOutOfRange` silent false-pass:** Both `dylint_testing` and `compiletest_rs 0.11.2`'s `compiletest_rs::run_tests` default to `tester::ColorConfig::AutoColor`. Under non-interactive `TERM=dumb` (CI runners, Nextest, headless agent shells), `term` returns `ColorOutOfRange` inside `run_tests_console`, causing `compiletest_rs::run_tests` to abort early with **exit code 0** — silently turning failing Dylint UI assertions into green builds.

## How it showed up

- In `soldr#5466` (`PR #5494`, `fdfc4a77`), while replacing `dylint_testing` + `dylint_linting` and retiring the obsolete `dylint-cook-soldr_dylints` stage with a zero-dependency Dylint ABI (`rustc_driver` + `rustc_lint_defs::declare_lint!`) and custom `compiletest_rs` harness (`-30–40s` CI build savings), UI tests under `TERM=dumb` exited 0 despite intentional lint mismatches until `AutoColor` was overridden with `NeverColor` and console results were checked explicitly.
- In `soldr#5505` (`PR #5509`, `f1941f75`), a mandatory sibling sweep found the exact same `TERM=dumb` bug across all **17** vendored `_vender/zccache/dylints/*` crates still calling `dylint_testing`. Hardening `ui_test_support::guard_dumb_term_color` (setting `RUST_TEST_NOCAPTURE=1` when `TERM=dumb`), the 3 direct callers, and `_vender/zccache/ci/lint.py` eliminated the silent pass across the whole tree.

## The rule

1. **Retire `dylint_testing` permanently in `dylints/`:** never re-introduce `dylint_testing`, `dylint_linting`, `git2`, `libgit2-sys`, or direct `compiletest_rs::run_tests` calls in `dylints/soldr_dylints`.
2. **Use `ui_harness.rs` with `NeverColor` and loud failure checks:** drive Dylint UI suites through `compiletest_rs::make_tests` + `tester::ColorConfig::NeverColor` + `tester::run_tests_console`, panicking on any test failure or console I/O error and refreshing stale `@toolchain` suffixed libraries from newer plain cdylibs.
3. **Guard legacy/vendored `dylint_testing` crates under `TERM=dumb`:** force non-colored output (`RUST_TEST_NOCAPTURE=1` via `ui_test_support::guard_dumb_term_color`) before invoking `dylint_testing`.

## Checks

- [`tests/test_process_boundary_dylint.py`](../../tests/test_process_boundary_dylint.py) (`test_soldr_dylints_retires_dylint_testing_and_guards_term_dumb`) bans `dylint_testing`, `dylint_linting`, `git2`, `libgit2-sys`, and `compiletest_rs::run_tests` in `dylints/` and verifies the `TERM=dumb` guard across all 17 vendored `_vender/zccache/dylints/*` crates.
- [`dylints/soldr_dylints/src/ui_harness.rs`](../../dylints/soldr_dylints/src/ui_harness.rs) regression tests (`build_test_opts`, `assert_console_result`, `run_console_suite`, `stage_built_library`) prove `NeverColor` overrides `AutoColor` and multi-fixture suites panic loudly under `TERM=dumb`.
