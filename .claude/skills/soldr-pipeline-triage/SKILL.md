---
name: soldr-pipeline-triage
description: Run the read-only circuit-breaker probe for forge-ci/soldr (`ci/pipeline_health.py`) covering main CI, merge-queue ejections, Auto Release, cancelled PR checks, scheduled workflow streaks, and check-run annotations. Use before feature work, before enqueuing PRs, or whenever a CI job fails or cancels with 0 log lines.
---

# soldr-pipeline-triage

One-command Stop-the-Line probe for `forge-ci/soldr`. Do not assume the pipeline
is healthy from a single PR's checks — always check `main`, the merge queue,
`Auto Release`, and scheduled suites first.

## 1. Run the circuit-breaker probe

```bash
uv run --no-project python ci/pipeline_health.py
uv run --no-project python ci/pipeline_health.py --json
```

### Exit codes and verdicts

| Exit code | Verdict | Meaning | Action |
|---|---|---|---|
| `0` | `GREEN` | All `CB-1`..`CB-5` signals healthy | Safe to open, ready, and enqueue feature PRs |
| `1` | `DEGRADED` | Single merge-queue ejection, cancelled open-PR checks, or scheduled suite streak (`>= 3` daily / `>= 2` weekly) | Inspect degraded lane; file or update tracking issue before adding risk |
| `2` | `RED_STOP_THE_LINE` | `main` CI red (`CB-1`), `>= 2` merge-queue ejections in 24h (`CB-2`), `Auto Release` red or duplicate open `release attempt` issues (`CB-3`) | **Stop the line.** Pause feature PRs and fix the red pipeline first |

### Signals (`CB-1`..`CB-5`)

- **CB-1 (`main` CI):** latest completed `ci.yml` `push` run on `main`.
- **CB-2 (Merge Queue):** recent `merge_group` runs and 24-hour `RemovedFromMergeQueueEvent` ejections (`>= 2` ejections in 24h triggers `RED_STOP_THE_LINE`).
- **CB-3 (`Auto Release`):** latest completed non-dry-run `auto-release.yml` run plus count of open `release attempt ...` tracking issues (`>= 2` open attempts triggers `RED_STOP_THE_LINE`).
- **CB-4 (Cancelled PR Checks):** open PRs with `CANCELLED` check runs (such as `CI Pre / Cache janitor` or 0-line cancellations).
- **CB-5 (Scheduled Suites):** consecutive failure streaks across all scheduled workflows (`>= 3` daily or `>= 2` weekly -> `DEGRADED`).

## 2. Mandatory annotations check before calling any 0-line failure a flake

When a job fails or cancels with 0 log lines (for example `CI Pre / Cache janitor`
or a runner startup cancellation), fetch its check-run annotations before
classifying it as a flake:

```bash
uv run --no-project python ci/pipeline_health.py --annotations <run-id>
uv run --no-project python ci/pipeline_health.py --annotations <run-id> --json
```

Or inspect a single check run directly:

```bash
gh api repos/forge-ci/soldr/check-runs/<job-id>/annotations
```

## 3. Pushing a fix while the pipeline is RED

`./push` runs `ci/push_pipeline_guard.py` and blocks feature pushes with exit 2
when `main` CI or `Auto Release` is red. When pushing a fix for the red
pipeline, use one of the explicit pipeline-fix paths:

```bash
./push --pipeline-fix
```

Branches named `fix/ci-*`, `fix/release-*`, or `fix/pipeline-*` are also
recognized automatically as pipeline fixes. Never bypass branch protections with
`gh pr merge --admin`.
