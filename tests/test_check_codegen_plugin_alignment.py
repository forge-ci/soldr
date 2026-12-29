"""Tests for `.github/scripts/check_codegen_plugin_alignment.py` (soldr#5474)."""

# pyright: strict

from __future__ import annotations

import json
import sys
from pathlib import Path
from typing import cast

import pytest

REPO_ROOT = Path(__file__).resolve().parents[1]
REAL_FORGE_PINS = (
    REPO_ROOT / "crates" / "soldr-fetch" / "src" / "fetch" / "forge-pins.json"
)

sys.path.insert(0, str(REPO_ROOT / ".github" / "scripts"))
import check_codegen_plugin_alignment as mod  # noqa: E402  # pylint: disable=wrong-import-position

HOST_LINUX = "x86_64-unknown-linux-gnu"
RUSTC_COMMIT_1_100_1 = "20ddd01716a87c0fcf06ae4752d85a4abc15bcdf"
SHA_V022 = "34a56b01c0b3f9eebc44b4a747273a6c00facf49a02cee8d7fd70f2247ab2828"
SHA_V023 = "845ee72357717ac4d254c084e05ba32beffe93e4185012b01697194d9188ae1c"


def _forge_id(sha256: str, label: str) -> mod.CodegenIdentity:
    return mod.CodegenIdentity(
        backend=mod.CodegenBackend.FORGE,
        plugin_sha256=sha256,
        host=HOST_LINUX,
        rustc_commit=RUSTC_COMMIT_1_100_1,
        label=label,
    )


def _llvm_id(label: str) -> mod.CodegenIdentity:
    return mod.CodegenIdentity(
        backend=mod.CodegenBackend.LLVM,
        plugin_sha256=None,
        host=None,
        rustc_commit=None,
        label=label,
    )


def test_evaluate_aligned_forge_plugins() -> None:
    check = mod.CodegenAlignmentCheck(
        bootstrap=_forge_id(SHA_V023, "bootstrap"),
        source=_forge_id(SHA_V023, "source"),
        pinned_source=_forge_id(SHA_V023, "forge-pins.json"),
        strict=True,
    )
    verdict = mod.evaluate_alignment(check)
    assert verdict.status is mod.AlignmentStatus.ALIGNED
    assert verdict.exit_code == 0


def test_evaluate_detects_job_160834942598_plugin_sha256_split() -> None:
    # Reproduces the exact 0.9.69+dell (34a56b01) vs 0.9.70 (845ee723) cache-wipe split.
    diagnostic_check = mod.CodegenAlignmentCheck(
        bootstrap=_forge_id(SHA_V022, "bootstrap-driver-build.log"),
        source=None,
        pinned_source=_forge_id(SHA_V023, "forge-pins.json"),
        strict=False,
    )
    verdict = mod.evaluate_alignment(diagnostic_check)
    assert verdict.status is mod.AlignmentStatus.DRIFT_PLUGIN_SHA256
    assert verdict.exit_code == 0
    assert SHA_V022 in verdict.detail
    assert SHA_V023 in verdict.detail
    assert "SOLDR_CODEGEN_IDENTITY" in verdict.detail

    strict_check = mod.CodegenAlignmentCheck(
        bootstrap=_forge_id(SHA_V022, "bootstrap-driver-build.log"),
        source=_forge_id(SHA_V023, "ci-test.log"),
        pinned_source=_forge_id(SHA_V023, "forge-pins.json"),
        strict=True,
    )
    strict_verdict = mod.evaluate_alignment(strict_check)
    assert strict_verdict.status is mod.AlignmentStatus.DRIFT_PLUGIN_SHA256
    assert strict_verdict.exit_code == 1


def test_evaluate_detects_backend_split_forge_vs_llvm() -> None:
    check = mod.CodegenAlignmentCheck(
        bootstrap=_forge_id(SHA_V023, "bootstrap"),
        source=_llvm_id("source"),
        pinned_source=None,
        strict=True,
    )
    verdict = mod.evaluate_alignment(check)
    assert verdict.status is mod.AlignmentStatus.DRIFT_BACKEND
    assert verdict.exit_code == 1


