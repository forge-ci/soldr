---
name: version-gated-ratchet
description: Introduce, tighten, or garbage-collect version-gated policy ratchets (version_caps) and risky-feature rollout gates (FeatureGate / promote_at) in forge-ci/soldr — the pilot repo for forge-ci/ci.yml org-wide version-gated lifecycle enforcement.
---

# version-gated-ratchet

First-class pattern for **Version-Gated Lifecycle Policies** — piloted in
`forge-ci/soldr`, encouraged org-wide via `forge-ci/ci.yml`, and targeted for
fleet-wide enforcement across `forge-ci` repositories.

It solves two recurring problems with one typed `SemVer` mechanism tied to
`[workspace.package].version` in `Cargo.toml`:

1. **Tightening Policy Ratchets (`version_caps`):** Freeze existing debt on
   release `N` with **zero slack** (never breaking an in-flight release), then
   automatically enforce stricter caps / burn-down to `0` at `N+1` / `N+2`.
2. **Risky-Feature Rollout Gates & Automatic Flag GC (`feature_gates`):** Ship a
   risky feature behind a version-gated flag or temporary legacy fallback at
   `introduced_at` (`N`), validate across `N .. promote_at - 1`, and
   **automatically fail CI/lint at `current_version >= promote_at`** until the
   feature is promoted to always-on un-gated behavior (deleting the flag and
   legacy fallback) — or removed if the experiment failed — and the manifest
   entry is garbage-collected so dead version checks never accumulate.

Canonical policy lives in [`docs/QUALITY_POLICIES.md`](../../docs/QUALITY_POLICIES.md)
§4.3 and governance rules in [`docs/CONSTITUTION.md`](../../docs/CONSTITUTION.md)
(§1 `POL-CONSENT-BOUNDARY`, §3, §5, and `BR-6`).

---

## 1. Decision Tree — Which Enforcement Mechanism?

Choose the **strictest** mechanism that lands cleanly without stalling an active
release train:

1. **0 existing violations, or `<= 5` trivial call sites fixable in the same PR?**
   -> **Immediate hard ban** (Level 1 type/enum or Level 2 Dylint / Python AST
   zero-tolerance check). Do **not** create a baseline JSON.
2. **Pre-existing policy debt (`> 5` sites or risky cross-module migration) that
   must not block release `N`, with a concrete burn-down target?**
   -> **Freeze-now + Version-Gated Policy Ratchet** (`version_caps` with
   `at_version: N+1` / `N+2` terminating at `max_total: 0`).
3. **Risky new feature or behavior change needing multi-release validation before
   removing the flag / legacy fallback?**
   -> **Version-Gated Feature Flag (`FeatureGate`)** declaring `introduced_at: N`
   and `promote_at: N+1` (or `N+2`). CI auto-fails at `promote_at` to force
   promotion + automatic garbage collection of the flag and fallback path.
4. **Temporary operational policy hold not tied to code debt or a feature flag
   (e.g., toolchain freeze window)?**
   -> **Calendar Time-Boxed Policy** in `docs/CONSTITUTION.md` §3 (`policy_id`,
   `effective`, `expires`, Tier-2 consent).

### Governance Classification (`POL-CONSENT-BOUNDARY`)

- **Tier 1 (Auto-Enforce, zero consent stall):** Introducing a version-gated
  ratchet that enforces an already-documented policy or closes a live escaped
  bug class, tightening ceilings/caps, deleting a `0`-debt baseline (`BR-6`), or
  **promoting & garbage-collecting an expired `promote_at` feature gate**.
- **Tier 2 (Developer Consent Required):** Introducing a genuinely new repo-wide
  ban or risky shipped-default change, OR **deferring an `at_version` or
  `promote_at` milestone forward / raising `max_total`** (anti-evergreen-flag
  rule: silently bumping a milestone forward to green a version bump violates
  Constitutional Hard Ban `B-1`).

---

## 2. Canonical Manifest Schemas

### 2.1 Policy Ratchet Baseline (`ci/<name>-baseline.json`)

