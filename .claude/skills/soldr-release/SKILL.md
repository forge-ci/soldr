---
name: soldr-release
description: Release a new soldr version end to end — pick and bump the version (Cargo.toml, package.json, Cargo.lock), merge the bump PR, dispatch exact-SHA full CI, then dispatch auto-release.yml and verify GitHub Release, PyPI, and npm. Use whenever the user asks to release, publish, ship, cut, tag, or bump soldr, asks what the last released version is, or asks why a release run failed or how to recover one.
---

# soldr-release

A release is **two `workflow_dispatch` runs on one exact merged commit**
(soldr#3346), orchestrated by `ci/release.py` and planned by
`.github/scripts/release_plan.py`. Merging a version bump releases nothing by
itself — `auto-release.yml` has no push trigger. See `soldr-release-health` for
self-hosting blast radius, branch `dry_run=true` signing (`#5396`),
`macos_arm64_runner` overrides (`#5403`), `promote_run_id`, and `channel=dev`.

```
bump PR merged ─► CI dispatch (candidate_sha) ─► Full coverage green
                                                        │
                   auto-release.yml dispatch (candidate_sha + full_ci_run_id)
                                                        │
      full_ci_gate ─► build ─► smokes ─► GitHub Release ─► verify ─► PyPI ─► npm ─► completeness
```

## 1. Read the live state first

Never trust memory or docs for "what is released". Run all of these:

```bash
uv run --no-project python ci/pipeline_health.py
grep -m1 '^version' Cargo.toml; grep '"version"' package.json
curl -s https://pypi.org/pypi/soldr/json | uv run --no-project python -c "import json,sys;print(json.load(sys.stdin)['info']['version'])"
npm view @zackees/soldr version
gh release list --repo forge-ci/soldr --limit 3
gh run list --repo forge-ci/soldr --workflow auto-release.yml --limit 5
```

The last released version is the one present on **all three** surfaces
(GitHub Release, PyPI with 8 wheels, npm `@zackees/soldr`). A version that is
on one surface but not the others is a partial release: recover it (step 5),
don't bump it.

## 2. Mandatory Pre-Release Short-Circuit Checklist

Run ALL five checks **BEFORE** dispatching `CI full` or `auto-release.yml` (so
you never strand an immutable GitHub Release or burn 1+ hour of runners on a
doomed attempt):

1. **PyPI storage headroom (`>= 500 MB` free target; hard gate `>= 300 MB`):**
   ```bash
   uv run --no-project python .github/scripts/pypi_preflight.py --project soldr --min-headroom-bytes 500000000
   ```
   If headroom is tight, run `/pypi-prune` (`~/.claude/skills/pypi-prune/SKILL.md`)
   BEFORE touching any release.
2. **RustSec advisory policy clean (`soldr cargo audit` / `audit_policy.py`):**
   ```bash
   uv run --no-project python .github/scripts/audit_policy.py --base-ref origin/main
   ```
3. **`main` CI green (`CB-1`):**
   `main`'s own `CI` run and `Auto Release` state must be healthy (`CB-1` and
   `CB-3` green in `ci/pipeline_health.py`). Check
   `gh run list --repo forge-ci/soldr --branch main --workflow ci.yml --limit 3`.
   A red `Lint` on `main` fails full CI too, so fix it before or in the release
   PR.
4. **No competing open `release attempt` issues:**
   Check `gh issue list --repo forge-ci/soldr --state open --search '"release attempt" in:title'`.
   Close stale attempts (or pass `--supersede` to `ci/release.py start`) before
   starting a new candidate SHA.
5. **`release_plan.py` & workflow tests green:**
   ```bash
   uv run --no-project --with pytest --with pyyaml python -m pytest tests/test_release_plan.py tests/test_pypi_preflight.py tests/test_release_workflow_job_checkouts.py -q
   ```

Also confirm the target version is strictly greater than PyPI's latest and
absent from `git ls-remote --tags origin vX.Y.Z`. Default to a patch bump.

## Anti-Spin / Step-Back Rule

**Never** passively watch a `CI full` or `auto-release.yml` run stall in queue
for `> 30-45 min`, or retry-loop on flaky failures:

- Immediately run a parallel root-cause sweep (`/clud-step-back`), inspecting
  annotations (`ci/pipeline_health.py --annotations <run-id>`), runner fleet
  queue depth, quota, and workflow routing.
- Fix the structural bottleneck first (runner routing, short-circuiting, PyPI
  quota, flake root cause), land the fix, and **only then** re-dispatch.

## 3. Bump PR

On a branch (or worktree) from `origin/main`:

1. Update `Cargo.toml` `[workspace.package].version` and `package.json` `"version"`.
2. Refresh `Cargo.lock` with a no-op `soldr cargo build -p soldr-cli`.
3. Verify version lockstep and release planner guards:
   ```bash
   soldr test -p soldr-cli -- --test guards -E 'test(/^version_lockstep::/)'
   uv run --no-project python .github/scripts/platform_cfg_boundary_ratchet.py
   ./lint
   ```
