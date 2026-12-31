#!/usr/bin/env python3
"""Verify shared host source-driver provenance with explicit fallback diagnostics (soldr#5451).

Invoked by `.github/workflows/_build-and-test.yml` after the opportunistic
`actions/download-artifact` step. Distinguishes four rejection classes:

- ``absent``       — download failed/skipped or artifact payload was empty
- ``invalid``      — corrupt archive, missing/malformed ``source-sha``, missing/corrupt
                     binary, or failed/malformed ``--version`` output
- ``incompatible`` — wrong target/OS binary format, wrong CPU architecture, or runtime
                     loader/glibc ABI mismatch
- ``stale``        — well-formed ``source-sha`` differs from the expected checkout SHA
                     (checked strictly BEFORE executing the downloaded binary)

On any rejection this script prints an explicit warning naming the category,
failed invariant, expected vs observed revision (where applicable), fallback
chosen (``rebuild_source_driver_from_workspace``), and how to confirm the
matching producer, then exits non-zero so the workflow's ``continue-on-error``
step falls through cleanly to ``Build ci-test driver``.
"""

# pyright: strict

from __future__ import annotations

import argparse
import asyncio
import errno
import os
import re
import shutil
import stat
import struct
import sys
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import NamedTuple

SCRIPTS_DIR = Path(__file__).resolve().parent
_REPO_ROOT = SCRIPTS_DIR.parents[1]
for _p in (SCRIPTS_DIR, _REPO_ROOT / "src", _REPO_ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))  # pyright: ignore[reportSysPathMutation]
import ci_artifact_archive  # noqa: E402  # pylint: disable=wrong-import-position
from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncSoldrClient,
    AsyncSoldrError,
    AsyncSoldrErrorKind,
    AsyncSoldrOptions,
    SoldrVersionRequest,
)

_GIT_SHA_RE = re.compile(r"^[0-9a-fA-F]{7,64}$")
_SOLDR_VERSION_RE = re.compile(r"\bsoldr\b", re.IGNORECASE)
_ELF_MAGIC = b"\x7fELF"
_PE_MAGIC = b"MZ"
_MACHO_MAGICS = frozenset(
    {
        b"\xfe\xed\xfa\xce",
        b"\xfe\xed\xfa\xcf",
        b"\xce\xfa\xed\xfe",
        b"\xcf\xfa\xed\xfe",
        b"\xca\xfe\xba\xbe",
        b"\xbe\xba\xfe\xca",
    }
)
_SHEBANG_MAGIC = b"#!"
_ABI_INCOMPAT_MARKERS = (
    "glibc_",
    "glibcxx_",
    "ld-linux",
    "cannot open shared object",
    "cannot execute binary file",
    "bad cpu type",
    "exec format error",
    "illegal instruction",
)


class ElfMachine(Enum):
    X86_64 = 62
    AARCH64 = 183
    X86 = 3
    ARM = 40

    # stringly: edge
    def to_wire(self) -> int:
        return self.value


_ELF_MACHINE_NAMES: dict[int, str] = {
    ElfMachine.X86_64.to_wire(): "x86_64",
    ElfMachine.AARCH64.to_wire(): "aarch64",
    ElfMachine.X86.to_wire(): "i386",
    ElfMachine.ARM.to_wire(): "arm",
}


class DownloadOutcome(Enum):
    SUCCESS = "success"
    FAILURE = "failure"
    CANCELLED = "cancelled"
    SKIPPED = "skipped"
    UNKNOWN = "unknown"


class DriverStatus(Enum):
    REUSED = "reused"
    REJECTED = "rejected"


class DriverRejectionCategory(Enum):
    ABSENT = "absent"
    INVALID = "invalid"
    INCOMPATIBLE = "incompatible"
    STALE = "stale"


