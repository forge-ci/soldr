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
import asyncio
import os
import shutil
import subprocess
import sys
import tarfile
import tempfile
import tomllib
from dataclasses import dataclass
from pathlib import Path
from typing import Callable, NamedTuple, Sequence

REPO_ROOT = Path(__file__).resolve().parents[2]
for _p in (REPO_ROOT / "src", REPO_ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))  # pyright: ignore[reportSysPathMutation]
# pylint: disable-next=wrong-import-position
from _tools import (  # noqa: E402 -- source-relative bootstrap precedes this import
    AsyncCommandOutcome,
    AsyncCommandTransport,
    AsyncInvocationPlan,
    AsyncMaturinClient,
    AsyncMaturinOptions,
    AsyncSoldrClient,
    AsyncSoldrManifest,
    AsyncSoldrOptions,
    AsyncUvClient,
    CleanupState,
    MaturinSdistRequest,
    PartialOutputStatus,
    PipeDrainState,
    RequirementSpec,
    SoldrCargoRequest,
    SoldrSdistMetadata,
    SoldrVersionRequest,
    TerminationReason,
    UvPipInstallRequest,
    UvVenvRequest,
)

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


@dataclass(frozen=True)
class NestedWorkspaceManifests:
    """Nested `[workspace]` roots and member manifests enclosing local path deps."""

    roots: tuple[str, ...]
    members: tuple[str, ...]


def workspace_version(repo_root: Path = REPO_ROOT) -> str:
    """Read `[workspace.package].version` from root `Cargo.toml`."""
    data = tomllib.loads((repo_root / "Cargo.toml").read_text(encoding="utf-8"))
    return str(data["workspace"]["package"]["version"])


def _collect_nested_workspace_manifests(
    repo_root: Path, rel_paths: Sequence[str]
) -> NestedWorkspaceManifests:
    """Find enclosing nested `[workspace]` roots and member manifests for local deps."""
    roots: set[str] = set()
    members: set[str] = set()
    resolved_root = repo_root.resolve()
    for rel in rel_paths:
        cur = (repo_root / rel).parent.resolve()
        while cur != resolved_root and resolved_root in cur.parents:
            candidate = cur / "Cargo.toml"
            if candidate.is_file():
                doc = tomllib.loads(candidate.read_text(encoding="utf-8"))
                ws = doc.get("workspace")
                if isinstance(ws, dict):
                    ws_rel = cur.relative_to(resolved_root).as_posix()
                    roots.add(f"{ws_rel}/Cargo.toml")
                    for member in ws.get("members", []):
                        if isinstance(member, str):
                            members.add(f"{ws_rel}/{member.rstrip('/')}/Cargo.toml")
                    break
            cur = cur.parent
    return NestedWorkspaceManifests(
        roots=tuple(sorted(roots)),
        members=tuple(sorted(members)),
    )


def nested_workspace_roots(repo_root: Path = REPO_ROOT) -> tuple[str, ...]:
    """Every nested `[workspace]` root `Cargo.toml` enclosing a local path dep."""
    direct = _direct_manifest_paths(repo_root)
    return _collect_nested_workspace_manifests(repo_root, direct).roots


def _path_dep_manifests(table: object) -> list[str]:
    if not isinstance(table, dict):
        return []
    manifests: list[str] = []
    for spec in table.values():
        if isinstance(spec, dict) and isinstance(spec.get("path"), str):
            manifests.append(f"{spec['path'].rstrip('/')}/Cargo.toml")
    return manifests


def _direct_manifest_paths(repo_root: Path) -> list[str]:
    data = tomllib.loads((repo_root / "Cargo.toml").read_text(encoding="utf-8"))
    required: list[str] = []
    workspace = data.get("workspace")
    if isinstance(workspace, dict):
        for member in workspace.get("members", []):
            if isinstance(member, str):
                required.append(f"{member.rstrip('/')}/Cargo.toml")
        required.extend(_path_dep_manifests(workspace.get("dependencies")))
    patch = data.get("patch")
    if isinstance(patch, dict):
        for section in patch.values():
            required.extend(_path_dep_manifests(section))
    return required


def required_manifest_paths(repo_root: Path = REPO_ROOT) -> tuple[str, ...]:
    """Every workspace member, local dep/patch, and enclosing nested workspace manifest."""
    direct = _direct_manifest_paths(repo_root)
    nested = _collect_nested_workspace_manifests(repo_root, direct)
    return tuple(sorted(set(direct) | set(nested.roots) | set(nested.members)))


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


