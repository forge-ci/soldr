"""Regression tests for nextest pin, metadata, and replay validation (soldr#5449)."""

from __future__ import annotations

import json
import re
import sys
from dataclasses import dataclass
from pathlib import Path

import pytest
from conftest import load_script_module

from soldr._process import run_captured

REPO_ROOT = Path(__file__).resolve().parents[1]
SCRIPT = REPO_ROOT / ".github" / "scripts" / "nextest_replay_validation.py"
WORKFLOWS = REPO_ROOT / ".github" / "workflows"
CROSS_BUILD = WORKFLOWS / "_ci-cross-build-linux.yml"
TARGET_RUN = WORKFLOWS / "_ci-target-run.yml"

mod = load_script_module(SCRIPT, "nextest_replay_validation")

TARGET = "aarch64-unknown-linux-gnu"
ARTIFACT = "soldr-ci-e2e-linux-arm64"


def _step_block(workflow: str, step_name: str) -> str:
    marker = f"      - name: {step_name}\n"
    assert workflow.count(marker) == 1, f"expected one {step_name!r} step"
    start = workflow.index(marker)
    end_match = re.search(
        r"(?m)^      - (?:name: |uses: |run: )", workflow[start + len(marker) :]
    )
    end = start + len(marker) + end_match.start() if end_match else len(workflow)
    return workflow[start:end]


@dataclass(frozen=True)
class ReplayTreeFixture:
    soldr_bin: Path
    nextest_bin: Path
    metadata: Path
    archive: Path


def _seed_replay_tree(
    tmp_path: Path,
    *,
    metadata_text: str | None = None,
    archive_bytes: bytes | None = b"zstd-payload",
) -> ReplayTreeFixture:
    tmp_path.mkdir(parents=True, exist_ok=True)
    soldr_bin = tmp_path / "soldr"
    soldr_bin.write_text("#!/bin/sh\n", encoding="utf-8")
    tools_dir = tmp_path / "tools"
    tools_dir.mkdir()
    nextest_bin = tools_dir / "cargo-nextest"
    nextest_bin.write_text("#!/bin/sh\n", encoding="utf-8")
    metadata = tools_dir / "cargo-nextest.json"
    if metadata_text is not None:
        metadata.write_text(metadata_text, encoding="utf-8")
    archive = tmp_path / f"{ARTIFACT}-tests.tar.zst"
    if archive_bytes is not None:
        archive.write_bytes(archive_bytes)
    return ReplayTreeFixture(
        soldr_bin=soldr_bin,
        nextest_bin=nextest_bin,
        metadata=metadata,
        archive=archive,
    )


# ---------------------------------------------------------------------------
# Producer tests: pin reading and metadata validation
# ---------------------------------------------------------------------------


def test_read_pin_reads_real_repository_known_tools_unchanged() -> None:
    pin_file = REPO_ROOT / "crates/soldr-fetch/src/fetch/known_tools.rs"
    outcome = mod.read_pinned_version(
        pin_file=pin_file,
        target=TARGET,
        artifact=ARTIFACT,
    )
    assert outcome.failure is None
    assert outcome.version is not None
    assert mod.is_valid_semver(outcome.version)


def test_read_pin_reports_missing_file_distinctly(tmp_path: Path) -> None:
    missing = tmp_path / "known_tools.rs"
    outcome = mod.read_pinned_version(
        pin_file=missing,
        target=TARGET,
        artifact=ARTIFACT,
    )
    assert outcome.version is None
    assert outcome.failure is not None
    assert outcome.failure.kind is mod.FailureKind.PIN_FILE_MISSING
    rendered = mod.format_failure(outcome.failure)
    assert "[pin-file-missing]" in rendered
    assert TARGET in rendered
    assert ARTIFACT in rendered
    assert missing.as_posix() in rendered
    assert "CARGO_NEXTEST_PINNED_VERSION" in rendered


