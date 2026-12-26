---
type: concept
title: "Concurrency-Group Collisions Across Workflows"
description: "Why shared concurrency groups, inherited workflow_call names, and ref-only main keys silently cancel live CI runs with 0 log lines"
sources: "forge-ci/soldr#5391, forge-ci/soldr#5392, forge-ci/soldr#5404"
status: enforced
enforced_by: .github/scripts/cache_budget_plan.py
stale_after: 2027-06-30
---

# Concurrency-Group Collisions Across Workflows

## The trap

GitHub Actions enforces concurrency groups **repository-wide** and keeps at most **one** pending run per group. Three subtle patterns silently cancel live runs with 0 log lines:

1. **Cross-workflow group collisions:** Two different workflows using the same literal group name (e.g., `cache-janitor`) cancel each other mid-flight whenever a PR, push, and cron overlap.
2. **Inherited `github.workflow` in `workflow_call`:** A reusable workflow called via `workflow_call` inherits the **caller's** `github.workflow`. Using `${{ github.workflow }}-${{ github.ref }}` inside the callee collides with the caller's own concurrency group and cancels the canonical CI run that invoked it!
3. **Ref-only keys on `refs/heads/main`:** Keying `main` pushes on `github.ref` without `github.run_id` causes back-to-back merges to cancel queued `main` runs silently, stranding release-candidate SHAs without full validation.

## How it showed up

- **`soldr#5391`:** `ci-pre.yml` and `cache-budget.yml` shared a `cache-janitor` concurrency group with duplicated event/fork expressions, causing PRs and scheduled sweeps to cancel active runs with 0-line `cancelled` check runs.
- **Reusable workflows (`cook-size-gate.yml`, `macos-recovery-replay.yml`, `setup-soldr-action.yml`):** Inheriting caller `github.workflow` risked self-cancelling `ci.yml` until each callee switched to a distinct literal prefix.
- **Main push queues (`build-all-from-linux.yml`, `ci.yml`):** Multiple rapid merges to `main` dropped queued runs until `refs/heads/main` incorporated `github.run_id` with `cancel-in-progress: false`.

## The rule

1. **Use unique, workflow-owned concurrency prefixes:** Never share a concurrency group name across independent workflows; centralize single-janitor ownership in [`.github/scripts/cache_budget_plan.py`](../../.github/scripts/cache_budget_plan.py).
2. **Always use a literal prefix in `workflow_call` callees:** Never use `${{ github.workflow }}` as the sole discriminator in a reusable workflow's concurrency group.
3. **Key `main` and release runs with `github.run_id` (and `cancel-in-progress: false`):** Only PR branches should cancel superseded in-progress runs.
4. **Check annotations on every 0-line `cancelled` job:** Inspect `/repos/forge-ci/soldr/check-runs/<id>/annotations` before assuming runner flake.

## Checks

- [`.github/scripts/cache_budget_plan.py`](../../.github/scripts/cache_budget_plan.py) enforces single-janitor ownership between `cache-budget.yml` and `ci-pre.yml`.
- [`ci/pipeline_health.py`](../../ci/pipeline_health.py) (`CB-4` + `--annotations`) detects cancelled PR check runs and fetches check-run annotations automatically.
- [`docs/knowledge/self-hosting-stop-the-line.md`](self-hosting-stop-the-line.md) documents the Stop-the-Line annotations triage protocol.