def _transport_for_runner(run: Runner | None) -> AsyncCommandTransport | None:
    if run is None or run is _default_runner:
        return None

    async def _adapted(plan: AsyncInvocationPlan) -> AsyncCommandOutcome:
        proc = run(list(plan.argv))
        stdout_raw = proc.stdout or ""
        stderr_raw = proc.stderr or ""
        stdout_bytes = (
            stdout_raw.encode("utf-8") if isinstance(stdout_raw, str) else stdout_raw
        )
        stderr_bytes = (
            stderr_raw.encode("utf-8") if isinstance(stderr_raw, str) else stderr_raw
        )
        return AsyncCommandOutcome(
            reason=TerminationReason.COMPLETED,
            returncode=proc.returncode,
            stdout=stdout_bytes,
            stderr=stderr_bytes,
            partial=PartialOutputStatus(
                stdout=PipeDrainState.COMPLETE,
                stderr=PipeDrainState.COMPLETE,
                cleanup=CleanupState.NOT_NEEDED,
            ),
            elapsed_secs=0.0,
        )

    return _adapted


def _resolve_maturin_bin(maturin_bin: str | None) -> str | None:
    if maturin_bin:
        return maturin_bin
    local_venv = REPO_ROOT / ".venv" / "bin" / "maturin"
    return str(local_venv) if local_venv.is_file() else None


def verify_sdist_cargo_metadata(
    sdist_path: Path,
    *,
    expected_version: str,
    repo_root: Path = REPO_ROOT,
    run: Runner = _default_runner,
) -> list[str]:
    """Extract `sdist_path` and verify offline `cargo metadata --no-deps` parses every workspace."""
    version = expected_version.lstrip("v")
    manifests = ("Cargo.toml", *nested_workspace_roots(repo_root))
    failures: list[str] = []
    with tempfile.TemporaryDirectory(prefix="soldr-sdist-meta-") as tmp:
        with tarfile.open(sdist_path, "r:gz") as archive:
            archive.extractall(tmp, filter="data")
        extracted_root = Path(tmp) / f"soldr-{version}"
        if not extracted_root.is_dir():
            return [f"extracted sdist missing top-level dir soldr-{version}/"]
        for rel in manifests:
            manifest = extracted_root / rel
            if not manifest.is_file():
                failures.append(f"extracted sdist missing manifest: {rel}")
                continue
            plan = AsyncSoldrManifest().render(
                SoldrCargoRequest(SoldrSdistMetadata(manifest))
            )
            res = run(plan.argv)
            if res.returncode != 0:
                detail = (res.stderr or res.stdout or "").strip()
                failures.append(f"cargo metadata failed for {rel}: {detail}")
    return failures


def build_sdist(
    out_dir: Path,
    *,
    expected_version: str,
    repo_root: Path = REPO_ROOT,
    maturin_bin: str | None = None,
    max_bytes: int = MAX_SDIST_BYTES,
    verify_cargo: bool = True,
    run: Runner = _default_runner,
) -> SdistInspection:
    """Build the sdist into `out_dir` and enforce all completeness/size checks."""
    out_dir.mkdir(parents=True, exist_ok=True)
    transport = _transport_for_runner(run)
    resolved_maturin = _resolve_maturin_bin(maturin_bin)

    async def _run_sdist():
        if resolved_maturin is not None:
            return await AsyncMaturinClient(
                AsyncMaturinOptions(program=resolved_maturin), transport=transport
            ).sdist(
                MaturinSdistRequest(manifest_path=Path(MANIFEST_REL), out_dir=out_dir),
                check=False,
            )
        return await AsyncUvClient(transport=transport).uvx_maturin_sdist(
            from_spec=RequirementSpec("maturin>=1.7,<2"),
            manifest_path=Path(MANIFEST_REL),
            out_dir=out_dir,
            check=False,
        )

    completed = asyncio.run(_run_sdist())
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
    inspection = inspect_sdist(
        matches[0],
        expected_version=expected_version,
        repo_root=repo_root,
        max_bytes=max_bytes,
    )
    if inspection.failures or not verify_cargo:
        return inspection
    cargo_failures = verify_sdist_cargo_metadata(
        matches[0],
        expected_version=expected_version,
        repo_root=repo_root,
        run=run,
    )
    if not cargo_failures:
        return inspection
    return SdistInspection(
        path=inspection.path,
        size_bytes=inspection.size_bytes,
        member_count=inspection.member_count,
        failures=(*inspection.failures, *cargo_failures),
    )


# stringly: edge
def _is_windows_os() -> bool:
    return os.name == "nt"


