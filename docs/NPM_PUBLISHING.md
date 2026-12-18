# npm Publishing

This repository publishes `soldr` to npm as a thin JavaScript wrapper around the
official GitHub Release binaries. The npm package does not build Rust from
source during install.

## Package Shape

- package name: `@zackees/soldr`
- executable: `soldr`
- install step: downloads the matching GitHub Release archive for the current
  OS/architecture
- verification: checks the downloaded archive against
  `soldr-vX.Y.Z-SHA256SUMS.txt` before installing the binary
- linux fallback: on Linux the installer tries the sibling libc artifact when
  the selected one fails (see 'Linux libc Selection And Sibling Fallback'
  below)
- binary sharing: npm installs the same GitHub Release binary that the release
  workflow attests, and PyPI wheels are built from that same per-platform target
  binary before publication

Supported npm install targets match the release workflow:

- `x86_64-unknown-linux-gnu`
- `aarch64-unknown-linux-gnu`
- `x86_64-unknown-linux-musl`
- `aarch64-unknown-linux-musl`
- `x86_64-apple-darwin`
- `aarch64-apple-darwin`
- `x86_64-pc-windows-msvc`
- `aarch64-pc-windows-msvc`

## Linux libc Selection And Sibling Fallback

The npm postinstall picks the Linux artifact with `detectLibc()` in
`scripts/install.js`. Selection runs in this order:

1. If a musl loader is present in `/lib` (`ld-musl-*.so.1`), the SYSTEM is
   musl, and that outranks whatever Node itself was linked against.
2. Otherwise, Node's reported runtime glibc version picks `-gnu` only at or
   above `MIN_GLIBC_FOR_GNU`.
3. Anything unknown falls back to musl, which is verified statically linked
   before staging and therefore also runs correctly on glibc hosts.

`MIN_GLIBC_FOR_GNU` is currently `2.39`. It is kept in lockstep with the
`--max-glibc` ceiling that `auto-release.yml` passes to the bundled-archive
check (`verify_release_bundle.py --check glibc-baseline`) by an assertion in
`scripts/test-npm-package.js`. It tracks the archive rather than soldr's own
binary: `soldr` and `soldr-daemon` already need only glibc 2.17, but the
bundled prebuilt `crgx` and `cargo-chef` still need 2.39. When those are
rebuilt against 2.17 and the bundle ceiling drops, the installer constant
follows it down.

soldr#1060 adds a sibling-libc retry on top of that selection. The installer
builds an ordered candidate list, and if the selected artifact fails for any
reason -- a missing asset or HTTP error, a checksum mismatch, an extraction
failure, or a bundled binary missing from the archive -- it retries the
sibling libc artifact for the same architecture (musl instead of gnu, or gnu
instead of musl) and logs which candidate it fell back to and why. The rule
is "retry the other libc", not "always retry gnu", because the selection
above already prefers gnu once the host glibc is new enough.

Non-Linux platforms are single-candidate: macOS and Windows have no sibling
libc, so a failure there is reported rather than silently substituted with a
different triple.

Either way the log identifies the outcome. On a successful fallback it names
the triple that failed, the reason, and the triple that was installed
instead. When every candidate fails, the installer raises a single error
listing each triple it tried alongside that candidate's own failure reason,
so no attempt's error is swallowed on the way to the final one.

The ordering helper (`platformCandidates`) resolves its preferred artifact by
calling `platformTarget`, so there is exactly one implementation of "which
artifact does this host want?" -- including its unsupported-platform error.
The sibling is then derived from the resolved triple rather than re-read from
the libc argument.

`SOLDR_NPM_SKIP_DOWNLOAD=1`, documented below, still short-circuits before
any candidate is attempted.

Intel macOS archives and wheels are cross-built on Linux through the blessed
Apple SDK path, then architecture-checked and smoke-tested inside a
[zackees/docker-mac-x64](https://github.com/zackees/docker-mac-x64) macOS
Recovery guest hosted on an `ubuntu-24.04` runner (soldr#3076 -- no GitHub
Actions job may run on a `macos-*` runner) before GitHub Release, PyPI, or
npm publication. Only the archive's binaries are executed there (Recovery has
no Python); the wheel keeps a Linux-side METADATA-version check. Apple
Silicon (`aarch64-apple-darwin`) artifacts are cross-built the same way but
are not smoke-tested anywhere in CI until soldr#3071 re-enables execution
before release.

## Owner Setup

Before automated npm publication can work, configure npm Trusted Publishing for
the package. The package has already been created manually, so it can now be
connected to GitHub Actions OIDC.

1. Open the npm package settings for `@zackees/soldr`.
2. In the package publishing settings, add this GitHub trusted publisher:
   - repository owner: `forge-ci`
   - repository name: `soldr`
   - workflow filename: `auto-release.yml`
   - environment: `release`
3. Check package repository metadata against the publishing repository.
   The immutable v0.9.52 source and its package test still name
   `git+https://github.com/zackees/soldr.git`. If npm rejects that metadata
   after the owner migration, record the error: a workflow filename fix
   cannot change the immutable tag. Update the URL and its assertion for
   future versions rather than rewriting the released tag.
4. Optionally set the package to require 2FA and disallow tokens after the
   trusted publisher is configured.

