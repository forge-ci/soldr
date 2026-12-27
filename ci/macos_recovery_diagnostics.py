#!/usr/bin/env python3
"""Typed diagnostic inspection, redaction, and GitHub annotations for macOS Recovery.

Supports ``ci/macos_recovery_run.py`` (soldr#5450):
  * identifies the initiating guest failure (prioritizing non-cascaded checks);
  * extracts the first non-empty error line from collected evidence files
    (``help.out``, ``toolchain-link.json``, ``toolchain-ensure.json``,
    ``list.stderr``, ``all-list.stderr``, ``nextest-run.log``) before teardown;
  * handles missing evidence artifacts explicitly without masking the failure;
  * redacts tokens and signed query parameters in emitted messages and in
    collected diagnostic files before artifact upload;
  * emits a GitHub Actions ``::error`` annotation and step summary entry naming
    the target, initiating failure, first error, diagnostic artifact, and
    actionable recovery guidance.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import re
import sys
from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import TextIO

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "src"))
import soldr._env as _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position

DEFAULT_TARGET = "x86_64-apple-darwin"
MAX_FIRST_ERROR_CHARS = 320
MAX_REDACT_FILE_BYTES = 4 * 1024 * 1024

_SECRET_ENV_KEYS: tuple[EnvKey, ...] = (
    EnvKey.GITHUB_TOKEN,
    EnvKey.GH_TOKEN,
    EnvKey.SOLDR_GITHUB_TOKEN,
    EnvKey.SETUP_SOLDR_GITHUB_TOKEN,
    EnvKey.SOLDR_TOOLCHAIN_AUTH_TOKEN,
    EnvKey.ACTIONS_RUNTIME_TOKEN,
    EnvKey.ACTIONS_ID_TOKEN_REQUEST_TOKEN,
    EnvKey.FORGE_ARTIFACT_UPLOAD_TOKEN,
    EnvKey.FORGE_ARTIFACT_DOWNLOAD_TOKEN,
    EnvKey.FORGE_ARTIFACT_PURGE_TOKEN,
)

_TOKEN_PATTERNS: tuple[re.Pattern[str], ...] = (
    re.compile(r"\bgithub_pat_[A-Za-z0-9_]+\b"),
    re.compile(r"\bgh[pousr]_[A-Za-z0-9_]+\b"),
    re.compile(r"\b(?:Bearer|Basic)\s+[A-Za-z0-9._~+/=-]+", re.IGNORECASE),
)
_URL_CREDENTIAL_RE = re.compile(r"(https?://)[^/\s:@]+:[^/\s@]+@")
_SIGNED_QUERY_RE = re.compile(
    r"([?&](?:sig|signature|token|access_token|auth|key|"
    r"X-Amz-Signature|X-Amz-Security-Token|X-Amz-Credential)=)[^&\s\"']+",
    re.IGNORECASE,
)
_ENV_ASSIGN_SECRET_RE = re.compile(
    r"((?:GITHUB_TOKEN|GH_TOKEN|SOLDR_GITHUB_TOKEN|SETUP_SOLDR_GITHUB_TOKEN|"
    r"SOLDR_TOOLCHAIN_AUTH_TOKEN|ACTIONS_RUNTIME_TOKEN|"
    r"ACTIONS_ID_TOKEN_REQUEST_TOKEN|FORGE_ARTIFACT_[A-Z_]*TOKEN|"
    r"AUTHORIZATION|API_KEY|SECRET_KEY|PASSWORD|TOKEN)\s*[=:]\s*)([^\s\"',;]+)",
    re.IGNORECASE,
)

COLLECTED_REDACT_FILES: tuple[str, ...] = (
    "summary.txt",
    "help.out",
    "toolchain-ensure.json",
    "toolchain-link.json",
    "all-list.stderr",
    "list.stderr",
    "nextest-run.log",
    "env.txt",
    "erase.log",
    "diskutil-list.txt",
    "diskutil-list.err",
)


class GuestStepOutcome(Enum):
    """GitHub Actions step outcome for the Recovery guest action step."""

    SUCCESS = "success"
    FAILURE = "failure"
    SKIPPED = "skipped"
    CANCELLED = "cancelled"
    UNKNOWN = "unknown"


class RecoveryFailureKind(Enum):
    """Typed classification of a macOS Recovery verification failure."""

    SUMMARY_MISSING = "summary-missing"
    CHECK_FAILED = "check-failed"
    CHECK_NOT_RECORDED = "check-not-recorded"
    GUEST_EXIT_NONZERO = "guest-exit-nonzero"
    GUEST_STEP_FAILED = "guest-step-failed"
    REPLAY_ARTIFACT_INVALID = "replay-artifact-invalid"


class EvidenceAvailability(Enum):
    """Availability state of a collected per-stage diagnostic file."""

    PRESENT = "present"
    EMPTY = "empty"
    MISSING = "missing"


@dataclass(frozen=True)
class CheckEvidenceSpec:
    """Evidence file and actionable recovery for one Recovery guest stage."""

    evidence_file: str
    recovery_hint: str


@dataclass(frozen=True)
class EvidenceInspection:
    """Result of inspecting one collected evidence file on disk."""

    file_name: str
    availability: EvidenceAvailability
    first_error: str


@dataclass(frozen=True)
class SummaryEntry:
    """One parsed check line from the guest's ``summary.txt``."""

    name: str
    passed: bool
    detail: str


