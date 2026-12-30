#!/usr/bin/env python3
"""Reproducible full-repo command-invocation inventory (soldr#5521, soldr#5719).

Scans every executable surface in the repository (excluding ``_vender/**``):
- Rust production sources (``crates/*/src/**/*.rs``)
- Rust build scripts (``crates/**/build.rs``)
- Dylint rules & UI tests (``dylints/**/*.rs``)
- Rust test suites & ``#[cfg(test)]`` blocks
- Python production modules (``src/``, ``ci/``, ``.github/scripts/``,
  ``.github/actions/``, ``tools/``, ``.claude/hooks/``, ``bench/``, ``scripts/``)
- Python tests (``tests/``, ``.github/scripts/test_*.py``, ``ci/test_*.py``)
- Root extensionless scripts (``install``, ``lint``, ``test``, ``clean``, ``push``)
- Shell scripts (``.github/scripts/*.sh``, ``ci/**/*.sh``, ``scripts/*.sh``,
  ``bench/**/*.sh``, ``perf/**/*.sh``, ``examples/**/*.sh``, ``install.sh``)
- Workflow & composite action YAML (``.github/workflows/*.yml``,
  ``.github/actions/*/action.yml``, ``action.yml``)

Emits deterministic, sorted records containing:
``(path, line, surface, tool_family, classification, owner, disposition)``
using #5521's exact six classifications:
``typed_adapter``, ``untyped_policy_caller``, ``real_integration_fixture``,
``synthetic_test_data``, ``pass_through``, and ``unresolved``.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import argparse
import ast
import json
import re
import sys
from collections import Counter
from dataclasses import dataclass
from enum import Enum
from pathlib import Path, PurePosixPath
from typing import NamedTuple, NewType, TypedDict, assert_never

STDLIB_PYTHON_FLOOR = (3, 11)
if sys.version_info < STDLIB_PYTHON_FLOOR:  # pragma: no cover - old runner image
    sys.exit(
        f"command_inventory.py needs Python >= "
        f"{'.'.join(map(str, STDLIB_PYTHON_FLOOR))}, got {sys.version.split()[0]}"
    )

_SCRIPTS_DIR = Path(__file__).resolve().parent
REPO_ROOT = _SCRIPTS_DIR.parents[1]
if str(_SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(_SCRIPTS_DIR))  # pyright: ignore[reportSysPathMutation]

import workflow_shell_tool_guard as _wsh  # noqa: E402  # pylint: disable=wrong-import-position

EXTENSIONLESS_ROOT_SCRIPTS: tuple[str, ...] = (
    "install",
    "lint",
    "test",
    "clean",
    "push",
)
EXTENSIONLESS_ROOT_SET: frozenset[str] = frozenset(EXTENSIONLESS_ROOT_SCRIPTS)
ROOT_SHELL_WRAPPERS: frozenset[str] = frozenset(
    {"install", "install.sh", "lint", "test", "clean", "push"}
)
PY_PROD_DIRS: tuple[str, ...] = (
    "src",
    "ci",
    ".github/scripts",
    ".github/actions",
    "tools",
    ".claude/hooks",
    "bench",
    "scripts",
)
SHELL_SCAN_GLOBS: tuple[str, ...] = (
    ".github/scripts/*.sh",
    "ci/**/*.sh",
    "scripts/*.sh",
    "bench/**/*.sh",
    "perf/**/*.sh",
    "examples/**/*.sh",
    "install.sh",
)
EXCLUDED_DIR_PARTS: frozenset[str] = frozenset(
    {"_vender", "target", ".git", "__pycache__", ".venv", "node_modules"}
)

_RUST_CMD_RE = re.compile(
    r"""\b(?:Command|ManagedCommand|CommandSpec)::new\(\s*"([^"\n]+)" """.strip()
)
_RUST_CFG_TEST_RE = re.compile(r"^\s*#\[cfg\((?:test|all\([^)]*\btest\b[^)]*\))\)\]")

