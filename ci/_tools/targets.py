"""Canonical Rust <-> Python `TargetTriple` single source of truth (#5753).

Mirrors `soldr_core::TargetTriple` (`crates/soldr-core/src/core/target_triple.rs`)
and `ci/canonical-targets.json` byte-for-byte. Parity across all three
surfaces (Rust, JSON, Python) is enforced by:
- `crates/soldr-cli/tests/guards/canonical_targets_sync.rs`
- `tests/test_canonical_targets_sync.py`

Plain `Enum` (not `StrEnum`) is required by `.github/scripts/lint_stringly.py`
(`STR005` zero-tolerance mode); use `.as_str()` / `str(triple)` at serialization
edges and `TargetTriple.parse(...)` / `parse_target_triple(...)` at input edges.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import json
import tomllib
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import cast

REPO_ROOT = Path(__file__).resolve().parents[2]
CANONICAL_TARGETS_PATH = REPO_ROOT / "ci" / "canonical-targets.json"
RUST_TOOLCHAIN_PATH = REPO_ROOT / "rust-toolchain.toml"


class TargetOs(Enum):
    """Canonical target operating system (mirrors Rust `soldr_core::Os`)."""

    WINDOWS = "windows"
    DARWIN = "darwin"
    LINUX = "linux"


class TargetArch(Enum):
    """Canonical target CPU architecture (mirrors Rust `soldr_core::Arch`)."""

    X86_64 = "x86_64"
    AARCH64 = "aarch64"


class TargetAbi(Enum):
    """Canonical target ABI/environment (mirrors Rust `soldr_core::Env`)."""

    MSVC = "msvc"
    GNU = "gnu"
    MUSL = "musl"
    NONE = ""


@dataclass(frozen=True)
class _TargetMeta:
    arch: TargetArch
    target_os: TargetOs
    abi: TargetAbi
    rust_cfg_os: str
    rust_cfg_arch: str
    rust_cfg_env: str


class TargetTriple(Enum):
    """Soldr's canonical 9-target list in authoritative `ci/canonical-targets.json` order."""

    X86_64_PC_WINDOWS_MSVC = "x86_64-pc-windows-msvc"
    X86_64_PC_WINDOWS_GNU = "x86_64-pc-windows-gnu"
    AARCH64_PC_WINDOWS_MSVC = "aarch64-pc-windows-msvc"
    X86_64_APPLE_DARWIN = "x86_64-apple-darwin"
    AARCH64_APPLE_DARWIN = "aarch64-apple-darwin"
    X86_64_UNKNOWN_LINUX_GNU = "x86_64-unknown-linux-gnu"
    AARCH64_UNKNOWN_LINUX_GNU = "aarch64-unknown-linux-gnu"
    X86_64_UNKNOWN_LINUX_MUSL = "x86_64-unknown-linux-musl"
    AARCH64_UNKNOWN_LINUX_MUSL = "aarch64-unknown-linux-musl"

    # stringly: edge
    def as_str(self) -> str:
        """Canonical Rust target triple string."""
        return self.value

    # stringly: edge
    def __str__(self) -> str:
        return self.value

    @property
    def _meta(self) -> _TargetMeta:
        return _TARGET_META[self]

    @property
    def arch(self) -> TargetArch:
        return self._meta.arch

    @property
    def target_os(self) -> TargetOs:
        return self._meta.target_os

    @property
    def abi(self) -> TargetAbi:
        return self._meta.abi

    @property
    def is_windows(self) -> bool:
        return self.target_os is TargetOs.WINDOWS

    @property
    def is_darwin(self) -> bool:
        return self.target_os is TargetOs.DARWIN

    @property
    def is_linux(self) -> bool:
        return self.target_os is TargetOs.LINUX

    @property
    def is_unix(self) -> bool:
        return not self.is_windows

    @property
    def is_gnu(self) -> bool:
        return self.abi is TargetAbi.GNU

    @property
    def is_musl(self) -> bool:
        return self.abi is TargetAbi.MUSL

    @property
    def is_msvc(self) -> bool:
        return self.abi is TargetAbi.MSVC

    @property
    def is_windows_msvc(self) -> bool:
        return self.is_windows and self.is_msvc

    @property
    def is_windows_gnu(self) -> bool:
        return self.is_windows and self.is_gnu

    @property
    def is_linux_gnu(self) -> bool:
        return self.is_linux and self.is_gnu

    @property
    def is_linux_musl(self) -> bool:
        return self.is_linux and self.is_musl

    @property
    def is_x86_64(self) -> bool:
        return self.arch is TargetArch.X86_64

    @property
    def is_aarch64(self) -> bool:
        return self.arch is TargetArch.AARCH64

    @property
    def exe_suffix(self) -> str:
        """Executable filename suffix (`.exe` on Windows, `""` elsewhere)."""
        return ".exe" if self.is_windows else ""

    @property
    def archive_ext(self) -> str:
        """Default archive extension (`zip` on Windows, `tar.gz` elsewhere)."""
        return "zip" if self.is_windows else "tar.gz"

    @property
    def rust_cfg_os(self) -> str:
        """Rust `cfg(target_os = ...)` value (`windows`, `macos`, `linux`)."""
        return self._meta.rust_cfg_os

    @property
    def rust_cfg_arch(self) -> str:
        """Rust `cfg(target_arch = ...)` value (`x86_64`, `aarch64`)."""
        return self._meta.rust_cfg_arch

    @property
    def rust_cfg_env(self) -> str:
        """Rust `cfg(target_env = ...)` value (`msvc`, `gnu`, `musl`, or `""`)."""
        return self._meta.rust_cfg_env

    @classmethod
    def parse(cls, raw: str) -> TargetTriple:
        """Parse an exact canonical target triple, rejecting unknown/variant ABIs."""
        parsed = try_parse_target_triple(raw)
        if parsed is None:
            raise ValueError(f"unsupported target triple: {raw.strip()!r}")
        return parsed

    @classmethod
    def try_parse(cls, raw: str) -> TargetTriple | None:
        """Parse an exact canonical target triple, or return `None` if unknown."""
        return try_parse_target_triple(raw)


