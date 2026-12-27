"""RED -> GREEN tests for shared host driver provenance & fallback diagnostics (soldr#5451)."""

from __future__ import annotations

import importlib.util
import stat
import struct
import sys
from pathlib import Path

import pytest

REPO_ROOT = Path(__file__).resolve().parents[1]
SCRIPTS_DIR = REPO_ROOT / ".github" / "scripts"
SCRIPT_PATH = SCRIPTS_DIR / "verify_shared_source_driver.py"
ARCHIVE_SCRIPT_PATH = SCRIPTS_DIR / "ci_artifact_archive.py"

EXPECTED_SHA = "a" * 40
STALE_SHA = "b" * 40
HOST_TARGET = "x86_64-unknown-linux-gnu"
ARTIFACT_NAME = "soldr-ci-bootstrap-linux-gnu"


def _load_module():
    assert SCRIPT_PATH.is_file(), f"missing script: {SCRIPT_PATH}"
    spec = importlib.util.spec_from_file_location(
        "verify_shared_source_driver", SCRIPT_PATH
    )
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    sys.modules["verify_shared_source_driver"] = mod
    spec.loader.exec_module(mod)
    return mod


def _load_archive_module():
    spec = importlib.util.spec_from_file_location(
        "ci_artifact_archive", ARCHIVE_SCRIPT_PATH
    )
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    sys.modules["ci_artifact_archive"] = mod
    spec.loader.exec_module(mod)
    return mod


def _make_elf_header(*, e_machine: int, little_endian: bool = True) -> bytes:
    """Build a minimal 64-byte ELF64 header with the requested e_machine."""
    ei_data = 1 if little_endian else 2
    endian = "<" if little_endian else ">"
    e_ident = bytes([0x7F, ord("E"), ord("L"), ord("F"), 2, ei_data, 1]) + bytes(9)
    rest = struct.pack(f"{endian}HHI", 2, e_machine, 1)
    return (e_ident + rest).ljust(64, b"\x00")


def _write_fake_driver_script(path: Path, body: str) -> None:
    path.write_text(f"#!/bin/sh\n{body}\n", encoding="utf-8")
    path.chmod(0o755)


