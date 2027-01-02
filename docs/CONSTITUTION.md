# Soldr Self-Improving Repository Constitution

Canonical governance contract for `forge-ci/soldr` and pilot template for `forge-ci/ci.yml`.
This constitution complements [`AGENTS.md`](../AGENTS.md) (turn-0 operational invariants), [`docs/QUALITY_POLICIES.md`](QUALITY_POLICIES.md) (code quality and zero-stringly standards), [`docs/CI_MODES.md`](CI_MODES.md) (CI and merge-queue contract), and [`docs/knowledge/index.md`](knowledge/index.md) (Open Knowledge Format scar store).

> **Foundational Principle:** *"If it can be a static type or a fast mechanical check, the check is the rule — never prose, never a multi-day soak, and never an unnecessary consent stall."*

---

## 1. Consent Separation Rule (`POL-CONSENT-BOUNDARY`)

All proposed changes to repository rules, lints, guards, hooks, workflows, or policies MUST be classified strictly into one of three tiers. Conflating **Tier 1** with **Tier 2** is a governance defect: agents must never stall on developer consent for obvious enforcement of already-established policy, and must never silently auto-apply genuinely new policy directions.

### Tier 1 — Auto-Enforce (Zero Consent Prompt)

Any change that directly enforces, tightens, speeds up, or documents an **already-established policy** in [`AGENTS.md`](../AGENTS.md), [`docs/QUALITY_POLICIES.md`](QUALITY_POLICIES.md), [`docs/CI_MODES.md`](CI_MODES.md), or `forge-ci/ci.yml` policy docs MUST be implemented directly in `soldr` as an enforceable rule (and promoted to `forge-ci/ci.yml`) **without stalling on developer consent** — prove via static types + deterministic RED -> GREEN tests, land via normal CI/merge queue, and report.

Tier 1 includes:

- Adding a lint, guard, Dylint rule (in `dylints/soldr_dylints/` with `compiletest_rs` RED -> GREEN UI tests via `ui_harness.rs`), Python AST rule, or hook that mechanically enforces an existing documented invariant or closes a live escaped bug class (`#5455`, `#5511`).
- Tightening existing ratchets (burning down baselines or lowering bidirectional ceilings like `soldr_error_other_ratchet.rs` with zero slack), introducing a version-gated policy ratchet (freeze at `N`, typed `SemVer` `version_caps` burn-down at `N+1` / `N+2`) to enforce an already-documented policy or close a live escaped bug class without breaking an in-flight release, retiring a completed `max_total: 0` milestone into a permanent hard ban, and promoting/garbage-collecting an expired `promote_at` feature gate (deleting the flag, legacy fallback, and manifest entry, `BR-6`).
- Closing attestation domain-input gaps (`Ci-Proof:` v3 `domains:` / `GATE-022` / `rust/all/unchanged`) where an unverified file or transitive include slipped past pre-push verification without relaxing trust or signing boundaries.
- Static type tightening (`# pyright: strict`, exhaustive Rust/Python enums, typed command/tool objects `#5511`, `PY-002` frozen dataclasses, `STR001..005` / `ENV-002` burn-downs).
- Guard speedups (`< 120s` full-lint ceiling, `~12s` warm target) and `./push` <-> remote CI parity fixes (`GATE-001/002`) with `< 5.0s` preflight latency and zero semantic loosening.
- Deleting zero-debt baselines (`== 0` remaining entries) and flipping their checks to strict mode (`BR-6`).
- Removing stale `deny.toml` skips or dead rules (`BR-7`) once verified unused.
- Adding OKF scar notes in `docs/knowledge/`, regenerating `docs/knowledge/index.md`, and pruning now-mechanically-enforced prose from `AGENTS.md` (`BR-8`).
- Promoting a statically proved `soldr` rule to `forge-ci/ci.yml` when it enforces an already-established fleet policy, and deleting the `soldr`-local duplicate once graduated.

### Tier 2 — Developer Consent Required (Genuine New Policy Only)

Reserved **strictly** for genuinely new policy directions not implied by existing policy:

