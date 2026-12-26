# Release Governance Checklist

This checklist covers the GitHub-side controls that matter for `forge-ci/soldr` releases but do not live entirely in the git tree.

Use it when auditing repository settings after infrastructure changes and periodically alongside `.github/workflows/settings-audit.yml`.

## Why This Exists

The repository contains a validated, dispatch-only release workflow (`.github/workflows/auto-release.yml`) driven by `ci/release.py` and gated by `.github/scripts/release_plan.py` and `.github/scripts/release_full_ci_gate.py`. However, several critical controls live in GitHub repository settings rather than committed files. If those settings drift, operational posture weakens even while workflows remain green.

## Current Release-Governance Posture

- **`main` protection (ruleset `25877035`):** pull-request-only updates through the GitHub **merge queue** with required status check `CI summary`, linear history, and blocked force pushes / deletions.
- **Exact-SHA release gate:** `auto-release.yml` is `workflow_dispatch`-only and requires a completed `CI full <candidate_sha>` run (`full_ci_gate` via `release_full_ci_gate.py`) before building or publishing.
- **Two-stage typed release gates (`GEN-043`):** `.github/scripts/release_plan.py` computes flat boolean decisions in `prepare` and `forge-quick` gate jobs (`pre-smoke`, `pre-publish`, `after-github`, `after-verify`, `after-pypi`, `post-publish`).
- **Tag minting via `GITHUB_TOKEN`:** `auto-release.yml` mints `vX.Y.Z` tags using the workflow's built-in `GITHUB_TOKEN`. The legacy standalone release GitHub App (`RELEASE_APP_ID` / `RELEASE_APP_PRIVATE_KEY`) is retired.
- **Publication environments:** `publish-pypi` targets the `pypi` environment (OIDC Trusted Publishing bound to `forge-ci/soldr` `auto-release.yml`); `publish-npm` targets the `release` environment (for `@zackees/soldr`). Neither requires manual click-through approval.
- **Immutable GitHub Releases:** enabled at the repository level; `publish` verifies the complete contract-derived asset set on the draft release before publishing.
- **Full-SHA action pinning:** GitHub Actions policy enforces full commit SHA pinning for third-party actions.

## Audit Steps

Run these read-only checks against `forge-ci/soldr` (or inspect the weekly `settings-audit.yml` workflow):

```bash
gh api repos/forge-ci/soldr/rulesets
gh api repos/forge-ci/soldr/rulesets/25877035
gh api repos/forge-ci/soldr/environments
gh api repos/forge-ci/soldr/actions/permissions
gh api repos/forge-ci/soldr/immutable-releases
gh api repos/forge-ci/soldr/releases?per_page=5
```

### 1. Check `main` Ruleset (`25877035`) & Merge Queue

```bash
gh api repos/forge-ci/soldr/rulesets/25877035
```

Confirm:
- ruleset is `active` and targets `main`
- pull requests and the **merge queue** are required
- required status check includes `CI summary`
- force pushes and branch deletions are blocked, and linear history is enabled

### 2. Check Publication Environments (`pypi` and `release`)

```bash
gh api repos/forge-ci/soldr/environments
```

Confirm:
- `pypi` exists and matches the PyPI Trusted Publisher registration on `https://pypi.org/manage/project/soldr/settings/publishing/` (`forge-ci/soldr`, `auto-release.yml`, environment `pypi`)
- `release` exists for `publish-npm` (`@zackees/soldr`)
- `auto-release.yml` job environments match (`tests/test_release_gate_docs.py` pins this in CI)

### 3. Check Tag Rulesets (If Present)

```bash
gh api repos/forge-ci/soldr/rulesets
```

If any ruleset targets `refs/tags/v*.*.*`, confirm that `github-actions` is permitted to mint `vX.Y.Z` tags via `GITHUB_TOKEN` (no retired GitHub App bypass or PAT workaround).

### 4. Check GitHub Actions Policy

```bash
gh api repos/forge-ci/soldr/actions/permissions
```

Confirm:
- `enabled: true`
- `sha_pinning_required: true`

### 5. Check Published Releases & Immutable Releases

```bash
gh api repos/forge-ci/soldr/immutable-releases
gh api repos/forge-ci/soldr/releases?per_page=5
```

Confirm:
- `enabled: true` for immutable releases
- every published release contains all contract targets, `SHA256SUMS.txt`, and `soldr-<tag>-info.json`

## Operational Rule

If any setting above drifts from the documented posture, stop and report the drift before cutting a release — never treat a green workflow run as proof that GitHub-side settings are intact.

## Related Documents

- [../RELEASE.md](../RELEASE.md)
- [../SECURITY.md](../SECURITY.md)
- [RELEASE_VERIFICATION.md](./RELEASE_VERIFICATION.md)
- [TRUST_BOUNDARIES.md](./TRUST_BOUNDARIES.md)
- [CI_MODES.md](./CI_MODES.md)