_PY_EXEC_CALLEES: frozenset[str] = frozenset(
    {
        "subprocess.run",
        "subprocess.Popen",
        "subprocess.call",
        "subprocess.check_call",
        "subprocess.check_output",
        "Popen",
        "run",
        "run_captured",
        "checked_output",
        "execute_async",
        "execute_pipeline_async",
        "count_stdout_bytes_async",
        "AsyncCommandStream.spawn",
        "os.system",
        "os.popen",
        "asyncio.create_subprocess_exec",
        "create_subprocess_exec",
        "asyncio.create_subprocess_shell",
        "create_subprocess_shell",
    }
)
_PY_OS_SHELL_CALLEES: frozenset[str] = frozenset(
    {
        "os.system",
        "os.popen",
        "asyncio.create_subprocess_shell",
        "create_subprocess_shell",
    }
)
_PY_VARARG_EXEC_CALLEES: frozenset[str] = frozenset(
    {"asyncio.create_subprocess_exec", "create_subprocess_exec"}
)
_PY_INTERP_NAMES: frozenset[str] = frozenset({"python3", "python", "py"})
_SHELL_INTERP_NAMES: frozenset[str] = frozenset(
    {"bash", "dash", "zsh", "ash", "ksh", "sh", "cmd", "powershell", "pwsh"}
)
_SYS_MODULE_NAMES: frozenset[str] = frozenset({"sys"})
_EXECUTABLE_ATTRS: frozenset[str] = frozenset({"executable"})
_GIT_FAMILIES: frozenset[str] = frozenset({"git"})
_GH_FAMILIES: frozenset[str] = frozenset({"gh"})
_INTEGRATION_PY_FAMILIES: frozenset[str] = frozenset(
    {"git", "soldr", "cargo", "python", "gh"}
)
_PY_TRANSPORT_OWNERS: frozenset[str] = frozenset(
    {
        "src/soldr/_process.py",
        "src/soldr/_async_process.py",
        "src/soldr/_async_pipeline.py",
    }
)
_PRE_CHECKOUT_GIT_WORKFLOWS: frozenset[str] = frozenset(
    {".github/workflows/auto-release.yml", ".github/workflows/_ci-target-run.yml"}
)
_CONFIG_SUBSTR = "config"
_PYTHON_SHEBANG_SUBSTR = "python"
_PY_FAST_TOKENS: tuple[str, ...] = (
    "subprocess",
    "run_captured",
    "checked_output",
    "execute_async",
    "AsyncCommandStream",
    "os.system",
    "os.popen",
    "create_subprocess",
    "Popen",
    "run(",
)
_KNOWN_RUST_TOOL_FAMILIES: frozenset[str] = frozenset(
    {
        "git",
        "gh",
        "cargo",
        "rustc",
        "rustup",
        "rustfmt",
        "clippy-driver",
        "cargo-dylint",
        "cargo-nextest",
        "zstd",
        "tar",
        "curl",
        "wget",
        "docker",
        "sh",
        "bash",
        "cmd",
        "powershell",
        "pwsh",
        "python",
        "python3",
        "uv",
        "soldr",
    }
)


class JsonObject(dict[str, object]):
    """Boundary JSON mapping for deterministic serialization."""


class SurfaceKind(Enum):
    """Repository surface containing the discovered command invocation."""

    RUST_PROD = "rust_prod"
    RUST_BUILD = "rust_build"
    RUST_DYLINT = "rust_dylint"
    RUST_TEST = "rust_test"
    PYTHON_PROD = "python_prod"
    PYTHON_TEST = "python_test"
    EXTENSIONLESS_SCRIPT = "extensionless_script"
    SHELL_SCRIPT = "shell_script"
    WORKFLOW_YAML = "workflow_yaml"


class InventoryClassification(Enum):
    """Exact six #5521 command-invocation classifications."""

    TYPED_ADAPTER = "typed_adapter"
    UNTYPED_POLICY_CALLER = "untyped_policy_caller"
    REAL_INTEGRATION_FIXTURE = "real_integration_fixture"
    SYNTHETIC_TEST_DATA = "synthetic_test_data"
    PASS_THROUGH = "pass_through"
    UNRESOLVED = "unresolved"


# stringly: edge
def surface_wire(surface: SurfaceKind) -> str:
    return surface.value


# stringly: edge
def classification_wire(classification: InventoryClassification) -> str:
    return classification.value