_TARGET_META: dict[TargetTriple, _TargetMeta] = {
    TargetTriple.X86_64_PC_WINDOWS_MSVC: _TargetMeta(
        TargetArch.X86_64, TargetOs.WINDOWS, TargetAbi.MSVC, "windows", "x86_64", "msvc"
    ),
    TargetTriple.X86_64_PC_WINDOWS_GNU: _TargetMeta(
        TargetArch.X86_64, TargetOs.WINDOWS, TargetAbi.GNU, "windows", "x86_64", "gnu"
    ),
    TargetTriple.AARCH64_PC_WINDOWS_MSVC: _TargetMeta(
        TargetArch.AARCH64,
        TargetOs.WINDOWS,
        TargetAbi.MSVC,
        "windows",
        "aarch64",
        "msvc",
    ),
    TargetTriple.X86_64_APPLE_DARWIN: _TargetMeta(
        TargetArch.X86_64, TargetOs.DARWIN, TargetAbi.NONE, "macos", "x86_64", ""
    ),
    TargetTriple.AARCH64_APPLE_DARWIN: _TargetMeta(
        TargetArch.AARCH64, TargetOs.DARWIN, TargetAbi.NONE, "macos", "aarch64", ""
    ),
    TargetTriple.X86_64_UNKNOWN_LINUX_GNU: _TargetMeta(
        TargetArch.X86_64, TargetOs.LINUX, TargetAbi.GNU, "linux", "x86_64", "gnu"
    ),
    TargetTriple.AARCH64_UNKNOWN_LINUX_GNU: _TargetMeta(
        TargetArch.AARCH64, TargetOs.LINUX, TargetAbi.GNU, "linux", "aarch64", "gnu"
    ),
    TargetTriple.X86_64_UNKNOWN_LINUX_MUSL: _TargetMeta(
        TargetArch.X86_64, TargetOs.LINUX, TargetAbi.MUSL, "linux", "x86_64", "musl"
    ),
    TargetTriple.AARCH64_UNKNOWN_LINUX_MUSL: _TargetMeta(
        TargetArch.AARCH64, TargetOs.LINUX, TargetAbi.MUSL, "linux", "aarch64", "musl"
    ),
}

CANONICAL_TARGET_TRIPLES: tuple[TargetTriple, ...] = tuple(TargetTriple)
_TRIPLE_BY_RAW: dict[str, TargetTriple] = {
    triple.as_str(): triple for triple in CANONICAL_TARGET_TRIPLES
}


# stringly: edge
def try_parse_target_triple(raw: str) -> TargetTriple | None:
    """Parse an exact canonical Rust target triple string, or return `None`."""
    return _TRIPLE_BY_RAW.get(raw.strip())