def test_read_pin_reports_empty_pin_distinctly(tmp_path: Path) -> None:
    pin_file = tmp_path / "known_tools.rs"
    pin_file.write_text(
        'pub const CARGO_NEXTEST_PINNED_VERSION: &str = "";\n',
        encoding="utf-8",
    )
    outcome = mod.read_pinned_version(
        pin_file=pin_file,
        target=TARGET,
        artifact=ARTIFACT,
    )
    assert outcome.version is None
    assert outcome.failure is not None
    assert outcome.failure.kind is mod.FailureKind.PIN_EMPTY_OR_INVALID
    rendered = mod.format_failure(outcome.failure)
    assert "[pin-empty-or-invalid]" in rendered
    assert TARGET in rendered
    assert ARTIFACT in rendered
    assert pin_file.as_posix() in rendered
    assert "actual: <empty>" in rendered
    assert "CARGO_NEXTEST_PINNED_VERSION" in rendered


def test_read_pin_reports_missing_constant_and_invalid_semver(tmp_path: Path) -> None:
    absent = tmp_path / "absent.rs"
    absent.write_text('pub const OTHER: &str = "1.0.0";\n', encoding="utf-8")
    absent_outcome = mod.read_pinned_version(
        pin_file=absent, target=TARGET, artifact=ARTIFACT
    )
    assert absent_outcome.failure is not None
    assert absent_outcome.failure.kind is mod.FailureKind.PIN_NOT_FOUND
    assert "[pin-not-found]" in mod.format_failure(absent_outcome.failure)

    bad = tmp_path / "bad.rs"
    bad.write_text(
        'pub const CARGO_NEXTEST_PINNED_VERSION: &str = "not-a-semver";\n',
        encoding="utf-8",
    )
    bad_outcome = mod.read_pinned_version(
        pin_file=bad, target=TARGET, artifact=ARTIFACT
    )
    assert bad_outcome.failure is not None
    assert bad_outcome.failure.kind is mod.FailureKind.PIN_EMPTY_OR_INVALID
    rendered_bad = mod.format_failure(bad_outcome.failure)
    assert "not-a-semver" in rendered_bad


def test_validate_metadata_distinguishes_missing_empty_invalid_and_mismatch(
    tmp_path: Path,
) -> None:
    missing = tmp_path / "missing" / "cargo-nextest.json"
    missing_outcome = mod.validate_metadata(
        metadata_path=missing,
        target=TARGET,
        artifact=ARTIFACT,
        expected_version="0.9.140",
    )
    assert missing_outcome.version is None and missing_outcome.failure is not None
    assert missing_outcome.failure.kind is mod.FailureKind.METADATA_MISSING
    r_missing = mod.format_failure(missing_outcome.failure)
    assert "[metadata-missing]" in r_missing
    assert TARGET in r_missing
    assert ARTIFACT in r_missing
    assert missing.as_posix() in r_missing
    assert "fetch_catalogued_nextest.py" in r_missing

    empty = tmp_path / "empty.json"
    empty.write_text("", encoding="utf-8")
    empty_outcome = mod.validate_metadata(
        metadata_path=empty,
        target=TARGET,
        artifact=ARTIFACT,
        expected_version="0.9.140",
    )
    assert empty_outcome.version is None and empty_outcome.failure is not None
    assert empty_outcome.failure.kind is mod.FailureKind.METADATA_EMPTY
    r_empty = mod.format_failure(empty_outcome.failure)
    assert "[metadata-empty]" in r_empty
    assert "0 bytes" in r_empty
    assert "fetch_catalogued_nextest.py" in r_empty

    bad_json = tmp_path / "bad.json"
    bad_json.write_text("{broken json", encoding="utf-8")
    invalid_outcome = mod.validate_metadata(
        metadata_path=bad_json,
        target=TARGET,
        artifact=ARTIFACT,
        expected_version="0.9.140",
    )
    assert invalid_outcome.version is None and invalid_outcome.failure is not None
    assert invalid_outcome.failure.kind is mod.FailureKind.METADATA_INVALID
    assert "[metadata-invalid]" in mod.format_failure(invalid_outcome.failure)

    mismatch = tmp_path / "mismatch.json"
    mismatch.write_text(json.dumps({"version": "v0.9.139"}), encoding="utf-8")
    mismatch_outcome = mod.validate_metadata(
        metadata_path=mismatch,
        target=TARGET,
        artifact=ARTIFACT,
        expected_version="0.9.140",
    )
    assert mismatch_outcome.version is None and mismatch_outcome.failure is not None
    assert mismatch_outcome.failure.kind is mod.FailureKind.METADATA_VERSION_MISMATCH
    r_mismatch = mod.format_failure(mismatch_outcome.failure)
    assert "[metadata-version-mismatch]" in r_mismatch
    assert "expected: 0.9.140" in r_mismatch
    assert "actual: 0.9.139" in r_mismatch
    assert "known_tools.rs" in r_mismatch


