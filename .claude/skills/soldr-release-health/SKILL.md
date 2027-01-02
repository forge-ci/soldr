---
name: soldr-release-health
description: Diagnose, verify, dry-run, promote, and recover forge-ci/soldr releases using ci/release.py and .github/scripts/release_plan.py while respecting self-hosting blast radius, non-main signing safety, and macos_arm64_runner overrides.
---

# soldr-release-health

Operational reference for release reliability on `forge-ci/soldr`.

## 1. Self-hosting blast radius

`soldr` dogfoods itself as both its PEP 517 build backend (`pyproject.toml`
`requires = ["soldr>=..."]`) and `RUSTC_WRAPPER` across the `forge-ci` fleet.
A broken GitHub Release, PyPI wheel, or npm package does not stay isolated — it
breaks subsequent `soldr` builds and CI bootstrap across downstream repos.

Before touching a release:

```bash
uv run --no-project python ci/pipeline_health.py
```

If `CB-1` (`main` CI) or `CB-3` (`Auto Release` / duplicate open `release attempt`
issues) is red, stop feature work and resolve the release blocker first.

## Pre-Release Short-Circuit Checklist

Before dispatching `CI full` or `auto-release.yml`, confirm all five gates:

1. **PyPI storage headroom (`>= 500 MB` free):**
   ```bash
   uv run --no-project python .github/scripts/pypi_preflight.py --project soldr --min-headroom-bytes 500000000
   ```
   If headroom is tight, run `/pypi-prune` (`~/.claude/skills/pypi-prune/SKILL.md`) BEFORE touching any release.
2. **RustSec advisory audit clean (`soldr cargo audit` / `audit_policy.py`):**
   ```bash
   uv run --no-project python .github/scripts/audit_policy.py --base-ref origin/main
   ```
3. **`main` CI green (`CB-1`):** `ci/pipeline_health.py` reports `CB-1` green.
4. **No competing open `release attempt` issues** (or pass `--supersede` to `ci/release.py start`).
5. **`release_plan.py` & workflow tests green:**
   ```bash
   uv run --no-project --with pytest --with pyyaml python -m pytest tests/test_release_plan.py tests/test_pypi_preflight.py -q
   ```

## Anti-Spin / Step-Back Rule

Never passively watch a `CI full` or `auto-release.yml` run stall in queue for
`> 30-45 min` or retry-loop on flaky failures. Immediately run a parallel
root-cause sweep (`/clud-step-back`), fix the structural bottleneck (routing,
short-circuiting, quota, flake), and only then re-dispatch.

## 2. Drive releases through `ci/release.py`

Do not hand-assemble `gh workflow run` invocations when `ci/release.py` can
compute the exact state transition and maintain the single open control record
(`release attempt vX.Y.Z @ <sha12>`, duplicate-safe since soldr#5397):

```bash
uv run --no-project python ci/release.py status --sha <40-hex-sha>
uv run --no-project python ci/release.py start --sha <40-hex-sha>
```

Re-running `start` is the idempotent resume path. Never create or push `vX.Y.Z`
tags manually — `auto-release.yml` mints them.

## 3. Verify release planner gates locally (`release_plan.py`)

`.github/scripts/release_plan.py` owns the two-stage release plan and gate
decisions (`plan` inside `prepare`, and `gate --stage <stage>` inside the thin
gate jobs). Verify planner logic locally before editing release flows:

```bash
uv run --no-project --with pytest --with pyyaml python -m pytest tests/test_release_plan.py -q
```

## 4. Safe branch `dry_run=true` vs `main` signing (soldr#5396)

- **Branch dry-runs (`dry_run=true` on a non-`main` ref):** `release_plan.py`
  automatically disables Azure Trusted Signing (`should_sign_windows=false`) and
  enables unsigned Windows smoke checks so branch dry-runs do not fail with
  `AADSTS7002131` (federated OIDC subject mismatch).
- **`main` releases and `main` dry-runs:** run full Windows Authenticode signing
  and signature verification.

```bash
gh workflow run auto-release.yml --repo forge-ci/soldr --ref <branch> \
  -f candidate_sha=<40-hex-sha> -f dry_run=true
```

## 5. Hosted macOS ARM64 runner override (soldr#5403)

Default macOS ARM64 smoke runner is `macos-15`. During GitHub-hosted runner
outages, override the label via `ci/release.py --macos-arm64-runner` (or
`macos_arm64_runner` workflow input) without editing YAML:

```bash
uv run --no-project python ci/release.py start --sha <40-hex-sha> \
  --macos-arm64-runner macos-15-large
```

## 6. Promotion, `channel=dev`, and surface recovery

- **Promote verified artifacts without rebuilding:** pass `--promote-run-id <earlier-release-run-id>` to `ci/release.py start` (forwards `-f promote_run_id=<earlier-release-run-id>` for the same `candidate_sha`):
  ```bash
  uv run --no-project python ci/release.py start --sha <40-hex-sha> \
    --promote-run-id <earlier-release-run-id> \
    --macos-arm64-runner macos-15-large
  ```
- **Dev prerelease for fleet pins (`dev-<sha>`):** dispatch with `-f channel=dev` (builds Linux gnu archives only; never updates `latest`, PyPI, or npm). To refresh `setup-soldr@dev` with it, use the `soldr-dev-channel` skill.
- **Partial publish recovery:** re-dispatch the exact same `candidate_sha` + `full_ci_run_id` (`release_detect.py` skips already-complete surfaces).
  - Immutable GitHub Release that is incomplete: never try to republish the same tag — cut a new patch version.
  - PyPI-only failure: pass `-f force_pypi_publish=true` after fixing PyPI-side issues.
  - npm-only recovery for an immutable tag: pass `-f npm_release_ref=vX.Y.Z` along with `candidate_sha` and `full_ci_run_id`.
- **Inspect 0-line or cancelled release jobs first:**

```bash
uv run --no-project python ci/pipeline_health.py --annotations <release-run-id>
```
