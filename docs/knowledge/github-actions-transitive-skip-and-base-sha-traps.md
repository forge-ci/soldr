---
type: concept
title: "GitHub Actions Transitive Skip & Base-SHA Traps"
description: "Why skipped upstream needs silently cascade across jobs and why diff ratchets must use explicit merge-base SHAs"
sources: "forge-ci/soldr#5404, forge-ci/soldr#5396, forge-ci/soldr#3388, forge-ci/ci.yml GEN-043"
status: enforced
enforced_by: tests/test_workflow_gate_expressions.py
stale_after: 2027-06-30
---

# GitHub Actions Transitive Skip & Base-SHA Traps

## The trap

Two silent GitHub Actions hazards repeatedly break CI gates and ratchets:

1. **Transitive `skipped` propagation:** When job `C` declares `needs: [A, B]` and `A` is skipped (for example, `lint` skipped on an attested PR or a docs-only push), GitHub Actions skips `C` by default unless `C` explicitly handles `always()` plus every upstream result. Conversely, an unguarded `always()` with `>= 2` needs runs even when an earlier job failed or was cancelled.
2. **Base-SHA vs branch-tip / shallow-checkout drift:** Diff ratchets (`loc_ratchet.py`, `swallowed_stdio_ratchet.py`, `env_access_ratchet.py`) that diff against `origin/main` tip instead of `merge-base`, or run on a shallow `fetch-depth: 1` clone or `merge_group` event where `GITHUB_BASE_REF` is empty, either blame unrelated `main` commits on the PR or silently skip themselves.

## How it showed up

- In `ci.yml` (`soldr#5404`), a 9-op mixed `&&`/`||` expression around `lint` skip semantics allowed docs-only pushes to match both `lint-docs` and `lint`, and fragile `needs` gating risked deadlocking `CI summary` when `lint` was attested-skipped.
- In `auto-release.yml` (`soldr#5396`), multi-clause `always()` gates across build, smoke, and publish jobs drifted when optional lanes were skipped.
- Early diff ratchets in `ci/local_gate.py` compared against base tip or failed in shallow checkouts, forcing explicit `fetch-depth: 0` and `--base-sha` forwarding (`resolve_base`).

## The rule

1. **Compute skip expectations in Stage-1 Python planners:** emit flat booleans and explicit expected results (for example `expected_lint_result` from [`.github/scripts/ci_plan.py`](../../.github/scripts/ci_plan.py) and `gate --stage` from [`.github/scripts/release_plan.py`](../../.github/scripts/release_plan.py)) so Stage-2 YAML `if:` gates stay flat (`EXPR-001..004`).
2. **Never use unguarded `always()` with `>= 2` `needs:`:** check every upstream job result explicitly inside the Stage-1 planner (`CI_NEEDS_JSON`) or a dedicated gate job.
3. **Pass explicit `--base-sha` or resolve `merge-base` on full history:** every `needs_base=True` guard in [`ci/local_gate.py`](../../ci/local_gate.py) uses `resolve_base(base_ref, base_sha)` from [`.github/scripts/loc_ratchet.py`](../../.github/scripts/loc_ratchet.py) and fails closed when no merge base can be resolved on a PR.

## Checks

- [`tests/test_workflow_gate_expressions.py`](../../tests/test_workflow_gate_expressions.py) enforces `EXPR-001..004` (including `EXPR-003` banning unguarded `always()` with `>= 2` `needs:`).
- [`tests/test_local_gate.py`](../../tests/test_local_gate.py) verifies `--base-ref <sha>` forwarding into `Lane.GUARDS`.
- [`docs/CI_MODES.md`](../CI_MODES.md) documents `ci_plan.py`, `CI summary`, and trusted base-SHA checkout rules.

## Roll out the selector before changing shared build inputs

[PR #5892](https://github.com/forge-ci/soldr/pull/5892) changed both the planner and workspace manifests. The [protected base planner](https://github.com/forge-ci/soldr/actions/runs/52689016594/job/163061183635) verified the writer and reported minimal mode with `run_full_e2e=false`. Yet the manifests activated every cross-build family. Eight target archives and a wheel occupied nine upload slots at once.

Replay both planner revisions against the actual diff before pushing a routing change. Inspect the individual job flags and required summary jobs. Land a small scheduler change first when the protected base would otherwise start a matrix. A rerun uses the same base. Keep the reviewed selector as the trust boundary. The shared-manifest regression lives in [test_ci_plan.py](../../tests/test_ci_plan.py).
