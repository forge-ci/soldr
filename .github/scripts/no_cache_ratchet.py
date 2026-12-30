#!/usr/bin/env python3
"""Reject all production and CI uses of `--no-cache` (#5675).

Scans non-test production and CI sources under:
- ``crates/*/src/`` (``*.rs``)
- ``src/`` (``*.py``)
- ``ci/`` (``*.py``, ``*.sh``, ``*.ps1``, ``*.bat``)
- ``.github/scripts/`` (``*.py``, ``*.sh``, ``*.ps1``)
- ``.github/workflows/`` (``*.yml``, ``*.yaml``)

Excludes test files (``tests/``, ``fixtures/``, ``*_tests.rs``, ``*_test.rs``,
``tests.rs``, ``test_*.py``, ``*_test.py``, ``conftest.py``), Rust
``#[cfg(test)]`` blocks, comments/docstrings, and unrelated third-party flags
(``apk add --no-cache``, ``docker build --no-cache``, ``--no-cache-dir``,
``--no-cache-states``).

The default check allows zero hits. Use --report for an inventory.
An explicit --baseline supports audits of older release trees.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import argparse
import ast
import importlib.util
import json
import re
import sys
from collections.abc import Iterable, Sequence
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import TYPE_CHECKING, NamedTuple, TypedDict, cast

if TYPE_CHECKING:
    from _version_ratchet import (
        CapScope,
        FeatureGate,
        SemVer,
        VersionCap,
        evaluate_expired_gates,
        evaluate_stale_caps,
        evaluate_version_caps,
        parse_feature_gates,
        parse_semver,
        parse_version_caps,
        read_workspace_version,
    )
else:
    _VR_MOD = sys.modules.get("_version_ratchet")
    if _VR_MOD is None:
        _VR_PATH = Path(__file__).resolve().with_name("_version_ratchet.py")
        _VR_SPEC = importlib.util.spec_from_file_location("_version_ratchet", _VR_PATH)
        if _VR_SPEC is None or _VR_SPEC.loader is None:
            raise ImportError(f"cannot load {_VR_PATH}")
        _VR_MOD = importlib.util.module_from_spec(_VR_SPEC)
        sys.modules["_version_ratchet"] = _VR_MOD
        _VR_SPEC.loader.exec_module(_VR_MOD)
    CapScope = _VR_MOD.CapScope
    FeatureGate = _VR_MOD.FeatureGate
    SemVer = _VR_MOD.SemVer
    VersionCap = _VR_MOD.VersionCap
    evaluate_expired_gates = _VR_MOD.evaluate_expired_gates
    evaluate_stale_caps = _VR_MOD.evaluate_stale_caps
    evaluate_version_caps = _VR_MOD.evaluate_version_caps
    parse_feature_gates = _VR_MOD.parse_feature_gates
    parse_semver = _VR_MOD.parse_semver
    parse_version_caps = _VR_MOD.parse_version_caps
    read_workspace_version = _VR_MOD.read_workspace_version

_SCRIPT_DIR = Path(__file__).resolve().parent
REPO_ROOT = _SCRIPT_DIR.parents[1]
SELF_RELS: frozenset[str] = frozenset(
    {
        ".github/scripts/no_cache_ratchet.py",
        # AST boundary guard classifies soldr leading flags (including --no-cache).
        ".github/scripts/_async_tool_classifier.py",
    }
)
THIRD_PARTY_MANIFEST_RELS: frozenset[str] = frozenset(
    {
        # Sealed Docker CLI manifest: renders `docker build --no-cache`, never soldr.
        "ci/_tools/async_docker_manifest.py",
        # Sealed uv CLI manifest: renders `uv pip install --no-cache`, never soldr.
        "ci/_tools/async_uv_manifest.py",
    }
)

EXCLUDED_DIRS: frozenset[str] = frozenset({"_vender", "target", ".venv", "__pycache__"})
TEST_DIR_NAMES: frozenset[str] = frozenset({"tests", "fixtures"})
_DIR_CRATES = "crates"
_DIR_SRC = "src"
_DIR_CI = "ci"
_DIR_GITHUB = ".github"
_DIR_SCRIPTS = "scripts"
_DIR_WORKFLOWS = "workflows"
_RUST_RAW_PREFIX = "r"

NO_CACHE_FLAG_RE = re.compile(r"(?<!-)--no-cache(?![-\w])")
WRAPPER_DISABLED_RE = re.compile(
    r"""\b(?:SOLDR_)?RUSTC_WRAPPER['"]?\s*[:=]\s*(?:['"]\s*(?:none)?\s*['"]|none(?=$|[\s,}])|$)""",
    re.IGNORECASE,
)
CACHE_ENABLED_OFF_RE = re.compile(
    r"\bSOLDR_CACHE_ENABLED\s*[:=]\s*['\"]?(?:0|false|no|off)\b['\"]?",
    re.IGNORECASE,
)
THIRD_PARTY_NO_CACHE_RE = re.compile(
    r"\b(?:apk\s+add|docker\s+(?:buildx\s+)?build)\b[^\n]*--no-cache(?![-\w])",
    re.IGNORECASE,
)
CFG_TEST_RE = re.compile(r"^\s*#\s*\[\s*cfg\s*\(\s*test\s*\)\s*\]")

RUST_CORE_SCOPE = CapScope("rust_core")
ALL_SCOPE = CapScope("all")

DEFAULT_VERSION_CAPS: tuple[VersionCap, ...] = (
    VersionCap(
        at_version=SemVer(0, 9, 71),
        retire_at=SemVer(0, 9, 72),
        scope=RUST_CORE_SCOPE,
        max_total=0,
        rationale="Remove --no-cache from core Rust functionality and silent fallbacks (#5675 Layer 3)",
    ),
    VersionCap(
        at_version=SemVer(0, 9, 72),
        retire_at=SemVer(0, 9, 73),
        scope=ALL_SCOPE,
        max_total=0,
        rationale="Burn down remaining non-test CI/release/smoke --no-cache sites to zero (#5675 Layer 4)",
    ),
)


class FileKind(Enum):
    RUST = "rust"
    PYTHON = "python"
    SHELL_OR_YAML = "shell-or-yaml"


class HitKind(Enum):
    NO_CACHE_FLAG = "no-cache-flag"
    CACHE_ENABLED_OFF = "cache-enabled-off"
    WRAPPER_DISABLED = "wrapper-disabled"


class DiffKind(Enum):
    NEW_FILE = "new-file"
    GREW = "grew"
    SHRANK = "shrank"
    REMOVED_FILE = "removed-file"


# stringly: edge
def _hit_kind_wire(kind: HitKind) -> str:
    return kind.value


@dataclass(frozen=True)
class ScannedFile:
    rel: Path
    kind: FileKind


@dataclass(frozen=True)
class Hit:
    rel_path: str
    line: int
    kind: HitKind
    excerpt: str


@dataclass(frozen=True)
class BaselineEntry:
    rel_path: str
    count: int


@dataclass(frozen=True)
class BaselineDocument:
    entries: tuple[BaselineEntry, ...]
    version_caps: tuple[VersionCap, ...]
    feature_gates: tuple[FeatureGate, ...] = ()


@dataclass(frozen=True)
class ScopeTotals:
    rust_core: int
    all_hits: int


@dataclass(frozen=True)
class _RawStringOpener:
    hashes: int
    after_open: int


@dataclass(frozen=True)
class BaselineViolation:
    rel_path: str
    kind: DiffKind
    baseline: int
    actual: int

    def format_message(self) -> str:
        if self.kind is DiffKind.NEW_FILE:
            return (
                f"  NEW    {self.rel_path}: {self.actual} hit(s) "
                "(cache bypass is restricted to tests, #5675)"
            )
        if self.kind is DiffKind.GREW:
            return (
                f"  GREW   {self.rel_path}: {self.baseline} -> {self.actual} hit(s) "
                "(do not add compiler-cache bypasses, #5675)"
            )
        if self.kind is DiffKind.REMOVED_FILE:
            return (
                f"  STALE  {self.rel_path}: {self.baseline} -> 0 hit(s) "
                "(shrink ci/no-cache-baseline.json with --update-baseline)"
            )
        return (
            f"  STALE  {self.rel_path}: {self.baseline} -> {self.actual} hit(s) "
            "(shrink ci/no-cache-baseline.json with --update-baseline)"
        )


def _is_test_py_name(name: str) -> bool:
    return (
        name == "conftest.py" or name.startswith("test_") or name.endswith("_test.py")
    )


def _classify_file(rel: Path) -> FileKind | None:
    parts = rel.parts
    if any(part in EXCLUDED_DIRS or part in TEST_DIR_NAMES for part in parts):
        return None
    if rel.as_posix() in SELF_RELS:
        return None

    name = rel.name
    suffix = rel.suffix.lower()

    if len(parts) >= 3 and parts[0] == _DIR_CRATES and parts[2] == _DIR_SRC:
        if (
            suffix != ".rs"
            or name == "tests.rs"
            or name.endswith(("_tests.rs", "_test.rs"))
        ):
            return None
        return FileKind.RUST

    if parts and parts[0] == _DIR_SRC:
        return None if (suffix != ".py" or _is_test_py_name(name)) else FileKind.PYTHON

    if (parts and parts[0] == _DIR_CI) or (
        len(parts) >= 2 and parts[0] == _DIR_GITHUB and parts[1] == _DIR_SCRIPTS
    ):
        if suffix == ".py":
            return None if _is_test_py_name(name) else FileKind.PYTHON
        return FileKind.SHELL_OR_YAML if suffix in {".sh", ".ps1", ".bat"} else None

    if len(parts) >= 2 and parts[0] == _DIR_GITHUB and parts[1] == _DIR_WORKFLOWS:
        return FileKind.SHELL_OR_YAML if suffix in {".yml", ".yaml"} else None

    return None


def iter_scanned_files(repo_root: Path) -> list[ScannedFile]:
    """Return sorted `ScannedFile` entries for all non-test production/CI files."""
    roots: list[Path] = []
    crates_dir = repo_root / "crates"
    if crates_dir.is_dir():
        for crate in sorted(crates_dir.iterdir()):
            src = crate / "src"
            if src.is_dir():
                roots.append(src)
    for rel_dir in ("src", "ci", ".github/scripts", ".github/workflows"):
        candidate = repo_root / rel_dir
        if candidate.is_dir():
            roots.append(candidate)

    found: list[ScannedFile] = []
    for root in roots:
        for path in sorted(root.rglob("*")):
            if not path.is_file():
                continue
            rel = path.relative_to(repo_root)
            kind = _classify_file(rel)
            if kind is not None:
                found.append(ScannedFile(rel=rel, kind=kind))
    found.sort(key=lambda item: item.rel.as_posix())
    return found


def _raw_string_opener_end(source: str, start: int) -> _RawStringOpener | None:
    """If ``source[start:]`` opens a Rust raw string (``r"..."``/``r#"..."#``), return bounds."""
    n = len(source)
    if (
        source[start] != _RUST_RAW_PREFIX
        or start + 1 >= n
        or source[start + 1] not in {'"', "#"}
    ):
        return None
    j = start + 1
    while j < n and source[j] == "#":
        j += 1
    if j < n and source[j] == '"':
        return _RawStringOpener(hashes=j - (start + 1), after_open=j + 1)
    return None


def _consume_rust_block_comment(source: str, start: int, out: list[str]) -> int:
    n = len(source)
    depth = 1
    out.append("  ")
    i = start + 2
    while i < n and depth > 0:
        ch = source[i]
        nxt = source[i + 1] if i + 1 < n else ""
        if ch == "/" and nxt == "*":
            depth += 1
            out.append("  ")
            i += 2
        elif ch == "*" and nxt == "/":
            depth -= 1
            out.append("  ")
            i += 2
        elif ch == "\n":
            out.append("\n")
            i += 1
        else:
            out.append(" ")
            i += 1
    return i


def _consume_rust_raw_string(
    source: str, start: int, hashes: int, out: list[str]
) -> int:
    n = len(source)
    i = start
    while i < n:
        ch = source[i]
        out.append(ch)
        if ch == '"':
            matched = 0
            while i + 1 + matched < n and source[i + 1 + matched] == "#":
                matched += 1
            if matched >= hashes:
                out.append("#" * hashes)
                return i + 1 + hashes
        i += 1
    return i


def _consume_rust_string(source: str, start: int, out: list[str]) -> int:
    n = len(source)
    out.append('"')
    i = start + 1
    while i < n:
        ch = source[i]
        out.append(ch)
        if ch == "\\" and i + 1 < n:
            out.append(source[i + 1])
            i += 2
            continue
        i += 1
        if ch == '"':
            break
    return i


def _strip_rust_comments_keep_lines(source: str) -> str:
    """Replace `//...` and `/*...*/` comments with spaces, preserving line numbers."""
    out: list[str] = []
    i = 0
    n = len(source)
    while i < n:
        ch = source[i]
        nxt = source[i + 1] if i + 1 < n else ""
        if ch == "/" and nxt == "/":
            while i < n and source[i] != "\n":
                out.append(" ")
                i += 1
        elif ch == "/" and nxt == "*":
            i = _consume_rust_block_comment(source, i, out)
        elif (raw := _raw_string_opener_end(source, i)) is not None:
            out.append(source[i : raw.after_open])
            i = _consume_rust_raw_string(source, raw.after_open, raw.hashes, out)
        elif ch == '"':
            i = _consume_rust_string(source, i, out)
        else:
            out.append(ch)
            i += 1
    return "".join(out)


def _mask_rust_cfg_test_lines(lines: list[str]) -> list[str]:
    """Blank out `#[cfg(test)]` items/modules while preserving line numbers."""
    result = list(lines)
    i = 0
    total = len(result)
    while i < total:
        if not CFG_TEST_RE.match(result[i]):
            i += 1
            continue
        result[i] = ""
        i += 1
        while i < total and result[i].lstrip().startswith("#["):
            result[i] = ""
            i += 1
        depth = 0
        saw_brace = False
        while i < total:
            line = result[i]
            opens = line.count("{")
            closes = line.count("}")
            if opens > 0:
                saw_brace = True
            depth += opens - closes
            result[i] = ""
            i += 1
            if (saw_brace and depth <= 0) or (not saw_brace and ";" in line):
                break
    return result


def _python_docstring_lines(source: str) -> set[int]:
    """Return 1-based line numbers belonging strictly to Python docstrings."""
    try:
        tree = ast.parse(source)
    except SyntaxError:
        return set()
    lines: set[int] = set()
    for node in ast.walk(tree):
        if not isinstance(
            node, (ast.Module, ast.ClassDef, ast.FunctionDef, ast.AsyncFunctionDef)
        ):
            continue
        if not node.body:
            continue
        first = node.body[0]
        if (
            isinstance(first, ast.Expr)
            and isinstance(first.value, ast.Constant)
            and isinstance(first.value.value, str)
        ):
            start = first.lineno
            end = first.end_lineno or start
            lines.update(range(start, end + 1))
    return lines


def _strip_hash_comment(line: str) -> str:
    """Strip an unquoted trailing `# ...` comment from a Python/shell/YAML line."""
    quote: str | None = None
    escaped = False
    for idx, ch in enumerate(line):
        if escaped:
            escaped = False
            continue
        if ch == "\\" and quote is not None:
            escaped = True
            continue
        if quote is not None:
            if ch == quote:
                quote = None
            continue
        if ch in {"'", '"'}:
            quote = ch
            continue
        if ch == "#":
            return line[:idx]
    return line


def _scan_line(rel_posix: str, lineno: int, raw_line: str) -> list[Hit]:
    hits: list[Hit] = []
    cleaned = THIRD_PARTY_NO_CACHE_RE.sub("", raw_line)
    for _ in NO_CACHE_FLAG_RE.finditer(cleaned):
        hits.append(
            Hit(
                rel_path=rel_posix,
                line=lineno,
                kind=HitKind.NO_CACHE_FLAG,
                excerpt=raw_line.strip()[:120],
            )
        )
    if WRAPPER_DISABLED_RE.search(cleaned):
        hits.append(
            Hit(
                rel_path=rel_posix,
                line=lineno,
                kind=HitKind.WRAPPER_DISABLED,
                excerpt=raw_line.strip(),
            )
        )
    for _ in CACHE_ENABLED_OFF_RE.finditer(cleaned):
        hits.append(
            Hit(
                rel_path=rel_posix,
                line=lineno,
                kind=HitKind.CACHE_ENABLED_OFF,
                excerpt=raw_line.strip()[:120],
            )
        )
    return hits


def scan_source(rel_posix: str, source: str, kind: FileKind) -> tuple[Hit, ...]:
    """Scan one file's text for disallowed `--no-cache` / `SOLDR_CACHE_ENABLED=0` hits."""
    if rel_posix in THIRD_PARTY_MANIFEST_RELS:
        return ()
    if not any(
        key in source
        for key in (
            "--no-cache",
            "SOLDR_CACHE_ENABLED",
            "RUSTC_WRAPPER",
        )
    ):
        return ()

    hits: list[Hit] = []
    if kind is FileKind.RUST:
        uncommented = _strip_rust_comments_keep_lines(source)
        lines = _mask_rust_cfg_test_lines(uncommented.splitlines())
        for lineno, line in enumerate(lines, 1):
            if line:
                hits.extend(_scan_line(rel_posix, lineno, line))
        return tuple(hits)

    docstring_lines: set[int] = (
        _python_docstring_lines(source) if kind is FileKind.PYTHON else set()
    )
    for lineno, raw_line in enumerate(source.splitlines(), 1):
        if lineno in docstring_lines:
            continue
        stripped = _strip_hash_comment(raw_line)
        if not stripped.strip():
            continue
        hits.extend(_scan_line(rel_posix, lineno, stripped))
    return tuple(hits)


def scan_repo(repo_root: Path) -> tuple[Hit, ...]:
    """Scan every eligible production/CI file under `repo_root`."""
    all_hits: list[Hit] = []
    for scanned in iter_scanned_files(repo_root):
        try:
            text = (repo_root / scanned.rel).read_text(encoding="utf-8")
        except (OSError, UnicodeDecodeError):
            continue
        all_hits.extend(scan_source(scanned.rel.as_posix(), text, scanned.kind))
    return tuple(all_hits)


def summarize_counts(hits: Iterable[Hit]) -> tuple[BaselineEntry, ...]:
    counts: dict[str, int] = {}
    for hit in hits:
        counts[hit.rel_path] = counts.get(hit.rel_path, 0) + 1
    return tuple(
        BaselineEntry(rel_path=path, count=counts[path]) for path in sorted(counts)
    )


def scope_totals(hits: Iterable[Hit]) -> ScopeTotals:
    """Return total hits per version-ratchet scope (`rust_core`, `all`)."""
    rust_core = 0
    total = 0
    for hit in hits:
        total += 1
        if hit.rel_path.startswith("crates/") and "/src/" in hit.rel_path:
            rust_core += 1
    return ScopeTotals(rust_core=rust_core, all_hits=total)


# Wire-format TypedDicts for JSON serialization ("reason" carries freeform
# `VersionCap.rationale` prose rather than a closed-set tag).
_VersionCapRequiredJson = TypedDict(
    "_VersionCapRequiredJson",
    {
        "at_version": str,
        "scope": str,
        "max_total": int,
        "reason": str,
    },
)


class _VersionCapJson(_VersionCapRequiredJson, total=False):
    retire_at: str


class _FeatureGateJson(TypedDict):
    id: str
    introduced_at: str
    promote_at: str
    description: str
    issue: str
    paths: list[str]


class _BaselineJson(TypedDict):
    schema: str
    note: str
    version_caps: list[_VersionCapJson]
    files: dict[str, int]


class _BaselineWithGatesJson(TypedDict):
    schema: str
    note: str
    version_caps: list[_VersionCapJson]
    feature_gates: list[_FeatureGateJson]
    files: dict[str, int]


def parse_baseline_json(
    raw_text: str, source: Path | str = "<baseline>"
) -> BaselineDocument:
    """Parse a JSON baseline payload into a typed ``BaselineDocument``."""
    raw = cast(object, json.loads(raw_text))
    if not isinstance(raw, dict):
        raise ValueError(f"{source}: baseline root must be a JSON object")
    doc = cast(dict[str, object], raw)
    files_obj = doc.get("files")
    if not isinstance(files_obj, dict):
        raise ValueError(f"{source}: baseline must contain a 'files' object")
    entries: list[BaselineEntry] = []
    for key, val in sorted(cast(dict[str, object], files_obj).items()):
        if not isinstance(val, int) or isinstance(val, bool) or val <= 0:
            raise ValueError(
                f"{source}: invalid positive int count for {key!r}: {val!r}"
            )
        entries.append(BaselineEntry(rel_path=str(key), count=val))
    caps = parse_version_caps(doc.get("version_caps"))
    gates = parse_feature_gates(doc.get("feature_gates"))
    return BaselineDocument(
        entries=tuple(entries),
        version_caps=caps,
        feature_gates=gates,
    )


def load_baseline(path: Path) -> BaselineDocument:
    return parse_baseline_json(path.read_text(encoding="utf-8"), path)


def _cap_to_json(cap: VersionCap) -> _VersionCapJson:
    if cap.retire_at is not None:
        item: _VersionCapJson = {
            "at_version": cap.at_version.format(),
            "scope": cap.scope,
            "max_total": cap.max_total,
            "reason": cap.rationale,
            "retire_at": cap.retire_at.format(),
        }
        return item
    item_no_retire: _VersionCapJson = {
        "at_version": cap.at_version.format(),
        "scope": cap.scope,
        "max_total": cap.max_total,
        "reason": cap.rationale,
    }
    return item_no_retire


def _gate_to_json(gate: FeatureGate) -> _FeatureGateJson:
    item: _FeatureGateJson = {
        "id": gate.id,
        "introduced_at": gate.introduced_at.format(),
        "promote_at": gate.promote_at.format(),
        "description": gate.description,
        "issue": gate.issue,
        "paths": list(gate.paths),
    }
    return item


def write_baseline(
    path: Path,
    entries: Sequence[BaselineEntry],
    version_caps: Sequence[VersionCap] = DEFAULT_VERSION_CAPS,
    feature_gates: Sequence[FeatureGate] = (),
) -> None:
    note = (
        "Zero-slack bidirectional + version-gated baseline of legacy `--no-cache` "
        "and `SOLDR_CACHE_ENABLED=0` sites in non-test production/CI files (#5675). "
        "Never add new sites; remove sites and shrink this baseline with "
        "`uv run --no-project --python 3.13 python .github/scripts/no_cache_ratchet.py --update-baseline`."
    )
    caps_json = [_cap_to_json(cap) for cap in version_caps]
    files_json = {
        entry.rel_path: entry.count
        for entry in sorted(entries, key=lambda e: e.rel_path)
    }
    if feature_gates:
        payload_with_gates: _BaselineWithGatesJson = {
            "schema": "soldr-no-cache-baseline-v1",
            "note": note,
            "version_caps": caps_json,
            "feature_gates": [_gate_to_json(gate) for gate in feature_gates],
            "files": files_json,
        }
        rendered = json.dumps(payload_with_gates, indent=2)
    else:
        payload: _BaselineJson = {
            "schema": "soldr-no-cache-baseline-v1",
            "note": note,
            "version_caps": caps_json,
            "files": files_json,
        }
        rendered = json.dumps(payload, indent=2)
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(rendered + "\n", encoding="utf-8")


def compare_against_baseline(
    actual_entries: Sequence[BaselineEntry],
    baseline_entries: Sequence[BaselineEntry],
) -> tuple[BaselineViolation, ...]:
    actual_map = {entry.rel_path: entry.count for entry in actual_entries}
    base_map = {entry.rel_path: entry.count for entry in baseline_entries}
    violations: list[BaselineViolation] = []

    for rel_path in sorted(set(actual_map) | set(base_map)):
        base_count = base_map.get(rel_path, 0)
        act_count = actual_map.get(rel_path, 0)
        if base_count == 0 and act_count > 0:
            violations.append(
                BaselineViolation(rel_path, DiffKind.NEW_FILE, 0, act_count)
            )
        elif act_count > base_count:
            violations.append(
                BaselineViolation(rel_path, DiffKind.GREW, base_count, act_count)
            )
        elif act_count == 0 and base_count > 0:
            violations.append(
                BaselineViolation(rel_path, DiffKind.REMOVED_FILE, base_count, 0)
            )
        elif act_count < base_count:
            violations.append(
                BaselineViolation(rel_path, DiffKind.SHRANK, base_count, act_count)
            )
    return tuple(violations)


def _check_baseline_and_version_caps(
    repo_root: Path,
    baseline_path: Path,
    hits: tuple[Hit, ...],
    actual: tuple[BaselineEntry, ...],
    version_override: str | None,
) -> int:
    if not baseline_path.is_file():
        print(
            f"no_cache_ratchet: missing baseline file {baseline_path}",
            file=sys.stderr,
        )
        return 1

    baseline = load_baseline(baseline_path)
    violations = compare_against_baseline(actual, baseline.entries)
    current_version = (
        parse_semver(version_override)
        if version_override
        else read_workspace_version(repo_root)
    )
    totals = scope_totals(hits)
    counts: dict[str, int] = {
        RUST_CORE_SCOPE: totals.rust_core,
        ALL_SCOPE: totals.all_hits,
    }
    cap_violations = evaluate_version_caps(
        current_version, baseline.version_caps, counts
    )
    stale_violations = evaluate_stale_caps(
        current_version, baseline.version_caps, counts
    )
    expired_gates = evaluate_expired_gates(current_version, baseline.feature_gates)

    messages = [
        *(violation.format_message() for violation in violations),
        *(cap_violation.format_message() for cap_violation in cap_violations),
        *(stale.format_message() for stale in stale_violations),
        *(expired.format_message() for expired in expired_gates),
    ]
    if messages:
        print(
            "no_cache_ratchet: FAIL (zero-slack / version-gated ratchet, #5675):",
            file=sys.stderr,
        )
        for msg in messages:
            print(msg, file=sys.stderr)
        return 1

    print(
        f"no_cache_ratchet: ok ({len(hits)} baselined hit(s) across {len(actual)} file(s), "
        f"0 drift at v{current_version.format()})."
    )
    return 0


class CliArgs(NamedTuple):
    repo_root: Path
    baseline: Path | None
    version: str | None
    report: bool
    update_baseline: bool


def parse_cli(parser: argparse.ArgumentParser, argv: Sequence[str] | None) -> CliArgs:
    raw = parser.parse_args(argv)
    return CliArgs(
        repo_root=raw.repo_root,
        baseline=raw.baseline,
        version=raw.version,
        report=raw.report,
        update_baseline=raw.update_baseline,
    )


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo-root", type=Path, default=REPO_ROOT)
    parser.add_argument("--baseline", type=Path)
    parser.add_argument(
        "--version",
        default=None,
        help="Override workspace SemVer (defaults to Cargo.toml [workspace.package].version)",
    )
    parser.add_argument(
        "--report",
        action="store_true",
        help="Print every detected hit with file, line, and excerpt, then exit 0",
    )
    parser.add_argument(
        "--update-baseline",
        action="store_true",
        help="Rewrite the baseline file to match current repo counts (preserving version_caps)",
    )
    args = parse_cli(parser, argv)
    repo_root = args.repo_root.resolve()
    baseline_path = args.baseline
    version_override = args.version

    hits = scan_repo(repo_root)
    actual = summarize_counts(hits)

    if args.report:
        for hit in hits:
            print(
                f"{hit.rel_path}:{hit.line} [{_hit_kind_wire(hit.kind)}] {hit.excerpt}"
            )
        totals = scope_totals(hits)
        print(
            f"no_cache_ratchet: {len(hits)} hit(s) across {len(actual)} file(s) "
            f"(rust_core={totals.rust_core}, all={totals.all_hits})"
        )
        return 0

    if baseline_path is None:
        if args.update_baseline:
            parser.error(
                "--update-baseline requires an explicit historical --baseline path"
            )
        for hit in hits:
            print(
                f"{hit.rel_path}:{hit.line} [{_hit_kind_wire(hit.kind)}] {hit.excerpt}"
            )
        print(f"no_cache_ratchet: {len(hits)} hit(s), zero allowed")
        return int(bool(hits))

    if args.update_baseline:
        existing_doc = load_baseline(baseline_path) if baseline_path.is_file() else None
        existing_caps = (
            existing_doc.version_caps
            if existing_doc is not None and existing_doc.version_caps
            else DEFAULT_VERSION_CAPS
        )
        existing_gates = existing_doc.feature_gates if existing_doc is not None else ()
        write_baseline(baseline_path, actual, existing_caps, existing_gates)
        print(
            f"no_cache_ratchet: updated {baseline_path} "
            f"({len(actual)} file(s), {len(hits)} hit(s))"
        )
        return 0

    return _check_baseline_and_version_caps(
        repo_root, baseline_path, hits, actual, version_override
    )


if __name__ == "__main__":
    raise SystemExit(main())
