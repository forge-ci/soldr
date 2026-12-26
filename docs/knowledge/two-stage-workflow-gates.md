---
type: concept
title: "Two-Stage Typed Workflow Decision Gates (GEN-043)"
description: "Keep GitHub Actions YAML if: gates flat by evaluating complex event/needs logic in unit-tested Python planners"
sources: "forge-ci/soldr#5391, forge-ci/soldr#5396, forge-ci/soldr#5403, forge-ci/soldr#5404, forge-ci/ci.yml GEN-043"
status: active
---

# Two-Stage Typed Workflow Decision Gates (`GEN-043`)

## The trap

Encoding multi-branch CI and release gating logic directly inside GitHub Actions `if:` expressions (`&&` mixed with `||`, 10+ boolean operators, `always()` over multiple `needs:` jobs, duplicated expressions across sibling jobs). GitHub Actions evaluates YAML expressions without a static type checker, has non-obvious precedence/truthiness around `skipped` and `always()`, and cannot be unit-tested without pushing commits to a live runner.

## How it showed up

- **`ci.yml`:** an 11-op ternary on `skip_lint` and a 9-op mixed `&&`/`||` expression on `build-linux-x64` allowed a docs-only push to match both `lint-docs` and `lint`, while 6 steps duplicated `push || owner_unattested`.
- **`cache-budget.yml` + `ci-pre.yml` (`soldr#5391`):** duplicated event/fork expressions caused PRs, `ci.yml`, and `cache-budget.yml` to race the same `cache-janitor` concurrency group, cancelling live CI runs mid-flight.
- **`auto-release.yml` (`soldr#5396`, `#5403`, `#5404`):** multi-clause release gates and inline target exclusions drifted, causing Azure OIDC signing failures on non-`main` dry runs (`AADSTS7002131`) and fragile post-smoke/pre-publish gating.

## The rule

Split every non-trivial workflow decision into **two stages**:

1. **Stage 1 — Typed Python planner/gate:** a stdlib-only, strict-typed Python script parses GitHub event/input/`needs` JSON into enums and dataclasses, runs unit-tested decision logic, and writes flat `'true'`/`'false'` outputs to `$GITHUB_OUTPUT`:
   - [`.github/scripts/ci_plan.py`](../../.github/scripts/ci_plan.py) for `ci.yml`.
   - [`.github/scripts/release_plan.py`](../../.github/scripts/release_plan.py) (`plan` + `gate --stage <stage>`) for `auto-release.yml`.
   - [`.github/scripts/cache_budget_plan.py`](../../.github/scripts/cache_budget_plan.py) for `cache-budget.yml` and `ci-pre.yml`.
2. **Stage 2 — Flat YAML gate:** downstream jobs read a single boolean output (`if: needs.gate.outputs.allow_publish == 'true'`), strictly respecting `EXPR-001`..`004`:
   - `EXPR-001`: at most 3 logical ops (`&&`/`||`) per `if:`.
   - `EXPR-002`: never mix `&&` and `||` in one `if:`.
   - `EXPR-003`: no unguarded `always()` when a job has `>= 2` `needs:`.
   - `EXPR-004`: no duplicated multi-op job `if:` gates in a workflow.

## Checks

- [`tests/test_workflow_gate_expressions.py`](../../tests/test_workflow_gate_expressions.py) enforces `GEN-043a..d` / `EXPR-001`..`004` across workflows.
- Unit tests for each planner validate every event/stage/failure permutation locally without pushing to GitHub Actions.
- [`docs/CI_MODES.md`](../CI_MODES.md) and [`.github/workflows/README.md`](../../.github/workflows/README.md) document the planner architecture.
