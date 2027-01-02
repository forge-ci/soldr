# Soldr Quality Policies

Canonical code-quality, pipeline-hygiene, and typed-boundary standards enforced across `forge-ci/soldr`. Every policy here is backed by an automated guard, ratchet, or linter — *"if it can be a check, the check is the rule."*

For turn-0 orientation see [`AGENTS.md`](../AGENTS.md); for durable trap post-mortems see [`docs/knowledge/index.md`](knowledge/index.md).

---

## Soldr lint suite selectors

Use `soldr lint` for the full policy. Name every new suite selector
`--just-<suite>` and its exclusion `--skip-<suite>`. For example,
`soldr lint --just-python` runs Python alone and `soldr lint --skip-python`
keeps the other checks. Rust follows the same rule. Reject conflicting
selectors and test both directions in `lint_cmd_tests.rs`. Keep
`--only <check>` and `--skip <check>` for individual named checks.

## 1. Stop-the-Line & Pipeline-First Policy (#5392, #5412, `GEN-041`/`GEN-042`)

Red `main`, a wedged merge queue, or a red `Auto Release` is **never** background noise.

1. **Pre-flight health check before feature work:** inspect `main` CI, merge-queue status, the latest `Auto Release` run, and recurring scheduled workflows before opening or stacking feature PRs.
2. **Halt feature PRs when the pipeline is red:** when `main` CI or `Auto Release` is red, stop feature work and fix the pipeline first. Never normalize a failing `main` lane as *"rerun before blaming the PR."*
3. **Inspect annotations on silent failures:** on any 0-line, `cancelled`, or `startup_failure` job, read `/repos/forge-ci/soldr/check-runs/<id>/annotations` before speculating or retrying — GitHub Actions puts YAML/expression/concurrency errors in annotations rather than step logs.
4. **Sibling-sweep before merging:** whenever a bug class surfaces (concurrency-group race, YAML expression bug, missing `EnvKey`, SQLite open-in-loop, path-length failure), grep every workflow/crate for sibling occurrences and fix them in the same sweep.
5. **Break flake loops early (`GEN-041`/`GEN-042`):** do not serially rerun slow workflows on expired Signal leases; query recent runs via `ghd`/`gh`, diagnose root cause, prove RED -> GREEN locally, and ship a focused unblocker on routine CI (never apply `ci-full` — it is banned on PRs; use deterministic path/target-scoped routing or `target-replay.yml` for ad-hoc single-target checks).

See [`docs/knowledge/self-hosting-stop-the-line.md`](knowledge/self-hosting-stop-the-line.md).

---

## 2. Self-Hosting Bootstrap Blast Radius

`soldr` builds `soldr`, and `zackees/setup-soldr` distributes the last published `soldr` release across the entire `forge-ci` fleet:

- A broken `Auto Release` pipeline **strands every fix merged to `main`**. Every CI runner in `soldr` and downstream repos continues executing the previous published release until a new release completes end-to-end.
- Fleet-patched builds (`0.9.x+dell.*` on Dell workers) are an **emergency bridge (<= 48 hours)**, never steady state. Every emergency patch must be followed immediately by unblocking `Auto Release` and shipping an immutable release.
- Check live release state (`Cargo.toml`, `package.json`, PyPI `soldr`, npm `@zackees/soldr`, `git ls-remote --tags origin vX.Y.Z`) and drive releases through `ci/release.py` (see [`RELEASE.md`](../RELEASE.md)).

---

## 3. Zero-Stringly Policy (Parse at the Edge, Enums Internally)

Closed-set domains, environment keys, target triples, error categories, and CI job decisions must be **parsed once at the I/O boundary** into typed enums/structs and passed typed everywhere inside. Stringly-typed comparisons invite silent typo drift, partial spelling sets (`"true"` without `"1"`/`"yes"`/`"on"`), and unexhausted branches.

See [`docs/knowledge/zero-stringly-values.md`](knowledge/zero-stringly-values.md).

### 3.1 GitHub Actions YAML (`GEN-043` / `EXPR-001`..`004`, #5404)

Workflow YAML is orchestration-only. Complex decision logic belongs in unit-tested, stdlib-only Python planners that parse GitHub event/needs payloads at the edge and emit flat boolean outputs:

