# Release Guide

This document records the release model `forge-ci/soldr` uses today.

It is written for two audiences:

- the repository owner, who configures the GitHub-side and PyPI-side controls
- a future agent, who needs to understand what the release workflow enforces

## Goal

The release model satisfies these properties:

- the version to release is `workspace.package.version` in `Cargo.toml` on `main`
- a release is an explicit `workflow_dispatch` of `auto-release.yml` naming one
  exact merged commit (`candidate_sha`)
- a successful **full** CI run on that exact SHA (`full_ci_run_id`) is required
  before any release artifact is built
- the matching `vX.Y.Z` tag and GitHub Release are minted by the workflow itself
- wheels and a self-contained source distribution (`soldr-X.Y.Z.tar.gz`) are
  published to PyPI through OIDC Trusted Publishing (soldr#4202)
- no environment approval and no GitHub App credentials are required at release time
- published release assets are immutable, attestable, and verifiable

## Current State

These controls are in place on `forge-ci/soldr`:

- `main` is protected by active repository ruleset `25877035`: pull requests
  enter the **merge queue** and must pass the required `CI summary` check
  before landing on `main` (linear history, no direct pushes, no force pushes)
- immutable GitHub Releases are enabled
- GitHub Actions requires full-SHA pinning for third-party actions
- `.github/workflows/auto-release.yml` is the only release workflow, orchestrated
  through the two-stage typed planner `.github/scripts/release_plan.py`
  (`GEN-043` / `EXPR-001`..`004`, soldr#5404)
- PyPI publication uses OIDC Trusted Publishing bound to `auto-release.yml` in
  the `pypi` environment; npm publication uses the `release` environment

crates.io publication is not part of the current release direction. `soldr` is
released as a hardened binary tool, not as a promised Rust library API surface.
The completeness gate still accounts for it: `release_completeness.py` derives
the publishable crates from the manifests and prints an explicit skip while
every crate is `publish = false`; a crate that drops it joins the gate
(soldr#3343).

Every release also publishes `soldr-<tag>-info.json`: the version, tag,
candidate SHA, target-contract revision, targets, and each artifact's size and
SHA-256 (soldr#3343). The publish job checks the full contract-derived asset set
on the **draft** before making it public, because an immutable release can no
longer gain assets (soldr#2469 4.2).

## Front door: `ci/release.py` (soldr#3343)

`ci/release.py` drives the two dispatches below for one exact merged SHA:

```bash
uv run --no-project python ci/release.py status --sha <40-hex merged SHA>
uv run --no-project python ci/release.py start  --sha <40-hex merged SHA>
```

`start` does one step per run, and re-running it is the resume path:
- It refuses a SHA that isn't on `origin/main`.
- It refuses when `vX.Y.Z` already tags a different commit; a released version is never moved.
- It dispatches full CI when the SHA has no `CI full <sha>` run, and waits while one is running.
- Once that run has succeeded, it dispatches `auto-release.yml` with the SHA and the run's id.

It never bumps a version or creates a tag.

## Two-stage typed planner: `.github/scripts/release_plan.py` (`GEN-043`, soldr#5404)

`auto-release.yml` delegates all multi-branch gating logic to stdlib-only,
unit-tested Python so YAML `if:` gates stay flat (`EXPR-001`..`004`, guarded by
`tests/test_workflow_gate_expressions.py`):

1. **`release_plan.py plan`** (inside `prepare`): emits flat booleans, the
   macOS ARM64 smoke runner override (`#5403`), Windows Authenticode signing
   eligibility (skipping Azure OIDC signing on non-`main` dry-runs to avoid
   `AADSTS7002131`, `#5396`), and an enriched `build_matrix` JSON with
   per-target booleans.
2. **`release_plan.py gate --stage <stage>`** (inside thin `forge-quick` gate
   jobs: `pre-smoke`, `pre-publish`, `after-github`, `after-verify`,
   `after-pypi`, `post-publish`): evaluates `NEEDS_JSON` + `PLAN_JSON` and
   emits single-decision `allow_<job>` outputs so every downstream release job
   reads one flat boolean.

## Dry run (soldr#2469 3.1)

Dispatch `auto-release.yml` with `candidate_sha`, `full_ci_run_id` and
`dry_run=true` to build, smoke and verify the full production matrix on that
exact SHA without writing anything. Every artifact is built, and the macOS,
Windows and darwin smokes and `release_execution_contract` all run (Azure OIDC
Windows signing is automatically skipped on non-`main` dry runs by
`release_plan.py`, `#5396`). No tag, GitHub Release, PyPI upload or npm publish
is made, and the post-publish verifiers are skipped. Use it to canary a
release-workflow change, or a lifted concurrency cap, before a real release.

## Promotion: publish a dry run's exact artifacts (soldr#2469 4.1)

A green dry run for a candidate can be promoted instead of rebuilt. Dispatch
`auto-release.yml` again with the same `candidate_sha` and `full_ci_run_id`,
plus `promote_run_id=<the dry run's id>`:
- `build` is skipped, so nothing is compiled.
- Every artifact download reads from the promoted run.
- `release_promotion_gate.py` first proves that run is this candidate's
  `auto-release.yml` dispatch (its run-name names the SHA), with every
  production build and release-artifact smoke green.

The smokes then run again against those exact artifacts before anything is
published. A promotion combined with `dry_run=true` exercises the whole
promotion path without publishing.

## Dev builds for commit pins (`channel: dev`)

A dev build is not a release. It lets gh-runner pin soldr to one merged main
commit without waiting for a version bump and the full hosted matrix:

```bash
gh workflow run auto-release.yml --repo forge-ci/soldr --ref main -f channel=dev -f candidate_sha=<40-hex main sha>
# emergencies only, when the main-push CI proof is not green yet:
gh workflow run auto-release.yml --repo forge-ci/soldr --ref main -f channel=dev -f candidate_sha=<sha> -f force=true
```

- Gate (`.github/scripts/dev_build_gate.py gate`): the commit is the merge
  commit of a merged PR, is reachable from main, and has a green main-push
  `ci.yml` run. `force` skips only the CI proof. Full CI is not required.
- Build: the Linux gnu targets (x86_64, aarch64) only, on forge-pool through the
  same selector as ci.yml (hosted fallback). The builder is setup-soldr's pinned
  **release** soldr, and the binary is stamped with `SOLDR_BUILD_COMMIT`, so
  `soldr version --json` reports `build_commit`.
- Publish: the prerelease `dev-<sha>` with `soldr-<target>.tar.zst` and
  `.sha256`, in the release archive layout. It is never marked latest and goes
  to neither PyPI nor npm. setup-soldr's `releases/latest` never resolves it.
  Re-publishing identical bytes is a no-op, and different bytes fail.
- Retention: each dev publish keeps the newest 20 `dev-*` prereleases.

## Current Release Model

Since soldr#3346 (2026-09-24) a release is a deliberate two-dispatch act on
one exact commit. Merging a version bump no longer releases anything by
itself: `auto-release.yml` has only a `workflow_dispatch` trigger.

1. A reviewed PR bumps the version in lockstep: `[workspace.package].version`
   in `Cargo.toml`, `"version"` in `package.json`, and the workspace crates in
   `Cargo.lock` (see `AGENTS.md` / `version_lockstep`). The PR merges to `main`
   through the merge queue after `CI summary` passes (ruleset `25877035`).
2. **Full CI on the exact SHA.** Dispatch `CI` on `main` with
   `candidate_sha=<full 40-char merged SHA>` (or run `ci/release.py start`).
   Its run-name becomes `CI full <sha>`, `ci-mode` + `ci_plan.py` check out and
   verify that SHA, and every target in `ci/canonical-targets.json` plus the
   platform smokes run. Both `CI mode` and `Full coverage` must succeed. See
   [docs/CI_MODES.md](./docs/CI_MODES.md).
3. **Release dispatch.** Dispatch `Auto Release` (`auto-release.yml`)
   with `candidate_sha=<same SHA>` and `full_ci_run_id=<that CI run's ID>`.
4. `prepare` (`Detect explicit release candidate`) checks out the candidate,
   runs `release_full_ci_gate.py --verify-candidate` (HEAD == `candidate_sha`,
   ancestor of `origin/main`), runs `release_detect.py` to derive `vX.Y.Z` from
   `Cargo.toml` (requiring `package.json` agreement) and compute per-surface
   flags (`should_publish_github_release`, `should_publish_pypi`,
   `should_publish_npm`, `should_release`), and runs `release_plan.py plan` to
   produce flat gate booleans and the enriched build matrix.
5. `full_ci_gate` (`Verify exact-SHA full CI`) runs
   `release_full_ci_gate.py` against `full_ci_run_id`. The run must be a
   `workflow_dispatch` of `.github/workflows/ci.yml` from `main` in
   `forge-ci/soldr`, titled exactly `CI full <candidate_sha>`, completed
   successfully, with `CI mode` and `Full coverage` both successful. Nothing is
   built otherwise.
6. The `build` matrix (generated from `ci/canonical-targets.json` by
   `release_completeness.py --build-matrix` and enriched by `release_plan.py`)
   produces the platform archives and hardened wheel set, while `build_sdist`
   builds one self-contained source distribution (`soldr-X.Y.Z.tar.gz`,
   enforced at `<= 20 MiB` with all workspace crates and `_vender/` `[patch]`
   directories included) and proves `uv pip install --no-binary soldr` +
   `soldr --version` in a clean Linux venv (`soldr#4202`). Shipping an sdist
   alongside every release keeps old versions installable from source once
   cold-tier platform wheels are pruned for PyPI's 10 GiB storage quota and
   gives unsupported platforms (FreeBSD, riscv64, older glibc) a working
   source fallback. The macOS Intel/ARM64 and Windows smokes, the darwin replay, and
   `release_execution_contract` exercise those exact artifacts before anything
   is published.
7. `publish` uses the built-in `GITHUB_TOKEN` to create the `vX.Y.Z` tag and
   GitHub Release with `SHA256SUMS.txt` and a build provenance attestation.
8. `verify_github_release` checks the published asset set against the target
   contract before any other registry is touched.
9. `publish-pypi` uploads the wheel set and `soldr-X.Y.Z.tar.gz` sdist through
   OIDC Trusted Publishing in the `pypi` environment (after `pypi_preflight.py`
   checks per-file limits, the 20 MiB sdist budget, and project quota);
   `smoke-published-dylint` installs the published wheel on Windows x64;
   `publish-npm` publishes `@zackees/soldr` in the `release` environment.
10. `release-completeness` fails the run if any public surface ended up
    incomplete, so a partial release cannot report green (soldr#2469 step 1.1).

The ordering is `needs:` edges plus `release_plan.py gate` jobs, not
convention: **exact-SHA full CI -> build -> smokes -> GitHub Release ->
verification -> PyPI -> npm -> completeness gate.**

Re-dispatching is safe and is the recovery path. Every surface flag is
recomputed from live state, so a second dispatch for the same SHA only does
what is still missing.

Recovery inputs on the release dispatch:

- `force_pypi_publish` — rebuild and upload wheels for the current version
  even if PyPI lists files (only useful after a PyPI-side deletion/yank).
- `npm_release_ref` — publish only the npm package from a given ref; the
  `prepare` job and every other surface are skipped.

PyPI remains the source of truth for "have we already shipped this".

## Owner Setup

These are the repository-side controls that make the release flow work.

### 1. Protect `main` (ruleset `25877035`)

`main` is governed by active repository ruleset `25877035`:

- pull-request-only updates through the **merge queue**
- required status check: `CI summary`
- linear history enabled, force pushes and deletions blocked

In addition, `auto-release.yml` enforces `full_ci_gate`, refusing to build
unless an explicit `CI full <sha>` run on the exact candidate SHA succeeded.

### 2. Register PyPI Trusted Publisher

Register a GitHub publisher on https://pypi.org/manage/project/soldr/settings/publishing/ as a maintainer of the `soldr` project:

- Owner: `forge-ci`
- Repository: `soldr`
- Workflow filename: `auto-release.yml`
- Environment: `pypi`

### 3. Tag Protection

Tags (`vX.Y.Z`) are minted by `auto-release.yml` using the built-in
`GITHUB_TOKEN`. If `refs/tags/v*.*.*` is protected by a repository ruleset,
the built-in `github-actions` integration must be an allowed bypass actor.
The retired standalone release GitHub App (`RELEASE_APP_ID` /
`RELEASE_APP_PRIVATE_KEY`) is no longer used.

## Future Agent Instructions

Before changing the release workflow:

1. Read this file and [docs/QUALITY_POLICIES.md](./docs/QUALITY_POLICIES.md).
2. Audit live GitHub-side controls (`gh api repos/forge-ci/soldr/rulesets/25877035`,
   `environments`, `actions/permissions`, `immutable-releases`) before trusting
   checked-in docs.
3. Confirm the PyPI Trusted Publisher for `forge-ci/soldr` `auto-release.yml`
   (`pypi` environment) is still registered.
4. Confirm ruleset `25877035` on `main` still enforces the merge queue and
   requires `CI summary`.
5. Confirm tag creation via `GITHUB_TOKEN` is permitted for `auto-release.yml`.
6. Confirm the release stays dispatch-only with `full_ci_gate` and two-stage
   `release_plan.py` gates (`GEN-043`). Do not reintroduce a push trigger or
   remove `full_ci_gate` without explicit owner instruction.

If live GitHub-side or PyPI-side controls drift from the documented flow, stop
and report the drift instead of assuming the release posture is intact.

When preparing a normal release:

1. Pick `X.Y.Z` strictly greater than the latest PyPI `soldr` version, and
   confirm it is absent from PyPI, from npm `@zackees/soldr`, and from
   `git ls-remote --tags origin vX.Y.Z`.
2. Bump `Cargo.toml`, `package.json`, and refresh `Cargo.lock` (a no-op
   `soldr cargo build -p soldr-cli`); `version_lockstep` guards the trio.
3. Merge the bump PR to `main` via the merge queue with `CI summary` green.
   Take the resulting merge commit's full SHA.
4. Drive both dispatches with `uv run --no-project python ci/release.py start --sha <SHA>`,
   or dispatch manually:
   - `gh workflow run ci.yml --repo forge-ci/soldr --ref main -f candidate_sha=<SHA>`
     and wait for `Full coverage` to succeed.
   - `gh workflow run auto-release.yml --repo forge-ci/soldr --ref main -f candidate_sha=<SHA> -f full_ci_run_id=<CI run ID>`.
5. If a lane fails after publication started, fix the cause and re-dispatch
   step 4 for the same SHA; completed surfaces are skipped.

A release dispatch whose version is already fully published sets
`should_release=false` and skips every job. That is expected, not a failure;
a new release needs a new version bump.

## Verification Checklist

After a release:

- the `CI full <sha>` run for the candidate is green with `Full coverage` successful
- the `Auto Release` dispatch reports `should_release=true`, the expected `version=vX.Y.Z`, and a green `Release surface completeness gate`
- npm `@zackees/soldr` reports `X.Y.Z`
- a non-draft GitHub Release exists at `vX.Y.Z` with the platform archives and `SHA256SUMS.txt`
- `https://pypi.org/project/soldr/X.Y.Z/` shows `Uploaded using Trusted Publishing? Yes`
- `gh attestation verify dist/soldr-vX.Y.Z-*-SHA256SUMS.txt --repo forge-ci/soldr` succeeds against a downloaded archive

## Related Documents

- [README.md](./README.md)
- [SECURITY.md](./SECURITY.md)
- [docs/CI_MODES.md](./docs/CI_MODES.md)
- [docs/PYPI_TRUSTED_PUBLISHING.md](./docs/PYPI_TRUSTED_PUBLISHING.md)
- [docs/RELEASE_VERIFICATION.md](./docs/RELEASE_VERIFICATION.md)
- [docs/RELEASE_GOVERNANCE_CHECKLIST.md](./docs/RELEASE_GOVERNANCE_CHECKLIST.md)
- [docs/TRUST_BOUNDARIES.md](./docs/TRUST_BOUNDARIES.md)