DispositionText = NewType("DispositionText", str)


@dataclass(frozen=True)
class ClassificationDecision:
    """Typed classification, owner, and disposition for one site."""

    classification: InventoryClassification
    owner: str
    disposition: DispositionText


@dataclass(frozen=True)
class DedupKey:
    """Deduplication identity across overlapping recognizers."""

    path: str
    line: int
    tool_family: str


@dataclass(frozen=True)
class InventoryRecord:
    """One deterministic, classified command-invocation record (#5521)."""

    path: str
    line: int
    surface: SurfaceKind
    tool_family: str
    classification: InventoryClassification
    owner: str
    disposition: DispositionText

    def to_json_object(self) -> JsonObject:
        return JsonObject(
            {
                "path": self.path,
                "line": self.line,
                "surface": surface_wire(self.surface),
                "tool_family": self.tool_family,
                "classification": classification_wire(self.classification),
                "owner": self.owner,
                "disposition": self.disposition,
            }
        )


def _is_excluded(rel_path: str) -> bool:
    parts = PurePosixPath(rel_path).parts
    return any(part in EXCLUDED_DIR_PARTS for part in parts)


def _normalize_tool_family(raw_program: str) -> str:
    base = PurePosixPath(raw_program.replace("\\", "/")).name.lower()
    if base.endswith(".exe"):
        base = base[:-4]
    if base.startswith("python3.") or base in _PY_INTERP_NAMES:
        return "python"
    if base in _SHELL_INTERP_NAMES:
        return "shell"
    if base in _KNOWN_RUST_TOOL_FAMILIES:
        return base
    return base or "unknown"


def _classify_rust_site(
    rel_path: str, surface: SurfaceKind, tool_family: str
) -> ClassificationDecision:
    if surface is SurfaceKind.RUST_TEST:
        return ClassificationDecision(
            InventoryClassification.REAL_INTEGRATION_FIXTURE,
            "rust-test-suite",
            DispositionText("keep: test/fixture command invocation"),
        )
    if surface is SurfaceKind.RUST_DYLINT:
        if "/ui/" in rel_path or rel_path.endswith("_tests.rs"):
            return ClassificationDecision(
                InventoryClassification.SYNTHETIC_TEST_DATA,
                "dylints/soldr_dylints",
                DispositionText("keep: compiletest UI fixture"),
            )
        return ClassificationDecision(
            InventoryClassification.TYPED_ADAPTER,
            "dylints/soldr_dylints",
            DispositionText("keep: dylint harness/driver boundary"),
        )
    if surface is SurfaceKind.RUST_BUILD:
        if "/tests/fixtures/" in rel_path:
            return ClassificationDecision(
                InventoryClassification.REAL_INTEGRATION_FIXTURE,
                "crates/soldr-cli/tests/fixtures",
                DispositionText("keep: build.rs integration fixture"),
            )
        return ClassificationDecision(
            InventoryClassification.PASS_THROUGH,
            rel_path,
            DispositionText("keep: cargo build.rs compile-time probe"),
        )
    if rel_path.startswith("crates/soldr-core/src/core/tools/"):
        return ClassificationDecision(
            InventoryClassification.TYPED_ADAPTER,
            rel_path,
            DispositionText("keep: registered ToolManifest owner"),
        )
    if rel_path == "crates/soldr-platform/src/platform/ops/shell.rs":
        return ClassificationDecision(
            InventoryClassification.PASS_THROUGH,
            rel_path,
            DispositionText("keep: explicit platform shell passthrough owner"),
        )
    if rel_path.startswith("crates/soldr-platform/src/"):
        return ClassificationDecision(
            InventoryClassification.TYPED_ADAPTER,
            rel_path,
            DispositionText("keep: platform process/OS adapter"),
        )
    if tool_family in _GIT_FAMILIES:
        return ClassificationDecision(
            InventoryClassification.UNTYPED_POLICY_CALLER,
            "crates/soldr-core/src/core/tools/git/",
            DispositionText("migrate: route through core/tools/git ToolManifest"),
        )
    return ClassificationDecision(
        InventoryClassification.TYPED_ADAPTER,
        rel_path,
        DispositionText("keep: managed Rust runtime invocation"),
    )