def test_evaluate_aligned_llvm_on_both_sides() -> None:
    check = mod.CodegenAlignmentCheck(
        bootstrap=_llvm_id("bootstrap"),
        source=_llvm_id("source"),
        pinned_source=None,
        strict=True,
    )
    verdict = mod.evaluate_alignment(check)
    assert verdict.status is mod.AlignmentStatus.ALIGNED
    assert verdict.exit_code == 0


def test_evaluate_missing_bootstrap_or_source_is_non_fatal() -> None:
    no_boot = mod.CodegenAlignmentCheck(
        bootstrap=None,
        source=None,
        pinned_source=_forge_id(SHA_V023, "forge-pins.json"),
        strict=True,
    )
    no_boot_verdict = mod.evaluate_alignment(no_boot)
    assert no_boot_verdict.status is mod.AlignmentStatus.MISSING_BOOTSTRAP
    assert no_boot_verdict.exit_code == 0

    no_src = mod.CodegenAlignmentCheck(
        bootstrap=_forge_id(SHA_V023, "bootstrap"),
        source=None,
        pinned_source=None,
        strict=True,
    )
    no_src_verdict = mod.evaluate_alignment(no_src)
    assert no_src_verdict.status is mod.AlignmentStatus.MISSING_SOURCE
    assert no_src_verdict.exit_code == 0


def test_evaluate_detects_source_log_vs_forge_pins_drift() -> None:
    check = mod.CodegenAlignmentCheck(
        bootstrap=_forge_id(SHA_V022, "bootstrap"),
        source=_forge_id(SHA_V022, "source"),
        pinned_source=_forge_id(SHA_V023, "forge-pins.json"),
        strict=True,
    )
    verdict = mod.evaluate_alignment(check)
    assert verdict.status is mod.AlignmentStatus.DRIFT_PLUGIN_SHA256
    assert verdict.exit_code == 1


def test_parse_codegen_log_and_real_forge_pins() -> None:
    log_text = (
        "\x1b[32msoldr: info: codegen backend=forge "
        f"(auto, {HOST_LINUX}, rustc {RUSTC_COMMIT_1_100_1}, "
        f"plugin sha256={SHA_V022})\x1b[0m\n"
    )
    parsed = mod.parse_codegen_log_text(log_text, label="bootstrap.log")
    assert parsed == _forge_id(SHA_V022, "bootstrap.log")

    pinned = mod.parse_forge_pin_for(
        REAL_FORGE_PINS.read_text(encoding="utf-8"),
        host=HOST_LINUX,
        rustc_commit=RUSTC_COMMIT_1_100_1,
        label=str(REAL_FORGE_PINS),
    )
    assert pinned == _forge_id(SHA_V023, str(REAL_FORGE_PINS))