4. Publish via `./push`, wait with the `pr-wait-fast` skill, and enqueue into
   the merge queue when green (never `--admin` merge). Merging to `main` is the
   owner's call unless they asked you to release, which authorizes it.

## 4. Exact-SHA full CI, then the release (`ci/release.py`)

Prefer `ci/release.py`, which enforces candidate reachability, manages the
single open `release attempt` control record, and dispatches either full CI or
`auto-release.yml` idempotently:

```bash
SHA=$(git ls-remote origin refs/heads/main | cut -f1)
uv run --no-project python ci/release.py status --sha "$SHA"
uv run --no-project python ci/release.py start --sha "$SHA"
```

- The full CI run (`CI full <SHA>`) takes about an hour. Wait with a background
  poll, not a foreground `sleep`. It must finish with `CI mode` and
  `Full coverage` passing.
- If a job fails or cancels with 0 log lines, inspect check-run annotations
  before rerunning:
  ```bash
  uv run --no-project python ci/pipeline_health.py --annotations <run-id>
  ```
- Rerun confirmed flakes with `gh run rerun <id> --failed --repo forge-ci/soldr`
  (keeps the same run ID). A real fix means a new commit, a new SHA, and a new
  `ci/release.py start`.
- Once full CI passes, re-run `uv run --no-project python ci/release.py start --sha "$SHA"`
  to dispatch `auto-release.yml`.

### Recovery & runner overrides via `ci/release.py`

Prefer `ci/release.py` over hand-assembled `gh workflow run` commands:

- **Hosted macOS ARM64 runner override (soldr#5403):**
  ```bash
  uv run --no-project python ci/release.py start --sha "$SHA" \
    --macos-arm64-runner macos-15-large
  ```
- **Promote verified artifacts from an earlier `auto-release.yml` run without rebuilding:**
  ```bash
  uv run --no-project python ci/release.py start --sha "$SHA" \
    --promote-run-id <earlier-release-run-id>
  ```
- **Supersede an older open `release attempt` issue for the same version:**
  ```bash
  uv run --no-project python ci/release.py start --sha "$SHA" --supersede
  ```
- **Branch dry-run (safe unsigned Windows smoke, soldr#5396):**
  ```bash
  gh workflow run auto-release.yml --repo forge-ci/soldr --ref <branch> \
    -f candidate_sha="$SHA" -f dry_run=true
  ```
- **Manual `macos_arm64_runner` override fallback:**
  ```bash
  gh workflow run auto-release.yml --repo forge-ci/soldr --ref main \
    -f candidate_sha="$SHA" -f full_ci_run_id=<ci-run-id> \
    -f macos_arm64_runner=macos-15-large
  ```

What the gates check (`.github/scripts/release_full_ci_gate.py` +
`.github/scripts/release_plan.py`):

- `candidate_sha` is a full lowercase 40-char SHA reachable from `origin/main`.
- The CI run is a `workflow_dispatch` of `ci.yml` from `main` in
  `forge-ci/soldr`, titled exactly `CI full <SHA>`, with all gating jobs green.
- `release_detect.py` decides per surface (GitHub Release, PyPI, npm). Nothing
  to do on any surface gives `should_release=false` and skips every job.

## 5. Failures and recovery

- **Re-dispatch the same SHA via `ci/release.py start --sha "$SHA"`.** Every
  surface is recomputed from live state, so completed surfaces are skipped.
- **Reuse built artifacts:** pass `-f promote_run_id=<run-id>` to promote an
  earlier `auto-release.yml` build for the same `candidate_sha`.
- An **immutable GitHub Release is never republished**. If it is incomplete,
  cut a new patch version.
- `force_pypi_publish=true` only after a PyPI-side problem with the current
  version. `npm_release_ref=<ref>` publishes only npm.
- **Never** create or push `vX.Y.Z` tags by hand. The workflow mints them.

## 6. Verify and report

```bash
gh release view vX.Y.Z --repo forge-ci/soldr
```

- The release run is green, including `Release surface completeness gate`.
- `gh release view vX.Y.Z --repo forge-ci/soldr` is non-draft, with archives
  and `SHA256SUMS.txt`.
- PyPI `soldr X.Y.Z` has 8 wheels. npm `@zackees/soldr` reports `X.Y.Z`.

Report the version, the bump PR URL, the CI run URL, and the release run URL.

Then check `setup-soldr@dev` with the `soldr-dev-channel` skill, and refresh it if
it is out of date.

## 7. Clean up release scratch

Before concluding the release handoff, remove any temporary scratch directories
created during local verification (for example `/tmp/soldr-release-*`,
`/tmp/soldr-archive-smoke-*`, or local extracted release tarballs) and confirm
`git status` is clean on `main` (soldr#4857).
