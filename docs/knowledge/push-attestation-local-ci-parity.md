---
type: concept
title: "Push Attestation & Local-to-CI Lint Parity"
description: "Why ./push preflight must mirror the exact remote Lint lane and pin tool versions identically to CI"
sources: "forge-ci/soldr#5431, forge-ci/soldr#5432, forge-ci/soldr#5131, forge-ci/soldr#3564, zackees/ci.yml#166"
status: enforced
enforced_by: tests/test_local_gate_wiring.py
stale_after: 2027-06-30
---

# Push Attestation & Local-to-CI Lint Parity

## The trap

Allowing local `./push` preflight checks to diverge from the remote `ci.yml` `Lint` job — either by omitting a check (like `PY-002`/`PY-003` or `lint_stringly.py`), running a different linter version than CI, or relying on a floating tool install. PRs pass `./push` locally and then fail minutes later in remote CI, or worse, skip remote `Lint` under an attestation that did not actually run the same checks.

## How it showed up

- **`soldr#5431`:** Local `./push` Python preflight did not gate `ci-lint py lint` (`PY-002`/`PY-003`) or pin `basedpyright==1.40.0`, so PRs passed local push and broke in remote `Lint`.
- **`soldr#5432`:** `lint_stringly.py` was not gated in `./push`'s `py-static` preflight, letting `STR001` regressions reach CI before being caught.
- **`soldr#5131`:** `basedpyright` 1.40.1+ embedded pyright 1.1.414, which unconditionally appended `**/.*` and silently skipped all Python files under `.github/` and `.claude/` until pinned to `basedpyright==1.40.0` in both `pyproject.toml` and `ci/local_gate.py`.

## The rule

1. **Single source of truth (`GATE-001/002`):** [`ci/local_gate.py`](../../ci/local_gate.py) (`--lane lint` = `py-static` + `guards`) is the **exact** command run by both `./push` attestation and `ci.yml`'s `Lint` job. Never add ad-hoc lint steps directly to `ci.yml`.
2. **Identical pinned versions:** Pin `ruff==0.12.12`, `basedpyright==1.40.0`, and `CI_LINT_REF` (from `ci.toml`) in `ci/local_gate.py` so host and CI execute the same rules on the same files.
3. **Tree-bound attestations (`GATE-008/009`):** `local-gate.toml` `[gate.trust]` skips remote `Lint` only on exact commit-tree receipts verified against the trusted base SHA, and edits to `ci/local_gate.py` or `local-gate.toml` always re-run remote `Lint`.
4. **Durable failure logs (`soldr#3564`):** `ci/local_gate.py` writes complete failed-check output under `<git-dir>/local-gate/logs/<run-id>/` so bounded console tails never lose head assertions.

## Checks

- [`tests/test_local_gate_wiring.py`](../../tests/test_local_gate_wiring.py) asserts single `CI_LINT_REF` parity, `ci.yml:lint` entrypoint parity, and `[gate.trust]` wiring.
- [`tests/test_push_script.py`](../../tests/test_push_script.py) asserts `./push` invokes `PYTHON_LINT_CHECKS` (including `PY-002`/`PY-003`, `basedpyright==1.40.0`, and `lint_stringly.py`).
- [`tests/test_local_gate.py`](../../tests/test_local_gate.py) pins durable failure-log persistence and worktree git-dir resolution.
