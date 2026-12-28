"""Shared pure path formatting helpers for Python typed tool manifests."""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import re
from pathlib import Path

_WIN_DRIVE_RE = re.compile(r"^[A-Za-z]:[\\/]")


def _is_windows_drive_path(raw: str) -> bool:
    return _WIN_DRIVE_RE.match(raw) is not None


def format_git_safe_directory_path(path: Path | str) -> str:
    """Format a workspace path for Git's ``-c safe.directory=<path>`` config.

    Matches Rust's ``format_git_safe_directory_path`` semantics:
    - strips Windows verbatim prefixes (``\\\\?\\`` and ``\\\\?\\UNC\\``)
    - normalizes Windows drive/UNC backslashes to forward slashes (``C:/...``, ``//server/...``)
    - preserves POSIX paths (including literal backslashes) verbatim.
    """
    raw = str(path)
    if raw.startswith("\\\\?\\"):
        rest = raw[4:]
        if len(rest) >= 4 and rest[:3].upper() == "UNC" and rest[3] == "\\":
            return "//" + rest[4:].replace("\\", "/")
        return rest.replace("\\", "/")
    if raw.startswith("\\\\") or _is_windows_drive_path(raw):
        return raw.replace("\\", "/")
    return raw


__all__ = ["format_git_safe_directory_path"]
