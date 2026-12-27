# Bounded Formal Verification Pilot: Typed Tool Manifests (`git` & `cargo_stream`)

Tracks `forge-ci/soldr#5660` (Part A), parent `forge-ci/soldr#5511`, feeding `forge-ci/soldr#5461` and `forge-ci/ci.yml#737` / `#738`.

## Goal

Prove that typed `ToolManifest::render` implementations satisfy strict protocol-safety invariants across their **entire finite option/request/path-edge product space** — not just hand-picked golden examples — and demonstrate generality across **two distinct tool families**:

1. **Git (`crates/soldr-core/src/core/tools/git/manifest_conformance_tests.rs`)**: read-only repository probes (`Manifest`) and network/write shallow checkouts (`CheckoutManifest`).
2. **Cargo streaming (`crates/soldr-core/src/core/tools/cargo_stream/manifest_conformance_tests.rs`)**: non-Git async streaming client (`CargoStreamClient` / `Manifest`), disproving Git-specific verification assumptions.

## Finite State Spaces

### 1. Git (`Manifest` + `CheckoutManifest`)

| Dimension | Cardinality | Values |
|---|---:|---|
| `RepositoryTrust` | 2 | `GitDefault`, `Workspace` |
| `OptionalLocks` | 2 | `Disabled`, `GitDefault` |
| `ReplaceObjects` | 2 | `GitDefault`, `Disabled` |
| `ProbeDeadline` | 3 | `Standard`, `Attestation`, `Network` |
| `RootPathEdgeCase` | 6 (Unix) / 5 (Win) | `.`, spaces, `-leading-dash-repo`, Unicode (`répô-ünîcödé/日本語`), nested `a/b/c`, raw non-UTF-8 `OsString` (Unix) |
| `ResolvedTrust` | 2 | `None`, `Some(root)` |
| `GitRequestCase` | 40 | All 33 `manifest::Request` variants + adversarial pathspecs (`-leading-dash.rs`, `--all`, spaces, Unicode), submodule toggles, diff targets, parent limits |

- **Total `Manifest` states exhaustively checked:** `2 × 2 × 2 × 3 × 6 × 2 × 40 = 11,520` on Unix (`9,600` on Windows).
- **Total `CheckoutManifest` states exhaustively checked:** `6 × 3 = 18` on Unix (`15` on Windows).

### 2. Cargo Stream (`cargo_stream::manifest::Manifest`)

| Dimension | Cardinality | Values |
|---|---:|---|
| `CargoProgram` | 4 (Unix) / 3 (Win) | `PathCargo`, `/opt/rust/bin/cargo`, spaced + leading-dash path, raw non-UTF-8 path (Unix) |
| `CargoColor` | 2 | `Never`, `Always` |
| `CargoResolutionMode` | 2 | `Default`, `LockedOffline` |
| `Deadline` | 2 | `wait::PROBE`, `42s` |
| `RootPathEdgeCase` | 6 (Unix) / 5 (Win) | `.`, spaces, `-leading-dash-ws`, Unicode, nested, raw non-UTF-8 (Unix) |
| `CargoRequestCase` | 37 (Unix) / 31 (Win) | `Version`, `Tree` (`manifest_path × depth`), `Metadata` (`manifest_path × no_deps`) |

- **Total `cargo_stream` states exhaustively checked:** `4 × 2 × 2 × 2 × 6 × 37 = 7,104` on Unix (`3,720` on Windows).

## Formally Verified Invariants

Every state in both finite product spaces is checked against five invariants:

1. **Totality & Determinism:** Rendering any valid `(Options, Root, Request)` never panics and yields identical `(program, args, current_dir, envs, deadline)` across repeated invocations.
2. **Executable Identity:**
   - Git: `program == "git"` unconditionally; `current_dir == Some(root)` for read-only probes.
   - CargoStream: `program == "cargo"` iff `CargoProgram::PathCargo`, or exact OS-native path bytes iff `CargoProgram::Explicit(p)` (no shell wrapper, no lossy UTF-8 coercion).
3. **Ordered Flag & Argument Boundaries:**
   - Git: global flags strictly precede the closed-set subcommand; `safe.directory=<exact_os_native_path>` is NEVER `*`; `--` precedes pathspecs (`UntrackedPaths`) and terminates `ChangedPaths` / `Metadata`; `--end-of-options` precedes user revisions in `rev-parse`.
   - CargoStream: `Version` emits strictly `["--version"]`; `Tree` / `Metadata` emit exact ordered subcommand + `--format-version 1` (for `Metadata`) + `--color <val>` + paired `--manifest-path <exact_os_native_path>` + `--depth <n>` / `--no-deps`.
4. **Option Provenance:**
   - Git: `--no-optional-locks` appears iff `OptionalLocks::Disabled`, at most once, strictly before the subcommand; `GIT_NO_REPLACE_OBJECTS=1` appears iff `ReplaceObjects::Disabled`.
   - CargoStream: `--locked` and `--offline` appear as an indivisible adjacent pair iff `CargoResolutionMode::LockedOffline` on `Tree`/`Metadata`, never on `Version` or `Default`.
5. **No False Success Credit:** Nonzero exit codes, missing executables, cancelled tokens, flag-injection inputs, and malformed/unterminated stdout/JSON payloads NEVER coerce to `Ok(...)`.

## Mutation-Kill Counterexample Suite

Both families include deliberately broken renderer and decoder negative tests verifying that the model checker fails **RED** when an invariant is violated and passes **GREEN** on the real manifests:

- **Git counterexamples:**
  - `counterexample_catches_wildcard_safe_directory` (`safe.directory=*`)
  - `counterexample_catches_missing_double_dash_on_leading_dash_pathspec` (missing `--` before `-leading-dash.rs`)
  - `counterexample_catches_reordered_global_flags_after_subcommand` (`--no-optional-locks` after `status`)
  - `counterexample_catches_silent_probe_failure_coerced_to_success` (exit 128 coerced to `Ok(WorktreeState::Clean)`)
- **CargoStream counterexamples:**
  - `counterexample_catches_missing_format_version_in_metadata` (omitted `--format-version 1`)
  - `counterexample_catches_partial_locked_without_offline` (`--locked` without `--offline`)
  - `counterexample_catches_flag_leak_into_version_probe` (`--color never` leaked into `--version`)
  - `counterexample_catches_manifest_path_split_on_spaces` (spaced `--manifest-path` split into multiple args)
  - `counterexample_catches_silent_malformed_json_coercion` (corrupt JSON coerced to empty `Ok(CargoMetadataSummary)`)

## Running Locally

```bash
SOLDR_CANONICAL=off soldr --no-cache cargo test -p soldr-core --lib manifest_conformance
```
