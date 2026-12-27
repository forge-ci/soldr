---
type: concept
title: "Zero-Stringly Values: Parse at the Edge, Enums Internally"
description: "Ban stringly-typed closed sets, hand-rolled env-flag parsers, and untyped dicts across Rust, Python, and YAML"
sources: "forge-ci/soldr#2740, forge-ci/soldr#4200, forge-ci/soldr#4856, forge-ci/soldr#5131, forge-ci/soldr#5136, forge-ci/soldr#5412, forge-ci/soldr#5549"
status: active
---

# Zero-Stringly Values: Parse at the Edge, Enums Internally

## The trap

Passing raw strings (`"minimal"`, `"true"`, `"x86_64-pc-windows-msvc"`, `"SOLDR_CACHE_DIR"`, `"error"`) across internal function boundaries, dataclasses, match arms, and `os.environ` lookups. Every consumer re-implements its own spelling set, typos compile/run silently, and a new variant cannot be exhaustively checked by the compiler or type checker.

## How it showed up

- **`soldr#2740` (5 conflicting truthy parsers):** hand-rolled env-flag checks disagreed across crates — `SOLDR_USE_SYSTEM_CMAKE=false` *enabled* the bypass and `ZCCACHE_DISABLE=off` *disabled* the cache.
- **`soldr#5131` (Python CI scripts):** workflow scripts compared raw strings (`mode == "full"`, `status in ("success", "skipped")`) and passed raw dicts across helper functions, letting subtle status-string mismatches slip through code review.
- **`soldr#5136` (`SoldrError::Other` sprawl):** unstructured string errors bypassed structured recovery paths and made error handling fragile across crates.

## The rule

Parse external inputs **once at the boundary** (`main`, `parse_*`, `# stringly: edge`, CLI arg parsers, serde/proto deserializers) into closed-set enums or domain types, and keep internal code strictly typed:

- **Rust:** use `TargetTriple` (`crates/soldr-core/src/core/target_triple.rs`), `EnvKey` (`crates/soldr-core/src/core/env_keys.rs`), canonical `env_flag` (`crates/soldr-core/src/core/env_flag.rs`), and structured `SoldrError` variants (never grow `SoldrError::Other`).
- **Python:** use plain `Enum` (never `StrEnum` or multi-member `Literal`), typed dataclasses (`PY-002`), and `soldr._env` + `EnvKey` (`src/soldr/_env.py`) for every env read/write and boolean flag check.
- **YAML:** delegate multi-clause string/event logic to typed Python planners (see [`two-stage-workflow-gates.md`](two-stage-workflow-gates.md)).

## Checks

- [`.github/scripts/lint_stringly.py`](../../.github/scripts/lint_stringly.py) (`STR001`–`STR005` shrink-only ratchet via `ci/python-stringly-baseline.json`).
- [`.github/scripts/env_flag_boundary.py`](../../.github/scripts/env_flag_boundary.py) (Rust + Python canonical env-flag boundary).
- [`.github/scripts/env_access_ratchet.py`](../../.github/scripts/env_access_ratchet.py) (`ENV-002`, raw `os.environ` allowed only in [`src/soldr/_env.py`](../../src/soldr/_env.py)).
- [`crates/soldr-cli/tests/guards/env_registry_guard.rs`](../../crates/soldr-cli/tests/guards/env_registry_guard.rs) (`GEN-035` Rust `EnvKey` <-> `docs/env.json` sync).
- [`crates/soldr-cli/tests/guards/soldr_error_other_ratchet.rs`](../../crates/soldr-cli/tests/guards/soldr_error_other_ratchet.rs) (bidirectional shrink-only `SoldrError::Other` ratchet, pinned at `0` in 10 of 12 workspace crates including `soldr-core`, `soldr-cli-build`, `soldr-daemon`, `soldr-cache`, and `soldr-platform`).
- `ci-lint py lint` (`PY-002` typed records, `PY-003` subprocess capture) + `basedpyright` strict mode.
