---
name: soldr-no-stringly
description: Enforce typed boundaries across Rust, Python, and GitHub Actions YAML in forge-ci/soldr — EnvKey, SoldrError, TargetTriple, lint_stringly (STR001-STR005), PY-002/PY-003, basedpyright strict, env_flag_boundary, and two-stage YAML planners (GEN-043, GEN-043h, EXPR-001..004).
---

# soldr-no-stringly

Closed sets, environment flags, subprocess capture, and CI gate logic in
`forge-ci/soldr` are typed internally and parsed/serialized only at boundaries.

## 1. Rust boundaries

- **`EnvKey` (`crates/soldr-core/src/core/env_keys.rs` + `docs/env.json`):**
  every process or child env access goes through `EnvKey::X.get_os()`,
  `cmd.env_key(...)`, or `cmd.env_remove_key(...)`. Raw `std::env::var` or
  `.env(...)` is rejected by `.github/scripts/env_access_ratchet.py` (ENV-002).
- **Boolean env flags (`soldr_core::core::env_flag`):** never write local
  `"1" | "true"` or `"0" | "false"` alternations; use `env_flag::flag`,
  `!env_flag::is_off_value`, or `env_flag::foreign_flag` (guarded by
  `.github/scripts/env_flag_boundary.py`).
- **`SoldrError`:** return structured error variants rather than ad-hoc string
  matching on error text.
- **`TargetTriple` & canonical targets:** resolve targets through typed triple
  types and `ci/canonical-targets.json` rather than substring matching on triple
  names.

## 2. Python boundaries (`STR001`–`STR005`, `PY-002`, `PY-003`, `basedpyright`)

- **Closed sets (`lint_stringly.py`):**
  - `STR001`: never compare tag-like string literals (`== "red"`, `in ("a", "b")`)
    outside `main`, `parse_*`, or `# stringly: edge` functions — parse into an
    `Enum` at the boundary and compare enum members internally.
  - `STR002`: never annotate closed-set dataclass/NamedTuple/TypedDict fields
    (`mode`, `kind`, `state`, `status`, `phase`, `tier`, `policy`, `reason`,
    `outcome`, `result`, `verdict`, `trust`, `severity`, `action`, `role`) as
    `str` — use an `Enum`.
  - `STR003`: read `MyEnum.X.value` / `.name` only inside `main`, `parse_*`, or
    `# stringly: edge` functions (`EnvKey` is exempt).
  - `STR004`: never use `Literal["a", "b", ...]` with 2+ strings — use `Enum`.
  - `STR005`: never use `StrEnum` or `(str, Enum)` — use plain `class X(Enum):`.
- **Typed records & subprocesses (`soldr lint --only py-policy`):**
  - `PY-002`: use `@dataclass(frozen=True)` and `Enum`; avoid `dict[...]` and
    heterogeneous `tuple[...]` in return types and dataclass fields.
  - `PY-003`: never call `subprocess.run(..., capture_output=True)` or use
    `subprocess.PIPE`; always use `soldr._process.run_captured`.
- **Typed env & flags (`soldr._env`):**
  - Import as `import soldr._env as _env` and `from soldr._env import EnvKey`
    (never `from soldr import _env`, which fails `basedpyright` private-usage
    checks).
  - Never call `os.environ` or `os.getenv` directly (`env_access_ratchet.py`).
  - Use `_env.flag(EnvKey.*)`, `_env.flag_value(...)`, `_env.is_off_value(...)`,
    or `_env.foreign_flag(...)` (`env_flag_boundary.py`).
- **Type checking:** pin `basedpyright==1.40.0 --baselinemode discard` (1.40.1+
  skips dot-directories like `.github/` and `.claude/`). Keep `match` blocks
  exhaustive (`reportMatchNotExhaustive = "error"`).

## 3. GitHub Actions YAML (`GEN-043` / `EXPR-001..004`)

Do not stack multi-clause boolean logic, `fromJSON(...)` expressions, or target
exclusion chains inside workflow `if:` lines. Use the two-stage typed Python
planner pattern (`ci_plan.py`, `release_plan.py`):

1. A `plan` step computes flat boolean outputs and enriched matrix JSON.
2. Thin gate jobs run `gate --stage <stage>` against `NEEDS_JSON` + `PLAN_JSON`
   and emit single-boolean `allow_<job>` outputs so downstream `if:` expressions
   stay one flat check.
3. Values make no inline choice `cond && A || B` (`GEN-043h`: `runs-on`,
   `timeout-minutes`, `strategy`, `env`, `with`, `run`). Read a planner field or
   look up a table the planner emits, such as `runner-map` from `forge_route.py`:
   `fromJSON(needs.route.outputs.runner-map || '{}')[matrix.runner] || matrix.runner`.
   A plain default `a || b` is fine. Pass raw inputs to scripts for CLI flags.

## 4. Local verification commands

```bash
uv run --no-project python .github/scripts/lint_stringly.py
uv run --no-project python .github/scripts/env_access_ratchet.py
uv run --no-project python .github/scripts/env_flag_boundary.py
soldr lint --just-python --check
```
