#!/usr/bin/env python3
"""Package the staged release executable and Python sources into one wheel."""

# pyright: strict

from __future__ import annotations

import argparse
import asyncio
import base64
import csv
import hashlib
import io
import stat
import sys
import tomllib
from collections.abc import Sequence
from pathlib import Path
from typing import NamedTuple
from zipfile import ZIP_DEFLATED, ZipFile, ZipInfo

_BOOT_ROOT = Path(__file__).resolve().parents[2]
for _p in (
    Path(__file__).resolve().parent,
    _BOOT_ROOT / "src",
    _BOOT_ROOT / "ci",
):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))

from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncCommandTransport,
    AsyncSoldrClient,
    AsyncSoldrError,
    AsyncSoldrOptions,
    AsyncUvClient,
    AsyncUvError,
    PythonSpec,
    SoldrWheelRequest,
    StdioMode,
)
from release_artifacts import (  # noqa: E402  # pylint: disable=wrong-import-position
    binary_suffix,
    normalized_release_version,
)
from release_completeness import (  # noqa: E402  # pylint: disable=wrong-import-position
    PYPI_PROJECT,
    REPO_ROOT,
    WHEEL_TAGS,
    wheel_filename,
)

import soldr._env as _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position


def package_metadata(root: Path, version: str) -> bytes:
    project = tomllib.loads((root / "pyproject.toml").read_text(encoding="utf-8"))[
        "project"
    ]
    headers = [
        ("Metadata-Version", "2.4"),
        ("Name", project["name"]),
        ("Version", version),
        ("Summary", project["description"]),
        ("Requires-Python", project["requires-python"]),
        ("License-Expression", project["license"]),
        ("License-File", "LICENSE"),
        ("License-File", "LICENSE-BSD-3-Clause"),
        ("Author", ", ".join(author["name"] for author in project["authors"])),
        ("Keywords", ",".join(project["keywords"])),
        ("Description-Content-Type", "text/markdown; charset=UTF-8"),
    ]
    headers.extend(("Classifier", value) for value in project["classifiers"])
    headers.extend(
        ("Project-URL", f"{label}, {url}") for label, url in project["urls"].items()
    )
    readme = (root / project["readme"]).read_text(encoding="utf-8")
    return (
        "".join(f"{key}: {value}\n" for key, value in headers) + "\n" + readme
    ).encode("utf-8")


def checked_workspace_version(root: Path, expected_version: str) -> str:
    version = tomllib.loads((root / "Cargo.toml").read_text(encoding="utf-8"))[
        "workspace"
    ]["package"]["version"]
    expected = normalized_release_version(expected_version)
    if version != expected:
        raise ValueError(
            f"workspace version ({version}) does not match release ({expected})"
        )
    return version


# stringly: edge
def _is_package_source_file(path: Path) -> bool:
    return path.is_file() and "__pycache__" not in path.parts and path.suffix != ".pyc"