@dataclass(frozen=True)
class InitiatingCheckSelection:
    """Selected initiating failure check and its recorded summary detail."""

    check_name: str
    kind: RecoveryFailureKind
    summary_detail: str


@dataclass(frozen=True)
class RecoveryFailureReport:
    """Structured diagnostic emitted on any macOS Recovery verification failure."""

    kind: RecoveryFailureKind
    target: str
    initiating_check: str
    first_error: str
    guest_exit_code: str
    diagnostic_artifact: str
    evidence: EvidenceInspection | None
    recovery_guidance: str
    all_failures: tuple[str, ...]


_CHECK_SPECS: Mapping[str, CheckEvidenceSpec] = {
    "help": CheckEvidenceSpec(
        evidence_file="help.out",
        recovery_hint=(
            "Inspect help.out in the diagnostic artifact; verify the cross-built "
            "soldr binary's ABI/dyld loadability in macOS Recovery and rerun."
        ),
    ),
    "toolchain_ensure": CheckEvidenceSpec(
        evidence_file="toolchain-ensure.json",
        recovery_hint=(
            "Inspect toolchain-ensure.json and df.txt in the diagnostic artifact; "
            "verify rust-toolchain.toml, Recovery network reachability, and scratch disk space."
        ),
    ),
    "toolchain_link": CheckEvidenceSpec(
        evidence_file="toolchain-link.json",
        recovery_hint=(
            "Inspect toolchain-link.json and env.txt in the diagnostic artifact; "
            "verify relocated CARGO_HOME/RUSTUP_HOME and shim directory permissions."
        ),
    ),
    "nextest_list_all": CheckEvidenceSpec(
        evidence_file="all-list.stderr",
        recovery_hint=(
            "Inspect all-list.stderr in the diagnostic artifact; verify tests.tar.zst "
            "extraction and cargo-nextest binary compatibility."
        ),
    ),
    "nextest_list_selected": CheckEvidenceSpec(
        evidence_file="list.stderr",
        recovery_hint=(
            "Inspect list.stderr in the diagnostic artifact; verify "
            "ci/target-run-ownership.json selectors and recovery_filter_suffix()."
        ),
    ),
    "nextest_run": CheckEvidenceSpec(
        evidence_file="nextest-run.log",
        recovery_hint=(
            "Inspect nextest-run.log and junit.xml in the diagnostic artifact "
            "to triage the failing test cases."
        ),
    ),
}


# stringly: edge
def _wire(member: Enum) -> str:
    return str(member.value)


# stringly: edge
def is_zero_exit_code(raw: str) -> bool:
    """Return True when the Recovery guest action reported exit code 0."""
    return raw.strip() == "0"


