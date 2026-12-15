---
name: cargo-cache-internals
description: Expert reference and read-only diagnostic playbook for Cargo 1.98–1.100+ `$CARGO_HOME/.global-cache` SQLite internals, `.fingerprint/` anatomy, classic vs `build-dir-new-layout`, `.d` dep-info rewriting, and bidirectional Cargo-vs-Soldr cache-materialization audits (soldr#5037).
---

# Cargo Cache Internals & Materialization Diagnostics

Use this skill whenever diagnosing Rust cache misses, cross-worktree seeding (`#4636`, `#5027`), build-dir metadata thrash (`#5025`), or materialized P2P cache blocks (`#5035`).

## Hard Rules

1. **Read-only inspection default:** Always open `$CARGO_HOME/.global-cache` with SQLite URI `?mode=ro` (or `crates/soldr-cache/src/cache_lib/sqlite_open.rs::open_read_only`) and a busy timeout so inspection is safe alongside live Cargo builds and `-Zgc`. Never mutate `.global-cache` while Cargo runs.
2. **Materialization invariants (`#4382`):** Reflink-first (`crates/soldr-cache/src/cache_lib/reflink_tree.rs`), copy fallback, **never hardlinks** into `target/` (Cargo and rustc rewrite outputs in place), restore writable permissions (`mode | 0o200`), and commit `.fingerprint/<unit>` **atomically last** (`crates/soldr-cli/src/cargo_front_door/cook_sibling_seed.rs`).
3. **Never run bare `cargo`/`rustc`:** Always run builds and diagnostics through `soldr cargo ...` / `soldr rustc ...`.

## 1. `$CARGO_HOME/.global-cache` SQLite Schema (Verified Live on Cargo 1.100.1)

| Table | Key Columns | Purpose |
|---|---|---|
| `global_data` | `last_auto_gc INTEGER NOT NULL` | Last automatic Cargo GC Unix timestamp |
| `registry_index` | `id PK`, `name TEXT UNIQUE`, `timestamp INTEGER` | Registry hash dir under `$CARGO_HOME/registry/index/` (e.g. `index.crates.io-1949cf8c6b5b557f`) |
| `registry_crate` | `(registry_id, name) PK`, `size`, `timestamp` | Downloaded `.crate` tarballs under `$CARGO_HOME/registry/cache/<index>/` |
| `registry_src` | `(registry_id, name) PK`, `size`, `timestamp` | Extracted `<crate>-<version>` dirs under `$CARGO_HOME/registry/src/<index>/` (`soldr-cache::cargo_global_cache::read_registry_src_last_used`) |
| `git_db` | `id PK`, `name TEXT UNIQUE`, `timestamp` | Bare git repos under `$CARGO_HOME/git/db/` |
| `git_checkout` | `(git_id, name) PK`, `size`, `timestamp` | Checked-out revisions under `$CARGO_HOME/git/checkouts/<repo>-<hash>/<rev>` (`read_git_checkout_last_used`) |

**Common trap (`#4402` `$CARGO_HOME` split):** Cargo refreshes `timestamp` in `.global-cache` on every build, whereas filesystem directory mtimes stay frozen at extraction time. If two invocations resolve different `$CARGO_HOME` paths, registry source paths and `.d` dep-info lines diverge, causing full rebuilds.

## 2. `.fingerprint/<pkg>-<hash>/` Anatomy & Freshness Rules

Every Cargo unit under `target/<profile>/.fingerprint/<pkg>-<hash>/` contains:

- `invoked.timestamp` — written when the unit starts; Cargo compares source/dep mtimes against this timestamp.
- `<target>-<name>` (e.g. `lib-soldr_cli`, `bin-soldr`, `build-script-build-script-build`) — hex fingerprint hash file.
- `<target>-<name>.json` — JSON metadata (`rustc`, `features`, `declared_features`, `target`, `profile`, `path`, `deps`, `local`, `rustflags`, `metadata`, `config`, `compile_kind`).
- `dep-<target>-<name>` — binary encoded dep-info file listing every source/header/env input (`Precalculated`, `MtimeBased`, or `Checksum` under `-Z checksum-freshness`).
- `run-build-script-build-script-build` / `output` — `cargo:rerun-if-changed`, `cargo:rerun-if-env-changed`, and `cargo:rustc-*` directives from `build.rs`.

**Why `actions/checkout` invalidates everything:** Fresh checkouts reset file mtimes to checkout time, making every `MtimeBased` entry dirty unless content-verified mtime replay (`crates/soldr-cache/src/cache_lib/load_replay.rs`) restores original timestamps when file digests match.

## 3. Build Directory Layouts: Classic vs `build-dir-new-layout`

| Artifact | Classic Layout | `build-dir-new-layout` (`#5025`, `#5027`) |
|---|---|---|
| Crate `.rlib`/`.rmeta` | `target/<profile>/deps/` | `target/<profile>/build/<pkg>/<hash>/out/` |
| Fingerprints | `target/<profile>/.fingerprint/<pkg>-<hash>/` | `target/<profile>/.fingerprint/<pkg>-<hash>/` (or per-unit build dir) |
| Build script `OUT_DIR` | `target/<profile>/build/<pkg>-<hash>/out/` | `target/<profile>/build/<pkg>/<hash>/out/` |
| Build script binary | `target/<profile>/build/<pkg>-<hash>/build-script-build` | `target/<profile>/build/<pkg>/<hash>/out/build_script_build` (`#4910`) |
| `.d` dep-info | Make-escaped absolute paths | Make-escaped absolute paths (must rewrite old `OUT_DIR` and `target/` prefix before committing `.fingerprint/`) |

## 4. Bidirectional Diagnostic Playbook

1. **Inspect layout & freshness read-only:**
   ```bash
   uv run --no-project --python 3.13 python docs/skills/cargo-cache-internals/inspect_cargo_cache.py \
     --target-dir target --cargo-home "${CARGO_HOME:-$HOME/.cargo}" --json
   ```
2. **Capture Cargo's exact dirty reasons:**
   ```bash
   CARGO_LOG=cargo::core::compiler::fingerprint=info soldr cargo check --workspace
   ```
   Parse with `crates/soldr-cli/src/cargo_front_door/fingerprint_noise.rs` or `soldr cache audit --forward|--reverse --json` (`#5035`).
3. **Inspect Soldr/zccache verdicts and timings:**
   ```bash
   soldr logs paths --json
   soldr logs timings --json
   ```

### Dirty-Reason Decision Tree

| Cargo `dirty:` message | Root cause | Fix |
|---|---|---|
| `mtime` / `file ... is newer than ...` | Mtime skew after checkout or copy materialization | Run content-verified mtime replay (`load_replay.rs`) |
| `the precalculated components have changed` | `RUSTFLAGS`, features, toolchain, or `OUT_DIR` mismatch | Diff `verdict::policy` / `soldr verdict explain` and `.fingerprint/*.json` |
| `env var <K> changed` | `rerun-if-env-changed` saw a different value | Check `EnvKey` classification and path normalization |
| `failed to read ...` / leaked old target path | Unrewritten `.d` dep-info or stale `OUT_DIR` path | Verify `.d` path rewrite and `.fingerprint` committed last (`cook_sibling_seed.rs`) |
| Cargo `dirty` while zccache `HIT` (reverse anomaly) | Cargo fingerprint includes noise zccache normalized away | Investigate `.fingerprint` vs `compile_journal.jsonl` via `cargo_state_audit.rs` |
