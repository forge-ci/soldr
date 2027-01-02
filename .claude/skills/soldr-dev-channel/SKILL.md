---
name: soldr-dev-channel
description: Check whether setup-soldr@dev installs an out-of-date soldr and refresh it - publish a dev-<sha> build of current main, then promote @dev to it. Use after a soldr fix or release lands, before testing a repository against setup-soldr@dev, when a pipeline check is green and @dev is behind, or when asked to build or update @dev.
---

# soldr-dev-channel

`forge-ci/setup-soldr@dev` installs one exact development build of soldr. It
moves only when somebody moves it, so it goes stale after fixes land on `main`.

**Prefer to refresh it.** When you see that `@dev` is out of date and every
condition in step 2 holds, refresh it without asking first, then report it. When
a condition fails, leave `@dev` alone and report that it is stale and why.

## 1. Is it out of date?

```bash
gh api "repos/forge-ci/setup-soldr/contents/src/lib/default-soldr-version.ts?ref=dev" -H "Accept: application/vnd.github.raw"
git fetch origin main
git log --oneline <pinned-sha>..origin/main -- crates dylints Cargo.toml Cargo.lock rust-toolchain.toml
```

`DEFAULT_SOLDR_VERSION` is `dev-<pinned-sha>`. `@dev` is out of date when the
log lists any commit. Changes to docs, tests or workflows alone do not count.

## 2. May you refresh it now?

- **The commit qualifies.** Take the newest `main` commit that is a pull
  request's merge commit and has a green push run of `ci.yml`. It must be newer
  than the pinned commit. `force=true` skips the CI check and is for
  emergencies, so use it only when the user asks.
- **The pipeline is healthy.** `uv run --no-project python ci/pipeline_health.py`
  does not exit 2.
- **Nobody else is doing it.** No development build or `Update dev tag` run is
  in progress, and no session on the agent board has claimed it.
- **You know which setup-soldr ref `@dev` is based on.** See step 4.

A stable release in progress does not block this. Development builds use their
own concurrency group and never touch PyPI, npm, `latest` or a `vX.Y.Z` tag.

```bash
gh run list --repo forge-ci/soldr --branch main --workflow ci.yml --event push --limit 5
gh run list --repo forge-ci/soldr --workflow auto-release.yml --limit 5
gh run list --repo forge-ci/setup-soldr --workflow update-dev-tag.yml --limit 3
```

## 3. Publish the development build

Skip this step if `dev-<sha>` already exists.

```bash
gh release view dev-<sha> --repo forge-ci/soldr
gh workflow run auto-release.yml --repo forge-ci/soldr --ref main -f channel=dev -f candidate_sha=<sha>
```

It publishes Linux GNU archives for x86_64 and aarch64 only. On every other
host `@dev` installs its `STABLE_SOLDR_VERSION` pin, so a green run there says
nothing about a fix on macOS or Windows runners.

If the build fails, read its annotations and report the cause. Do not retry
blindly.

## 4. Promote `@dev`

First check what `@dev` carries besides the version bump:

```bash
gh api "repos/forge-ci/setup-soldr/compare/main...dev" --jq '.commits[].commit.message'
```

One `chore(dev): point @dev channel at soldr ...` commit is normal. Any other
commit comes from a branch that has not merged. Promoting from `main` would
silently drop it, so pass that branch as `base_ref`. If you cannot tell which
branch it is, stop and ask.

```bash
gh workflow run update-dev-tag.yml --repo forge-ci/setup-soldr --ref main -f soldr_dev_version=dev-<sha> -f base_ref=main -f dry_run=false
```

The workflow installs the build, compiles and lints with it, and only then moves
`@dev`. It defaults to `dry_run=true`, which moves nothing. Never move the `dev`
refs by hand, and never move `v0` here: that needs a stable release.

## 5. Verify and report

Repeat the first command in step 1. It must print `dev-<sha>`. Report the old
and new commits, both run URLs, and the base ref you used.
