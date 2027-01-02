#!/usr/bin/env python3
"""Smoke the combined `tar.zst` release archive (soldr#2469 step 2.2).

Extracted from 105 lines of inline bash. This is the last gate before an
archive reaches the GitHub release, and it exists because of two shipped
regressions:

* **soldr#1140 / #1202** — a release shipped a 332 KiB *stub* where the real
  ~13-15 MB `soldr` belongs. Hence the 2 MiB floor, which is checked on every
  lane including cross-arch ones where the binary cannot be executed at all.
* **soldr#1202 (v0.7.87)** — that stub's `soldr --version` printed
  `soldr 0.0.1`, passing every "starts with soldr " check, while `soldr
  version --json` produced **empty stdout** and broke every downstream JSON
  consumer including setup-soldr's verify step. `--version` and `version
  --json` are distinct code paths (clap's built-in flag versus the
  `Commands::Version` arm), so both are checked.

The decisions are pure functions — which entries an archive must carry, when
the runner may execute the archive's binary, and whether a `version --json`
payload is acceptable — so the incidents above are unit-tested rather than
re-derived by reading bash.

Usage (CI):
    python3 .github/scripts/release_archive_smoke.py \\
        --version v0.9.2 --target x86_64-unknown-linux-gnu \\
        --binary soldr --archive dist/soldr-v0.9.2-...tar.zst \\
        --driver target/release/soldr --runner-os Linux
"""

# pyright: strict

from __future__ import annotations

import argparse
import asyncio
import platform
import subprocess
import sys
import tempfile
from collections.abc import Callable
from enum import Enum
from pathlib import Path
from typing import NamedTuple

_BOOT_ROOT = Path(__file__).resolve().parents[2]
for _p in (Path(__file__).resolve().parent, _BOOT_ROOT / "src", _BOOT_ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))
# pylint: disable-next=wrong-import-position,wrong-import-order
from _ci_domain import TargetArch, parse_target_arch  # noqa: E402
from _tools import (  # noqa: E402
    AsyncSoldrClient,
    AsyncSoldrOptions,
    SoldrVersionJsonRequest,
    SoldrVersionRequest,
)
from _tools.targets import try_parse_target_triple  # noqa: E402
from release_artifacts import (  # noqa: E402
    RunnerOs,
    binary_suffix,
    normalized_release_version,
    parse_runner_os,
    runner_binary_suffix,
    version_json_status,
)


class _VersionStatus(Enum):
    EMPTY = "empty"
    MISMATCH = "mismatch"
    INVALID = "invalid"
    OK = "ok"


def parse_version_status(raw: str | None) -> _VersionStatus:
    if raw == "empty":
        return _VersionStatus.EMPTY
    if raw == "mismatch":
        return _VersionStatus.MISMATCH
    if raw == "invalid":
        return _VersionStatus.INVALID
    return _VersionStatus.OK


import soldr._env as _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._process import (  # noqa: E402  # pylint: disable=wrong-import-position
    run_captured,
)

# soldr#1202: real soldr is ~13-15 MB on every platform. Two MiB is far below
# that and far above any conceivable stub, so it rejects the regression
# without becoming a size assertion nobody can maintain.
MIN_SOLDR_BYTES = 2 * 1024 * 1024


class SmokeError(RuntimeError):
    """An archive defect that must stop the release."""


def required_entries(target: str, binary: str) -> list[str]:
    """Every archive ships soldr, its daemon, crgx, cargo-chef, a manifest."""
    suffix = binary_suffix(target)
    return [
        binary,
        f"soldr-daemon{suffix}",
        f"crgx{suffix}",
        f"cargo-chef{suffix}",
        "manifest.json",
    ]


def archive_path(version: str, target: str, dist_dir: Path) -> Path:
    return dist_dir / f"soldr-{version}-{target}.tar.zst"


def driver_path(runner_os: str, driver_dir: Path) -> Path:
    return driver_dir / f"soldr{runner_binary_suffix(runner_os)}"


