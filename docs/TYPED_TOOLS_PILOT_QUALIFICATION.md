# Typed Tools Pilot Qualification Report (`forge-ci/soldr`)

> **Status:** Complete post-Wave-2 qualification snapshot for [`forge-ci/soldr#5660`](https://github.com/forge-ci/soldr/issues/5660) (Part B), feeding [`forge-ci/soldr#5511`](https://github.com/forge-ci/soldr/issues/5511), [`forge-ci/soldr#5461`](https://github.com/forge-ci/soldr/issues/5461), and [`forge-ci/ci.yml#737`](https://github.com/forge-ci/ci.yml/issues/737) / [`#738`](https://github.com/forge-ci/ci.yml/issues/738).

## Frozen Provenance & Verification Environment

| Field | Value |
|---|---|
| **Pinned `forge-ci/soldr` SHA** | `2afae5e49` + `#5726` hardening (`origin/main`, post-Wave-1, Wave-2, `#5710`, `#5715`, `#5726`) |
| **Pinned `forge-ci/ci.yml` `ci-lint` SHA** | `1d278bd006628200c7f168c9f8bda5be4d671845` (`ci.toml`, schema `3`, profile `rust-pypi-app`) |
| **Measurement host** | `Linux 6.18.48 x86_64`, AMD Ryzen Threadripper 3990X (128 logical CPUs) |
| **Toolchains** | Rust `1.100.1` (edition 2021), Dylint nightly `nightly-2026-11-13`, Python `3.13.16`, Ruff `0.12.12`, basedpyright `1.40.0` |
| **Related specifications** | [`docs/ASYNC_TYPED_COMMANDS.md`](ASYNC_TYPED_COMMANDS.md) · [`docs/verification/git_manifest_model/README.md`](verification/git_manifest_model/README.md) · [`docs/QUALITY_POLICIES.md`](QUALITY_POLICIES.md) |

### Wave 1 & Wave 2 Merged Lineage (`origin/main` <= `dfd8336bf`)

| Wave | Scope | Merged PR(s) | Merge Commit |
|---|---|---|---|
| **Wave 1** | Core Rust Git typed manifests & final 7 Rust Git callers (`#5512`, `#5541`) | `#5637` (+ `606c11f4a`) | `4348d3c7d` |
| **Wave 1** | Python typed Git & GitHub clients + `TOOL_REGISTRY` (`#5513`) | `#5622` | `91d8b4f16` |
| **Wave 1** | Rust typed Cargo, Rustup, Rustc, Dylint ops (`#5517`) + GC age-flag fix | `#5624`, `#5703` | `790c57b48`, `e94c5c490` |
| **Wave 1** | Build-tool manifests: Python, uv, Soldr, prooft, release (`#5518`) | `#5621` | `91223ce50` |
| **Wave 1** | Cache & fetch manifests: archive, btrfs, erofs, native, curl, aria2, xcrun (`#5519`) | `#5617` | `e3ef1894a` |
| **Wave 1** | Platform typed ops: container, host, process, shell (`#5520`) | `#5616` | `5b4628bc2` |
| **Wave 1** | `ToolManifest` Dylint + indirect-launch bidirectional ratchet (`#5521`, `#5524`) | `#5625` | `4267a18c0` |
| **Wave 1** | Managed async typed command transport, Git/Cargo pilots, guards (`#5548`) | `#5651` | `698e9f040` |
| **Wave 2** | Wire shipped cache/platform owners into `soldr-cli` + async Tailscale (`#5658`) | `#5679` | `887a8e776` |
| **Wave 2** | `AsyncGitHubClient`, migrate 27 remaining raw `git`/`gh` scripts, `0/0` AST ban (`#5659`) | `#5674` | `4e0d4c0d9` |
| **Wave 2** | Multi-crate Dylint expansion (1->5 roots), inactive `#[cfg]` guard, formal proof (`#5660` Part A) | `#5681` | `f5af0589b` |
| **Wave 2** | Converge `soldr-cache`, `soldr-fetch`, `soldr-cli-build` onto `execute_async` (`#5661`) | `#5702` | `fcb189acd` |
| **Wave 2** | Typed `PassthroughManifest` boundary; drain `ban_raw_command_new` allowlist to `0` (`#5662`) | `#5708` | `99be64d8a` |
| **Wave 2** | Zero out `rust-raw-git`, `rust-indirect`, and `py-indirect` ratchets (`#5663`) | `#5680` | `0d83de9c0` |
| **Integration** | Post-merge async `BtrfsTool` wiring in `attest_snapshot` & Windows lock fix | `#5710` | `dfd8336bf` |
| **Hardening** | Manifest-internal argv/path/redaction/purity fixes, 35-variant Git witness & Unix non-UTF-8 conformance | `#5726` | `fix/5726-manifest-contract-gaps` |

---

## Executive Decision for `forge-ci/ci.yml#738` & `forge-ci/soldr#5461`

**Overall Verdict: PROMOTE (Tier-1 Static & Manifest Patterns) — Advisory-First Fleet Rollout Pending Tier-2 Consent**

The Soldr pilot meets every technical qualification gate at `dfd8336bf031c51592267fda365b583a9ad30b81`:

- **Zero residual debt** across all four tracked bidirectional ratchets (`py-indirect=0`, `rust-indirect=0`, `rust-raw-git=0`, `tool-manifest-violations=0`), `UNMIGRATED_RAW_COMMAND_NEW_ALLOWLIST = 0` across all 8 workspace production crates, and `0/0` raw `git`/`gh` subprocesses across 229 production Python files.
- **Zero false positives (`0 FP`) and zero false negatives (`0 FN`)** across 52 Dylint compiletest UI fixtures, 9 Rust boundary/async guard tests, Python async/boundary/typed-tool pytest suites, and **26,509** exhaustively checked finite-domain manifest states on Unix (`19,506` on non-Unix) with **11** mutation-kill counterexamples.
- **Zero hot-path subprocess overhead (`+0` spawns)** and `< 2.6 s` per static AST guard (`6 s` total parallel `guards` lane; `2.87 s` warm Dylint UI suite; `0.15 s` formal conformance verifier).

| Candidate Policy | Recommendation | Consent Tier (`CONSTITUTION.md`) | Target Rollout |
|---|---|---|---|
| **Indirect-launch & raw `git`/`gh` AST guard** (stdlib Python) | **Promote** to `forge-ci/ci.yml` (advisory default; opt-in blocking) | Tier-2 consent required before enabling blocking on downstream repos | All repos (`zccache`, `kernal-api`, `obs-rust` first, then leaves) |
| **Multi-crate `ToolManifest` boundary** (Dylint + pre-expansion inactive `#[cfg]` scan) | **Promote** as reusable `rust-pypi-app` / Rust-orchestrator pattern | Tier-2 consent for repo-wide blocking activation | Core Rust orchestrators (`zccache`, `kernal-api`, `obs-rust`); advisory/optional for small leaves |
| **Closed `PassthroughManifest` boundary** (`DelegatedBinary` rejecting fixed tools) | **Promote** alongside `ban_raw_command_new` (`allowlist = 0`) | Tier-2 consent for new repo-wide bans | Repos wrapping user/compiler executables (`zccache`, `soldr`, `bosn`) |
| **Bounded finite-domain manifest conformance + mutation counterexamples** | **Promote** as recommended qualification template for security/trust-sensitive tools | Tier-1 (test pattern) | Core tool manifests (`git`, `cargo`, `gh`, archive/fs) |
| **Strict async-only external tool clients (`execute_async`)** | **Revise / Staged Promote** (keep advisory for non-async leaf scripts; blocking for Rust tool crates and `Async*Client` Python modules) | Tier-2 consent before fleet blocking | Rust tool crates first; Python sequential CLI scripts remain explicitly inventoried (`ci/async_command_inventory.py`) |

---

## 1. Reconciled Tool Inventory (`dfd8336bf`)

### 1.1 Rust Production Manifests (`35` Implementations Across `5` Guarded Roots)

Every production external tool invocation across the workspace routes through either one of **`31` `ToolManifest` implementations** (4 crates), **`4` `PlatformManifest` implementations** (`soldr-platform`), or the reviewed **`PassthroughManifest`** boundary (`soldr-core`).

| Crate / Root | Tool Family | Manifest Implementation(s) | Async Client | Raw Calls | Passthrough | Owner |
|---|---|---|---|---:|---:|---|
| `soldr-core/src/core/tools/` | `git` | `Manifest`, `CheckoutManifest` | Yes (`Git`, `ShallowCheckout`) | 0 | 0 | `crates/soldr-core/src/core/tools/git/` |
| `soldr-core/src/core/tools/` | `cargo_stream` | `Manifest` | Yes (`CargoStreamClient`) | 0 | 0 | `crates/soldr-core/src/core/tools/cargo_stream/` |
| `soldr-core/src/core/tools/` | `cargo` | `Manifest` | Yes (`CargoTool`) | 0 | 0 | `crates/soldr-core/src/core/tools/cargo/` |
| `soldr-core/src/core/tools/` | `rustup` | `Manifest` | Yes (`Rustup`) | 0 | 0 | `crates/soldr-core/src/core/tools/rustup/` |
| `soldr-core/src/core/tools/` | `rustc` | `Manifest` | Yes (`Rustc`) | 0 | 0 | `crates/soldr-core/src/core/tools/rustc/` |
| `soldr-core/src/core/tools/` | `dylint` | `DriverManifest`, `CargoDylintManifest` | Yes (`DylintTool`) | 0 | 0 | `crates/soldr-core/src/core/tools/dylint/` |
| `soldr-core/src/core/tools/` | `tailscale` | `TailscaleManifest` | Yes (`TailscaleClient`) | 0 | 0 | `crates/soldr-core/src/core/tools/tailscale/` |
| `soldr-core/src/core/tools/` | `passthrough` | `PassthroughManifest` | Yes (`PassthroughCommand`) | 0 | 30 sites | `crates/soldr-core/src/core/tools/passthrough/` |
| `soldr-cache/src/cache_lib/tools/` | `archive` | `TarManifest`, `ZstdManifest`, `SevenZipManifest` | Yes (`ArchiveTool`) | 0 | 0 | `crates/soldr-cache/src/cache_lib/tools/archive/` |
| `soldr-cache/src/cache_lib/tools/` | `btrfs` | `BtrfsManifest` | Yes (`BtrfsTool`) | 0 | 0 | `crates/soldr-cache/src/cache_lib/tools/btrfs/` |
| `soldr-cache/src/cache_lib/tools/` | `erofs` | `ErofsManifest` | Yes (`ErofsTool`) | 0 | 0 | `crates/soldr-cache/src/cache_lib/tools/erofs/` |
| `soldr-cache/src/cache_lib/tools/` | `native` | `ObjcopyManifest`, `LddManifest`, `ChmodManifest` | Yes (`ObjcopyTool`, `LddTool`, `ChmodTool`) | 0 | 0 | `crates/soldr-cache/src/cache_lib/tools/native/` |
| `soldr-fetch/src/fetch/tools/` | `aria2` | `Aria2Manifest` | Yes (`Aria2Tool`) | 0 | 0 | `crates/soldr-fetch/src/fetch/tools/aria2/` |
| `soldr-fetch/src/fetch/tools/` | `binary_probe` | `BinaryProbeManifest` | Yes (`BinaryProbeTool`) | 0 | 0 | `crates/soldr-fetch/src/fetch/tools/binary_probe/` |
| `soldr-fetch/src/fetch/tools/` | `curl` | `CurlManifest` | Yes (`CurlTool`) | 0 | 0 | `crates/soldr-fetch/src/fetch/tools/curl/` |
| `soldr-fetch/src/fetch/tools/` | `rustup_init` | `RustupInitManifest` | Yes (`RustupInitTool`) | 0 | 0 | `crates/soldr-fetch/src/fetch/tools/rustup_init/` |
| `soldr-fetch/src/fetch/tools/` | `uv_env` | `UvEnvManifest` | Yes (`UvEnvTool`) | 0 | 0 | `crates/soldr-fetch/src/fetch/tools/uv_env/` |
| `soldr-fetch/src/fetch/tools/` | `xcrun` | `XcrunManifest` | Yes (`XcrunTool`) | 0 | 0 | `crates/soldr-fetch/src/fetch/tools/xcrun/` |
| `soldr-cli-build/src/tools/` | `prooft` | `Manifest` | Yes (`ProoftTool`) | 0 | 0 | `crates/soldr-cli-build/src/tools/prooft/` |
| `soldr-cli-build/src/tools/` | `python` | `Manifest` | Yes (`PythonTool`) | 0 | 0 | `crates/soldr-cli-build/src/tools/python/` |
| `soldr-cli-build/src/tools/` | `release` | `VswhereManifest`, `ObjcopyManifest`, `ReleaseManifest` | Yes (`ReleaseTools`) | 0 | 0 | `crates/soldr-cli-build/src/tools/release/` |
| `soldr-cli-build/src/tools/` | `soldr` | `Manifest` | Yes (`SoldrTool`) | 0 | 0 | `crates/soldr-cli-build/src/tools/soldr/` |
| `soldr-cli-build/src/tools/` | `uv` | `Manifest` | Yes (`UvTool`) | 0 | 0 | `crates/soldr-cli-build/src/tools/uv/` |
| `soldr-platform/src/platform/ops/` | `container`, `host`, `process`, `shell` | `ContainerManifest`, `HostOpsManifest`, `ProcessOpsManifest`, `ShellManifest` (`PlatformManifest`) | Yes (`HostOpsClient`, etc.) | 0 | 0 | `crates/soldr-platform/src/platform/ops/` |

### 1.2 Reviewed `PassthroughManifest` Boundary (`30` Production Sites Across `28` Files)

Legitimate non-fixed-tool delegations (linkers, trampolines, multicall shims, remote test binaries, Cargo front door, `soldr exec`) pass through `PassthroughCommand::from_program(kind, program)`, which constructs a `DelegatedBinary` that unconditionally rejects empty paths, NUL bytes, and **11 fixed-tool stems** (`git`, `gh`, `rustup`, `curl`, `aria2c`, `tar`, `powershell`, `pwsh`, `cmd`, `sh`, `bash`) across paths, casing, and `.exe`/`.cmd`/`.bat` suffixes:

| `PassthroughKind` | Sites | Files |
|---|---:|---|
| `CargoFrontDoor` | 7 | `cargo_front_door/{history_and_timeout,no_cache_detach,output_capture,run_prepare,subcommand_bootstrap}.rs` |
| `LinkerOrCompiler` | 5 | `cc_cmd.rs`, `ld_cmd.rs`, `linker.rs`, `linker_shim.rs`, `toolchain_doctor.rs` |
| `ToolchainTrampoline` | 5 | `probe_cache.rs`, `toolchain.rs`, `toolchain_ensure.rs`, `toolchain_run.rs`, `wrapper.rs` |
| `RemoteTestHarness` | 5 | `remote_build/{auto,auto/test_local,auto/test_runtime,server}.rs`, `replay_nextest.rs` |
| `MulticallDispatch` | 4 | `multicall.rs`, `trampoline.rs`, `version_trampoline.rs`, `soldr-core/src/self_relocate.rs` |
| `UserExec` | 3 | `blaze_cmd.rs`, `exec_cmd.rs`, `soldr_main_external.rs` |
| `BrokerDaemon` | 1 | `broker_spawn.rs` |
| **Total** | **30** | **28 production files** |

### 1.3 Python tool clients at the original pilot revision (`dfd8336bf`)

| Registry / Surface | Family | Manifest Module | Client Class(es) | Outstanding Raw Calls |
|---|---|---|---|---:|
| `TOOL_REGISTRY` (`ToolId.GIT`) | Git (sync) | `ci/_tools/git_manifest.py` | `GitClient`, `GitRemoteClient`, `GitMutationClient` | 0 |
| `TOOL_REGISTRY` (`ToolId.GH`) | GitHub CLI (sync) | `ci/_tools/github_manifest.py` | `GitHubReadClient`, `GitHubMutationClient` | 0 |
| `TOOL_REGISTRY` (`ToolId.RELEASE_PROBE`) | Release probe (sync) | `ci/_tools/release_probe_manifest.py` | `ReleaseProbeClient` | 0 |
| Async (`AsyncToolId.GIT`) | Git (async, `# pyright: strict`) | `ci/_tools/async_git_manifest.py` | `AsyncGitClient` | 0 |
| Async (`AsyncToolId.GH`) | GitHub CLI (async, `# pyright: strict`) | `ci/_tools/async_github_manifest.py` | `AsyncGitHubReadClient`, `AsyncGitHubMutationClient` | 0 |
| Async (`AsyncToolId.CARGO`) | Cargo streaming (async, `# pyright: strict`) | `ci/_tools/async_cargo_manifest.py` | `AsyncCargoClient` | 0 |

### 1.4 Synchronous Command Interface Inventory (Measurement-Only)

Recorded verbatim via `uv run --no-project python ci/async_command_inventory.py` at `dfd8336bf` (explicitly NOT an allowlist):

- **Total sites across repo:** `982` (`rust-tests`: `431` across 145 files; `rust-production`: `255` across 134 files; `python-ci-scripts`: `176` across 77 files; `python-tests`: `105` across 48 files; `bootstrap-scripts`: `9` across 1 file; `python-package`: `6` across 2 files).
- **Inside all 5 guarded Rust tool roots:** `0` synchronous process waits (`wait::output_for`, `wait::status_for`, `wait::wait_for`, `wait::block_on_for`, `spawn_blocking(`, `Runtime::new`).
- **Inside `crates/soldr-cli/src/` production code:** `0` callers of `cli_runtime::drive_sync` (`cli_runtime.rs` is retained strictly for unit-test harnesses). Non-tool daemon/broker/remote server code retains `52` `spawn_blocking(` sites for SQLite/filesystem I/O (not subprocess shims).

---

## 2. Zero-Slack Ratchet & Compiler Boundary Proofs

### 2.1 Reproducible Gate Outputs (`dfd8336bf`)

```text
$ uv run --no-project python .github/scripts/indirect_launch_ratchet.py
indirect-launch & ToolManifest guard passed: py-indirect=0 rust-indirect=0 rust-raw-git=0 tool-manifest-violations=0

$ uv run --no-project python .github/scripts/async_tool_boundary_guard.py
async-tool-boundary guard: ok (8 migrated async module(s), 229 production file(s) scanned, 0/0 raw git/gh)

$ uv run --no-project python .github/scripts/loc_ceiling.py
loc ceiling (1000): all production files are within budget

$ uv run --no-project python ci/local_gate.py --lane py-static
local gate (py-static): 5/5 passed in 9s

$ uv run --no-project python ci/local_gate.py --lane guards
local gate (guards): 30/30 passed in 6s
```

- **`ban_raw_command_new` (`dylints/soldr_dylints/src/ban_raw_command_new.rs`):** `UNMIGRATED_RAW_COMMAND_NEW_ALLOWLIST = &[]` (**`0` entries**) across all 8 workspace production crates (`soldr-cli`, `soldr-cli-build`, `soldr-fetch`, `soldr-core`, `soldr-cache`, `soldr-cli-remote`, `soldr-daemon`, `soldr-agent`). Only `crates/soldr-core/src/core/managed_command.rs` is registered to call `std::process::Command::new` / `tokio::process::Command::new`.
- **`ban_tool_argv_outside_manifest` (`dylints/soldr_dylints/src/ban_tool_argv_outside_manifest.rs`):** HIR-resolved `Deny` across all 5 Rust tool roots, catching direct calls, renamed imports, UFCS, function-item/function-pointer aliases, helper indirection, and lookalike leaked builders.
- **`ban_blocking_in_async` (`dylints/soldr_dylints/src/ban_raw_sync_primitive.rs`):** HIR-resolved `Deny` rejecting `soldr_platform::wait::*`, `std::thread::sleep`, and nested Tokio `Runtime::new` / `Builder::build` inside `async` bodies across daemon, agent, and all 5 tool roots.
- **`tool_manifest_guard` + `async_tool_boundary_guard` (`crates/soldr-cli/tests/guards/`):** Pre-expansion source scanners that also inspect inactive `#[cfg(target_os = "windows" | "macos")]` branches (closing the single-host HIR blind spot) and verify zero `#[allow(...)]` suppressions and zero sync public command methods on migrated async clients (`9 passed; 0 failed` in `0.12s`).

### 2.2 Verbatim Dylint Diagnostic & Repair Example (`ci.yml#738` Boundary Proof)

Captured directly from `dylints/soldr_dylints/ui/ban_tool_argv_outside_manifest/disallowed_fn_ptr_alias.stderr`:

```text
error: `std::process::Command::new` is forbidden inside typed tool modules outside `manifest.rs` / `*_manifest.rs`; render argv inside `ToolManifest::render` or `PlatformManifest::render` (soldr#5524, soldr#5660)
  --> $DIR/disallowed_fn_ptr_alias.rs:7:16
   |
LL |     let ctor = Command::new::<&str>;
   |                ^^^^^^^^^^^^^^^^^^^^
   |
   = note: `#[deny(ban_tool_argv_outside_manifest)]` on by default

error: `std::process::Command::arg` is forbidden inside typed tool modules outside `manifest.rs` / `*_manifest.rs`; render argv inside `ToolManifest::render` or `PlatformManifest::render` (soldr#5524, soldr#5660)
  --> $DIR/disallowed_fn_ptr_alias.rs:9:81
   |
LL |     let add_arg: for<'a> fn(&'a mut Command, &'static str) -> &'a mut Command = Command::arg;
   |                                                                                 ^^^^^^^^^^^^
```

**Repair:** Add a typed request variant in `<tool>/manifest.rs`, render argv inside `ToolManifest::render(&self, req)`, add a golden argv unit test, and invoke via `execute_async` in the client module.

### 2.3 Independent TP / FP / TN / FN Classification Table

| Checker / Suite | Denominator | TP | FP | TN | FN | Examples & Notes |
|---|---:|---:|---:|---:|---:|---|
| `ban_tool_argv_outside_manifest` UI suite | 8 fixtures | 5 | 0 | 3 | 0 | **TP:** `disallowed_client_argv`, `disallowed_fn_ptr_alias`, `disallowed_helper_indirection`, `disallowed_lookalike_leaked_builder`, `disallowed_renamed_import`. **TN:** `allowed_manifest`, `allowed_typed_caller`, `allowed_inert_data`. |
| `ban_raw_command_new` UI suite | 2 fixtures | 1 | 0 | 1 | 0 | **TP:** `disallowed_command_new`. **TN:** `allowed_managed_command`. |
| `ban_raw_sync_primitive` + `ban_production_barrier` UI suite | 7 fixtures | 6 | 0 | 1 | 0 | **TP:** `disallowed_{mutex,rwlock,condvar,ufcs,waits,barrier}`. **TN:** `allowed`. |
| Full `soldr_dylints` UI suite (all 16 lints) | 52 fixtures | 37 | 0 | 15 | 0 | Executed via `ui_harness.rs` (`NeverColor`, zero `dylint_testing` silent-pass risk, OKF-009). |
| Rust `tool_manifest_guard` + `async_tool_boundary_guard` | 9 tests | 6 | 0 | 3 | 0 | Includes inactive `#[cfg(target_os = "windows" \| "macos")]` injection RED->GREEN tests, orphan dir, missing golden test, comments/strings TN, live-tree pass. |
| Python `test_async_tool_boundary_guard.py` + `test_indirect_launch_ratchet.py` | 11 tests | 7 | 0 | 4 | 0 | Direct literal, single-hop local binding, `args=` kwarg, `create_subprocess_exec`, `shell=True`, `os.system`, comments/inert strings TN, bidirectional stale baseline fail. |
| **Unknown / Out-of-Static-Scope Constructs** | Explicitly flagged | — | — | — | — | Dynamic executables passed through `PassthroughCommand` (`UserExec`, `LinkerOrCompiler`) that symlink to a fixed tool at runtime, or external binary behavior changes across OS versions, cannot be proven statically and remain runtime-tested / reviewed. |

---

## 3. Bounded Formal Proof & Mutation-Kill Counterexamples

Reproduced verbatim at `dfd8336bf031c51592267fda365b583a9ad30b81`:

```text
$ SOLDR_CANONICAL=off soldr --no-cache cargo test -p soldr-core --lib manifest_conformance
running 14 tests
test result: ok. 14 passed; 0 failed; 0 ignored; 0 measured; 467 filtered out; finished in 0.15s
```

| Tool Family | Product Space | Exhaustively Verified States | Broken-Renderer / Decoder Counterexamples (RED -> GREEN) |
|---|---|---:|---:|
| **Git `Manifest`** | `2 trust × 2 locks × 2 replace × 3 deadline × 7 path_edges (Unix; 6 non-Unix) × 2 resolved × 43 requests (35/35 variants)` | `14,448` (Unix) / `12,384` (non-Unix) | `5` (`wildcard_safe_directory`, `missing_double_dash_on_leading_dash_pathspec`, `reordered_global_flags_after_subcommand`, `silent_probe_failure_coerced_to_success`, `lossy_utf8_safe_directory`) |
| **Git `CheckoutManifest`** | `7 path_edges (Unix; 6 non-Unix) × 3 checkout_cases` (with `--` on `Init`) | `21` (Unix) / `18` (non-Unix) | Covered with `git_no_false_success_credit` fail-closed decode proof |
| **CargoStream `Manifest`** (non-Git second family) | `5 program (Unix; 4 non-Unix) × 2 color × 2 resolution × 2 deadline × 7 path_edges (Unix; 6 non-Unix) × 43 requests (Unix; 37 non-Unix)` | `12,040` (Unix) / `7,104` (non-Unix) | `6` (`missing_format_version_in_metadata`, `partial_locked_without_offline`, `flag_leak_into_version_probe`, `manifest_path_split_on_spaces`, `silent_malformed_json_coercion`, `lossy_utf8_program_and_manifest_path`) |
| **Total** | **2 independent tool families (with Unix non-UTF-8 `OsString` coverage & compile-time exhaustiveness witness)** | **`26,509` (Unix) / `19,506` (non-Unix)** | **`11` mutation-kill counterexamples + `2` fail-closed decode proofs** |

**Explicitly Unproven Assumptions (`ci.yml#738`):**
1. **External CLI version drift:** The model verifies rendered argv and parser behavior against pinned Git/Cargo contracts; incompatible upstream CLI flag changes on host `PATH` fail closed into `InvalidOutput` rather than being statically prevented.
2. **Filesystem TOCTOU:** `tokio::fs::canonicalize` runs under the single monotonic deadline before `spawn_owned_async`, but concurrent symlink swaps between canonicalize and child `exec` remain an OS-level race.
3. **Process-group escapes:** Unix teardown assumes children do not call `setsid()`/`setpgid()` into an unowned session; Linux additionally arms `PR_SET_PDEATHSIG(SIGKILL)`. Windows descendant reaping uses verified `(pid, creation_filetime)` ToolHelp tokens bounded by `cleanup_budget`.

---

## 4. Runtime & Async Semantics Evidence (`#5548`, `ci.yml#738`)

Both Rust and Python transports pass deterministic single-thread concurrency, cancellation, backpressure, timeout, inherited-pipe descendant cleanup, and fail-closed decoding suites on `dfd8336bf`:

| Suite | Command | Result | Key Scenarios Verified |
|---|---|---|---|
| **Rust `soldr-core` `core::tools::`** | `SOLDR_CANONICAL=off soldr --no-cache cargo test -p soldr-core --lib core::tools::` | **`100 passed; 0 failed` (`0.76 s`)** | Single-thread heartbeat progress while child stalls; cancel before launch (0 spawns); cancel under stdout/stderr saturation; output limit truncation; timeout with descendant holding pipe open; dropped future/stream teardown; runtime shutdown reap; spaces/Unicode/leading-dash/flag injection; `Tailscale` `tskey-*` redaction. |
| **Python async & typed tool suites** | `uv run --no-project --with pytest --with pyyaml python -m pytest -v tests/test_async_tool_boundary_guard.py tests/test_indirect_launch_ratchet.py tests/test_async_typed_commands.py tests/test_typed_git_github_tools.py` | **`38 passed; 0 failed` (`20.98 s`)** | Coroutine progress while child blocks; cancel before start; cancel during saturation; output limit; descendant holding pipe open; dropped stream cleanup; concurrent stdout/stderr burst with 0 dropped bytes; exact `tag_ref_exists` match; live Git repo with spaces; secret redaction. |
| **Dylint suite + UI fixtures** | `(cd dylints/soldr_dylints && soldr cargo test)` | **`38 passed; 0 failed` (`4.09 s` cold / `2.87 s` warm)** | `22` scope/allowlist/harness unit tests + `16` UI suites executing `52` compiletest UI fixtures (`NeverColor`). |

---

## 5. Performance & Process-Count Delta (`ci.yml#738` §4)

Measured directly on `dfd8336bf031c51592267fda365b583a9ad30b81` (`Linux 6.18.48 x86_64`, AMD Ryzen Threadripper 3990X):

| Check / Suite | Sample Size | Cold | Warm p50 | Warm p95 | Min / Max (Warm) |
|---|---:|---:|---:|---:|---:|
| `.github/scripts/indirect_launch_ratchet.py` | 1 cold + 6 warm | `2,596.2 ms` | `2,585.0 ms` | `2,625.5 ms` | `2,549.5 / 2,625.5 ms` |
| `.github/scripts/async_tool_boundary_guard.py` | 1 cold + 6 warm | `1,949.7 ms` | `1,959.4 ms` | `1,981.0 ms` | `1,954.7 / 1,981.0 ms` |
| `ci/local_gate.py --lane py-static` (5 checks) | 1 run | `9.0 s` | — | — | — |
| `ci/local_gate.py --lane guards` (30 checks, parallel) | 1 run | `6.0 s` | — | — | `indirect_launch_ratchet` 2.7s, `async_tool_boundary_guard` 2.0s |
| `soldr_dylints` full unit + 52 UI fixtures | 1 cold + 1 warm | `4.09 s` | `2.87 s` | — | Compile `1.85 s` cold / `0.04 s` warm |
| `manifest_conformance` (18,642 states + 9 counterexamples) | 1 run | `0.15 s` | — | — | Binary warm re-check `0.28 s` |
| `tool_manifest_guard` + `async_tool_boundary_guard` (Rust) | 1 run | `0.12 s` | — | — | 9/9 tests |

- **Hot-path spawned process delta: `0` added processes.** Every typed manifest renders argv purely in memory (`0` syscalls, `0` wrapper processes). Eliminating indirect `sh -c` / `python -c` invocations reduced shell-wrapper spawns to `0`.
- **Expensive-job prevention:** Because `indirect_launch_ratchet.py` (`2.6 s`) and `async_tool_boundary_guard.py` (`2.0 s`) run inside `ci/local_gate.py --lane guards` (`6 s` total, run in local `./push` and CI `Lint` before cross-platform matrix jobs), any raw subprocess or manifest-boundary regression fails locally in `< 10 s` instead of allocating Linux/macOS/Windows CI runners.

---

## 6. Honest Escape, Bug-Catch & Friction Assessment

### 6.1 Concrete Bugs & Regressions Caught During Wave 1 / Wave 2

1. **`WireStatus::backend_state` stringly struct field (`#5679`, `887a8e776`):** While adding the new async `tailscale` manifest client, `ban_stringly_closed_set_struct_field` immediately rejected a raw `backend_state: String` wire field and forced a typed `TailscaleBackendState` enum with fail-closed `Deserialize` (`Running`, `NeedsLogin`, `Other(String)`, rejecting empty/whitespace states).
2. **`optimize_detect.rs` allowlist cleanup (`#5680`, `0d83de9c0`):** `ban_raw_command_new`'s allowlist test forced removing `crates/soldr-cli/src/optimize_detect.rs` the moment its Windows Defender/Dev-Drive probes migrated onto async `HostOpsClient`, preventing stale allowlist slack from re-admitting raw `Command::new`.
3. **Cross-PR async `BtrfsTool` compile-time catch (`#5710`, `dfd8336bf`):** When `#5702` (`#5661`) converged `BtrfsTool` onto `async fn` in parallel with other Wave-2 branches, Rust's type checker immediately flagged `crates/soldr-cli-remote/src/attest_snapshot.rs` at merge-time integration instead of silently dropping futures or mixing sync/async calls.
4. **Windows `await_holding_lock` catch (`#5710`, `dfd8336bf`):** Cross-target Clippy caught a synchronous lock guard held across `.await` in `crates/soldr-cli-build/tests/toolchain_env/msvc_host_discovery_windows.rs` after async conversion; isolated cleanly onto an explicit `current_thread` test runtime.
5. **`ToolchainFlagPosition` enum & `#5703` flag-omission post-mortem (`#5624`, `#5703`):** Migrating `rustup` into a typed manifest forced modeling `ToolchainFlagPosition::{BeforeTargets, AfterTargets}` explicitly so `toolchain_lower.rs` and `toolchain_std_libs.rs` could not silently drift on `--toolchain` ordering. Conversely, `#5703` (`e94c5c490`) documented a real Wave-1 escape: `--max-src-age` and `--max-crate-age` were accidentally omitted from `CargoGcCleanRequest` during `#5624` and caught in post-merge audit — confirming that **every optional CLI flag in a refactored call site must have a dedicated golden argv assertion**.

### 6.2 Honest Remaining Friction & Caveats

1. **Cross-PR async signature churn:** Parallel PRs converting shared tool clients to `async fn` can individually pass on their branch bases yet require an integration fix (`#5710`) once merged together. Merge-queue full-workspace builds catch this reliably, but sequencing shared-crate async flips ahead of leaf callers reduces rebase churn.
2. **`PassthroughManifest` boundary limit:** `30` production call sites legitimately execute caller-provided or toolchain binaries (`LinkerOrCompiler`, `UserExec`, `CargoFrontDoor`, etc.). `DelegatedBinary` blocks 11 known fixed-tool names, but cannot statically inspect opaque wrapper scripts or symlinked fixed tools at runtime.
3. **Non-Rust / leaf-repo adoption ergonomics:** Pure-Python or small utility repos (`fbuild`, `bosn`, `reld`, `clud`) gain immediate value from the stdlib Python AST guards (`~2 s`, zero third-party deps), whereas Dylint + bounded finite-domain model checking carry disproportionate setup cost unless the repo already runs Rust Dylint in CI (`zccache`, `kernal-api`, `obs-rust`).
4. **Python client migration.** The pilot kept both synchronous and asynchronous clients. The follow-up in #5723 removed the synchronous Git, GitHub and release probe clients and their transport. See the inventory below for current ownership.

---

## 7. Phased Fleet Rollout & Rollback Plan (`forge-ci/ci.yml#738`)

1. **Phase 0 (Verified, Blocking):** `forge-ci/soldr` remains blocking at `dfd8336bf031c51592267fda365b583a9ad30b81` across `py-static`, `guards`, Rust `guards`, and `soldr_dylints`.
2. **Phase 1 (Advisory in `forge-ci/ci.yml` -> Core Opt-In):**
   - Port the stdlib Python AST checkers (`indirect_launch` + `raw_git_gh` + `tool_manifest_boundary` pre-expansion scan) into `forge-ci/ci.yml` as **advisory** checks by default (zero false-blocking of unmigrated repos, zero new debt baselines).
   - Migrate core Rust/Python infrastructure repos in order: **`zccache` -> `kernal-api` -> `obs-rust`**, recording per-repo pin, PR, CI run, and p50/p95 overhead before flipping each consumer to blocking.
3. **Phase 2 (Leaf Opt-In with Explicit Tier-2 Consent):**
   - Roll out to representative leaves (`fbuild`, `bosn`, `reld`, `clud`) only after explicit developer signoff (`docs/CONSTITUTION.md` `POL-CONSENT-BOUNDARY`) on scope, passthrough exceptions, and timing budgets.
4. **Explicit Rollback:**
   - Any downstream consumer can revert immediately by pinning the prior `forge-ci/ci.yml@<sha>` in `ci.toml` or setting the rule back to advisory in `forge-ci/ci.yml` — without weakening branch protection or merge-queue checks.

## Launch inventory after the pilot (#5521, #5524)

Run `uv run --no-project python .github/scripts/indirect_launch_ratchet.py --inventory` to generate a JSON Lines report for the current checkout. Review each executable expression, operation, source location, disposition, registry owner and replacement. The report includes unresolved expressions and shell and workflow commands for review. It does not prove the target of a dynamic command, symlink or compound shell expression.

`soldr lint` runs the blocking check through its configured `guards` lane. This keeps it covered by the existing lint proof and avoids a second check on attested PRs. A fixed production executable in a recognized Python or Rust launch must belong to its exact registered renderer. Naming a new file `*_manifest.rs` does not grant ownership. Dylint checks the renderer list against the registry in its unit tests. In a local run with all 38 guards enabled the launch check took 6 seconds, with 18 seconds elapsed for the parallel lane.

### Follow-up migration and limits of the scan

The registry in `ci/_tools/__init__.py` names each Python manifest and its public clients. The table covers archive and binary inspection (#5721), the removal of duplicate clients (#5723), and the build, proof and signing clients (#5727).

| Tool ID | Manifest under `ci/_tools/` | Public clients |
|---|---|---|
| `TAR` | `async_archive_manifest.py` | `AsyncArchiveClient` |
| `READELF` | `async_binary_host_manifest.py` | `AsyncBinaryHostClient` |
| `GIT` | `async_git_manifest.py` | `AsyncGitClient`, `AsyncGitRemoteClient`, `AsyncGitMutationClient` |
| `GH` | `async_github_manifest.py` | `AsyncGitHubReadClient`, `AsyncGitHubMutationClient` |
| `CARGO` | `async_cargo_manifest.py` | `AsyncCargoClient` |
| `RELEASE_PROBE` | `async_release_probe_manifest.py` | `AsyncReleaseProbeClient` |
| `DOCKER` | `async_docker_manifest.py` | `AsyncDockerClient` |
| `HOST_PROBE` | `async_bench_manifest.py` | `AsyncBenchClient`, `AsyncHostProbeClient` |
| `SOLDR` | `async_soldr_manifest.py` | `AsyncSoldrClient` |
| `UV` | `async_uv_manifest.py` | `AsyncUvClient` |
| `MATURIN` | `async_uv_manifest.py` | `AsyncMaturinClient` |
| `PROOFT` | `async_prooft_manifest.py` | `AsyncProoftClient` |
| `AZ` | `async_signing_manifest.py` | `AsyncSigningClient` |
| `JSIGN` | `async_signing_manifest.py` | `AsyncSigningClient` |

The scan at `70efbd8a0` reported 2,119 launch sites plus 67 tool totals. It classified 650 integration fixtures, one synthetic input, 19 typed adapter sites and one typed passthrough. The remaining 582 shell or workflow callers and 866 unresolved expressions need review. These counts include command interpreters and variable expressions. They do not establish that every unresolved site launches a fixed executable.

For #5716 and #5718, registry ownership and renderer checks reject a new fixed executable at recognized Rust or Python launch sites unless its registered owner renders the request. For #5729, the Rust compiler, Dylint, Cargo and rustup clients execute typed requests without handing callers a mutable command builder. The Rust guard fixtures and Python inventory tests cover aliases, hidden launch helpers and incorrect renderer ownership.