```json
{
  "_comment": "Bidirectional version-gated ratchet for <rule> (forge-ci/soldr#XXXX). Counts may only decrease; regenerate with `uv run --no-project python .github/scripts/<name>_ratchet.py --update-baseline`.",
  "total": 12,
  "files": {
    "ci/example.py": 7,
    "src/soldr/example.py": 5
  },
  "version_caps": [
    {
      "at_version": "0.9.71",
      "max_total": 6,
      "issue": "forge-ci/soldr#XXXX"
    },
    {
      "at_version": "0.9.72",
      "max_total": 0,
      "issue": "forge-ci/soldr#XXXX"
    }
  ]
}
```

### 2.2 Risky-Feature Rollout Gate Manifest (`feature_gates`)

Every version-gated feature flag or temporary fallback declares an explicit
`introduced_at` and `promote_at` (graduation/GC) version:

```json
{
  "feature_gates": [
    {
      "name": "fast_wire_v2",
      "introduced_at": "0.9.70",
      "promote_at": "0.9.72",
      "issue": "forge-ci/soldr#XXXX",
      "remove_paths": [
        "crates/soldr-core/src/legacy_wire.rs"
      ]
    }
  ]
}
```

### Schema Invariants

- **`files` + `total`:** Keep `files` (per-file exact counts) and `total`
  (exact sum) so `ci/rule_health_audit.py` (`parse_baseline_total`) tracks debt
  automatically and flags `total == 0` under `BR-6` / `RHA-009`.
- **`version_caps` ordering:** Strictly increasing `SemVer` `at_version` values,
  monotonically non-increasing `max_total` values, terminating at `max_total: 0`.
- **`feature_gates` bounds:** `promote_at > introduced_at` (typed `SemVer`),
  non-empty `name`, and a real tracking `issue`.
- **Zero slack:** `actual` must equal the baselined count per file (and overall).
  If `actual < baseline`, the check MUST fail with an actionable `--update-baseline`
  remediation so ceilings shrink immediately on every burn-down PR.

---

## 3. Python Recipe (`.github/scripts/_version_ratchet.py` + `ci/local_gate.py`)

### Step 1 — Reuse `.github/scripts/_version_ratchet.py`

Write `.github/scripts/<name>_ratchet.py` with `# pyright: strict`, `PY-002`
frozen dataclasses, plain `Enum`s (`STR001..005`), and `_env` (`ENV-002`).
Import the shared helper rather than re-implementing version parsing:

```python
# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import sys
from pathlib import Path

_SCRIPT_DIR = Path(__file__).resolve().parent
if str(_SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(_SCRIPT_DIR))

from _version_ratchet import (  # noqa: E402
    FeatureGate,
    SemVer,
    VersionCap,
    evaluate_expired_gates,
    evaluate_version_caps,
    read_workspace_version,
)
```

Core evaluation flow:

1. **Resolve version:** Use `SemVer.parse(args.current_version)` when an explicit
   CLI `--current-version` override is passed (for deterministic offline tests),
   otherwise call `read_workspace_version(repo_root)` to read
   `[workspace.package].version` from `Cargo.toml` via `tomllib`.
2. **Bidirectional per-file ratchet (freeze at `N`):**
   - `actual > baselined` -> **RED** (new violation introduced).
   - `actual < baselined` or stale file key -> **RED** (stale ceiling; run
     `--update-baseline` to tighten immediately).
3. **Evaluate tightening `version_caps` (`N+1` / `N+2`):**
   - Parse each cap into `VersionCap(at_version=SemVer.parse(...), max_total=..., issue=...)`.
   - Call `evaluate_version_caps(current_version, actual_total, caps)`.
   - Any active cap (`current_version >= cap.at_version`) with
     `actual_total > cap.max_total` -> **RED** with a 1-line `BR-5` diagnostic
     naming workspace version, `actual_total`, `cap.max_total`, `cap.at_version`,
     and `cap.issue`.
4. **Evaluate risky-feature rollout gates (`FeatureGate` / GC):**
   - Parse each gate into `FeatureGate(name=..., introduced_at=SemVer.parse(...), promote_at=SemVer.parse(...), issue=...)`.
   - Call `evaluate_expired_gates(current_version, gates)`.
   - Any gate with `current_version >= gate.promote_at` -> **RED**, printing a
     1-line `BR-5` remediation instructing the author to promote the feature to
     always-on un-gated behavior (deleting the flag and legacy fallback) — or
     remove the failed experiment — and delete the gate entry from the manifest.