async def smoke_sdist_async(
    sdist_path: Path,
    *,
    expected_version: str,
    transport: AsyncCommandTransport | None = None,
) -> list[str]:
    """Install `sdist_path` from source in a clean venv and verify `soldr --version`."""
    version = expected_version.lstrip("v")
    if not sdist_path.is_file():
        return [f"sdist archive not found: {sdist_path}"]
    uv = AsyncUvClient(transport=transport)
    with tempfile.TemporaryDirectory(prefix="soldr-sdist-smoke-") as tmp:
        venv_dir = Path(tmp) / "venv"
        venv_res = await uv.venv(UvVenvRequest(venv_dir=venv_dir), check=False)
        if venv_res.returncode != 0:
            return [f"uv venv failed: {(venv_res.stderr or venv_res.stdout).strip()}"]
        is_windows = _is_windows_os()
        bin_dir = venv_dir / ("Scripts" if is_windows else "bin")
        python_exe = bin_dir / ("python.exe" if is_windows else "python")
        soldr_exe = bin_dir / ("soldr.exe" if is_windows else "soldr")
        install_res = await uv.pip_install(
            UvPipInstallRequest(
                python=python_exe,
                requirements=(RequirementSpec(str(sdist_path)),),
            ),
            check=False,
        )
        if install_res.returncode != 0:
            return [
                "uv pip install from sdist failed: "
                f"{(install_res.stderr or install_res.stdout).strip()}"
            ]
        if not soldr_exe.is_file() and shutil.which(str(soldr_exe)) is None:
            return [f"installed venv missing soldr binary at {soldr_exe}"]
        soldr = AsyncSoldrClient(
            AsyncSoldrOptions(program=str(soldr_exe)), transport=transport
        )
        ver_res = await soldr.execute(SoldrVersionRequest(), check=False)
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


def smoke_sdist(
    sdist_path: Path,
    *,
    expected_version: str,
    run: Runner = _default_runner,
) -> list[str]:
    """Install `sdist_path` from source in a clean venv and verify `soldr --version`."""
    return asyncio.run(
        smoke_sdist_async(
            sdist_path,
            expected_version=expected_version,
            transport=_transport_for_runner(run),
        )
    )


class _CheckArgs(NamedTuple):
    version: str | None


class _BuildArgs(NamedTuple):
    out: Path
    version: str | None
    maturin_bin: str | None
    max_bytes: int


class _SmokeArgs(NamedTuple):
    sdist: Path | None
    dist: Path | None
    version: str | None


def parse_cli_args(
    parser: argparse.ArgumentParser, argv: list[str] | None
) -> _CheckArgs | _BuildArgs | _SmokeArgs:
    raw = parser.parse_args(argv)
    if raw.command == "check":
        return _CheckArgs(version=raw.version)
    if raw.command == "build":
        return _BuildArgs(
            out=raw.out,
            version=raw.version,
            maturin_bin=raw.maturin_bin,
            max_bytes=raw.max_bytes,
        )
    if raw.command == "smoke":
        return _SmokeArgs(sdist=raw.sdist, dist=raw.dist, version=raw.version)
    return parser.error("unknown subcommand")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)

    check_p = sub.add_parser(
        "check", help="Validate a disposable sdist during attestation"
    )
    check_p.set_defaults(version=None)
    build_p = sub.add_parser("build", help="Build and validate the PyPI sdist")
    build_p.add_argument("--out", type=Path, default=Path("dist"))
    build_p.add_argument("--version", default=None)
    build_p.add_argument("--maturin-bin", default=None)
    build_p.add_argument("--max-bytes", type=int, default=MAX_SDIST_BYTES)

    smoke_p = sub.add_parser(
        "smoke", help="Install sdist in a clean venv and check --version"
    )
    sdist_group = smoke_p.add_mutually_exclusive_group(required=True)
    sdist_group.add_argument("--sdist", type=Path)
    sdist_group.add_argument("--dist", type=Path)
    smoke_p.add_argument("--version", default=None)

    args = parse_cli_args(parser, argv)
    version = (args.version or workspace_version()).lstrip("v")

    if isinstance(args, _CheckArgs):
        with tempfile.TemporaryDirectory(prefix="soldr-sdist-check-") as tmp:
            return main(["build", "--out", tmp])
    if isinstance(args, _BuildArgs):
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

    if args.sdist is not None:
        sdist_path = args.sdist
    else:
        assert args.dist is not None
        sdist_path = args.dist / f"soldr-{version}.tar.gz"
    failures = smoke_sdist(sdist_path, expected_version=version)
    if failures:
        for failure in failures:
            print(f"::error::{failure}", file=sys.stderr)
        return 1
    print(f"Source-install smoke passed for {sdist_path.name} (soldr {version})")
    return 0


if __name__ == "__main__":
    sys.exit(main())
