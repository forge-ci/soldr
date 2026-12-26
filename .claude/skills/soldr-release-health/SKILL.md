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
outages, override the label via `macos_arm64_runner` without editing YAML:

```bash
gh workflow run auto-release.yml --repo forge-ci/soldr --ref main \
  -f candidate_sha=<40-hex-sha> -f full_ci_run_id=<ci-run-id> \
  -f macos_arm64_runner=macos-15-large
```

## 6. Promotion, `channel=dev`, and surface recovery

- **Promote verified artifacts without rebuilding:** pass `-f promote_run_id=<earlier-release-run-id>` for the same `candidate_sha`.
- **Dev prerelease for fleet pins (`dev-<sha>`):** dispatch with `-f channel=dev` (builds Linux gnu archives only; never updates `latest`, PyPI, or npm).
- **Partial publish recovery:** re-dispatch the exact same `candidate_sha` + `full_ci_run_id` (`release_detect.py` skips already-complete surfaces).
  - Immutable GitHub Release that is incomplete: never try to republish the same tag — cut a new patch version.
  - PyPI-only failure: pass `-f force_pypi_publish=true` after fixing PyPI-side issues.
  - npm-only recovery for an immutable tag: pass `-f npm_release_ref=vX.Y.Z` along with `candidate_sha` and `full_ci_run_id`.
- **Inspect 0-line or cancelled release jobs first:**

```bash
uv run --no-project python ci/pipeline_health.py --annotations <release-run-id>
```
