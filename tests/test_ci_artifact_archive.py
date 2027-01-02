"""Tests for zstd-9 CI artifact compression/extraction (forge-ci/gh-runner#558)."""

from __future__ import annotations

import shutil
import subprocess
import sys
from dataclasses import dataclass
from pathlib import Path
from types import SimpleNamespace
from typing import Protocol, runtime_checkable

import pytest
from conftest import fake_tool_transport, load_script_module


@runtime_checkable
class _Writable(Protocol):
    # A captured stdout: any file-like object with `write`.
    def write(self, text: str, /) -> object: ...


@dataclass(frozen=True)
class FallbackCall:
    stage_dir: Path
    output: Path
    level: int


REPO_ROOT = Path(__file__).resolve().parents[1]
WORKFLOWS = REPO_ROOT / ".github" / "workflows"
SCRIPTS_DIR = REPO_ROOT / ".github" / "scripts"

ci_artifact_archive = load_script_module(
    SCRIPTS_DIR / "ci_artifact_archive.py", "ci_artifact_archive"
)


def _create_stage_dir(root: Path) -> Path:
    stage = root / "stage"
    (stage / "tools").mkdir(parents=True)
    (stage / "fixtures" / "sample").mkdir(parents=True)
    (stage / "soldr").write_bytes(b"ELF-payload-" * 8192)
    (stage / "soldr").chmod(0o755)
    (stage / "tools" / "cargo-nextest").write_bytes(b"nextest-bin-" * 1024)
    (stage / "tools" / "cargo-nextest").chmod(0o755)
    (stage / "fixtures" / "sample" / "Cargo.toml").write_text(
        '[package]\nname = "sample"\n', encoding="utf-8"
    )
    return stage


@pytest.mark.skipif(shutil.which("zstd") is None, reason="zstd not on PATH")
def test_pack_unpack_and_recompress_round_trip(tmp_path: Path) -> None:
    stage = _create_stage_dir(tmp_path)
    archive = tmp_path / "out" / "package.tar.zst"

    ci_artifact_archive.pack(stage_dir=stage, output=archive, zstd_level=9)
    assert archive.is_file()
    assert archive.stat().st_size < ci_artifact_archive.directory_bytes(stage)

    # Recompressing a level-1 archive at level-9 produces a valid archive.
    level1 = tmp_path / "out" / "tests.tar.zst"
    ci_artifact_archive.pack(stage_dir=stage, output=level1, zstd_level=1)
    ci_artifact_archive.recompress(archive=level1, zstd_level=9)

    dest = tmp_path / "unpacked"
    unpacked = ci_artifact_archive.unpack(
        archive=archive, dest=dest, remove_archive=True
    )
    assert unpacked is True
    assert not archive.exists()
    assert (dest / "soldr").read_bytes() == (stage / "soldr").read_bytes()
    assert (dest / "tools" / "cargo-nextest").read_bytes() == (
        stage / "tools" / "cargo-nextest"
    ).read_bytes()
    assert (dest / "fixtures" / "sample" / "Cargo.toml").read_text(
        encoding="utf-8"
    ) == '[package]\nname = "sample"\n'


def test_unpack_if_exists_skips_missing_archive(tmp_path: Path) -> None:
    missing = tmp_path / "missing.tar.zst"
    dest = tmp_path / "dest"
    assert (
        ci_artifact_archive.unpack(archive=missing, dest=dest, if_exists=True) is False
    )
    assert not dest.exists()


