---
name: pr-stack-land
description: Push a PR or stacked rollup PR (up to 5 attested draft sub-PRs) all the way into the merge queue (pipeline pre-flight -> draft -> ready -> green -> auto-merge / merge queue), or ask the user when merge-queue intent is ambiguous. Never admin-merge.
---

# pr-stack-land

Standard delivery rule for `forge-ci/soldr` PRs and stacked PR batches (`N -> N/5`):

## Step 0: Mandatory pipeline health pre-flight (`soldr-pipeline-triage`)

Before flipping any PR from draft to ready or enqueuing into the merge queue,
run the circuit-breaker probe:

```bash
uv run --no-project python ci/pipeline_health.py
```

- **Exit 2 (`RED_STOP_THE_LINE`):** Stop! Do **not** ready or enqueue feature
  PRs while `main` CI (`CB-1`), the merge queue (`CB-2`), or `Auto Release`
  (`CB-3`) is red. Only pipeline-fix PRs (`./push --pipeline-fix`) may land
  until the circuit breaker clears.
- **Exit 1 (`DEGRADED`):** Review the degraded signal before enqueuing.
- **Exit 0 (`GREEN`):** Proceed with landing below.

## Merge-queue push vs ambiguous intent

1. **When the user asks to push a change (or push a PR / PR stack):** push the change **all the way into the merge queue** — do not leave the PR or stacked rollup PR parked in draft.
   - Hold up to **5 individually verified, locally attested sub-PRs as drafts** (so CI runs once instead of 5 times).
   - Assemble the stacked rollup PR onto `main` listing every sub-PR and issue under `Closes #...`, re-verify and re-attest the combined rollup tip (`prooft`), then **flip the rollup PR from draft to ready** (`gh pr ready <rollup>`).
   - Watch checks to green using `.claude/skills/pr-wait-fast/pr_wait_fast.py <rollup>` (or `clud tool run github/pr_merge_watch.py -- <rollup> --repo forge-ci/soldr`), fix any CI failure, and **enqueue into the merge queue** (`clud tool run github/pr_merge.py -- <rollup> --repo forge-ci/soldr --match-head-commit <head-sha>` or `gh pr merge <rollup> --auto --squash`).
   - **Never `--admin` merge.** Stacking exists so normal CI and the merge queue validate the combined batch once without bypassing branch protections.
2. **When intent is ambiguous:** if the user did not clearly state whether to hold changes as attested draft PRs or push them into the merge queue, **raise an explicit question to the user before finishing**:

   > Do you want to push this PR (or PR stack(s)) to the merge queue?

## Checklist for landing a stack

1. Run Step 0 (`uv run --no-project python ci/pipeline_health.py`) and confirm `main` CI and `Auto Release` are green.
2. Confirm all sub-PRs (max 5) are individually RED -> GREEN verified, attested (`prooft`), and listed in the rollup body with `Closes #<sub-pr>` and `Closes #<issue>`.
3. Re-verify the combined rollup tip (`loc_ceiling.py`, `guards`, targeted tests, `prooft verify`).
4. **Never apply the `ci-full` label — it is banned on PRs** (PRs fail closed if `ci-full` is attached; rely on proofing + deterministic path/target-scoped routing, or dispatch `target-replay.yml` for ad-hoc single-target checks).
5. Flip rollup from draft to ready:
   ```bash
   gh pr ready <rollup> --repo forge-ci/soldr
   ```
6. Wait for required checks to go green via `pr-wait-fast`:
   ```bash
   uv run --no-project python .claude/skills/pr-wait-fast/pr_wait_fast.py <rollup>
   ```
7. Verify head SHA matches and enqueue into the merge queue (never `--admin`):
   ```bash
   gh pr view <rollup> --repo forge-ci/soldr --json headRefOid
   gh pr merge <rollup> --repo forge-ci/soldr --auto --squash
   ```
8. Once merged, verify every draft sub-PR and issue closed cleanly and retire local branches with `clud gc branches --retire`.
