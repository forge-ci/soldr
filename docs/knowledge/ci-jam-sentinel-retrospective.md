---
type: concept
title: "CI Jam Retrospective & Proactive Sentinel Skill"
description: "Why 28/31 PRs jammed behind repeating failures, three prevention strategies, and the soldr-ci-sentinel watchdog."
sources: "#5798, #5857, #5874"
status: enforced
enforced_by: .claude/skills/soldr-ci-sentinel/SKILL.md, .claude/skills/soldr-ci-sentinel/ci_jam_scan.py
---

# CI Jam Retrospective & Proactive Sentinel Skill

## The trap

Over a 37-hour window (`#5798`, `#5857`, `#5874`), **178 of 300** CI runs (59.3%) failed or cancelled, burning **4,960 wall-minutes (82.7 hours)**. `main` push runs were **75.7% non-green**, `merge_group` runs were **52% (13/25) non-green**, and **28 of 31** open PRs sat red simultaneously behind four repeating root breaks:

1. **`#5857` `contributor_mode` bypass:** omitted `--emit` caused `Linux x64` failures across ready PRs.
2. **Stale-base 9-agent wave (`#5848..#5856`):** parallel agents branched off a broken base and hit `PY-002` plus `fromJSON('')` in `CI mode`.
3. **`IN_SOLDR_PID` / `BZIP2_TARGETS` churn:** uncoordinated env-key and target edits repeatedly broke downstream lanes.
4. **`shim_dir.rs` `ETXTBSY` flake + macOS ARM starvation:** transient Linux test failures combined with runner queueing amplified every retry.

Six structural blind spots turned four small bugs into a repo-wide pileup: (1) `CB-4` in `ci/pipeline_health.py` scanned only `CANCELLED` PR checks, ignoring shared `FAILURE` clusters; (2) Stop-the-Line lived in passive pull-only docs; (3) agents debugged with single-PR tunnel vision; (4) zero post-fix rebound existed after merge-queue eviction cleared `--auto`; (5) no base-freshness gate ran before swarm fan-out; and (6) no single-owner lease stopped agents from burning quota retrying identical red checks.

## How it showed up

- **Ready PR failure clusters:** `#5875`, `#5870`, and `#5863` failed identically on `contributor_mode`; `#5873` hit `shim_dir` `ETXTBSY`.
- **Stranded green PRs:** green ready PRs `#5864` and `#5694` sat idle **6+ hours** after merge-queue eviction cleared `autoMergeRequest`.
- **Draft pileups:** 11 drafts failed identically in `CI mode` (`PY-002`), compounding a Wave A/B/C draft backlog.

Three prevention `SKILL.md` strategies were evaluated:

1. *Pre-flight cross-PR failure fingerprinting gate:* blocks bad-base fan-outs before launch, but is reactive only and misses mid-campaign jams or MQ evictions.
2. *Periodic background subagent sentinel:* a `schedule` watchdog spots mid-run jams and stranded PRs, but burns tokens without a deterministic scanner.
3. *Hybrid Sentinel + Deterministic Jam Scanner + Auto-Rebound (**selected**):* combines deterministic JSON clustering (`ci_jam_scan.py`), a lightweight periodic sentinel subagent, bulletin-board single-owner leases (`board_status`), one `RED -> GREEN` unjam fixer per signature, and post-fix auto-rebound plus 5-PR stacked train handoff (`pr-stack-land`).

## The rule

1. Launch the [`soldr-ci-sentinel`](../../.claude/skills/soldr-ci-sentinel/SKILL.md) periodic subagent before and during every multi-PR `/goal` campaign or parallel swarm.
2. Never open a parallel fan-out wave when `ci_jam_scan.py` exits `2` (`JAMMED_STOP_THE_LINE`) or `ci/pipeline_health.py` exits `2` (`RED_STOP_THE_LINE`).
3. Claim **one** unjam fixer per failure signature via `board_status`, inspect 1–2 representative failing jobs (`--inspect-logs`), prove `RED -> GREEN` locally, and land via the normal merge queue (never `--admin`).
4. Once `main` recovers, rebound stranded green ready PRs (`--auto --squash`), rebase/retrigger stale-base ready PRs, and hand batches of up to 5 PRs to `pr-stack-land`.

## Checks

- Deterministic jam scan: `uv run --no-project python .claude/skills/soldr-ci-sentinel/ci_jam_scan.py --json`
- Pipeline circuit breaker: `uv run --no-project python ci/pipeline_health.py --json`
- Sentinel & clustering unit tests: `uv run --no-project --with pytest --with pyyaml python -m pytest tests/test_ci_jam_sentinel_skill.py -q`
- OKF & budget audit: `uv run --no-project python ci/rule_health_audit.py`