# stringly: edge
def parse_target_triple(raw: str) -> TargetTriple:
    """Parse an exact canonical Rust target triple string, raising `ValueError` on miss."""
    parsed = try_parse_target_triple(raw)
    if parsed is None:
        raise ValueError(f"unsupported target triple: {raw.strip()!r}")
    return parsed


# stringly: edge
def load_canonical_target_triples(
    contract_path: Path = CANONICAL_TARGETS_PATH,
) -> tuple[TargetTriple, ...]:
    """Load `ci/canonical-targets.json` and assert exact order parity with `TargetTriple`."""
    raw_doc: object = json.loads(contract_path.read_text(encoding="utf-8"))
    if not isinstance(raw_doc, dict):
        raise ValueError(f"{contract_path} must contain a JSON object")
    doc = cast(dict[str, object], raw_doc)
    raw_targets = doc.get("targets")
    if not isinstance(raw_targets, list):
        raise ValueError(f"{contract_path} missing 'targets' list")
    loaded: list[TargetTriple] = []
    for idx, entry_obj in enumerate(cast(list[object], raw_targets)):
        if not isinstance(entry_obj, dict):
            raise ValueError(f"{contract_path}: targets[{idx}] must be an object")
        entry = cast(dict[str, object], entry_obj)
        triple_raw = entry.get("triple")
        if not isinstance(triple_raw, str):
            raise ValueError(f"{contract_path}: targets[{idx}].triple must be a string")
        loaded.append(parse_target_triple(triple_raw))
    result = tuple(loaded)
    if result != CANONICAL_TARGET_TRIPLES:
        raise ValueError(
            f"{contract_path} drifted from ci/_tools/targets.py TargetTriple order: "
            f"json={[t.as_str() for t in result]} vs enum={[t.as_str() for t in CANONICAL_TARGET_TRIPLES]}"
        )
    return result


# stringly: edge
def load_release_included_triples(
    contract_path: Path = CANONICAL_TARGETS_PATH,
) -> tuple[TargetTriple, ...]:
    """Return release-included canonical triples from `ci/canonical-targets.json`."""
    raw_doc: object = json.loads(contract_path.read_text(encoding="utf-8"))
    if not isinstance(raw_doc, dict):
        raise ValueError(f"{contract_path} must contain a JSON object")
    doc = cast(dict[str, object], raw_doc)
    raw_targets = doc.get("targets")
    if not isinstance(raw_targets, list):
        raise ValueError(f"{contract_path} missing 'targets' list")
    included: list[TargetTriple] = []
    for idx, entry_obj in enumerate(cast(list[object], raw_targets)):
        if not isinstance(entry_obj, dict):
            raise ValueError(f"{contract_path}: targets[{idx}] must be an object")
        entry = cast(dict[str, object], entry_obj)
        triple_raw = entry.get("triple")
        release_obj = entry.get("release")
        if not isinstance(triple_raw, str) or not isinstance(release_obj, dict):
            raise ValueError(f"{contract_path}: malformed targets[{idx}] entry")
        release = cast(dict[str, object], release_obj)
        if release.get("status") == "included":
            included.append(parse_target_triple(triple_raw))
    return tuple(included)


# stringly: edge
def read_rust_toolchain_channel(
    toolchain_path: Path = RUST_TOOLCHAIN_PATH,
) -> str:
    """Read `[toolchain].channel` from `rust-toolchain.toml`."""
    raw_doc = tomllib.loads(toolchain_path.read_text(encoding="utf-8"))
    toolchain_obj: object = raw_doc.get("toolchain")
    if not isinstance(toolchain_obj, dict):
        raise ValueError(f"{toolchain_path} missing [toolchain] table")
    toolchain = cast(dict[str, object], toolchain_obj)
    channel = toolchain.get("channel")
    if not isinstance(channel, str) or not channel.strip():
        raise ValueError(f"{toolchain_path} missing non-empty [toolchain].channel")
    return channel.strip()


__all__ = [
    "CANONICAL_TARGETS_PATH",
    "CANONICAL_TARGET_TRIPLES",
    "RUST_TOOLCHAIN_PATH",
    "TargetAbi",
    "TargetArch",
    "TargetOs",
    "TargetTriple",
    "load_canonical_target_triples",
    "load_release_included_triples",
    "parse_target_triple",
    "read_rust_toolchain_channel",
    "try_parse_target_triple",
]
