# Security

## Scope

`soldr` is a binary bootstrap/build tool. Security for this repo is therefore about:

- release integrity
- supply-chain trust boundaries
- workflow and dependency immutability
- user verification of published artifacts

Related documentation:

- [RELEASE.md](./RELEASE.md)
- [docs/RELEASE_VERIFICATION.md](./docs/RELEASE_VERIFICATION.md)
- [docs/RELEASE_GOVERNANCE_CHECKLIST.md](./docs/RELEASE_GOVERNANCE_CHECKLIST.md)
- [docs/TRUST_BOUNDARIES.md](./docs/TRUST_BOUNDARIES.md)

## Current hardening

The repository currently enforces several baseline controls:

- Rust dependencies are locked in `Cargo.lock`.
- `main` is protected by active repository ruleset `25877035`: pull requests
  merge through the **merge queue** and must pass the required `CI summary`
  check (no direct pushes, linear history, no force pushes).
- CI enforces `cargo fmt --check`, Clippy (`-D warnings`), Dylint, Python
  static checks, and workflow gate guards (`GEN-043`).
- No Cargo `git` dependencies are used; dependencies resolve from crates.io
  (or audited vendored `[patch]` trees included in the release sdist).
- Third-party GitHub Actions in repository workflows are pinned to full commit SHAs.
- The e2e bootstrap fixture input is pinned to an exact Git commit in workflow inputs.
- Releases are dispatched explicitly through `.github/workflows/auto-release.yml`
  (driven by `ci/release.py`) and gated on a green exact-SHA `CI full <sha>`
  run (`full_ci_gate` via `release_full_ci_gate.py`).
- PyPI publication uses OIDC Trusted Publishing bound to `forge-ci/soldr`
  `auto-release.yml` in the `pypi` environment; no long-lived PyPI tokens exist
  in the repo.
- Release assets are attested in GitHub Actions before publication.
- Release tags (`vX.Y.Z`) are minted by the workflow's built-in `GITHUB_TOKEN`;
  no standalone release GitHub App or PAT is involved.
- Immutable GitHub Releases are enabled.

These controls reduce drift, but they do not make the full release pipeline hermetic.

`soldr` does not claim hermetic builds, and it does not claim that third-party binaries fetched later by `soldr` are repository-verified just because `soldr` downloaded them unless pinned via `SOLDR_CHECKSUMS_FILE` / `SOLDR_TRUST_MODE=strict`.

## What is pinned

The repo aims to pin security-relevant inputs wherever practical:

- Cargo dependency graph: pinned by `Cargo.lock`
- GitHub Actions: pinned by full commit SHA
- E2E third-party test source: pinned by exact commit SHA
- Rust toolchain action implementation: pinned by full commit SHA

For release integrity, pinning by floating tag or branch is treated as insufficient for third-party workflow code.

## What is still external or mutable

Even with the current pinning, some inputs still come from external systems at build or runtime:

- rustup toolchain downloads during CI/release
- crates.io index and crate downloads unless dependencies are vendored or mirrored
- OS package repositories such as `apt` in musl jobs
- GitHub Releases as the publication surface, even though immutable releases are enabled
- third-party binary artifacts fetched by soldr at runtime

These boundaries are intentional or transitional. They must be documented so users understand what is and is not covered by our own release assurances.

## Versioning and update policy

Security-relevant versioning and pinning should follow these rules:

- Cargo dependency changes must update `Cargo.lock`.
- Workflow action upgrades should be explicit pull requests that update SHAs, not floating major tags.
- Bootstrap fixture inputs should remain pinned to exact commits.
- Release toolchain changes should be explicit and reviewed.

When a pinned dependency, action, or external input is updated, the change should be visible in git history and reviewed like code.

## Release trust model

Current state:

- reviewed version-bump PRs land on `main` through the merge queue under active
  repository ruleset `25877035` (`CI summary` required)
- `.github/workflows/auto-release.yml` is dispatch-only (`workflow_dispatch`)
  and requires a completed exact-SHA `CI full <sha>` run (`full_ci_gate`)
  before building or publishing
- `.github/workflows/auto-release.yml` itself does **not** currently re-run
  lint, unit test, or full CI e2e suites inline; it relies on the exact-SHA
  `full_ci_gate` plus pre-publish artifact smokes and `release_plan.py` staged
  gates
- release tags are minted with the workflow's built-in `GITHUB_TOKEN`; no GitHub App or PAT is involved
- PyPI wheels and the release sdist are uploaded through OIDC Trusted Publishing
  bound to `auto-release.yml` (`pypi` environment); npm publishes `@zackees/soldr`
  in the `release` environment
- release assets are published to immutable GitHub Releases with a generated
  `SHA256SUMS.txt` manifest and `soldr-<tag>-info.json`
- release assets are attested in GitHub Actions prior to publication
- immutable releases and repository rulesets depend on GitHub repository
  configuration outside the git tree (audited by `settings-audit.yml` and
  [docs/RELEASE_GOVERNANCE_CHECKLIST.md](./docs/RELEASE_GOVERNANCE_CHECKLIST.md))
- current user-facing verification guidance is checksum verification plus `gh attestation verify --repo forge-ci/soldr`

Current verification policy:

- checksum verification plus `gh attestation verify` is the official user-facing verification story
- GitHub CLI is the primary documented attestation-verification tool
- offline attestation bundles may be archived, but separate Sigstore tooling is not required for the normal verification path
- SBOM publication is not currently required for the release line
- reproducible-build claims are not currently made for `soldr`
- runtime third-party binary trust is enforced via SHA-256 recording and opt-in
  pinning (`SOLDR_CHECKSUMS_FILE` / `SOLDR_TRUST_MODE=strict`,
  [#42](https://github.com/forge-ci/soldr/issues/42))

## Reporting a security issue

If you discover a vulnerability or supply-chain concern, open a GitHub issue unless the issue is sensitive enough that public disclosure would create immediate risk.

For high-risk undisclosed issues, contact the maintainers privately before opening a public issue.