class DriverInvariant(Enum):
    DOWNLOAD_SUCCEEDED = "shared_driver_download_succeeded"
    PAYLOAD_PRESENT = "shared_driver_payload_present"
    ARCHIVE_VALID = "shared_driver_archive_valid"
    SOURCE_SHA_PRESENT = "source_sha_metadata_present"
    SOURCE_SHA_FORMAT_VALID = "source_sha_format_valid"
    SOURCE_SHA_EXACT_MATCH = "source_sha_exact_match"
    TARGET_TRIPLE_MATCH = "driver_target_triple_match"
    BINARY_PRESENT = "driver_binary_present"
    BINARY_FORMAT_VALID = "driver_binary_format_valid"
    BINARY_PLATFORM_COMPATIBLE = "driver_binary_platform_compatible"
    RUNTIME_ABI_COMPATIBLE = "driver_runtime_abi_compatible"
    VERSION_PROBE_VALID = "driver_version_probe_valid"


class DriverFallback(Enum):
    NONE = "none"
    REBUILD_FROM_WORKSPACE = "rebuild_source_driver_from_workspace"


class TargetOs(Enum):
    LINUX = "linux"
    DARWIN = "darwin"
    WINDOWS = "windows"
    UNKNOWN = "unknown"


class TargetArch(Enum):
    X86_64 = "x86_64"
    AARCH64 = "aarch64"
    UNKNOWN = "unknown"


def parse_download_outcome(raw: str) -> DownloadOutcome:
    normalized = raw.strip().lower()
    for member in DownloadOutcome:
        if member is not DownloadOutcome.UNKNOWN and member.value == normalized:
            return member
    return DownloadOutcome.UNKNOWN


# stringly: edge
def _parse_target_os(target: str) -> TargetOs:
    lowered = target.lower()
    if "linux" in lowered:
        return TargetOs.LINUX
    if "darwin" in lowered or "apple" in lowered:
        return TargetOs.DARWIN
    if "windows" in lowered:
        return TargetOs.WINDOWS
    return TargetOs.UNKNOWN


# stringly: edge
def _parse_target_arch(target: str) -> TargetArch:
    lowered = target.lower()
    if lowered.startswith("x86_64-"):
        return TargetArch.X86_64
    if lowered.startswith(("aarch64-", "arm64-")):
        return TargetArch.AARCH64
    return TargetArch.UNKNOWN


# stringly: edge
def _download_outcome_wire(value: DownloadOutcome) -> str:
    return value.value


# stringly: edge
def _driver_status_wire(value: DriverStatus) -> str:
    return value.value


# stringly: edge
def _rejection_category_wire(value: DriverRejectionCategory) -> str:
    return value.value


# stringly: edge
def _invariant_wire(value: DriverInvariant) -> str:
    return value.value


# stringly: edge
def _fallback_wire(value: DriverFallback) -> str:
    return value.value


@dataclass(frozen=True)
class BinaryHeaderCheck:
    rejection_category: DriverRejectionCategory | None
    failed_invariant: DriverInvariant | None
    detail: str


@dataclass(frozen=True)
class VersionProbeOutcome:
    version_line: str | None
    rejection_category: DriverRejectionCategory | None
    failed_invariant: DriverInvariant | None
    detail: str


@dataclass(frozen=True)
class DriverVerificationResult:
    status: DriverStatus
    artifact_name: str
    target: str
    expected_revision: str
    observed_revision: str | None
    category: DriverRejectionCategory | None
    failed_invariant: DriverInvariant | None
    fallback: DriverFallback
    detail: str
    confirm_producer: str
    version_output: str | None = None
    installed_path: Path | None = None


def _producer_guidance(artifact_name: str, expected_sha: str) -> str:
    return (
        f"confirm same-run bootstrap producer job "
        f"(e2e-cross-bootstrap-soldr / Upload bootstrap soldr artifact) "
        f"published artifact '{artifact_name}' for checkout_sha={expected_sha}"
    )


def _rejected(
    *,
    artifact_name: str,
    target: str,
    expected_sha: str,
    observed_sha: str | None,
    category: DriverRejectionCategory,
    failed_invariant: DriverInvariant,
    detail: str,
) -> DriverVerificationResult:
    return DriverVerificationResult(
        status=DriverStatus.REJECTED,
        artifact_name=artifact_name,
        target=target,
        expected_revision=expected_sha,
        observed_revision=observed_sha,
        category=category,
        failed_invariant=failed_invariant,
        fallback=DriverFallback.REBUILD_FROM_WORKSPACE,
        detail=detail,
        confirm_producer=_producer_guidance(artifact_name, expected_sha),
    )


