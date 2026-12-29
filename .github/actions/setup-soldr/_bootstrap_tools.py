"""Awaitable typed bootstrap tool client for `.github/actions/setup-soldr/` (soldr#5725).

Executes every rendered ``BootstrapInvocationPlan`` exclusively through
``soldr._async_process.execute_async`` with bounded drains, deadlines, and
process-tree cleanup. Zero raw argv assembly or ``subprocess.*`` calls live
outside ``_bootstrap_manifest.py`` and ``soldr._async_process.py``.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import shlex
import sys
from collections.abc import Awaitable, Callable
from enum import Enum
from pathlib import Path
from typing import NoReturn

_SCRIPT_DIR = Path(__file__).resolve().parent
_SRC_DIR = _SCRIPT_DIR.parents[2] / "src"
for _entry in (_SRC_DIR, _SCRIPT_DIR):
    if _entry.is_dir() and str(_entry) not in sys.path:
        sys.path.insert(0, str(_entry))  # pyright: ignore[reportSysPathMutation]

from _bootstrap_manifest import (  # noqa: E402  # pylint: disable=wrong-import-position
    BootstrapInvocationPlan,
    BootstrapManifest,
    BootstrapRequest,
    CargoVersionRequest,
    RustcVersionRequest,
    RustupDefaultRequest,
    RustupInitRequest,
    RustupSetProfileRequest,
    RustupToolchainInstallRequest,
    RustupWhichRequest,
    SoldrStatusRequest,
    SoldrVersionRequest,
    TarExtractRequest,
    TarZstdCreateRequest,
    TarZstdExtractRequest,
    TarZstdMode,
    ZstdDecompressRequest,
)

from soldr._async_process import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncCommandOutcome,
    TerminationReason,
    execute_async,
)

BootstrapTransport = Callable[[BootstrapInvocationPlan], Awaitable[AsyncCommandOutcome]]


class BootstrapToolErrorKind(Enum):
    """Typed failure classification for setup-soldr bootstrap tool executions."""

    UNAVAILABLE = "unavailable"
    TIMEOUT = "timeout"
    CANCELLED = "cancelled"
    OUTPUT_LIMIT = "output-limit"
    EXIT_ERROR = "exit-error"


class BootstrapToolError(RuntimeError):
    """Structured error raised by ``AsyncBootstrapToolsClient``."""

    def __init__(
        self,
        kind: BootstrapToolErrorKind,
        operation: str,
        argv: tuple[str, ...],
        detail: str,
        *,
        returncode: int | None = None,
        stdout: str = "",
        stderr: str = "",
    ) -> None:
        self.kind = kind
        self.operation = operation
        self.argv = argv
        self.detail = detail
        self.returncode = returncode
        self.stdout = stdout
        self.stderr = stderr
        super().__init__(detail)


def _assert_never(value: NoReturn) -> NoReturn:
    raise AssertionError(f"unhandled termination reason: {value!r}")


async def default_bootstrap_transport(
    plan: BootstrapInvocationPlan,
) -> AsyncCommandOutcome:
    """Execute ``plan`` via ``soldr._async_process.execute_async``."""
    return await execute_async(plan.argv, cwd=plan.cwd, policy=plan.policy)


def _decode_text(data: bytes) -> str:
    return data.decode("utf-8", errors="replace")


def _format_timeout_seconds(seconds: float) -> str:
    if seconds.is_integer():
        return str(int(seconds))
    return f"{seconds:g}"


def _check_outcome(
    plan: BootstrapInvocationPlan,
    outcome: AsyncCommandOutcome,
    *,
    check: bool = True,
) -> AsyncCommandOutcome:
    cmd_text = shlex.join(plan.argv)
    stdout_text = _decode_text(outcome.stdout)
    stderr_text = _decode_text(outcome.stderr)
    match outcome.reason:
        case TerminationReason.COMPLETED:
            rc = outcome.returncode if outcome.returncode is not None else 1
            if check and rc != 0:
                detail = (
                    stderr_text.strip()
                    or stdout_text.strip()
                    or f"{cmd_text} exited with status {rc}"
                )
                raise BootstrapToolError(
                    BootstrapToolErrorKind.EXIT_ERROR,
                    plan.operation,
                    plan.argv,
                    detail,
                    returncode=rc,
                    stdout=stdout_text,
                    stderr=stderr_text,
                )
            return outcome
        case TerminationReason.TIMED_OUT:
            secs = _format_timeout_seconds(plan.policy.deadline_secs)
            raise BootstrapToolError(
                BootstrapToolErrorKind.TIMEOUT,
                plan.operation,
                plan.argv,
                f"{cmd_text} timed out after {secs}s",
                stdout=stdout_text,
                stderr=stderr_text,
            )
        case TerminationReason.CANCELLED:
            raise BootstrapToolError(
                BootstrapToolErrorKind.CANCELLED,
                plan.operation,
                plan.argv,
                f"{cmd_text} cancelled",
                stdout=stdout_text,
                stderr=stderr_text,
            )
        case TerminationReason.OUTPUT_LIMIT_EXCEEDED:
            raise BootstrapToolError(
                BootstrapToolErrorKind.OUTPUT_LIMIT,
                plan.operation,
                plan.argv,
                f"{cmd_text} exceeded output limit on {outcome.exceeded_stream}",
                stdout=stdout_text,
                stderr=stderr_text,
            )
        case TerminationReason.SPAWN_FAILED:
            kind = (
                BootstrapToolErrorKind.UNAVAILABLE
                if outcome.missing_executable
                else BootstrapToolErrorKind.EXIT_ERROR
            )
            raise BootstrapToolError(
                kind,
                plan.operation,
                plan.argv,
                outcome.spawn_error or f"failed to spawn {cmd_text}",
                stdout=stdout_text,
                stderr=stderr_text,
            )
        case _:
            _assert_never(outcome.reason)


def _echo_streams(outcome: AsyncCommandOutcome) -> None:
    if outcome.stdout:
        sys.stdout.write(_decode_text(outcome.stdout))
        sys.stdout.flush()
    if outcome.stderr:
        sys.stderr.write(_decode_text(outcome.stderr))
        sys.stderr.flush()


class AsyncBootstrapToolsClient:
    """Awaitable typed client for all setup-soldr bootstrap tool operations."""

    def __init__(
        self,
        *,
        transport: BootstrapTransport | None = None,
    ) -> None:
        self._manifest = BootstrapManifest()
        self._transport: BootstrapTransport = transport or default_bootstrap_transport

    @property
    def manifest(self) -> BootstrapManifest:
        return self._manifest

    async def _run_plan(
        self,
        request: BootstrapRequest,
        *,
        check: bool = True,
        echo: bool = False,
    ) -> AsyncCommandOutcome:
        plan = self._manifest.render(request)
        outcome = await self._transport(plan)
        if echo:
            _echo_streams(outcome)
        return _check_outcome(plan, outcome, check=check)

    async def soldr_version_json(
        self,
        binary: Path | str = "soldr",
        *,
        deadline_secs: float = 30.0,
    ) -> str:
        """Run ``<binary> version --json`` and return UTF-8 stdout."""
        outcome = await self._run_plan(
            SoldrVersionRequest(binary=binary, deadline_secs=deadline_secs)
        )
        return _decode_text(outcome.stdout)

    async def soldr_status_json(
        self,
        binary: Path | str = "soldr",
        *,
        deadline_secs: float = 30.0,
    ) -> str:
        """Run ``<binary> status --json`` and return UTF-8 stdout."""
        outcome = await self._run_plan(
            SoldrStatusRequest(binary=binary, deadline_secs=deadline_secs)
        )
        return _decode_text(outcome.stdout)

    async def extract_tar_zstd(
        self,
        archive: Path,
        out_dir: Path,
        *,
        mode: TarZstdMode = TarZstdMode.FLAG_ZSTD,
        deadline_secs: float = 120.0,
        check: bool = True,
    ) -> AsyncCommandOutcome:
        """Extract ``archive`` into ``out_dir`` with ``tar`` + zstd."""
        return await self._run_plan(
            TarZstdExtractRequest(
                archive=archive,
                out_dir=out_dir,
                mode=mode,
                deadline_secs=deadline_secs,
            ),
            check=check,
        )

    async def create_tar_zstd(
        self,
        archive: Path,
        source_dir: Path,
        *,
        member: str = ".",
        deadline_secs: float = 600.0,
    ) -> AsyncCommandOutcome:
        """Create ``.tar.zst`` archive from ``source_dir``."""
        return await self._run_plan(
            TarZstdCreateRequest(
                archive=archive,
                source_dir=source_dir,
                member=member,
                deadline_secs=deadline_secs,
            )
        )

    async def decompress_zstd(
        self,
        source: Path,
        output: Path,
        *,
        deadline_secs: float = 120.0,
    ) -> AsyncCommandOutcome:
        """Decompress ``source`` into ``output`` using ``zstd -d``."""
        return await self._run_plan(
            ZstdDecompressRequest(
                source=source,
                output=output,
                deadline_secs=deadline_secs,
            )
        )

    async def extract_tar(
        self,
        archive: Path,
        out_dir: Path,
        *,
        deadline_secs: float = 120.0,
    ) -> AsyncCommandOutcome:
        """Extract an uncompressed ``.tar`` archive into ``out_dir``."""
        return await self._run_plan(
            TarExtractRequest(
                archive=archive,
                out_dir=out_dir,
                deadline_secs=deadline_secs,
            )
        )

    async def rustup_init(
        self,
        installer: Path,
        *,
        deadline_secs: float = 600.0,
        echo: bool = True,
    ) -> AsyncCommandOutcome:
        """Bootstrap ``rustup`` via ``rustup-init``."""
        return await self._run_plan(
            RustupInitRequest(installer=installer, deadline_secs=deadline_secs),
            echo=echo,
        )

    async def rustup_which(
        self,
        rustup: str,
        tool: str,
        *,
        deadline_secs: float = 30.0,
    ) -> str | None:
        """Return resolved executable path from ``rustup which <tool>``, or None."""
        outcome = await self._run_plan(
            RustupWhichRequest(rustup=rustup, tool=tool, deadline_secs=deadline_secs),
            check=False,
        )
        if outcome.returncode != 0:
            return None
        resolved = _decode_text(outcome.stdout).strip()
        return resolved or None

    async def rustup_set_profile(
        self,
        rustup: str,
        profile: str,
        *,
        deadline_secs: float = 600.0,
        echo: bool = True,
    ) -> AsyncCommandOutcome:
        """Configure ``rustup set profile <profile>``."""
        return await self._run_plan(
            RustupSetProfileRequest(
                rustup=rustup,
                profile=profile,
                deadline_secs=deadline_secs,
            ),
            echo=echo,
        )

    async def rustup_toolchain_install(
        self,
        rustup: str,
        channel: str,
        profile: str,
        *,
        components: tuple[str, ...] = (),
        targets: tuple[str, ...] = (),
        deadline_secs: float = 600.0,
        echo: bool = True,
    ) -> AsyncCommandOutcome:
        """Install Rust toolchain ``channel`` via ``rustup toolchain install``."""
        return await self._run_plan(
            RustupToolchainInstallRequest(
                rustup=rustup,
                channel=channel,
                profile=profile,
                components=components,
                targets=targets,
                deadline_secs=deadline_secs,
            ),
            echo=echo,
        )

    async def rustup_default(
        self,
        rustup: str,
        channel: str,
        *,
        deadline_secs: float = 600.0,
        echo: bool = True,
    ) -> AsyncCommandOutcome:
        """Select default Rust toolchain ``channel``."""
        return await self._run_plan(
            RustupDefaultRequest(
                rustup=rustup,
                channel=channel,
                deadline_secs=deadline_secs,
            ),
            echo=echo,
        )

    async def cargo_version(
        self,
        cargo: str = "cargo",
        *,
        deadline_secs: float = 30.0,
        echo: bool = True,
    ) -> str:
        """Run ``<cargo> --version`` and return UTF-8 stdout."""
        outcome = await self._run_plan(
            CargoVersionRequest(cargo=cargo, deadline_secs=deadline_secs),
            echo=echo,
        )
        return _decode_text(outcome.stdout)

    async def rustc_version(
        self,
        rustc: str = "rustc",
        *,
        deadline_secs: float = 30.0,
        echo: bool = True,
    ) -> str:
        """Run ``<rustc> --version`` and return UTF-8 stdout."""
        outcome = await self._run_plan(
            RustcVersionRequest(rustc=rustc, deadline_secs=deadline_secs),
            echo=echo,
        )
        return _decode_text(outcome.stdout)
