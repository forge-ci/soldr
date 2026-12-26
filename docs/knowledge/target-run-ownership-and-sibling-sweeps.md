---
type: concept
title: "Target-Run Ownership & Mandatory Sibling Sweeps"
description: "Register every new integration test module in target-run ownership and sibling-sweep all workflows/crates before merging"
sources: "forge-ci/soldr#5422, forge-ci/soldr#5136, forge-ci/soldr#5392, forge-ci/soldr#5412"
status: enforced
enforced_by: .github/scripts/target_run_ownership.py
stale_after: 2027-06-30
---

# Target-Run Ownership & Mandatory Sibling Sweeps

## The trap

Two recurring late-CI failure modes share the same root cause — treating a single file or single test in isolation instead of sweeping its declared inventory and sibling sites:

1. **Unclassified integration test modules:** `soldr` maintains an explicit positive replay manifest classifying every integration test module under `crates/*/tests/` as `native-linux-once` or `target-replay`. Adding a new test module without registering its classification compiles and passes local unit tests, then fails `target_run_ownership.py` in CI.
2. **Single-site fixes without sibling sweeps:** Fixing one workflow's concurrency group, one script's `EnvKey` access, or one crate's SQLite open-in-loop without grepping all sibling workflows/crates leaves identical latent bugs that trip the next PR or scheduled run.

## How it showed up

- **`soldr#5422` (`d8c6b9143`):** Adding the `cli_toolchain_floating` integration test module without updating the target-run-ownership manifest required an immediate follow-up CI fix commit before merge.
- **`soldr#5136` (`97ac0161c`):** Adding `guards::soldr_error_other_ratchet` hit the same unclassified-module failure until registered in `target-run-ownership.json`.
- **`soldr#5392` / `#5412`:** Fixing workflow expression bugs and concurrency collisions one file at a time prolonged the December pipeline outage until sibling sweeps across all `.github/workflows/*.yml` and crates became mandatory.

## The rule

1. **Classify new test modules in the same commit:** Whenever adding or renaming an integration test module under `crates/*/tests/`, update `target-run-ownership.json` and run [`.github/scripts/target_run_ownership.py`](../../.github/scripts/target_run_ownership.py) before pushing.
2. **Sibling-sweep every failure class before merging:** Whenever fixing a structural bug (workflow `if:` gate, concurrency group, raw `os.environ`, SQLite open-in-loop, path-length handling, or test isolation), grep the entire repository for sibling occurrences and resolve them in the same sweep.
3. **Prefer repo-wide static guards over reminders:** When a sibling class repeats more than once, add a `Lane.GUARDS` check or Dylint rule under Tier 1 Auto-Enforce ([`docs/CONSTITUTION.md`](../CONSTITUTION.md)).

## Checks

- [`.github/scripts/target_run_ownership.py`](../../.github/scripts/target_run_ownership.py) and [`.github/scripts/test_target_run_ownership.py`](../../.github/scripts/test_target_run_ownership.py) verify every integration test module has an explicit ownership classification.
- [`docs/QUALITY_POLICIES.md`](../QUALITY_POLICIES.md) enforces the mandatory sibling-sweep rule under Stop-the-Line.
- [`docs/CONSTITUTION.md`](../CONSTITUTION.md) defines Tier 1 Auto-Enforce for converting recurring sibling defects into mechanical guards.