| Rule | Constraint | Enforced by |
|---|---|---|
| `EXPR-001` | `<= 3` logical operators (`&&` / `\|\|`) in any job or step `if:` expression | `tests/test_workflow_gate_expressions.py` |
| `EXPR-002` | Never mix `&&` and `\|\|` in the same `if:` expression | `tests/test_workflow_gate_expressions.py` |
| `EXPR-003` | No unguarded `always()` on a job with `>= 2` `needs:` dependencies | `tests/test_workflow_gate_expressions.py` |
| `EXPR-004` | No duplicated multi-op job `if:` gates within a workflow | `tests/test_workflow_gate_expressions.py` |
| `GEN-043h` | No inline choice `cond && A \|\| B` in `runs-on`, `timeout-minutes`, `strategy`, `env`, `with` or `run` | `soldr lint` (the `ci-lint` commit pinned in `ci.toml`) |

For `GEN-043h`, a planner decides and the YAML reads a field or looks up a table. The `route` job (`forge_route.py`) emits `runner-map`, so a matrix job finds its runner by name:

```yaml
runs-on: ${{ fromJSON(needs.route.outputs.runner-map || '{}')[matrix.runner] || matrix.runner }}
```

A plain default `a || b` is fine. For a conditional CLI flag, pass the raw input and let the script decide. Only a value that no earlier step can compute may keep the choice, with `# ci-lint: allow GEN-043h <reason>` on its line.

Canonical two-stage typed planners:
- `.github/scripts/ci_plan.py` — `ci.yml` mode, docs-only, lint-skip, and E2E lane booleans.
- `.github/scripts/release_plan.py` — `auto-release.yml` `plan` (in `prepare`) and `gate --stage <stage>` (in thin `forge-quick` gate jobs).
- `.github/scripts/cache_budget_plan.py` — `cache-budget.yml` and `ci-pre.yml` single-janitor ownership booleans.

See [`docs/knowledge/two-stage-workflow-gates.md`](knowledge/two-stage-workflow-gates.md).

### 3.2 Python (`PY-002`, `PY-003`, `lint_stringly.py`, `src/soldr/_env.py`)

Applies to all tracked production Python under `src/`, `ci/`, `.github/scripts/`, `.github/actions/`, `tools/`, and `bench/`:

| Policy / Rule | Requirement | Enforced by |
|---|---|---|
| `STR001` | No `==`/`!=`/`in`/`not in` between a tag-like string literal and a non-literal; compare enum members | `.github/scripts/lint_stringly.py` (`ci/python-stringly-baseline.json`) |
| `STR002` | No `str`-annotated closed-set field (`mode`, `kind`, `state`, `status`, `phase`, `tier`, `policy`, `reason`, `outcome`, ...) in dataclasses / NamedTuples / TypedDicts | `.github/scripts/lint_stringly.py` |
| `STR003` | No `.value` / `.name` reads on repo enums (except `EnvKey`) outside edge functions (`main`, `parse_*`, or `# stringly: edge`) | `.github/scripts/lint_stringly.py` |
| `STR004` | No multi-member `Literal["a", "b", ...]` — define an `Enum` | `.github/scripts/lint_stringly.py` |
| `STR005` | No `StrEnum` / `(str, Enum)` — use plain `Enum` so enums never silently compare equal to raw strings | `.github/scripts/lint_stringly.py` |
| `PY-002` | Use dataclasses / typed records, never heterogeneous tuples or non-boundary raw dicts | `ci-lint py lint` (via `ci/local_gate.py`) |
| `PY-003` | No capture-then-wait `subprocess.run(..., capture_output=True)`; use `soldr._process` / `running-process` | `ci-lint py lint` (via `ci/local_gate.py`) |
| `ENV-002` / Typed env | Read/write process env exclusively via `src/soldr/_env.py` + generated `EnvKey` (`src/soldr/_env_keys.py` from `docs/env.json`) | `.github/scripts/env_access_ratchet.py` |
| `NET-001` / Network calls | Make HTTP and TCP client calls through `.github/scripts/network_client.py`, which retries reads, types failures and logs them | `.github/scripts/network_access_lint.py` (zero tolerance; see below) |
| `ATTR-001` / Typed attributes | No attribute access through a string: `getattr`, `setattr`, `delattr`, `hasattr`, `operator.attrgetter`, `object.__setattr__`, `monkeypatch.setattr` / `delattr`, `mock.patch` | `.github/scripts/dynamic_attribute_lint.py` (shrink-only `baselines/dynamic_attribute_baseline.json`; see below) |
| Canonical env flags | Parse boolean env flags via `soldr._env.flag` / `is_off_value` / `foreign_flag`, never hand-rolled truthy sets | `.github/scripts/env_flag_boundary.py` (zero tolerance) |
| Static typing & style (`GEN-004` / `GATE-020` / `PY-004`) | `pyrighter` (default; strict on new planners/scripts), `ruff check` (`I`, `C901 <= 10`, `RUF100`), `ruff format` (auto-fixed locally with `--isort`/`--sort` + `--black`; verify-only under `--check` / `CI`) | `soldr lint` / `./lint` |

