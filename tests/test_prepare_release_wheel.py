"""Validate the compiler-free wheel layout for every release target."""

from __future__ import annotations

import base64
import csv
import hashlib
import io
import stat
import tomllib
from email import policy
from email.parser import BytesParser
from pathlib import Path
from zipfile import ZipFile

import pytest
from conftest import fake_tool_transport, load_script_module

ROOT = Path(__file__).resolve().parents[1]
SCRIPTS = ROOT / ".github" / "scripts"
load_script_module(SCRIPTS / "release_artifacts.py")
load_script_module(SCRIPTS / "release_completeness.py")
wheel = load_script_module(
    SCRIPTS / "prepare_release_wheel.py", "prepare_release_wheel"
)
VERSION = tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf-8"))["workspace"][
    "package"
]["version"]


@pytest.mark.parametrize("target", sorted(wheel.WHEEL_TAGS))
def test_pack_wheel_from_staged_binary(target: str, tmp_path: Path) -> None:
    package_dir = tmp_path / "package"
    package_dir.mkdir()
    binary = package_dir / f"soldr{wheel.binary_suffix(target)}"
    binary.write_bytes(b"staged executable bytes\x00\xff")
    staged_hash = hashlib.sha256(binary.read_bytes()).digest()

    output = wheel.pack_wheel(ROOT, target, f"v{VERSION}", package_dir, tmp_path)
    tags = wheel.WHEEL_TAGS[target]
    assert output.name == f"soldr-{VERSION}-py3-none-{tags}.whl"

    prefix = f"soldr-{VERSION}"
    info = f"{prefix}.dist-info"
    script = f"{prefix}.data/scripts/{binary.name}"
    record = f"{info}/RECORD"
    parser = BytesParser(policy=policy.default)
    with ZipFile(output) as archive:
        metadata = parser.parsebytes(archive.read(f"{info}/METADATA"))
        assert metadata["Name"] == "soldr"
        assert metadata["Version"] == VERSION
        assert metadata["Requires-Python"] == ">=3.10"
        assert metadata["License-Expression"] == "AGPL-3.0-only"
        assert "text/markdown" in metadata["Description-Content-Type"]
        assert metadata.get_payload()
        assert "soldr/__init__.py" in archive.namelist()

        wheel_info = parser.parsebytes(archive.read(f"{info}/WHEEL"))
        assert wheel_info["Wheel-Version"] == "1.0"
        assert wheel_info["Root-Is-Purelib"] == "false"
        assert wheel_info.get_all("Tag") == [
            f"py3-none-{tag}" for tag in tags.split(".")
        ]

        entry = archive.getinfo(script)
        assert entry.create_system == 3
        assert stat.S_IMODE(entry.external_attr >> 16) == 0o755
        assert hashlib.sha256(archive.read(script)).digest() == staged_hash

        rows = list(csv.reader(io.StringIO(archive.read(record).decode("utf-8"))))
        assert sorted(row[0] for row in rows) == sorted(archive.namelist())
        for name, digest, size in rows:
            if name == record:
                assert (digest, size) == ("", "")
            else:
                data = archive.read(name)
                encoded = base64.urlsafe_b64encode(hashlib.sha256(data).digest())
                assert digest == "sha256=" + encoded.decode("ascii").rstrip("=")
                assert int(size) == len(data)


def test_pack_wheel_rejects_workspace_version_drift(tmp_path: Path) -> None:
    with pytest.raises(ValueError, match="does not match release"):
        wheel.pack_wheel(ROOT, "x86_64-pc-windows-msvc", "v0.0.0", tmp_path, tmp_path)


def test_gnu_ci_canary_keeps_its_wheel_command(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    calls = []
    for tool in ("uv", "soldr"):
        fake_tool_transport(
            monkeypatch,
            tool,
            lambda plan: calls.append((list(plan.argv), {"env": plan.policy.base_env})),
        )
    assert (
        wheel.main(
            [
                "--target",
                "x86_64-unknown-linux-gnu",
                "--runner-os",
                "Linux",
                "--driver-dir",
                str(tmp_path),
                "--expected-version",
                VERSION,
            ]
        )
        == 0
    )
    assert calls[0][0] == ["uv", "python", "install", "3.13"]
    command, kwargs = calls[1]
    assert command == [
        str(tmp_path / "soldr"),
        "wheel",
        "--release",
        "--target",
        "x86_64-unknown-linux-gnu",
        "--locked",
        "--strip",
        "--target-dir",
        "target",
        "--out",
        "dist",
    ]
    assert kwargs["env"]["SOLDR_RELEASE_CI"] == "1"
