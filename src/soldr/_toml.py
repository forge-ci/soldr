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


class _TomlModule(Protocol):
    def loads(self, s: str, /) -> dict[str, object]: ...


def _load_tomllib() -> _TomlModule | None:
    try:
        return cast(_TomlModule, importlib.import_module("tomllib"))
    except ImportError:
        return None


_TOMLLIB: _TomlModule | None = _load_tomllib()


def available() -> bool:
    """True when stdlib ``tomllib`` is available in this interpreter."""
    return _TOMLLIB is not None


def loads_optional(text: str) -> dict[str, object] | None:
    """Parse TOML text with stdlib ``tomllib``, or return ``None`` when unavailable or invalid."""
    if _TOMLLIB is None:
        return None
    try:
        parsed = _TOMLLIB.loads(text)
    except ValueError:
        return None
    return parsed


def load_file_optional(path: Path) -> dict[str, object] | None:
    """Read and parse a TOML file with stdlib ``tomllib``, or return ``None``."""
    if _TOMLLIB is None:
        return None
    try:
        text = path.read_text(encoding="utf-8")
    except OSError:
        return None
    return loads_optional(text)