def pack_wheel(
    root: Path, target: str, expected_version: str, package_dir: Path, dist: Path
) -> Path:
    """Write a platform wheel using the exact bytes shipped in the release archive."""
    version = checked_workspace_version(root, expected_version)
    binary = package_dir / f"soldr{binary_suffix(target)}"
    executable = binary.read_bytes()
    if not executable:
        raise ValueError(f"staged executable is empty: {binary}")

    stem = f"{PYPI_PROJECT}-{version}"
    info_dir = f"{stem}.dist-info"
    wheel_headers = ["Wheel-Version: 1.0", "Generator: soldr", "Root-Is-Purelib: false"]
    wheel_headers.extend(
        f"Tag: py3-none-{tag}" for tag in WHEEL_TAGS[target].split(".")
    )
    members = {
        f"{stem}.data/scripts/{binary.name}": (executable, 0o755),
        f"{info_dir}/METADATA": (package_metadata(root, version), 0o644),
        f"{info_dir}/WHEEL": (("\n".join(wheel_headers) + "\n").encode("ascii"), 0o644),
    }
    for name in ("LICENSE", "LICENSE-BSD-3-Clause"):
        members[f"{info_dir}/licenses/{name}"] = ((root / name).read_bytes(), 0o644)
    source = root / "src"
    for path in sorted((source / PYPI_PROJECT).rglob("*")):
        if _is_package_source_file(path):
            members[path.relative_to(source).as_posix()] = (path.read_bytes(), 0o644)

    record = io.StringIO(newline="")
    writer = csv.writer(record, lineterminator="\n")
    for name, (data, _) in members.items():
        digest = base64.urlsafe_b64encode(hashlib.sha256(data).digest()).rstrip(b"=")
        writer.writerow((name, f"sha256={digest.decode('ascii')}", len(data)))
    record_path = f"{info_dir}/RECORD"
    writer.writerow((record_path, "", ""))
    members[record_path] = (record.getvalue().encode("utf-8"), 0o644)

    dist.mkdir(parents=True, exist_ok=True)
    wheel_path = dist / wheel_filename(version, target)
    with ZipFile(wheel_path, "w", compression=ZIP_DEFLATED) as wheel:
        for name, (data, mode) in members.items():
            entry = ZipInfo(name)
            entry.create_system = 3  # Unix file type and permissions.
            entry.external_attr = (stat.S_IFREG | mode) << 16
            wheel.writestr(entry, data, compress_type=ZIP_DEFLATED)
    return wheel_path


async def build_wheel_canary_async(
    driver: Path,
    target: str,
    expected_version: str,
    *,
    uv_transport: AsyncCommandTransport | None = None,
    soldr_transport: AsyncCommandTransport | None = None,
) -> None:
    """Exercise the public Soldr wheel command in the GNU cross-wheel CI job."""
    checked_workspace_version(REPO_ROOT, expected_version)
    uv = AsyncUvClient(transport=uv_transport)
    await uv.python_install(PythonSpec("3.13"), stdio_mode=StdioMode.INHERIT)
    soldr = AsyncSoldrClient(
        AsyncSoldrOptions(program=str(driver.resolve())),
        transport=soldr_transport,
    )
    await soldr.wheel(
        SoldrWheelRequest(
            target=target,
            release=True,
            locked=True,
            strip=True,
            target_dir=Path("target"),
            out_dir=Path("dist"),
        ),
        env=_env.child_env(values={EnvKey.SOLDR_RELEASE_CI: "1"}),
        stdio_mode=StdioMode.INHERIT,
    )


def build_wheel_canary(driver: Path, target: str, expected_version: str) -> None:
    """Exercise the public Soldr wheel command in the GNU cross-wheel CI job."""
    asyncio.run(build_wheel_canary_async(driver, target, expected_version))


class _CliArgs(NamedTuple):
    target: str
    expected_version: str
    package_dir: Path
    dist: Path
    runner_os: str | None
    driver_dir: Path


def parse_cli_args(
    parser: argparse.ArgumentParser,
    argv: Sequence[str] | None,
) -> _CliArgs:
    raw = parser.parse_args(argv)
    return _CliArgs(
        target=raw.target,
        expected_version=raw.expected_version,
        package_dir=raw.package_dir,
        dist=raw.dist,
        runner_os=raw.runner_os,
        driver_dir=raw.driver_dir,
    )


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--target", choices=WHEEL_TAGS, required=True)
    parser.add_argument("--expected-version", required=True)
    parser.add_argument("--package-dir", type=Path, default=Path("dist/package"))
    parser.add_argument("--dist", type=Path, default=Path("dist"))
    parser.add_argument("--runner-os", choices=["Linux"], help="Run the GNU CI canary")
    parser.add_argument("--driver-dir", type=Path, default=Path("target/release"))
    args = parse_cli_args(parser, argv)
    try:
        if args.runner_os:
            build_wheel_canary(
                args.driver_dir / "soldr", args.target, args.expected_version
            )
            return 0
        wheel_path = pack_wheel(
            REPO_ROOT, args.target, args.expected_version, args.package_dir, args.dist
        )
    except (OSError, ValueError, AsyncUvError, AsyncSoldrError) as exc:
        parser.exit(1, f"could not prepare wheel: {exc}\n")
    print(f"Packaged {wheel_path}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
