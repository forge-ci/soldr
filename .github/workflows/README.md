# CI/CD Workflows

GitHub Actions workflow definitions for `forge-ci/soldr`.

## Merge Queue, Required Check & Two-Stage Typed Gates (`GEN-043`)

- `main` is protected by repository ruleset `25877035`: pull requests land
  through the **merge queue** (`merge_group`) with required status check
  **`CI summary`**.
- Only `ci.yml` may declare `pull_request` or `pull_request_target`, except a
  `pull_request: [closed]` cleanup trigger (`cache-budget.yml`), enforced by
  `.github/scripts/check_pr_workflow_triggers.py`.
- All workflows enforce **`GEN-043` (`EXPR-001`..`004`)** via
  `tests/test_workflow_gate_expressions.py`: `<= 3` logical ops per `if:`, no
  mixed `&&`/`||`, no unguarded `always()` with `>= 2` `needs:`, and no
  duplicated multi-op job gates. Complex decisions live in stdlib-only,
  unit-tested Python planners:
  - `.github/scripts/ci_plan.py` (`ci.yml` mode, docs-only, lint-skip, and E2E lane booleans)
  - `.github/scripts/release_plan.py` (`auto-release.yml` `plan` + `gate --stage <stage>` jobs)
  - `.github/scripts/cache_budget_plan.py` (`cache-budget.yml` + `ci-pre.yml` single-janitor ownership)

## Core Workflows

- **`ci.yml`** — The single pull-request and `merge_group` entry point, plus
  `push` to `main`, nightly full matrix (`schedule`), and exact-SHA release
  validation (`workflow_dispatch` with `candidate_sha`). Trusted PRs and
  `merge_group` run minimal (`Lint` + Linux x64 `soldr ci-test`) plus
  deterministic path/target-scoped cells (`ci-full` is banned/rejected fail-closed
  on PRs); the full matrix runs only on `push` to `main`, nightly `schedule`,
  untrusted external-author PRs, and exact-SHA release `workflow_dispatch`.
  Calls `ci-pre.yml` with `run-janitor: false`, evaluates `ci_mode.py` +
  `ci_plan.py`, and emits the required `CI summary` check. See
  [`docs/CI_MODES.md`](../../docs/CI_MODES.md).
- **`target-replay.yml`** — Manual `workflow_dispatch` workflow for ad-hoc
  single-target cross-build and native replay on a branch or commit (replaces
  the banned `ci-full` PR label for targeted platform verification).
- **`auto-release.yml`** — Dispatch-only release workflow (`workflow_dispatch`,
  driven by `ci/release.py`). Enforces `full_ci_gate` (`CI full <sha>`), builds
  or promotes all targets + sdist, runs native macOS/Windows smokes, publishes
  GitHub Release -> PyPI (`pypi` env) -> npm (`release` env, `@zackees/soldr`),
  and verifies completeness via `release_plan.py`. See [`RELEASE.md`](../../RELEASE.md).
- **`ci-pre.yml`** — Reusable Actions-cache janitor, budget verdict, and owner
  attestation verifier (`stdlib` Python only, 2-min timeouts). Called by
  `ci.yml` (with `run-janitor: false`) and `cache-budget.yml` (which owns
  janitor sweeps so live CI runs never race `cache-janitor`, `soldr#5391`).
- **`cache-budget.yml`** — Event caller for `ci-pre.yml` on post-CI
  `workflow_run` sweeps (including merge-queue cleanup),
  `pull_request: [closed]` PR cache deletion, 6-hourly `schedule`, and manual
  dispatch, planned by `cache_budget_plan.py`.
- **`_build-and-test.yml`**, **`_bootstrap-e2e.yml`**,
  **`_ci-cross-build-linux.yml`**, **`_ci-target-run.yml`** — Reusable
  `workflow_call` templates for per-platform builds, bootstrap fixtures,
  Linux cross-builds, and target archive execution.
- **`setup-soldr-action.yml`** & **`cook-size-gate.yml`** — Reusable dogfood
  smoke and cook-size gate workflows called from `ci.yml` in full mode and
  available via manual dispatch.

## Scheduled Workflows (13)

| Workflow | Cron (UTC) | Purpose |
|---|---|---|
| `cache-budget.yml` | `17 1,7,13,19 * * *` | Six-hourly Actions cache janitor & budget enforcement |
| `release-watchdog.yml` | `0 */6 * * *`, `0 6 * * 0` | Six-hourly CB-6 release blackout / 48h patch-lease watchdog & weekly dry-run release-planner canary |
| `benchmark-stats.yml` | `17 3 * * *` | Nightly benchmark metrics rollup |
| `macos-recovery-replay.yml` | `23 3 * * *` | Nightly macOS x64 Recovery guest replay (also PR label `macos-replay`) |
| `perf-matrix.yml` | `23 4 * * *` | Nightly cold/warm performance matrix (see `PERF.md`) |
| `parent-cache-bench.yml` | `43 4 * * *` | Nightly parent-cache sharing benchmark |
| `ci.yml` | `17 7 * * *` | Nightly full-matrix CI sweep on `main` |
| `dylint-cache-acceptance.yml` | `0 4 * * 1` | Weekly Dylint cache-hit acceptance test |
| `dylint-cook-acceptance.yml` | `0 5 * * 1` | Weekly Dylint cook acceptance test |
| `nextest-cacheability.yml` | `0 6 * * 1` | Weekly Nextest test-harness cacheability verification |
| `settings-audit.yml` | `17 6 * * 1` | Weekly live repository settings & ruleset audit |
| `win-gnu-smoke.yml` | `31 7 * * 1` | Weekly Windows GNU cross/smoke check |
| `published-dylint-smoke.yml` | `17 9 * * 1` | Weekly published-wheel Dylint smoke test |

## Manual & Diagnostic Workflows

- `build-all-from-linux.yml`, `cross-compile-all-targets.yml`,
  `cross-compile-stress.yml`, `docker-linux-cross-smoke.yml`,
  `macos-universal2-probe.yml`, `windows-guest-probe.yml`,
  `baseline-zero-deps.yml`, `cargo-orchestration-telemetry.yml`,
  `perf-cold-warm.yml`, `cache-delta-experiment.yml` — on-demand cross-build,
  probe, and benchmark workflows.

## Builder & Cache Isolation Conventions

Normal build/test workflows use `zackees/setup-soldr` for Rust build
acceleration. Jobs that build `soldr` before running `soldr` self-tests or
bootstrap tests stop the builder daemon before the test phase, run tests with a
fresh `SOLDR_CACHE_DIR` / `ZCCACHE_CACHE_DIR`, and isolate per-test roots via
`soldr-nextest-wrapper`.

Benchmark/experiment workflows (`parent-cache-bench.yml`, `perf-cold-warm.yml`,
`perf-matrix.yml`, `cache-delta-experiment.yml`) intentionally compare cache
strategies and do not force `setup-soldr` onto control rows.