1. Changing public CLI contracts, shipped defaults, or prescribed toolchain defaults.
2. Introducing genuinely new repo-wide bans (not grounded in an existing documented policy or a live escaped bug class) or workflow policy changes, including modifying trust, security, attestation, signing, or repository ruleset boundaries (e.g., ruleset `25877035`, `local-gate.toml` `[gate.trust]`).
3. Introducing breaking migrations or opt-out behavior changes across downstream fleet repositories.
4. Weakening, relaxing, or deleting an active safety protection (outside `BR-1..BR-8` pruning of dead, duplicated, or zero-debt checks) — including deferring/bumping a version-gated ratchet's `at_version` or feature gate's `promote_at` milestone forward, or raising `max_total` (anti-evergreen-flag rule).
5. Introducing a new time-boxed operational policy (must carry machine-parseable `policy_id`, `effective`, and `expires` fields) or amending this `docs/CONSTITUTION.md`.

Every Tier 2 proposal MUST present the exact **Developer Consent Prompt Template** below before implementation:

```markdown
### Developer Consent Request — <Policy/Proposal Title>

- **Tier-2 Trigger:** <which of triggers 1–5 applies>
- **Policy ID (if time-boxed):** `<POL-...>` | **Effective:** `YYYY-MM-DD` | **Expires:** `YYYY-MM-DD`
- **Diff Summary:** <concise summary of exact files/contracts changed>
- **Static Type & RED -> GREEN Proof:** <type-checker proof + failing/passing test matrix>
- **Latency Delta:** `./push` `<X>ms`, `Lane.GUARDS` `<Y>ms`, remote CI `<Z>s`
- **False-Positive Audit:** <0 FPs across repo/fleet dry-run; edge cases checked>
- **Pass-2 Pruned Alternatives:** <what was killed or deleted alongside this change>
- **Rollback Plan:** <single-commit revert or flag path>

Decision: [Approve / Modify / Reject]
```

### Tier 3 — Constitutional Hard Bans (`B-1..B-8`, Never Auto-Applied)

The following actions are unconditionally banned:

| ID | Hard Ban |
|---|---|
| `B-1` | Disabling tests, weakening ceilings (`loc_ceiling`, `AGENTS.md` budget), raising shrink-only baselines, or silently bumping a `version_caps` `at_version` / `feature_gates` `promote_at` milestone forward or raising `max_total` without Tier-2 consent (anti-evergreen-flag rule). |
| `B-2` | Blanket suppressions (`#[allow(...)]`, `# noqa`, `# type: ignore`, `# stringly-ok`) without an explicit inline reason and narrow scope. |
| `B-3` | Bypassing `./push`, `soldr`, `uv`, or prooft/local-gate attestations (or invoking bare `cargo`, `rustc`, `python`, `pip` in agent shells). |
| `B-4` | Admin-merging (`gh pr merge --admin`) feature PRs or bypassing ruleset `25877035` / merge queue. Exception by owner decision (2027-01-01): locally attested CI improvements, by the rules in [`pr-stack-land`](../.claude/skills/pr-stack-land/SKILL.md). |
| `B-5` | Normalizing red `main` CI or red `Auto Release` as *"rerun before blaming"* (Stop-the-Line violation). |
| `B-6` | Cross-run caching `target/dylint/tests/` or linked test binaries (cache-ownership violation). |
| `B-7` | Leaving emergency fleet patches (`0.9.x+dell.*`) active `> 48h`, minting manual `vX.Y.Z` release tags, or pinning `soldr==X.Y.Z` in call sites. |
| `B-8` | Executing unconsented fleet-wide mutations (`ci-lint sync-issues --apply` or unapproved breaking cross-repo rollouts). |

---

## 2. Type-Checker-as-Proof & Multi-Hour Soak Maximum (`POL-TYPE-PROOF-MAX-SOAK`)

**Multi-day and 14-day runtime soaks are explicitly BANNED.**

1. **Multi-hour soak ceiling (`<= 6h` max):** No rule, guard, workflow planner, or fleet promotion gate may require a soak longer than **6 hours**.
2. **Static type checker as primary proof:** Every promoted rule, guard, or workflow planner MUST prove correctness statically at build/lint time via:
   - Python: `# pyright: strict`, exhaustive `Enum` matching (`reportMatchNotExhaustive=error`), frozen dataclasses (`PY-002`), zero stringly comparisons (`STR001..005`), and typed env access (`ENV-002`).
   - Rust: exhaustive enums (`TargetTriple`, `EnvKey`, structured `SoldrError` variants), Clippy `-D warnings`, and Dylint AST/HIR checks.
   - Workflows: two-stage typed Python planners (`GEN-043` / `EXPR-001..004`) over AST/YAML/DAG structures.
3. **Deterministic RED -> GREEN tests:** Every rule must ship with deterministic unit tests proving both the failing (RED) case and the passing (GREEN) case offline in milliseconds. Relying on multi-day production runtime soaks to discover bugs is a design defect.