# ---------------------------------------------------------------------------
# Consumer tests: replay preflight, version parsing, sanitization, mismatch
# ---------------------------------------------------------------------------


def test_validate_replay_succeeds_with_unchanged_stdout_contract(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    tree = _seed_replay_tree(
        tmp_path,
        metadata_text=json.dumps({"version": "v0.9.140"}),
    )
    recorded_cmd: list[list[str]] = []

    def fake_runner(argv: list[str]) -> object:
        recorded_cmd.append(list(argv))
        return mod.CommandOutput(
            returncode=0,
            stdout="cargo-nextest 0.9.140 (abcd1234 2026-01-01)\n",
            stderr="",
        )

    outcome = mod.validate_replay(
        target=TARGET,
        artifact=ARTIFACT,
        execution=mod.ExecutionMode.NATIVE,
        soldr_bin=tree.soldr_bin,
        nextest_bin=tree.nextest_bin,
        metadata_path=tree.metadata,
        archive_path=tree.archive,
        runner=fake_runner,
    )
    assert outcome.failure is None
    assert outcome.result is not None
    assert outcome.result.actual_version == "0.9.140"
    assert outcome.result.expected_version == "0.9.140"
    assert recorded_cmd == [
        [
            str(tree.soldr_bin),
            "replay-nextest",
            "--runner",
            str(tree.nextest_bin),
            "--",
            "nextest",
            "--version",
        ]
    ]
    assert capsys.readouterr().err == ""


def test_validate_replay_distinguishes_missing_and_empty_archive_and_metadata(
    tmp_path: Path,
) -> None:
    tree = _seed_replay_tree(
        tmp_path / "missing_meta",
        metadata_text=None,
    )
    outcome = mod.validate_replay(
        target=TARGET,
        artifact=ARTIFACT,
        execution=mod.ExecutionMode.NATIVE,
        soldr_bin=tree.soldr_bin,
        nextest_bin=tree.nextest_bin,
        metadata_path=tree.metadata,
        archive_path=tree.archive,
    )
    assert (
        outcome.failure is not None
        and outcome.failure.kind is mod.FailureKind.METADATA_MISSING
    )

    tree = _seed_replay_tree(
        tmp_path / "empty_meta",
        metadata_text="   \n",
    )
    outcome = mod.validate_replay(
        target=TARGET,
        artifact=ARTIFACT,
        execution=mod.ExecutionMode.NATIVE,
        soldr_bin=tree.soldr_bin,
        nextest_bin=tree.nextest_bin,
        metadata_path=tree.metadata,
        archive_path=tree.archive,
    )
    assert (
        outcome.failure is not None
        and outcome.failure.kind is mod.FailureKind.METADATA_EMPTY
    )

    tree = _seed_replay_tree(
        tmp_path / "missing_archive",
        metadata_text=json.dumps({"version": "0.9.140"}),
        archive_bytes=None,
    )
    outcome = mod.validate_replay(
        target=TARGET,
        artifact=ARTIFACT,
        execution=mod.ExecutionMode.NATIVE,
        soldr_bin=tree.soldr_bin,
        nextest_bin=tree.nextest_bin,
        metadata_path=tree.metadata,
        archive_path=tree.archive,
    )
    assert (
        outcome.failure is not None
        and outcome.failure.kind is mod.FailureKind.ARCHIVE_MISSING
    )
    rendered = mod.format_failure(outcome.failure)
    assert "[archive-missing]" in rendered
    assert tree.archive.as_posix() in rendered
    assert "soldr cargo nextest archive" in rendered

    tree = _seed_replay_tree(
        tmp_path / "empty_archive",
        metadata_text=json.dumps({"version": "0.9.140"}),
        archive_bytes=b"",
    )
    outcome = mod.validate_replay(
        target=TARGET,
        artifact=ARTIFACT,
        execution=mod.ExecutionMode.NATIVE,
        soldr_bin=tree.soldr_bin,
        nextest_bin=tree.nextest_bin,
        metadata_path=tree.metadata,
        archive_path=tree.archive,
    )
    assert (
        outcome.failure is not None
        and outcome.failure.kind is mod.FailureKind.ARCHIVE_EMPTY
    )
    assert "[archive-empty]" in mod.format_failure(outcome.failure)


def test_validate_replay_reports_unparseable_output_with_bounded_sanitized_sample(
    tmp_path: Path,
) -> None:
    tree = _seed_replay_tree(
        tmp_path,
        metadata_text=json.dumps({"version": "0.9.140"}),
    )
    noisy_output = "\x1b[31mERROR\x1b[0m\r\nbad-banner\x00 " + ("X" * 500)

    def unparseable_runner(_argv: list[str]) -> object:
        return mod.CommandOutput(returncode=0, stdout=noisy_output, stderr="")

    outcome = mod.validate_replay(
        target=TARGET,
        artifact=ARTIFACT,
        execution=mod.ExecutionMode.NATIVE,
        soldr_bin=tree.soldr_bin,
        nextest_bin=tree.nextest_bin,
        metadata_path=tree.metadata,
        archive_path=tree.archive,
        runner=unparseable_runner,
    )
    assert outcome.result is None
    assert outcome.failure is not None
    assert outcome.failure.kind is mod.FailureKind.VERSION_UNPARSEABLE
    rendered = mod.format_failure(outcome.failure)
    assert "[version-unparseable]" in rendered
    assert TARGET in rendered
    assert ARTIFACT in rendered
    assert tree.nextest_bin.as_posix() in rendered
    assert "expected: cargo-nextest 0.9.140" in rendered
    assert "CARGO_NEXTEST_PINNED_VERSION" in rendered
    assert "fetch_catalogued_nextest.py" in rendered
    assert "\x1b" not in rendered
    assert "\x00" not in rendered
    assert "truncated," in rendered
    assert "ERROR\\r\\nbad-banner\\x00" in rendered


def test_validate_replay_reports_actual_version_mismatch_distinctly(
    tmp_path: Path,
) -> None:
    tree = _seed_replay_tree(
        tmp_path,
        metadata_text=json.dumps({"version": "0.9.140"}),
    )

    def mismatch_runner(_argv: list[str]) -> object:
        return mod.CommandOutput(
            returncode=0,
            stdout="cargo-nextest 0.9.139 (deadbeef 2025-12-01)\n",
            stderr="",
        )

    outcome = mod.validate_replay(
        target=TARGET,
        artifact=ARTIFACT,
        execution=mod.ExecutionMode.NATIVE,
        soldr_bin=tree.soldr_bin,
        nextest_bin=tree.nextest_bin,
        metadata_path=tree.metadata,
        archive_path=tree.archive,
        runner=mismatch_runner,
    )
    assert outcome.result is None
    assert outcome.failure is not None
    assert outcome.failure.kind is mod.FailureKind.VERSION_MISMATCH
    rendered = mod.format_failure(outcome.failure)
    assert "[version-mismatch]" in rendered
    assert "expected: 0.9.140" in rendered
    assert "actual: 0.9.139" in rendered
    assert TARGET in rendered
    assert ARTIFACT in rendered
    assert "known_tools.rs" in rendered
    assert "fetch_catalogued_nextest.py" in rendered
    assert "cargo-nextest 0.9.139" in rendered


def test_validate_replay_reports_nonzero_version_command_exit(tmp_path: Path) -> None:
    tree = _seed_replay_tree(
        tmp_path,
        metadata_text=json.dumps({"version": "0.9.140"}),
    )

    def failing_runner(_argv: list[str]) -> object:
        return mod.CommandOutput(
            returncode=127,
            stdout="",
            stderr="libstdc++.so.6: cannot open shared object file\n",
        )

    outcome = mod.validate_replay(
        target=TARGET,
        artifact=ARTIFACT,
        execution=mod.ExecutionMode.NATIVE,
        soldr_bin=tree.soldr_bin,
        nextest_bin=tree.nextest_bin,
        metadata_path=tree.metadata,
        archive_path=tree.archive,
        runner=failing_runner,
    )
    assert outcome.result is None
    assert outcome.failure is not None
    assert outcome.failure.kind is mod.FailureKind.VERSION_COMMAND_FAILED
    rendered = mod.format_failure(outcome.failure)
    assert "[version-command-failed]" in rendered
    assert "actual: exit 127" in rendered
    assert "cannot open shared object file" in rendered


def test_cli_end_to_end_read_pin_and_validate_metadata(tmp_path: Path) -> None:
    pin_file = tmp_path / "known_tools.rs"
    pin_file.write_text(
        'pub const CARGO_NEXTEST_PINNED_VERSION: &str = "0.9.140";\n',
        encoding="utf-8",
    )
    ok_pin = run_captured(
        [
            sys.executable,
            str(SCRIPT),
            "read-pin",
            "--target",
            TARGET,
            "--artifact",
            ARTIFACT,
            "--pin-file",
            str(pin_file),
        ],
        capture_output=True,
        text=True,
        check=False,
    )
    assert ok_pin.returncode == 0, ok_pin.stderr
    assert ok_pin.stdout.strip() == "0.9.140"

    meta = tmp_path / "cargo-nextest.json"
    meta.write_text(json.dumps({"version": "v0.9.140"}), encoding="utf-8")
    ok_meta = run_captured(
        [
            sys.executable,
            str(SCRIPT),
            "validate-metadata",
            "--target",
            TARGET,
            "--artifact",
            ARTIFACT,
            "--metadata",
            str(meta),
            "--expected-version",
            "0.9.140",
            "--print-version",
        ],
        capture_output=True,
        text=True,
        check=False,
    )
    assert ok_meta.returncode == 0, ok_meta.stderr
    assert ok_meta.stdout.strip() == "0.9.140"


# ---------------------------------------------------------------------------
# Producer & consumer workflow wiring regression guards
# ---------------------------------------------------------------------------


def test_cross_build_and_target_run_workflows_use_explicit_nextest_validation() -> None:
    cross = CROSS_BUILD.read_text(encoding="utf-8")
    fetch_step = _step_block(cross, "Fetch verified target-native cargo-nextest")
    assert "nextest_replay_validation.py read-pin" in fetch_step
    assert "nextest_replay_validation.py validate-metadata" in fetch_step
    assert 'test -n "$version"' not in fetch_step
    assert "test -s dist/package/tools/cargo-nextest.json" not in fetch_step

    target_run = TARGET_RUN.read_text(encoding="utf-8")
    replay_step = _step_block(target_run, "Run owned pre-built native tests")
    assert "nextest_replay_validation.py validate-replay" in replay_step
    for silent_check in (
        'test -f "$SOLDR_BIN"',
        'test -f "$NEXTEST_BIN"',
        'test -f "$metadata"',
        'test -n "$actual_version"',
        'test -f "$archive"',
    ):
        assert silent_check not in replay_step, silent_check

    recovery_step = _step_block(
        target_run, "Prepare the Recovery guest share directory"
    )
    assert "nextest_replay_validation.py validate-metadata" in recovery_step
    assert "--print-version" in recovery_step
    assert 'test -f "$metadata"' not in recovery_step