def _scan_rust_file(
    rel_path: str, text: str, base_surface: SurfaceKind
) -> list[InventoryRecord]:
    records: list[InventoryRecord] = []
    in_cfg_test = False
    brace_depth = 0
    cfg_test_pending = False

    for idx, raw_line in enumerate(text.splitlines(), start=1):
        if raw_line.strip().startswith("//"):
            continue
        if base_surface is SurfaceKind.RUST_PROD:
            if _RUST_CFG_TEST_RE.match(raw_line):
                cfg_test_pending = True
            if cfg_test_pending and "{" in raw_line:
                in_cfg_test = True
                cfg_test_pending = False
                brace_depth = raw_line.count("{") - raw_line.count("}")
                if brace_depth <= 0:
                    in_cfg_test = False
            elif in_cfg_test:
                brace_depth += raw_line.count("{") - raw_line.count("}")
                if brace_depth <= 0:
                    in_cfg_test = False

        effective_surface = (
            SurfaceKind.RUST_TEST
            if (base_surface is SurfaceKind.RUST_PROD and in_cfg_test)
            else base_surface
        )
        for match in _RUST_CMD_RE.finditer(raw_line):
            tool_family = _normalize_tool_family(match.group(1))
            decision = _classify_rust_site(rel_path, effective_surface, tool_family)
            records.append(
                InventoryRecord(
                    path=rel_path,
                    line=idx,
                    surface=effective_surface,
                    tool_family=tool_family,
                    classification=decision.classification,
                    owner=decision.owner,
                    disposition=decision.disposition,
                )
            )
    return records


def _dotted_name(node: ast.expr) -> str:
    if isinstance(node, ast.Name):
        return node.id
    if isinstance(node, ast.Attribute):
        parent = _dotted_name(node.value)
        return f"{parent}.{node.attr}" if parent else node.attr
    return ""


def _py_first_program(call: ast.Call) -> str | None:
    callee = _dotted_name(call.func)
    if callee in _PY_OS_SHELL_CALLEES:
        return "shell"
    if callee in _PY_VARARG_EXEC_CALLEES:
        if (
            call.args
            and isinstance(call.args[0], ast.Constant)
            and isinstance(call.args[0].value, str)
        ):
            return call.args[0].value
        return None
    if call.args:
        arg0 = call.args[0]
        if isinstance(arg0, (ast.List, ast.Tuple)) and arg0.elts:
            first = arg0.elts[0]
            if isinstance(first, ast.Constant) and isinstance(first.value, str):
                return first.value
            if (
                isinstance(first, ast.Attribute)
                and isinstance(first.value, ast.Name)
                and first.value.id in _SYS_MODULE_NAMES
                and first.attr in _EXECUTABLE_ATTRS
            ):
                return "python"
    return None


def _classify_python_site(
    rel_path: str, surface: SurfaceKind, tool_family: str
) -> ClassificationDecision:
    if surface is SurfaceKind.PYTHON_TEST:
        if tool_family in _INTEGRATION_PY_FAMILIES:
            return ClassificationDecision(
                InventoryClassification.REAL_INTEGRATION_FIXTURE,
                "python-test-suite",
                DispositionText("keep: pytest integration fixture or CLI invocation"),
            )
        return ClassificationDecision(
            InventoryClassification.SYNTHETIC_TEST_DATA,
            "python-test-suite",
            DispositionText("keep: unit test harness invocation"),
        )
    if rel_path.startswith("ci/_tools/") or rel_path in _PY_TRANSPORT_OWNERS:
        return ClassificationDecision(
            InventoryClassification.TYPED_ADAPTER,
            rel_path,
            DispositionText("keep: sealed typed tool manifest or managed transport"),
        )
    if tool_family in _GIT_FAMILIES:
        return ClassificationDecision(
            InventoryClassification.UNTYPED_POLICY_CALLER,
            "ci/_tools/async_git.py",
            DispositionText("migrate: use ci._tools.AsyncGitClient"),
        )
    if tool_family in _GH_FAMILIES:
        return ClassificationDecision(
            InventoryClassification.UNTYPED_POLICY_CALLER,
            "ci/_tools/async_github.py",
            DispositionText(
                "migrate: use ci._tools.AsyncGitHubReadClient / AsyncGitHubMutationClient"
            ),
        )
    if rel_path in EXTENSIONLESS_ROOT_SET:
        return ClassificationDecision(
            InventoryClassification.PASS_THROUGH,
            rel_path,
            DispositionText("keep: developer entry-point wrapper"),
        )
    return ClassificationDecision(
        InventoryClassification.TYPED_ADAPTER,
        rel_path,
        DispositionText("keep: managed Python helper invocation"),
    )