5. **Preserve milestones in `--update-baseline`:** Rewrite `files` and `total`
   deterministically (sorted keys) while leaving `version_caps` and
   `feature_gates` untouched — `--update-baseline` must NEVER silently bump
   `at_version` or `promote_at`.

### Step 2 — Register in `ci/local_gate.py` (`Lane.GUARDS`)

Add one `Check(...)` entry to `checks()` in `ci/local_gate.py` under `Lane.GUARDS`
(never add an ad-hoc step to `.github/workflows/ci.yml` — `GATE-001` keeps
`ci/local_gate.py --lane lint` as the single source of truth):

```python
Check(
    "<Rule name> version-gated ratchet",
    (*script("<name>_ratchet.py"),),
    Lane.GUARDS,
),
```

Keep wall-clock runtime `< 1.0s` (`BR-2` target for `Lane.GUARDS`).

---

## 4. Rust Guard Recipe (`crates/soldr-cli/tests/guards/`)

Only use a Rust guard when the check inspects Rust workspace manifests/crates
directly inside the existing `crates/soldr-cli/tests/guards/` binary (never add
a new top-level `crates/*/tests/*.rs` binary — `RUST-037` / `OKF-008`).

1. **Read workspace version from `Cargo.toml`:** Reuse the `[workspace.package]`
   `version` reader pattern from `crates/soldr-cli/tests/guards/version_lockstep.rs`.
2. **Parse into typed, numerically ordered `SemVer`:**
   ```rust
   #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
   struct SemVer {
       major: u64,
       minor: u64,
       patch: u64,
   }

   #[derive(Debug, Clone, Copy, PartialEq, Eq)]
   struct VersionCap {
       at_version: SemVer,
       max_total: usize,
       issue: &'static str,
   }

   #[derive(Debug, Clone, Copy, PartialEq, Eq)]
   struct FeatureGate {
       name: &'static str,
       introduced_at: SemVer,
       promote_at: SemVer,
       issue: &'static str,
   }
   ```
   Strip any `-pre` / `+build` suffix only after parsing `major.minor.patch`
   into `u64`s, and panic loudly on malformed strings so `0.9.100 > 0.9.72`
   always holds numerically.
3. **Evaluate both caps and expired gates:**
   - Keep an exact zero-slack per-crate table like `MAX_OTHER_PER_CRATE` in
     `crates/soldr-cli/tests/guards/soldr_error_other_ratchet.rs` (fail both
     `actual > max_allowed` and `actual < max_allowed`).
   - Fail when `current_version >= cap.at_version && actual_total > cap.max_total`
     or when `current_version >= gate.promote_at`.
4. **Shared Rust helper rule (`BR-7`):** Do not check in an uncalled
   `version_ratchet.rs` helper speculatively. Extract
   `crates/soldr-cli/tests/guards/version_ratchet.rs` (registered in
   `crates/soldr-cli/tests/guards/main.rs`) alongside the first live Rust guard
   that consumes it.

---

## 5. Mandatory RED -> GREEN Test Checklist

Every version-gated ratchet or feature-gate manifest MUST ship with fast,
offline deterministic unit tests (`tests/test_<name>_ratchet.py` or `#[test]`
in the Rust guard) covering **all eight cases** (`POL-TYPE-PROOF-MAX-SOAK`):

- [ ] **Case 1 — Current version `N` exact match (GREEN):** `current == N`,
  `actual == baseline`, future `N+1` cap inactive -> exits `0`.
- [ ] **Case 2 — Current version `N` regression (RED):** `current == N`,
  `actual > baseline` (or new unlisted file) -> fails loudly with file, rule,
  and remediation.
- [ ] **Case 3 — Current version `N` stale high ceiling / zero-slack (RED):**
  `current == N`, `actual < baseline` -> fails loudly instructing `--update-baseline`.
- [ ] **Case 4 — Simulated `N+1` above cap (RED):** `current == N+1`,
  `actual > cap.max_total` -> fails loudly naming `N+1`, `actual`, `max_total`,
  and `cap.issue`.
- [ ] **Case 5 — Simulated `N+1` burned down (GREEN):** `current == N+1`,
  `actual <= cap.max_total` (matching tightened baseline) -> exits `0`.
