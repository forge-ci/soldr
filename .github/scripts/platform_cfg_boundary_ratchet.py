#!/usr/bin/env python3
"""Enforce zero host-platform selection outside soldr-platform (#2493).

A hand-written production, test, example, or bench source file violates the boundary when it contains a
host-platform `#[cfg]` / `#[cfg_attr]` / `cfg!()` invocation outside the
concrete platform trees, or (outside crates/soldr-platform entirely) a
direct reference to `platform_imp` / `platform_win` / `platform_linux` /
`platform_macos`.
"""

# pyright: strict

from __future__ import annotations

import re
from pathlib import Path

# The cfg predicates that select a host platform. This script owns the list
# since the `ban_platform_cfg_outside_boundary` Dylint pass was retired
# (soldr#4776); this scan covers every target kind, which that pass could
# not once Dylint checked only `--lib --bins`.
PLATFORM_SELECTORS = (
    "windows",
    "unix",
    "target_os",
    "target_family",
    "target_arch",
    "target_abi",
    "target_env",
    "target_vendor",
    "target_endian",
    "target_pointer_width",
)
CFG_STARTS = ("#[cfg(", "#[cfg_attr(", "#![cfg(", "#![cfg_attr(", "cfg!(")
CONCRETE_TREES = ("platform_imp", "platform_win", "platform_linux", "platform_macos")
NATIVE_MARKERS = (
    "std::os::windows",
    "std::os::unix",
    "std::os::linux",
    "std::os::macos",
    "windows_sys",
    "windows::Win32",
    "libc::",
    "tokio::net::windows",
    "tokio::net::Unix",
    "interprocess::os::windows",
    "interprocess::os::unix",
)
BOUNDARY_PREFIXES = (
    "crates/soldr-platform/src/platform_win",
    "crates/soldr-platform/src/platform_linux",
    "crates/soldr-platform/src/platform_macos",
)
SELECTION_SITE = "crates/soldr-platform/src/lib.rs"
SOURCE_ROOT = Path("crates")


_RUST_MASK_TOKEN_RE = re.compile(r'b?r(#*)"|//|/\*|"')
_BLOCK_COMMENT_TOKEN_RE = re.compile(r"/\*|\*/")
_STRING_END_RE = re.compile(r'(?:\\.|[^"\\])*\\?(?:"|$)', re.DOTALL)
_STRING_MASK_INNER_RE = re.compile(r"\\.?|[^\n\\]+", re.DOTALL)


def _blank_preserving_newlines(span: str) -> str:
    if "\n" not in span:
        return " " * len(span)
    return "\n".join(" " * len(part) for part in span.split("\n"))


def _mask_normal_string(span: str) -> str:
    if "\\\n" not in span:
        return _blank_preserving_newlines(span)
    return " " + _STRING_MASK_INNER_RE.sub(
        lambda match: " " * len(match.group(0)), span[1:]
    )


def _scan_block_comment_end(source: str, start: int) -> int:
    depth = 1
    cursor = start + 2
    while depth > 0:
        nested = _BLOCK_COMMENT_TOKEN_RE.search(source, cursor)
        if nested is None:
            return len(source)
        depth += 1 if nested.group(0) == "/*" else -1
        cursor = nested.end()
    return cursor


def mask_comments_and_strings(source: str) -> str:
    """Replace comments and string literals with whitespace (newlines kept)."""
    output: list[str] = []
    pos = 0
    length = len(source)
    while pos < length:
        match = _RUST_MASK_TOKEN_RE.search(source, pos)
        if match is None:
            output.append(source[pos:])
            break
        start = match.start()
        if start > pos:
            output.append(source[pos:start])
        token = match.group(0)
        if token == "//":
            nl = source.find("\n", start + 2)
            end = length if nl == -1 else nl
            output.append(" " * (end - start))
            pos = end
        elif token == "/*":
            end = _scan_block_comment_end(source, start)
            output.append(_blank_preserving_newlines(source[start:end]))
            pos = end
        elif token == '"':
            end_match = _STRING_END_RE.match(source, start + 1)
            end = length if end_match is None else end_match.end()
            output.append(_mask_normal_string(source[start:end]))
            pos = end
        else:
            hashes = match.group(1) or ""
            terminator = '"' + hashes
            found = source.find(terminator, match.end())
            end = length if found == -1 else found + len(terminator)
            output.append(_blank_preserving_newlines(source[start:end]))
            pos = end
    return "".join(output)


def balanced_invocation(source: str, offset: int) -> str | None:
    """Return the balanced `(...)` clause starting at `offset`, if any."""
    depth = 0
    saw_open = False
    for index in range(offset, len(source)):
        char = source[index]
        if char == "(":
            saw_open = True
            depth += 1
        elif char == ")" and saw_open:
            depth -= 1
            if depth == 0:
                return source[offset : index + 1]
    return None


def platform_cfg_invocations(masked_source: str) -> list[str]:
    """Host-platform cfg invocations in pre-expansion source."""
    compact = "".join(masked_source.split())
    invocations: list[str] = []
    for start in CFG_STARTS:
        cursor = 0
        while True:
            offset = compact.find(start, cursor)
            if offset == -1:
                break
            clause = balanced_invocation(compact, offset)
            if clause is None:
                cursor = offset + len(start)
                continue
            if any(selector in clause for selector in PLATFORM_SELECTORS):
                invocations.append(clause.removeprefix("#["))
            cursor = offset + len(clause)
    return invocations


_CONCRETE_TREE_RE = re.compile(
    r"\b(?:" + "|".join(re.escape(name) for name in CONCRETE_TREES) + r")\b"
)


def concrete_tree_references(masked_source: str) -> list[str]:
    """Direct references to the concrete implementation trees."""
    if masked_source.find("platform_") == -1:
        return []
    return _CONCRETE_TREE_RE.findall(masked_source)


def native_platform_references(masked_source: str) -> list[str]:
    """Native OS APIs and extension traits forbidden outside concrete trees."""
    return [marker for marker in NATIVE_MARKERS if marker in masked_source]


def boundary_sources() -> list[Path]:
    """Every hand-written workspace Rust source file, repo-relative."""
    files: list[Path] = []
    for path in SOURCE_ROOT.glob("**/*.rs"):
        if path.is_file():
            files.append(path)
    files.sort()
    return files


def is_boundary(path: Path) -> bool:
    text = path.as_posix()
    if text == SELECTION_SITE:
        return True
    return any(text.startswith(prefix) for prefix in BOUNDARY_PREFIXES)


def violations() -> set[str]:
    """Repo-relative paths of production files that still select the host."""
    found: set[str] = set()
    for path in boundary_sources():
        if is_boundary(path):
            continue
        try:
            source = path.read_text(encoding="utf-8")
        except OSError:
            continue
        masked = mask_comments_and_strings(source)
        if platform_cfg_invocations(masked) or native_platform_references(masked):
            found.add(path.as_posix())
            continue
        if not path.as_posix().startswith("crates/soldr-platform/"):
            if concrete_tree_references(masked):
                found.add(path.as_posix())
    return found


def main() -> int:
    found = violations()
    if found:
        print("platform-cfg boundary failed:")
        for path in sorted(found):
            print(f"  host selection outside boundary: {path}")
        return 1
    print("platform-cfg boundary: zero violations")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