def _check_elf_arch(header: bytes, target: str) -> BinaryHeaderCheck:
    if len(header) < 20:
        return BinaryHeaderCheck(
            rejection_category=DriverRejectionCategory.INVALID,
            failed_invariant=DriverInvariant.BINARY_FORMAT_VALID,
            detail=f"truncated ELF header ({len(header)} bytes)",
        )
    ei_data = header[5]
    if ei_data == 1:
        e_machine = int(struct.unpack("<H", header[18:20])[0])
    elif ei_data == 2:
        e_machine = int(struct.unpack(">H", header[18:20])[0])
    else:
        return BinaryHeaderCheck(
            rejection_category=DriverRejectionCategory.INVALID,
            failed_invariant=DriverInvariant.BINARY_FORMAT_VALID,
            detail=f"invalid ELF endianness marker EI_DATA={ei_data}",
        )
    expected_arch = _parse_target_arch(target)
    observed_name = _ELF_MACHINE_NAMES.get(e_machine, f"e_machine={e_machine}")
    if expected_arch is TargetArch.X86_64 and e_machine != ElfMachine.X86_64.to_wire():
        return BinaryHeaderCheck(
            rejection_category=DriverRejectionCategory.INCOMPATIBLE,
            failed_invariant=DriverInvariant.BINARY_PLATFORM_COMPATIBLE,
            detail=(
                f"ELF machine '{observed_name}' is incompatible with target "
                f"'{target}' (expected x86_64)"
            ),
        )
    if (
        expected_arch is TargetArch.AARCH64
        and e_machine != ElfMachine.AARCH64.to_wire()
    ):
        return BinaryHeaderCheck(
            rejection_category=DriverRejectionCategory.INCOMPATIBLE,
            failed_invariant=DriverInvariant.BINARY_PLATFORM_COMPATIBLE,
            detail=(
                f"ELF machine '{observed_name}' is incompatible with target "
                f"'{target}' (expected aarch64)"
            ),
        )
    return BinaryHeaderCheck(rejection_category=None, failed_invariant=None, detail="")


def _inspect_binary_header(binary_path: Path, target: str) -> BinaryHeaderCheck:
    try:
        with binary_path.open("rb") as fh:
            header = fh.read(64)
    except OSError as exc:
        return BinaryHeaderCheck(
            rejection_category=DriverRejectionCategory.INVALID,
            failed_invariant=DriverInvariant.BINARY_PRESENT,
            detail=f"unable to read driver binary: {exc}",
        )
    if not header:
        return BinaryHeaderCheck(
            rejection_category=DriverRejectionCategory.INVALID,
            failed_invariant=DriverInvariant.BINARY_PRESENT,
            detail="driver binary is empty (0 bytes)",
        )
    target_os = _parse_target_os(target)
    if header.startswith(_SHEBANG_MAGIC):
        return BinaryHeaderCheck(
            rejection_category=None, failed_invariant=None, detail=""
        )
    if header.startswith(_ELF_MAGIC):
        if target_os not in (TargetOs.LINUX, TargetOs.UNKNOWN):
            return BinaryHeaderCheck(
                rejection_category=DriverRejectionCategory.INCOMPATIBLE,
                failed_invariant=DriverInvariant.BINARY_PLATFORM_COMPATIBLE,
                detail=f"Linux ELF binary is incompatible with target '{target}'",
            )
        return _check_elf_arch(header, target)
    if header.startswith(_PE_MAGIC):
        if target_os not in (TargetOs.WINDOWS, TargetOs.UNKNOWN):
            return BinaryHeaderCheck(
                rejection_category=DriverRejectionCategory.INCOMPATIBLE,
                failed_invariant=DriverInvariant.BINARY_PLATFORM_COMPATIBLE,
                detail=f"Windows PE binary is incompatible with target '{target}'",
            )
        return BinaryHeaderCheck(
            rejection_category=None, failed_invariant=None, detail=""
        )
    if len(header) >= 4 and header[:4] in _MACHO_MAGICS:
        if target_os not in (TargetOs.DARWIN, TargetOs.UNKNOWN):
            return BinaryHeaderCheck(
                rejection_category=DriverRejectionCategory.INCOMPATIBLE,
                failed_invariant=DriverInvariant.BINARY_PLATFORM_COMPATIBLE,
                detail=f"macOS Mach-O binary is incompatible with target '{target}'",
            )
        return BinaryHeaderCheck(
            rejection_category=None, failed_invariant=None, detail=""
        )
    return BinaryHeaderCheck(
        rejection_category=DriverRejectionCategory.INVALID,
        failed_invariant=DriverInvariant.BINARY_FORMAT_VALID,
        detail="unrecognized driver binary format (expected native executable)",
    )


