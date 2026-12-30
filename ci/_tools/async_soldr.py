"""Awaitable typed client for `soldr` CLI commands in CI & scripts (soldr#5727).

Executes every rendered ``AsyncInvocationPlan`` through
``ci._tools._async_transport``. Zero raw ``soldr`` argv assembly lives outside
``async_soldr_manifest.py``.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import json
from collections.abc import Mapping
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import assert_never, cast

import soldr._env as _env
from soldr._env import EnvMap

from ._async_transport import (
    AsyncCommandOutcome,
    AsyncCommandStream,
    AsyncCommandTransport,
    AsyncStreamTransport,
    PartialOutputStatus,
    StdioMode,
    TerminationReason,
    default_async_stream_transport,
    default_async_transport,
    redact_sensitive,
)
from .async_soldr_manifest import AsyncSoldrManifest
from .async_soldr_types import (
    AsyncSoldrOptions,
    SoldrArchiveExtractRequest,
    SoldrArchivePackRequest,
    SoldrBrokerAction,
    SoldrBrokerActionRequest,
    SoldrBuildRequest,
    SoldrCacheAction,
    SoldrCacheActionRequest,
    SoldrCargoRequest,
    SoldrCargoSubcommand,
    SoldrCliRequest,
    SoldrDaemonAction,
    SoldrDaemonActionRequest,
    SoldrDylintPrepareRequest,
    SoldrDylintRunRequest,
    SoldrEnvJsonRequest,
    SoldrGcMaintainJsonRequest,
    SoldrLintAttestPlanRequest,
    SoldrLogsPathsJsonRequest,
    SoldrPrepareRequest,
    SoldrRustcVerboseVersionRequest,
    SoldrRustupComponentAddRequest,
    SoldrRustupRunCargoRequest,
    SoldrRustupTargetAddRequest,
    SoldrRustupToolchainInstallRequest,
    SoldrRustupToolchainUninstallRequest,
    SoldrRustupWhichRequest,
    SoldrSessionEndJsonRequest,
    SoldrShimsJsonRequest,
    SoldrToolchainDoctorJsonRequest,
    SoldrToolchainLinkRequest,
    SoldrVersionJsonRequest,
    SoldrVersionRequest,
    SoldrWheelRequest,
    SoldrZccacheVersionRequest,
)


class AsyncSoldrErrorKind(Enum):
    """Typed failure classification for async ``soldr`` operations."""

    UNAVAILABLE = "unavailable"
    TIMEOUT = "timeout"
    CANCELLED = "cancelled"
    OUTPUT_LIMIT = "output-limit"
    EXIT_ERROR = "exit-error"
    MALFORMED_OUTPUT = "malformed-output"


# pyrighter: edge
def _error_kind_wire(kind: AsyncSoldrErrorKind) -> str:
    return kind.value


class AsyncSoldrError(Exception):
    """Structured, redacted error raised by ``AsyncSoldrClient``."""

    def __init__(
        self,
        kind: AsyncSoldrErrorKind,
        operation: str,
        detail: str,
        *,
        returncode: int | None = None,
        partial: PartialOutputStatus | None = None,
    ) -> None:
        self.kind = kind
        self.operation = operation
        self.returncode = returncode
        self.partial = partial
        self.detail = redact_sensitive(detail)
        super().__init__(
            f"soldr {operation} failed ({_error_kind_wire(self.kind)}: {self.detail})"
        )


@dataclass(frozen=True)
class SoldrCommandResult:
    """Typed result of one ``soldr`` invocation."""

    returncode: int
    stdout: str
    stderr: str
    partial: PartialOutputStatus
    elapsed_secs: float = 0.0

    @property
    def ok(self) -> bool:
        return self.returncode == 0


@dataclass(frozen=True)
class SoldrVersionBanner:
    """Decoded ``soldr --version`` banner."""

    raw: str
    version: str


@dataclass(frozen=True)
class SoldrVersionPayload:
    """Decoded ``soldr version --json`` payload."""

    raw_json: str
    soldr_version: str | None
    root_dir: str | None


@dataclass(frozen=True)
class SoldrJsonPayload:
    """Validated JSON object payload from a ``soldr ... --json`` command."""

    raw_json: str
    stderr: str
    returncode: int


@dataclass(frozen=True)
class SoldrShimsInfo:
    """Decoded ``soldr shims --json`` response."""

    schema_version: int | None
    path_entry: Path | None
    raw_json: str


@dataclass(frozen=True)
class SoldrLogsPathsInfo:
    """Decoded ``soldr logs paths --json`` response."""

    root: Path | None
    raw_json: str


@dataclass(frozen=True)
class SoldrRustcHostInfo:
    """Decoded ``soldr rustc -vV`` output."""

    raw: str
    host: str


def parse_soldr_version_banner(raw: str) -> SoldrVersionBanner:
    """Decode ``soldr --version`` text into ``SoldrVersionBanner``."""
    trimmed = raw.strip()
    parts = trimmed.split()
    if len(parts) < 2 or parts[0] != "soldr" or not parts[1][0].isdigit():
        raise AsyncSoldrError(
            AsyncSoldrErrorKind.MALFORMED_OUTPUT,
            "version",
            f"unexpected soldr --version banner: {trimmed!r}",
        )
    return SoldrVersionBanner(raw=trimmed, version=parts[1])


# pyrighter: edge
def parse_soldr_json_object(
    operation: str, result: SoldrCommandResult
) -> SoldrJsonPayload:
    """Parse stdout of a ``soldr ... --json`` invocation into a JSON object."""
    trimmed = result.stdout.strip()
    if not trimmed:
        raise AsyncSoldrError(
            AsyncSoldrErrorKind.MALFORMED_OUTPUT,
            operation,
            "empty JSON stdout",
            returncode=result.returncode,
            partial=result.partial,
        )
    try:
        raw: object = json.loads(trimmed)
    except json.JSONDecodeError as exc:
        raise AsyncSoldrError(
            AsyncSoldrErrorKind.MALFORMED_OUTPUT,
            operation,
            f"invalid JSON output: {exc.msg}",
            returncode=result.returncode,
            partial=result.partial,
        ) from exc
    if not isinstance(raw, dict):
        raise AsyncSoldrError(
            AsyncSoldrErrorKind.MALFORMED_OUTPUT,
            operation,
            "expected JSON object",
            returncode=result.returncode,
            partial=result.partial,
        )
    return SoldrJsonPayload(
        raw_json=trimmed,
        stderr=result.stderr,
        returncode=result.returncode,
    )


# pyrighter: edge
def parse_soldr_version_json(result: SoldrCommandResult) -> SoldrVersionPayload:
    """Decode ``soldr version --json`` output into ``SoldrVersionPayload``."""
    parsed = parse_soldr_json_object("version-json", result)
    obj = cast(dict[str, object], json.loads(parsed.raw_json))
    ver_val = obj.get("soldr_version")
    root_val = obj.get("root_dir")
    return SoldrVersionPayload(
        raw_json=parsed.raw_json,
        soldr_version=ver_val if isinstance(ver_val, str) else None,
        root_dir=root_val if isinstance(root_val, str) else None,
    )


# pyrighter: edge
def parse_soldr_shims_json(result: SoldrCommandResult) -> SoldrShimsInfo:
    """Decode ``soldr shims --json`` output into ``SoldrShimsInfo``."""
    parsed = parse_soldr_json_object("shims-json", result)
    obj = cast(dict[str, object], json.loads(parsed.raw_json))
    sv = obj.get("schema_version")
    pe = obj.get("path_entry")
    return SoldrShimsInfo(
        schema_version=sv if isinstance(sv, int) and not isinstance(sv, bool) else None,
        path_entry=Path(pe) if isinstance(pe, str) and pe.strip() else None,
        raw_json=parsed.raw_json,
    )


# pyrighter: edge
def parse_soldr_logs_paths_json(result: SoldrCommandResult) -> SoldrLogsPathsInfo:
    """Decode ``soldr logs paths --json`` output into ``SoldrLogsPathsInfo``."""
    parsed = parse_soldr_json_object("logs-paths-json", result)
    obj = cast(dict[str, object], json.loads(parsed.raw_json))
    root = obj.get("root")
    return SoldrLogsPathsInfo(
        root=Path(root) if isinstance(root, str) and root.strip() else None,
        raw_json=parsed.raw_json,
    )


def parse_soldr_rustc_host(raw: str) -> SoldrRustcHostInfo:
    """Decode ``host: <triple>`` from ``soldr rustc -vV``."""
    host = next(
        (line[6:].strip() for line in raw.splitlines() if line.startswith("host: ")),
        "",
    )
    if not host:
        raise AsyncSoldrError(
            AsyncSoldrErrorKind.MALFORMED_OUTPUT,
            "rustc-verbose-version",
            "soldr rustc -vV output omitted `host: <triple>`",
        )
    return SoldrRustcHostInfo(raw=raw.strip(), host=host)


def _check_outcome(
    operation: str, outcome: AsyncCommandOutcome, *, check: bool
) -> SoldrCommandResult:
    match outcome.reason:
        case TerminationReason.COMPLETED:
            rc = outcome.returncode if outcome.returncode is not None else 1
            stdout = outcome.stdout.decode("utf-8", errors="replace")
            stderr = outcome.stderr.decode("utf-8", errors="replace")
            if check and rc != 0:
                detail = stderr.strip() or stdout.strip() or f"exit {rc}"
                raise AsyncSoldrError(
                    AsyncSoldrErrorKind.EXIT_ERROR,
                    operation,
                    detail,
                    returncode=rc,
                    partial=outcome.partial,
                )
            return SoldrCommandResult(
                returncode=rc,
                stdout=stdout,
                stderr=stderr,
                partial=outcome.partial,
                elapsed_secs=outcome.elapsed_secs,
            )
        case TerminationReason.TIMED_OUT:
            raise AsyncSoldrError(
                AsyncSoldrErrorKind.TIMEOUT,
                operation,
                f"soldr {operation} timed out",
                partial=outcome.partial,
            )
        case TerminationReason.CANCELLED:
            raise AsyncSoldrError(
                AsyncSoldrErrorKind.CANCELLED,
                operation,
                f"soldr {operation} cancelled",
                partial=outcome.partial,
            )
        case TerminationReason.OUTPUT_LIMIT_EXCEEDED:
            raise AsyncSoldrError(
                AsyncSoldrErrorKind.OUTPUT_LIMIT,
                operation,
                f"soldr {operation} exceeded output limit on {outcome.exceeded_stream}",
                partial=outcome.partial,
            )
        case TerminationReason.SPAWN_FAILED:
            kind = (
                AsyncSoldrErrorKind.UNAVAILABLE
                if outcome.missing_executable
                else AsyncSoldrErrorKind.EXIT_ERROR
            )
            raise AsyncSoldrError(
                kind,
                operation,
                outcome.spawn_error or "failed to spawn soldr",
                partial=outcome.partial,
            )
        case _:
            assert_never(outcome.reason)


class AsyncSoldrClient:
    """Awaitable typed client for ``soldr`` CLI operations in ``ci/`` & scripts."""

    def __init__(
        self,
        options: AsyncSoldrOptions | None = None,
        *,
        transport: AsyncCommandTransport | None = None,
        stream_transport: AsyncStreamTransport | None = None,
    ) -> None:
        self._manifest = AsyncSoldrManifest(options)
        self._transport: AsyncCommandTransport = transport or default_async_transport
        self._stream_transport: AsyncStreamTransport = (
            stream_transport or default_async_stream_transport
        )

    @property
    def manifest(self) -> AsyncSoldrManifest:
        return self._manifest

    async def execute(
        self,
        request: SoldrCliRequest,
        *,
        cwd: Path | None = None,
        env: Mapping[str, str] | None = None,
        stdio_mode: StdioMode = StdioMode.CAPTURE,
        stdout_path: Path | None = None,
        stderr_path: Path | None = None,
        check: bool = True,
    ) -> SoldrCommandResult:
        """Render and execute any typed ``SoldrCliRequest`` asynchronously."""
        return await self._execute_plan(
            request,
            cwd=cwd,
            base_env=_env.child_env(env) if env is not None else None,
            stdio_mode=stdio_mode,
            stdout_path=stdout_path,
            stderr_path=stderr_path,
            check=check,
        )

    async def _execute_plan(
        self,
        request: SoldrCliRequest,
        *,
        cwd: Path | None = None,
        base_env: EnvMap | None,
        stdio_mode: StdioMode = StdioMode.CAPTURE,
        stdout_path: Path | None = None,
        stderr_path: Path | None = None,
        check: bool = True,
    ) -> SoldrCommandResult:
        plan = self._manifest.render(
            request,
            cwd=cwd,
            base_env=base_env,
            stdio_mode=stdio_mode,
            stdout_path=stdout_path,
            stderr_path=stderr_path,
        )
        outcome = await self._transport(plan)
        return _check_outcome(plan.operation, outcome, check=check)

    async def spawn_stream(
        self,
        request: SoldrCliRequest,
        *,
        cwd: Path | None = None,
        env: Mapping[str, str] | None = None,
        stdio_mode: StdioMode = StdioMode.CAPTURE,
    ) -> AsyncCommandStream:
        """Spawn any typed ``SoldrCliRequest`` as a demand-driven ``AsyncCommandStream``."""
        base_env: EnvMap | None = _env.child_env(env) if env is not None else None
        plan = self._manifest.render(
            request, cwd=cwd, base_env=base_env, stdio_mode=stdio_mode
        )
        return await self._stream_transport(plan)

    async def version(
        self,
        *,
        cwd: Path | None = None,
        env: Mapping[str, str] | None = None,
        deadline_secs: float = 30.0,
    ) -> SoldrVersionBanner:
        """Query and parse ``soldr --version``."""
        res = await self._execute_plan(
            SoldrVersionRequest(deadline_secs=deadline_secs),
            cwd=cwd,
            base_env=_env.child_env(env) if env is not None else None,
            check=True,
        )
        return parse_soldr_version_banner(res.stdout)

    async def version_json(
        self,
        *,
        cwd: Path | None = None,
        env: Mapping[str, str] | None = None,
        deadline_secs: float = 30.0,
    ) -> SoldrVersionPayload:
        """Query and parse ``soldr version --json``."""
        res = await self._execute_plan(
            SoldrVersionJsonRequest(deadline_secs=deadline_secs),
            cwd=cwd,
            base_env=_env.child_env(env) if env is not None else None,
            check=True,
        )
        return parse_soldr_version_json(res)

    async def zccache_version(
        self,
        *,
        cwd: Path | None = None,
        env: Mapping[str, str] | None = None,
        stdio_mode: StdioMode = StdioMode.INHERIT,
        deadline_secs: float = 30.0,
    ) -> SoldrCommandResult:
        """Run ``soldr zccache --version``."""
        return await self._execute_plan(
            SoldrZccacheVersionRequest(deadline_secs=deadline_secs),
            cwd=cwd,
            base_env=_env.child_env(env) if env is not None else None,
            stdio_mode=stdio_mode,
            check=True,
        )

    async def prepare(
        self,
        request: SoldrPrepareRequest,
        *,
        cwd: Path | None = None,
        env: Mapping[str, str] | None = None,
        stdio_mode: StdioMode = StdioMode.CAPTURE,
        check: bool = True,
    ) -> SoldrCommandResult:
        """Run ``soldr prepare --target <t> ...``."""
        return await self._execute_plan(
            request,
            cwd=cwd,
            base_env=_env.child_env(env) if env is not None else None,
            stdio_mode=stdio_mode,
            check=check,
        )

    async def build(
        self,
        request: SoldrBuildRequest,
        *,
        cwd: Path | None = None,
        env: Mapping[str, str] | None = None,
        stdio_mode: StdioMode = StdioMode.INHERIT,
        stdout_path: Path | None = None,
        stderr_path: Path | None = None,
        check: bool = True,
    ) -> SoldrCommandResult:
        """Run ``soldr build ...``."""
        return await self._execute_plan(
            request,
            cwd=cwd,
            base_env=_env.child_env(env) if env is not None else None,
            stdio_mode=stdio_mode,
            stdout_path=stdout_path,
            stderr_path=stderr_path,
            check=check,
        )

    async def wheel(
        self,
        request: SoldrWheelRequest,
        *,
        cwd: Path | None = None,
        env: Mapping[str, str] | None = None,
        stdio_mode: StdioMode = StdioMode.INHERIT,
        check: bool = True,
    ) -> SoldrCommandResult:
        """Run ``soldr wheel ...``."""
        return await self._execute_plan(
            request,
            cwd=cwd,
            base_env=_env.child_env(env) if env is not None else None,
            stdio_mode=stdio_mode,
            check=check,
        )

    async def archive_extract(
        self,
        input_archive: Path,
        extract_dir: Path,
        *,
        cwd: Path | None = None,
        env: Mapping[str, str] | None = None,
        stdio_mode: StdioMode = StdioMode.CAPTURE,
        deadline_secs: float = 600.0,
        check: bool = True,
    ) -> SoldrCommandResult:
        """Extract an archive via ``soldr archive --input ... --extract-dir ...``."""
        return await self._execute_plan(
            SoldrArchiveExtractRequest(
                input_archive=input_archive,
                extract_dir=extract_dir,
                deadline_secs=deadline_secs,
            ),
            cwd=cwd,
            base_env=_env.child_env(env) if env is not None else None,
            stdio_mode=stdio_mode,
            check=check,
        )

    async def archive_pack(
        self,
        stage_dir: Path,
        output_archive: Path,
        *,
        zstd_level: int | None = None,
        cwd: Path | None = None,
        env: Mapping[str, str] | None = None,
        stdio_mode: StdioMode = StdioMode.CAPTURE,
        deadline_secs: float = 600.0,
        check: bool = True,
    ) -> SoldrCommandResult:
        """Pack an archive via ``soldr archive --stage-dir ... --output ...``."""
        return await self._execute_plan(
            SoldrArchivePackRequest(
                stage_dir=stage_dir,
                output_archive=output_archive,
                zstd_level=zstd_level,
                deadline_secs=deadline_secs,
            ),
            cwd=cwd,
            base_env=_env.child_env(env) if env is not None else None,
            stdio_mode=stdio_mode,
            check=check,
        )

    async def env_json(
        self,
        target: str,
        *,
        cwd: Path | None = None,
        env: Mapping[str, str] | None = None,
        deadline_secs: float = 60.0,
    ) -> SoldrJsonPayload:
        """Query and parse ``soldr env --target <t> --json``."""
        res = await self._execute_plan(
            SoldrEnvJsonRequest(target=target, deadline_secs=deadline_secs),
            cwd=cwd,
            base_env=_env.child_env(env) if env is not None else None,
            check=True,
        )
        return parse_soldr_json_object("env-json", res)

    async def shims_json(
        self,
        *,
        cwd: Path | None = None,
        env: Mapping[str, str] | None = None,
        deadline_secs: float = 60.0,
    ) -> SoldrJsonPayload:
        """Query and parse ``soldr shims --json``."""
        res = await self._execute_plan(
            SoldrShimsJsonRequest(deadline_secs=deadline_secs),
            cwd=cwd,
            base_env=_env.child_env(env) if env is not None else None,
            check=True,
        )
        return parse_soldr_json_object("shims-json", res)

    async def logs_paths_json(
        self,
        *,
        cwd: Path | None = None,
        env: Mapping[str, str] | None = None,
        deadline_secs: float = 60.0,
    ) -> SoldrJsonPayload:
        """Query and parse ``soldr logs paths --json``."""
        res = await self._execute_plan(
            SoldrLogsPathsJsonRequest(deadline_secs=deadline_secs),
            cwd=cwd,
            base_env=_env.child_env(env) if env is not None else None,
            check=True,
        )
        return parse_soldr_json_object("logs-paths-json", res)

    async def gc_maintain_json(
        self,
        root: Path,
        *,
        cwd: Path | None = None,
        env: Mapping[str, str] | None = None,
        deadline_secs: float = 600.0,
        check: bool = False,
    ) -> SoldrCommandResult:
        """Run ``soldr gc maintain --root <p> --json``."""
        return await self._execute_plan(
            SoldrGcMaintainJsonRequest(root=root, deadline_secs=deadline_secs),
            cwd=cwd,
            base_env=_env.child_env(env) if env is not None else None,
            check=check,
        )

    async def session_end_json(
        self,
        *,
        session_id: str | None = None,
        cwd: Path | None = None,
        env: Mapping[str, str] | None = None,
        deadline_secs: float = 60.0,
        check: bool = False,
    ) -> SoldrCommandResult:
        """Run ``soldr session-end [--id <id>] --json``."""
        return await self._execute_plan(
            SoldrSessionEndJsonRequest(
                session_id=session_id, deadline_secs=deadline_secs
            ),
            cwd=cwd,
            base_env=_env.child_env(env) if env is not None else None,
            check=check,
        )

    async def cache_action(
        self,
        action: SoldrCacheAction,
        *,
        shutdown_timeout_seconds: int | None = None,
        json_output: bool = False,
        cwd: Path | None = None,
        env: Mapping[str, str] | None = None,
        deadline_secs: float = 120.0,
        check: bool = False,
    ) -> SoldrCommandResult:
        """Run ``soldr cache {flush,shutdown,report} ...``."""
        return await self._execute_plan(
            SoldrCacheActionRequest(
                action=action,
                shutdown_timeout_seconds=shutdown_timeout_seconds,
                json_output=json_output,
                deadline_secs=deadline_secs,
            ),
            cwd=cwd,
            base_env=_env.child_env(env) if env is not None else None,
            check=check,
        )

    async def daemon(
        self,
        action: SoldrDaemonAction,
        *,
        json_output: bool = False,
        cwd: Path | None = None,
        env: Mapping[str, str] | None = None,
        stdio_mode: StdioMode = StdioMode.CAPTURE,
        stdout_path: Path | None = None,
        deadline_secs: float = 60.0,
        check: bool = False,
    ) -> SoldrCommandResult:
        """Run ``soldr daemon {start,stop,status} [--json]``."""
        return await self._execute_plan(
            SoldrDaemonActionRequest(
                action=action,
                json_output=json_output,
                deadline_secs=deadline_secs,
            ),
            cwd=cwd,
            base_env=_env.child_env(env) if env is not None else None,
            stdio_mode=stdio_mode,
            stdout_path=stdout_path,
            check=check,
        )

    async def broker(
        self,
        action: SoldrBrokerAction,
        *,
        cwd: Path | None = None,
        env: Mapping[str, str] | None = None,
        stdio_mode: StdioMode = StdioMode.CAPTURE,
        deadline_secs: float = 60.0,
        check: bool = False,
    ) -> SoldrCommandResult:
        """Run ``soldr broker {stop,remove}``."""
        return await self._execute_plan(
            SoldrBrokerActionRequest(action=action, deadline_secs=deadline_secs),
            cwd=cwd,
            base_env=_env.child_env(env) if env is not None else None,
            stdio_mode=stdio_mode,
            check=check,
        )

    async def toolchain_doctor_json(
        self,
        *,
        cwd: Path | None = None,
        env: Mapping[str, str] | None = None,
        deadline_secs: float = 120.0,
    ) -> SoldrCommandResult:
        """Run ``soldr toolchain doctor --json`` (returns raw result including exit code)."""
        return await self._execute_plan(
            SoldrToolchainDoctorJsonRequest(deadline_secs=deadline_secs),
            cwd=cwd,
            base_env=_env.child_env(env) if env is not None else None,
            check=False,
        )

    async def toolchain_link(
        self,
        shim_dir: Path,
        *,
        force: bool = True,
        cwd: Path | None = None,
        env: Mapping[str, str] | None = None,
        stdio_mode: StdioMode = StdioMode.INHERIT,
        deadline_secs: float = 120.0,
        check: bool = True,
    ) -> SoldrCommandResult:
        """Run ``soldr toolchain link --shim-dir <d> [--force]``."""
        return await self._execute_plan(
            SoldrToolchainLinkRequest(
                shim_dir=shim_dir, force=force, deadline_secs=deadline_secs
            ),
            cwd=cwd,
            base_env=_env.child_env(env) if env is not None else None,
            stdio_mode=stdio_mode,
            check=check,
        )

    async def rustup_which(
        self,
        tool: str,
        *,
        cwd: Path | None = None,
        env: Mapping[str, str] | None = None,
        deadline_secs: float = 60.0,
    ) -> Path:
        """Resolve an executable path via ``soldr rustup which <tool>``."""
        res = await self._execute_plan(
            SoldrRustupWhichRequest(tool=tool, deadline_secs=deadline_secs),
            cwd=cwd,
            base_env=_env.child_env(env) if env is not None else None,
            check=True,
        )
        raw = res.stdout.strip()
        if not raw:
            raise AsyncSoldrError(
                AsyncSoldrErrorKind.MALFORMED_OUTPUT,
                "rustup-which",
                f"soldr rustup which {tool} returned empty output",
            )
        return Path(raw)

    async def rustup_toolchain_uninstall(
        self,
        channel: str,
        *,
        cwd: Path | None = None,
        env: Mapping[str, str] | None = None,
        stdio_mode: StdioMode = StdioMode.INHERIT,
        deadline_secs: float = 300.0,
    ) -> SoldrCommandResult:
        """Uninstall a rustup toolchain via ``soldr rustup toolchain uninstall``."""
        return await self._execute_plan(
            SoldrRustupToolchainUninstallRequest(
                channel=channel, deadline_secs=deadline_secs
            ),
            cwd=cwd,
            base_env=_env.child_env(env) if env is not None else None,
            stdio_mode=stdio_mode,
            check=True,
        )

    async def rustup_toolchain_install(
        self,
        request: SoldrRustupToolchainInstallRequest,
        *,
        cwd: Path | None = None,
        env: Mapping[str, str] | None = None,
        stdio_mode: StdioMode = StdioMode.INHERIT,
    ) -> SoldrCommandResult:
        """Install a rustup toolchain via ``soldr rustup toolchain install``."""
        return await self._execute_plan(
            request,
            cwd=cwd,
            base_env=_env.child_env(env) if env is not None else None,
            stdio_mode=stdio_mode,
            check=True,
        )

    async def rustup_component_add(
        self,
        channel: str,
        component: str,
        *,
        cwd: Path | None = None,
        env: Mapping[str, str] | None = None,
        stdio_mode: StdioMode = StdioMode.INHERIT,
        deadline_secs: float = 300.0,
    ) -> SoldrCommandResult:
        """Add a rustup component via ``soldr rustup component add``."""
        return await self._execute_plan(
            SoldrRustupComponentAddRequest(
                channel=channel, component=component, deadline_secs=deadline_secs
            ),
            cwd=cwd,
            base_env=_env.child_env(env) if env is not None else None,
            stdio_mode=stdio_mode,
            check=True,
        )

    async def rustup_target_add(
        self,
        channel: str,
        target: str,
        *,
        cwd: Path | None = None,
        env: Mapping[str, str] | None = None,
        stdio_mode: StdioMode = StdioMode.INHERIT,
        deadline_secs: float = 300.0,
    ) -> SoldrCommandResult:
        """Add a rustup target via ``soldr rustup target add``."""
        return await self._execute_plan(
            SoldrRustupTargetAddRequest(
                channel=channel, target=target, deadline_secs=deadline_secs
            ),
            cwd=cwd,
            base_env=_env.child_env(env) if env is not None else None,
            stdio_mode=stdio_mode,
            check=True,
        )

    async def rustc_verbose_version(
        self,
        *,
        uppercase_v: bool = False,
        cwd: Path | None = None,
        env: Mapping[str, str] | None = None,
        deadline_secs: float = 60.0,
    ) -> SoldrRustcHostInfo:
        """Query ``soldr rustc -vV`` and parse host target."""
        res = await self._execute_plan(
            SoldrRustcVerboseVersionRequest(
                uppercase_v=uppercase_v,
                deadline_secs=deadline_secs,
            ),
            cwd=cwd,
            base_env=_env.child_env(env) if env is not None else None,
            check=True,
        )
        return parse_soldr_rustc_host(res.stdout)

    async def dylint_prepare(
        self,
        *,
        cwd: Path | None = None,
        env: Mapping[str, str] | None = None,
        deadline_secs: float = 900.0,
        check: bool = True,
    ) -> SoldrCommandResult:
        """Run ``soldr dylint prepare``."""
        return await self._execute_plan(
            SoldrDylintPrepareRequest(deadline_secs=deadline_secs),
            cwd=cwd,
            base_env=_env.child_env(env) if env is not None else None,
            check=check,
        )

    async def dylint_run(
        self,
        request: SoldrDylintRunRequest,
        *,
        cwd: Path | None = None,
        env: Mapping[str, str] | None = None,
        check: bool = True,
    ) -> SoldrCommandResult:
        """Run ``soldr dylint --manifest-path ... --path ... --pattern ...``."""
        return await self._execute_plan(
            request,
            cwd=cwd,
            base_env=_env.child_env(env) if env is not None else None,
            check=check,
        )

    async def lint_attest_plan(
        self,
        request: SoldrLintAttestPlanRequest,
        *,
        cwd: Path | None = None,
        env: Mapping[str, str] | None = None,
        stdio_mode: StdioMode = StdioMode.CAPTURE,
        check: bool = False,
    ) -> SoldrCommandResult:
        """Run ``soldr lint attest-plan ...``."""
        return await self._execute_plan(
            request,
            cwd=cwd,
            base_env=_env.child_env(env) if env is not None else None,
            stdio_mode=stdio_mode,
            check=check,
        )

    async def cargo(
        self,
        subcommand: SoldrCargoSubcommand,
        *,
        cwd: Path | None = None,
        env: Mapping[str, str] | None = None,
        stdio_mode: StdioMode = StdioMode.CAPTURE,
        stdout_path: Path | None = None,
        stderr_path: Path | None = None,
        deadline_secs: float = 3600.0,
        check: bool = True,
    ) -> SoldrCommandResult:
        """Run ``soldr cargo <subcommand> ...``."""
        return await self._execute_plan(
            SoldrCargoRequest(
                subcommand=subcommand,
                deadline_secs=deadline_secs,
            ),
            cwd=cwd,
            base_env=_env.child_env(env) if env is not None else None,
            stdio_mode=stdio_mode,
            stdout_path=stdout_path,
            stderr_path=stderr_path,
            check=check,
        )

    async def rustup_run_cargo(
        self,
        toolchain: str,
        subcommand: SoldrCargoSubcommand,
        *,
        cwd: Path | None = None,
        env: Mapping[str, str] | None = None,
        stdio_mode: StdioMode = StdioMode.INHERIT,
        deadline_secs: float = 3600.0,
        check: bool = True,
    ) -> SoldrCommandResult:
        """Run ``soldr rustup run <toolchain> cargo <subcommand> ...``."""
        return await self._execute_plan(
            SoldrRustupRunCargoRequest(
                toolchain=toolchain,
                subcommand=subcommand,
                deadline_secs=deadline_secs,
            ),
            cwd=cwd,
            base_env=_env.child_env(env) if env is not None else None,
            stdio_mode=stdio_mode,
            check=check,
        )
