# AGENTS.md

Canonical agent instructions for `forge-ci/soldr` (`CLAUDE.md` symlinks here, `GEN-044`). Deep architecture lives in [ARCHITECTURE.md](docs/ARCHITECTURE.md), quality standards in [QUALITY_POLICIES.md](docs/QUALITY_POLICIES.md), and durable trap post-mortems in [knowledge/index.md](docs/knowledge/index.md).

Governance, consent tiers (`POL-CONSENT-BOUNDARY`), bad-rule pruning (`BR-1..BR-8`), and time-boxed policies live in [CONSTITUTION.md](docs/CONSTITUTION.md) (Council skill: [soldr-council](.claude/skills/soldr-council/SKILL.md)).

> [!CAUTION]
> **Stop-the-Line / Pipeline-First Rule (#5392, #5412, `GEN-041`/`GEN-042`):**
> Before opening or stacking feature PRs, check `main` CI, merge queue, latest `Auto Release`, and scheduled workflow streaks. When `main` or `Auto Release` is red, **halt feature PRs and fix the pipeline first**. On any 0-line, `cancelled`, or `startup_failure` job, always inspect `/repos/forge-ci/soldr/check-runs/<id>/annotations` before guessing or rerunning. Always **sibling-sweep** every workflow/crate for the same failure class before merging. Never normalize red `main` as "rerun before blaming."

> [!IMPORTANT]
> **Self-Hosting Bootstrap Blast Radius:**
> `soldr` builds `soldr`, and `setup-soldr` distributes the last published release across the entire `forge-ci` fleet. A red `Auto Release` strands every merged fix on `main` while every runner stays on the older release. Fleet-patched `0.9.x+dell.*` binaries are an emergency bridge (`<= 48h`), never steady state.

> [!IMPORTANT]
> **Zero Stringly Values & Typed Workflow Gates ([docs/QUALITY_POLICIES.md](docs/QUALITY_POLICIES.md)):**
> Parse once at the edge; use enums and domain types internally across **Rust** (`TargetTriple`, `EnvKey`, `env_flag`, `SoldrError` variants via `soldr_error_other_ratchet.rs`, Dylint bans), **Python** (`PY-002`, `lint_stringly.py` `STR001`–`STR005`, `src/soldr/_env.py`, `env_flag_boundary.py`), and **GitHub Actions YAML** (`GEN-043` / `EXPR-001`..`004` via `.github/scripts/ci_plan.py`, `release_plan.py`, `cache_budget_plan.py`).

## Repo-Local Skills Index

| Skill | Use when | Path |
|---|---|---|
| `pr-stack-land` | Pushing PRs or stacked rollups into the merge queue; admin-merging CI improvements | [SKILL.md](.claude/skills/pr-stack-land/SKILL.md) |
| `pr-wait-fast` | Waiting on PR checks and failing fast on first red lane | [SKILL.md](.claude/skills/pr-wait-fast/SKILL.md) |
| `soldr-ci-sentinel` | Periodic CI-jam detection, single-owner unjam fixes, and MQ-eviction rebound | [SKILL.md](.claude/skills/soldr-ci-sentinel/SKILL.md) |
| `soldr-release` | Cutting, verifying, or recovering a `soldr` release | [SKILL.md](.claude/skills/soldr-release/SKILL.md) |
| `soldr-dev-channel` | `setup-soldr@dev` is out of date | [SKILL.md](.claude/skills/soldr-dev-channel/SKILL.md) |
| `verify` | Verifying Soldr CLI target lifecycle changes via public CLI | [SKILL.md](.claude/skills/verify/SKILL.md) |
| `cargo-cache-internals` | Auditing Cargo `.global-cache` / `.fingerprint/` / `.d` / Soldr cache parity | [SKILL.md](docs/skills/cargo-cache-internals/SKILL.md) |
| `version-gated-ratchet` | Version-gated policy ratchets (`at_version`) & risky-feature flag GC (`promote_at`); `soldr` pilot for `forge-ci/ci.yml` | [SKILL.md](.claude/skills/version-gated-ratchet/SKILL.md) |

> [!IMPORTANT]
> **CI modes ([docs/CI_MODES.md](docs/CI_MODES.md))** — Ruleset `25877035` requires the merge queue and `CI summary`. PRs and ordinary pushes never build products. Every Soldr merge group runs Linux x64 build and Nextest plus the full Python suite. Use `soldr lint` cross-target Clippy and Dylint with verified `Ci-Proof:` coverage. The `ci-full` PR label is banned. Use `target-replay.yml` for separate target-scoped diagnostics. Platform tests run nightly or through exact-SHA release `workflow_dispatch` (`CI full <sha>`). Read [PERF.md](PERF.md) first for performance work.

## Task-to-Doc Routing

| Working on | Read first |
|---|---|
| Quality gates, zero-stringly, self-improving Dylint loop, `GEN-043` / `GEN-044` | [QUALITY_POLICIES.md](docs/QUALITY_POLICIES.md) |
| Durable traps, post-mortems, and *"why this check exists"* | [knowledge/index.md](docs/knowledge/index.md) |
| Crates, blessed vs legacy `build`, multicall, daemon/broker, concurrency ladder, dev/worktrees, code-smell rule | [ARCHITECTURE.md](docs/ARCHITECTURE.md) |
| CI modes, merge queue, typed planners, scheduled workflows | [CI_MODES.md](docs/CI_MODES.md) · [workflows/README.md](.github/workflows/README.md) |
| Cutting or verifying a release (`ci/release.py`) | [RELEASE.md](RELEASE.md) · [RELEASE_VERIFICATION.md](docs/RELEASE_VERIFICATION.md) |
| Performance benchmarking & `perf-matrix.yml` | [PERF.md](PERF.md) |
| Public CLI contract & `abi3-py310` wheel policy | [API.md](docs/API.md) · [DESIGN.md](DESIGN.md) |
| Cross-compilation, remote builds, daemon stalls, trust, sidecars, tests | [CROSS_COMPILE.md](docs/CROSS_COMPILE.md) · [REMOTE_BUILD.md](docs/REMOTE_BUILD.md) · [DAEMON_TIMEOUTS.md](docs/DAEMON_TIMEOUTS.md) · [TRUST_BOUNDARIES.md](docs/TRUST_BOUNDARIES.md) · [DEBUG_SIDECARS.md](docs/DEBUG_SIDECARS.md) · [CONTRIBUTING_TESTS.md](docs/CONTRIBUTING_TESTS.md) |

## Self-Improving Dylint & Fast-Lint Feedback Loop

- **Escape-to-rule (#5455, #5511):** Before closing any bug that escaped local lint/attestation into CI, review, or prod, run a **Lint & Attestation Escape Post-Mortem** ([docs/QUALITY_POLICIES.md](docs/QUALITY_POLICIES.md)).
- **Polyglot scaling ladder:** (1) Types/enums first (Rust enums/typed tool objects; Python `@dataclass` + `# pyright: strict`) -> (2) Fast Dylint (`dylints/soldr_dylints/`, `~12s` warm) or Python AST lint -> (3) Bidirectional zero-slack & version-gated lifecycle (`version_caps` freeze at `N`/burn-down at `N+1` + `promote_at` feature-flag GC; `soldr` pilot for `forge-ci/ci.yml`, [SKILL.md](.claude/skills/version-gated-ratchet/SKILL.md)) -> (4) `Ci-Proof:` v3 `domains:` / `GATE-022` closure -> (5) `BR-1..BR-8` pruning & `<= 6h` `forge-ci/ci.yml` promotion.
- **Consent ([docs/CONSTITUTION.md](docs/CONSTITUTION.md)):** Tier-1 autonomous for ratchets (freeze-at-`N`, `max_total: 0` retirement, expired `promote_at` flag GC), lints closing an escaped bug class, and attestation gaps; Tier-2 for new repo-wide bans, deferring `at_version`/`promote_at` milestones, or workflow policy changes.

## Build, Lint & Test Commands

```bash
./install  # Dev setup (installs uv if needed)
soldr cargo build -p soldr-cli  # Build CLI binary (always route cargo via soldr)
soldr test  # Prescribed host-validation DAG (Clippy + Nextest + Dylint + doctests)
soldr test -p soldr-cli -- guards  # Scoped Rust guard tests
soldr lint --check --cross-dylint  # Run Rust, Python and CI policy on the host for all declared platforms
./lint  # zccache fp cached soldr lint (default: python --check; pass rust|all for Rust)
uv run --no-project --python 3.13 --with pyzest==0.2.3 --with pyyaml python -m pyzest tests/test_x.py -k name  # Named Python test
./push  # Lint, prooft-attest, push --force-with-lease, open/reuse PR
```

## Hard Universal Invariants

- **Draft-PR-First ([`org:forge-ci` `SOUL.md`](https://github.com/forge-ci/.github/blob/main/SOUL.md)):** as soon as you start coding in a worktree, push an initial WIP commit (`--allow-empty` if before first edit) and open a Draft PR (`gh pr create --draft`); keep it Draft until verified and attested (`./push`), then mark Ready (`gh pr ready`).
- **Bias to progress:** admin-merge locally attested CI improvements; features use the merge queue ([rules](.claude/skills/pr-stack-land/SKILL.md)).
- **All Rust & Python commands go through `soldr` / `uv`:** never run bare `cargo`, `rustc`, `rustfmt`, `clippy-driver`, `python`, `python3`, `pip`, or `pip3` in agent shells (enforced by `.clud/settings.json` and `.claude/hooks/tool_guard.py`).
- **`soldr lint`-only mandate (`forge-ci/ci.yml#775`):** all Rust and Python linting MUST run exclusively through `soldr lint` (no alternative linting strategy); warm SLA `< 120s` (`~12s` target), cached client-side via `zccache fp` (`zccache::fingerprint::TwoLayerCache`).
- **Toolchain & MSRV:** Builds, Clippy and Dylint `6.8.0` share Rust `nightly-2026-11-13` in `rust-toolchain.toml` and `dylints/soldr_dylints/rust-toolchain.toml` (#5935). Keep edition 2021 and **MSRV 1.100** (two-component train matching `[workspace.package].rust-version`, guarded by `crates/soldr-cli/tests/guards/msrv_doc_matches_manifest.rs`). Python `>=3.10`; PyO3 extensions always use `abi3-py310`.
- **One shipped executable (`argv[0]` multicall):** every shipped binary is the same `soldr` image dispatched by `crates/soldr-cli/src/multicall.rs`; never add a shipped `[[bin]]` (`multicall_bin_layout.rs`; 3 non-shipped test/demo/diag exceptions documented in [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)).
- **Two build paths (#1010):** `soldr build --target X` is the blessed catalogue-SDK surface (no legacy env opt-out, #2519); `soldr cargo build --target X` is the verbatim legacy passthrough. MSVC is always the Windows default at runtime.
- **Embedded zccache & daemon safety:** `zccache` is vendored in-process inside `soldr-daemon` (no standalone zccache download/bundling; #1368). Degenerate daemon states fail loudly at 30 s connect deadline (#3815); Soldr never auto-replaces the broker or reaps a busy daemon (#2549, #3377). Open SQLite connections once per owner, never in loops (`ban_sqlite_open_in_loop`, #5148).
- **Concurrency caps are a last resort (#3138):** prefer unit cost reduction -> weighted/exclusive admission (`history_admission.rs`, #4331) -> swap headroom (`setup_ci_swap.sh`) before any step-scoped cap. Measure peak RSS, not cgroup OOM counters.
- **Typed boundaries & ratchets:** env keys live in `EnvKey` (`crates/soldr-core/src/core/env_keys.rs` <-> `docs/env.json` <-> `src/soldr/_env_keys.py`); env flags parse through `env_flag.rs` / `src/soldr/_env.py`; `soldr-platform` confines `cfg(target_os)` to `platform_{win,linux,macos}/` and raw IPC strictly to `.../ipc/`; files stay `<= 1,500` lines (`loc_ratchet.py`, #1966).
- **Workflows & CI limits:** no complex logic inline in YAML (`ci/*.py` or `.github/scripts/*.py` + `GEN-043` typed planners); `timeout-minutes >= 1.5x` slowest green run (#5260); add Lint checks to `ci/local_gate.py`, never ad-hoc steps in `ci.yml`'s `Lint` job.
- **Version lockstep & dispatch-only releases:** bump `Cargo.toml`, `package.json`, and `Cargo.lock` together (`version_lockstep.rs`). Releases run via `ci/release.py` (`CI full <sha>` -> `auto-release.yml`); never mint `vX.Y.Z` tags manually; never pin `soldr==X.Y.Z` in call sites (`test_setup_soldr_version_pins.py`).
- **Tests & timeout triage:** write plain `#[test]` under existing category targets in `crates/soldr-cli/tests/` (`timed_test!` is banned, #2493); every Nextest test runs in a private isolated root (`soldr-nextest-wrapper`, #3516). On a `TIMEOUT`, inspect the named test and check-run annotations — if `main` is also timing out, stop feature work and fix the root cause (Stop-the-Line).
- **Develop on Linux first (#1105):** iterate in the Docker Linux harnesses or `bosn run` (worktrees), lint on the host (`GATE-016`), and file a research issue for conflicting implementations (#2741). See [README.md](README.md) for user-facing overview.

## Serialization

- **Binary transports and persisted-state metadata MUST use Protocol Buffers** (via `prost`, never `bincode` — banned by `clippy.toml` `disallowed_methods = "deny"`, #602/#603). The `.proto` files are the source of truth, checked in `Lint` by `.github/scripts/check_proto_drift.py` (`PAIRS`, #2753/#3649): daemon IPC `crates/soldr-core/src/core/wire.proto` with `crates/soldr-core/src/core/wire_proto.rs`; `soldr save`/`load` manifest `crates/soldr-cache/src/cache_lib/manifest.proto` with `crates/soldr-cache/src/cache_lib/save.rs`; remote-build HTTP wire `crates/soldr-cli-remote/src/wire.proto` with `crates/soldr-cli-remote/src/wire.rs`; and agent host status `crates/soldr-agent/src/status.proto` with `crates/soldr-agent/src/status.rs`.
- **SQLite state rows** (`~/.soldr/state.sqlite3`) store `[0x01][prost body]` BLOBs; human-edited config (`config.toml`, `rust-toolchain.toml`) stays TOML/JSON.