- [ ] **Case 6 — Feature gate validation window (GREEN):** `introduced_at <= current < promote_at`
  -> gate passes validation window.
- [ ] **Case 7 — Feature gate expired at `promote_at` (RED -> GREEN):**
  `current >= promote_at` fails loudly naming `gate.name`, `promote_at`, and
  `gate.issue`; deleting the expired gate entry after promoting/removing the
  flag turns it **GREEN**.
- [ ] **Case 8 — Typed SemVer numeric ordering (RED -> GREEN):** Verify
  `SemVer(0, 9, 100) > SemVer(0, 9, 72)`, `SemVer(0, 10, 0) > SemVer(0, 9, 99)`,
  and `SemVer(1, 0, 0) > SemVer(0, 99, 99)` so lexicographical string bugs are
  impossible.

---

## 6. Automatic Garbage Collection & Retirement (`BR-6` / `BR-7`)

Dead version checks and evergreen flags must never accumulate in history:

- **Completed policy ratchet (`max_total: 0` or `total == 0` early):**
  1. Delete `ci/<name>-baseline.json` (Tier-1 Auto-Enforce; `ci/rule_health_audit.py`
     catches forgotten zero baselines via `BR-6` / `RHA-009`).
  2. Flip `.github/scripts/<name>_ratchet.py` to permanent strict zero-tolerance
     mode (or replace with a Dylint / graduated `forge-ci/ci.yml` ban and delete
     the local script per `BR-3`).
- **Expired feature gate (`current_version >= promote_at`):**
  1. **Promote (default path):** Make the new behavior always-on, delete the
     feature flag / env switch / version check, delete the legacy fallback code,
     and remove the gate entry from the manifest.
  2. **Abort (if validation failed):** Delete the experimental code path and the
     gate entry cleanly so no dead code remains.
  3. Update any linked OKF note in `docs/knowledge/`.
- **Org-wide graduation (`forge-ci/ci.yml`):** Once proven in `soldr` (Stage 1),
  promote the version-gated lifecycle check to `forge-ci/ci.yml` under
  `docs/CONSTITUTION.md` §5 (`<= 6h` soak cap) and delete `soldr`-local
  duplicates (`BR-3`).

---

## 7. Anti-Patterns (Never Do These)

- **Never compare versions as strings:** `"0.9.100" < "0.9.72"` silently skips
  active caps and expired feature gates. Always parse into typed `SemVer`.
- **Never silently bump `at_version` or `promote_at` forward (anti-evergreen-flag
  rule):** Postponing a cap or flag promotion without explicit justification and
  Tier-2 Developer Consent violates Constitutional Hard Ban `B-1`.
- **Never ship a baseline with slack:** Leaving `baseline > actual` lets future
  PRs silently add new debt under the ceiling.
- **Never leave a `0`-debt baseline JSON or retired feature gate checked in:**
  Garbage-collect it immediately (`BR-6` / `RHA-009`).
- **Never ship a risky feature flag without a `promote_at` version:** Unbounded
  flags become permanent technical debt.
- **Never wire a ratchet directly in `.github/workflows/ci.yml`:** Register it in
  `ci/local_gate.py` `Lane.GUARDS` so `./push` and hosted `Lint` stay identical
  (`GATE-001`).
- **Never mutate `version_caps` or `feature_gates` inside `--update-baseline`:**
  Baseline refreshes only tighten `files` / `total`; milestone schedules are
  explicit policy edits.

---

## 8. Local Verification Commands

```bash
# Python static typing, ruff, and zero-stringly checks
./lint
uv run --no-project --python 3.13 python ci/local_gate.py --lane py-static

# Repository guards (includes rule_health_audit.py BR-6 & all registered ratchets)
uv run --no-project --python 3.13 python ci/local_gate.py --lane guards
uv run --no-project python ci/rule_health_audit.py --audit --json

# Focused Python tests for ratchets + skill/doc hygiene
uv run --no-project --with pytest --with pyyaml python -m pytest \
  tests/test_agent_docs_policy.py \
  tests/test_repo_skills_hygiene.py \
  tests/test_rule_health_audit.py

# Scoped Rust guard tests (when adding a Rust guard under crates/soldr-cli/tests/guards/)
soldr test -p soldr-cli -- guards
```
