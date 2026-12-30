#!/usr/bin/env python3
"""Validate cargo-nextest pins, catalog metadata, and target-run replay inputs.

Replaces silent `test -n` / `test -s` / `test -f` and `sed` pipeline failures
under `set -euo pipefail` in `_ci-cross-build-linux.yml` and
`_ci-target-run.yml` with explicit, first-screen diagnostics (soldr#5449).

Every failure names:
  * target triple and artifact name
  * exact file/binary path that failed validation
  * expected vs actual value
  * bounded, sanitized sample of unexpected output/content (when applicable)
  * exact source location or command to regenerate or correct the pin
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import argparse
import json
import re
import subprocess
import sys
import tempfile
from collections.abc import Callable, Sequence
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import NamedTuple, cast

sys.path.insert(0, str(Path(__file__).resolve().parent))
# pylint: disable-next=wrong-import-position,wrong-import-order
from run_target_command import command_argv  # noqa: E402

DEFAULT_PIN_FILE = Path("crates/soldr-fetch/src/fetch/known_tools.rs")
PIN_CONSTANT = "CARGO_NEXTEST_PINNED_VERSION"
PRODUCER_WORKFLOW = ".github/workflows/_ci-cross-build-linux.yml"
FETCH_SCRIPT = ".github/scripts/fetch_catalogued_nextest.py"

_PIN_ASSIGNMENT_RE = re.compile(
    r'CARGO_NEXTEST_PINNED_VERSION\s*:\s*&str\s*=\s*"([^"]*)"\s*;'
)
_SEMVER_RE = re.compile(r"^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?$")
_NEXTEST_VERSION_LINE_RE = re.compile(
    r"cargo-nextest(?:-nextest)?\s+v?(\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?)"
    r"(?=$|\s|\))"
)
_GENERIC_VERSION_RE = re.compile(
    r"(?:^|\s)v?(\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?)(?=$|\s|\))"
)
_ANSI_ESCAPE_RE = re.compile(r"\x1b(?:\[[0-9;?]*[ -/]*[@-~]|[@-Z\\-_])")

MAX_SAMPLE_CHARS = 240


class FailureKind(Enum):
    """Typed classification of nextest pin, metadata, and replay failures."""

    PIN_FILE_MISSING = "pin-file-missing"
    PIN_NOT_FOUND = "pin-not-found"
    PIN_EMPTY_OR_INVALID = "pin-empty-or-invalid"
    METADATA_MISSING = "metadata-missing"
    METADATA_EMPTY = "metadata-empty"
    METADATA_INVALID = "metadata-invalid"
    METADATA_VERSION_MISMATCH = "metadata-version-mismatch"
    SOLDR_BIN_MISSING = "soldr-bin-missing"
    NEXTEST_BIN_MISSING = "nextest-bin-missing"
    ARCHIVE_MISSING = "archive-missing"
    ARCHIVE_EMPTY = "archive-empty"
    VERSION_COMMAND_FAILED = "version-command-failed"
    VERSION_UNPARSEABLE = "version-unparseable"
    VERSION_MISMATCH = "version-mismatch"


class ExecutionMode(Enum):
    """Target execution mode matching `run_target_command.EXECUTION_MODES`."""

    NATIVE = "native"
    X86_64_ROSETTA = "x86_64-rosetta"
    X86_64_RECOVERY = "x86_64-recovery"


class Subcommand(Enum):
    """CLI subcommands for producer and consumer validation."""

    READ_PIN = "read-pin"
    VALIDATE_METADATA = "validate-metadata"
    VALIDATE_REPLAY = "validate-replay"


@dataclass(frozen=True)
class ValidationFailure:
    """Structured diagnostic for a single validation failure."""

    kind: FailureKind
    summary: str
    target: str
    artifact: str
    path: str
    expected: str
    actual: str
    remediation: str
    output_sample: str | None = None


@dataclass(frozen=True)
class CommandOutput:
    """Captured result from executing a version probe command."""

    returncode: int
    stdout: str
    stderr: str


@dataclass(frozen=True)
class ReplayValidationResult:
    """Successful target-run replay preflight outcome."""

    expected_version: str
    actual_version: str
    metadata_path: Path


@dataclass(frozen=True)
class VersionValidationOutcome:
    """Outcome of validating a pinned or catalogued cargo-nextest version."""

    version: str | None = None
    failure: ValidationFailure | None = None


@dataclass(frozen=True)
class ReplayValidationOutcome:
    """Outcome of validating a packaged cargo-nextest replay bundle."""

    result: ReplayValidationResult | None = None
    failure: ValidationFailure | None = None


CommandRunner = Callable[[Sequence[str]], CommandOutput]


# stringly: edge
def parse_execution_mode(raw: str) -> ExecutionMode:
    for mode in ExecutionMode:
        if mode.value == raw:
            return mode
    valid = ", ".join(mode.value for mode in ExecutionMode)
    raise ValueError(
        f"unsupported target execution mode {raw!r}; expected one of: {valid}"
    )


# stringly: edge
def execution_mode_wire(mode: ExecutionMode) -> str:
    return mode.value


# stringly: edge
def parse_subcommand(raw: str) -> Subcommand:
    for cmd in Subcommand:
        if cmd.value == raw:
            return cmd
    raise ValueError(f"unknown subcommand: {raw!r}")


# stringly: edge
def subcommand_wire(cmd: Subcommand) -> str:
    return cmd.value


# stringly: edge
def format_failure(failure: ValidationFailure) -> str:
    """Render a structured diagnostic suitable for the first CI error screen."""
    lines = [
        f"nextest-validation [{failure.kind.value}]: {failure.summary}",
        f"  target: {failure.target}",
        f"  artifact: {failure.artifact}",
        f"  path: {failure.path}",
        f"  expected: {failure.expected}",
        f"  actual: {failure.actual}",
    ]
    if failure.output_sample is not None:
        lines.append(f"  output_sample: {failure.output_sample}")
    lines.append(f"  next_step: {failure.remediation}")
    return "\n".join(lines)


def sanitize_sample(raw: str, *, max_chars: int = MAX_SAMPLE_CHARS) -> str:
    """Return a single-line, bounded, control-char-safe sample of text."""
    if not raw:
        return "<empty>"
    cleaned = _ANSI_ESCAPE_RE.sub("", raw)
    escaped_parts: list[str] = []
    for ch in cleaned:
        code = ord(ch)
        if ch == "\n":
            escaped_parts.append("\\n")
        elif ch == "\r":
            escaped_parts.append("\\r")
        elif ch == "\t":
            escaped_parts.append("\\t")
        elif code < 0x20 or 0x7F <= code <= 0x9F:
            escaped_parts.append(f"\\x{code:02x}")
        else:
            escaped_parts.append(ch)
    escaped = "".join(escaped_parts)
    if len(escaped) > max_chars:
        return f'"{escaped[:max_chars]}"... (truncated, {len(raw)} chars total)'
    return f'"{escaped}"'


def normalize_version(raw: str) -> str:
    """Normalize optional `cargo-nextest-` and `v` prefixes from a version string."""
    stripped = raw.strip()
    if stripped.startswith("cargo-nextest-"):
        stripped = stripped.removeprefix("cargo-nextest-")
    if stripped.startswith("v"):
        stripped = stripped.removeprefix("v")
    return stripped


def is_valid_semver(version: str) -> bool:
    return _SEMVER_RE.fullmatch(version) is not None


def parse_nextest_version(output: str) -> str | None:
    """Extract the semantic version from `cargo-nextest nextest --version` output."""
    cleaned = _ANSI_ESCAPE_RE.sub("", output)
    for line in cleaned.splitlines():
        match = _NEXTEST_VERSION_LINE_RE.search(line)
        if match is not None:
            return match.group(1)
    for line in cleaned.splitlines():
        stripped = line.strip()
        if not stripped:
            continue
        match = _GENERIC_VERSION_RE.search(stripped)
        if match is not None:
            return match.group(1)
        break
    return None


def _pin_remediation(pin_file: Path) -> str:
    return (
        f"Update `{PIN_CONSTANT}` in `{pin_file.as_posix()}` to a valid "
        f'semver (e.g. `pub const {PIN_CONSTANT}: &str = "0.9.140";`) '
        f"and re-run `{PRODUCER_WORKFLOW}`."
    )


def _metadata_remediation(
    *, target: str, version: str | None, output_dir: Path, pin_file: Path
) -> str:
    ver_arg = version if version else "<pinned-version>"
    return (
        f"Regenerate metadata via `python3 {FETCH_SCRIPT} --target {target} "
        f"--version {ver_arg} --output-dir {output_dir.as_posix()}` "
        f"(or re-run `{PRODUCER_WORKFLOW}`), and verify `{PIN_CONSTANT}` in "
        f"`{pin_file.as_posix()}`."
    )


def read_pinned_version(
    *,
    pin_file: Path,
    target: str,
    artifact: str,
) -> VersionValidationOutcome:
    """Read and validate `CARGO_NEXTEST_PINNED_VERSION` from `known_tools.rs`."""
    if not pin_file.is_file():
        return VersionValidationOutcome(
            failure=ValidationFailure(
                kind=FailureKind.PIN_FILE_MISSING,
                summary="cargo-nextest pin source file is missing",
                target=target,
                artifact=artifact,
                path=pin_file.as_posix(),
                expected=f"readable Rust source declaring `{PIN_CONSTANT}`",
                actual="file missing",
                remediation=_pin_remediation(pin_file),
            )
        )
    try:
        text = pin_file.read_text(encoding="utf-8")
    except OSError as exc:
        return VersionValidationOutcome(
            failure=ValidationFailure(
                kind=FailureKind.PIN_FILE_MISSING,
                summary="cargo-nextest pin source file could not be read",
                target=target,
                artifact=artifact,
                path=pin_file.as_posix(),
                expected=f"readable Rust source declaring `{PIN_CONSTANT}`",
                actual=f"read error: {exc}",
                remediation=_pin_remediation(pin_file),
            )
        )

    match = _PIN_ASSIGNMENT_RE.search(text)
    if match is None:
        return VersionValidationOutcome(
            failure=ValidationFailure(
                kind=FailureKind.PIN_NOT_FOUND,
                summary=f"`{PIN_CONSTANT}` declaration not found in pin file",
                target=target,
                artifact=artifact,
                path=pin_file.as_posix(),
                expected=f'`{PIN_CONSTANT}: &str = "<semver>";`',
                actual="constant declaration absent",
                remediation=_pin_remediation(pin_file),
            )
        )

    raw_version = match.group(1)
    normalized = normalize_version(raw_version)
    if not raw_version.strip() or not is_valid_semver(normalized):
        return VersionValidationOutcome(
            failure=ValidationFailure(
                kind=FailureKind.PIN_EMPTY_OR_INVALID,
                summary=f"`{PIN_CONSTANT}` is empty or not a valid semver",
                target=target,
                artifact=artifact,
                path=pin_file.as_posix(),
                expected='non-empty semver (e.g. "0.9.140")',
                actual="<empty>"
                if not raw_version.strip()
                else sanitize_sample(raw_version),
                output_sample=sanitize_sample(match.group(0)),
                remediation=_pin_remediation(pin_file),
            )
        )
    return VersionValidationOutcome(version=normalized)


def validate_metadata(
    *,
    metadata_path: Path,
    target: str,
    artifact: str,
    expected_version: str | None = None,
    pin_file: Path = DEFAULT_PIN_FILE,
) -> VersionValidationOutcome:
    """Validate `cargo-nextest.json` exists, is non-empty JSON, and has a valid version."""
    output_dir = metadata_path.parent
    remediation = _metadata_remediation(
        target=target,
        version=expected_version,
        output_dir=output_dir,
        pin_file=pin_file,
    )
    if not metadata_path.is_file():
        return VersionValidationOutcome(
            failure=ValidationFailure(
                kind=FailureKind.METADATA_MISSING,
                summary="cargo-nextest metadata file is missing",
                target=target,
                artifact=artifact,
                path=metadata_path.as_posix(),
                expected="non-empty JSON metadata file with a semver `version` field",
                actual="file missing",
                remediation=remediation,
            )
        )

    try:
        raw_text = metadata_path.read_text(encoding="utf-8")
    except OSError as exc:
        return VersionValidationOutcome(
            failure=ValidationFailure(
                kind=FailureKind.METADATA_MISSING,
                summary="cargo-nextest metadata file could not be read",
                target=target,
                artifact=artifact,
                path=metadata_path.as_posix(),
                expected="readable JSON metadata file",
                actual=f"read error: {exc}",
                remediation=remediation,
            )
        )

    if not raw_text.strip():
        return VersionValidationOutcome(
            failure=ValidationFailure(
                kind=FailureKind.METADATA_EMPTY,
                summary="cargo-nextest metadata file is empty",
                target=target,
                artifact=artifact,
                path=metadata_path.as_posix(),
                expected="non-empty JSON metadata object with a semver `version` field",
                actual=f"empty file ({len(raw_text.encode('utf-8'))} bytes)",
                remediation=remediation,
            )
        )

    try:
        parsed_obj: object = json.loads(raw_text)
    except json.JSONDecodeError as exc:
        return VersionValidationOutcome(
            failure=ValidationFailure(
                kind=FailureKind.METADATA_INVALID,
                summary="cargo-nextest metadata file is not valid JSON",
                target=target,
                artifact=artifact,
                path=metadata_path.as_posix(),
                expected="valid JSON object with a non-empty semver `version` string",
                actual=f"JSON decode error: {exc}",
                output_sample=sanitize_sample(raw_text),
                remediation=remediation,
            )
        )

    if not isinstance(parsed_obj, dict):
        return VersionValidationOutcome(
            failure=ValidationFailure(
                kind=FailureKind.METADATA_INVALID,
                summary="cargo-nextest metadata root must be a JSON object",
                target=target,
                artifact=artifact,
                path=metadata_path.as_posix(),
                expected="JSON object with a string `version` field",
                actual=f"JSON {type(parsed_obj).__name__}",
                output_sample=sanitize_sample(raw_text),
                remediation=remediation,
            )
        )

    parsed_dict = cast(dict[str, object], parsed_obj)
    raw_version_obj = parsed_dict.get("version")
    if not isinstance(raw_version_obj, str) or not raw_version_obj.strip():
        return VersionValidationOutcome(
            failure=ValidationFailure(
                kind=FailureKind.METADATA_INVALID,
                summary="cargo-nextest metadata is missing a non-empty `version` string",
                target=target,
                artifact=artifact,
                path=metadata_path.as_posix(),
                expected='non-empty string `"version"` field (e.g. "0.9.140")',
                actual="<missing or empty>"
                if raw_version_obj is None or raw_version_obj == ""
                else sanitize_sample(repr(raw_version_obj)),
                output_sample=sanitize_sample(raw_text),
                remediation=remediation,
            )
        )

    metadata_version = normalize_version(raw_version_obj)
    if not is_valid_semver(metadata_version):
        return VersionValidationOutcome(
            failure=ValidationFailure(
                kind=FailureKind.METADATA_INVALID,
                summary="cargo-nextest metadata `version` is not a valid semver",
                target=target,
                artifact=artifact,
                path=metadata_path.as_posix(),
                expected='valid semver string (e.g. "0.9.140")',
                actual=sanitize_sample(raw_version_obj),
                output_sample=sanitize_sample(raw_text),
                remediation=remediation,
            )
        )

    if expected_version is not None:
        normalized_expected = normalize_version(expected_version)
        if metadata_version != normalized_expected:
            return VersionValidationOutcome(
                failure=ValidationFailure(
                    kind=FailureKind.METADATA_VERSION_MISMATCH,
                    summary="cargo-nextest metadata version does not match pinned version",
                    target=target,
                    artifact=artifact,
                    path=metadata_path.as_posix(),
                    expected=normalized_expected,
                    actual=metadata_version,
                    output_sample=sanitize_sample(raw_text),
                    remediation=_metadata_remediation(
                        target=target,
                        version=normalized_expected,
                        output_dir=output_dir,
                        pin_file=pin_file,
                    ),
                )
            )

    return VersionValidationOutcome(version=metadata_version)


def _default_runner(argv: Sequence[str]) -> CommandOutput:
    with (
        tempfile.TemporaryFile(mode="w+b") as stdout_file,
        tempfile.TemporaryFile(mode="w+b") as stderr_file,
    ):
        completed = subprocess.run(
            list(argv),
            stdout=stdout_file,
            stderr=stderr_file,
            check=False,
        )
        stdout_file.seek(0)
        stderr_file.seek(0)
        stdout = (
            stdout_file.read()
            .decode("utf-8", errors="replace")
            .replace("\r\n", "\n")
            .replace("\r", "\n")
        )
        stderr = (
            stderr_file.read()
            .decode("utf-8", errors="replace")
            .replace("\r\n", "\n")
            .replace("\r", "\n")
        )
    return CommandOutput(
        returncode=completed.returncode,
        stdout=stdout,
        stderr=stderr,
    )


def _check_replay_files(
    *,
    target: str,
    artifact: str,
    soldr_bin: Path,
    nextest_bin: Path,
    metadata_path: Path,
    archive_path: Path,
    pin_file: Path,
) -> VersionValidationOutcome:
    if not soldr_bin.is_file():
        return VersionValidationOutcome(
            failure=ValidationFailure(
                kind=FailureKind.SOLDR_BIN_MISSING,
                summary="packaged soldr executable is missing from artifact bundle",
                target=target,
                artifact=artifact,
                path=soldr_bin.as_posix(),
                expected="existing packaged soldr executable",
                actual="file missing",
                remediation=(
                    f"Rebuild and re-upload artifact `{artifact}` from "
                    f"`{PRODUCER_WORKFLOW}` (`Stage artifact bundle`)."
                ),
            )
        )

    if not nextest_bin.is_file():
        return VersionValidationOutcome(
            failure=ValidationFailure(
                kind=FailureKind.NEXTEST_BIN_MISSING,
                summary="packaged cargo-nextest executable is missing from artifact bundle",
                target=target,
                artifact=artifact,
                path=nextest_bin.as_posix(),
                expected="existing packaged cargo-nextest executable",
                actual="file missing",
                remediation=_metadata_remediation(
                    target=target,
                    version=None,
                    output_dir=nextest_bin.parent,
                    pin_file=pin_file,
                ),
            )
        )

    metadata_outcome = validate_metadata(
        metadata_path=metadata_path,
        target=target,
        artifact=artifact,
        pin_file=pin_file,
    )
    if metadata_outcome.failure is not None or metadata_outcome.version is None:
        return metadata_outcome
    expected_version = metadata_outcome.version

    archive_remediation = (
        f"Rebuild artifact `{artifact}` via `{PRODUCER_WORKFLOW}` "
        f"(`soldr cargo nextest archive --cargo-profile ci-nextest "
        f"--target {target} --workspace --archive-file "
        f"dist/{artifact}-tests.tar.zst --archive-format tar-zst`)."
    )
    if not archive_path.is_file():
        return VersionValidationOutcome(
            failure=ValidationFailure(
                kind=FailureKind.ARCHIVE_MISSING,
                summary="pre-built nextest test archive is missing",
                target=target,
                artifact=artifact,
                path=archive_path.as_posix(),
                expected="non-empty `.tar.zst` nextest archive",
                actual="file missing",
                remediation=archive_remediation,
            )
        )

    if archive_path.stat().st_size == 0:
        return VersionValidationOutcome(
            failure=ValidationFailure(
                kind=FailureKind.ARCHIVE_EMPTY,
                summary="pre-built nextest test archive is empty (0 bytes)",
                target=target,
                artifact=artifact,
                path=archive_path.as_posix(),
                expected="non-empty `.tar.zst` nextest archive",
                actual="empty file (0 bytes)",
                remediation=archive_remediation,
            )
        )

    return VersionValidationOutcome(version=expected_version)


def _combine_probe_output(output: CommandOutput) -> str:
    if not output.stderr:
        return output.stdout
    if output.stdout:
        return f"{output.stdout}\n[stderr] {output.stderr}"
    return output.stderr


def validate_replay(
    *,
    target: str,
    artifact: str,
    execution: ExecutionMode,
    soldr_bin: Path,
    nextest_bin: Path,
    metadata_path: Path,
    archive_path: Path,
    pin_file: Path = DEFAULT_PIN_FILE,
    runner: CommandRunner = _default_runner,
) -> ReplayValidationOutcome:
    """Validate packaged binaries, metadata, archive, and runner version."""
    files_outcome = _check_replay_files(
        target=target,
        artifact=artifact,
        soldr_bin=soldr_bin,
        nextest_bin=nextest_bin,
        metadata_path=metadata_path,
        archive_path=archive_path,
        pin_file=pin_file,
    )
    if files_outcome.failure is not None or files_outcome.version is None:
        return ReplayValidationOutcome(failure=files_outcome.failure)
    expected_version = files_outcome.version

    probe_cmd = command_argv(
        execution_mode_wire(execution),
        [
            str(soldr_bin),
            "replay-nextest",
            "--runner",
            str(nextest_bin),
            "--",
            "nextest",
            "--version",
        ],
    )
    remediation = _metadata_remediation(
        target=target,
        version=expected_version,
        output_dir=metadata_path.parent,
        pin_file=pin_file,
    )
    try:
        output = runner(probe_cmd)
    except OSError as exc:
        return ReplayValidationOutcome(
            failure=ValidationFailure(
                kind=FailureKind.VERSION_COMMAND_FAILED,
                summary="failed to launch packaged cargo-nextest version probe",
                target=target,
                artifact=artifact,
                path=nextest_bin.as_posix(),
                expected=f"cargo-nextest {expected_version} (exit 0)",
                actual=f"spawn error: {exc}",
                output_sample=sanitize_sample(str(exc)),
                remediation=remediation,
            )
        )

    combined_output = _combine_probe_output(output)
    if output.returncode != 0:
        return ReplayValidationOutcome(
            failure=ValidationFailure(
                kind=FailureKind.VERSION_COMMAND_FAILED,
                summary="packaged cargo-nextest version probe exited non-zero",
                target=target,
                artifact=artifact,
                path=nextest_bin.as_posix(),
                expected=f"exit 0 reporting cargo-nextest {expected_version}",
                actual=f"exit {output.returncode}",
                output_sample=sanitize_sample(combined_output),
                remediation=remediation,
            )
        )

    actual_version = parse_nextest_version(output.stdout)
    if actual_version is None:
        return ReplayValidationOutcome(
            failure=ValidationFailure(
                kind=FailureKind.VERSION_UNPARSEABLE,
                summary="packaged cargo-nextest produced unparseable `--version` output",
                target=target,
                artifact=artifact,
                path=f"{nextest_bin.as_posix()} (metadata: {metadata_path.as_posix()})",
                expected=f"cargo-nextest {expected_version}",
                actual="no semver found in `--version` output",
                output_sample=sanitize_sample(combined_output),
                remediation=remediation,
            )
        )

    if actual_version != expected_version:
        return ReplayValidationOutcome(
            failure=ValidationFailure(
                kind=FailureKind.VERSION_MISMATCH,
                summary="packaged cargo-nextest version does not match catalog metadata",
                target=target,
                artifact=artifact,
                path=f"{nextest_bin.as_posix()} (metadata: {metadata_path.as_posix()})",
                expected=expected_version,
                actual=actual_version,
                output_sample=sanitize_sample(combined_output),
                remediation=remediation,
            )
        )

    return ReplayValidationOutcome(
        result=ReplayValidationResult(
            expected_version=expected_version,
            actual_version=actual_version,
            metadata_path=metadata_path,
        )
    )


def _build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    subparsers = parser.add_subparsers(dest="command", required=True)

    pin_parser = subparsers.add_parser(
        subcommand_wire(Subcommand.READ_PIN),
        help="Read and validate CARGO_NEXTEST_PINNED_VERSION from known_tools.rs.",
    )
    pin_parser.add_argument("--target", required=True)
    pin_parser.add_argument("--artifact", required=True)
    pin_parser.add_argument("--pin-file", type=Path, default=DEFAULT_PIN_FILE)

    meta_parser = subparsers.add_parser(
        subcommand_wire(Subcommand.VALIDATE_METADATA),
        help="Validate cargo-nextest.json metadata and optionally print its version.",
    )
    meta_parser.add_argument("--target", required=True)
    meta_parser.add_argument("--artifact", required=True)
    meta_parser.add_argument("--metadata", type=Path, required=True)
    meta_parser.add_argument("--expected-version", default=None)
    meta_parser.add_argument("--pin-file", type=Path, default=DEFAULT_PIN_FILE)
    meta_parser.add_argument("--print-version", action="store_true")

    replay_parser = subparsers.add_parser(
        subcommand_wire(Subcommand.VALIDATE_REPLAY),
        help="Validate replay binaries, metadata, archive, and runner version.",
    )
    replay_parser.add_argument("--target", required=True)
    replay_parser.add_argument("--artifact", required=True)
    replay_parser.add_argument(
        "--execution",
        choices=[execution_mode_wire(m) for m in ExecutionMode],
        required=True,
    )
    replay_parser.add_argument("--soldr-bin", type=Path, required=True)
    replay_parser.add_argument("--nextest-bin", type=Path, required=True)
    replay_parser.add_argument("--metadata", type=Path, required=True)
    replay_parser.add_argument("--archive", type=Path, required=True)
    replay_parser.add_argument("--pin-file", type=Path, default=DEFAULT_PIN_FILE)

    return parser


class ReadPinArgs(NamedTuple):
    target: str
    artifact: str
    pin_file: Path


class MetadataArgs(NamedTuple):
    target: str
    artifact: str
    metadata: Path
    expected_version: str | None
    pin_file: Path
    print_version: bool


class ReplayArgs(NamedTuple):
    target: str
    artifact: str
    execution: ExecutionMode
    soldr_bin: Path
    nextest_bin: Path
    metadata: Path
    archive: Path
    pin_file: Path


def parse_cli(argv: Sequence[str] | None) -> ReadPinArgs | MetadataArgs | ReplayArgs:
    raw = _build_parser().parse_args(argv)
    command = parse_subcommand(raw.command)
    if command is Subcommand.READ_PIN:
        return ReadPinArgs(raw.target, raw.artifact, raw.pin_file)
    if command is Subcommand.VALIDATE_METADATA:
        return MetadataArgs(
            target=raw.target,
            artifact=raw.artifact,
            metadata=raw.metadata,
            expected_version=raw.expected_version,
            pin_file=raw.pin_file,
            print_version=raw.print_version,
        )
    if command is Subcommand.VALIDATE_REPLAY:
        return ReplayArgs(
            target=raw.target,
            artifact=raw.artifact,
            execution=parse_execution_mode(raw.execution),
            soldr_bin=raw.soldr_bin,
            nextest_bin=raw.nextest_bin,
            metadata=raw.metadata,
            archive=raw.archive,
            pin_file=raw.pin_file,
        )
    raise AssertionError(f"unhandled subcommand: {command}")


def main(argv: Sequence[str] | None = None) -> int:
    args = parse_cli(argv)
    if isinstance(args, ReadPinArgs):
        outcome = read_pinned_version(
            pin_file=args.pin_file,
            target=args.target,
            artifact=args.artifact,
        )
        if outcome.failure is not None or outcome.version is None:
            assert outcome.failure is not None
            print(format_failure(outcome.failure), file=sys.stderr)
            return 1
        print(outcome.version)
        return 0

    if isinstance(args, MetadataArgs):
        outcome = validate_metadata(
            metadata_path=args.metadata,
            target=args.target,
            artifact=args.artifact,
            expected_version=args.expected_version,
            pin_file=args.pin_file,
        )
        if outcome.failure is not None or outcome.version is None:
            assert outcome.failure is not None
            print(format_failure(outcome.failure), file=sys.stderr)
            return 1
        if args.print_version:
            print(outcome.version)
        return 0

    outcome = validate_replay(
        target=args.target,
        artifact=args.artifact,
        execution=args.execution,
        soldr_bin=args.soldr_bin,
        nextest_bin=args.nextest_bin,
        metadata_path=args.metadata,
        archive_path=args.archive,
        pin_file=args.pin_file,
    )
    if outcome.failure is not None or outcome.result is None:
        assert outcome.failure is not None
        print(format_failure(outcome.failure), file=sys.stderr)
        return 1
    print(
        f"cargo-nextest version={outcome.result.actual_version} "
        f"metadata={outcome.result.metadata_path} network=not-used"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