def test_absent_when_download_did_not_succeed(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    mod = _load_module()
    artifact_dir = tmp_path / "host-source-driver"
    output = tmp_path / "out" / "soldr"

    rc = mod.main(
        [
            "--artifact-dir",
            str(artifact_dir),
            "--artifact-name",
            ARTIFACT_NAME,
            "--download-outcome",
            "failure",
            "--expected-sha",
            EXPECTED_SHA,
            "--target",
            HOST_TARGET,
            "--output",
            str(output),
        ]
    )
    assert rc == 1
    assert not output.exists()
    captured = capsys.readouterr()
    assert "::warning" in captured.err or "::warning" in captured.out
    assert "category=absent" in captured.err
    assert "invariant=shared_driver_download_succeeded" in captured.err
    assert "fallback=rebuild_source_driver_from_workspace" in captured.err
    assert f"expected_revision={EXPECTED_SHA}" in captured.err
    assert "e2e-cross-bootstrap-soldr" in captured.err


def test_absent_when_download_succeeded_but_dir_is_empty(tmp_path: Path) -> None:
    mod = _load_module()
    artifact_dir = tmp_path / "host-source-driver"
    artifact_dir.mkdir()
    output = tmp_path / "out" / "soldr"

    res = mod.verify_shared_source_driver(
        artifact_dir=artifact_dir,
        artifact_name=ARTIFACT_NAME,
        download_outcome=mod.DownloadOutcome.SUCCESS,
        expected_sha=EXPECTED_SHA,
        target=HOST_TARGET,
        output=output,
    )
    assert res.status is mod.DriverStatus.REJECTED
    assert res.category is mod.DriverRejectionCategory.ABSENT
    assert res.failed_invariant is mod.DriverInvariant.PAYLOAD_PRESENT
    assert res.fallback is mod.DriverFallback.REBUILD_FROM_WORKSPACE
    assert not output.exists()


def test_invalid_corrupt_archive_missing_sha_and_malformed_driver(
    tmp_path: Path,
) -> None:
    mod = _load_module()

    # Case 1: corrupt .tar.zst archive
    d1 = tmp_path / "corrupt-archive"
    d1.mkdir()
    (d1 / f"{ARTIFACT_NAME}.tar.zst").write_bytes(b"not-a-zstd-archive")
    r1 = mod.verify_shared_source_driver(
        artifact_dir=d1,
        artifact_name=ARTIFACT_NAME,
        download_outcome=mod.DownloadOutcome.SUCCESS,
        expected_sha=EXPECTED_SHA,
        target=HOST_TARGET,
        output=tmp_path / "out1" / "soldr",
    )
    assert r1.status is mod.DriverStatus.REJECTED
    assert r1.category is mod.DriverRejectionCategory.INVALID
    assert r1.failed_invariant is mod.DriverInvariant.ARCHIVE_VALID

    # Case 2: missing source-sha file
    d2 = tmp_path / "missing-sha"
    d2.mkdir()
    _write_fake_driver_script(d2 / "soldr", "echo 'soldr 0.9.34'")
    r2 = mod.verify_shared_source_driver(
        artifact_dir=d2,
        artifact_name=ARTIFACT_NAME,
        download_outcome=mod.DownloadOutcome.SUCCESS,
        expected_sha=EXPECTED_SHA,
        target=HOST_TARGET,
        output=tmp_path / "out2" / "soldr",
    )
    assert r2.status is mod.DriverStatus.REJECTED
    assert r2.category is mod.DriverRejectionCategory.INVALID
    assert r2.failed_invariant is mod.DriverInvariant.SOURCE_SHA_PRESENT

    # Case 3: malformed source-sha content
    d3 = tmp_path / "bad-sha"
    d3.mkdir()
    (d3 / "source-sha").write_text("not-a-git-sha!!\n", encoding="utf-8")
    _write_fake_driver_script(d3 / "soldr", "echo 'soldr 0.9.34'")
    r3 = mod.verify_shared_source_driver(
        artifact_dir=d3,
        artifact_name=ARTIFACT_NAME,
        download_outcome=mod.DownloadOutcome.SUCCESS,
        expected_sha=EXPECTED_SHA,
        target=HOST_TARGET,
        output=tmp_path / "out3" / "soldr",
    )
    assert r3.status is mod.DriverStatus.REJECTED
    assert r3.category is mod.DriverRejectionCategory.INVALID
    assert r3.failed_invariant is mod.DriverInvariant.SOURCE_SHA_FORMAT_VALID

    # Case 4: malformed / random-garbage driver binary
    d4 = tmp_path / "garbage-bin"
    d4.mkdir()
    (d4 / "source-sha").write_text(f"{EXPECTED_SHA}\n", encoding="utf-8")
    (d4 / "soldr").write_bytes(b"definitely-not-an-executable-binary")
    r4 = mod.verify_shared_source_driver(
        artifact_dir=d4,
        artifact_name=ARTIFACT_NAME,
        download_outcome=mod.DownloadOutcome.SUCCESS,
        expected_sha=EXPECTED_SHA,
        target=HOST_TARGET,
        output=tmp_path / "out4" / "soldr",
    )
    assert r4.status is mod.DriverStatus.REJECTED
    assert r4.category is mod.DriverRejectionCategory.INVALID
    assert r4.failed_invariant is mod.DriverInvariant.BINARY_FORMAT_VALID

    # Case 5: driver exits non-zero during --version probe
    d5 = tmp_path / "crash-bin"
    d5.mkdir()
    (d5 / "source-sha").write_text(f"{EXPECTED_SHA}\n", encoding="utf-8")
    _write_fake_driver_script(d5 / "soldr", "echo 'panic: boom' >&2; exit 2")
    r5 = mod.verify_shared_source_driver(
        artifact_dir=d5,
        artifact_name=ARTIFACT_NAME,
        download_outcome=mod.DownloadOutcome.SUCCESS,
        expected_sha=EXPECTED_SHA,
        target=HOST_TARGET,
        output=tmp_path / "out5" / "soldr",
    )
    assert r5.status is mod.DriverStatus.REJECTED
    assert r5.category is mod.DriverRejectionCategory.INVALID
    assert r5.failed_invariant is mod.DriverInvariant.VERSION_PROBE_VALID


def test_incompatible_foreign_format_wrong_arch_target_and_glibc(
    tmp_path: Path,
) -> None:
    mod = _load_module()

    # Case 1: Windows PE binary on Linux x86_64 host
    d1 = tmp_path / "pe-bin"
    d1.mkdir()
    (d1 / "source-sha").write_text(f"{EXPECTED_SHA}\n", encoding="utf-8")
    (d1 / "soldr").write_bytes(b"MZ" + b"\x00" * 62)
    r1 = mod.verify_shared_source_driver(
        artifact_dir=d1,
        artifact_name=ARTIFACT_NAME,
        download_outcome=mod.DownloadOutcome.SUCCESS,
        expected_sha=EXPECTED_SHA,
        target=HOST_TARGET,
        output=tmp_path / "out1" / "soldr",
    )
    assert r1.status is mod.DriverStatus.REJECTED
    assert r1.category is mod.DriverRejectionCategory.INCOMPATIBLE
    assert r1.failed_invariant is mod.DriverInvariant.BINARY_PLATFORM_COMPATIBLE

    # Case 2: Linux aarch64 ELF (EM_AARCH64 = 183) on x86_64-unknown-linux-gnu
    d2 = tmp_path / "arm64-elf"
    d2.mkdir()
    (d2 / "source-sha").write_text(f"{EXPECTED_SHA}\n", encoding="utf-8")
    (d2 / "soldr").write_bytes(_make_elf_header(e_machine=183))
    r2 = mod.verify_shared_source_driver(
        artifact_dir=d2,
        artifact_name=ARTIFACT_NAME,
        download_outcome=mod.DownloadOutcome.SUCCESS,
        expected_sha=EXPECTED_SHA,
        target=HOST_TARGET,
        output=tmp_path / "out2" / "soldr",
    )
    assert r2.status is mod.DriverStatus.REJECTED
    assert r2.category is mod.DriverRejectionCategory.INCOMPATIBLE
    assert r2.failed_invariant is mod.DriverInvariant.BINARY_PLATFORM_COMPATIBLE
    assert "aarch64" in r2.detail.lower()

    # Case 3: optional target metadata mismatch
    d3 = tmp_path / "target-mismatch"
    d3.mkdir()
    (d3 / "source-sha").write_text(f"{EXPECTED_SHA}\n", encoding="utf-8")
    (d3 / "target").write_text("aarch64-unknown-linux-gnu\n", encoding="utf-8")
    _write_fake_driver_script(d3 / "soldr", "echo 'soldr 0.9.34'")
    r3 = mod.verify_shared_source_driver(
        artifact_dir=d3,
        artifact_name=ARTIFACT_NAME,
        download_outcome=mod.DownloadOutcome.SUCCESS,
        expected_sha=EXPECTED_SHA,
        target=HOST_TARGET,
        output=tmp_path / "out3" / "soldr",
    )
    assert r3.status is mod.DriverStatus.REJECTED
    assert r3.category is mod.DriverRejectionCategory.INCOMPATIBLE
    assert r3.failed_invariant is mod.DriverInvariant.TARGET_TRIPLE_MATCH

    # Case 4: glibc runtime incompatibility during --version probe
    d4 = tmp_path / "glibc-mismatch"
    d4.mkdir()
    (d4 / "source-sha").write_text(f"{EXPECTED_SHA}\n", encoding="utf-8")
    _write_fake_driver_script(
        d4 / "soldr",
        "echo \"./soldr: /lib/x86_64-linux-gnu/libc.so.6: version 'GLIBC_2.39' not found\" >&2; exit 1",
    )
    r4 = mod.verify_shared_source_driver(
        artifact_dir=d4,
        artifact_name=ARTIFACT_NAME,
        download_outcome=mod.DownloadOutcome.SUCCESS,
        expected_sha=EXPECTED_SHA,
        target=HOST_TARGET,
        output=tmp_path / "out4" / "soldr",
    )
    assert r4.status is mod.DriverStatus.REJECTED
    assert r4.category is mod.DriverRejectionCategory.INCOMPATIBLE
    assert r4.failed_invariant is mod.DriverInvariant.RUNTIME_ABI_COMPATIBLE


def test_stale_sha_rejected_before_executing_driver(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    mod = _load_module()
    artifact_dir = tmp_path / "stale-driver"
    artifact_dir.mkdir()
    marker = tmp_path / "executed.marker"
    (artifact_dir / "source-sha").write_text(f"{STALE_SHA}\n", encoding="utf-8")
    _write_fake_driver_script(
        artifact_dir / "soldr",
        f"touch '{marker}'\necho 'soldr 0.9.34'",
    )
    output = tmp_path / "out" / "soldr"

    rc = mod.main(
        [
            "--artifact-dir",
            str(artifact_dir),
            "--artifact-name",
            ARTIFACT_NAME,
            "--download-outcome",
            "success",
            "--expected-sha",
            EXPECTED_SHA,
            "--target",
            HOST_TARGET,
            "--output",
            str(output),
        ]
    )
    assert rc == 1
    assert not marker.exists(), "stale driver MUST NOT be executed before SHA check"
    assert not output.exists()
    captured = capsys.readouterr()
    assert "category=stale" in captured.err
    assert "invariant=source_sha_exact_match" in captured.err
    assert f"expected_revision={EXPECTED_SHA}" in captured.err
    assert f"observed_revision={STALE_SHA}" in captured.err
    assert "fallback=rebuild_source_driver_from_workspace" in captured.err
    assert "e2e-cross-bootstrap-soldr" in captured.err


def test_valid_driver_archive_reused_and_installed(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    mod = _load_module()
    archive_mod = _load_archive_module()

    stage = tmp_path / "stage"
    stage.mkdir()
    (stage / "source-sha").write_text(f"{EXPECTED_SHA}\n", encoding="utf-8")
    _write_fake_driver_script(stage / "soldr", "echo 'soldr 0.9.34 (abc1234)'")

    artifact_dir = tmp_path / "host-source-driver"
    artifact_dir.mkdir()
    archive_path = artifact_dir / f"{ARTIFACT_NAME}.tar.zst"
    archive_mod.pack(stage_dir=stage, output=archive_path, zstd_level=1)

    output = tmp_path / "soldr-source-driver" / HOST_TARGET / "debug" / "soldr"
    rc = mod.main(
        [
            "--artifact-dir",
            str(artifact_dir),
            "--artifact-name",
            ARTIFACT_NAME,
            "--download-outcome",
            "success",
            "--expected-sha",
            EXPECTED_SHA,
            "--target",
            HOST_TARGET,
            "--output",
            str(output),
        ]
    )
    assert rc == 0
    assert output.is_file()
    assert output.stat().st_mode & stat.S_IXUSR
    assert not archive_path.exists()
    out = capsys.readouterr().out
    assert "status=reused" in out
    assert f"revision={EXPECTED_SHA}" in out
