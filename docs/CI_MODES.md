# CI modes

## Compile proof on pull requests and in the merge queue

[The fleet decision](https://github.com/forge-ci/ci.yml/issues/799) reserves product builds for nightly and exact-SHA release validation. Every PR, including a fork or a labeled PR, and every ordinary push skips Linux, macOS and Windows product builds. This includes test binaries, cross-builds, bootstrap executables, wheel packaging, native replay and smoke jobs. CI mode and path classification cannot override the event gate.

For Rust changes, cross-target Clippy and Dylint through `soldr lint` provide compile proof. Trusted `Ci-Proof:` receipts covering the plan satisfy the gate. Missing or invalid proof runs hosted lint with the installed driver. Forks do not inherit writer trust. Lint checks compilation without proving final linking or runtime behavior. Nightly and release jobs verify linking and runtime behavior across platforms.

For a ready, authorized writer PR with an exact lint receipt, target at most 60 seconds from opening to GitHub’s first `added_to_merge_queue` event (#5913). CI mode verifies the receipt and CI summary reports admission. This path runs no hosted lint, builds, packaging or tests. Python tests and packaging are deferred even when their separate proofs are missing.

The merge queue checks PY-002 and PY-003 on changed Python blobs using the base revision’s scanner without baseline allowances. It independently verifies test and packaging proofs against the merge tree and runs the Python job when needed. Unverified and external PRs retain their PR policy scan. Advisory cache accounting runs on main and maintenance events.

### `ci-full` PR Ban Policy

The `ci-full` label is banned on PRs. Neither `ci-test` nor a replay label enables a product build. Use `target-replay.yml` separately for manual target-scoped diagnostics. Only a nightly schedule or a release candidate `workflow_dispatch` with its exact `candidate_sha` runs the product matrix and requires `Full coverage`.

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

Setup Soldr Action smoke is a required full-mode job. It checks out the same
candidate SHA as the target matrix and does not run on ordinary PR or
`merge_group` events. Manual smoke dispatch remains available.

Cache speed and size reports cannot fail a job in CI (soldr#5962). Cook size is
measured weekly by `cook-size-gate.yml`, outside CI. Checks that protect
correctness still block: cache attach steps, version scoping, toolchain-home
leaks and the Windows cache round trip. `tests/test_cache_reports_cannot_block.py`
lists both groups.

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

The summary validates every selected job against the selected commit. A missing current head, stale permission evidence or inadequate coverage fails closed. A full trust check on an external PR still requires hosted validation. Only a scheduled or release event adds the canonical product matrix.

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

Every merge group runs Linux x64 unit, guard and integration tests in a single Nextest invocation on the machine that builds them. Compiler caching stays enabled. The queue runs the tests even when a local verdict exists. A verified writer receipt can satisfy lint. Skipping the Python job also requires matching proof of the Python suite and source distribution check for the exact candidate tree. If those proofs are absent or stale, Python runs alongside Linux. Nightly and release runs retain their full platform coverage.

Cross-compilation tests, native macOS and Windows jobs, wheels, and platform smoke tests stay in the nightly and exact-SHA release cycles.

The single required context is `CI summary`. Besides the tier contract it
lists every job of its own run attempt through the Actions API and fails on any
job that did not conclude `success` or `skipped` (cancelled included). It
fails closed when the job list cannot be read.

## Scheduled workflows

Fourteen workflows run on cron schedules in `.github/workflows/` (full inventory
in [`.github/workflows/README.md`](../.github/workflows/README.md)):

- **Daily / six-hourly:** `cache-budget.yml` (6-hourly cache janitor & budget),
  `ci.yml` (nightly full matrix), `macos-recovery-replay.yml` (nightly Recovery
  replay), `release-watchdog.yml`, `benchmark-stats.yml`,
  `parent-cache-bench.yml`, `perf-matrix.yml`.
- **Weekly (Mondays):** `dylint-cache-acceptance.yml`,
  `dylint-cook-acceptance.yml`, `nextest-cacheability.yml`,
  `settings-audit.yml`, `win-gnu-smoke.yml`, `cook-size-gate.yml`,
  `published-dylint-smoke.yml`.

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
