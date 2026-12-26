# soldr documentation

External-facing and operational docs grouped by topic. `AGENTS.md` (with
`CLAUDE.md -> AGENTS.md`) is the thin turn-0 entry point (`GEN-044`);
`API.md` is the source-of-truth CLI contract.

## Core Agent & Quality Docs

- [`ARCHITECTURE.md`](ARCHITECTURE.md) — workspace crates, blessed vs legacy
  build paths, multicall layout, daemon/broker/cache lifecycle, concurrency
  admission ladder, and development/test infrastructure.
- [`QUALITY_POLICIES.md`](QUALITY_POLICIES.md) — Stop-the-Line, Self-Hosting
  Blast Radius, Zero-Stringly policy (YAML `GEN-043`, Python `PY-002`/`STR001`–`STR005`,
  Rust `TargetTriple`/`EnvKey`/`SoldrError` ratchet/Dylint), and `GEN-044`.
- [`knowledge/index.md`](knowledge/index.md) — OKF wiki-style knowledge bundle
  of durable traps, precedents, and the checks that enforce them.

## Topic Docs

- `API.md` / `API_BOUNDARY.md` — public soldr CLI contract and the invariants
  that bound it.
- `BUILD_PROFILE_LEVERS.md` — why `-Zshare-generics=y` and `incremental = true`
  are deliberately not set (#1505 audit).
- `CI_CACHE.md` — usage guide for `zackees/setup-soldr@v0` and CI cache policy.
- `CI_MODES.md` — CI mode selection, merge queue, typed workflow planners
  (`ci_plan.py`, `release_plan.py`, `cache_budget_plan.py`), and scheduled jobs.
- `CONTRIBUTING_TESTS.md` — portable and native platform test conventions,
  including how archived tests reach target runners.
- `CROSS_COMPILE.md` — blessed cross-compile recipes and managed SDKs.
- `DAEMON_TIMEOUTS.md` — daemon timeout & stall runbook.
- `DEBUG_SIDECARS.md` — debug-symbol sidecar policy for release archives.
- `LINUX_DARWIN_SWIFT.md` — managed Swift/SDK/compiler-rt provisioning and
  CMake/native Darwin cross-build paths on Linux.
- `NPM_PUBLISHING.md`, `PYPI_TRUSTED_PUBLISHING.md` — release plumbing.
- `RELEASE_*.md` — release governance checklist and verification flow.
- `REMOTE_BUILD.md` — single-worker remote builds (`soldr remote run`).
- `RUSTUP_REPLACEMENT_ANALYSIS.md` — design discussion for the rustup
  replacement path.
- `SETUP_SOLDR_EXPORTER.md` / `SETUP_SOLDR_PUBLIC_ACTION.md` — exporter design
  and the public action contract.
- `TARGET_GC_PROPOSAL.md` — Rust artifact cache / target-dir GC design notes.
- `TRUST_BOUNDARIES.md` — runtime fetch trust-mode semantics.
- `VERDICT_LEDGER.md` — the verdict ledger: checks skip when their exact inputs
  already passed (soldr#3894).
