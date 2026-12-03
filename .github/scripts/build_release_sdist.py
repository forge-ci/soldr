#!/usr/bin/env python3
"""Build, inspect, and source-install-smoke the soldr PyPI sdist (soldr#4202).

Soldr publishes a source distribution (`soldr-<version>.tar.gz`) alongside the
platform wheels on every release so:
1. Old platform wheels can be pruned to stay within PyPI's 10 GiB project quota
   while keeping older versions installable from source.
2. Unsupported platforms (FreeBSD, riscv64, older glibc) have a real source
   fallback.

The sdist must be self-contained (every workspace member, every `[patch]` path
under `_vender/`, `.cargo/config.toml`, `rust-toolchain.toml`, `Cargo.lock`)
and stay within the 20 MiB size budget.
"""

from __future__ import annotations

import argparse
import os
import shutil
import subprocess
import sys
import tarfile
import tempfile
import tomllib
from dataclasses import dataclass
from pathlib import Path
from typing import Callable, Sequence

REPO_ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(REPO_ROOT / "src"))
# pylint: disable-next=wrong-import-position
from soldr._process import (  # noqa: E402 -- source-relative bootstrap precedes this import
    run_captured,
)

MAX_SDIST_BYTES = 20 * 1024 * 1024  # 20 MiB hard release budget (soldr#4202)
MANIFEST_REL = "crates/soldr-cli/Cargo.toml"

REQUIRED_STATIC_FILES: tuple[str, ...] = (
    "pyproject.toml",
    "Cargo.toml",
    "Cargo.lock",
    ".cargo/config.toml",
    "rust-toolchain.toml",
    "src/soldr/__init__.py",
    MANIFEST_REL,
)

FORBIDDEN_PREFIXES: tuple[str, ...] = (
    "target/",
    "perf/",
    "tests/fixtures/",
    "docs/images/",
    ".git/",
)

FORBIDDEN_SUFFIXES: tuple[str, ...] = (".whl", ".tar.zst")

Runner = Callable[[Sequence[str]], subprocess.CompletedProcess]


@dataclass(frozen=True)
class SdistInspection:
    """Summary of one built sdist archive."""

    path: Path
    size_bytes: int
    member_count: int
    failures: tuple[str, ...]


def workspace_version(repo_root: Path = REPO_ROOT) -> str:
    """Read `[workspace.package].version` from root `Cargo.toml`."""
    data = tomllib.loads((repo_root / "Cargo.toml").read_text(encoding="utf-8"))
    return str(data["workspace"]["package"]["version"])


def required_manifest_paths(repo_root: Path = REPO_ROOT) -> tuple[str, ...]:
    """Every workspace member and local `[patch]` Cargo.toml required by Cargo."""
    data = tomllib.loads((repo_root / "Cargo.toml").read_text(encoding="utf-8"))
    required: list[str] = []
    for member in data.get("workspace", {}).get("members", []):
        required.append(f"{member.rstrip('/')}/Cargo.toml")
    for section in data.get("patch", {}).values():
        if not isinstance(section, dict):
            continue
        for spec in section.values():
            if isinstance(spec, dict) and isinstance(spec.get("path"), str):
                required.append(f"{spec['path'].rstrip('/')}/Cargo.toml")
    for spec in data.get("workspace", {}).get("dependencies", {}).values():
        if isinstance(spec, dict) and isinstance(spec.get("path"), str):
            required.append(f"{spec['path'].rstrip('/')}/Cargo.toml")
    return tuple(sorted(set(required)))


def _strip_archive_root(member_name: str, expected_prefix: str) -> str:
    normalized = member_name.lstrip("./")
    if normalized.startswith(expected_prefix):
        return normalized[len(expected_prefix) :]
    return normalized


def inspect_sdist(
    sdist_path: Path,
    *,
    expected_version: str,
    repo_root: Path = REPO_ROOT,
    max_bytes: int = MAX_SDIST_BYTES,
) -> SdistInspection:
    """Validate sdist filename, size budget, required files, and forbidden bloat."""
    version = expected_version.lstrip("v")
    expected_name = f"soldr-{version}.tar.gz"
    failures: list[str] = []
    if not sdist_path.is_file():
        return SdistInspection(sdist_path, 0, 0, (f"sdist missing: {sdist_path}",))
    size_bytes = sdist_path.stat().st_size
    if sdist_path.name != expected_name:
        failures.append(
            f"unexpected sdist filename {sdist_path.name!r} (expected {expected_name!r})"
        )
    if size_bytes > max_bytes:
        failures.append(
            f"sdist {sdist_path.name} is {size_bytes} bytes, exceeding the "
            f"{max_bytes}-byte (20 MiB) budget (soldr#4202)"
        )
    expected_prefix = f"soldr-{version}/"
    with tarfile.open(sdist_path, "r:gz") as archive:
        rel_members = {
            _strip_archive_root(member.name, expected_prefix)
            for member in archive.getmembers()
            if member.isfile()
        }
    failures.extend(_check_required_members(rel_members, repo_root))
    failures.extend(_check_forbidden_members(rel_members))
    return SdistInspection(
        path=sdist_path,
        size_bytes=size_bytes,
        member_count=len(rel_members),
        failures=tuple(failures),
    )


def _check_required_members(rel_members: set[str], repo_root: Path) -> list[str]:
    required = (*REQUIRED_STATIC_FILES, *required_manifest_paths(repo_root))
    return [
        f"sdist missing required build file: {rel}"
        for rel in sorted(set(required))
        if rel not in rel_members
    ]


def _check_forbidden_members(rel_members: set[str]) -> list[str]:
    bad: list[str] = []
    for rel in sorted(rel_members):
        if rel.startswith(FORBIDDEN_PREFIXES) or rel.endswith(FORBIDDEN_SUFFIXES):
            bad.append(f"sdist contains forbidden/bloated file: {rel}")
    return bad[:20]


