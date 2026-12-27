---
type: concept
title: "Transitive Skipped-Ancestor Poisoning & Actionable Skip Diagnostics (OKF-007)"
description: "How status-bridged skipped ancestors silently skip downstream jobs, how GEN-043e catches DAG chains, and the #5433 before/after first-screen diagnostic"
sources: "forge-ci/soldr#5433, forge-ci/soldr#5445, forge-ci/soldr#5446, forge-ci/soldr#5522, forge-ci/soldr#5523, forge-ci/soldr#5537, forge-ci/ci.yml#735 GEN-043e"
status: enforced
enforced_by: tests/test_workflow_transitive_skip_dag.py, .github/scripts/ci_summary_diagnostics.py
stale_after: 2027-06-30
---

# Transitive Skipped-Ancestor Poisoning & Actionable Skip Diagnostics (`OKF-007`)

## The trap

In GitHub Actions, every job whose `if:` omits an explicit status override (`always()`, `cancelled()`, or `failure()`) — including jobs with **no `if:` key at all** — evaluates an implicit `success()` over its **entire transitive `needs` ancestor graph**, not just direct `needs:`. When conditional ancestor `A` concludes `skipped` and intermediate bridge `B` uses `!cancelled()` to run and succeed, every downstream job `C` with implicit `success()` is silently skipped with no runner and zero steps.

Compounding the DAG bug, opaque summary scripts that emit only `job: skipped` and `exit code 1` force developers to reconstruct workflow state from the Actions API and mislead agents into blindly rerunning jobs that never started. (See also [`github-actions-transitive-skip-and-base-sha-traps.md`](github-actions-transitive-skip-and-base-sha-traps.md).)

## How it showed up

- **`soldr#5433` (`runs/52014307171/job/160824984919`):** On an attested minimal PR (`skip_lint=true`, `expected_lint_result=skipped`), `Gate Linux x64` (`job/160824272482`) succeeded with `allow_build_linux_x64=true`, yet `Linux x64` (`job/160824373135`) concluded `skipped` with no runner and zero steps because its `if:` lost the explicit `!cancelled()` guard over skipped `lint`. Restoring the status guard in `runs/52016982884/job/160833025111` started Linux normally.
- **Sanitized `#5433` before/after first-screen diagnostic (`soldr#5537`):**
  - *Before:* `CI summary failed: build-linux-x64: skipped` / `Process completed with exit code 1.` (no cause, no links, no retry guidance).
  - *After (`SkipCause.SKIPPED_ANCESTOR_GUARD` in `ci_summary_diagnostics.py`):* `build-linux-x64: skipped -- Required Linux x64 validation never started. The planner requested it and Gate Linux x64 allowed it (allow_build_linux_x64=true). Lint was intentionally skipped for this attested PR #5433 head. Prerequisites: ci-mode=success, ..., lint=skipped, gate-build-linux-x64=success. No runner was assigned because the job was skipped, not queued. Likely cause: the consumer lost its explicit status guard (!cancelled()) over a skipped ancestor, causing GitHub Actions' implicit success() to skip it. Next: Inspect .github/workflows/ci.yml around build-linux-x64, preserve cancellation and success of the gate/planner/routing dependencies, and test the skipped-lint path. A Linux x64 test rerun will not fix a skipped job.` + direct Gate/Consumer URLs.
- **`soldr#5522` / `PR #5523`:** Gating `owner-attestation` to `pull_request` while `ci-mode` bridged it with `!cancelled()` caused every `push`, `merge_group`, `schedule`, and `workflow_dispatch` run to skip `owner-attestation`, succeed in `ci-mode`, and transitively skip `python-tests`, `lint-pool`, `lint`, `build-linux-x64-mq`, `build-linux-x64`, and all E2E lanes.

## The rule

1. **Keep root planners free of conditional `needs:` ancestors:** fold PR-only checks (`owner-attestation`) into conditional steps inside root `ci-mode` (zero `needs:`).
2. **Ban implicit-`success()` consumers beneath status-override bridges:** statically scan every `.github/workflows/*.yml` DAG with 2-phase BFS for `A (conditional) -> ... -> B (status bridge) -> ... -> C (implicit success / omitted if:)`.
3. **Never emit unexplained `job: skipped` in summaries:** emit typed `RequiredJobDiagnostic` (`SkipCause` enum) naming planner -> gate -> prerequisite -> consumer state, runner allocation (`skipped` vs `queued`), next action, and direct links; never fetch logs or blame runners for skipped jobs; preserve first cause across cancellations and redact secrets.

## Checks

- [`tests/test_workflow_transitive_skip_dag.py`](../../tests/test_workflow_transitive_skip_dag.py) scans every `.github/workflows/*.yml` DAG and enforces zero `needs:` on `ci.yml:ci-mode` (`#5523`).
- [`.github/scripts/ci_summary_diagnostics.py`](../../.github/scripts/ci_summary_diagnostics.py) + [`tests/test_ci_summary.py`](../../tests/test_ci_summary.py) enforce the `#5433` skipped-Linux regression, all `SkipCause` branches, cancellation first-cause preservation, and secret redaction (`#5537`).
- Fleet rule `GEN-043e` upgraded in `forge-ci/ci.yml#735` (`590bd847`) with tokenizer-backed `overrides_implicit_success` and 2-phase BFS over omitted-`if:` and non-output gates, and pinned in `soldr` at `3819e0d5` (includes `forge-ci/ci.yml#736` selftest).
- Branch protection Ruleset `25877035` was restored (`enforcement: active`, `max_entries_to_build=5`, `max_entries_to_merge=5`, required check `CI summary`) after `ci-lint` was pinned at `3819e0d5` (`#5542`).
- Live `./push` (`rust/all/unchanged` fast-path) and `merge_group` validation verify restored merge-queue enforcement without transitive-skip regressions (`#5444`, `#5461`).