#### Raw network calls (`NET-001`, #6007)

- **Banned outside the client:** `urllib.request.urlopen`, `urlretrieve` and `build_opener`; `http.client` connections; `socket.create_connection`; `requests`; `httpx`; and the client's own `open_url`, `open_lan_url` and `SAFE_URL_OPENER`. Aliases, `from` imports and names bound to these functions are followed.
- **Scope:** every tracked Python file except `_vender/` and tests (`tests/` directories, `test_*.py`, `conftest.py`).
- **Exceptions:** `ALLOWED` in the lint names a file, a function, an exact count and a reason. One call more or less fails.
- **One attempt only:** `RetryPolicy` refuses a single attempt without a reason, so use `RetryPolicy.once("why")`.
- **Known gaps, not rules:** `socket.socket`, `asyncio.open_connection`, `aiohttp`, `urllib3`, lookups through `getattr` or `importlib`, a hand-built `OpenerDirector`, and `curl` or `wget` in a subprocess.

See [`docs/knowledge/single-attempt-network-calls.md`](knowledge/single-attempt-network-calls.md).

#### Attribute access through a string (`ATTR-001`, #6017, #6018)

- **Illegal in production code and in tests.** No type checker sees the field, so a renamed field or a typo still runs, and a default turns it into a quiet fallback.
- **Instead:** read or assign a declared field; declare a `Protocol` for an object loaded at run time; choose by name with an enum and `match`. In tests, give the production code a typed parameter with the real dependency as its default, and pass a typed fake.
- **Scope:** every tracked Python file except `_vender/`. Naming a banned function counts, called or not, so an alias hides nothing. `patch.dict`, `setitem`, `setenv` and `Mock` are allowed.
- **Frozen counts only go down.** Each file must match its count exactly. After removing a use, run `uv run --no-project python .github/scripts/dynamic_attribute_lint.py --shrink`. A file's count above the merge base's fails, so a count cannot be raised by hand or moved to another file. Only a file that Git reports as renamed takes its counts along: move them in the JSON file.
- **A split file does not take counts along.** Replace the uses in the part that moves. Git reports a renamed file as new when most of it changed too, so rename first and edit in a later change.
- **At zero,** delete the baseline. The rule then allows nothing.
- **Known gaps, not rules:** `vars(obj)`, `obj.__dict__`, `super().__setattr__`, a `patch` re-exported by another module, and code inside strings.
- **Samples** of good and bad code are in `tests/fixtures/dynamic_attribute_samples.json`. pyrighter is the rule's final home; this lint goes when soldr runs it there (`BR-3`).

### 3.3 Rust (`TargetTriple`, closed-set enums, `EnvKey`, `SoldrError` ratchet, Dylint)