def native_arch_match(runner_os: str, runner_arch: str, target: str) -> bool:
    """Whether this runner can execute the archive's binary.

    Cross-arch archives cannot run — an aarch64 build on an x86_64 release
    runner — so the dynamic checks are gated on a match and the static ones
    (layout, stub floor) are not.

    `arm64` is listed beside `aarch64` because that is what `uname -m` reports
    on Apple silicon; dropping it would silently skip every dynamic check on
    the macOS ARM lane while still reporting success.
    """
    parsed_triple = try_parse_target_triple(target)
    if parsed_triple is None:
        return False
    parsed_os = parse_runner_os(runner_os)
    os_matches = (
        (parsed_os is RunnerOs.LINUX and parsed_triple.is_linux)
        or (parsed_os is RunnerOs.MACOS and parsed_triple.is_darwin)
        or (parsed_os is RunnerOs.WINDOWS and parsed_triple.is_windows)
    )
    parsed_arch = parse_target_arch(runner_arch)
    arch_matches = (parsed_arch is TargetArch.X86_64 and parsed_triple.is_x86_64) or (
        parsed_arch is TargetArch.AARCH64 and parsed_triple.is_aarch64
    )
    return os_matches and arch_matches


def stub_floor_problem(size: int, name: str) -> str | None:
    if size >= MIN_SOLDR_BYTES:
        return None
    return (
        f"ERROR: '{name}' is {size} bytes; expected >= {MIN_SOLDR_BYTES} (2 MiB). "
        "This is the soldr#1140 / soldr#1202 stub-binary regression — the release "
        "archive shipped a placeholder instead of the real soldr binary."
    )


def version_json_problem(output: str, expected_version: str) -> str | None:
    """Validate `soldr version --json` the way the incident requires.

    Empty stdout is the v0.7.87 signature. The normalized version comparison
    lives in ``release_artifacts`` so every release smoke gate follows the
    same contract.
    """
    status = parse_version_status(version_json_status(output, expected_version))
    if status is _VersionStatus.EMPTY:
        return (
            "ERROR: 'soldr version --json' produced empty stdout — likely a stub "
            "binary (soldr#1140 / soldr#1202)."
        )
    if status in (_VersionStatus.MISMATCH, _VersionStatus.INVALID):
        return (
            "ERROR: 'soldr version --json' output does not include "
            f"soldr_version={expected_version} (soldr#1202)."
        )
    return None


def expected_reported_version(version: str, suffix: str | None) -> str:
    """The version the archive's soldr must report.

    A locally patched build (gh-runner#930, `SOLDR_VERSION_SUFFIX=dell.<sha12>`)
    reports `<base>+<suffix>`; soldr-core's build.rs refuses a suffix on an
    official release build, so a release smoke never sees one.
    """
    base = normalized_release_version(version)
    suffix = (suffix or "").strip()
    return f"{base}+{suffix}" if suffix else base


def find_pdb(extract_dir: Path) -> Path | None:
    for name in ("soldr.pdb", "soldr_cli.pdb"):
        candidate = extract_dir / name
        if candidate.is_file():
            return candidate
    return None


def run(command: list[str]) -> subprocess.CompletedProcess[str]:
    return run_captured(command, capture_output=True, text=True, check=False)


class _CliArgs(NamedTuple):
    version: str
    target: str
    binary: str
    archive: str
    driver: str
    dist: Path
    driver_dir: Path
    runner_os: str


def _parse_cli_args(
    parser: argparse.ArgumentParser, argv: list[str] | None
) -> _CliArgs:
    raw = parser.parse_args(argv)
    if (
        not isinstance(raw.version, str)
        or not isinstance(raw.target, str)
        or not isinstance(raw.binary, str)
        or not isinstance(raw.archive, str | None)
        or not isinstance(raw.driver, str | None)
        or not isinstance(raw.dist, Path)
        or not isinstance(raw.driver_dir, Path)
        or not isinstance(raw.runner_os, str)
    ):
        raise ValueError("Invalid parsed command-line arguments")
    if raw.archive is None:
        raw.archive = str(archive_path(raw.version, raw.target, raw.dist))
    if raw.driver is None:
        raw.driver = str(driver_path(raw.runner_os, raw.driver_dir))
    return _CliArgs(
        version=raw.version,
        target=raw.target,
        binary=raw.binary,
        archive=raw.archive,
        driver=raw.driver,
        dist=raw.dist,
        driver_dir=raw.driver_dir,
        runner_os=raw.runner_os,
    )


