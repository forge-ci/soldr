# Soldr Architecture & Operational Reference

Deep architectural details, subsystem invariants, concurrency admission rules, and development workflows extracted from root [`AGENTS.md`](../AGENTS.md) under `GEN-044`. For turn-0 hard rules (Stop-the-Line, Self-Hosting Blast Radius, Zero-Stringly, and Skills Index), always read [`AGENTS.md`](../AGENTS.md) and [`QUALITY_POLICIES.md`](QUALITY_POLICIES.md) first.

## What is soldr

A Rust command suite whose main multicall binary has two user-facing jobs:

1. **Tool fetcher** — download and run pre-built Rust tool binaries (like npx/crgx).
2. **Compilation cache** — sit in the `RUSTC_WRAPPER` slot, hash rustc inputs, and cache artifacts (like sccache). When no explicit wrapper override is set, `RUSTC_WRAPPER` points at a compiler-named Soldr shim that sends work to the zccache service embedded in the `soldr-daemon` sidecar.

Mode is detected automatically from `argv[1]`: path-to-rustc -> cache mode, built-in command -> dispatch, anything else -> tool fetch.

**soldr wraps rustc, NOT cargo.** Cargo owns build orchestration; soldr owns per-unit caching. See [`DESIGN.md`](../DESIGN.md) ("Why no `soldr build`") for rationale. As of #685 (phase 2 of #682), bare cargo verbs (`soldr clippy`, `soldr check`, etc.) are accepted as **dispatch shorthand** for `soldr cargo <verb>` — they route through `Commands::Cargo` and do not become soldr-native verbs. `build`, `install`, and `test` are promoted soldr-native surfaces (`soldr cargo test` remains the explicit passthrough escape hatch).

## Remote builds run on one worker

Assign each whole build or attestation to one worker through [`soldr remote run`](REMOTE_BUILD.md). Keep the workspace, pinned toolchain, generated files, Cargo target tree, and compiler cache on that worker. Use the E640's CPU and RAM for Cargo's parallel work. On Btrfs, use reflinks to give sessions writable copies of warm state. Return logs, attestations, and requested artifacts to the client. Use additional machines for independent builds.

The `soldr dist` per-compiler distribution experiment was retired: a single Rust or native invocation can read build-script outputs, proc-macro-opened files, headers, libraries, linker scripts, and sysroot files, so staging inputs and transferring outputs erases parallelism gains. Keep per-compiler distribution out of the build and attestation workflow.

## Two build paths — blessed vs legacy (soldr#1010)

`soldr build --target <triple>` is the **blessed-default surface**; `soldr cargo build --target <triple>` is the **explicit legacy passthrough**. Both invoke cargo under the hood; the split is a surface contract, not an implementation contract.