# stringly: edge
def parse_guest_step_outcome(raw: str | None) -> GuestStepOutcome:
    """Parse ``steps.macos.outcome`` into a typed ``GuestStepOutcome``."""
    if raw is None:
        return GuestStepOutcome.UNKNOWN
    normalized = raw.strip().lower()
    if not normalized:
        return GuestStepOutcome.UNKNOWN
    for member in GuestStepOutcome:
        if member.value == normalized:
            return member
    return GuestStepOutcome.UNKNOWN


def live_secret_values() -> tuple[str, ...]:
    """Read known token env values via ``soldr._env`` so they can be redacted."""
    values: list[str] = []
    for key in _SECRET_ENV_KEYS:
        val = _env.get(key, "").strip()
        if val and val not in values:
            values.append(val)
    return tuple(values)


def redact_evidence(text: str, secrets: Sequence[str] = ()) -> str:
    """Scrub tokens, auth headers, and signed query strings from diagnostic text."""
    cleaned = text
    for secret in secrets:
        if secret:
            cleaned = cleaned.replace(secret, "[REDACTED]")
    cleaned = _URL_CREDENTIAL_RE.sub(r"\1[REDACTED]@", cleaned)
    cleaned = _SIGNED_QUERY_RE.sub(r"\1[REDACTED]", cleaned)
    cleaned = _ENV_ASSIGN_SECRET_RE.sub(r"\1[REDACTED]", cleaned)
    for pattern in _TOKEN_PATTERNS:
        cleaned = pattern.sub("[REDACTED]", cleaned)
    return cleaned


def first_non_empty_line(text: str, *, max_chars: int = MAX_FIRST_ERROR_CHARS) -> str:
    """Return the first non-empty line, collapsed to a single bounded line."""
    for raw_line in text.splitlines():
        stripped = raw_line.strip()
        if stripped:
            single_line = " ".join(stripped.split())
            return single_line[:max_chars]
    return ""


def redact_collected_files(
    collected_dir: Path, secrets: Sequence[str] = ()
) -> tuple[str, ...]:
    """Redact collected text files in place before artifact upload (best-effort)."""
    if not collected_dir.is_dir():
        return ()
    redacted_names: list[str] = []
    for name in COLLECTED_REDACT_FILES:
        path = collected_dir / name
        try:
            if not path.is_file():
                continue
            if path.stat().st_size > MAX_REDACT_FILE_BYTES:
                continue
            original = path.read_text(encoding="utf-8", errors="replace")
            cleaned = redact_evidence(original, secrets)
            if cleaned != original:
                path.write_text(cleaned, encoding="utf-8")
                redacted_names.append(name)
        except OSError:
            continue
    return tuple(redacted_names)


def inspect_evidence_file(
    collected_dir: Path,
    file_name: str,
    *,
    secrets: Sequence[str] = (),
) -> EvidenceInspection:
    """Inspect a collected per-stage evidence file without ever failing on absence."""
    path = collected_dir / file_name
    try:
        if not path.is_file():
            return EvidenceInspection(
                file_name=file_name,
                availability=EvidenceAvailability.MISSING,
                first_error="",
            )
        text = path.read_text(encoding="utf-8", errors="replace")
    except OSError:
        return EvidenceInspection(
            file_name=file_name,
            availability=EvidenceAvailability.MISSING,
            first_error="",
        )
    first_line = first_non_empty_line(redact_evidence(text, secrets))
    if not first_line:
        return EvidenceInspection(
            file_name=file_name,
            availability=EvidenceAvailability.EMPTY,
            first_error="",
        )
    return EvidenceInspection(
        file_name=file_name,
        availability=EvidenceAvailability.PRESENT,
        first_error=first_line,
    )


def _artifact_label(diagnostic_artifact: str, target: str) -> str:
    cleaned = diagnostic_artifact.strip()
    if cleaned:
        return cleaned
    return f"target-run-{target}-recovery-diagnostics"