def _probe_driver_version(binary_path: Path, target: str) -> VersionProbeOutcome:
    try:
        current_mode = binary_path.stat().st_mode
        binary_path.chmod(current_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
    except OSError as exc:
        return VersionProbeOutcome(
            version_line=None,
            rejection_category=DriverRejectionCategory.INVALID,
            failed_invariant=DriverInvariant.VERSION_PROBE_VALID,
            detail=f"failed to mark driver executable: {exc}",
        )
    try:
        client = AsyncSoldrClient(AsyncSoldrOptions(program=str(binary_path)))
        proc = asyncio.run(
            client.execute(SoldrVersionRequest(deadline_secs=30.0), check=False)
        )
        combined = "\n".join(
            part.strip() for part in (proc.stdout, proc.stderr) if part.strip()
        ).strip()
    except AsyncSoldrError as exc:
        if exc.kind is AsyncSoldrErrorKind.TIMEOUT:
            return VersionProbeOutcome(
                version_line=None,
                rejection_category=DriverRejectionCategory.INVALID,
                failed_invariant=DriverInvariant.VERSION_PROBE_VALID,
                detail="driver --version probe timed out after 30s",
            )
        lowered_detail = exc.detail.lower()
        enoexec_text = os.strerror(errno.ENOEXEC).lower()
        if "exec format error" in lowered_detail or (
            enoexec_text and enoexec_text in lowered_detail
        ):
            return VersionProbeOutcome(
                version_line=None,
                rejection_category=DriverRejectionCategory.INCOMPATIBLE,
                failed_invariant=DriverInvariant.BINARY_PLATFORM_COMPATIBLE,
                detail=f"host kernel refused driver executable format for '{target}': {exc.detail}",
            )
        return VersionProbeOutcome(
            version_line=None,
            rejection_category=DriverRejectionCategory.INVALID,
            failed_invariant=DriverInvariant.VERSION_PROBE_VALID,
            detail=f"failed to execute driver --version probe: {exc.detail}",
        )
    except OSError as exc:
        if exc.errno == errno.ENOEXEC:
            return VersionProbeOutcome(
                version_line=None,
                rejection_category=DriverRejectionCategory.INCOMPATIBLE,
                failed_invariant=DriverInvariant.BINARY_PLATFORM_COMPATIBLE,
                detail=f"host kernel refused driver executable format for '{target}': {exc}",
            )
        return VersionProbeOutcome(
            version_line=None,
            rejection_category=DriverRejectionCategory.INVALID,
            failed_invariant=DriverInvariant.VERSION_PROBE_VALID,
            detail=f"failed to execute driver --version probe: {exc}",
        )

    compact = " ".join(combined.split())
    lowered = compact.lower()
    if proc.returncode != 0:
        if proc.returncode in (-4, 132) or any(
            marker in lowered for marker in _ABI_INCOMPAT_MARKERS
        ):
            return VersionProbeOutcome(
                version_line=None,
                rejection_category=DriverRejectionCategory.INCOMPATIBLE,
                failed_invariant=DriverInvariant.RUNTIME_ABI_COMPATIBLE,
                detail=(
                    f"driver --version failed with runtime/ABI error "
                    f"(exit {proc.returncode}): {compact[:240]}"
                ),
            )
        return VersionProbeOutcome(
            version_line=None,
            rejection_category=DriverRejectionCategory.INVALID,
            failed_invariant=DriverInvariant.VERSION_PROBE_VALID,
            detail=(
                f"driver --version exited with status {proc.returncode}: "
                f"{compact[:240] or 'no output'}"
            ),
        )
    first_line = combined.splitlines()[0].strip() if combined else ""
    if not _SOLDR_VERSION_RE.search(first_line):
        return VersionProbeOutcome(
            version_line=None,
            rejection_category=DriverRejectionCategory.INVALID,
            failed_invariant=DriverInvariant.VERSION_PROBE_VALID,
            detail=f"unexpected driver --version output: {first_line[:120]!r}",
        )
    return VersionProbeOutcome(
        version_line=first_line,
        rejection_category=None,
        failed_invariant=None,
        detail="",
    )


@dataclass(frozen=True)
class _ShaCheckResult:
    observed_sha: str | None
    rejection: DriverVerificationResult | None


def _unpack_artifact_if_present(
    *,
    artifact_dir: Path,
    artifact_name: str,
    expected_sha: str,
    target: str,
) -> DriverVerificationResult | None:
    archive_path = artifact_dir / f"{artifact_name}.tar.zst"
    unpacked = False
    if archive_path.is_file():
        try:
            unpacked = ci_artifact_archive.unpack(
                archive=archive_path,
                dest=artifact_dir,
                if_exists=True,
                remove_archive=True,
            )
        except Exception as exc:
            return _rejected(
                artifact_name=artifact_name,
                target=target,
                expected_sha=expected_sha,
                observed_sha=None,
                category=DriverRejectionCategory.INVALID,
                failed_invariant=DriverInvariant.ARCHIVE_VALID,
                detail=f"failed to unpack {archive_path.name}: {exc}",
            )
    sha_file = artifact_dir / "source-sha"
    driver_bin = artifact_dir / "soldr"
    if not unpacked and not sha_file.exists() and not driver_bin.exists():
        return _rejected(
            artifact_name=artifact_name,
            target=target,
            expected_sha=expected_sha,
            observed_sha=None,
            category=DriverRejectionCategory.ABSENT,
            failed_invariant=DriverInvariant.PAYLOAD_PRESENT,
            detail=f"artifact directory '{artifact_dir}' contains no driver archive or files",
        )
    return None


def _verify_source_sha_metadata(
    *,
    artifact_dir: Path,
    artifact_name: str,
    expected_sha: str,
    target: str,
) -> _ShaCheckResult:
    """Validate `source-sha` strictly BEFORE any execution of the downloaded binary."""
    sha_file = artifact_dir / "source-sha"
    if not sha_file.is_file():
        return _ShaCheckResult(
            observed_sha=None,
            rejection=_rejected(
                artifact_name=artifact_name,
                target=target,
                expected_sha=expected_sha,
                observed_sha=None,
                category=DriverRejectionCategory.INVALID,
                failed_invariant=DriverInvariant.SOURCE_SHA_PRESENT,
                detail="downloaded artifact is missing required 'source-sha' metadata file",
            ),
        )
    try:
        observed_sha = sha_file.read_text(encoding="utf-8").strip()
    except OSError as exc:
        return _ShaCheckResult(
            observed_sha=None,
            rejection=_rejected(
                artifact_name=artifact_name,
                target=target,
                expected_sha=expected_sha,
                observed_sha=None,
                category=DriverRejectionCategory.INVALID,
                failed_invariant=DriverInvariant.SOURCE_SHA_FORMAT_VALID,
                detail=f"failed to read 'source-sha' metadata: {exc}",
            ),
        )
    if not _GIT_SHA_RE.match(observed_sha):
        return _ShaCheckResult(
            observed_sha=observed_sha or None,
            rejection=_rejected(
                artifact_name=artifact_name,
                target=target,
                expected_sha=expected_sha,
                observed_sha=observed_sha or None,
                category=DriverRejectionCategory.INVALID,
                failed_invariant=DriverInvariant.SOURCE_SHA_FORMAT_VALID,
                detail=f"malformed 'source-sha' metadata value: {observed_sha[:64]!r}",
            ),
        )
    if observed_sha.lower() != expected_sha.strip().lower():
        return _ShaCheckResult(
            observed_sha=observed_sha,
            rejection=_rejected(
                artifact_name=artifact_name,
                target=target,
                expected_sha=expected_sha,
                observed_sha=observed_sha,
                category=DriverRejectionCategory.STALE,
                failed_invariant=DriverInvariant.SOURCE_SHA_EXACT_MATCH,
                detail=(
                    f"shared driver revision {observed_sha} does not match expected "
                    f"checkout revision {expected_sha}"
                ),
            ),
        )
    return _ShaCheckResult(observed_sha=observed_sha, rejection=None)


def _verify_optional_target_metadata(
    *,
    artifact_dir: Path,
    artifact_name: str,
    expected_sha: str,
    observed_sha: str,
    target: str,
) -> DriverVerificationResult | None:
    target_file = artifact_dir / "target"
    if not target_file.is_file():
        return None
    observed_target = target_file.read_text(encoding="utf-8").strip()
    if observed_target and observed_target != target:
        return _rejected(
            artifact_name=artifact_name,
            target=target,
            expected_sha=expected_sha,
            observed_sha=observed_sha,
            category=DriverRejectionCategory.INCOMPATIBLE,
            failed_invariant=DriverInvariant.TARGET_TRIPLE_MATCH,
            detail=(
                f"shared driver target '{observed_target}' does not match "
                f"host target '{target}'"
            ),
        )
    return None


def verify_shared_source_driver(
    *,
    artifact_dir: Path,
    artifact_name: str,
    download_outcome: DownloadOutcome,
    expected_sha: str,
    target: str,
    output: Path,
) -> DriverVerificationResult:
    """Validate a downloaded shared host driver and copy it to ``output`` on success."""
    if download_outcome is not DownloadOutcome.SUCCESS:
        return _rejected(
            artifact_name=artifact_name,
            target=target,
            expected_sha=expected_sha,
            observed_sha=None,
            category=DriverRejectionCategory.ABSENT,
            failed_invariant=DriverInvariant.DOWNLOAD_SUCCEEDED,
            detail=(
                f"actions/download-artifact outcome was "
                f"'{_download_outcome_wire(download_outcome)}' (artifact not yet "
                "available from producer)"
            ),
        )

    unpack_err = _unpack_artifact_if_present(
        artifact_dir=artifact_dir,
        artifact_name=artifact_name,
        expected_sha=expected_sha,
        target=target,
    )
    if unpack_err is not None:
        return unpack_err

    sha_check = _verify_source_sha_metadata(
        artifact_dir=artifact_dir,
        artifact_name=artifact_name,
        expected_sha=expected_sha,
        target=target,
    )
    if sha_check.rejection is not None or sha_check.observed_sha is None:
        assert sha_check.rejection is not None
        return sha_check.rejection
    observed_sha = sha_check.observed_sha

    target_err = _verify_optional_target_metadata(
        artifact_dir=artifact_dir,
        artifact_name=artifact_name,
        expected_sha=expected_sha,
        observed_sha=observed_sha,
        target=target,
    )
    if target_err is not None:
        return target_err

    driver_bin = artifact_dir / "soldr"
    if not driver_bin.is_file():
        return _rejected(
            artifact_name=artifact_name,
            target=target,
            expected_sha=expected_sha,
            observed_sha=observed_sha,
            category=DriverRejectionCategory.INVALID,
            failed_invariant=DriverInvariant.BINARY_PRESENT,
            detail="downloaded artifact is missing required 'soldr' binary",
        )

    header_check = _inspect_binary_header(driver_bin, target)
    if (
        header_check.rejection_category is not None
        and header_check.failed_invariant is not None
    ):
        return _rejected(
            artifact_name=artifact_name,
            target=target,
            expected_sha=expected_sha,
            observed_sha=observed_sha,
            category=header_check.rejection_category,
            failed_invariant=header_check.failed_invariant,
            detail=header_check.detail,
        )

    probe = _probe_driver_version(driver_bin, target)
    if probe.rejection_category is not None and probe.failed_invariant is not None:
        return _rejected(
            artifact_name=artifact_name,
            target=target,
            expected_sha=expected_sha,
            observed_sha=observed_sha,
            category=probe.rejection_category,
            failed_invariant=probe.failed_invariant,
            detail=probe.detail,
        )

    output.parent.mkdir(parents=True, exist_ok=True)
    shutil.copy2(driver_bin, output)
    return DriverVerificationResult(
        status=DriverStatus.REUSED,
        artifact_name=artifact_name,
        target=target,
        expected_revision=expected_sha,
        observed_revision=observed_sha,
        category=None,
        failed_invariant=None,
        fallback=DriverFallback.NONE,
        detail="shared host source driver verified and installed",
        confirm_producer="",
        version_output=probe.version_line,
        installed_path=output,
    )


def format_result(result: DriverVerificationResult) -> str:
    status_wire = _driver_status_wire(result.status)
    if result.status is DriverStatus.REUSED:
        return (
            f"[shared-source-driver] status={status_wire} "
            f"artifact={result.artifact_name} target={result.target} "
            f"revision={result.observed_revision} "
            f"version={result.version_output or 'unknown'} "
            f"dest={result.installed_path}"
        )
    category_wire = (
        _rejection_category_wire(result.category)
        if result.category is not None
        else "unknown"
    )
    invariant_wire = (
        _invariant_wire(result.failed_invariant)
        if result.failed_invariant is not None
        else "unknown"
    )
    fallback_wire = _fallback_wire(result.fallback)
    observed = result.observed_revision or "none"
    return (
        f"[shared-source-driver] status={status_wire} "
        f"category={category_wire} "
        f"invariant={invariant_wire} "
        f"artifact={result.artifact_name} "
        f"target={result.target} "
        f"expected_revision={result.expected_revision} "
        f"observed_revision={observed} "
        f"detail={result.detail} "
        f"fallback={fallback_wire} "
        f"confirm_producer={result.confirm_producer}"
    )


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Verify shared host source driver provenance and explain fallback."
    )
    parser.add_argument("--artifact-dir", type=Path, required=True)
    parser.add_argument("--artifact-name", required=True)
    parser.add_argument("--download-outcome", required=True)
    parser.add_argument("--expected-sha", required=True)
    parser.add_argument("--target", required=True)
    parser.add_argument("--output", type=Path, required=True)
    return parser


