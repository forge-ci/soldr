---
name: pr-wait-fast
description: Wait on a PR's CI checks and return on the FIRST failure or when all pass, instead of `gh pr checks --watch` which waits for the slowest lane. Optionally cancel every still-running run on first failure so the whole fan-out fails fast.
---

# pr-wait-fast

Use this whenever you need to block on a pull request's CI. Never use
`gh pr checks --watch` or `gh run watch`: both wait for every lane to finish,
and in this repo the macOS and Windows target-runs routinely queue 15-80
minutes behind a Lint failure that was decided in minute two.

## Run

```bash
uv run --no-project python .claude/skills/pr-wait-fast/pr_wait_fast.py <pr> [--cancel]
```

`<pr>` is a number, branch name, or URL. Flags:

| Flag | Default | Meaning |
|---|---|---|
| `--cancel` | off | On the first failing check, cancel every queued or in-progress workflow run for the PR's head commit. Use this when the user asked for the whole run to fail fast. |
| `--interval` | 20 | Poll period in seconds. |
| `--timeout` | 5400 | Give up (exit 2) after this many seconds with checks still pending. |
| `--grace` | 90 | How long to tolerate "no checks reported yet" right after a push. |
| `--repo` | current | `owner/name` when not inside the repo checkout. |

## Exit codes

| Code | Meaning | What to do next |
|---|---|---|
| 0 | every check passed or was skipped | check `uv run --no-project python ci/pipeline_health.py`, then enqueue into the merge queue (`gh pr merge <pr> --auto --squash` or `clud tool run github/pr_merge.py -- <pr> --repo forge-ci/soldr --match-head-commit <sha>`); `--admin` only for CI improvements, by the rules in `pr-stack-land` |
| 1 | at least one check failed; names and job links are printed | inspect annotations first (`ci/pipeline_health.py --annotations <run-id>`), then open the first link with `gh run view <run> --job <job> --log-failed`, fix, push, run this again |
| 2 | deadline hit or no checks ever appeared | report pending lanes; do not claim green |
| 3 | `gh` error (auth, unknown PR) | fix the invocation |

## Merge-queue push rule

- **If the user asks to push a change (or push a PR / PR stack):** do **not** stop at a parked draft PR. Run `uv run --no-project python ci/pipeline_health.py` first; if healthy, flip the PR or stacked rollup PR from draft to ready (`gh pr ready <pr>`), wait for green with `pr-wait-fast`, and submit/enqueue it into the merge queue (`gh pr merge <pr> --auto --squash` or `clud tool run github/pr_merge.py -- <pr> --repo forge-ci/soldr --match-head-commit <head-sha>`). Never bypass protections with `--admin`.
- **If delivery intent is ambiguous** (the user did not specify whether to stop at a draft/open PR or land into the merge queue): raise an explicit question before finishing:
  > `Do you want to push this PR (or PR stack(s)) to the merge queue?`

## Behaviour

- Polls `gh pr checks --json` and prints a one-line bucket summary only when
  it changes, so a long wait produces a short transcript.
- Returns the moment any check lands in the `fail` bucket. Pending checks are
  not waited for.
- Returns 0 only when no check is pending and none failed.
- With `--cancel`, resolves the PR head SHA and runs `gh run cancel` on every
  run for that commit that is still queued or running. Cancelled runs show as
  `cancelled` on the PR, which is expected; the printed failure is the real one.

## Triage after a failure (annotations-first)

1. **Always check check-run annotations first** — especially on 0-line or
   cancelled jobs (e.g., `CI Pre / Cache janitor` or runner cancellations)
   before calling anything a flake:
   ```bash
   uv run --no-project python ci/pipeline_health.py --annotations <run-id>
   gh api repos/forge-ci/soldr/check-runs/<job-id>/annotations
   ```
2. Fetch the failed step logs:
   ```bash
   gh run view <run-id> --job <job-id> --log-failed --repo forge-ci/soldr
   ```
3. Reproduce locally before editing:
   - Full host validation DAG (Rust + Python):
     ```bash
     soldr test
     ```
   - Focused Rust test filter:
     ```bash
     soldr test -p <crate> -E '<filter>'
     ```
   - Focused Python test file (always name explicit `.py` file(s)):
     ```bash
     uv run --no-project --python 3.13 --with pyzest==0.2.3 --with pyyaml python -m pyzest tests/test_<name>.py -q
     ```
4. Publish the fix via `./push` (or `./push --pipeline-fix` if fixing a red
   pipeline) and run this skill again.

## Run in the background

For long waits, launch with `run_in_background` on the Bash tool and let the
completion notification re-invoke you; do not poll with `sleep` loops.
