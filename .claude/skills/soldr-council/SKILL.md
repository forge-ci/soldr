---
name: soldr-council
description: Run the 4-role Council of Sub-Agents + mandatory Pass-2 Pruning Gate for forge-ci/soldr rule proposals, guard/Dylint additions, ci.yml promotions, and rule-health audits under docs/CONSTITUTION.md.
---

# soldr-council

Governance and engineering review protocol for `forge-ci/soldr`. Use this skill whenever proposing a new lint, guard, Dylint rule, workflow gate, `forge-ci/ci.yml` promotion, or post-incident automation — or when running a rule-health pruning sweep.

Canonical rules live in [`docs/CONSTITUTION.md`](../../docs/CONSTITUTION.md).

---

## 1. Pass 1 — Four-Role Independent Council Review

Evaluate every proposal through all four independent roles (spawn read-only sub-agents in parallel for non-trivial changes, or execute all four checklists explicitly for focused proposals):

### Role 1 — Mechanism Architect (Proposer)

- Identify the exact policy anchor (`AGENTS.md`, `docs/QUALITY_POLICIES.md`, `docs/CI_MODES.md`, `docs/CONSTITUTION.md`, or `forge-ci/ci.yml`).
- Design the smallest, strongest mechanical check: prefer static types (`# pyright: strict`, exhaustive Rust/Python enums, `PY-002` frozen dataclasses) and structured parsers (AST, `tomllib`, PyYAML, Dylint HIR) over regex or prose.
- Specify concrete offline **RED -> GREEN** test cases proving both failure and pass paths.
- Name the single source of truth (`enforced_by` or `graduated_to`) and OKF scar note (`docs/knowledge/<slug>.md`).

### Role 2 — Red-Team Skeptic (False-Positive Hunter)

- Attack the proposal for false positives (`BR-1`: reject if FP `> 2%` or `>= 2` legitimate suppressions in 30d).
- Reject brittle regex over structured code/YAML/TOML (`BR-4`).
- Test boundary conditions: symlinks (`CLAUDE.md -> AGENTS.md`), linked worktrees (`.git` as file), shallow clones, merge-base renames, vendored trees (`_vender/`), and non-ratchet JSON fixtures.
- Check for upstream tool overlap (`BR-3`: `rustc`, Clippy, Ruff, `basedpyright`, `cargo-deny`, `cargo-machete`, existing `ci-lint`).

### Role 3 — Speed & DX Auditor

- Enforce latency SLAs (`BR-2`): `< 1.0s` target for fast `Lane.GUARDS` checks, `< 5.0s` hard ceiling for `./push` preflight, `< 15.0s` ceiling for `Lane.GUARDS`.
- Verify every failure emits an actionable 1-line fix diagnostic naming file, rule code, and exact remediation (`BR-5`).
- Verify strict compliance with Python/Rust standards (`# pyright: strict`, `PY-002`, `PY-003`, `STR001..005`, `ENV-002`, `C901 <= 10`).
- **Reject any multi-day / 14-day runtime soak** (`POL-TYPE-PROOF-MAX-SOAK`): cap validation/shadow soak at **`<= 6h` maximum** and require static type + RED -> GREEN proof instead.

### Role 4 — Constitution Judge

- Check all Tier-3 Constitutional Hard Bans (`B-1..B-8`) — any hit is an automatic **VETO**.
- Classify strictly under **`POL-CONSENT-BOUNDARY`**:
  - **Tier 1 (Auto-Enforce — Zero Consent Prompt):** Directly enforces an already-established policy in `AGENTS.md`, `docs/QUALITY_POLICIES.md`, `docs/CI_MODES.md`, or `forge-ci/ci.yml` -> **implement, prove statically + RED -> GREEN, land, and report without stalling on developer consent.**
  - **Tier 2 (Genuine Developer Consent Required):** Reserved ONLY for genuinely new policy directions (public CLI/toolchain defaults, trust/security/ruleset boundaries, breaking downstream fleet migrations, weakening/removing active protections, new time-boxed operational policies, or amending `docs/CONSTITUTION.md`) -> **emit the exact Developer Consent Prompt Template from `docs/CONSTITUTION.md` and wait for approval.**
- Audit all time-boxed policy sunset dates (`expires: YYYY-MM-DD` in `docs/CONSTITUTION.md`, including `POL-TOOLCHAIN-STRICT-Q1-2027` `expires: 2027-03-31`) to ensure zero expired policies remain unaddressed.

---

## 2. Pass 2 — Mandatory Pruning Gate

**No Council verdict is valid without completing Pass 2.** Answer every question explicitly:

1. **Kill check:** *"Can we KILL this proposal instead (covered by an upstream tool, existing rule, or negative net DX)?"*
2. **Deletion / Shrink target:** *"What existing rule (`BR-7`), zero-debt baseline (`BR-6`), duplicated graduated guard (`BR-3`), stale `deny.toml` skip, or `AGENTS.md` prose (`BR-8`) can we DELETE or SHRINK in the same PR?"*
3. **Strict Consent Tier (`POL-CONSENT-BOUNDARY`):** Classify every surviving item strictly as **Tier 1 (Auto-Enforce)** or **Tier 2 (Developer Consent Required)**. Never misclassify a Tier-1 policy enforcement as Tier 2.
4. **Soak & Proof Check (`POL-TYPE-PROOF-MAX-SOAK`):** Confirm ZERO multi-day / 14-day soaks exist anywhere in the plan (`<= 6h` max) and that correctness is proved via static types + deterministic RED -> GREEN tests.
5. **Sunset Audit:** Run `ci/rule_health_audit.py --audit --json` and confirm all time-boxed policies in `docs/CONSTITUTION.md` are unexpired and accounted for.

---

## 3. Council Verification Commands

```bash
# Fast constitutional health check (<1.0s; wired into Lane.GUARDS)
uv run --no-project python ci/rule_health_audit.py

# Full typed JSON audit report (policies, baselines, deny.toml skips, OKF notes)
uv run --no-project python ci/rule_health_audit.py --audit --json

# Static type & Python policy proof
uv run --no-project python ci/local_gate.py --lane py-static
```

---

## 4. Verdict Output Format

Every Council session closes with a concise verdict table:

| Item | Tier (`T1`/`T2`/`KILL`) | Type Proof + RED->GREEN | Latency | Pruned Alongside | Next Action |
|---|---|---|---|---|---|
| `<proposal>` | `T1 Auto-Enforce` | `# pyright: strict` + `pytest` | `<50ms` | `<deleted baseline/prose>` | Implement & land |