def _scan_python_file(
    rel_path: str, text: str, surface: SurfaceKind
) -> list[InventoryRecord]:
    if not any(tok in text for tok in _PY_FAST_TOKENS):
        return []
    try:
        tree = ast.parse(text, filename=rel_path)
    except SyntaxError:
        return []
    records: list[InventoryRecord] = []
    for node in ast.walk(tree):
        if not isinstance(node, ast.Call):
            continue
        if _dotted_name(node.func) not in _PY_EXEC_CALLEES:
            continue
        program = _py_first_program(node)
        if program is None:
            continue
        tool_family = _normalize_tool_family(program)
        decision = _classify_python_site(rel_path, surface, tool_family)
        records.append(
            InventoryRecord(
                path=rel_path,
                line=node.lineno,
                surface=surface,
                tool_family=tool_family,
                classification=decision.classification,
                owner=decision.owner,
                disposition=decision.disposition,
            )
        )
    return records


def _is_fixture_shell_path(rel_path: str) -> bool:
    return (
        rel_path.startswith(("bench/", "perf/", "examples/", "scripts/"))
        or rel_path.startswith("ci/cook_rematerialization/")
        or rel_path.startswith("ci/docker-")
        or (rel_path.startswith("ci/") and rel_path.endswith("_acceptance.sh"))
    )


def _classify_shell_path_override(
    hit: _wsh.ShellHit,
) -> ClassificationDecision | None:
    if hit.surface is _wsh.YamlRunSurface.WITH_RUN:
        return ClassificationDecision(
            InventoryClassification.REAL_INTEGRATION_FIXTURE,
            hit.path,
            DispositionText(
                "keep: guest-VM action input (no host python3 in QEMU guest)"
            ),
        )
    if hit.path == _wsh.WINDOWS_LONG_PATHS_OWNER:
        return ClassificationDecision(
            InventoryClassification.TYPED_ADAPTER,
            _wsh.WINDOWS_LONG_PATHS_OWNER,
            DispositionText("keep: composite action owner for Windows long paths"),
        )
    if hit.path == _wsh.DOWNLOAD_ADAPTER_SCRIPT:
        return ClassificationDecision(
            InventoryClassification.TYPED_ADAPTER,
            _wsh.DOWNLOAD_ADAPTER_SCRIPT,
            DispositionText(
                "keep: shared SHA-256 + stall-aware download adapter (indirect $curl_bin)"
            ),
        )
    if hit.path in _wsh.PASSTHROUGH_SHELL_SCRIPTS or hit.path in ROOT_SHELL_WRAPPERS:
        return ClassificationDecision(
            InventoryClassification.PASS_THROUGH,
            hit.path,
            DispositionText("keep: documented shell bootstrap / passthrough wrapper"),
        )
    if hit.path == ".github/workflows/ci.yml" and hit.family is _wsh.ToolFamily.GH:
        return ClassificationDecision(
            InventoryClassification.PASS_THROUGH,
            ".github/workflows/ci.yml",
            DispositionText(
                "keep: no-checkout fail-cancel sentinel (WSH-004 pinned at 2)"
            ),
        )
    if (
        hit.path in _PRE_CHECKOUT_GIT_WORKFLOWS
        and hit.family is _wsh.ToolFamily.GIT
        and _CONFIG_SUBSTR in hit.operation
    ):
        return ClassificationDecision(
            InventoryClassification.PASS_THROUGH,
            _wsh.WINDOWS_LONG_PATHS_OWNER,
            DispositionText(
                "keep: pre-checkout Windows long-paths bootstrap (WSH-005 pinned)"
            ),
        )
    if _is_fixture_shell_path(hit.path):
        return ClassificationDecision(
            InventoryClassification.REAL_INTEGRATION_FIXTURE,
            hit.path,
            DispositionText(
                "keep: benchmark, perf, docker-build, or integration harness script"
            ),
        )
    return None