def test_cli_end_to_end_warning_and_strict_mode(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    boot_log = tmp_path / "bootstrap-driver-build.log"
    boot_log.write_text(
        f"soldr: info: codegen backend=forge (auto, {HOST_LINUX}, "
        f"rustc {RUSTC_COMMIT_1_100_1}, plugin sha256={SHA_V022})\n",
        encoding="utf-8",
    )
    rustc_vv = tmp_path / "rustc-vV.txt"
    rustc_vv.write_text(
        f"rustc 1.100.1 ({RUSTC_COMMIT_1_100_1[:9]} 2026-10-01)\n"
        f"commit-hash: {RUSTC_COMMIT_1_100_1}\n"
        f"host: {HOST_LINUX}\n",
        encoding="utf-8",
    )
    json_out = tmp_path / "verdict.json"

    code = mod.main(
        [
            "--bootstrap-log",
            str(boot_log),
            "--forge-pins",
            str(REAL_FORGE_PINS),
            "--rustc-version-file",
            str(rustc_vv),
            "--json-out",
            str(json_out),
        ]
    )
    assert code == 0
    captured = capsys.readouterr()
    assert "::warning::" in captured.out
    assert SHA_V022 in captured.out
    assert SHA_V023 in captured.out
    payload = cast(dict[str, object], json.loads(json_out.read_text(encoding="utf-8")))
    assert payload["status"] == "drift_plugin_sha256"

    strict_code = mod.main(
        [
            "--bootstrap-log",
            str(boot_log),
            "--forge-pins",
            str(REAL_FORGE_PINS),
            "--rustc-version-file",
            str(rustc_vv),
            "--strict",
        ]
    )
    assert strict_code == 1
    strict_captured = capsys.readouterr()
    assert "::error::" in strict_captured.out


def test_driver_built_locally_flags_missing_bootstrap_codegen_and_fails_strict(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    """soldr#5748: --driver-built-locally prevents silent exit-0 skip on missing bootstrap codegen log."""
    empty_log = tmp_path / "empty-bootstrap.log"
    empty_log.write_text("", encoding="utf-8")
    rustc_vv = tmp_path / "rustc-vV.txt"
    rustc_vv.write_text(
        f"rustc 1.100.1 ({RUSTC_COMMIT_1_100_1[:9]} 2026-10-01)\n"
        f"commit-hash: {RUSTC_COMMIT_1_100_1}\n"
        f"host: {HOST_LINUX}\n",
        encoding="utf-8",
    )

    # Genuine shared_source_driver reuse (driver_built_locally=False, empty log) skips cleanly.
    skip_code = mod.main(
        [
            "--bootstrap-log",
            str(empty_log),
            "--forge-pins",
            str(REAL_FORGE_PINS),
            "--rustc-version-file",
            str(rustc_vv),
            "--strict",
        ]
    )
    assert skip_code == 0
    capsys.readouterr()

    # Step 29 built locally (--driver-built-locally) with NO codegen line:
    # non-strict emits ::warning:: and MISSING_BOOTSTRAP_CODEGEN (never silent).
    warn_json = tmp_path / "warn-verdict.json"
    warn_code = mod.main(
        [
            "--bootstrap-log",
            str(empty_log),
            "--forge-pins",
            str(REAL_FORGE_PINS),
            "--rustc-version-file",
            str(rustc_vv),
            "--driver-built-locally",
            "--json-out",
            str(warn_json),
        ]
    )
    assert warn_code == 0
    warn_out = capsys.readouterr().out
    assert "::warning::" in warn_out
    warn_payload = cast(
        dict[str, object], json.loads(warn_json.read_text(encoding="utf-8"))
    )
    assert warn_payload["status"] == "missing_bootstrap_codegen"
    assert warn_payload["driver_built_locally"] is True

    # Under --strict, --driver-built-locally with missing codegen line fails closed (exit 1).
    strict_code = mod.main(
        [
            "--bootstrap-log",
            str(empty_log),
            "--forge-pins",
            str(REAL_FORGE_PINS),
            "--rustc-version-file",
            str(rustc_vv),
            "--driver-built-locally",
            "--strict",
        ]
    )
    assert strict_code == 1
    assert "::error::" in capsys.readouterr().out

    # When bootstrap log DOES prove aligned Forge plugin, --driver-built-locally --strict passes.
    aligned_log = tmp_path / "aligned-bootstrap.log"
    aligned_log.write_text(
        f"soldr: info: codegen backend=forge (auto, {HOST_LINUX}, "
        f"rustc {RUSTC_COMMIT_1_100_1}, plugin sha256={SHA_V023})\n",
        encoding="utf-8",
    )
    ok_code = mod.main(
        [
            "--bootstrap-log",
            str(aligned_log),
            "--forge-pins",
            str(REAL_FORGE_PINS),
            "--rustc-version-file",
            str(rustc_vv),
            "--driver-built-locally",
            "--strict",
        ]
    )
    assert ok_code == 0