def _default_runner(args: Sequence[str]) -> subprocess.CompletedProcess:
    return run_captured(list(args), capture_output=True, text=True, check=False)


def _maturin_command(out_dir: Path, maturin_bin: str | None) -> list[str]:
    if maturin_bin:
        return [
            maturin_bin,
            "sdist",
            "--manifest-path",
            MANIFEST_REL,
            "--out",
            str(out_dir),
        ]
    local_venv = REPO_ROOT / ".venv" / "bin" / "maturin"
    if local_venv.is_file():
        return [
            str(local_venv),
            "sdist",
            "--manifest-path",
            MANIFEST_REL,
            "--out",
            str(out_dir),
        ]
    return [
        "uvx",
        "--from",
        "maturin>=1.7,<2",
        "maturin",
        "sdist",
        "--manifest-path",
        MANIFEST_REL,
        "--out",
        str(out_dir),
    ]


def build_sdist(
    out_dir: Path,
    *,
    expected_version: str,
    repo_root: Path = REPO_ROOT,
    maturin_bin: str | None = None,
    max_bytes: int = MAX_SDIST_BYTES,
    run: Runner = _default_runner,
) -> SdistInspection:
    """Build the sdist into `out_dir` and enforce all completeness/size checks."""
    out_dir.mkdir(parents=True, exist_ok=True)
    cmd = _maturin_command(out_dir, maturin_bin)
    completed = run(cmd)
    if completed.returncode != 0:
        detail = (completed.stderr or completed.stdout or "").strip()
        return SdistInspection(
            out_dir / f"soldr-{expected_version.lstrip('v')}.tar.gz",
            0,
            0,
            (f"maturin sdist failed (rc={completed.returncode}): {detail}",),
        )
    matches = sorted(out_dir.glob("soldr-*.tar.gz"))
    if len(matches) != 1:
        return SdistInspection(
            out_dir,
            0,
            0,
            (
                f"expected 1 sdist archive in {out_dir}, found {[p.name for p in matches]}",
            ),
        )
    return inspect_sdist(
        matches[0],
        expected_version=expected_version,
        repo_root=repo_root,
        max_bytes=max_bytes,
    )


def smoke_sdist(
    sdist_path: Path,
    *,
    expected_version: str,
    run: Runner = _default_runner,
) -> list[str]:
    """Install `sdist_path` from source in a clean venv and verify `soldr --version`."""
    version = expected_version.lstrip("v")
    if not sdist_path.is_file():
        return [f"sdist archive not found: {sdist_path}"]
    with tempfile.TemporaryDirectory(prefix="soldr-sdist-smoke-") as tmp:
        venv_dir = Path(tmp) / "venv"
        venv_res = run(["uv", "venv", str(venv_dir)])
        if venv_res.returncode != 0:
            return [f"uv venv failed: {(venv_res.stderr or venv_res.stdout).strip()}"]
        bin_dir = venv_dir / ("Scripts" if os.name == "nt" else "bin")
        python_exe = bin_dir / ("python.exe" if os.name == "nt" else "python")
        soldr_exe = bin_dir / ("soldr.exe" if os.name == "nt" else "soldr")
        install_res = run(
            [
                "uv",
                "pip",
                "install",
                "--python",
                str(python_exe),
                "--no-binary",
                "soldr",
                str(sdist_path),
            ]
        )
        if install_res.returncode != 0:
            return [
                "uv pip install --no-binary soldr failed: "
                f"{(install_res.stderr or install_res.stdout).strip()}"
            ]
        if not soldr_exe.is_file() and shutil.which(str(soldr_exe)) is None:
            return [f"installed venv missing soldr binary at {soldr_exe}"]
        ver_res = run([str(soldr_exe), "--version"])
        if ver_res.returncode != 0:
            return [
                f"soldr --version failed: {(ver_res.stderr or ver_res.stdout).strip()}"
            ]
        output = (ver_res.stdout or "").strip()
        if version not in output:
            return [
                f"soldr --version reported {output!r}, expected version {version!r}"
            ]
    return []


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)

    build_p = sub.add_parser("build", help="Build and validate the PyPI sdist")
    build_p.add_argument("--out", type=Path, default=Path("dist"))
    build_p.add_argument("--version", default=None)
    build_p.add_argument("--maturin-bin", default=None)
    build_p.add_argument("--max-bytes", type=int, default=MAX_SDIST_BYTES)

    smoke_p = sub.add_parser(
        "smoke", help="Install sdist in a clean venv and check --version"
    )
    smoke_p.add_argument("--sdist", type=Path, required=True)
    smoke_p.add_argument("--version", default=None)

    args = parser.parse_args(argv)
    version = (args.version or workspace_version()).lstrip("v")

    if args.command == "build":
        result = build_sdist(
            args.out,
            expected_version=version,
            maturin_bin=args.maturin_bin,
            max_bytes=args.max_bytes,
        )
        if result.failures:
            for failure in result.failures:
                print(f"::error::{failure}", file=sys.stderr)
            return 1
        print(
            f"Built and validated sdist {result.path.name}: "
            f"{result.size_bytes} bytes ({result.size_bytes / (1024 * 1024):.2f} MiB), "
            f"{result.member_count} files"
        )
        return 0

    failures = smoke_sdist(args.sdist, expected_version=version)
    if failures:
        for failure in failures:
            print(f"::error::{failure}", file=sys.stderr)
        return 1
    print(f"Source-install smoke passed for {args.sdist.name} (soldr {version})")
    return 0


if __name__ == "__main__":
    sys.exit(main())