def _classify_shell_or_yaml_hit(hit: _wsh.ShellHit) -> ClassificationDecision:
    override = _classify_shell_path_override(hit)
    if override is not None:
        return override
    match hit.family:
        case _wsh.ToolFamily.DYNAMIC_UNRESOLVED:
            return ClassificationDecision(
                InventoryClassification.UNRESOLVED,
                "unassigned",
                DispositionText(
                    "review: unresolved dynamic/variable-indirected executable"
                ),
            )
        case _wsh.ToolFamily.GIT:
            return ClassificationDecision(
                InventoryClassification.UNTYPED_POLICY_CALLER,
                "ci/_tools/async_git.py",
                DispositionText(
                    "ratchet: pinned zero-slack bootstrap/packaging site (WSH-005)"
                ),
            )
        case _wsh.ToolFamily.GH:
            return ClassificationDecision(
                InventoryClassification.UNTYPED_POLICY_CALLER,
                "ci/_tools/async_github.py",
                DispositionText("migrate: route through ci._tools.AsyncGitHub*Client"),
            )
        case _wsh.ToolFamily.CURL | _wsh.ToolFamily.WGET:
            return ClassificationDecision(
                InventoryClassification.UNTYPED_POLICY_CALLER,
                _wsh.DOWNLOAD_ADAPTER_SCRIPT,
                DispositionText(
                    "migrate: route through download_large_asset.sh or catalogue helper"
                ),
            )
        case _wsh.ToolFamily.PYTHON_C | _wsh.ToolFamily.SHELL_C | _wsh.ToolFamily.EVAL:
            return ClassificationDecision(
                InventoryClassification.UNTYPED_POLICY_CALLER,
                ".github/scripts/",
                DispositionText(
                    "migrate: replace inline python -c / sh -c / eval with typed Python script"
                ),
            )
        case _:
            assert_never(hit.family)


def _scan_shell_or_yaml(
    rel_path: str, text: str, surface: SurfaceKind
) -> list[InventoryRecord]:
    hits = (
        _wsh.scan_yaml_source(rel_path, text)
        if surface is SurfaceKind.WORKFLOW_YAML
        else _wsh.scan_shell_source(rel_path, text)
    )
    records: list[InventoryRecord] = []
    for hit in hits:
        decision = _classify_shell_or_yaml_hit(hit)
        records.append(
            InventoryRecord(
                path=rel_path,
                line=hit.line,
                surface=surface,
                tool_family=_wsh.tool_family_wire(hit.family),
                classification=decision.classification,
                owner=decision.owner,
                disposition=decision.disposition,
            )
        )
    return records


def _iter_shell_paths(root: Path) -> list[Path]:
    found: set[Path] = set()
    for pattern in SHELL_SCAN_GLOBS:
        for path in root.glob(pattern):
            if path.is_file():
                rel = path.relative_to(root).as_posix()
                if not _is_excluded(rel):
                    found.add(path)
    return sorted(found)


def _collect_rust_records(root: Path) -> list[InventoryRecord]:
    records: list[InventoryRecord] = []
    crates_dir = root / "crates"
    if crates_dir.is_dir():
        for path in sorted(crates_dir.rglob("*.rs")):
            rel = path.relative_to(root).as_posix()
            if _is_excluded(rel):
                continue
            if path.name == "build.rs":
                surface = SurfaceKind.RUST_BUILD
            elif (
                "/tests/" in rel
                or path.name == "tests.rs"
                or path.name.endswith("_tests.rs")
            ):
                surface = SurfaceKind.RUST_TEST
            else:
                surface = SurfaceKind.RUST_PROD
            records.extend(
                _scan_rust_file(
                    rel, path.read_text(encoding="utf-8", errors="replace"), surface
                )
            )

    dylints_dir = root / "dylints"
    if dylints_dir.is_dir():
        for path in sorted(dylints_dir.rglob("*.rs")):
            rel = path.relative_to(root).as_posix()
            if _is_excluded(rel):
                continue
            records.extend(
                _scan_rust_file(
                    rel,
                    path.read_text(encoding="utf-8", errors="replace"),
                    SurfaceKind.RUST_DYLINT,
                )
            )
    return records