The workflow publishes through the shared `forge-ci/ci.yml/actions/npm-publish`
action (REL-013, forge-ci/ci.yml `docs/policy-general.md`), pinned by SHA:

- `.github/workflows/auto-release.yml`
- job: `publish-npm`
- environment: `release`
- permissions: `id-token: write`, `contents: read`
- runner: literal GitHub-hosted `ubuntu-24.04` (provenance requires it)
- Node: `24` and npm CLI `11.12.1`, set up by the action
- idempotency: the action skips `npm publish` when the exact package version is
  already published, and afterwards polls the registry until it is served

Do not add `NODE_AUTH_TOKEN` for this job. npm exchanges the GitHub OIDC token
for publish credentials when the trusted publisher configuration matches.

### Filename and repository identity recovery

The workflow filename is load-bearing: npm and PyPI trusted publishers both
bind the exact owner, repository, workflow filename and environment. The fleet
canonical filename is `auto-release.yml` (owner decision, 2026-11-08). The npm
0.9.41 provenance records the older `zackees/soldr` +
`.github/workflows/release-auto.yml` identity, and
[run 42399456133](https://github.com/forge-ci/soldr/actions/runs/42399456133/job/128508894480)
failed with `E404` on the registry PUT for `@zackees/soldr@0.9.52` because the
npm publisher had not been migrated.

In npm's package Settings -> Trusted publishing, configure GitHub Actions owner
`forge-ci`, repository `soldr`, workflow `auto-release.yml`, environment
`release`. PyPI's publisher is owner `forge-ci`, repository `soldr`, workflow
`auto-release.yml`, environment `pypi`. Rename the workflow only after both
registries are reconfigured.

Recover only the existing immutable release, preserving exact-SHA full CI:

```bash
gh workflow run auto-release.yml --repo forge-ci/soldr \
  --ref main \
  -f npm_release_ref=v0.9.52 \
  -f candidate_sha=d5811ba9827c14b4f81a4888bf90009d26263c6e \
  -f full_ci_run_id=42394371171
curl -s https://registry.npmjs.org/@zackees%2fsoldr | jq -r '."dist-tags".latest'
```

A successful dispatch is not proof of publication: verify `versions["0.9.52"]`
in the registry and run `release_completeness.py --version 0.9.52`. Do not waive
the completeness gate or change an existing run's conclusion.

## Release Order

The npm package version must match `Cargo.toml`. The release workflow publishes
npm only after the GitHub Release job succeeds, because the npm postinstall
script downloads artifacts from that release.

For manual validation before publishing:

```bash
node scripts/test-npm-package.js
npm pack --dry-run
```

To test the install script without downloading a release artifact:

```bash
SOLDR_NPM_SKIP_DOWNLOAD=1 npm install
```

Do not publish an npm version until the matching GitHub Release has these files:

- `soldr-vX.Y.Z-x86_64-unknown-linux-gnu.tar.zst`
- `soldr-vX.Y.Z-aarch64-unknown-linux-gnu.tar.zst`
- `soldr-vX.Y.Z-x86_64-unknown-linux-musl.tar.zst`
- `soldr-vX.Y.Z-aarch64-unknown-linux-musl.tar.zst`
- `soldr-vX.Y.Z-x86_64-apple-darwin.tar.zst`
- `soldr-vX.Y.Z-aarch64-apple-darwin.tar.zst`
- `soldr-vX.Y.Z-x86_64-pc-windows-msvc.tar.zst`
- `soldr-vX.Y.Z-aarch64-pc-windows-msvc.tar.zst`
- `soldr-vX.Y.Z-SHA256SUMS.txt`

Each archive is a `.tar.zst` at zstd compression level 19 and bundles
soldr, soldr-daemon, crgx, cargo-chef, and a `manifest.json` at
the archive root. Windows archives also include soldr's matching PDB
sidecar:

- `soldr` (or `soldr.exe`) — the soldr CLI itself.
- `soldr-daemon` (or `soldr-daemon.exe`) — soldr-owned daemon for the
  embedded cache service.
- Toolchain, clang, and `zccache-soldr` shim names are hardlinks/copies
  of `soldr` created at install time; they are not archive entries.
- `soldr.pdb` or `soldr_cli.pdb` - Windows-only soldr debug symbols
  recorded under `soldr.debug_info` in `manifest.json`.
- `crgx` (or `crgx.exe`) - the matching-target crgx binary.
- `cargo-chef` (or `cargo-chef.exe`) - the pinned cargo-chef binary used
  by `soldr cook`.
- `manifest.json` - schema_version 4 descriptor with soldr / embedded
  zccache / crgx / cargo-chef versions, target triples, soldr
  debug-info sidecars, per-file sha256s, archive format, and explicit
  build/execution provenance for the archive and wheel. `not-executed` is a
  literal absence of runtime coverage; it must never be read as a successful
  cross-build smoke.
  The expected archive layout is versioned in
  `contracts/zccache-runtime.v1.json`.

The npm install wrapper validates `manifest.json`, unpacks the release binaries
plus any soldr debug-info sidecars into `bin/native/`, and `bin/soldr.js`
exports `SOLDR_CRGX_LOCAL_DIR` and `SOLDR_CARGO_CHEF_LOCAL_DIR` to that dir
before spawning soldr, so the bundled tools are picked up automatically.
