"""Awaitable typed client for package-internal `soldr` invocations (soldr#5725).

Executes every rendered ``SoldrInvocationPlan`` exclusively through
``soldr._async_process`` (``execute_async``, ``AsyncCommandStream``,
``AsyncStdinLease``). Zero ``subprocess.*`` calls or raw ``soldr`` argv
assembly live outside ``_soldr_manifest.py`` and ``_async_process.py``.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import asyncio
import json
from collections.abc import Awaitable, Callable, Generator, Mapping, Sequence
from contextlib import contextmanager
from dataclasses import dataclass
from pathlib import Path
from typing import Protocol, cast

import soldr._env as _env
from soldr._async_process import (
    AsyncCommandOutcome,
    AsyncCommandPolicy,
    AsyncCommandStream,
    AsyncStdinLease,
    OutputLimits,
    OutputStream,
    TerminationReason,
    execute_async,
)
from soldr._env import EnvMap
from soldr._soldr_manifest import (
    BundleBinBuildRequest,
    HoldBuildLeaseRequest,
    MaturinPep517Request,
    SessionEndRequest,
    SessionStartRequest,
    SoldrInvocationPlan,
    SoldrManifest,
    StatusJsonRequest,
    VersionJsonRequest,
)


class StdinLeaseHandle(Protocol):
    """Protocol for a live async OS stdin-pipe build lease."""

    async def close(self, timeout_secs: float = 10.0) -> None: ...


SoldrCommandTransport = Callable[[SoldrInvocationPlan], Awaitable[AsyncCommandOutcome]]
SoldrStreamTransport = Callable[[SoldrInvocationPlan], Awaitable[AsyncCommandStream]]
SoldrLeaseTransport = Callable[[SoldrInvocationPlan], Awaitable[StdinLeaseHandle]]


async def default_soldr_transport(plan: SoldrInvocationPlan) -> AsyncCommandOutcome:
    """Execute ``plan`` asynchronously via ``soldr._async_process.execute_async``."""
    return await execute_async(plan.argv, cwd=plan.cwd, policy=plan.policy)


async def default_soldr_stream_transport(
    plan: SoldrInvocationPlan,
) -> AsyncCommandStream:
    """Spawn a streaming command via ``soldr._async_process.AsyncCommandStream``."""
    return await AsyncCommandStream.spawn(plan.argv, cwd=plan.cwd, policy=plan.policy)


async def default_soldr_lease_transport(
    plan: SoldrInvocationPlan,
) -> StdinLeaseHandle:
    """Spawn a stdin-pipe lease holder via ``soldr._async_process.AsyncStdinLease``."""
    return await AsyncStdinLease.spawn(plan.argv, cwd=plan.cwd, policy=plan.policy)


@dataclass(frozen=True)
class SessionStartInfo:
    """Typed decoded response for ``soldr session-start --json``."""

    session_id: str | None


@dataclass(frozen=True)
class SessionEndInfo:
    """Typed decoded response for ``soldr session-end --id <id> --json``."""

    stats_json: str | None


@dataclass(frozen=True)
class SoldrProbeInfo:
    """Typed decoded response for ``soldr version --json`` / ``status --json``."""

    root_dir: str | None
    soldr_version: str | None


@dataclass(frozen=True)
class StreamRelayResult:
    """Terminal summary produced by ``stream_command_relay_async``."""

    returncode: int | None
    timed_out: bool
    relay_error: Exception | None
    relays_complete: bool


@dataclass(frozen=True)
class _PulledChunk:
    timed_out: bool
    stream: OutputStream | None
    data: bytes


def _to_env_map(env: Mapping[str, str] | None) -> EnvMap | None:
    if env is None:
        return None
    return env if isinstance(env, EnvMap) else EnvMap(env)


# pyrighter: edge
def parse_probe_info(outcome: AsyncCommandOutcome) -> SoldrProbeInfo | None:
    if outcome.reason is not TerminationReason.COMPLETED or outcome.returncode != 0:
        return None
    try:
        raw: object = json.loads(outcome.stdout.decode("utf-8", errors="replace"))
    except (TypeError, ValueError):
        return None
    if not isinstance(raw, dict):
        return None
    payload = cast("dict[str, object]", raw)
    root_val = payload.get("root_dir")
    ver_val = payload.get("soldr_version")
    return SoldrProbeInfo(
        root_dir=root_val if isinstance(root_val, str) else None,
        soldr_version=ver_val if isinstance(ver_val, str) else None,
    )


# pyrighter: edge
def parse_session_start_info(outcome: AsyncCommandOutcome) -> SessionStartInfo | None:
    if outcome.reason is not TerminationReason.COMPLETED or outcome.returncode != 0:
        return None
    try:
        raw: object = json.loads(outcome.stdout.decode("utf-8", errors="replace"))
    except (TypeError, ValueError):
        return None
    if not isinstance(raw, dict):
        return None
    payload = cast("dict[str, object]", raw)
    session_id = payload.get("session_id")
    return SessionStartInfo(
        session_id=session_id if isinstance(session_id, str) else None
    )


# pyrighter: edge
def parse_session_end_info(outcome: AsyncCommandOutcome) -> SessionEndInfo | None:
    if outcome.reason is not TerminationReason.COMPLETED or outcome.returncode != 0:
        return None
    try:
        raw: object = json.loads(outcome.stdout.decode("utf-8", errors="replace"))
    except (TypeError, ValueError):
        return None
    if not isinstance(raw, dict):
        return None
    payload = cast("dict[str, object]", raw)
    stats_raw = payload.get("stats")
    stats_json = json.dumps(stats_raw) if isinstance(stats_raw, dict) else None
    return SessionEndInfo(stats_json=stats_json)


class AsyncSoldrClient:
    """Awaitable typed client for package-internal ``soldr`` commands."""

    def __init__(
        self,
        *,
        transport: SoldrCommandTransport | None = None,
        stream_transport: SoldrStreamTransport | None = None,
        lease_transport: SoldrLeaseTransport | None = None,
    ) -> None:
        self._manifest = SoldrManifest()
        self._transport: SoldrCommandTransport = transport or default_soldr_transport
        self._stream_transport: SoldrStreamTransport = (
            stream_transport or default_soldr_stream_transport
        )
        self._lease_transport: SoldrLeaseTransport = (
            lease_transport or default_soldr_lease_transport
        )

    @property
    def manifest(self) -> SoldrManifest:
        return self._manifest

    async def _run_best_effort(
        self, plan: SoldrInvocationPlan
    ) -> AsyncCommandOutcome | None:
        try:
            return await self._transport(plan)
        except OSError:
            return None

    async def session_start(
        self,
        *,
        env: Mapping[str, str] | None = None,
        soldr: str = "soldr",
    ) -> SessionStartInfo | None:
        """Best-effort ``soldr session-start --json``."""
        plan = self._manifest.render(
            SessionStartRequest(soldr=soldr), base_env=_to_env_map(env)
        )
        outcome = await self._run_best_effort(plan)
        return parse_session_start_info(outcome) if outcome is not None else None

    async def session_end(
        self,
        session_id: str,
        *,
        env: Mapping[str, str] | None = None,
        soldr: str = "soldr",
    ) -> SessionEndInfo | None:
        """Best-effort ``soldr session-end --id <session_id> --json``."""
        plan = self._manifest.render(
            SessionEndRequest(session_id=session_id, soldr=soldr),
            base_env=_to_env_map(env),
        )
        outcome = await self._run_best_effort(plan)
        return parse_session_end_info(outcome) if outcome is not None else None

    async def version_json(
        self,
        *,
        env: Mapping[str, str] | None = None,
        soldr: str = "soldr",
        deadline_secs: float = 5.0,
    ) -> SoldrProbeInfo | None:
        """Best-effort ``soldr version --json``."""
        plan = self._manifest.render(
            VersionJsonRequest(soldr=soldr, deadline_secs=deadline_secs),
            base_env=_to_env_map(env),
        )
        outcome = await self._run_best_effort(plan)
        return parse_probe_info(outcome) if outcome is not None else None

    async def status_json(
        self,
        *,
        env: Mapping[str, str] | None = None,
        soldr: str = "soldr",
        deadline_secs: float = 5.0,
    ) -> SoldrProbeInfo | None:
        """Best-effort ``soldr status --json``."""
        plan = self._manifest.render(
            StatusJsonRequest(soldr=soldr, deadline_secs=deadline_secs),
            base_env=_to_env_map(env),
        )
        outcome = await self._run_best_effort(plan)
        return parse_probe_info(outcome) if outcome is not None else None

    async def query_root_dir(
        self,
        *,
        env: Mapping[str, str] | None = None,
        soldr: str = "soldr",
    ) -> Path | None:
        """Query the effective ``root_dir`` via ``version --json`` then ``status --json``."""
        for probe in (self.version_json, self.status_json):
            info = (
                await probe(soldr=soldr, deadline_secs=5.0)
                if env is None
                else await probe(
                    env=_env.child_env(env), soldr=soldr, deadline_secs=5.0
                )
            )
            root = info.root_dir if info is not None else None
            if root is not None and root.strip():
                selected = Path(root).expanduser()
                if selected.is_absolute():
                    return selected
        return None

    async def build_bundle_bin(
        self,
        request: BundleBinBuildRequest,
        *,
        env: Mapping[str, str] | None = None,
    ) -> AsyncCommandOutcome:
        """Build one ``bundle-bins`` Cargo target asynchronously."""
        plan = self._manifest.render(request, base_env=_to_env_map(env))
        return await self._transport(plan)

    async def run_bundle_bin_argv(
        self,
        argv: Sequence[str],
        *,
        env: Mapping[str, str] | None = None,
        deadline_secs: float = 3600.0,
    ) -> AsyncCommandOutcome:
        """Execute a manifest-rendered ``bundle-bins`` build argv asynchronously."""
        plan = SoldrInvocationPlan(
            operation="bundle-bin-build",
            argv=tuple(argv),
            cwd=None,
            policy=AsyncCommandPolicy(
                deadline_secs=deadline_secs,
                output_limits=OutputLimits(
                    max_stdout_bytes=64 * 1024 * 1024,
                    max_stderr_bytes=16 * 1024 * 1024,
                ),
                base_env=_to_env_map(env),
            ),
        )
        return await self._transport(plan)

    async def spawn_pep517_stream(
        self,
        request: MaturinPep517Request,
        *,
        env: Mapping[str, str] | None = None,
    ) -> AsyncCommandStream:
        """Spawn a live-streaming ``soldr maturin pep517`` invocation."""
        plan = self._manifest.render(request, base_env=_to_env_map(env))
        return await self._stream_transport(plan)

    async def acquire_build_lease(
        self,
        *,
        env: Mapping[str, str] | None = None,
        soldr: str = "soldr",
    ) -> StdinLeaseHandle:
        """Acquire an OS-backed ``soldr gc hold-build-lease`` stdin-pipe lease."""
        plan = self._manifest.render(
            HoldBuildLeaseRequest(soldr=soldr), base_env=_to_env_map(env)
        )
        return await self._lease_transport(plan)


@contextmanager
def hold_build_lease_sync(
    env: Mapping[str, str],
    *,
    client: AsyncSoldrClient | None = None,
    close_timeout_secs: float = 10.0,
) -> Generator[None, None, None]:
    """Synchronous PEP 517 edge wrapper holding an async OS stdin-pipe lease.

    Uses a private event loop so the yielded synchronous body (including nested
    ``asyncio.run(...)`` calls for bundle-bin builds) executes freely without
    conflicting with the lease's loop.
    """
    active_client = client or AsyncSoldrClient()
    loop = asyncio.new_event_loop()
    lease: StdinLeaseHandle | None = None
    try:
        lease = loop.run_until_complete(
            active_client.acquire_build_lease(env=_env.child_env(env))
        )
        yield
    finally:
        try:
            if lease is not None:
                loop.run_until_complete(lease.close(timeout_secs=close_timeout_secs))
        finally:
            loop.close()


async def _default_spawn_stream(
    cmd: Sequence[str],
    active_policy: AsyncCommandPolicy,
) -> AsyncCommandStream:
    return await AsyncCommandStream.spawn(cmd, policy=active_policy)


async def _pull_stream_chunk(
    stream: AsyncCommandStream,
    idle_timeout: float | None,
) -> _PulledChunk:
    try:
        chunk = (
            await stream.next_chunk()
            if idle_timeout is None
            else await asyncio.wait_for(stream.next_chunk(), timeout=idle_timeout)
        )
    except asyncio.TimeoutError:
        return _PulledChunk(timed_out=True, stream=None, data=b"")
    if chunk is None:
        return _PulledChunk(timed_out=False, stream=None, data=b"")
    return _PulledChunk(timed_out=False, stream=chunk.stream, data=chunk.data)


def _finish_relay_outcome(outcome: AsyncCommandOutcome) -> StreamRelayResult:
    if outcome.reason is TerminationReason.SPAWN_FAILED:
        if outcome.missing_executable:
            raise FileNotFoundError(outcome.spawn_error or "missing executable")
        raise OSError(outcome.spawn_error or "failed to spawn command")
    return StreamRelayResult(
        returncode=outcome.returncode,
        timed_out=False,
        relay_error=None,
        relays_complete=True,
    )


async def stream_command_relay_async(
    argv: Sequence[str],
    *,
    env: Mapping[str, str],
    idle_timeout: float | None,
    on_stdout: Callable[[bytes], None],
    on_stderr: Callable[[bytes], None],
    stream_factory: (
        Callable[[Sequence[str], AsyncCommandPolicy], Awaitable[AsyncCommandStream]]
        | None
    ) = None,
) -> StreamRelayResult:
    """Relay stdout/stderr chunks live over ``AsyncCommandStream`` with idle timeout."""
    policy = AsyncCommandPolicy(
        deadline_secs=86400.0 * 365.0,
        output_limits=OutputLimits(
            max_stdout_bytes=1024 * 1024 * 1024,
            max_stderr_bytes=1024 * 1024 * 1024,
        ),
        base_env=_to_env_map(env),
    )
    spawn = stream_factory or _default_spawn_stream
    stream = await spawn(argv, policy)
    try:
        while True:
            pulled = await _pull_stream_chunk(stream, idle_timeout)
            if pulled.timed_out:
                await stream.aclose()
                return StreamRelayResult(
                    returncode=None,
                    timed_out=True,
                    relay_error=None,
                    relays_complete=True,
                )
            if pulled.stream is None:
                break
            try:
                if pulled.stream is OutputStream.STDOUT:
                    on_stdout(pulled.data)
                else:
                    on_stderr(pulled.data)
            except Exception as error:  # pylint: disable=broad-exception-caught
                await stream.aclose()
                return StreamRelayResult(
                    returncode=None,
                    timed_out=False,
                    relay_error=error,
                    relays_complete=False,
                )
        return _finish_relay_outcome(await stream.finish())
    finally:
        await stream.aclose()