def _collect_python_records(root: Path) -> list[InventoryRecord]:
    records: list[InventoryRecord] = []
    seen_py: set[str] = set()
    for rel_dir in PY_PROD_DIRS:
        base = root / rel_dir
        if not base.is_dir():
            continue
        for path in sorted(base.rglob("*.py")):
            rel = path.relative_to(root).as_posix()
            if _is_excluded(rel) or rel in seen_py:
                continue
            seen_py.add(rel)
            surface = (
                SurfaceKind.PYTHON_TEST
                if path.name.startswith("test_")
                else SurfaceKind.PYTHON_PROD
            )
            records.extend(
                _scan_python_file(
                    rel, path.read_text(encoding="utf-8", errors="replace"), surface
                )
            )

    tests_dir = root / "tests"
    if tests_dir.is_dir():
        for path in sorted(tests_dir.rglob("*.py")):
            rel = path.relative_to(root).as_posix()
            if _is_excluded(rel) or rel in seen_py:
                continue
            seen_py.add(rel)
            records.extend(
                _scan_python_file(
                    rel,
                    path.read_text(encoding="utf-8", errors="replace"),
                    SurfaceKind.PYTHON_TEST,
                )
            )
    return records


def _collect_script_and_yaml_records(root: Path) -> list[InventoryRecord]:
    records: list[InventoryRecord] = []
    for name in EXTENSIONLESS_ROOT_SCRIPTS:
        path = root / name
        if not path.is_file():
            continue
        text = path.read_text(encoding="utf-8", errors="replace")
        first_line = text.splitlines()[0] if text else ""
        if _PYTHON_SHEBANG_SUBSTR in first_line:
            records.extend(
                _scan_python_file(name, text, SurfaceKind.EXTENSIONLESS_SCRIPT)
            )
        else:
            records.extend(
                _scan_shell_or_yaml(name, text, SurfaceKind.EXTENSIONLESS_SCRIPT)
            )

    for path in _iter_shell_paths(root):
        rel = path.relative_to(root).as_posix()
        records.extend(
            _scan_shell_or_yaml(
                rel,
                path.read_text(encoding="utf-8", errors="replace"),
                SurfaceKind.SHELL_SCRIPT,
            )
        )

    yaml_paths: list[Path] = []
    workflows_dir = root / ".github" / "workflows"
    if workflows_dir.is_dir():
        yaml_paths.extend(sorted(workflows_dir.glob("*.yml")))
    actions_dir = root / ".github" / "actions"
    if actions_dir.is_dir():
        yaml_paths.extend(sorted(actions_dir.rglob("action.yml")))
    root_action = root / "action.yml"
    if root_action.is_file():
        yaml_paths.append(root_action)
    for path in sorted(set(yaml_paths)):
        rel = path.relative_to(root).as_posix()
        records.extend(
            _scan_shell_or_yaml(
                rel,
                path.read_text(encoding="utf-8", errors="replace"),
                SurfaceKind.WORKFLOW_YAML,
            )
        )
    return records


def build_inventory(root: Path = REPO_ROOT) -> tuple[InventoryRecord, ...]:
    """Scan all repository surfaces and return deduplicated, deterministically sorted records."""
    raw = [
        *_collect_rust_records(root),
        *_collect_python_records(root),
        *_collect_script_and_yaml_records(root),
    ]
    deduped: dict[DedupKey, InventoryRecord] = {}
    for rec in raw:
        key = DedupKey(rec.path, rec.line, rec.tool_family)
        existing = deduped.get(key)
        if existing is None or (
            existing.classification is InventoryClassification.UNRESOLVED
            and rec.classification is not InventoryClassification.UNRESOLVED
        ):
            deduped[key] = rec

    return tuple(
        sorted(
            deduped.values(),
            key=lambda r: (
                r.path,
                r.line,
                surface_wire(r.surface),
                r.tool_family,
                classification_wire(r.classification),
                r.owner,
                r.disposition,
            ),
        )
    )