def _escape_annotation(text: str) -> str:
    return text.replace("%", "%25").replace("\r", "%0D").replace("\n", "%0A")


def _select_initiating_failure(
    checks_order: Sequence[str],
    results: Mapping[str, SummaryEntry],
) -> InitiatingCheckSelection | None:
    """Return the initiating failure check from ``summary.txt``.

    Prefers the first failed check whose detail does not begin with ``skipped:``
    so a downstream cascade (such as ``nextest_run=fail:skipped: ...``) never
    obscures the initiating check (such as ``toolchain_link`` or
    ``nextest_list_selected``).
    """
    first_skipped: InitiatingCheckSelection | None = None
    first_missing: InitiatingCheckSelection | None = None
    for name in checks_order:
        entry = results.get(name)
        if entry is None:
            if first_missing is None:
                first_missing = InitiatingCheckSelection(
                    check_name=name,
                    kind=RecoveryFailureKind.CHECK_NOT_RECORDED,
                    summary_detail="no result recorded (guest script exited early?)",
                )
            continue
        if not entry.passed:
            if not entry.detail.lower().startswith("skipped:"):
                return InitiatingCheckSelection(
                    check_name=name,
                    kind=RecoveryFailureKind.CHECK_FAILED,
                    summary_detail=entry.detail,
                )
            if first_skipped is None:
                first_skipped = InitiatingCheckSelection(
                    check_name=name,
                    kind=RecoveryFailureKind.CHECK_FAILED,
                    summary_detail=entry.detail,
                )
    if first_skipped is not None:
        return first_skipped
    return first_missing


def build_missing_summary_report(
    *,
    summary_path: Path,
    target: str,
    guest_exit_code: str,
    diagnostic_artifact: str,
    secrets: Sequence[str] = (),
) -> RecoveryFailureReport:
    """Build a failure report when the Recovery guest never wrote ``summary.txt``."""
    artifact = _artifact_label(diagnostic_artifact, target)
    detail = redact_evidence(
        f"{summary_path} is missing — the Recovery guest never wrote results "
        "(did the script even reach a shell? check the action's "
        "workdir/results/*.ppm screendumps).",
        secrets,
    )
    return RecoveryFailureReport(
        kind=RecoveryFailureKind.SUMMARY_MISSING,
        target=target,
        initiating_check="summary.txt",
        first_error=detail,
        guest_exit_code=guest_exit_code,
        diagnostic_artifact=artifact,
        evidence=EvidenceInspection(
            file_name="summary.txt",
            availability=EvidenceAvailability.MISSING,
            first_error="",
        ),
        recovery_guidance=(
            f"Download artifact '{artifact}' and inspect workdir/results/*.ppm "
            "screendumps and collected logs to verify Recovery guest boot."
        ),
        all_failures=(detail,),
    )


def _collect_summary_failures(
    *,
    checks_order: Sequence[str],
    results: Mapping[str, SummaryEntry],
    guest_exit_code: str,
    guest_step_outcome: GuestStepOutcome,
    secrets: Sequence[str],
) -> list[str]:
    failures: list[str] = []
    for name in checks_order:
        entry = results.get(name)
        if entry is None:
            failures.append(f"{name}: no result recorded (guest script exited early?)")
            continue
        if not entry.passed:
            clean_detail = redact_evidence(entry.detail, secrets)
            failures.append(f"{name}: {clean_detail}")
    if not is_zero_exit_code(guest_exit_code):
        failures.append(
            f"guest script exit code {guest_exit_code!r} != '0' "
            "(see the per-check results above for which check failed)"
        )
    if guest_step_outcome is GuestStepOutcome.FAILURE and not failures:
        failures.append(
            "Recovery guest step concluded failure with no recorded check failure"
        )
    return failures