def smoke(args: _CliArgs) -> None:  # noqa: C901
    archive_raw: str = args.archive
    driver_raw: str = args.driver
    target: str = args.target
    binary: str = args.binary
    runner_os: str = args.runner_os
    version: str = args.version

    archive = Path(archive_raw)
    if not archive.is_file():
        raise SmokeError(f"missing archive: {archive}")

    with tempfile.TemporaryDirectory(prefix="soldr-archive-smoke-") as raw_extract:
        extract = Path(raw_extract)
        driver_client = AsyncSoldrClient(AsyncSoldrOptions(program=driver_raw))
        extracted = asyncio.run(
            driver_client.archive_extract(archive, extract, check=False)
        )
        if extracted.returncode != 0:
            raise SmokeError(
                f"archive extraction failed:\n{extracted.stdout}\n{extracted.stderr}"
            )
        print("--- extracted layout ---")
        for entry in sorted(extract.iterdir()):
            print(f"  {entry.name}")

        for required in required_entries(target, binary):
            if not (extract / required).is_file():
                raise SmokeError(f"missing {required} in {archive}")

        suffix = binary_suffix(target)
        if suffix and find_pdb(extract) is None:
            raise SmokeError(f"missing soldr PDB sidecar in {archive}")

        print("--- extracted manifest.json ---")
        print((extract / "manifest.json").read_text(encoding="utf-8"))

        soldr = extract / binary
        problem = stub_floor_problem(soldr.stat().st_size, str(soldr))
        if problem:
            raise SmokeError(problem)
        print(
            f"archive smoke test — {binary} size {soldr.stat().st_size} bytes "
            f">= {MIN_SOLDR_BYTES} floor OK"
        )

        runner_arch = platform.machine()
        if not native_arch_match(runner_os, runner_arch, target):
            print(
                f"skipping --version (runner {runner_os}/{runner_arch} vs target {target})"
            )
            return

        soldr_client = AsyncSoldrClient(AsyncSoldrOptions(program=str(soldr)))
        version_flag = asyncio.run(
            soldr_client.execute(SoldrVersionRequest(), check=False)
        )
        if version_flag.returncode != 0:
            raise SmokeError(f"`soldr --version` failed:\n{version_flag.stderr}")
        print(version_flag.stdout.strip())

        version_json = asyncio.run(
            soldr_client.execute(SoldrVersionJsonRequest(), check=False)
        )
        problem = version_json_problem(
            version_json.stdout,
            expected_reported_version(version, _env.get(EnvKey.SOLDR_VERSION_SUFFIX)),
        )
        if problem:
            raise SmokeError(problem)
        print(f"soldr version --json output: {version_json.stdout.strip()}")

        for tool, tool_args in (
            (f"soldr-daemon{suffix}", ["--help"]),
            (f"crgx{suffix}", ["--version"]),
            (f"cargo-chef{suffix}", ["--version"]),
        ):
            result = run([str(extract / tool), *tool_args])
            if result.returncode != 0:
                raise SmokeError(f"bundled {tool} failed:\n{result.stderr}")


def main(
    argv: list[str] | None = None,
    *,
    run_smoke: Callable[[_CliArgs], None] = smoke,
) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--version", required=True)
    parser.add_argument("--target", required=True)
    parser.add_argument("--binary", required=True, help="soldr binary name in archive")
    parser.add_argument("--archive", default=None)
    parser.add_argument("--driver", default=None, help="host soldr used to extract")
    parser.add_argument("--dist", type=Path, default=Path("dist"))
    parser.add_argument("--driver-dir", type=Path, default=Path("target/release"))
    parser.add_argument(
        "--runner-os", required=True, choices=["Linux", "macOS", "Windows"]
    )
    args = _parse_cli_args(parser, argv)
    try:
        run_smoke(args)
    except SmokeError as error:
        print(str(error), file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
