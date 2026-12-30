#!/usr/bin/env python3
"""Verify bootstrap soldr and $source_soldr resolve aligned Forge codegen plugins (soldr#5474).

When bootstrap ``soldr`` (used in ``Build ci-test driver``) and ``$source_soldr``
(used in ``soldr ci-test``) resolve different Forge codegen plugin SHA-256
digests (for example ``34a56b01...`` from Forge v0.2.2 vs ``845ee723...`` from
Forge v0.2.3 in job 160834942598), Cargo stamps a different
``SOLDR_CODEGEN_IDENTITY`` into every code-generating unit's dep-info and every
``rustc`` zccache key misses (0.5% hit rate).

All external inputs (build logs, ``forge-pins.json``, ``rustc -vV`` output, CLI
flags) are eagerly parsed at the edge into frozen typed dataclasses
(``CodegenIdentity`` -> ``CodegenAlignmentCheck``) and then evaluated by the
pure ``evaluate_alignment()`` decision function.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import argparse
import json
import re
import sys
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import NamedTuple, NoReturn, cast

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "src"))
import soldr._cli_schemas as _cli_schemas  # noqa: E402  # pylint: disable=wrong-import-position

STDLIB_PYTHON_FLOOR = (3, 10)
if sys.version_info < STDLIB_PYTHON_FLOOR:  # pragma: no cover - old runner image
    sys.exit(
        f"check_codegen_plugin_alignment.py needs Python >= "
        f"{'.'.join(map(str, STDLIB_PYTHON_FLOOR))}, got {sys.version.split()[0]}"
    )

ANSI_RE = re.compile(r"\x1b\[[0-9;]*[A-Za-z]")
BUILD_ACTIVITY_RE = re.compile(
    r"(?:^\s*Compiling\s+\S+|^\s*Finished\s+`[^`]+`|driver_build_wall_seconds=)",
    re.MULTILINE,
)
FORGE_LINE_RE = re.compile(
    r"soldr:\s*info:\s*codegen\s+backend=forge\s*"
    r"\([^,)]+,\s*(?P<host>[^,\s)]+),\s*rustc\s+(?P<commit>[0-9a-fA-F]+|unknown),\s*"
    r"plugin\s+sha256=(?P<sha256>[0-9a-fA-F]{64})\)"
)
LLVM_LINE_RE = re.compile(
    r"soldr:\s*info:\s*codegen\s+backend=llvm\s*\((?P<detail>[^)]*)\)"
)


def _assert_never(value: NoReturn) -> NoReturn:
    raise AssertionError(f"unexpected value: {value!r}")


class CodegenBackend(Enum):
    """Resolved rustc codegen backend reported by soldr."""

    FORGE = "forge"
    LLVM = "llvm"


class AlignmentStatus(Enum):
    """Pure classification returned by ``evaluate_alignment``."""

    ALIGNED = "aligned"
    DRIFT_PLUGIN_SHA256 = "drift_plugin_sha256"
    DRIFT_BACKEND = "drift_backend"
    MISSING_BOOTSTRAP = "missing_bootstrap"
    MISSING_BOOTSTRAP_CODEGEN = "missing_bootstrap_codegen"
    MISSING_SOURCE = "missing_source"


# stringly: edge
def backend_wire(backend: CodegenBackend) -> str:
    return backend.value


# stringly: edge
def status_wire(status: AlignmentStatus) -> str:
    return status.value


@dataclass(frozen=True)
class RustcIdentity:
    """Host triple and compiler commit hash parsed from ``rustc -vV``."""

    host: str
    commit_hash: str


@dataclass(frozen=True)
class CodegenIdentity:
    """Codegen backend and Forge plugin SHA-256 resolved by one soldr binary."""

    backend: CodegenBackend
    plugin_sha256: str | None
    host: str | None
    rustc_commit: str | None
    label: str


@dataclass(frozen=True)
class CodegenAlignmentCheck:
    """Typed, eagerly parsed inputs to ``evaluate_alignment``."""

    bootstrap: CodegenIdentity | None
    source: CodegenIdentity | None
    pinned_source: CodegenIdentity | None
    strict: bool = False
    bootstrap_build_ran: bool = False
    expect_receipt: bool = False
    driver_built_locally: bool = False


@dataclass(frozen=True)
class AlignmentVerdict:
    """Result of evaluating ``CodegenAlignmentCheck``."""

    status: AlignmentStatus
    exit_code: int
    headline: str
    detail: str


def parse_rustc_version_text(text: str) -> RustcIdentity | None:
    """Parse ``host:`` and ``commit-hash:`` lines from ``rustc -vV`` output."""
    host: str | None = None
    commit_hash: str | None = None
    for raw_line in text.splitlines():
        line = ANSI_RE.sub("", raw_line).strip()
        if line.startswith("host: "):
            host = line[len("host: ") :].strip()
        elif line.startswith("commit-hash: "):
            commit_hash = line[len("commit-hash: ") :].strip()
    if not host or not commit_hash:
        return None
    return RustcIdentity(host=host, commit_hash=commit_hash)


def parse_codegen_log_text(text: str, *, label: str) -> CodegenIdentity | None:
    """Parse the last ``soldr: info: codegen backend=...`` line in a build log."""
    found: CodegenIdentity | None = None
    for raw_line in text.splitlines():
        line = ANSI_RE.sub("", raw_line)
        forge_match = FORGE_LINE_RE.search(line)
        if forge_match is not None:
            found = CodegenIdentity(
                backend=CodegenBackend.FORGE,
                plugin_sha256=forge_match.group("sha256").lower(),
                host=forge_match.group("host"),
                rustc_commit=forge_match.group("commit"),
                label=label,
            )
            continue
        if LLVM_LINE_RE.search(line) is not None:
            found = CodegenIdentity(
                backend=CodegenBackend.LLVM,
                plugin_sha256=None,
                host=None,
                rustc_commit=None,
                label=label,
            )
    return found


def parse_forge_pin_for(
    pins_json: str,
    *,
    host: str,
    rustc_commit: str,
    label: str = "forge-pins.json",
) -> CodegenIdentity | None:
    """Resolve the pinned Forge plugin SHA-256 from ``forge-pins.json``."""
    raw: object = json.loads(pins_json)
    if not isinstance(raw, list):
        raise ValueError("forge-pins.json must be a JSON array")
    rows = cast(list[object], raw)
    for item in rows:
        if not isinstance(item, dict):
            continue
        row = cast(dict[object, object], item)
        row_host = row.get("host")
        row_commit = row.get("commit")
        row_plugin = row.get("plugin")
        if (
            isinstance(row_host, str)
            and isinstance(row_commit, str)
            and isinstance(row_plugin, str)
            and row_host == host
            and row_commit == rustc_commit
        ):
            return CodegenIdentity(
                backend=CodegenBackend.FORGE,
                plugin_sha256=row_plugin.lower(),
                host=row_host,
                rustc_commit=row_commit,
                label=label,
            )
    return None


def _read_optional_text(path: Path | None) -> str | None:
    if path is None:
        return None
    try:
        return path.read_text(encoding="utf-8", errors="replace")
    except OSError:
        return None


def _identity_from_codegen_receipt(
    receipt: _cli_schemas.CodegenBackendReceipt, *, label: str
) -> CodegenIdentity:
    match receipt.backend:
        case _cli_schemas.ResolvedCodegenBackend.FORGE:
            backend = CodegenBackend.FORGE
        case _cli_schemas.ResolvedCodegenBackend.LLVM:
            backend = CodegenBackend.LLVM
    return CodegenIdentity(
        backend=backend,
        plugin_sha256=receipt.plugin_sha256,
        host=receipt.host,
        rustc_commit=receipt.rustc_commit,
        label=label,
    )


def parse_codegen_receipt_file(path: Path | None) -> CodegenIdentity | None:
    """Parse a typed ``CiStageReport`` or standalone ``CodegenBackendReceipt`` file."""
    raw_text = _read_optional_text(path)
    if path is None or raw_text is None:
        return None
    label = str(path)
    try:
        report = _cli_schemas.decode_ci_stage_report_json(raw_text)
        if report.codegen is None:
            return None
        return _identity_from_codegen_receipt(report.codegen, label=label)
    except _cli_schemas.CliSchemaError:
        pass
    try:
        standalone = _cli_schemas.decode_codegen_receipt_json(raw_text)
        return _identity_from_codegen_receipt(standalone, label=label)
    except _cli_schemas.CliSchemaError:
        return None


def parse_alignment_check(
    *,
    bootstrap_log: Path | None,
    source_log: Path | None,
    forge_pins: Path | None,
    target: str | None,
    rustc_version_file: Path | None,
    strict: bool,
    bootstrap_receipt: Path | None = None,
    source_receipt: Path | None = None,
    expect_receipt: bool = False,
    driver_built_locally: bool = False,
) -> CodegenAlignmentCheck:
    """Eagerly read and parse all files into a frozen ``CodegenAlignmentCheck``."""
    bootstrap_text = _read_optional_text(bootstrap_log)
    bootstrap = parse_codegen_receipt_file(bootstrap_receipt)
    if bootstrap is None and bootstrap_text is not None:
        bootstrap = parse_codegen_log_text(bootstrap_text, label=str(bootstrap_log))

    source_text = _read_optional_text(source_log)
    source = parse_codegen_receipt_file(source_receipt)
    if source is None and source_text is not None:
        source = parse_codegen_log_text(source_text, label=str(source_log))

    rustc_text = _read_optional_text(rustc_version_file)
    rustc_id = parse_rustc_version_text(rustc_text) if rustc_text is not None else None

    resolved_host = (
        (rustc_id.host if rustc_id is not None else None)
        or (bootstrap.host if bootstrap is not None else None)
        or (source.host if source is not None else None)
        or target
    )
    resolved_commit = (
        (rustc_id.commit_hash if rustc_id is not None else None)
        or (bootstrap.rustc_commit if bootstrap is not None else None)
        or (source.rustc_commit if source is not None else None)
    )

    pinned_source: CodegenIdentity | None = None
    pins_text = _read_optional_text(forge_pins)
    if (
        pins_text is not None
        and resolved_host is not None
        and resolved_commit is not None
    ):
        pinned_source = parse_forge_pin_for(
            pins_text,
            host=resolved_host,
            rustc_commit=resolved_commit,
            label=str(forge_pins),
        )

    bootstrap_build_ran = bootstrap_receipt is not None or (
        bootstrap_text is not None
        and BUILD_ACTIVITY_RE.search(ANSI_RE.sub("", bootstrap_text)) is not None
    )
    effective_expect_receipt = (
        expect_receipt or bootstrap_receipt is not None or source_receipt is not None
    )

    return CodegenAlignmentCheck(
        bootstrap=bootstrap,
        source=source,
        pinned_source=pinned_source,
        strict=strict,
        bootstrap_build_ran=bootstrap_build_ran,
        expect_receipt=effective_expect_receipt,
        driver_built_locally=driver_built_locally,
    )


def _format_identity(identity: CodegenIdentity) -> str:
    if identity.backend is CodegenBackend.FORGE:
        digest = identity.plugin_sha256 or "<missing-sha256>"
        return f"forge (plugin sha256={digest}, from {identity.label})"
    if identity.backend is CodegenBackend.LLVM:
        return f"llvm (from {identity.label})"
    _assert_never(identity.backend)


def _drift_verdict(
    *,
    status: AlignmentStatus,
    strict: bool,
    headline: str,
    detail: str,
) -> AlignmentVerdict:
    return AlignmentVerdict(
        status=status,
        exit_code=1 if strict else 0,
        headline=headline,
        detail=detail,
    )


def evaluate_alignment(check: CodegenAlignmentCheck) -> AlignmentVerdict:
    """Pure decision function on a parsed ``CodegenAlignmentCheck``."""
    effective_source = check.source if check.source is not None else check.pinned_source

    # If both a live source log and forge-pins.json are present, verify they agree.
    if (
        check.source is not None
        and check.pinned_source is not None
        and check.source.backend is CodegenBackend.FORGE
        and check.pinned_source.backend is CodegenBackend.FORGE
        and check.source.plugin_sha256 != check.pinned_source.plugin_sha256
    ):
        return _drift_verdict(
            status=AlignmentStatus.DRIFT_PLUGIN_SHA256,
            strict=check.strict,
            headline=(
                "Forge codegen plugin SHA-256 mismatch between $source_soldr "
                "and forge-pins.json"
            ),
            detail=(
                f"$source_soldr resolved {_format_identity(check.source)}, but "
                f"pinned source expects {_format_identity(check.pinned_source)}."
            ),
        )

    if check.bootstrap is None:
        if check.driver_built_locally:
            fail_closed = (
                check.strict or check.expect_receipt or check.bootstrap_build_ran
            )
            return AlignmentVerdict(
                status=AlignmentStatus.MISSING_BOOTSTRAP_CODEGEN,
                exit_code=1 if fail_closed else 0,
                headline=(
                    "Forge codegen alignment check missing bootstrap codegen proof "
                    "(driver built locally)"
                ),
                detail=(
                    "Step 29 built the ci-test driver locally (--driver-built-locally), "
                    "but neither a typed CodegenBackendReceipt nor a "
                    "`soldr: info: codegen backend=...` line was emitted by bootstrap "
                    "`soldr` (hiding potential pre-Forge LLVM fallback, soldr#5748)."
                ),
            )
        if check.expect_receipt or check.bootstrap_build_ran:
            return AlignmentVerdict(
                status=AlignmentStatus.MISSING_BOOTSTRAP,
                exit_code=1,
                headline=(
                    "Forge codegen alignment check failed closed "
                    "(missing bootstrap codegen proof)"
                ),
                detail=(
                    "A bootstrap build ran or a codegen receipt was expected, "
                    "but neither a typed CodegenBackendReceipt nor a "
                    "`soldr: info: codegen backend=...` line proved bootstrap "
                    "codegen alignment (#5748)."
                ),
            )
        return AlignmentVerdict(
            status=AlignmentStatus.MISSING_BOOTSTRAP,
            exit_code=0,
            headline="Forge codegen alignment check skipped (no bootstrap codegen log)",
            detail=(
                "No `soldr: info: codegen backend=...` line was observed for "
                "bootstrap `soldr` (for example when a shared driver artifact "
                "was reused)."
            ),
        )

    if effective_source is None:
        if check.expect_receipt:
            return AlignmentVerdict(
                status=AlignmentStatus.MISSING_SOURCE,
                exit_code=1,
                headline=(
                    "Forge codegen alignment check failed closed "
                    "(missing source codegen proof)"
                ),
                detail=(
                    "A typed codegen receipt was expected, but neither a "
                    "`$source_soldr` receipt/log nor a matching `forge-pins.json` "
                    "entry was available (#5748)."
                ),
            )
        return AlignmentVerdict(
            status=AlignmentStatus.MISSING_SOURCE,
            exit_code=0,
            headline="Forge codegen alignment check skipped (no source codegen identity)",
            detail=(
                "Neither a `$source_soldr` build log nor a matching "
                "`forge-pins.json` entry was available for comparison."
            ),
        )

    if check.bootstrap.backend is not effective_source.backend:
        return _drift_verdict(
            status=AlignmentStatus.DRIFT_BACKEND,
            strict=check.strict,
            headline=(
                "Codegen backend mismatch between bootstrap `soldr` and `$source_soldr`"
            ),
            detail=(
                f"bootstrap `soldr` used {_format_identity(check.bootstrap)}, "
                f"while `$source_soldr` resolves {_format_identity(effective_source)}. "
                "This changes SOLDR_CODEGEN_IDENTITY on every code-generating "
                "unit and forces a cold rebuild across Cargo and zccache."
            ),
        )

    if (
        check.bootstrap.backend is CodegenBackend.FORGE
        and check.bootstrap.plugin_sha256 != effective_source.plugin_sha256
    ):
        return _drift_verdict(
            status=AlignmentStatus.DRIFT_PLUGIN_SHA256,
            strict=check.strict,
            headline=(
                "Forge codegen plugin SHA-256 drift between bootstrap `soldr` "
                "and `$source_soldr`"
            ),
            detail=(
                f"bootstrap `soldr` used {_format_identity(check.bootstrap)}, "
                f"while `$source_soldr` resolves {_format_identity(effective_source)}. "
                "Different plugin SHA-256s rewrite SOLDR_CODEGEN_IDENTITY on "
                "every crate and bust every rustc zccache key (soldr#5474). "
                "Align the released/Dell bootstrap `soldr` binary with "
                "crates/soldr-fetch/src/fetch/forge-pins.json."
            ),
        )

    return AlignmentVerdict(
        status=AlignmentStatus.ALIGNED,
        exit_code=0,
        headline="Forge codegen plugin alignment OK",
        detail=(
            f"bootstrap `soldr` ({_format_identity(check.bootstrap)}) matches "
            f"`$source_soldr` ({_format_identity(effective_source)})."
        ),
    )


class JsonObject(dict[str, object]):
    """Typed JSON object mapping adapter at the serialization boundary (PY-002)."""


# stringly: edge
def render_report_json(check: CodegenAlignmentCheck, verdict: AlignmentVerdict) -> str:
    """Serialize ``CodegenAlignmentCheck`` and ``AlignmentVerdict`` as JSON."""

    def _encode(identity: CodegenIdentity | None) -> JsonObject | None:
        if identity is None:
            return None
        return JsonObject(
            backend=backend_wire(identity.backend),
            plugin_sha256=identity.plugin_sha256,
            host=identity.host,
            rustc_commit=identity.rustc_commit,
            label=identity.label,
        )

    payload = JsonObject(
        status=status_wire(verdict.status),
        exit_code=verdict.exit_code,
        strict=check.strict,
        driver_built_locally=check.driver_built_locally,
        headline=verdict.headline,
        detail=verdict.detail,
        bootstrap=_encode(check.bootstrap),
        source=_encode(check.source),
        pinned_source=_encode(check.pinned_source),
    )
    return json.dumps(payload, indent=2) + "\n"


def _is_drift(status: AlignmentStatus) -> bool:
    if status in (
        AlignmentStatus.DRIFT_PLUGIN_SHA256,
        AlignmentStatus.DRIFT_BACKEND,
        AlignmentStatus.MISSING_BOOTSTRAP_CODEGEN,
    ):
        return True
    if status in (
        AlignmentStatus.ALIGNED,
        AlignmentStatus.MISSING_BOOTSTRAP,
        AlignmentStatus.MISSING_SOURCE,
    ):
        return False
    _assert_never(status)


class _CliArgs(NamedTuple):
    bootstrap_receipt: Path | None
    source_receipt: Path | None
    expect_receipt: bool
    driver_built_locally: bool
    bootstrap_log: Path | None
    source_log: Path | None
    forge_pins: Path | None
    target: str | None
    rustc_version_file: Path | None
    strict: bool
    json_out: Path | None


def parse_cli_args(parser: argparse.ArgumentParser, argv: list[str] | None) -> _CliArgs:
    raw = parser.parse_args(argv)
    return _CliArgs(
        bootstrap_receipt=raw.bootstrap_receipt,
        source_receipt=raw.source_receipt,
        expect_receipt=raw.expect_receipt,
        driver_built_locally=raw.driver_built_locally,
        bootstrap_log=raw.bootstrap_log,
        source_log=raw.source_log,
        forge_pins=raw.forge_pins,
        target=raw.target,
        rustc_version_file=raw.rustc_version_file,
        strict=raw.strict,
        json_out=raw.json_out,
    )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument(
        "--bootstrap-receipt",
        type=Path,
        default=None,
        help="typed CiStageReport or CodegenBackendReceipt JSON for bootstrap `soldr` (preferred over --bootstrap-log)",
    )
    parser.add_argument(
        "--source-receipt",
        type=Path,
        default=None,
        help="typed CiStageReport or CodegenBackendReceipt JSON for `$source_soldr` (preferred over --source-log)",
    )
    parser.add_argument(
        "--expect-receipt",
        action="store_true",
        help="fail closed (exit 1) when expected bootstrap or source codegen proof is missing",
    )
    parser.add_argument(
        "--driver-built-locally",
        action="store_true",
        help=(
            "mark that Step 29 built the ci-test driver locally (so missing bootstrap "
            "codegen proof is flagged as MISSING_BOOTSTRAP_CODEGEN and fails under --strict, "
            "rather than silently skipping as shared-driver reuse)"
        ),
    )
    parser.add_argument(
        "--bootstrap-log",
        type=Path,
        default=None,
        help="stderr log captured from bootstrap `soldr` (`Build ci-test driver`)",
    )
    parser.add_argument(
        "--source-log",
        type=Path,
        default=None,
        help="stderr log captured from `$source_soldr` (`soldr ci-test`)",
    )
    parser.add_argument(
        "--forge-pins",
        type=Path,
        default=None,
        help="path to crates/soldr-fetch/src/fetch/forge-pins.json",
    )
    parser.add_argument(
        "--target",
        default=None,
        help="host target triple fallback when rustc -vV is not supplied",
    )
    parser.add_argument(
        "--rustc-version-file",
        type=Path,
        default=None,
        help="file containing `rustc -vV` output for pin lookup",
    )
    parser.add_argument(
        "--strict",
        action="store_true",
        help="exit 1 on codegen backend or plugin SHA-256 drift",
    )
    parser.add_argument(
        "--json-out",
        type=Path,
        default=None,
        help="optional path to write a machine-readable JSON verdict",
    )
    args = parse_cli_args(parser, argv)

    check = parse_alignment_check(
        bootstrap_log=args.bootstrap_log,
        source_log=args.source_log,
        forge_pins=args.forge_pins,
        target=args.target,
        rustc_version_file=args.rustc_version_file,
        strict=bool(args.strict),
        bootstrap_receipt=args.bootstrap_receipt,
        source_receipt=args.source_receipt,
        expect_receipt=bool(args.expect_receipt),
        driver_built_locally=bool(args.driver_built_locally),
    )
    verdict = evaluate_alignment(check)

    if args.json_out is not None:
        args.json_out.parent.mkdir(parents=True, exist_ok=True)
        args.json_out.write_text(
            render_report_json(check, verdict),
            encoding="utf-8",
        )

    if verdict.exit_code != 0:
        print(f"::error::{verdict.headline}: {verdict.detail}")
    elif _is_drift(verdict.status):
        print(f"::warning::{verdict.headline}: {verdict.detail}")
    else:
        print(f"{verdict.headline}: {verdict.detail}")
    return verdict.exit_code


if __name__ == "__main__":
    raise SystemExit(main())