| Verb | Surface intent | Underlying mechanism | Evolution (soldr#1010) |
|---|---|---|---|
| **`soldr build --target X`** | **blessed default** | Invokes cargo after preparing catalogue-driven sysroots, compiler/linker env, and shims for supported targets. | Resolves required libs/headers from the soldr-toolchain catalogue (redirect manifest `https://forge-ci.github.io/soldr-redirect.v1.json`, then built-ins `https://forge-ci.github.io/soldr-toolchain` and `https://zackees.github.io/soldr-toolchain` with failover; see `crates/soldr-fetch/src/fetch/toolchain_origin.rs`), materializes under `~/.soldr/sdk/<triple>/`, exports env vars, and ships required compiler/linker shims so supported cross-compiles do not invoke legacy `cargo xwin` or `cargo zigbuild`. GNU Linux currently uses managed Zig via soldr-generated wrappers (Zig-free tracked by #2220). Zero-auth, zero-API-quota, pre-compressed `tar.zst`. |
| **`soldr cargo build --target X`** | **explicit legacy** | Passes through the cargo front door and preserves explicit subcommands such as `cargo xwin build` or `cargo zigbuild`. | Documented fallback when callers want the historical path or when blessed misses an asset. **There is no env-var opt-out on the blessed surface**: `SOLDR_USE_LEGACY_XWIN` / `SOLDR_USE_LEGACY_ZIGBUILD` were removed in soldr#2519 because they routed around the pinned, sha256-verified SDK. `soldr build` either prepares the blessed toolchain or fails. |

Friendly target aliases (`win-x64`, `mac-arm64`, etc.) are accepted by both verbs and resolve identically.

## Subprocess lifetimes

Run one-shot maintenance and host probes through `platform::wait::output_for` for captured output or `core::command_output_with_timeout*` when progress reporting is needed, always with an explicit deadline. These paths use an isolated process group on Unix for timeout cleanup and bind the direct child to its spawning thread on Linux. Keep one-shot tools in that group, and `exec` the final tool when a launcher only selects it.

Use the daemon launch API for services that intentionally outlive the caller. Reserve systemd integration for those services when the existing daemon launcher needs it. Maintenance commands must remain invocation-owned.

## Workspace crate architecture

Internal workspace split (#1490) uses `publish = false` internal crates with `soldr-cli` as the facade + `[[bin]]` crate (`soldr` publishes no crates to crates.io):

- **`crates/soldr-core`** — foundation crate: shared types, config (`~/.soldr/config.toml`), `TargetTriple` resolution (MSVC default on Windows at runtime), error types, daemon wire schema (`core::wire`), `EnvKey` (`core::env_keys`), `env_flag`, Windows Defender exclusion plumbing (`defender`), `cargo_args`, and `self_relocate`. No I/O beyond config files. Re-exported at `soldr_cli::core`, `soldr_cli::defender`, etc.
- **`crates/soldr-platform`** — OS-specific host selection (`platform_{win,linux,macos}/`) and raw IPC transport (`platform_{win,linux,macos}/ipc/`).
- **`crates/soldr-fetch`** — binary resolution (re-exported as `soldr_cli::fetch`; `build.rs` + `embed/` live here):
  - `known_tools` — registry of ecosystem tools with explicit GitHub `(owner, repo)`, cargo subcommand mapping, and optional monorepo tag prefix (e.g. `cargo-audit/v0.21.0`).
  - `trust` — SHA-256 computation + `SOLDR_TRUST_MODE` / `SOLDR_CHECKSUMS_FILE` enforcement. Every fetch emits `trust: verified` or `trust: unverified`; a pin mismatch is always a hard error.
  - `rustup_init` — rustup auto-bootstrap. `zccache` is vendored in-process by `soldr-daemon`, never fetched.
  - Resolution chain: local cache -> registry-or-crates.io repo lookup -> GitHub Releases asset download -> `[package.metadata.binstall]` pkg-url (exact versions, strict template vars, https only, `binstall` token; #3726) -> QuickInstall (exact versions, `quickinstall` token of `SOLDR_RESOLVER_ORDER`; #3700) -> extract.
- **`crates/soldr-cache`** — `RUSTC_WRAPPER` logic (re-exported as `soldr_cli::cache_lib`): blake3 input hashing, `~/.soldr/cache/`, daemon IPC, LRU eviction, `soldr save` / `soldr load` archive transport, auto-GC orchestrator, and `[cook]` eviction (`cache_lib::cook_gc`, #589).
- **`crates/soldr-daemon`** — daemon runtime (re-exported as `soldr_cli::daemon` / `soldr_cli::zccache_embedded`): lifecycle (spawn/displacement/relocation), IPC server, wire codec, running-process v2 broker adoption, and embedded zccache service.
- **`crates/soldr-cli-build`**, **`crates/soldr-cli-diagnostics`**, **`crates/soldr-cli-remote`** (#4821) — independent internal libraries owning native build preparation/Cargo metadata, build logs/process diagnostics, and remote build data/attestations respectively. Keep command orchestration in the facade so Cargo compiles them concurrently.
- **`crates/soldr-agent`** — host phone-home and capability negotiation (`status.proto` / `status.rs`).
- **`crates/soldr-cli`** — `src/main.rs` is a 3-line shim calling `soldr_cli::run()`; `src/lib.rs` declares CLI modules and re-exports internal libraries; `src/soldr_main.rs` holds mode detection, clap dispatch, and tool fetch.
- **`src/soldr/`** — Python package wrapping the CLI binary via Maturin as `soldr._native`, plus typed helpers (`_env.py`, `_env_keys.py`, `_process.py`, `_toml.py`).

Dependency flow: `fetch` and `cache_lib` consume `core`; `daemon` consumes `core` + `cache_lib`; CLI-side modules consume all four.

## Supported tools

- **Rustup toolchain passthroughs** (resolved via `rustup which`): `rustc`, `rustfmt`, `clippy-driver`, `rustdoc`, `rust-gdb`, `rust-lldb`, `rust-analyzer`.
- **Rustup front door**:
  - `soldr rustup <args>` forwards to system `rustup`; injects `--toolchain <channel>` after `target` or `component` when `rust-toolchain.toml` declares a channel unless `--toolchain` or non-empty `RUSTUP_TOOLCHAIN` is set.
  - `soldr toolchain install` / `prepare` / `ensure [--json]` / `link --shim-dir <path> [--json] [--force]` / `doctor [--json]` (#407 Phases 2–4, stable `schema_version: 1` JSON). `[soldr.plugins]` tries prebuilt `known_tools` release first (#3699) when the version requirement is satisfied, falling back to `cargo install` via `resolve_toolchain_binary("cargo")` directly (not through the rustc wrapper).
- **Ecosystem fetches** (`known_tools`, GitHub Releases):
  - Cargo subcommands (`soldr cargo <sub>`): `nextest`, `deny`, `audit`, `llvm-cov`, `udeps`, `semver-checks`, `expand`, `watch`, `chef` (pinned to `v0.1.73` for cross-platform prebuilt archives, #359), `zigbuild`, `xwin`, `binstall`, `machete`.
  - Top-level tools (`soldr <tool>`): `cross`, `mdbook`, `cbindgen`, `wasm-pack`, `trunk`, `sccache`, `bacon`, `just`, `typos`.
  - Unregistered tools fall through `Commands::External` (crates.io -> GitHub Releases).

## One shipped executable (argv[0] multicall)

Every shipped executable is the same `soldr` image dispatched by `crates/soldr-cli/src/multicall.rs` using `argv[0]` (daemon, wrappers, compiler/linker shims, helpers, `soldr-ui`, agents). Never add a separate shipped `[[bin]]` target or binary package. Guarded by `crates/soldr-cli/tests/guards/multicall_bin_layout.rs`.

Separate non-shipped executable exceptions — every entry names a reason and requires an owner-approved PR + guard allowlist entry:

| Package / executable | Reason |
|---|---|
| `soldr-nextest-wrapper` / `soldr-nextest-wrapper` | Test-only infrastructure, never shipped. Runs once per test so it must be tiny and fast to exec, work from extracted Nextest archives without `soldr`, and build in seconds for scoped test runs. |
| `examples/remote-build-demo` / `soldr-remote-demo` | Non-shipped example verifying that a remote build returns a runnable artifact from a standalone downstream manifest. |
| `ci/tokio-console-dump` (`soldr-tokio-console-dump`) / `soldr-tokio-console-dump` | Developer-only diagnostic client used by `ci/smoke_local.sh`, with its own `[workspace]` to keep `console-api`/`tonic` out of the shipped binary's dependency graph. |

## Frozen built-in commands & `soldr test` DAG

- **Frozen built-ins** (clap-captured, must not be repurposed): `agent`, `status`, `clean`, `config`, `cache`, `version`, `help`, `rustup`, `toolchain`, `doctor`, `optimize`, `cook`, `archive`, `build-from-source`, `wheel` (#2139 abi3 wheel surface), `blaze` (local-dev JIT passthrough; refuses in CI without `--allow-ci`, C002), `build` (#1010 blessed surface), `test` (`ci-test` alias, #2867/#4811), `ui` (`soldr-ui` argv[0] alias; builds without default-on `ui` feature exit 2), standalone native compiler/linker surfaces `cc`, `c++` (#2335), `ld`, `link` (#3806), plus toolchain passthroughs.
- **Bare cargo built-in verbs** (`check`, `run`, `bench`, `doc`, `fmt`, `clippy`, `tree`, `update`, `fix`, `add`, `remove`, `metadata`, `pkgid`, `search`, `vendor`, `yank`, `owner`, `login`, `logout`, `init`, `new`, `generate-lockfile`, `verify-project`, `locate-project`, `report`, `uninstall`, `publish`, `package`, `info`) route to `cargo <verb>` via `CARGO_BUILTIN_VERBS` (`crates/soldr-cli/src/builtin_verbs.rs`).
- **`soldr test` (`ci-test` alias)** is the prescribed host-validation DAG: stable host Clippy subsumes `check`; Nextest test-profile compilation completes before fresh Nextest execution overlaps serial Dylint library build -> UI dep cook -> workspace analysis -> UI test; doctests join both branches; Dylint uses target trees keyed by the exact nightly in `dylints/soldr_dylints/rust-toolchain.toml` and never invalidates the stable target tree. Unset `CARGO_BUILD_JOBS` / `SOLDR_JOBS` stay unset; only `NEXTEST_TEST_THREADS` is sized from CPUs + available memory with hysteresis + per-test memory ceiling (#2885). `--explain-plan --format json` is the versioned contract.
- **Trap unexpected Cargo calls during Nextest (soldr#2878):** prescribed host validation uses a two-name Cargo capability: real rustup Cargo in private `SOLDR_REAL_CARGO`, `CARGO` pointing to a named CI shim (`soldr-ci-cargo`), a fail-closed `cargo` shim prepended to `PATH`, and `SOLDR_CI_TEST_CARGO_RUNNER` scoped only to Nextest execution to repair Cargo's overwrite of `CARGO` before execing test binaries, paired with static `rg` scans. Never use the trap as a reason to set `CARGO_BUILD_JOBS` or `SOLDR_JOBS`.

## Daemon, broker, cache, SQLite & embedded zccache

- **Wrapper route stays inside Soldr:** default `RUSTC_WRAPPER` is a compiler-named Soldr shim talking over Soldr IPC to `soldr-daemon`'s embedded zccache service. `soldr-daemon` auto-starts on first cacheable call.
- **Degenerate states fail loudly, never wait silently (soldr#3815):** 30 s liveness deadline (`CONNECTION_LIVENESS_DEADLINE`, `SOLDR_CONNECT_DEADLINE_SECS`) to connect/reconnect (a live actively-compiling daemon is not cut at 30 s). One broker per socket path enforced by `(dev, ino, ctime)` (`broker_endpoint_owner.rs`). Never reap a busy daemon (failed in-flight query means no reap). Recovery: shorten backstop with `SOLDR_COMPILE_REPLY_TIMEOUT_SECS=<n>`, inspect `soldr doctor`/`soldr status`/`soldr logs paths`, restart with `soldr daemon stop && soldr daemon start`. See [`DAEMON_TIMEOUTS.md`](DAEMON_TIMEOUTS.md).
- **Broker singleton & root ownership (soldr#2549, #3374, #3456):** Soldr never automatically replaces a running broker; version/digest mismatch is a loud warning. Daemon routes are keyed on daemon image hash; one daemon owns a root at a time (`root-owner.lock`), and Soldr never displaces a busy daemon from another generation. Escape hatches: isolated `SOLDR_CACHE_DIR=<scratch>`, stopping from the owning Soldr, or explicit `soldr broker remove`.
- **Embedded cache location & parent-cache sharing:** defaults to `~/.soldr/cache/zccache/daemon-state/embedded-v1` (relocated by `SOLDR_CACHE_DIR`; `ZCCACHE_CACHE_DIR` is front-door compatibility only). `ZCCACHE_PATH_REMAP=auto` is default-on (#352, #4919) so git worktrees and non-git checkouts share cache hits via reflink/copy (never hardlink, #4382), including remapped `OUT_DIR`. Escape hatch: `SOLDR_PATH_REMAP=off`.
- **SQLite connections are opened once per owner, never per item (soldr#5148, #5149, #5150):** long-lived services own connections (`event_batcher`, `target_touch_batcher`, `db_async::RequestDbs`); multi-row passes open one handle and call `_in(&handle)` helpers. Enforced by Dylint `ban_sqlite_open_in_loop`.
- **Embedded zccache & version pins:** Soldr embeds an exact published `zccache` crate from crates.io (no submodules, #1368/#2765; `SOLDR_ZCCACHE_LOCAL_DIR`/`SOLDR_ZCCACHE_BIN` are legacy no-ops; use explicit `SOLDR_RUSTC_WRAPPER=/path/to/zccache` to test an external wrapper). Release archives never bundle standalone zccache binaries.
- **Version independence, one pin:** the only soldr version pin is `setup-soldr`'s default; call sites, Dockerfiles, and scripts never pin `soldr==X.Y.Z` (`tests/test_setup_soldr_version_pins.py`).
- **Rustup follows the toolchain; Cargo storage follows the host (#1799/#1768/#4402):** `binaries::apply_resolved_toolchain_homes` activates managed `RUSTUP_HOME` only for managed binaries; normal builds share `~/.cargo`; `.github/scripts/check_toolchain_homes.py` verifies `home_origin`.
- **PyO3 extensions are `abi3-py310`, always:** every PyO3 extension in the fleet declares `pyo3 = { features = ["abi3-py310"] }` (`Abi3NoPython`, `PYO3_NO_PYTHON=1`), matching Python `>=3.10`. See [`API.md`](API.md).
- **Forge-ci first, GitHub-hosted as fallback (#4649, #4653):** heavy CI jobs reserve Signal-leased runners via `forge-ci/ci.yml/actions/pool-select` and probe via `.github/scripts/forge_env.py probe` (`FORGE_ENV_VERSION=1`). `FORGE_CACHE_MODE=node` enables node caching + `soldr cook`; hosted fallback disables cook and follows Actions-cache budgets. Restoring a prebuilt soldr stays banned everywhere (#2451).

## Concurrency caps are a last resort — exclusive/weighted admission first (soldr#3138)

Global caps (`CARGO_BUILD_JOBS`, `SOLDR_JOBS`, `[jobs] max_parallel_compiles`) all size the same shared ceiling (`crates/soldr-core/src/core/jobs.rs`) and serialize trivial crates alongside heavy ones. Work down the ladder and stop at the first rung that fits:

1. **Make the unit cheaper:** `codegen-units = 1`, `debug = false`, `lto = false` (see `[profile.*.package.zccache]`).
2. **Weighted / exclusive admission (`SoldrHostAdmissionClassifier`, `history_admission.rs`, #3152, #4331):** units with >=2 measured tree-peak RSS samples (`>= 8 MiB`) hold `ceil(1.5 * tree_peak / (available / slots))` slots instead of serializing the whole build. Cold-start CI roots fall back to shape-based rules + 6 GiB cold weight. Prefer measuring file/work shape over name lists.
3. **Headroom:** `.github/scripts/setup_ci_swap.sh` (14 GB swap in <1 s).
4. **Cap concurrency:** only when no admission gate exists (`RUSTC_WRAPPER=""`, `--no-cache`) or for deterministic isolated measurements, always **step-scoped** (never job-scoped or `GITHUB_ENV`), with an inline comment explaining why.

**Diagnosing before capping:** cgroup OOM counters miss kills above 5 GiB (`amalgamation.rs`) — measure **peak RSS per compiler child** (`tree_peak_rss_bytes` in `state.sqlite3`, scored by `.github/scripts/fit_memory_estimate.py`). Daemon admission logs go to the daemon log file, not CI stdout; check `soldr status` and `soldr daemon status`.

### Current rung-4 exceptions

| Site | Why a cap, not admission |
|---|---|
| `_ci-cross-build-linux.yml` GNU proof driver | `RUSTC_WRAPPER: ""` — no gate. Step-scoped. |
| `ci.yml` `wheel-cross-verify` | Bootstrap-shaped build (#2469). |
| `cook-size-gate.yml` cook step | Isolated ephemeral `SOLDR_CACHE_DIR` cook measurement. Step-scoped. |
| `macos-universal2-probe.yml` `build-slice` | Job-scoped `workflow_dispatch` only (#2781); allowlisted in `tests/test_compile_caps_step_scoped.py`. |
| `auto-release.yml` build steps | Swap is in place (#3148); canary a lift via `dry_run=true` and verify `soldr: daemon compile concurrency =` (#3206) before removing. |

## Agent development environment & worktrees (#1105)

- **Develop and debug on Linux first.** Use the Docker harnesses (`examples/docker-cross-win/`, `ci/docker-aarch64-windows-msvc-cross/`, `ci/docker-darwin-cross/`, `ci/docker-aarch64-musl-cross/`, `docker/cook-shared-cache/`) and env-var test seams for Windows/macOS-only code so pure logic unit-tests on Linux.
- **Default local Linux container:** `uv run --no-project python ci/perf_local.py cargo <args>` reuses the named `soldr-perf-local` container and persistent volumes (`--stop`/`--reset-runner` preserve volumes; `--wipe` destroys).
- **Worktrees:** sister worktrees (`git worktree add ../soldr-extern/<name> -b <branch> origin/main` or `~/.clud/worktrees/...`) are allowed (owner directive 2026-10-01). `ci/perf_local.py` mounts the primary git root; from a sister worktree use `bosn run --task <t>` for builds/tests. Lint **never** runs under bosn (`GATE-016`): run `soldr lint` and `./lint` on the host. Never edit another agent's checkout/worktree.

## Push attestation, local gate & nextest isolation (`GATE-003`, `GATE-014`, `GATE-019`)

- **Use `./push` for PR heads:** runs Clippy + Dylint on declared targets, repo guards, `PY-002`/`PY-003`, and `pyrighter` + `ruff` when Python inputs changed; `prooft` records tree-bound `Ci-Attestation:` trailers before pushing.
- **Unified local lint front door (#5885):** plain `soldr lint` automatically runs built-in CI policy checks (`lint_ci`) and the repository's `ci.toml`-pinned `ci-lint` check alongside Rust/Python/shell checks (`--only ci` / `--skip ci`). Add new Lint checks to `ci/local_gate.py`, never as ad-hoc steps in `ci.yml`'s `Lint` job. `ci.toml`'s `linter` is the single canonical `ci-lint` pin (#3616).
- **Proven lane skips:** `ci/local_gate.py --lane wine` skips by proof (#3704) when changes lie outside `ci/wine_lane.py` `CRATES`; `ci/workspace_test.py --host` narrows to reverse-dependency closure + `soldr-cli` (#3731), sharing `ci/crate_graph.py`.
- **Private soldr root per test (#3516):** `soldr-nextest-wrapper` (`src/isolate.rs`) isolates `HOME`, `SOLDR_CACHE_DIR`, `XDG_RUNTIME_DIR`, strips outer wrapper/route env vars, sets `SOLDR_TEST_ISOLATED=1`, and reaps leaked daemons afterward. Never bypass via plain `soldr cargo test` or export `SOLDR_TEST_ISOLATED=1` by hand.
- **Agent completion rules:** finish on a dedicated branch, push to `origin` (unless the caller/coordinator specifies otherwise), open a PR when permissions allow, and report the merge/PR URL.

## Workflow conventions, boundaries & dogfooding

- **No complex logic inline in workflow YAML:** move logic to `ci/*.py` (also useful locally) or `.github/scripts/*.py` (workflow-only). Pair with typed two-stage planners (`GEN-043` / `EXPR-001`..`004`; see [`QUALITY_POLICIES.md`](QUALITY_POLICIES.md) and [`knowledge/two-stage-workflow-gates.md`](knowledge/two-stage-workflow-gates.md)).
- **Skipping CI never skips cheap validation:** always run `./lint` and static tripwires (`platform_cfg_boundary_ratchet.py`, `lint_stringly.py`, `env_flag_boundary.py`, `check_proto_drift.py`).
- **`soldr-platform` dual boundaries:** `platform_cfg_boundary_ratchet.py` confines host selection to `platform_{win,linux,macos}/`; Dylint `ban_raw_ipc_transport` confines raw sockets/pipes strictly to `platform_{win,linux,macos}/ipc/`. Put IPC probes under `ipc/`, never `fs/`.
- **Give CI time limits real margin (#5260):** set `timeout-minutes` to `>= 1.5x` slowest green run (`tests/test_ci_time_limit_margin.py`); `forge-quick` jobs use `5` (runner hard-kills at 300 s).
- **Per-file 1,500-line ceiling (`loc_ratchet.py`, #1966):** files `<= 1,500` stay `<= 1,500`; grandfathered files may not grow; Rust `mod.rs` is exempt. Check `git branch -a --contains` before splitting a hot file so renames do not drop in-flight fixes (#1962).
- **Dogfooding & command policy:** `.clud/settings.json` (#1634) and `.claude/hooks/tool_guard.py` (#4811) block bare `cargo`, `rustc`, `rustfmt`, `clippy-driver`, `python`, `python3`, `pip`, `pip3`. Route via `soldr cargo ...` / `uv run ...`. Named Python test files may run via `uv run --no-project --with pytest --with pyyaml python -m pytest tests/test_x.py -k name` (#5203). Hook tests: `uv run --no-project --directory .claude/hooks python -m unittest test_tool_guard`.

## Test infrastructure & timeout triage

See [`CONTRIBUTING_TESTS.md`](CONTRIBUTING_TESTS.md) for portable vs native platform test boundaries.

- **Test harnesses are cached (#2931, #5473):** `TestHarnessAdmission::All` caches `--test` compiles. Add new CLI integration modules under an existing `crates/soldr-cli/tests/<category>/` folder and mount them in `crates/soldr-cli/tests/integration/main.rs` (or `tests/guards/main.rs` for fast policy guards) — never create a new top-level `tests/*.rs` or extra `tests/<dir>/main.rs` link target (guarded by `target_hygiene.rs`). Filter with `--test integration -E 'test(/^<module>::/)'` or `--test guards -E 'test(/^<module>::/)'`.
- **Plain `#[test]`; timeouts belong to nextest (#2493):** `.config/nextest.toml` sets `slow-timeout = { period = 60s, terminate-after = 2 }` with named overrides. `timed_test!` is banned (`no_timed_test_guard.rs`) because `abort()` hid output and killed sibling tests.
- **Triaging a red lane with a timeout (Stop-the-Line — never normalize red `main`):**
  1. Read the named `TIMEOUT [> Ns] <crate>::<binary> <test_name>` line and inspect `/check-runs/<id>/annotations` if logs are empty or the job was cancelled.
  2. Check whether `main` or recent scheduled runs show the same timeout. **If `main` is also timing out, treat it as a Stop-the-Line pipeline defect — do NOT blindly rerun to hope for green.** Diagnose and fix the root cause (or file/join the active blocker) before continuing feature PRs.
  3. Only raise a `.config/nextest.toml` budget if the test is genuinely long (e.g., real cold bringup measured in `daemon-bringup.jsonl`, #3163); never raise a budget to mask an environmental stall or hang.

## Code-smell reporting (#2741) & fleet design principles (`ci.yml#163`)

- **Conflicting implementations get a research issue, not a silent inline winner (#2741):** when all three hold — (1) multiplicity/ambiguity, (2) observable behavioral divergence, (3) design decision needed — file `research: N conflicting implementations of X — which is canonical?` with `file:line` evidence and cross-reference it.
- **Fleet design principles:**
  1. **Search before you add** (`rg` for existing resolvers/predicates/guards).
  2. **Conflicting implementations -> research issue** (above).
  3. **Keep behavior changes and refactors in separate commits/PRs.**
  4. **Refactor first only when adding >50 lines to a >200-line function** (characterization tests first, RED -> GREEN).
  5. **Complexity ratchet (`RUST-018`):** keep new functions under clippy `too_many_lines` (100) and `cognitive_complexity` (25); never grow `#[expect]` functions; never use `include!` to dodge file-length ceilings.
  6. **Fail fast; delete before abstracting.** Validate at the boundary into typed errors; no new trait until two real implementations exist.
  7. **Existing boundaries beat generic DRY.** Platform modules, Dylint layering, and crate boundaries win over cross-boundary deduplication.