class _CliArgs(NamedTuple):
    artifact_dir: Path
    artifact_name: str
    download_outcome: DownloadOutcome
    expected_sha: str
    target: str
    output: Path


def parse_cli_args(parser: argparse.ArgumentParser, argv: list[str] | None) -> _CliArgs:
    raw = parser.parse_args(argv)
    return _CliArgs(
        artifact_dir=raw.artifact_dir,
        artifact_name=raw.artifact_name,
        download_outcome=parse_download_outcome(raw.download_outcome),
        expected_sha=raw.expected_sha,
        target=raw.target,
        output=raw.output,
    )


def main(argv: list[str] | None = None) -> int:
    args = parse_cli_args(build_parser(), argv)
    result = verify_shared_source_driver(
        artifact_dir=args.artifact_dir,
        artifact_name=args.artifact_name,
        download_outcome=args.download_outcome,
        expected_sha=args.expected_sha,
        target=args.target,
        output=args.output,
    )
    line = format_result(result)
    if result.status is DriverStatus.REUSED:
        print(line)
        return 0
    category_wire = (
        _rejection_category_wire(result.category)
        if result.category is not None
        else "unknown"
    )
    print(
        f"::warning title=Shared host driver rejected ({category_wire})::{line}",
        file=sys.stderr,
    )
    return 1


if __name__ == "__main__":
    raise SystemExit(main())
