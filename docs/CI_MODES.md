# CI modes

The `CI` workflow (`.github/workflows/ci.yml`) selects one mode for each event. An ordinary maintainer pull request or `merge_group` entry runs `Lint` and the Linux x64 prescribed host validation (`soldr ci-test`). The Linux host job is not the whole platform matrix.

A PR author without effective `write`, `maintain`, or `admin` permission on
the base repository receives full tests without a label. Permission is queried
anew on each run; unavailable, malformed, stale, or mismatched responses choose
full. Fork origin, association strings, prior contributions, and bot identity
do not grant trust. Label removal cannot downgrade an external author. The
selector reports `author_permission` and `selector_schema=fleet-ci-mode/v1`,
and executes from the trusted base SHA rather than the PR helper. The shared
selector interface and remaining adoption work are described in
[the fleet contract](FLEET_CI_CONTRACT.md). GitHub maps
maintain to the API's write permission; custom role names alone grant nothing.
See [GitHub's permission API](https://docs.github.com/en/rest/collaborators/collaborators#get-repository-permissions-for-a-user).

External PRs must not merge until `Full coverage` proves every required cell
succeeded on their candidate. Live external-PR proof and shared fleet adoption
are tracked in [setup-soldr#523](https://github.com/zackees/setup-soldr/issues/523).
External full runs are reported separately from the trusted routine compute budget.

Add the `ci-test` label to run the extended Linux x64 target E2E cell
(Linux-only; it does not allocate hosted macOS runners). Remove it to
return to minimal coverage on the same PR head SHA. This does not run the
complete platform matrix.

### `ci-full` PR Ban Policy

The `ci-full` PR label is **banned and rejected (fail closed)** on pull
requests. Applying `ci-full` to a PR does not opt into the full matrix;
instead, `ci_mode.py` / `ci_plan.py` fails the PR until the label is removed.
Trusted PRs and `merge_group` entries rely on local/remote proofing
(`./push` / `Ci-Proof:`) plus deterministic path/target-scoped routing
(running `Lint` + Linux x64 `soldr ci-test` and only the target-scoped cells
implicated by changed paths). For ad-hoc single-target verification on a
branch or commit, dispatch `.github/workflows/target-replay.yml`
(`workflow_dispatch`).

Full mode runs every CI target in `ci/canonical-targets.json` and the platform
smoke jobs, including replaying the macOS x64 archive on hosted
`macos-15-intel` and the ARM64 archive on hosted `macos-15`. `Full coverage`
fails when a required job is skipped, failed, cancelled, or missing, and
rejects any supported target with no execution job. Full-matrix and hosted
macOS runner allocations occur only for nightly `schedule` sweeps, `push` to
`main`, untrusted external-author PR validation, or exact-SHA release
`workflow_dispatch` (`candidate_sha`). Trusted PRs and `merge_group` runs
remain Mac-free.

For a release candidate, dispatch `CI` with `candidate_sha` set to its full
40-character commit SHA (normally through `ci/release.py start`). The mode job
checks out and verifies that SHA, then passes it to every checkout and
cross-build caller. A release process must wait for a successful `Full coverage`
result on that same SHA before publication.

The GNU/Linux wheel verification cells canary the release wheel helper with
`soldr wheel --release --target <triple> --locked --strip --target-dir target
--out dist`. Both x64 host and ARM64 cross wheels must pass the manylinux tag
and GLIBC 2.17 byte checks; the host wheel also passes the release installation
smoke test. This validates the release build path without publishing. Wheel
provisioning belongs to Soldr; the helper does not source-build Maturin or use
setup-soldr's `target-wheel-hook` for GNU/Linux. The project's `auditwheel =
"check"` policy remains authoritative, and these steps build wheels only, not
sdists. Native ARM64 musl retains its explicit native builder: the catalogue
compiler is x86_64-hosted and cannot execute on that runner (see
[soldr#3435](https://github.com/forge-ci/soldr/issues/3435)).

The normal `Lint` and `Linux x64` status names remain stable, while `CI summary`
is the single required merge-queue check enforced by ruleset `25877035`. A full
run additionally reports `Full coverage`. The runner-minute budget in
[soldr#3344](https://github.com/forge-ci/soldr/issues/3344) is for all
workflows caused by the event; it needs Actions job-duration measurements and
cannot be inferred from this workflow's job count.

Manual npm recovery is partial publication and requires `candidate_sha` and
`full_ci_run_id` too. A completed main-workflow full run must prove that exact
candidate, and the immutable recovery tag must resolve to the tested SHA before
npm publication. A missing, skipped, failed, or stale full gate refuses recovery.

The cost collector groups direct PR/main runs by SHA and explicit event-wave
anchor, then follows versioned `ci-cost-parent-v1=<run-id>` receipts in chained
workflow run titles. These parent IDs come from GitHub's `workflow_run` payload;
matching SHAs or timestamps alone do not establish attribution. Chained jobs
can finish much later or run a newer default-branch SHA and still belong to the
original event. Missing receipts or pending selected runs refuse a cost report,
so older runs without causal receipts cannot silently count as a complete
whole-event measurement. Direct and chained jobs include every attempt; skipped
jobs consume zero runner time. Run the collector after the expected workflow
graph has completed and review its included/excluded run inventory.

The collector also checks API `total_count` against its paginated inventory and
refuses searches at [GitHub's 1,000-result limit](https://docs.github.com/en/rest/actions/workflow-runs#list-workflow-runs-for-a-repository).
A truncated or changing inventory cannot support a budget claim.

Setup Soldr Action smoke and Cook Size Gate are required full-mode jobs. They
check out the same candidate SHA as the target matrix and no longer run on
ordinary PR or `merge_group` events. Explicit manual smoke dispatches remain
available; full validation seeds their base-branch caches.

The `Full coverage` job emits a `fleet-ci-coverage/v1` JSON artifact for each
run attempt, with the candidate SHA, selected SHA, manifest SHA-256, required
job IDs, outcomes, and failures. Wrong or missing candidate identity refuses
coverage even if every supplied job state says success. Failed coverage reports
remain diagnostic artifacts; they do not authorize publication.

Other fleet repositories can pin and execute the same `ci_full_coverage.py`
helper with `--contract <adapter.json> --expected-sha <candidate>
--selected-sha <selector-output> --report <coverage.json>`, and supply their
GitHub `needs` object in `CI_NEEDS_JSON`. A portable adapter declares
`schema_version: 1`, a nonempty unique `required_jobs` list, and `targets` with
`triple` (an opaque target identity) plus `ci.build_job` and `ci.run_job`. A
declared target without an execution job fails, including documented exceptions.
The adapter replaces Soldr's smoke-job defaults; its complete test inventory
must be reviewed and proven by live runs. Consumer rollout remains under
[soldr#3345](https://github.com/forge-ci/soldr/issues/3345).

`CI summary` is the stable required merge context (ruleset `25877035`) and runs
with `always()` after the selector and required cells. It checks
`ci/summary-contract.json` for minimal, documentation-only, and extended-test
jobs; full mode additionally checks the canonical target contract and
`Full coverage`. Every selected job must finish successfully on the selected
candidate identity. An unresolved/external PR author cannot use a minimal or
test summary, and a dispatch requires full mode. The summary fetches fresh
current PR labels/head and repeats the permission lookup, including failed-job
reruns that reuse earlier selector outputs. A former head, missing current
metadata, or coverage below current labels fails closed, even when the old jobs
passed. Revoked or unresolved write access refuses a minimal/test merge result;
rerun the complete workflow to schedule full validation. Reports retain both
permission observations. The summary uploads an attempt-specific
`fleet-ci-summary/v1` diagnostic report with both contract digests, identity,
permission class, outcomes, and failures.

The `ci-test` label overrides documentation-only host/lint skips on trusted PRs
so the extended Linux tier can execute its declared extra tests (`ci-full` is
banned on PRs and fails closed). Minimal docs-only PRs require the
documentation lint and a successful path-selection decision. Informational
reld probes remain advisory and are not declared merge gates.

Active repository ruleset `25877035` on `forge-ci/soldr` requires pull requests
to land through the **merge queue** with `CI summary` green.

Cache-control jobs check out the reviewed PR base revision, rather than the
candidate's helper/configuration. This prevents a same-repository author whose
write access was revoked from executing PR-authored cache-control code with
the janitor's write token. Fork janitor skips and read-only test tokens remain
in force.

Path classification, full-coverage enforcement, and the merge summary execute
helpers and contracts checked out from the reviewed PR base SHA. Candidate
source is checked out separately for compilation and path diffs. Missing trusted
helpers fail; there is no candidate-policy fallback. A changed coverage contract
must be reviewed and deployed into the trusted policy before it becomes the
mandatory support contract.

## Two-stage typed workflow planners (`GEN-043` / `EXPR-001`..`004`, soldr#5404)

Multi-branch workflow gating logic is never written inline in YAML `if:`
expressions. Every workflow enforces `EXPR-001` (`<= 3` logical ops), `EXPR-002`
(no mixed `&&`/`||`), `EXPR-003` (no unguarded `always()` with `>= 2` `needs:`),
and `EXPR-004` (no duplicated multi-op gates), guarded by
`tests/test_workflow_gate_expressions.py`:

- **`.github/scripts/ci_plan.py`** — runs in `ci.yml`'s `ci-mode` job and emits
  mutually exclusive flat booleans (`skip_lint`, `owner_unattested`,
  `effective_docs_only`, `run_lint_docs`, `run_lint`, `run_lint_full_steps`,
  `run_build_linux_x64`, `run_signed_lint`, `run_full_e2e`, `run_test_tier`).
- **`.github/scripts/release_plan.py`** — runs `plan` in `auto-release.yml`'s
  `prepare` job and `gate --stage <stage>` in thin `forge-quick` gate jobs so
  every downstream release job checks one flat boolean.
- **`.github/scripts/cache_budget_plan.py`** — evaluates event metadata once for
  `cache-budget.yml` and `ci-pre.yml`, preventing `cache-janitor` concurrency
  races (`soldr#5391`).

See [`QUALITY_POLICIES.md`](QUALITY_POLICIES.md) and
[`knowledge/two-stage-workflow-gates.md`](knowledge/two-stage-workflow-gates.md).

## Fast merge queue: deferred full matrix

Trusted `pull_request` and `merge_group` runs select `minimal` (with
deterministic path/target-scoped cells when relevant paths change): `Lint`
plus `Linux x64` (the host `soldr ci-test` suite); applying `ci-full` on a PR
is banned and fails closed. The merge queue (ruleset `25877035`) builds and
merges up to five entries per group. The full matrix — every cross-build and
target-run, wine, wheels, PEP 517 daemon smoke, cook size, setup-soldr smoke,
reld live fetches and `Full coverage` — runs on every push to `main`, nightly
(`schedule`), exact-SHA candidate `workflow_dispatch`, and untrusted
external-author PRs. For ad-hoc single-target validation, dispatch
`target-replay.yml`.

The single required context is `CI summary`. Besides the tier contract it
lists every job of its own run attempt through the Actions API and fails on any
job that did not conclude `success` or `skipped` (cancelled included). It
fails closed when the job list cannot be read.

## Scheduled workflows

Twelve workflows run on cron schedules in `.github/workflows/` (full inventory
in [`.github/workflows/README.md`](../.github/workflows/README.md)):

- **Daily / six-hourly:** `cache-budget.yml` (6-hourly cache janitor & budget),
  `ci.yml` (nightly full matrix), `macos-recovery-replay.yml` (nightly Recovery
  replay), `benchmark-stats.yml`, `parent-cache-bench.yml`, `perf-matrix.yml`.
- **Weekly (Mondays):** `dylint-cache-acceptance.yml`,
  `dylint-cook-acceptance.yml`, `nextest-cacheability.yml`,
  `settings-audit.yml`, `win-gnu-smoke.yml`, `published-dylint-smoke.yml`.

Check scheduled streaks during Stop-the-Line pre-flight (`AGENTS.md`): a
repeating red schedule is an active pipeline defect, not background noise.

## Local gate: proven lane skips

**The `wine` lane may attest by proof (soldr#3704).** When every changed path
(vs `merge-base origin/main`) lies in a workspace crate outside the
path-dependency closure of `ci/wine_lane.py` `CRATES`, the lane prints
`wine lane: SKIPPED (soldr#3704)` and passes: the Wine-tested binaries are
unchanged from the base. Any root file, lockfile, toolchain, script, unknown
path or unreadable diff runs it in full. `cross` is not skipped this way: a
cfg-free edit can still call a cfg-gated API.

**The `tests` lane may narrow by proof (soldr#3731).** When every changed path
is crate source — under `crates/<known crate>/`, but not that crate's
`Cargo.toml` or `tests/` — `ci/workspace_test.py` runs nextest with `-p` for
the reverse-dependency closure of the changed crates plus `soldr-cli` (whose
guards read the whole tree), and prints `tests lane: SELECTED [...] (soldr#3731)`
with the skipped crates. Anything else prints `tests lane: FULL workspace` and
runs everything. The graph and change set are one implementation,
`ci/crate_graph.py`, shared with the `wine` lane.

## Local workflow parity: the real PR job under bosn -> act2 (soldr#3557)

The local gate's lanes are fast custom tasks. When a change needs proof that the
*actual* `ci.yml` Linux PR job passes — its setup-soldr bootstrap, cache
foundations, guarded Cargo route and `soldr ci-test` DAG — replay the job
through the published bosn -> pinned act2 engine:

```bash
bosn ci run --workflow .github/workflows/ci.yml --job build-linux-x64 --trigger pr --wait
bosn ci report <run>          # first failing step with its log tail
```

Measured on 2026-10-12 (bosn 0.1.21, act `0.2.89-act2.15`, 4 jobs, tree
`6707c250`): cold run 26.8 min, identical-tree warm run 19.8 min, all jobs green.
The run conclusion is `incomplete`, not `success`, because `publish-npm` needs
an OIDC issuer and is reported `remote_only` (GATE-012). That is several times
the gate's own `tests` lane, so the replay is an on-demand parity check, not a
gate lane.

### Cross-target Clippy batching

On Linux, the push lint gate runs cross-target Clippy for the GNU and musl
catalogue targets in one Cargo invocation. The implicit host Clippy and each
target's nightly Dylint still run separately. The logical gate names are
unchanged, and a failed batch leaves every member unproven.

Darwin uses architecture-specific Apple SDK roots. Windows MSVC uses
architecture-specific Xwin roots and a clang shim on PATH, and Windows GNU
uses its own MinGW compiler directory. Each of these targets gets its own
Clippy invocation. A direct multi-target Clippy request also uses separate
processes when the targets need incompatible SDK environments or when global
Rust flags would override the target-specific flags.