def _report_for_selected_check(
    *,
    selected: InitiatingCheckSelection,
    collected_dir: Path,
    guest_exit_code: str,
    target: str,
    artifact: str,
    failures: tuple[str, ...],
    secrets: Sequence[str],
) -> RecoveryFailureReport:
    spec = _CHECK_SPECS.get(selected.check_name)
    evidence = (
        inspect_evidence_file(collected_dir, spec.evidence_file, secrets=secrets)
        if spec is not None
        else None
    )
    clean_detail = redact_evidence(selected.summary_detail, secrets)
    if (
        evidence is not None
        and evidence.availability is EvidenceAvailability.PRESENT
        and evidence.first_error
    ):
        first_error = evidence.first_error
    else:
        first_error = first_non_empty_line(clean_detail) or clean_detail
    if spec is not None:
        recovery = f"{spec.recovery_hint} Artifact: {artifact}."
    else:
        recovery = (
            f"Download artifact '{artifact}' and inspect summary.txt and "
            f"collected diagnostics for failing check '{selected.check_name}'."
        )
    return RecoveryFailureReport(
        kind=selected.kind,
        target=target,
        initiating_check=selected.check_name,
        first_error=redact_evidence(first_error, secrets),
        guest_exit_code=guest_exit_code,
        diagnostic_artifact=artifact,
        evidence=evidence,
        recovery_guidance=redact_evidence(recovery, secrets),
        all_failures=failures,
    )


def build_recovery_failure_report(
    *,
    collected_dir: Path,
    checks_order: Sequence[str],
    results: Mapping[str, SummaryEntry],
    guest_exit_code: str,
    guest_step_outcome: GuestStepOutcome,
    target: str,
    diagnostic_artifact: str,
    secrets: Sequence[str] = (),
) -> RecoveryFailureReport | None:
    """Inspect parsed summary + collected files; return None when all passed."""
    failures = _collect_summary_failures(
        checks_order=checks_order,
        results=results,
        guest_exit_code=guest_exit_code,
        guest_step_outcome=guest_step_outcome,
        secrets=secrets,
    )
    if not failures:
        return None

    artifact = _artifact_label(diagnostic_artifact, target)
    selected = _select_initiating_failure(checks_order, results)
    if selected is not None:
        return _report_for_selected_check(
            selected=selected,
            collected_dir=collected_dir,
            guest_exit_code=guest_exit_code,
            target=target,
            artifact=artifact,
            failures=tuple(failures),
            secrets=secrets,
        )

    evidence = inspect_evidence_file(collected_dir, "summary.txt", secrets=secrets)
    if not is_zero_exit_code(guest_exit_code):
        check_name = "guest_exit_code"
        kind = RecoveryFailureKind.GUEST_EXIT_NONZERO
        first_error = f"guest script exit code {guest_exit_code!r} != '0'"
        recovery = (
            f"Download artifact '{artifact}' and inspect summary.txt and "
            "nextest-run.log for the non-zero guest exit."
        )
    else:
        check_name = "guest_step"
        kind = RecoveryFailureKind.GUEST_STEP_FAILED
        first_error = "Recovery guest step failed before recording check failures"
        recovery = (
            f"Download artifact '{artifact}' and inspect workdir/results/*.ppm "
            "and summary.txt for guest boot or timeout diagnostics."
        )

    return RecoveryFailureReport(
        kind=kind,
        target=target,
        initiating_check=check_name,
        first_error=redact_evidence(first_error, secrets),
        guest_exit_code=guest_exit_code,
        diagnostic_artifact=artifact,
        evidence=evidence,
        recovery_guidance=redact_evidence(recovery, secrets),
        all_failures=tuple(failures),
    )


def build_replay_artifact_failure_report(
    *,
    target: str,
    failures: Sequence[str],
    diagnostic_artifact: str,
    secrets: Sequence[str] = (),
) -> RecoveryFailureReport:
    """Build a failure report for post-collection ownership/coverage checks."""
    artifact = _artifact_label(diagnostic_artifact, target)
    clean_failures = tuple(redact_evidence(item, secrets) for item in failures)
    first_error = (
        first_non_empty_line(clean_failures[0])
        if clean_failures
        else "replay artifact verification failed"
    )
    return RecoveryFailureReport(
        kind=RecoveryFailureKind.REPLAY_ARTIFACT_INVALID,
        target=target,
        initiating_check="replay_artifacts",
        first_error=first_error,
        guest_exit_code="0",
        diagnostic_artifact=artifact,
        evidence=None,
        recovery_guidance=(
            f"Download artifact '{artifact}' and inspect all-list.json, list.json, "
            "list.stderr, and junit.xml against ci/target-run-ownership.json."
        ),
        all_failures=clean_failures,
    )


