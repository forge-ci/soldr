---
type: concept
title: "Forge-Quick Routing & Merge-Queue Throughput"
description: "Keep control-plane jobs stdlib-only inside forge-quick's 256 MiB / 120 s envelope and keep PR/merge_group runs minimal"
sources: "forge-ci/soldr#4545, forge-ci/ci.yml#724, forge-ci/soldr#3344, forge-ci/soldr#5404"
status: enforced
enforced_by: .github/scripts/forge_route.py
stale_after: 2027-06-30
---

# Forge-Quick Routing & Merge-Queue Throughput

## The trap

Two opposite routing mistakes destroy CI and merge-queue velocity:

1. **Putting heavy tooling on `forge-quick`:** `forge-quick` control-plane runners operate inside a tight **256 MiB cgroup** with a **120 s wall-clock watchdog**. Spawning `setup-uv` or the ~65 MiB Go `gh` binary inside a `forge-quick` job triggers cgroup OOM kills or watchdog cancellations.
2. **Putting lightweight gates or full matrices on the merge-queue critical path:** Routing `CI summary`, release gates, or `ci-mode` onto busy compile pools or slow hosted runners queues behind builds, while running the full cross-platform matrix on unlabeled PRs or `merge_group` collapses merge-queue batch throughput.

## How it showed up

- **`soldr#4545` / `forge-ci/ci.yml#724`:** `CI summary` waited on heavy runners until routed to `forge-quick` with `RUN-004` compliance, stdlib-only Python HTTP calls (replacing `gh`), and a shared wall-clock deadline leaving cleanup headroom under the 120 s watchdog.
- **`.github/scripts/check_workflow_python_pin.py`:** Installing `uv` via `setup-uv` inside `forge-quick` jobs OOM'd the 256 MiB cgroup, requiring stdlib-only Python scripts on `forge-quick` control-plane lanes.
- **Merge-queue starvation (`docs/CI_MODES.md`):** Ruleset `25877035` batches up to 5 PRs per `merge_group`; keeping routine PR and `merge_group` runs at `minimal` (`Lint` + Linux x64 `soldr ci-test`) plus proofing (`Ci-Proof:`) and deterministic path/target-scoped routing while deferring the full matrix to `main`, nightly schedules, and exact-SHA release dispatches preserves queue throughput.

## The rule

1. **Route thin control-plane jobs to `forge-quick` via `forge_route.py`:** `ci-mode`, `CI summary`, `path-selection`, and `auto-release.yml` gate jobs run on `forge-quick` (with automatic hosted fallback).
2. **Keep `forge-quick` jobs strictly stdlib-only and deadline-bounded:** Never invoke `setup-uv`, `gh`, or heavy compilers on `forge-quick`; use stdlib `urllib` + typed Python dataclasses and bound API loops well inside the 120 s watchdog.
3. **Keep PR & `merge_group` minimal:** Run `Lint` + Linux x64 on routine PRs and `merge_group`, relying on local/remote proofing (`./push` / `Ci-Proof:`) and deterministic path/target-scoped routing (never apply `ci-full` — it is banned on PRs; use `target-replay.yml` for ad-hoc single-target checks).

## Checks

- [`.github/scripts/forge_route.py`](../../.github/scripts/forge_route.py) computes runner routing (`runs-on` and `quick-runs-on`) consistently across workflows.
- [`.github/scripts/ci_summary.py`](../../.github/scripts/ci_summary.py) enforces the shared `forge-quick` deadline and stdlib-only GitHub API queries.
- [`docs/CI_MODES.md`](../CI_MODES.md) defines minimal, `ci-test`, deterministic path/target-scoped routing, the banned PR `ci-full` policy, and merge-queue ruleset `25877035`.
