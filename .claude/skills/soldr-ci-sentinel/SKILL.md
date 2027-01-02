---
name: soldr-ci-sentinel
description: Proactive CI-jam detection, single-owner RED -> GREEN unjam fixing, and post-fix merge-queue eviction rebound using a periodic read-only sentinel subagent backed by deterministic cross-PR failure clustering (`ci_jam_scan.py`).
---

# soldr-ci-sentinel

Dual-layer periodic watchdog for `forge-ci/soldr` that stops cross-PR failure pileups before they burn runner hours. Combines deterministic cross-PR clustering (`ci_jam_scan.py`) with `ci/pipeline_health.py`, bulletin-board single-owner leases, and post-fix rebound.

## When to activate

- **Before and during multi-PR `/goal` campaigns:** start a periodic sentinel every 15–20 minutes (via `schedule` or a lightweight background subagent) while feature PRs are in flight.
- **Before fanning out parallel subagents or swarm waves:** verify the base branch and open-PR board are not jammed before spawning worktrees.
- **Before stacking or enqueuing PRs (`pr-stack-land`):** confirm no shared failure cluster or red `main`/`merge_group` is active.

## Exit codes & verdicts

| Exit code | `ci_jam_scan.py` Verdict | Meaning | Required action |
|---|---|---|---|
| `0` | `CLEAR` | No shared failure cluster, `main`/`merge_group` green, no stranded green READY PRs | Proceed with normal PR work or exit sentinel immediately |
| `1` | `DEGRADED` | Stranded green READY PRs (`autoMergeRequest == None`), isolated single PR failure, or 1 recent `merge_group` failure | Rebound stranded green READY PRs once `main` is green; inspect isolated failure |
| `2` | `JAMMED_STOP_THE_LINE` | `>= 2` READY PRs or `>= 3` open PRs share a failing check signature, OR `main` push is red, OR `>= 2` `merge_group` runs failed | **Stop fan-out immediately.** Trigger Phase B single-owner unjam fixer |

## Three-Phase Sentinel Protocol

### Phase A — Periodic Read-Only Sentinel Subagent

Run the deterministic scanner and pipeline circuit-breaker probe in read-only mode:

```bash
uv run --no-project python .claude/skills/soldr-ci-sentinel/ci_jam_scan.py --json
uv run --no-project python ci/pipeline_health.py --json
```

- If both report healthy (`CLEAR` / `GREEN`, exit `0`), log nothing noisy and exit immediately.
- If `ci_jam_scan.py` exits `2` (`JAMMED_STOP_THE_LINE`), run a single bounded representative inspection (at most 1–2 jobs per jam cluster — never scrape all open PRs):

```bash
uv run --no-project python .claude/skills/soldr-ci-sentinel/ci_jam_scan.py --inspect-logs --json
```

### Phase B — Single-Owner `RED -> GREEN` Unjam Fixer

When Phase A reports `JAMMED_STOP_THE_LINE`:

1. **Deduplicate via bulletin board:** call `board_read` and `board_repos` to verify no other agent already owns the same failure signature.
2. **Claim single-owner lease:** call `board_status` with your isolated worktree path and the exact failing check signature so sibling agents wait instead of duplicating fixes.
3. **Inspect 1 representative failing job (annotations first):**
   ```bash
   uv run --no-project python ci/pipeline_health.py --annotations <run-id>
   gh run view <run-id> --job <job-id> --log-failed --repo forge-ci/soldr
   ```
4. **Reproduce locally (`RED -> GREEN`):** confirm the failure locally before editing, apply the minimal root-cause fix (plus sibling sweep across crates/workflows), and verify green:
   ```bash
   soldr test -p <crate> -E '<filter>'
   uv run --no-project --with pytest --with pyyaml python -m pytest tests/test_<name>.py -q
   ```
5. **Land it.** An attested fix to CI itself may be admin-merged by the "CI improvements" rules in [`pr-stack-land`](../pr-stack-land/SKILL.md). A fix in product code uses the merge queue:
   ```bash
   ./push --pipeline-fix
   uv run --no-project python .claude/skills/pr-wait-fast/pr_wait_fast.py <pr>
   gh pr merge <pr> --repo forge-ci/soldr --auto --squash
   ```
6. **Broadcast recovery & release lease:** post the landed fix SHA and cleared signature via `board_post(to="all", ...)` and release your lease with `board_status(working_on="")`.

### Phase C — Post-Fix Rebound & 5-PR Stack Handoff

Once `ci/pipeline_health.py` returns `GREEN` (exit `0`) on the recovered `main`:

1. **Re-scan for stranded green READY PRs:**
   ```bash
   uv run --no-project python .claude/skills/soldr-ci-sentinel/ci_jam_scan.py --json
   ```
2. **Re-arm `--auto --squash` on stranded green READY PRs** whose `autoMergeRequest` was cleared by a prior merge-queue eviction (never `--admin` someone else's PR):
   ```bash
   gh pr merge <pr> --repo forge-ci/soldr --auto --squash
   ```
3. **Rebase or retrigger stale-base READY PRs** whose failure predates the landed unjam commit (`gh pr update-branch <pr> --repo forge-ci/soldr --rebase`).
4. **Hand off clean batches of up to 5 PRs to `pr-stack-land`:** follow [`.claude/skills/pr-stack-land/SKILL.md`](../pr-stack-land/SKILL.md) to land sequential verified PRs as one stacked rollup train instead of 5 separate CI runs.

## Guardrails

- Never spawn a parallel subagent wave while `ci_jam_scan.py` returns `JAMMED_STOP_THE_LINE` (exit `2`).
- Use `gh pr merge --admin` only for CI improvements, by the rules in [`pr-stack-land`](../pr-stack-land/SKILL.md).
- Always route Python through `uv run --no-project ...` and Rust through `soldr ...`.
- See retrospective and forensic evidence in [`docs/knowledge/ci-jam-sentinel-retrospective.md`](../../docs/knowledge/ci-jam-sentinel-retrospective.md).