class OutputFormat(Enum):
    JSON = "json"
    MARKDOWN = "markdown"
    TEXT = "text"


# stringly: edge
def parse_output_format(raw: str) -> OutputFormat:
    for member in OutputFormat:
        if member.value == raw:
            return member
    raise SystemExit(f"command_inventory.py: unknown format {raw!r}")


class _InventoryJsonPayload(TypedDict):
    schema_version: int
    total: int
    by_classification: dict[str, int]
    by_surface: dict[str, int]
    records: list[JsonObject]


# pyrighter: edge
def _format_inventory_json(records: tuple[InventoryRecord, ...]) -> str:
    counts_by_class = Counter(classification_wire(r.classification) for r in records)
    counts_by_surface = Counter(surface_wire(r.surface) for r in records)
    payload: _InventoryJsonPayload = {
        "schema_version": 1,
        "total": len(records),
        "by_classification": dict(sorted(counts_by_class.items())),
        "by_surface": dict(sorted(counts_by_surface.items())),
        "records": [r.to_json_object() for r in records],
    }
    return json.dumps(payload, indent=2, sort_keys=False) + "\n"


def format_inventory(records: tuple[InventoryRecord, ...], fmt: OutputFormat) -> str:
    """Render ``records`` deterministically in JSON, Markdown, or compact text."""
    match fmt:
        case OutputFormat.JSON:
            return _format_inventory_json(records)
        case OutputFormat.MARKDOWN:
            lines = [
                "| Path | Line | Surface | Tool Family | Classification | Owner | Disposition |",
                "| --- | --- | --- | --- | --- | --- | --- |",
            ]
            for r in records:
                lines.append(
                    f"| `{r.path}` | {r.line} | `{surface_wire(r.surface)}` | "
                    f"`{r.tool_family}` | `{classification_wire(r.classification)}` | "
                    f"`{r.owner}` | {r.disposition} |"
                )
            return "\n".join(lines) + "\n"
        case OutputFormat.TEXT:
            lines = [
                f"{r.path}:{r.line} [{surface_wire(r.surface)}] {r.tool_family} "
                f"({classification_wire(r.classification)}; owner={r.owner}): {r.disposition}"
                for r in records
            ]
            return "\n".join(lines) + ("\n" if lines else "")
        case _:
            assert_never(fmt)


class _CliArgs(NamedTuple):
    root: Path
    format: str
    check_unresolved: bool


def _parse_cli_args(
    parser: argparse.ArgumentParser, argv: list[str] | None
) -> _CliArgs:
    raw = parser.parse_args(argv)
    if (
        not isinstance(raw.root, Path)
        or not isinstance(raw.format, str)
        or not isinstance(raw.check_unresolved, bool)
    ):
        raise ValueError("Invalid parsed command-line arguments")
    return _CliArgs(
        root=raw.root,
        format=raw.format,
        check_unresolved=raw.check_unresolved,
    )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=REPO_ROOT)
    parser.add_argument(
        "--format",
        choices=("json", "markdown", "text"),
        default="json",
        help="Deterministic output format.",
    )
    parser.add_argument(
        "--check-unresolved",
        action="store_true",
        help="Exit non-zero if any command invocation is classified as unresolved.",
    )
    args = _parse_cli_args(parser, argv)

    records = build_inventory(args.root)
    unresolved = [
        r for r in records if r.classification is InventoryClassification.UNRESOLVED
    ]
    if args.check_unresolved:
        if unresolved:
            print(
                f"command-inventory: FAILED ({len(unresolved)} unresolved site(s))",
                file=sys.stderr,
            )
            for rec in unresolved:
                print(
                    f"  - {rec.path}:{rec.line} [{surface_wire(rec.surface)}] "
                    f"{rec.tool_family}: {rec.disposition}",
                    file=sys.stderr,
                )
            return 1
        print(
            f"command-inventory: ok ({len(records)} classified site(s), 0 unresolved)"
        )
        return 0

    try:
        sys.stdout.write(format_inventory(records, parse_output_format(args.format)))
    except BrokenPipeError:
        pass
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
