---
type: concept
title: "Self-Hosting Bootstrap Blast Radius & Stop-the-Line"
description: "Why red main or red Auto Release strands fixes across the entire fleet and must halt feature PRs immediately"
sources: "forge-ci/soldr#5392, forge-ci/soldr#5412, forge-ci/ci.yml GEN-041/GEN-042"
status: active
---

# Self-Hosting Bootstrap Blast Radius & Stop-the-Line

## The trap

Treating red `main` CI, a stalled merge queue, or a failing `Auto Release` workflow as "flaky background noise" — rerunning jobs blindly or continuing to land feature PRs while the build and release pipeline is broken.

In a self-hosting tool like `soldr`, this compounds silently: `soldr` builds `soldr`, and `setup-soldr` distributes the **last published release** across every runner in the `forge-ci` fleet. When `Auto Release` is red, fixes merged to `main` never ship, so every CI lane continues running the broken older binary.

## How it showed up

During the 8-day Dec 18–26 pipeline breakdown (`soldr#5392`), three failure modes stacked on top of each other:
1. Old `CLAUDE.md` line 635 explicitly told agents *"These lanes time out on `main` too under runner contention — rerun the failed job before blaming the PR,"* actively normalizing red `main`.
2. `Auto Release` failed silently on 0-line/cancelled jobs (concurrency-group races, Windows signing on non-`main` dry runs, macOS runner pressure) while agents kept opening feature PRs instead of checking `/check-runs/<id>/annotations` and unblocking the release.
3. Emergency fleet-patched binaries (`0.9.x+dell.*`) kept individual hosts limping along, masking the fact that upstream PyPI / GitHub Releases / npm were frozen.

## The rule

1. **Check pipeline health before feature work:** verify `main` CI, merge queue, latest `Auto Release`, and scheduled workflow streaks before starting feature PRs.
2. **Stop the line when red:** halt feature PRs whenever `main` or `Auto Release` is red. Fix the pipeline first; never normalize red `main` as "rerun before blaming."
3. **Read annotations on silent failures:** on any 0-line, `cancelled`, or `startup_failure` job, inspect `/repos/forge-ci/soldr/check-runs/<id>/annotations` before guessing or retrying.
4. **Sibling-sweep before merging:** fix every occurrence of the same failure class across workflows/crates in one sweep.
5. **Treat fleet patches as <= 48h bridges:** `0.9.x+dell.*` is an emergency tourniquet, never steady state; always land the immutable upstream release through [`ci/release.py`](../../ci/release.py).

## Checks

- [`tests/test_agent_docs_policy.py`](../../tests/test_agent_docs_policy.py) asserts Stop-the-Line and Self-Hosting Blast Radius rules live in the top 80 lines of [`AGENTS.md`](../../AGENTS.md) and bans the retired red-`main` normalization line.
- [`docs/QUALITY_POLICIES.md`](../QUALITY_POLICIES.md) codifies the Stop-the-Line and Self-Hosting policy alongside `GEN-041`/`GEN-042`.
- [`RELEASE.md`](../../RELEASE.md) documents the exact-SHA `CI full <sha>` -> `auto-release.yml` contract enforced by `.github/scripts/release_full_ci_gate.py`.