def _evidence_clause(evidence: EvidenceInspection | None) -> str:
    if evidence is None:
        return "summary.txt"
    match evidence.availability:
        case EvidenceAvailability.PRESENT:
            return evidence.file_name
        case EvidenceAvailability.EMPTY:
            return f"{evidence.file_name} (empty in collected dir)"
        case EvidenceAvailability.MISSING:
            return f"{evidence.file_name} (missing from collected dir)"


def format_github_error_annotation(report: RecoveryFailureReport) -> str:
    """Format one GitHub Actions ``::error`` annotation line."""
    title = _escape_annotation(
        f"macOS Recovery ({report.target}) failed at {report.initiating_check}"
    )
    body = _escape_annotation(
        f"target={report.target} | check={report.initiating_check} | "
        f"classification={_wire(report.kind)} | "
        f"guest_exit_code={report.guest_exit_code!r} | "
        f"first_error={report.first_error} | "
        f"evidence={_evidence_clause(report.evidence)} | "
        f"artifact={report.diagnostic_artifact} | "
        f"recovery={report.recovery_guidance}"
    )
    return f"::error title={title}::{body}"


def format_failure_message(report: RecoveryFailureReport) -> str:
    """Format the full stderr/SystemExit diagnostic preserving contract strings."""
    if report.kind is RecoveryFailureKind.SUMMARY_MISSING:
        return (
            f"ERROR: {report.first_error}\n"
            f"  target: {report.target}\n"
            f"  artifact: {report.diagnostic_artifact}\n"
            f"  recovery: {report.recovery_guidance}"
        )
    heading = (
        "ERROR: macOS Recovery replay artifact verification failed:"
        if report.kind is RecoveryFailureKind.REPLAY_ARTIFACT_INVALID
        else "ERROR: macOS Recovery target-run smoke failed:"
    )
    joined = "\n  - ".join(report.all_failures)
    return (
        f"{heading}\n"
        f"  target: {report.target}\n"
        f"  initiating_check: {report.initiating_check}\n"
        f"  first_error: {report.first_error}\n"
        f"  evidence: {_evidence_clause(report.evidence)}\n"
        f"  artifact: {report.diagnostic_artifact}\n"
        f"  recovery: {report.recovery_guidance}\n"
        f"  - {joined}"
    )


def emit_failure_annotation(
    report: RecoveryFailureReport,
    *,
    stream: TextIO | None = None,
) -> None:
    """Write the GitHub Actions error annotation line to stderr (or ``stream``)."""
    target_stream = sys.stderr if stream is None else stream
    print(format_github_error_annotation(report), file=target_stream, flush=True)


def append_failure_summary(
    summary_path: Path | None, report: RecoveryFailureReport
) -> None:
    """Append a concise Markdown diagnostic section to ``GITHUB_STEP_SUMMARY``."""
    if summary_path is None:
        return
    try:
        lines = [
            f"### macOS Recovery failure (`{report.target}`)",
            "",
            f"- **Initiating check:** `{report.initiating_check}` (`{_wire(report.kind)}`)",
            f"- **Guest exit code:** `{report.guest_exit_code}`",
            f"- **First error:** `{report.first_error}`",
            f"- **Evidence file:** `{_evidence_clause(report.evidence)}`",
            f"- **Diagnostic artifact:** `{report.diagnostic_artifact}`",
            f"- **Recovery:** {report.recovery_guidance}",
            "",
        ]
        with summary_path.open("a", encoding="utf-8") as handle:
            handle.write("\n".join(lines))
    except OSError:
        return