def test_pack_prefers_soldr_archive_and_falls_back_on_legacy_driver(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    stage = _create_stage_dir(tmp_path)
    fake_soldr = tmp_path / "soldr"
    fake_soldr.write_bytes(b"#!/bin/sh\n")
    archive = tmp_path / "package.tar.zst"
    seen_commands: list[list[str]] = []

    def fake_run(cmd: list[str], **kwargs: object) -> SimpleNamespace:
        seen_commands.append(cmd)
        stdout = kwargs.get("stdout")
        if isinstance(stdout, _Writable):
            assert isinstance(stdout, _Writable)
            stdout.write("soldr archive: wrote\n")
        archive.write_bytes(b"compressed-bytes")
        return SimpleNamespace(returncode=0)

    fake_tool_transport(monkeypatch, "soldr", lambda plan: fake_run(list(plan.argv)))
    ci_artifact_archive.pack(
        stage_dir=stage, output=archive, zstd_level=9, soldr_bin=fake_soldr
    )
    assert seen_commands == [
        [
            str(fake_soldr),
            "archive",
            "--stage-dir",
            str(stage),
            "--output",
            str(archive),
            "--zstd-level",
            "9",
        ]
    ]

    # Legacy driver without --zstd-level falls back cleanly to tar | zstd.
    fallback_called: list[FallbackCall] = []

    def legacy_run(_cmd: list[str], **kwargs: object) -> SimpleNamespace:
        stdout = kwargs.get("stdout")
        if isinstance(stdout, _Writable):
            stdout.write("error: unexpected argument '--zstd-level' found\n")
        return SimpleNamespace(
            returncode=2, stderr="error: unexpected argument '--zstd-level' found"
        )

    def fake_tar_zstd(stage_dir: Path, output: Path, level: int) -> None:
        fallback_called.append(
            FallbackCall(stage_dir=stage_dir, output=output, level=level)
        )
        output.write_bytes(b"fallback-bytes")

    fake_tool_transport(monkeypatch, "soldr", lambda plan: legacy_run(list(plan.argv)))
    archive2 = tmp_path / "package2.tar.zst"
    ci_artifact_archive.pack(
        stage_dir=stage,
        output=archive2,
        zstd_level=9,
        soldr_bin=fake_soldr,
        tar_zstd=fake_tar_zstd,
    )
    assert fallback_called == [FallbackCall(stage_dir=stage, output=archive2, level=9)]


def test_windows_extraction_prioritizes_system32_tar(tmp_path: Path) -> None:
    fake_system_tar = tmp_path / "tar.exe"
    fake_system_tar.write_bytes(b"MZ")
    cmds = ci_artifact_archive._extraction_commands(
        tmp_path / "pkg.tar.zst",
        tmp_path / "dest",
        platform="win32",
        windows_system_tar=fake_system_tar,
    )
    assert cmds[0][0] == str(fake_system_tar)
    assert cmds[1][:2] == ["tar", "--zstd"]


def test_ci_workflows_compress_all_level0_binary_artifacts_at_zstd9() -> None:
    ci = (WORKFLOWS / "ci.yml").read_text(encoding="utf-8")
    cross = (WORKFLOWS / "_ci-cross-build-linux.yml").read_text(encoding="utf-8")
    target_run = (WORKFLOWS / "_ci-target-run.yml").read_text(encoding="utf-8")
    guest_probe = (WORKFLOWS / "windows-guest-probe.yml").read_text(encoding="utf-8")

    # Producer 1: bootstrap soldr is packed at zstd -9 with soldr archive
    # before upload-artifact compression-level: 0.
    assert '"$RUNNER_TEMP/soldr-bin/soldr" archive' in ci
    assert "--zstd-level 9" in ci
    assert "soldr-ci-bootstrap-linux-gnu.tar.zst" in ci
    assert "ci_artifact_archive.py unpack" in ci

    # Producer 2: _ci-cross-build-linux packs dist/package/ at zstd -9 and
    # recompresses tests.tar.zst at zstd -9 instead of uploading raw dist/package/.
    assert "dist/package.tar.zst" in cross
    assert "ci_artifact_archive.py pack" in cross
    assert "ci_artifact_archive.py recompress" in cross
    upload_idx = cross.index("- name: Upload artifact")
    upload_end = cross.index("- name: Index build logs", upload_idx)
    upload_block = cross[upload_idx:upload_end]
    assert "dist/package.tar.zst" in upload_block
    assert "dist/package/" not in upload_block
    assert "compression-level: 0" in upload_block

    # Consumers unpack package.tar.zst before addressing package/soldr or tools/.
    assert "artifact/package.tar.zst" in target_run
    assert target_run.index("artifact/package.tar.zst") < target_run.index(
        "artifact/package/soldr$suffix"
    )
    assert "artifact/package.tar.zst" in guest_probe

    # e2e-linux-x64-gnu-build has no target-run consumer and must not upload unread artifacts.
    gnu_start = ci.index("  e2e-linux-x64-gnu-build:\n")
    gnu_end = ci.index("  e2e-linux-arm64-build:\n", gnu_start)
    assert "upload_test_archive: false" in ci[gnu_start:gnu_end]

    # Smoke the CLI parser directly without spawning a subprocess pipe.
    parser = ci_artifact_archive.build_parser()
    parsed = parser.parse_args(
        ["pack", "--stage-dir", "dist/package", "--output", "dist/package.tar.zst"]
    )
    assert parsed.command == "pack"
    assert parsed.zstd_level == 9
    parsed_recomp = parser.parse_args(
        ["recompress", "--archive", "dist/foo-tests.tar.zst"]
    )
    assert parsed_recomp.command == "recompress"
    assert parsed_recomp.zstd_level == 9
    assert parsed_recomp.long_window_log == 27
    assert isinstance(
        subprocess.run(
            [sys.executable, str(SCRIPTS_DIR / "ci_artifact_archive.py"), "--help"],
            check=True,
        ),
        subprocess.CompletedProcess,
    )