---

## 3. Active Time-Boxed Operational Policies

Every time-boxed policy declared below carries machine-parseable metadata (`policy_id`, `effective`, `expires`) enforced automatically by [`ci/rule_health_audit.py`](../ci/rule_health_audit.py). When the current date passes `expires`, `Lane.GUARDS` fails loudly until the policy is either retired cleanly or renewed via Tier-2 Developer Consent.

<!-- time-boxed-policies:start -->
```yaml
policy_id: POL-TOOLCHAIN-STRICT-Q1-2027
title: "Strict Prescribed Pre-Compiled Toolchains — Ban Ad-Hoc Auto-Caching"
effective: 2026-12-26
expires: 2027-03-31
owner: forge-ci/soldr
tracking_issue: forge-ci/soldr#5469
rules: RUST-036
tier: tier-2-time-boxed
```
<!-- time-boxed-policies:end -->

### `POL-TOOLCHAIN-STRICT-Q1-2027` (`2026-12-26` -> `2027-03-31`)

Through the end of March 2027 (`expires: 2027-03-31`), `forge-ci/soldr` strictly bans ad-hoc auto-caching strategies and any silent deviation from prescribed pre-compiled toolchains (`forge-ci/soldr#5469`, `RUST-036`). Every build and CI lane must use the declared pre-compiled catalogue toolchain without silent fallback or opportunistic local auto-caching. This 3-month window creates protected space to design, prove, and review a principled auto-caching architecture before `2027-03-31`.

### Version-Gated Lifecycle Policies vs. Calendar Time-Boxed Policies (`soldr` Pilot -> `forge-ci/ci.yml`)

Calendar time-boxed policies above (`effective` / `expires`) govern temporary operational holds checked against wall-clock dates by `ci/rule_health_audit.py`. By contrast, **Version-Gated Lifecycle Policies** ([`docs/QUALITY_POLICIES.md`](QUALITY_POLICIES.md) §4.3; [`.claude/skills/version-gated-ratchet/SKILL.md`](../.claude/skills/version-gated-ratchet/SKILL.md)) — piloted in `soldr`, encouraged org-wide in `forge-ci/ci.yml`, and targeted for fleet-wide enforcement under §5 — bind **both** incremental policy ratchets (`version_caps`) and risky-feature rollout gates (`feature_gates`) to `[workspace.package].version` in `Cargo.toml` (parsed as typed `SemVer`, never strings):

- **Policy ratchets (`at_version` / `max_total`):** Freeze debt immediately on release `N` (zero slack, bidirectional) and automatically tighten `max_total` down to `0` at `N+1` / `N+2`.
- **Risky-feature rollout gates & automatic GC (`introduced_at` -> `promote_at`):** Ship a risky feature behind a version-gated flag/fallback at `N`, validate across `N .. promote_at - 1`, and automatically fail CI/lint once `current_version >= promote_at` until the feature is promoted to always-on un-gated behavior (deleting the flag + legacy fallback) or removed if failed, and the manifest entry is garbage-collected.
- **Anti-evergreen-flag rule:** Silently pushing `at_version` or `promote_at` forward (or raising `max_total`) to silence a red version bump is a `B-1` violation; deferring any milestone requires explicit written justification, a tracking issue update, and **Tier-2 Developer Consent**.
- **Mandatory garbage collection (`BR-6` / `BR-7`):** Once a `max_total: 0` baseline or `promote_at` feature gate completes, delete the baseline JSON / gate entry and dead fallback code immediately so old version checks never accumulate in history.

---

## 4. Bad-Rule Detection & Pruning Rubric (`BR-1..BR-8`)

Every new proposal and periodic audit (`ci/rule_health_audit.py --audit --json`) is graded against `BR-1..BR-8`:

| Rule | Bad-Rule Smell | Required Action |
|---|---|---|
| `BR-1` | False-positive rate `> 2%` of PRs or `>= 2` legitimate suppressions in 30d | **REJECT / DEMOTE / DELETE** |
| `BR-2` | Latency `> 5.0s` in `./push` preflight, `> 15.0s` in `Lane.GUARDS`, `> 120s` full lint (target `~12s` warm), or `annual_dev_min > 2x incident_min_saved` | **REJECT** or optimize / move off PR critical path |
| `BR-3` | Duplicates an upstream tool (`rustc`, Clippy, Ruff, `pyrighter`, `cargo-deny`, `cargo-machete`, or `ci-lint`) | **REJECT / DELETE** custom script |
| `BR-4` | Brittle regex over structured source/YAML/TOML where AST, YAML/TOML parser, or Dylint is required | **REJECT**; rewrite with structured parser |
| `BR-5` | Missing an actionable 1-line fix diagnostic naming file, rule, and remediation | **REJECT** until diagnostic is clear |
| `BR-6` | Zero-debt baseline JSON (`total == 0`), completed `max_total: 0` ratchet, or expired `promote_at` feature gate still checked in; non-zero baseline untouched `> 90d`; or `at_version` / `promote_at` deferred repeatedly | **Tier-1 DELETE / promote & GC** when `== 0` or expired; audit / Tier-2 escalation when stale `> 90d` or deferred |
| `BR-7` | Dead or obsolete rule (`0` hits for `>= 180d` and superseded surface) | **DELETE / RETIRE** |
| `BR-8` | Prose-only rule creep (`> 3` lines added to `AGENTS.md` for something mechanically checkable) | **REJECT**; add mechanical check + OKF scar note instead |

---

## 5. 4-Stage Fast Fleet Promotion Ladder

Rules graduate from `soldr` to the `forge-ci` fleet through four fast, type-proved stages (total shadow/rollout soak capped at **`<= 6h`** per stage — never multi-day):

1. **Stage 1 — `soldr` Pilot (Static Type Proof):**
   - Implement as a repo-local guard, Dylint lint, or hook in `soldr`.
   - Entry gate to Stage 2: static type proof (`# pyright: strict` / exhaustive enums / AST parser), deterministic RED -> GREEN tests, `< 2.0s` wall-clock runtime, `0` false positives on `soldr`, applicable to `>= 2` fleet repos, and Council Pass-2 Pruning sign-off.
2. **Stage 2 — `forge-ci/ci.yml` Shadow (`<= 6h` Multi-Hour Soak Max):**
   - Assign a stable rule ID in `forge-ci/ci.yml`, run fleet dry-run (`ci-lint fleet scan`) with merge-base ratchet + rename tracking (`< 500ms` marginal overhead), record `graduated_to: <rule-id>` in the OKF note, and **delete the `soldr`-local duplicate** (`BR-3`).
   - Entry gate to Stage 3: `< 2%` FP across fleet dry-run and `<= 6h` shadow verification with `0` parser crashes.
3. **Stage 3 — Core Fleet Rollout:**
   - Enable merge-base ratchet across core repositories: `zccache`, `kernal-api`, `bosn`, `reld`, `gh-runner`, `clud`.
   - Entry gate to Stage 4: green across core fleet repos with `0` rollbacks within the `<= 6h` rollout window.
4. **Stage 4 — Leaf Repos Default:**
   - Promote to fleet default via `ci.toml` across leaf repositories (`FastLED/fbuild`, `FastLED/cli`, `running-process`, `obs-rust`, and downstream consumers).

---

## 6. `AGENTS.md` Tight Budget & OKF Knowledge Lifecycle

- **Root `AGENTS.md` tight constitutional budget:** **`<= 12,288` bytes (`12 KiB`) and `<= 160` lines** (tighter than `GEN-044a`'s `16,384 B / 300 lines` ceiling), enforced continuously in `Lane.GUARDS` by [`ci/rule_health_audit.py`](../ci/rule_health_audit.py).
- **OKF concept note budget:** **`<= 120` lines and `<= 6,144` bytes (`6 KiB`)** per file in `docs/knowledge/`, with flat YAML frontmatter (`type`, `title`, `description`, `sources`, `status`, plus optional `stale_after`, `enforced_by`, `graduated_to`) and exact 4 H2 headings (`## The trap`, `## How it showed up`, `## The rule`, `## Checks`).
- **5-Stage Closed Loop:**
  1. Incident occurs -> capture scar in `docs/knowledge/<slug>.md` (`status: active`) + regenerate `docs/knowledge/index.md`.
  2. Land mechanical check in `soldr` -> set `status: enforced` and `enforced_by: <repo-relative-path>`.
  3. Graduate check to `forge-ci/ci.yml` -> set `status: graduated` and `graduated_to: <rule-id>`, and delete the local duplicate guard.
  4. Prune redundant prose from `AGENTS.md` to stay comfortably under `12 KiB / 160 lines`.
  5. Audit continuously via `ci/rule_health_audit.py` (`Lane.GUARDS` fast mode `< 1.0s`, plus `--audit --json` full health report) and [`.claude/skills/soldr-council/SKILL.md`](../.claude/skills/soldr-council/SKILL.md).