| Policy / Guard | Requirement | Enforced by |
|---|---|---|
| `TargetTriple` | Parse target triples at the edge into `soldr_core::core::TargetTriple` (`crates/soldr-core/src/core/target_triple.rs`) rather than ad-hoc string matching | Code review + crate API |
| `EnvKey` (`GEN-035`) | Every `SOLDR_*`, `ZCCACHE_*`, and foreign env key is an `EnvKey` variant (`crates/soldr-core/src/core/env_keys.rs`), synced to `docs/env.json` | `crates/soldr-cli/tests/guards/env_registry_guard.rs` |
| `env_flag` (#2740) | Canonical boolean env parsing lives only in `crates/soldr-core/src/core/env_flag.rs` | `.github/scripts/env_flag_boundary.py` |
| `SoldrError::Other` ratchet (#5136, #5549) | Use structured `SoldrError` variants; bidirectional per-crate ratchet fails on both growth and stale ceilings (`soldr-core`, `soldr-cli-build`, `soldr-daemon`, `soldr-cache`, `soldr-platform`, `soldr-agent`, `soldr-cli-diagnostics`, `soldr-cli-remote`, `soldr-nextest-wrapper`, `soldr-ui` are pinned at `0`) | `crates/soldr-cli/tests/guards/soldr_error_other_ratchet.rs` |
| Dylint architectural bans | `ban_raw_command_new`, `ban_raw_process_creation`, `ban_raw_pid_signal`, `ban_raw_ipc_transport`, `ban_raw_local_socket_name`, `ban_raw_network_access`, `ban_raw_sync_primitive`, `ban_raw_std_env_consts_cmp`, `ban_raw_target_triple_string_ops`, `ban_stringly_closed_set_struct_field`, `ban_sqlite_open_in_loop`, `ban_swallowed_child_stdio`, `ban_direct_rustc_wrapper_env_mutation`, `ban_direct_state_db_open_in_cli` | `dylints/soldr_dylints/src/` via `soldr test` / `soldr lint` |
| Network boundary (#6008) | HTTP client calls in any crate's production code go through `soldr-fetch`; failures carry a `NetworkFailureKind`, and retry decisions never read a message ([FETCH_NETWORK.md](FETCH_NETWORK.md)) | `ban_raw_network_access` + review |
| Platform cfg boundary | Host `cfg(target_os)` selection stays inside `crates/soldr-platform/src/platform_{win,linux,macos}/`; raw IPC stays inside `.../ipc/` | `.github/scripts/platform_cfg_boundary_ratchet.py` + `ban_raw_ipc_transport` |
| Protobuf schema parity (#2753) | Binary transports and persisted metadata use `prost` matching `.proto` files; `bincode` is denied by Clippy | `.github/scripts/check_proto_drift.py` + `clippy.toml` |
| Per-file LOC & complexity (`RUST-018`) | 1,500-line shrink-only file ratchet; clippy `too_many_lines` (100) and `cognitive_complexity` (25) | `.github/scripts/loc_ratchet.py` + Clippy |

---

## 4. Self-Improving Dylint & Polyglot Fast-Lint Feedback Loop (#5455, #5511)

`soldr` scales in complexity as a polyglot compiler and build orchestrator across Rust (`crates/`), Python (`src/`, `ci/`, `.github/scripts/`), and GitHub Actions YAML. With precompiled nightlies, `OrthogonalBatched` execution (`#5587`), embedded `zccache` adoption (`#5583`), and the zero-dependency Dylint ABI (`ui_harness.rs`, `#5494`), running the full Dylint + static-lint loop is fast (`~12s` warm, `< 120s` hard ceiling). Every bug that slips past local verification is a signal to permanently strengthen our static proofs rather than merely patching one call site.

### 4.0 Unified `soldr lint`-Only Mandate & Client-Side `zccache fp` Caching (`forge-ci/ci.yml#775`)

- **Exclusive lint front door:** **all Rust and Python linting MUST run exclusively through `soldr lint`** (`soldr lint`, `soldr lint rust`, `soldr lint python`, or `./lint`) — **no other linting strategy** (no standalone `ruff`, `pyrighter`, `basedpyright`, `flake8`, `mypy`, `pylint`, `cargo clippy`, `cargo fmt`, or `cargo dylint` invocations in local wrappers or CI workflows).
- **Warm lint SLA:** warm `soldr lint` MUST complete in **`< 120s`** with a **`~12s` target**.
- **Client-side fingerprint caching:** local wrappers (`./lint`) MUST cache clean lint results client-side via **`zccache fp`** (`zccache::fingerprint::TwoLayerCache`, `--cache-type two-layer`, `check` / `mark-success` / `mark-failure`) so unchanged trees short-circuit in milliseconds without re-running linters.

For the post-Wave-2 typed tool manifest qualification evidence bundle feeding `forge-ci/ci.yml#738` and `#5461`, see [`docs/TYPED_TOOLS_PILOT_QUALIFICATION.md`](TYPED_TOOLS_PILOT_QUALIFICATION.md).

#### Full lint attestation across platforms ([#5900](https://github.com/forge-ci/soldr/issues/5900))

By default, a full Rust lint attestation must cover **both Clippy and Dylint**
on the host and every distinct target triple declared in the Soldr manifest.
With no declared triples, the host is the complete platform set. Apply the
repository's configured Dylint libraries and crate target kinds to each
platform. Selecting libraries or binaries does not select a platform.

The former policy allowing cross-target Dylint to be omitted by default is
retired. Clients that still require an explicit switch must use
`soldr lint rust --check --cross-dylint` for this gate. See the
[CLI behavior](API.md#soldr-lint).

Developers may narrow local runs explicitly. A host-only run with declared
cross targets, a subset of platforms, or a missing toolchain cannot satisfy
the full gate. Reuse trusted evidence only when it covers the required tools,
platforms and inputs under the current policy. Run missing checks before
issuing a full attestation. If they cannot run, leave the gate unsatisfied.

### 4.1 Escape-to-Rule Trigger (Mandatory Lint & Attestation Escape Post-Mortem)

Whenever **any** bug escapes local attestation or lint into CI, code review, or production — including during structural refactors (such as `#5511` typed tool objects) or cross-language Rust + Python changes — the agent MUST run a **Lint & Attestation Escape Post-Mortem** before closing the fix:

1. **Fast Dylint (`dylints/soldr_dylints/`):** Could a Rust HIR/AST lint (compiled fast via precompiled nightly + `OrthogonalBatched` + `zccache`, proved via `ui_harness.rs`'s `compiletest_rs` `NeverColor` RED -> GREEN UI tests) have rejected this bug class at `soldr lint` / `./push` time?
2. **Python AST / strict typing:** Could a Python AST/policy rule (`lint_stringly.py`, `env_access_ratchet.py`, `env_flag_boundary.py`), `# pyright: strict` (`pyrighter`), or `ci-lint py lint` have caught it locally?
3. **Compile-time type/enum boundary:** Could parsing once at the edge into an exhaustive Rust enum/newtype/typed command object (`#5511`) or Python frozen `@dataclass` + plain `Enum` have made the invalid state unrepresentable?
4. **Attestation domain-input closure:** Did an unverified file, transitive include, or stale base-SHA shortcut slip past `Ci-Proof:` v3 `domains:` / `GATE-022` / `rust/all/unchanged` (`#5584`)? If so, close the domain digester gap before closing the issue.

### 4.2 Polyglot Compiler Scaling Ladder (Earliest, Fastest Proof First)

Always enforce invariants at the **lowest level** that proves them cleanly at compile or lint time:

| Level | Mechanism | When to use & proof requirement |
|---|---|---|
| **Level 1** | **Type system first** | Default choice. Encode closed sets and tool/command contracts in the type checker: Rust enums, newtypes, and typed tool/command objects (`#5511`, `TargetTriple`, `EnvKey`, structured `SoldrError` variants); Python frozen `@dataclass` + plain `Enum` + `# pyright: strict` (`reportMatchNotExhaustive=error`). |
| **Level 2** | **Fast Dylint / Python AST lint rule** | Architectural or cross-module invariants that types alone cannot express. Add a lint in `dylints/soldr_dylints/` backed by deterministic `compiletest_rs` RED -> GREEN UI fixtures (routed through `dylints/soldr_dylints/src/ui_harness.rs` with `NeverColor`, never `dylint_testing`, per `OKF-009`), or a structured Python AST rule in `.github/scripts/` wired into `ci/local_gate.py`. |
| **Level 3** | **Bidirectional ratchet (zero slack) & version-gated lifecycle** | Incremental burn-down of pre-existing debt and bounded risky-feature rollouts (`soldr` pilot for org-wide `forge-ci/ci.yml` adoption, §4.3). Ratchets fail on **both** regressions and stale high ceilings (`soldr_error_other_ratchet.rs`); version-gated `version_caps` freeze debt at `N` and burn down to `0` at `N+1` / `N+2`; risky-feature `feature_gates` declare `introduced_at` and `promote_at` so CI auto-fails at `promote_at` until promoted/GC'd. Delete zero-debt baselines and expired gates immediately (`BR-6`). |
| **Level 4** | **Attestation scope / domain closure** | Whenever a changed file, script, manifest, or transitive include escapes `Ci-Proof:` v3 `domains:` / `GATE-022` / `rust/all/unchanged`, add it to the domain digester and add a deterministic unit test proving edits invalidate the proof. |
| **Level 5** | **Bad-rule pruning (`BR-1..BR-8`) & `ci.yml` promotion** | Keep full lint latency `< 120s` (target `~12s` warm). Prune noisy (`> 2%` FP), slow, brittle-regex, or dead rules under `BR-1..BR-8`. Promote statically proved, fleet-applicable rules to `forge-ci/ci.yml` with a **`<= 6h` soak cap** (never 14-day runtime soaks) and delete the `soldr`-local duplicate upon graduation (`BR-3`). |

### 4.3 Version-Gated Lifecycle Policies: Policy Ratchets & Feature-Flag GC (`soldr` Pilot -> Org-Wide `forge-ci/ci.yml`)

`forge-ci/soldr` is the **pilot repository** for **Version-Gated Lifecycle Policies**, designed to be encouraged org-wide via `forge-ci/ci.yml` and eventually enforced across `forge-ci` repositories. The mechanism covers **two** release-coupled lifecycles using `[workspace.package].version` in `Cargo.toml` (synced with `package.json` and `Cargo.lock` by `version_lockstep.rs`), parsed into typed `SemVer(major, minor, patch)` — **never** compared lexicographically as strings (`"0.9.100" < "0.9.72"`):

#### A. Policy Ratchets (Freeze at `N`, Burn Down at `N+1` / `N+2`)

When enforcing a new quality policy would otherwise stall an in-flight release `N`:

1. **Freeze at `N` (zero slack, bidirectional):** Record exact per-file/total debt at version `N`. Zero new violations are permitted; stale high ceilings (`actual < baseline`) also fail immediately so slack never accumulates.
2. **Tighten at `N+1` / `N+2`:** Declare `version_caps` in `ci/<name>-baseline.json` (ordered by strictly increasing `SemVer` `at_version`, monotonically non-increasing `max_total`, terminating at `0`, with a tracking `issue` on every entry), evaluated by `.github/scripts/_version_ratchet.py` (`SemVer`, `VersionCap`, `read_workspace_version`, `evaluate_version_caps`) or an equivalent typed Rust guard:
   ```json
   {
     "_comment": "Bidirectional version-gated ratchet (issue #XXXX).",
     "total": 12,
     "files": { "path/to/file.py": 12 },
     "version_caps": [
       { "at_version": "0.9.71", "max_total": 6, "issue": "forge-ci/soldr#XXXX" },
       { "at_version": "0.9.72", "max_total": 0, "issue": "forge-ci/soldr#XXXX" }
     ]
   }
   ```
3. **Retire at `max_total: 0` (`BR-6`):** Once debt hits `0` (early or on the `max_total: 0` bump), delete `ci/<name>-baseline.json` (`BR-6` / `RHA-009`) and flip the guard to a permanent hard ban.

#### B. Risky-Feature Rollout Gates & Automatic Flag GC (`introduced_at` -> `promote_at`)

When shipping a risky feature that needs validation across releases without leaving evergreen feature flags or dead fallback paths in the codebase:

1. **Manifest declaration:** Every version-gated feature flag or temporary fallback MUST declare `introduced_at` (version `N`), `promote_at` (graduation/GC version, e.g., `N+1` or `N+2`), and `issue` in a tracked manifest evaluated by `.github/scripts/_version_ratchet.py` (`FeatureGate`, `evaluate_expired_gates`).
2. **3-phase lifecycle:**
   - **`introduced_at` (`N`):** Risky feature ships behind a version-gated flag or temporary legacy fallback.
   - **Validation window (`N .. promote_at - 1`):** Validated across CI, releases, and real workloads.
   - **Graduation / Automatic GC (`current_version >= promote_at`):** CI/lint **automatically fails** until the gate is either **promoted to always-on un-gated behavior** (deleting the flag, version check, and legacy fallback path) or **removed cleanly** if the experiment failed — AND the completed manifest entry / zero-debt baseline is garbage-collected so dead version checks never accumulate in history.
3. **Anti-evergreen-flag rule (no silent slippage):**
   - Never silently bump `at_version` or `promote_at` forward (or raise `max_total`) just to silence a red version-bump PR. Postponing any milestone requires explicit written justification and **Tier-2 Developer Consent** under [`docs/CONSTITUTION.md`](CONSTITUTION.md) (otherwise a `B-1` Constitutional Hard Ban violation).

Step-by-step Python & Rust implementation recipes and the mandatory RED -> GREEN test checklist live in [`.claude/skills/version-gated-ratchet/SKILL.md`](../.claude/skills/version-gated-ratchet/SKILL.md).

### 4.4 Governance & Consent Alignment

Classify every self-improvement under [`docs/CONSTITUTION.md`](CONSTITUTION.md) §1 (`POL-CONSENT-BOUNDARY`):

- **Tier 1 (autonomous, zero consent prompt):** tightening existing ratchets, adding UI-tested Dylint or Python AST rules (including freeze-at-`N` / burn-down-at-`N+1` version-gated ratchets) that close a live escaped bug class or enforce an already-documented policy, retiring completed `max_total: 0` baselines or promoting/GC-ing expired `promote_at` feature gates (`BR-6`), and closing `Ci-Proof:` v3 domain-input gaps.
- **Tier 2 (developer consent required):** introducing genuinely new repo-wide bans not implied by existing policy, deferring a scheduled `version_caps` `at_version` or `feature_gates` `promote_at` milestone (or raising `max_total`), modifying workflow/trust/ruleset boundaries, or changing shipped defaults.

---

## 5. Decentralized Agent Docs & OKF Knowledge Bundle (`GEN-044`)

Oversized root instruction files silently truncate in agent harnesses (~22 KiB–40 KiB), hiding rules placed past the fold. `forge-ci/ci.yml` `GEN-044` enforces:

- **`GEN-044a` (root budget):** canonical root `AGENTS.md` stays `<= 16,384` bytes and `<= 300` lines.
- **`GEN-044b` (single source):** `CLAUDE.md` symlinks to `AGENTS.md` (or uses a 1-line `@AGENTS.md` include / `<= 10`-line pointer) — never two divergent instruction files.
- **`GEN-044c` (valid links):** all relative links in `AGENTS.md`, `CLAUDE.md`, and `docs/knowledge/**/*.md` resolve to tracked files with zero local machine paths.
- **`GEN-044d` (OKF knowledge bundle):** `docs/knowledge/index.md` is linked from root `AGENTS.md`, every Markdown file in `docs/knowledge/` carries flat YAML frontmatter (`type`, `description`, plus `title` on concept notes, quoting any value containing ` #`), and `index.md` stays synced via `ci-lint agent-docs --fix`.
- **`GEN-044e` (subtree budget):** nested `AGENTS.md` / `CLAUDE.md` files stay `<= 8,192` bytes and `<= 150` lines.

See [`docs/knowledge/decentralized-agent-docs.md`](knowledge/decentralized-agent-docs.md).

---

## 6. Local Verification Commands

```bash
# Full local lint gate (exclusive Rust + Python + CI lint surface, <120s warm SLA, ~12s target)
soldr lint --check
soldr lint --only ci
soldr lint python --check
./lint                      # zccache fp (TwoLayerCache) cached `soldr lint python --check`
./lint rust                 # zccache fp (TwoLayerCache) cached `soldr lint rust --check`

# Fast Python static & guard lanes (mirrors CI Lint)
uv run --no-project --python 3.13 python ci/local_gate.py --lane py-static
uv run --no-project --python 3.13 python ci/local_gate.py --lane guards

# Individual zero-stringly & boundary guards
uv run --no-project python .github/scripts/lint_stringly.py
uv run --no-project python .github/scripts/env_access_ratchet.py
uv run --no-project python .github/scripts/network_access_lint.py
uv run --no-project python .github/scripts/dynamic_attribute_lint.py
uv run --no-project python .github/scripts/env_flag_boundary.py
uv run --no-project python .github/scripts/check_proto_drift.py
uv run --no-project python .github/scripts/platform_cfg_boundary_ratchet.py
uv run --no-project python .github/scripts/loc_ratchet.py

# Workflow gate expression guard (GEN-043 / EXPR-001..004) & doc guards
uv run --no-project --with pytest --with pyyaml python -m pytest \
  tests/test_workflow_gate_expressions.py \
  tests/test_agent_docs_policy.py \
  tests/test_release_gate_docs.py \
  tests/test_proto_drift.py

# Rust guard tests (SoldrError::Other ratchet, MSRV lockstep, EnvKey registry, multicall layout)
soldr test -p soldr-cli -- guards

# Decentralized agent docs & OKF knowledge bundle (GEN-044)
ci-lint agent-docs --repo .            # verify 0 violations, 0 needs_review
ci-lint agent-docs --repo . --fix      # regenerate docs/knowledge/index.md after adding concepts
```
