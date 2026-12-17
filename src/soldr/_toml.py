"""Dependency-free optional TOML reader for Python 3.10+ (soldr#5131).

Python 3.11+ ships stdlib ``tomllib``; Python 3.10 does not. Centralizing the
dynamic import here avoids repeating ``# type: ignore[import-not-found]`` across
``src/soldr/`` while keeping the PEP 517 backend dependency-free.
"""

# pyright: strict

from __future__ import annotations

import importlib
from pathlib import Path
from typing import Protocol, cast


class TomlTable(dict[str, object]):
    """A parsed TOML table (mapping of key -> TOML value, not a record; PY-002)."""


class _TomlModule(Protocol):
    def loads(self, s: str, /) -> TomlTable: ...


def _load_tomllib() -> _TomlModule | None:
    try:
        return cast(_TomlModule, importlib.import_module("tomllib"))
    except ImportError:
        return None


def available() -> bool:
    """True when stdlib ``tomllib`` is available in this interpreter."""
    return _load_tomllib() is not None


def loads_optional(text: str) -> TomlTable | None:
    """Parse TOML text with stdlib ``tomllib``, or return ``None`` when unavailable or invalid."""
    tomllib = _load_tomllib()
    if tomllib is None:
        return None
    try:
        parsed = tomllib.loads(text)
    except ValueError:
        return None
    return TomlTable(parsed)


def load_file_optional(path: Path) -> TomlTable | None:
    """Read and parse a TOML file with stdlib ``tomllib``, or return ``None``."""
    if _load_tomllib() is None:
        return None
    try:
        text = path.read_text(encoding="utf-8")
    except OSError:
        return None
    return loads_optional(text)
