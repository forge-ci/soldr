#!/usr/bin/env python3
"""Build soldr's source wheel with the installed multicall shims first on PATH.

This is the Windows PEP 517 boundary from soldr#1632.  The wheel under test is
installed into an isolated environment, its versioned shims are materialized,
and pip builds this checkout without a CARGO override.  Pip output is inherited
unchanged so environmental warnings remain visibly separate from the command's
exit status and the final wheel-tag assertion.

soldr#5450: before the private temporary directory is torn down, selected
daemon and broker logs are rescued into ``--log-dir`` (bounded and redacted,
never the full compiler cache), and any failure or timeout emits a structured
diagnostic naming the first error, target, artifact, and actionable recovery
without ever letting cleanup replace the primary error.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import argparse
import asyncio
import glob
import json
import os
import re
import shutil
import subprocess
import sys
import sysconfig
import tempfile
from collections.abc import Callable, Mapping, Sequence
from dataclasses import asdict, dataclass
from enum import Enum
from pathlib import Path
from types import MappingProxyType
from typing import Protocol, TextIO, cast

_REPO_ROOT = Path(__file__).resolve().parents[2]
for _p in (_REPO_ROOT / "src", _REPO_ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))  # pyright: ignore[reportSysPathMutation]
from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncSoldrClient,
    AsyncSoldrError,
    AsyncSoldrOptions,
    SoldrBrokerAction,
    SoldrDaemonAction,
    SoldrShimsJsonRequest,
    StdioMode,
    parse_soldr_shims_json,
)

import soldr._env as _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position

DEFAULT_TARGET = "x86_64-pc-windows-msvc"


@dataclass(frozen=True)
class RescueLimits:
    max_file_bytes: int = 256 * 1024
    max_total_bytes: int = 2 * 1024 * 1024


RESCUE = RescueLimits()


@dataclass(frozen=True)
class ErrorLimits:
    max_stderr_excerpt_chars: int = 16_000
    max_first_error_chars: int = 320


ERRORS = ErrorLimits()


_WANTED_LOG_SUFFIXES: frozenset[str] = frozenset({".log", ".jsonl", ".txt"})
_WANTED_LOG_NAMES: frozenset[str] = frozenset(
    {"compile-daemon-unavailable", "daemon.pid"}
)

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


class SmokeFailureKind(Enum):
    """Typed classification of a Windows source-wheel shim smoke failure."""

    TIMEOUT = "timeout"
    COMMAND_FAILED = "command-failed"
    OUTPUT_VALIDATION = "output-validation"
    PRECONDITION = "precondition"


class RescueStatus(Enum):
    """Outcome of rescuing bounded, redacted daemon/broker logs."""

    SAVED = "saved"
    EMPTY = "empty"
    UNCONFIGURED = "unconfigured"
    FAILED = "failed"


class RescueSkipReason(Enum):
    """Why one candidate diagnostic log was not copied into the artifact."""

    TOTAL_CAP = "total-cap"
    READ_ERROR = "read-error"


class LogOrigin(Enum):
    """Source tree of a rescued diagnostic file."""

    CACHE = "cache"
    BROKER = "broker"


@dataclass(frozen=True)
class SmokeConfig:
    """Typed CLI configuration parsed eagerly at the boundary."""

    wheels: tuple[str, ...]
    source: Path
    timeout: int
    require_free_threaded: bool
    log_dir: Path | None
    artifact_name: str
    target: str
    max_file_bytes: int
    max_total_bytes: int
    github_summary: Path | None


@dataclass(frozen=True)
class RescuedLogFile:
    """Metadata and excerpt for one rescued, redacted diagnostic file."""

    origin: LogOrigin
    relative_path: str
    saved_path: Path
    written_bytes: int
    original_bytes: int
    truncated: bool
    first_error: str
    excerpt: str


@dataclass(frozen=True)
class SkippedLogFile:
    """One candidate log skipped during bounded rescue."""

    source_path: str
    skip_cause: RescueSkipReason
    detail: str


@dataclass(frozen=True)
class RescueReport:
    """Summary of one bounded, redacted diagnostic rescue pass."""

    rescue_state: RescueStatus
    log_dir: Path | None
    rescued_files: tuple[RescuedLogFile, ...]
    skipped_files: tuple[SkippedLogFile, ...]
    total_bytes: int
    error_detail: str


@dataclass(frozen=True)
class BoundedLogContent:
    """Bounded, redacted text read from a single diagnostic log file."""

    text: str
    original_bytes: int
    truncated: bool


@dataclass(frozen=True)
class RescueCandidate:
    """One selected log file eligible for pre-teardown rescue."""

    origin: LogOrigin
    source_path: Path
    relative_dest: Path


@dataclass(frozen=True)
class ManifestRescuedEntry:
    """Serialized manifest entry for one rescued log file."""

    origin: LogOrigin
    relative_path: str
    written_bytes: int
    original_bytes: int
    truncated: bool
    first_error: str


@dataclass(frozen=True)
class ManifestSkippedEntry:
    """Serialized manifest entry for one skipped candidate log."""

    source_path: str
    reason: RescueSkipReason
    detail: str


@dataclass(frozen=True)
class RescueManifest:
    """Typed JSON manifest written beside rescued source-wheel smoke logs."""

    schema_version: int
    issue: str
    status: RescueStatus
    total_bytes: int
    error: str
    rescued_files: tuple[ManifestRescuedEntry, ...]
    skipped_files: tuple[ManifestSkippedEntry, ...]


@dataclass(frozen=True)
class PrimaryFailureInfo:
    """Classified primary failure extracted from a raised exception."""

    classification: SmokeFailureKind
    detail: str
    exit_code: int | None
    timeout_seconds: float | None


@dataclass(frozen=True)
class SmokeFailureReport:
    """Structured diagnostic emitted on a source-wheel shim smoke failure."""

    classification: SmokeFailureKind
    target: str
    first_error: str
    exit_code: int | None
    timeout_seconds: float | None
    artifact_name: str
    rescue: RescueReport
    recovery_guidance: str


# stringly: edge
def _wire(member: Enum) -> str:
    return str(member.value)


# stringly: edge
def _is_windows_host() -> bool:
    return os.name == "nt"


def parse_args(argv: Sequence[str] | None = None) -> SmokeConfig:
    parser = argparse.ArgumentParser()
    parser.add_argument(
        "--wheel",
        nargs="+",
        required=True,
        help="Wheel path or glob. Exactly one wheel must match.",
    )
    parser.add_argument(
        "--source",
        type=Path,
        default=Path.cwd(),
        help="Source checkout passed to pip wheel.",
    )
    parser.add_argument(
        "--timeout",
        type=int,
        default=900,
        help="Timeout in seconds for the source-wheel build.",
    )
    parser.add_argument(
        "--require-free-threaded",
        action="store_true",
        help="Require a CPython build with Py_GIL_DISABLED=1.",
    )
    parser.add_argument(
        "--log-dir",
        type=Path,
        default=None,
        help="Directory to preserve bounded, redacted Soldr daemon/broker logs.",
    )
    parser.add_argument(
        "--artifact-name",
        default="",
        help="Diagnostic artifact name reported in failure annotations.",
    )
    parser.add_argument(
        "--target",
        default=DEFAULT_TARGET,
        help="Target triple reported in failure diagnostics.",
    )
    parser.add_argument(
        "--max-file-bytes",
        type=int,
        default=RESCUE.max_file_bytes,
        help="Maximum bytes preserved per rescued log file.",
    )
    parser.add_argument(
        "--max-total-bytes",
        type=int,
        default=RESCUE.max_total_bytes,
        help="Maximum total bytes preserved across all rescued logs.",
    )
    parser.add_argument(
        "--github-summary",
        type=Path,
        default=None,
        help="Optional GITHUB_STEP_SUMMARY path for failure diagnostics.",
    )
    parsed = parser.parse_args(argv)
    raw_wheels = cast(list[str], parsed.wheel)
    log_dir = cast(Path | None, parsed.log_dir)
    artifact = str(parsed.artifact_name).strip()
    if not artifact:
        artifact = (
            log_dir.name if log_dir is not None else "source-wheel-shim-soldr-logs"
        )
    github_summary = cast(Path | None, parsed.github_summary)
    if github_summary is None:
        env_summary = _env.get(EnvKey.GITHUB_STEP_SUMMARY, "").strip()
        if env_summary:
            github_summary = Path(env_summary)
    return SmokeConfig(
        wheels=tuple(raw_wheels),
        source=cast(Path, parsed.source),
        timeout=int(parsed.timeout),
        require_free_threaded=bool(parsed.require_free_threaded),
        log_dir=log_dir,
        artifact_name=artifact,
        target=str(parsed.target),
        max_file_bytes=max(256, int(parsed.max_file_bytes)),
        max_total_bytes=max(1024, int(parsed.max_total_bytes)),
        github_summary=github_summary,
    )


def resolve_wheel(patterns: Sequence[str]) -> Path:
    matches: list[Path] = []
    for pattern in patterns:
        expanded = [Path(item) for item in glob.glob(pattern)]
        matches.extend(expanded or [Path(pattern)])
    wheels = [
        path.resolve() for path in matches if path.is_file() and path.suffix == ".whl"
    ]
    if len(wheels) != 1:
        raise SystemExit(
            f"expected exactly one wheel under test, found {len(wheels)}: {wheels}"
        )
    return wheels[0]


def venv_bin(venv: Path, deps: SmokeDeps | None = None) -> Path:
    return venv / ("Scripts" if _resolve(deps).is_windows() else "bin")


def run(
    args: list[str],
    *,
    cwd: Path | None = None,
    env: dict[str, str] | None = None,
    timeout: int | None = None,
) -> None:
    print(f"+ {' '.join(args)}", flush=True)
    subprocess.run(args, cwd=cwd, env=_env.child_env(env), timeout=timeout, check=True)


def shims_path(soldr: Path, env: dict[str, str]) -> Path:
    client = AsyncSoldrClient(AsyncSoldrOptions(program=str(soldr)))
    res = asyncio.run(
        client.execute(
            SoldrShimsJsonRequest(deadline_secs=60.0), env=_env.child_env(env)
        )
    )
    info = parse_soldr_shims_json(res)
    if info.schema_version != 1 or info.path_entry is None:
        raise SystemExit(f"unexpected soldr shims schema: {info.raw_json}")
    path_entry = info.path_entry.resolve()
    print(f"soldr shims PATH entry: {path_entry}", flush=True)
    return path_entry


def same_path(left: Path, right: Path) -> bool:
    try:
        return left.samefile(right)
    except OSError:
        return os.path.normcase(str(left.resolve())) == os.path.normcase(
            str(right.resolve())
        )


def default_broker_spawn_log() -> Path:
    """Locate the detached broker spawn log in the user home directory."""
    return Path.home() / ".soldr" / "broker" / "broker-spawn.log"


def _which_on_path(name: str, search_path: str) -> str | None:
    return shutil.which(name, path=search_path)


class RunCommand(Protocol):
    def __call__(
        self,
        args: list[str],
        *,
        cwd: Path | None = None,
        env: dict[str, str] | None = None,
        timeout: int | None = None,
    ) -> None: ...


class ShimsPathResolver(Protocol):
    def __call__(self, soldr: Path, env: dict[str, str]) -> Path: ...


class SoldrStopClient(Protocol):
    """The two soldr calls that best-effort cleanup makes."""

    async def daemon(
        self,
        action: SoldrDaemonAction,
        *,
        env: Mapping[str, str] | None = None,
        stdio_mode: StdioMode = StdioMode.CAPTURE,
        deadline_secs: float = 60.0,
    ) -> object: ...

    async def broker(
        self,
        action: SoldrBrokerAction,
        *,
        env: Mapping[str, str] | None = None,
        stdio_mode: StdioMode = StdioMode.CAPTURE,
        deadline_secs: float = 60.0,
    ) -> object: ...


def _make_soldr_client(soldr: Path) -> AsyncSoldrClient:
    return AsyncSoldrClient(AsyncSoldrOptions(program=str(soldr)))


@dataclass(frozen=True)
class SmokeDeps:
    """What the smoke reads from the host or runs as a subprocess.

    Every field defaults to the real thing, so production callers pass nothing.
    A test passes a typed fake for the field it needs instead of patching this
    module's globals.
    """

    is_windows: Callable[[], bool] = _is_windows_host
    config_var: Callable[[str], object] = sysconfig.get_config_var
    run_command: RunCommand = run
    shims_path: ShimsPathResolver = shims_path
    find_on_path: Callable[[str, str], str | None] = _which_on_path
    default_broker_log: Callable[[], Path] = default_broker_spawn_log
    make_soldr_client: Callable[[Path], SoldrStopClient] = _make_soldr_client


def _resolve(deps: SmokeDeps | None) -> SmokeDeps:
    return SmokeDeps() if deps is None else deps


def live_secret_values() -> tuple[str, ...]:
    """Read known token env values via ``soldr._env`` for log redaction."""
    values: list[str] = []
    for key in _SECRET_ENV_KEYS:
        val = _env.get(key, "").strip()
        if val and val not in values:
            values.append(val)
    return tuple(values)


def redact_text(text: str, secrets: Sequence[str] = ()) -> str:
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


def first_non_empty_line(
    text: str, *, max_chars: int = ERRORS.max_first_error_chars
) -> str:
    """Return the first non-empty line collapsed to a bounded single line."""
    for raw_line in text.splitlines():
        stripped = raw_line.strip()
        if stripped:
            return " ".join(stripped.split())[:max_chars]
    return ""


def soldr_log_paths(cache_dir: Path) -> list[Path]:
    """Return only Soldr-owned diagnostics, excluding fetched tool payloads and caches.

    Reuses the selected-root whitelist from ``pep517_daemon_smoke.py`` so object
    caches, staged binaries, and tool payloads are never captured.
    """
    log_roots = (
        cache_dir / "cache" / "soldr-daemon",
        cache_dir / "cache" / "zccache" / "logs",
        cache_dir / "cache" / "zccache" / "daemon-state",
        cache_dir / "cache" / "zccache" / "history",
        cache_dir / "logs",
        cache_dir / "runtime" / "soldr-daemon",
    )
    candidates: list[Path] = [cache_dir / "daemon-spawn.log"]
    for root in log_roots:
        try:
            candidates.extend(root.rglob("*"))
        except OSError:
            continue

    seen: set[Path] = set()
    logs: list[Path] = []
    for path in candidates:
        try:
            resolved = path.resolve()
            if resolved in seen or not path.is_file():
                continue
            seen.add(resolved)
            if (
                path.suffix.lower() not in _WANTED_LOG_SUFFIXES
                and path.name not in _WANTED_LOG_NAMES
            ):
                continue
        except OSError:
            continue
        logs.append(path)
    return sorted(logs)


def read_bounded_redacted_text(
    source: Path,
    *,
    max_bytes: int,
    secrets: Sequence[str] = (),
) -> BoundedLogContent:
    """Read ``source`` bounded to ``max_bytes`` (head + tail) and redacted."""
    size = source.stat().st_size
    truncated = size > max_bytes
    with source.open("rb") as handle:
        if not truncated:
            raw_text = handle.read().decode("utf-8", errors="replace")
        else:
            head_bytes = max(64, max_bytes // 2)
            tail_bytes = max(64, max_bytes - head_bytes)
            omitted = max(0, size - head_bytes - tail_bytes)
            head = handle.read(head_bytes).decode("utf-8", errors="replace")
            handle.seek(max(0, size - tail_bytes))
            tail = handle.read(tail_bytes).decode("utf-8", errors="replace")
            raw_text = f"{head}\n... [truncated {omitted} bytes] ...\n{tail}"
    return BoundedLogContent(
        text=redact_text(raw_text, secrets),
        original_bytes=size,
        truncated=truncated,
    )


# stringly: edge
def _encode_manifest_value(value: object) -> str:
    if isinstance(value, Enum):
        return _wire(value)
    raise TypeError(f"unsupported manifest value: {type(value).__name__}")


# stringly: edge
def _write_rescue_manifest(log_dir: Path, report: RescueReport) -> None:
    manifest = RescueManifest(
        schema_version=1,
        issue="soldr#5450",
        status=report.rescue_state,
        total_bytes=report.total_bytes,
        error=report.error_detail,
        rescued_files=tuple(
            ManifestRescuedEntry(
                origin=item.origin,
                relative_path=item.relative_path,
                written_bytes=item.written_bytes,
                original_bytes=item.original_bytes,
                truncated=item.truncated,
                first_error=item.first_error,
            )
            for item in report.rescued_files
        ),
        skipped_files=tuple(
            ManifestSkippedEntry(
                source_path=item.source_path,
                reason=item.skip_cause,
                detail=item.detail,
            )
            for item in report.skipped_files
        ),
    )
    (log_dir / "manifest.json").write_text(
        json.dumps(
            asdict(manifest),
            indent=2,
            sort_keys=True,
            default=_encode_manifest_value,
        )
        + "\n",
        encoding="utf-8",
    )


def _collect_rescue_candidates(
    cache_dir: Path, broker_log: Path | None, deps: SmokeDeps | None = None
) -> list[RescueCandidate]:
    candidates: list[RescueCandidate] = []
    for path in soldr_log_paths(cache_dir):
        try:
            rel = path.relative_to(cache_dir)
        except ValueError:
            continue
        candidates.append(
            RescueCandidate(
                origin=LogOrigin.CACHE,
                source_path=path,
                relative_dest=Path("cache") / rel,
            )
        )
    resolved_broker = (
        _resolve(deps).default_broker_log() if broker_log is None else broker_log
    )
    try:
        if resolved_broker.is_file():
            candidates.append(
                RescueCandidate(
                    origin=LogOrigin.BROKER,
                    source_path=resolved_broker,
                    relative_dest=Path("broker") / resolved_broker.name,
                )
            )
    except OSError:
        pass
    return candidates


def _copy_one_candidate(
    candidate: RescueCandidate,
    *,
    log_dir: Path,
    per_file_cap: int,
    secrets: Sequence[str],
) -> RescuedLogFile | SkippedLogFile:
    try:
        content = read_bounded_redacted_text(
            candidate.source_path,
            max_bytes=per_file_cap,
            secrets=secrets,
        )
        destination = log_dir / candidate.relative_dest
        destination.parent.mkdir(parents=True, exist_ok=True)
        encoded = content.text.encode("utf-8")
        destination.write_bytes(encoded)
    except OSError as exc:
        return SkippedLogFile(
            source_path=str(candidate.source_path),
            skip_cause=RescueSkipReason.READ_ERROR,
            detail=redact_text(str(exc), secrets),
        )
    return RescuedLogFile(
        origin=candidate.origin,
        relative_path=candidate.relative_dest.as_posix(),
        saved_path=destination,
        written_bytes=len(encoded),
        original_bytes=content.original_bytes,
        truncated=content.truncated,
        first_error=first_non_empty_line(content.text),
        excerpt=content.text[: ERRORS.max_stderr_excerpt_chars],
    )


def rescue_soldr_logs(
    cache_dir: Path,
    log_dir: Path | None,
    *,
    broker_log: Path | None = None,
    max_file_bytes: int = RESCUE.max_file_bytes,
    max_total_bytes: int = RESCUE.max_total_bytes,
    secrets: Sequence[str] = (),
    deps: SmokeDeps | None = None,
) -> RescueReport:
    """Rescue bounded, redacted daemon/broker logs before temp-dir teardown.

    Never raises: any I/O failure is captured in ``RescueReport`` so cleanup
    can never replace the primary smoke failure.
    """
    if log_dir is None:
        return RescueReport(
            rescue_state=RescueStatus.UNCONFIGURED,
            log_dir=None,
            rescued_files=(),
            skipped_files=(),
            total_bytes=0,
            error_detail="",
        )

    try:
        log_dir.mkdir(parents=True, exist_ok=True)
    except OSError as exc:
        print(
            f"[source-wheel-smoke:logs] could not prepare log dir {log_dir}: {exc}",
            file=sys.stderr,
            flush=True,
        )
        return RescueReport(
            rescue_state=RescueStatus.FAILED,
            log_dir=log_dir,
            rescued_files=(),
            skipped_files=(),
            total_bytes=0,
            error_detail=redact_text(str(exc), secrets),
        )

    rescued: list[RescuedLogFile] = []
    skipped: list[SkippedLogFile] = []
    total_bytes = 0

    for candidate in _collect_rescue_candidates(cache_dir, broker_log, deps):
        if total_bytes >= max_total_bytes:
            skipped.append(
                SkippedLogFile(
                    source_path=str(candidate.source_path),
                    skip_cause=RescueSkipReason.TOTAL_CAP,
                    detail=f"total budget {max_total_bytes} bytes reached",
                )
            )
            continue
        outcome = _copy_one_candidate(
            candidate,
            log_dir=log_dir,
            per_file_cap=min(max_file_bytes, max_total_bytes - total_bytes),
            secrets=secrets,
        )
        if isinstance(outcome, SkippedLogFile):
            skipped.append(outcome)
        else:
            total_bytes += outcome.written_bytes
            rescued.append(outcome)

    state = RescueStatus.SAVED if rescued else RescueStatus.EMPTY
    report = RescueReport(
        rescue_state=state,
        log_dir=log_dir,
        rescued_files=tuple(rescued),
        skipped_files=tuple(skipped),
        total_bytes=total_bytes,
        error_detail="",
    )
    try:
        _write_rescue_manifest(log_dir, report)
    except OSError as exc:
        print(
            f"[source-wheel-smoke:logs] could not write rescue manifest: {exc}",
            file=sys.stderr,
            flush=True,
        )
    return report


def stop_soldr_daemon(
    soldr: Path, env: dict[str, str], deps: SmokeDeps | None = None
) -> None:
    try:
        client = _resolve(deps).make_soldr_client(soldr)
        asyncio.run(
            client.daemon(
                SoldrDaemonAction.STOP,
                env=_env.child_env(env),
                stdio_mode=StdioMode.INHERIT,
                deadline_secs=20.0,
            )
        )
    except (OSError, AsyncSoldrError) as exc:
        print(
            f"warning: best-effort `soldr daemon stop` failed: {exc}",
            file=sys.stderr,
            flush=True,
        )


def stop_soldr_broker(
    soldr: Path, env: dict[str, str], deps: SmokeDeps | None = None
) -> None:
    try:
        client = _resolve(deps).make_soldr_client(soldr)
        asyncio.run(
            client.broker(
                SoldrBrokerAction.STOP,
                env=_env.child_env(env),
                stdio_mode=StdioMode.INHERIT,
                deadline_secs=20.0,
            )
        )
    except (OSError, AsyncSoldrError) as exc:
        print(
            f"warning: best-effort `soldr broker stop` failed: {exc}",
            file=sys.stderr,
            flush=True,
        )


def _escape_annotation(text: str) -> str:
    return text.replace("%", "%25").replace("\r", "%0D").replace("\n", "%0A")


def _format_cmd(raw_cmd: object) -> str:
    if isinstance(raw_cmd, (list, tuple)):
        parts = cast(Sequence[object], raw_cmd)
        return " ".join(str(part) for part in parts)
    return str(raw_cmd)


def _primary_error_detail(
    error: BaseException,
    secrets: Sequence[str],
) -> PrimaryFailureInfo:
    if isinstance(error, subprocess.TimeoutExpired):
        detail = redact_text(
            f"source-wheel pip wheel timed out after {error.timeout}s: "
            f"{_format_cmd(error.cmd)}",
            secrets,
        )
        return PrimaryFailureInfo(
            classification=SmokeFailureKind.TIMEOUT,
            detail=detail,
            exit_code=None,
            timeout_seconds=float(error.timeout),
        )
    if isinstance(error, subprocess.CalledProcessError):
        detail = redact_text(
            f"source-wheel pip wheel exited {error.returncode}: "
            f"{_format_cmd(error.cmd)}",
            secrets,
        )
        return PrimaryFailureInfo(
            classification=SmokeFailureKind.COMMAND_FAILED,
            detail=detail,
            exit_code=int(error.returncode),
            timeout_seconds=None,
        )
    if isinstance(error, SystemExit):
        code = error.code if isinstance(error.code, int) else 1
        detail = redact_text(str(error), secrets) or f"exited {code}"
        return PrimaryFailureInfo(
            classification=SmokeFailureKind.OUTPUT_VALIDATION,
            detail=detail,
            exit_code=code,
            timeout_seconds=None,
        )
    return PrimaryFailureInfo(
        classification=SmokeFailureKind.PRECONDITION,
        detail=redact_text(str(error), secrets) or type(error).__name__,
        exit_code=None,
        timeout_seconds=None,
    )


def _select_first_error(fallback_detail: str, rescue: RescueReport) -> str:
    for item in rescue.rescued_files:
        if item.origin is LogOrigin.CACHE and item.first_error:
            return item.first_error
    for item in rescue.rescued_files:
        if item.first_error:
            return item.first_error
    return first_non_empty_line(fallback_detail) or fallback_detail


def build_failure_report(
    error: BaseException,
    *,
    config: SmokeConfig,
    rescue: RescueReport,
    secrets: Sequence[str] = (),
) -> SmokeFailureReport:
    """Build a typed diagnostic report combining the primary error and rescued logs."""
    primary = _primary_error_detail(error, secrets)
    first_error = _select_first_error(primary.detail, rescue)
    match rescue.rescue_state:
        case RescueStatus.SAVED:
            recovery = (
                f"Download artifact '{config.artifact_name}' and inspect the rescued "
                "daemon/broker logs (cache/ and broker/) to diagnose why the "
                f"{config.target} source-wheel shim build failed."
            )
        case RescueStatus.EMPTY:
            recovery = (
                f"No daemon or broker logs were present before teardown (artifact "
                f"'{config.artifact_name}' contains manifest.json only). Inspect "
                "pip wheel output above and verify shim resolution / daemon startup."
            )
        case RescueStatus.UNCONFIGURED:
            recovery = (
                "Re-run source_wheel_shim_smoke.py with --log-dir to capture "
                "private daemon and broker logs before temporary-directory teardown."
            )
        case RescueStatus.FAILED:
            recovery = (
                f"Log rescue into '{config.artifact_name}' failed "
                f"({rescue.error_detail}); inspect pip wheel output above and "
                "runner temp permissions."
            )
    return SmokeFailureReport(
        classification=primary.classification,
        target=config.target,
        first_error=redact_text(first_error, secrets),
        exit_code=primary.exit_code,
        timeout_seconds=primary.timeout_seconds,
        artifact_name=config.artifact_name,
        rescue=rescue,
        recovery_guidance=redact_text(recovery, secrets),
    )


def emit_failure_diagnostics(
    report: SmokeFailureReport,
    *,
    primary_detail: str,
    stream: TextIO | None = None,
    github_summary: Path | None = None,
) -> None:
    """Emit GitHub Actions annotation, stderr summary, and bounded log excerpts."""
    out = sys.stderr if stream is None else stream
    title = _escape_annotation(
        f"Windows source-wheel shim smoke ({report.target}) {_wire(report.classification)}"
    )
    saved_names = (
        ", ".join(item.relative_path for item in report.rescue.rescued_files)
        if report.rescue.rescued_files
        else f"none ({_wire(report.rescue.rescue_state)})"
    )
    body = _escape_annotation(
        f"target={report.target} | classification={_wire(report.classification)} | "
        f"primary={primary_detail} | first_error={report.first_error} | "
        f"artifact={report.artifact_name} | saved_logs={saved_names} | "
        f"Recovery: {report.recovery_guidance}"
    )
    print(f"::error title={title}::{body}", file=out, flush=True)
    print(
        f"[source-wheel-smoke:failure] {primary_detail}. "
        f"first_error={report.first_error} "
        f"target={report.target} "
        f"artifact={report.artifact_name} "
        f"rescue={_wire(report.rescue.rescue_state)} "
        f"Recovery: {report.recovery_guidance}",
        file=out,
        flush=True,
    )
    for item in report.rescue.rescued_files:
        marker = (
            "[source-wheel-smoke:daemon-log]"
            if item.origin is LogOrigin.CACHE
            else "[source-wheel-smoke:broker-log]"
        )
        print(
            f"{marker} {item.relative_path} ({item.original_bytes} bytes, "
            f"saved {item.written_bytes} bytes)",
            file=out,
            flush=True,
        )
        print(item.excerpt, file=out, flush=True)

    if github_summary is not None:
        try:
            with github_summary.open("a", encoding="utf-8") as handle:
                handle.write(
                    "\n".join(
                        [
                            f"### Windows source-wheel shim smoke failure (`{report.target}`)",
                            "",
                            f"- **Classification:** `{_wire(report.classification)}`",
                            f"- **Primary error:** `{primary_detail}`",
                            f"- **First log error:** `{report.first_error}`",
                            f"- **Diagnostic artifact:** `{report.artifact_name}` (`{saved_names}`)",
                            f"- **Recovery:** {report.recovery_guidance}",
                            "",
                        ]
                    )
                )
        except OSError:
            pass


_OUTER_SOLDR_ENV_KEYS: tuple[EnvKey, ...] = (
    EnvKey.RUSTC_WRAPPER,
    EnvKey.RUSTC_WORKSPACE_WRAPPER,
    EnvKey.SOLDR_BROKER_SERVICE,
    EnvKey.SOLDR_INTERNAL_DAEMON_EXE,
    EnvKey.SOLDR_FORGE_NODE_CACHE_DIR,
    EnvKey.SOLDR_MANAGED_ZCCACHE_CACHE_DIR,
)


def isolated_cache_env(
    cache_dir: Path,
    base: Mapping[str, str] | None = None,
) -> MappingProxyType[str, str]:
    """Isolate SOLDR_CACHE_DIR + ZCCACHE_CACHE_DIR and scrub outer wrapper/daemon env."""
    return MappingProxyType(
        _env.child_env(
            base,
            values={
                EnvKey.SOLDR_CACHE_DIR: str(cache_dir),
                EnvKey.ZCCACHE_CACHE_DIR: str(cache_dir / "cache" / "zccache"),
            },
            remove=_OUTER_SOLDR_ENV_KEYS,
        )
    )


def main(argv: Sequence[str] | None = None, *, deps: SmokeDeps | None = None) -> int:
    host = _resolve(deps)
    config = parse_args(argv)
    if not host.is_windows():
        raise SystemExit("source-wheel shim smoke is a Windows-only acceptance gate")

    gil_disabled = host.config_var("Py_GIL_DISABLED")
    print(f"interpreter: {sys.executable}", flush=True)
    print(f"version: {sys.version}", flush=True)
    print(f"Py_GIL_DISABLED={gil_disabled!r}", flush=True)
    if config.require_free_threaded and gil_disabled != 1:
        raise SystemExit("expected a free-threaded CPython build (Py_GIL_DISABLED=1)")

    wheel = resolve_wheel(config.wheels)
    source = config.source.resolve()
    if not (source / "pyproject.toml").is_file():
        raise SystemExit(f"source checkout has no pyproject.toml: {source}")

    secrets = live_secret_values()
    with tempfile.TemporaryDirectory(
        prefix="soldr-source-wheel-shims-",
        ignore_cleanup_errors=True,
    ) as tmp_str:
        tmp = Path(tmp_str)
        venv = tmp / "venv"
        wheelhouse = tmp / "wheelhouse"
        cache_dir = tmp / "soldr-cache"
        wheelhouse.mkdir()

        host.run_command([sys.executable, "-m", "venv", str(venv)])
        python = venv_bin(venv, host) / "python.exe"
        host.run_command([str(python), "-m", "pip", "install", "--upgrade", "pip"])
        host.run_command([str(python), "-m", "pip", "install", "--no-deps", str(wheel)])

        soldr = venv_bin(venv, host) / "soldr.exe"
        env = _env.child_env(isolated_cache_env(cache_dir))
        rescued = False
        try:
            path_entry = host.shims_path(soldr, env)
            cargo_shim = path_entry / "cargo.exe"
            if not cargo_shim.is_file():
                raise SystemExit(f"soldr shims did not materialize {cargo_shim}")

            env["PATH"] = os.pathsep.join(
                [str(path_entry), str(venv_bin(venv, host)), env.get("PATH", "")]
            )
            env.pop("CARGO", None)
            # soldr#3123: the wheel under test was just built with
            # `maturin build --profile ci-release` into <source>/target. The
            # backend otherwise pins a fresh per-project target dir keyed on
            # SOLDR_CACHE_DIR (which is a temp dir here) and defaults to the dev
            # profile, so this smoke re-compiled the whole graph (~5.5 min) to
            # test a PATH/shim contract that does not depend on the profile.
            # A caller-provided CARGO_TARGET_DIR always wins in src/soldr/__init__.py.
            env["CARGO_TARGET_DIR"] = str(source.resolve() / "target")
            env["SOLDR_PEP517_PROFILE"] = "ci-release"
            resolved_cargo = host.find_on_path("cargo", env["PATH"])
            if resolved_cargo is None or not same_path(
                Path(resolved_cargo), cargo_shim
            ):
                raise SystemExit(
                    f"cargo did not resolve to the installed soldr shim: "
                    f"expected {cargo_shim}, got {resolved_cargo}"
                )
            print(f"cargo resolves to: {resolved_cargo}", flush=True)
            print("CARGO is unset", flush=True)

            host.run_command(
                [
                    str(python),
                    "-m",
                    "pip",
                    "wheel",
                    str(source),
                    "--no-deps",
                    # Exercise the wheel under test as the backend. Build
                    # isolation would install pyproject.toml's last-published
                    # bootstrap Soldr, whose rustc shim cannot share the newer
                    # wheel's package-version-gated broker during a release PR.
                    "--no-build-isolation",
                    "--no-cache-dir",
                    "--verbose",
                    "--wheel-dir",
                    str(wheelhouse),
                ],
                env=_env.child_env(env),
                timeout=config.timeout,
            )
            built = sorted(wheelhouse.glob("soldr-*-py3-none-win_amd64.whl"))
            all_wheels = sorted(wheelhouse.glob("*.whl"))
            if len(built) != 1 or all_wheels != built:
                raise SystemExit(
                    f"expected exactly one soldr-*-py3-none-win_amd64.whl, found {all_wheels}"
                )
        except (
            subprocess.CalledProcessError,
            subprocess.TimeoutExpired,
            OSError,
            SystemExit,
        ) as exc:
            stop_soldr_daemon(soldr, env, host)
            stop_soldr_broker(soldr, env, host)
            rescue_report = rescue_soldr_logs(
                cache_dir,
                config.log_dir,
                max_file_bytes=config.max_file_bytes,
                max_total_bytes=config.max_total_bytes,
                secrets=secrets,
                deps=host,
            )
            rescued = True
            primary_info = _primary_error_detail(exc, secrets)
            failure_report = build_failure_report(
                exc,
                config=config,
                rescue=rescue_report,
                secrets=secrets,
            )
            emit_failure_diagnostics(
                failure_report,
                primary_detail=primary_info.detail,
                github_summary=config.github_summary,
            )
            raise
        else:
            stop_soldr_daemon(soldr, env, host)
            stop_soldr_broker(soldr, env, host)
            print(f"source-wheel shim smoke built {built[0].name}", flush=True)
        finally:
            if not rescued:
                rescue_soldr_logs(
                    cache_dir,
                    config.log_dir,
                    max_file_bytes=config.max_file_bytes,
                    max_total_bytes=config.max_total_bytes,
                    secrets=secrets,
                    deps=host,
                )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
