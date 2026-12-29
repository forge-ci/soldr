"""Bounded file-backed process transport and secret redaction for typed tools (#5513).

All child process invocations route through ``soldr._process.run_captured`` so
stdout and stderr are captured in regular temporary files, never pipes (PY-003).
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import re
import subprocess
import sys
from collections.abc import Callable, Sequence
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import Any

_SRC = Path(__file__).resolve().parents[2] / "src"
if str(_SRC) not in sys.path:
    sys.path.insert(0, str(_SRC))

from soldr._process import (  # noqa: E402  # pylint: disable=wrong-import-position
    run_captured,
)

from ._path_utils import format_git_safe_directory_path  # noqa: E402

DEFAULT_ERROR_EXCERPT_CHARS = 500

_SENSITIVE_PATTERNS: tuple[re.Pattern[str], ...] = (
    re.compile(r"\bgithub_pat_[A-Za-z0-9_]{8,}\b"),
    re.compile(r"\bgh[pousr]_[A-Za-z0-9_]{8,}\b"),
    re.compile(
        r"\bauthorization\s*[:=]\s*(?:(?:Bearer|Basic|Token)\s+)?['\"]?[^\s,'\";}]{4,}['\"]?",
        re.IGNORECASE,
    ),
    re.compile(r"\bBearer\s+[A-Za-z0-9._~+/=-]{8,}", re.IGNORECASE),
    re.compile(r"\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\b"),
    re.compile(
        r"\b(?:token|secret|password|private_key|api_key|access_key|id_token)"
        r"\s*[:=]\s*['\"]?[^\s,'\";}]{4,}['\"]?",
        re.IGNORECASE,
    ),
)


class ToolId(Enum):
    """Canonical registered tool identifiers for Python CI adapters."""

    GIT = "git"
    GH = "gh"
    RELEASE_PROBE = "release-probe"


@dataclass(frozen=True)
class InvocationPlan:
    """Pure rendered command invocation produced exclusively by a tool manifest."""

    tool: ToolId
    operation: str
    argv: tuple[str, ...]
    cwd: Path | None = None
    timeout: float | None = None
    binary_stdout: bool = False
    stdin_data: bytes | str | None = None
    deferred_trust_root: Path | None = None
    trust_arg_index: int | None = None


@dataclass(frozen=True)
class ProcessOutput:
    """Bounded captured outcome of executing one ``InvocationPlan``."""

    returncode: int
    stdout: str
    stderr: str
    stdout_bytes: bytes = b""
    timed_out: bool = False
    missing_executable: bool = False


CommandTransport = Callable[[InvocationPlan], ProcessOutput]


def redact_sensitive(
    text: str,
    extra_secrets: Sequence[str] = (),
    *,
    max_chars: int = DEFAULT_ERROR_EXCERPT_CHARS,
) -> str:
    """Strip tokens, authorization headers, and explicit secrets; bound length."""
    cleaned = text
    for secret in extra_secrets:
        if secret:
            cleaned = cleaned.replace(secret, "[REDACTED]")
    for pattern in _SENSITIVE_PATTERNS:
        cleaned = pattern.sub("[REDACTED]", cleaned)
    collapsed = " ".join(cleaned.split())
    if len(collapsed) > max_chars:
        return collapsed[:max_chars].rstrip() + "... (truncated)"
    return collapsed


def _coerce_text(raw: bytes | str | None) -> str:
    if raw is None:
        return ""
    if isinstance(raw, bytes):
        return raw.decode("utf-8", errors="replace")
    return raw


def _coerce_bytes(raw: bytes | str | None) -> bytes:
    if raw is None:
        return b""
    if isinstance(raw, bytes):
        return raw
    return raw.encode("utf-8", errors="replace")


def _resolve_plan_argv(plan: InvocationPlan) -> list[str]:
    argv = list(plan.argv)
    if plan.deferred_trust_root is not None and plan.trust_arg_index is not None:
        resolved = format_git_safe_directory_path(plan.deferred_trust_root.resolve())
        argv[plan.trust_arg_index] = f"safe.directory={resolved}"
    return argv


def default_transport(plan: InvocationPlan) -> ProcessOutput:
    """Execute ``plan`` with temporary-file capture via ``soldr._process`` (PY-003)."""
    resolved_argv = _resolve_plan_argv(plan)
    try:
        if plan.binary_stdout:
            stdin_bytes = (
                plan.stdin_data.encode("utf-8")
                if isinstance(plan.stdin_data, str)
                else plan.stdin_data
            )
            proc_bytes = run_captured(
                resolved_argv,
                cwd=plan.cwd,
                capture_stdout=True,
                capture_stderr=True,
                text=False,
                timeout=plan.timeout,
                input=stdin_bytes,
                stdin=subprocess.DEVNULL if stdin_bytes is None else None,
                check=False,
            )
            raw_out = _coerce_bytes(proc_bytes.stdout)
            return ProcessOutput(
                returncode=proc_bytes.returncode,
                stdout=raw_out.decode("utf-8", errors="replace"),
                stderr=_coerce_text(proc_bytes.stderr),
                stdout_bytes=raw_out,
            )
        stdin_str = (
            plan.stdin_data.decode("utf-8", errors="replace")
            if isinstance(plan.stdin_data, bytes)
            else plan.stdin_data
        )
        proc_text = run_captured(
            resolved_argv,
            cwd=plan.cwd,
            capture_stdout=True,
            capture_stderr=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=plan.timeout,
            input=stdin_str,
            stdin=subprocess.DEVNULL if stdin_str is None else None,
            check=False,
        )
        text_out = _coerce_text(proc_text.stdout)
        return ProcessOutput(
            returncode=proc_text.returncode,
            stdout=text_out,
            stderr=_coerce_text(proc_text.stderr),
            stdout_bytes=text_out.encode("utf-8"),
        )
    except FileNotFoundError:
        return ProcessOutput(
            returncode=127,
            stdout="",
            stderr=f"{plan.argv[0]}: executable not found",
            missing_executable=True,
        )
    except subprocess.TimeoutExpired as exc:
        return ProcessOutput(
            returncode=124,
            stdout=_coerce_text(exc.output),
            stderr=_coerce_text(exc.stderr) or f"timed out after {plan.timeout}s",
            stdout_bytes=_coerce_bytes(exc.output),
            timed_out=True,
        )


def from_completed_process_runner(
    runner: Callable[[Sequence[str]], subprocess.CompletedProcess[Any]],
) -> CommandTransport:
    """Adapt a legacy ``(argv) -> CompletedProcess`` callback into a ``CommandTransport``."""

    def _transport(plan: InvocationPlan) -> ProcessOutput:
        try:
            proc = runner(list(plan.argv))
        except FileNotFoundError:
            return ProcessOutput(
                returncode=127,
                stdout="",
                stderr=f"{plan.argv[0]}: executable not found",
                missing_executable=True,
            )
        except subprocess.TimeoutExpired as exc:
            return ProcessOutput(
                returncode=124,
                stdout=_coerce_text(exc.output),
                stderr=_coerce_text(exc.stderr) or "command timed out",
                stdout_bytes=_coerce_bytes(exc.output),
                timed_out=True,
            )
        raw_out: object = proc.stdout
        raw_err: object = proc.stderr
        out_str = _coerce_text(raw_out if isinstance(raw_out, (bytes, str)) else None)
        out_bytes = _coerce_bytes(
            raw_out if isinstance(raw_out, (bytes, str)) else None
        )
        err_str = _coerce_text(raw_err if isinstance(raw_err, (bytes, str)) else None)
        return ProcessOutput(
            returncode=proc.returncode,
            stdout=out_str,
            stderr=err_str,
            stdout_bytes=out_bytes,
        )

    return _transport


def from_timed_runner(
    runner: Callable[[Sequence[str], float], Any],
    *,
    default_timeout: float = 30.0,
) -> CommandTransport:
    """Adapt a ``(argv, timeout) -> CommandOutput`` callback into a ``CommandTransport``."""

    def _transport(plan: InvocationPlan) -> ProcessOutput:
        timeout = plan.timeout if plan.timeout is not None else default_timeout
        try:
            res = runner(list(plan.argv), timeout)
        except FileNotFoundError:
            return ProcessOutput(
                returncode=127,
                stdout="",
                stderr=f"{plan.argv[0]}: executable not found",
                missing_executable=True,
            )
        except subprocess.TimeoutExpired as exc:
            return ProcessOutput(
                returncode=124,
                stdout=_coerce_text(exc.output),
                stderr=_coerce_text(exc.stderr) or f"timed out after {timeout}s",
                stdout_bytes=_coerce_bytes(exc.output),
                timed_out=True,
            )
        out_str = str(getattr(res, "stdout", "") or "")
        err_str = str(getattr(res, "stderr", "") or "")
        rc = int(getattr(res, "returncode", 1))
        return ProcessOutput(
            returncode=rc,
            stdout=out_str,
            stderr=err_str,
            stdout_bytes=out_str.encode("utf-8"),
        )

    return _transport
