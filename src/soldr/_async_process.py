"""Managed async subprocess transport for typed external tools (soldr#5548).

Provides single-deadline, cooperatively cancellable, bounded-memory async
execution and demand-driven streaming over ``asyncio.create_subprocess_exec``:

- Concurrent stdout/stderr draining with explicit byte limits and backpressure.
- Process-group isolation (``start_new_session=True`` on POSIX,
  ``CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW`` on Windows) and bounded
  descendant reaping on timeout, cancellation, output-limit overflow, or early
  stream close.
- Zero leaked tasks and preserved primary failure reason + partial output.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import asyncio
import contextlib
import os
import signal
import subprocess
import sys
import time
from collections import deque
from collections.abc import AsyncIterator, Sequence
from dataclasses import dataclass, field
from enum import Enum
from pathlib import Path

import soldr._env as _env
from soldr._env import EnvKey


class _HostOs(Enum):
    WINDOWS = "windows"
    POSIX = "posix"


# stringly: edge
def _detect_host_os() -> _HostOs:
    return _HostOs.WINDOWS if sys.platform == "win32" else _HostOs.POSIX


_HOST_OS = _detect_host_os()

DEFAULT_MAX_STDOUT_BYTES = 16 * 1024 * 1024
DEFAULT_MAX_STDERR_BYTES = 4 * 1024 * 1024
DEFAULT_READ_CHUNK_BYTES = 8 * 1024
DEFAULT_DEADLINE_SECS = 30.0
DEFAULT_CLEANUP_BUDGET_SECS = 2.0


class OutputStream(Enum):
    """Standard output stream identifier."""

    STDOUT = "stdout"
    STDERR = "stderr"


class TerminationReason(Enum):
    """Primary terminal outcome for one managed async subprocess invocation."""

    COMPLETED = "completed"
    TIMED_OUT = "timed-out"
    CANCELLED = "cancelled"
    OUTPUT_LIMIT_EXCEEDED = "output-limit-exceeded"
    SPAWN_FAILED = "spawn-failed"


class PipeDrainState(Enum):
    """Drain completion status for one captured pipe."""

    COMPLETE = "complete"
    PARTIAL = "partial"
    TRUNCATED = "truncated"


class CleanupState(Enum):
    """Process-tree cleanup verification status."""

    NOT_NEEDED = "not-needed"
    TREE_VERIFIED = "tree-verified"
    PROCESS_FALLBACK = "process-fallback"


class CancellationToken:
    """Loop-safe cooperative cancellation handle usable before or during a run."""

    def __init__(self) -> None:
        self._cancelled = False
        self._waiters: list[asyncio.Event] = []

    @property
    def is_cancelled(self) -> bool:
        return self._cancelled

    def cancel(self) -> None:
        if self._cancelled:
            return
        self._cancelled = True
        for event in self._waiters:
            event.set()
        self._waiters.clear()

    async def wait(self) -> None:
        if self._cancelled:
            return
        event = asyncio.Event()
        self._waiters.append(event)
        if self._cancelled:
            event.set()
            return
        try:
            await event.wait()
        finally:
            if event in self._waiters:
                self._waiters.remove(event)


@dataclass(frozen=True)
class OutputLimits:
    """Explicit stdout/stderr memory ceilings and chunk sizing."""

    max_stdout_bytes: int = DEFAULT_MAX_STDOUT_BYTES
    max_stderr_bytes: int = DEFAULT_MAX_STDERR_BYTES
    read_chunk_bytes: int = DEFAULT_READ_CHUNK_BYTES

    def effective_chunk_size(self) -> int:
        return max(256, self.read_chunk_bytes)


@dataclass(frozen=True)
class EnvOverride:
    """Single typed environment variable override or removal."""

    key: EnvKey
    value: str | None


@dataclass(frozen=True)
class AsyncCommandPolicy:
    """Typed execution policy for one async command invocation."""

    deadline_secs: float = DEFAULT_DEADLINE_SECS
    cleanup_budget_secs: float = DEFAULT_CLEANUP_BUDGET_SECS
    output_limits: OutputLimits = field(default_factory=OutputLimits)
    cancellation: CancellationToken | None = None
    env_overrides: tuple[EnvOverride, ...] = ()
    stdin_data: bytes | None = None

    def is_cancelled(self) -> bool:
        return self.cancellation is not None and self.cancellation.is_cancelled


@dataclass(frozen=True)
class PartialOutputStatus:
    """Partial-output and cleanup status preserved on every outcome."""

    stdout: PipeDrainState
    stderr: PipeDrainState
    cleanup: CleanupState


@dataclass(frozen=True)
class AsyncCommandOutcome:
    """Complete typed result of running one managed async command."""

    reason: TerminationReason
    returncode: int | None
    stdout: bytes
    stderr: bytes
    partial: PartialOutputStatus
    elapsed_secs: float
    exceeded_stream: OutputStream | None = None
    missing_executable: bool = False
    spawn_error: str | None = None


@dataclass(frozen=True)
class StreamChunk:
    """One bounded chunk yielded by ``AsyncCommandStream``."""

    stream: OutputStream
    data: bytes


async def _spawn_isolated(
    argv: Sequence[str],
    *,
    cwd: Path | None,
    policy: AsyncCommandPolicy,
) -> asyncio.subprocess.Process:
    cwd_str = str(cwd) if cwd is not None else None
    env_map = _env.child_env(
        values={
            override.key: override.value
            for override in policy.env_overrides
            if override.value is not None
        },
        remove=tuple(
            override.key for override in policy.env_overrides if override.value is None
        ),
    )
    stdin_mode = (
        asyncio.subprocess.PIPE
        if policy.stdin_data is not None
        else asyncio.subprocess.DEVNULL
    )
    if _HOST_OS is _HostOs.WINDOWS:
        create_new_group = getattr(subprocess, "CREATE_NEW_PROCESS_GROUP", 0)
        create_no_window = getattr(subprocess, "CREATE_NO_WINDOW", 0)
        return await asyncio.create_subprocess_exec(
            *argv,
            cwd=cwd_str,
            env=env_map,
            stdin=stdin_mode,
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.PIPE,
            creationflags=create_new_group | create_no_window,
        )
    return await asyncio.create_subprocess_exec(
        *argv,
        cwd=cwd_str,
        env=env_map,
        stdin=stdin_mode,
        stdout=asyncio.subprocess.PIPE,
        stderr=asyncio.subprocess.PIPE,
        start_new_session=True,
    )


def _kill_process_group_posix(pid: int, sig: int) -> bool:
    if pid <= 0:
        return False
    killpg = getattr(os, "killpg", None)
    if killpg is None:
        return False
    try:
        killpg(pid, sig)
    except ProcessLookupError:
        return True
    except PermissionError:
        return False
    return True


async def _terminate_tree_async(
    proc: asyncio.subprocess.Process,
    cleanup_budget_secs: float,
) -> CleanupState:
    """Terminate ``proc`` and its owned process group within ``cleanup_budget_secs``."""
    started = time.monotonic()
    pid = proc.pid
    if pid <= 0:
        return CleanupState.NOT_NEEDED

    if _HOST_OS is _HostOs.WINDOWS:
        return await _terminate_tree_windows(proc, pid, started, cleanup_budget_secs)

    sigterm = getattr(signal, "SIGTERM", 15)
    sigkill = getattr(signal, "SIGKILL", 9)
    term_ok = _kill_process_group_posix(pid, sigterm)
    grace = min(0.1, max(0.0, cleanup_budget_secs))
    reaped = False
    if grace > 0.0:
        try:
            await asyncio.wait_for(proc.wait(), timeout=grace)
            reaped = True
        except asyncio.TimeoutError:
            reaped = False
    # Always SIGKILL the process group even if the leader already exited: a
    # descendant may still hold inherited stdout/stderr pipes open.
    kill_ok = _kill_process_group_posix(pid, sigkill)
    verified = term_ok or kill_ok
    if not verified:
        with contextlib.suppress(ProcessLookupError):
            proc.kill()
    if not reaped:
        remaining = max(0.0, cleanup_budget_secs - (time.monotonic() - started))
        try:
            await asyncio.wait_for(proc.wait(), timeout=max(0.05, remaining))
        except asyncio.TimeoutError:
            verified = False
    return CleanupState.TREE_VERIFIED if verified else CleanupState.PROCESS_FALLBACK


async def _terminate_tree_windows(
    proc: asyncio.subprocess.Process,
    pid: int,
    started: float,
    cleanup_budget_secs: float,
) -> CleanupState:
    verified = True
    try:
        killer = await asyncio.create_subprocess_exec(
            "taskkill",
            "/PID",
            str(pid),
            "/T",
            "/F",
            stdin=asyncio.subprocess.DEVNULL,
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.PIPE,
        )
        remaining = max(0.1, cleanup_budget_secs - (time.monotonic() - started))
        await asyncio.wait_for(killer.communicate(), timeout=remaining)
    except (OSError, asyncio.TimeoutError):
        verified = False
        with contextlib.suppress(ProcessLookupError):
            proc.kill()
    remaining = max(0.05, cleanup_budget_secs - (time.monotonic() - started))
    try:
        await asyncio.wait_for(proc.wait(), timeout=remaining)
    except asyncio.TimeoutError:
        verified = False
    return CleanupState.TREE_VERIFIED if verified else CleanupState.PROCESS_FALLBACK


def _pre_cancelled_outcome(started: float) -> AsyncCommandOutcome:
    return AsyncCommandOutcome(
        reason=TerminationReason.CANCELLED,
        returncode=None,
        stdout=b"",
        stderr=b"",
        partial=PartialOutputStatus(
            stdout=PipeDrainState.PARTIAL,
            stderr=PipeDrainState.PARTIAL,
            cleanup=CleanupState.NOT_NEEDED,
        ),
        elapsed_secs=time.monotonic() - started,
    )


async def _cancel_tasks(tasks: Sequence[asyncio.Task[object]]) -> None:
    pending = [task for task in tasks if not task.done()]
    for task in pending:
        task.cancel()
    if pending:
        await asyncio.gather(*pending, return_exceptions=True)


def _spawn_failed_outcome(
    started: float, spawn_error: str, *, missing_executable: bool = False
) -> AsyncCommandOutcome:
    return AsyncCommandOutcome(
        reason=TerminationReason.SPAWN_FAILED,
        returncode=None,
        stdout=b"",
        stderr=b"",
        partial=PartialOutputStatus(
            stdout=PipeDrainState.PARTIAL,
            stderr=PipeDrainState.PARTIAL,
            cleanup=CleanupState.NOT_NEEDED,
        ),
        elapsed_secs=time.monotonic() - started,
        missing_executable=missing_executable,
        spawn_error=spawn_error,
    )


async def execute_async(
    argv: Sequence[str],
    *,
    cwd: Path | None = None,
    policy: AsyncCommandPolicy | None = None,
) -> AsyncCommandOutcome:
    """Execute ``argv`` asynchronously with bounded drains, deadline, and cleanup."""
    active_policy = policy or AsyncCommandPolicy()
    started = time.monotonic()
    deadline_at = started + max(0.0, active_policy.deadline_secs)

    if active_policy.is_cancelled():
        return _pre_cancelled_outcome(started)
    if not argv:
        return _spawn_failed_outcome(started, "empty command argv")

    try:
        proc = await _spawn_isolated(argv, cwd=cwd, policy=active_policy)
    except FileNotFoundError as exc:
        return _spawn_failed_outcome(started, str(exc), missing_executable=True)
    except OSError as exc:
        return _spawn_failed_outcome(started, str(exc))

    return await _supervise_buffered(proc, active_policy, started, deadline_at)


@dataclass
class _DrainTracker:
    stdout_buf: bytearray = field(default_factory=bytearray)
    stderr_buf: bytearray = field(default_factory=bytearray)
    overflow_stream: OutputStream | None = None
    overflow_event: asyncio.Event = field(default_factory=asyncio.Event)

    async def drain_pipe(
        self,
        reader: asyncio.StreamReader | None,
        stream: OutputStream,
        dest: bytearray,
        limit: int,
        chunk_size: int,
    ) -> PipeDrainState:
        if reader is None:
            return PipeDrainState.COMPLETE
        while True:
            chunk = await reader.read(chunk_size)
            if not chunk:
                return PipeDrainState.COMPLETE
            available = max(0, limit - len(dest))
            if len(chunk) > available:
                if available > 0:
                    dest.extend(chunk[:available])
                if self.overflow_stream is None:
                    self.overflow_stream = stream
                    self.overflow_event.set()
                return PipeDrainState.TRUNCATED
            dest.extend(chunk)


async def _wait_for_drainers(
    drainers: set[asyncio.Task[object]],
    overflow_task: asyncio.Task[bool],
    cancel_task: asyncio.Task[None] | None,
    deadline_at: float,
) -> TerminationReason | None:
    watchers: set[asyncio.Task[object]] = {overflow_task}  # type: ignore[assignment]
    if cancel_task is not None:
        watchers.add(cancel_task)  # type: ignore[arg-type]
    while drainers:
        remaining = deadline_at - time.monotonic()
        if remaining <= 0.0:
            return TerminationReason.TIMED_OUT
        done, _ = await asyncio.wait(
            drainers | watchers,
            timeout=remaining,
            return_when=asyncio.FIRST_COMPLETED,
        )
        if not done:
            return TerminationReason.TIMED_OUT
        if cancel_task is not None and cancel_task in done:
            return TerminationReason.CANCELLED
        if overflow_task in done:
            return TerminationReason.OUTPUT_LIMIT_EXCEEDED
        for finished in done:
            drainers.discard(finished)
    return None


def _task_drain_state(
    task: asyncio.Task[PipeDrainState], default: PipeDrainState
) -> PipeDrainState:
    if task.done() and not task.cancelled():
        return task.result()
    return default


async def _finish_buffered_wait(
    proc: asyncio.subprocess.Process,
    tracker: _DrainTracker,
    stdout_state: PipeDrainState,
    stderr_state: PipeDrainState,
    policy: AsyncCommandPolicy,
    started: float,
    deadline_at: float,
    cancel_task: asyncio.Task[None] | None,
    overflow_task: asyncio.Task[bool],
) -> AsyncCommandOutcome:
    wait_task = asyncio.create_task(proc.wait())
    wait_set: set[asyncio.Task[object]] = {wait_task}  # type: ignore[assignment]
    if cancel_task is not None:
        wait_set.add(cancel_task)  # type: ignore[arg-type]
    remaining = max(0.0, deadline_at - time.monotonic())
    done, _ = await asyncio.wait(
        wait_set,
        timeout=remaining,
        return_when=asyncio.FIRST_COMPLETED,
    )
    if wait_task in done:
        returncode = wait_task.result()
        await _cancel_tasks([t for t in (overflow_task, cancel_task) if t is not None])
        return AsyncCommandOutcome(
            reason=TerminationReason.COMPLETED,
            returncode=returncode,
            stdout=bytes(tracker.stdout_buf),
            stderr=bytes(tracker.stderr_buf),
            partial=PartialOutputStatus(
                stdout=stdout_state,
                stderr=stderr_state,
                cleanup=CleanupState.NOT_NEEDED,
            ),
            elapsed_secs=time.monotonic() - started,
        )

    reason = (
        TerminationReason.CANCELLED
        if cancel_task is not None and cancel_task in done
        else TerminationReason.TIMED_OUT
    )
    await _cancel_tasks(
        [t for t in (wait_task, overflow_task, cancel_task) if t is not None]
    )
    cleanup = await _terminate_tree_async(proc, policy.cleanup_budget_secs)
    return AsyncCommandOutcome(
        reason=reason,
        returncode=None,
        stdout=bytes(tracker.stdout_buf),
        stderr=bytes(tracker.stderr_buf),
        partial=PartialOutputStatus(
            stdout=stdout_state,
            stderr=stderr_state,
            cleanup=cleanup,
        ),
        elapsed_secs=time.monotonic() - started,
    )


async def _feed_stdin(
    writer: asyncio.StreamWriter | None, data: bytes
) -> PipeDrainState:
    if writer is None:
        return PipeDrainState.COMPLETE
    with contextlib.suppress(BrokenPipeError, ConnectionResetError, OSError):
        if data:
            writer.write(data)
            await writer.drain()
        writer.close()
        with contextlib.suppress(AttributeError):
            await writer.wait_closed()
    return PipeDrainState.COMPLETE


async def _supervise_buffered(
    proc: asyncio.subprocess.Process,
    policy: AsyncCommandPolicy,
    started: float,
    deadline_at: float,
) -> AsyncCommandOutcome:
    tracker = _DrainTracker()
    chunk_size = policy.output_limits.effective_chunk_size()
    stdout_task = asyncio.create_task(
        tracker.drain_pipe(
            proc.stdout,
            OutputStream.STDOUT,
            tracker.stdout_buf,
            policy.output_limits.max_stdout_bytes,
            chunk_size,
        )
    )
    stderr_task = asyncio.create_task(
        tracker.drain_pipe(
            proc.stderr,
            OutputStream.STDERR,
            tracker.stderr_buf,
            policy.output_limits.max_stderr_bytes,
            chunk_size,
        )
    )
    stdin_task = (
        asyncio.create_task(_feed_stdin(proc.stdin, policy.stdin_data))
        if policy.stdin_data is not None
        else None
    )
    overflow_task = asyncio.create_task(tracker.overflow_event.wait())
    cancel_task = (
        asyncio.create_task(policy.cancellation.wait())
        if policy.cancellation is not None
        else None
    )
    all_tasks = [
        t
        for t in (stdout_task, stderr_task, stdin_task, overflow_task, cancel_task)
        if t is not None
    ]

    try:
        drainers: set[asyncio.Task[object]] = {stdout_task, stderr_task}  # type: ignore[assignment]
        if stdin_task is not None:
            drainers.add(stdin_task)  # type: ignore[arg-type]
        abort_reason = await _wait_for_drainers(
            drainers, overflow_task, cancel_task, deadline_at
        )
        default_out = (
            PipeDrainState.COMPLETE if proc.stdout is None else PipeDrainState.PARTIAL
        )
        default_err = (
            PipeDrainState.COMPLETE if proc.stderr is None else PipeDrainState.PARTIAL
        )
        stdout_state = _task_drain_state(stdout_task, default_out)
        stderr_state = _task_drain_state(stderr_task, default_err)
        if abort_reason is not None:
            await _cancel_tasks(all_tasks)
            cleanup = await _terminate_tree_async(proc, policy.cleanup_budget_secs)
            if tracker.overflow_stream is OutputStream.STDOUT:
                stdout_state = PipeDrainState.TRUNCATED
            elif tracker.overflow_stream is OutputStream.STDERR:
                stderr_state = PipeDrainState.TRUNCATED
            return AsyncCommandOutcome(
                reason=abort_reason,
                returncode=None,
                stdout=bytes(tracker.stdout_buf),
                stderr=bytes(tracker.stderr_buf),
                partial=PartialOutputStatus(
                    stdout=stdout_state,
                    stderr=stderr_state,
                    cleanup=cleanup,
                ),
                elapsed_secs=time.monotonic() - started,
                exceeded_stream=tracker.overflow_stream,
            )
        return await _finish_buffered_wait(
            proc,
            tracker,
            stdout_state,
            stderr_state,
            policy,
            started,
            deadline_at,
            cancel_task,
            overflow_task,
        )
    except asyncio.CancelledError:
        await _cancel_tasks(all_tasks)
        await asyncio.shield(_terminate_tree_async(proc, policy.cleanup_budget_secs))
        raise


class AsyncCommandStream:
    """Demand-driven, drop/close-safe async subprocess output stream."""

    def __init__(
        self,
        proc: asyncio.subprocess.Process | None,
        policy: AsyncCommandPolicy,
        started: float,
        deadline_at: float,
        *,
        terminal: AsyncCommandOutcome | None = None,
    ) -> None:
        self._proc = proc
        self._policy = policy
        self._started = started
        self._deadline_at = deadline_at
        self._stdout_pipe = proc.stdout if proc is not None else None
        self._stderr_pipe = proc.stderr if proc is not None else None
        self._stdout_task: asyncio.Task[bytes] | None = None
        self._stderr_task: asyncio.Task[bytes] | None = None
        self._buffered_chunks: deque[StreamChunk] = deque()
        self._stdout_bytes = 0
        self._stderr_bytes = 0
        self._stdout_state = (
            PipeDrainState.PARTIAL
            if self._stdout_pipe is not None
            else PipeDrainState.COMPLETE
        )
        self._stderr_state = (
            PipeDrainState.PARTIAL
            if self._stderr_pipe is not None
            else PipeDrainState.COMPLETE
        )
        self._terminal = terminal
        self._finished = terminal is not None

    @classmethod
    async def spawn(
        cls,
        argv: Sequence[str],
        *,
        cwd: Path | None = None,
        policy: AsyncCommandPolicy | None = None,
    ) -> AsyncCommandStream:
        active_policy = policy or AsyncCommandPolicy()
        started = time.monotonic()
        deadline_at = started + max(0.0, active_policy.deadline_secs)
        if active_policy.is_cancelled():
            return cls(
                None,
                active_policy,
                started,
                deadline_at,
                terminal=_pre_cancelled_outcome(started),
            )
        if not argv:
            return cls(
                None,
                active_policy,
                started,
                deadline_at,
                terminal=AsyncCommandOutcome(
                    reason=TerminationReason.SPAWN_FAILED,
                    returncode=None,
                    stdout=b"",
                    stderr=b"",
                    partial=PartialOutputStatus(
                        stdout=PipeDrainState.PARTIAL,
                        stderr=PipeDrainState.PARTIAL,
                        cleanup=CleanupState.NOT_NEEDED,
                    ),
                    elapsed_secs=time.monotonic() - started,
                    spawn_error="empty command argv",
                ),
            )
        try:
            proc = await _spawn_isolated(argv, cwd=cwd, policy=active_policy)
        except FileNotFoundError as exc:
            return cls(
                None,
                active_policy,
                started,
                deadline_at,
                terminal=AsyncCommandOutcome(
                    reason=TerminationReason.SPAWN_FAILED,
                    returncode=None,
                    stdout=b"",
                    stderr=b"",
                    partial=PartialOutputStatus(
                        stdout=PipeDrainState.PARTIAL,
                        stderr=PipeDrainState.PARTIAL,
                        cleanup=CleanupState.NOT_NEEDED,
                    ),
                    elapsed_secs=time.monotonic() - started,
                    missing_executable=True,
                    spawn_error=str(exc),
                ),
            )
        except OSError as exc:
            return cls(
                None,
                active_policy,
                started,
                deadline_at,
                terminal=AsyncCommandOutcome(
                    reason=TerminationReason.SPAWN_FAILED,
                    returncode=None,
                    stdout=b"",
                    stderr=b"",
                    partial=PartialOutputStatus(
                        stdout=PipeDrainState.PARTIAL,
                        stderr=PipeDrainState.PARTIAL,
                        cleanup=CleanupState.NOT_NEEDED,
                    ),
                    elapsed_secs=time.monotonic() - started,
                    spawn_error=str(exc),
                ),
            )
        return cls(proc, active_policy, started, deadline_at)

    def __aiter__(self) -> AsyncIterator[StreamChunk]:
        return self._iterate()

    async def _iterate(self) -> AsyncIterator[StreamChunk]:
        while True:
            chunk = await self.next_chunk()
            if chunk is None:
                return
            yield chunk

    async def __aenter__(self) -> AsyncCommandStream:
        return self

    async def __aexit__(
        self,
        exc_type: type[BaseException] | None,
        exc: BaseException | None,
        tb: object,
    ) -> None:
        await self.aclose()

    async def _cancel_pending_pipe_tasks(self) -> None:
        pending: list[asyncio.Task[object]] = []
        if self._stdout_task is not None:
            pending.append(self._stdout_task)  # type: ignore[arg-type]
            self._stdout_task = None
        if self._stderr_task is not None:
            pending.append(self._stderr_task)  # type: ignore[arg-type]
            self._stderr_task = None
        if pending:
            await _cancel_tasks(pending)

    def _prepare_wait_tasks(
        self, chunk_size: int, cancel_task: asyncio.Task[None] | None
    ) -> list[asyncio.Task[object]]:
        if self._stdout_task is None and self._stdout_pipe is not None:
            self._stdout_task = asyncio.create_task(self._stdout_pipe.read(chunk_size))
        if self._stderr_task is None and self._stderr_pipe is not None:
            self._stderr_task = asyncio.create_task(self._stderr_pipe.read(chunk_size))
        tasks: list[asyncio.Task[object]] = []
        if self._stdout_task is not None:
            tasks.append(self._stdout_task)  # type: ignore[arg-type]
        if self._stderr_task is not None:
            tasks.append(self._stderr_task)  # type: ignore[arg-type]
        if cancel_task is not None:
            tasks.append(cancel_task)  # type: ignore[arg-type]
        return tasks

    async def _drain_done_pipe_tasks(self, done: set[asyncio.Task[object]]) -> None:
        """Process every completed pipe read deterministically (stdout then stderr)."""
        stdout_data: bytes | None = None
        stderr_data: bytes | None = None
        if self._stdout_task is not None and self._stdout_task in done:
            stdout_data = self._stdout_task.result()
            self._stdout_task = None
        if self._stderr_task is not None and self._stderr_task in done:
            stderr_data = self._stderr_task.result()
            self._stderr_task = None

        if stdout_data is not None:
            emitted = await self._handle_stream_bytes(OutputStream.STDOUT, stdout_data)
            if self._terminal is not None:
                return
            if emitted is not None:
                self._buffered_chunks.append(emitted)
        if stderr_data is not None:
            emitted = await self._handle_stream_bytes(OutputStream.STDERR, stderr_data)
            if self._terminal is not None:
                return
            if emitted is not None:
                self._buffered_chunks.append(emitted)

    async def _handle_stream_bytes(
        self, stream: OutputStream, data: bytes
    ) -> StreamChunk | None:
        if stream is OutputStream.STDOUT:
            if not data:
                self._stdout_pipe = None
                self._stdout_state = PipeDrainState.COMPLETE
                return None
            if (
                self._stdout_bytes + len(data)
                > self._policy.output_limits.max_stdout_bytes
            ):
                self._stdout_state = PipeDrainState.TRUNCATED
                await self._abort(
                    TerminationReason.OUTPUT_LIMIT_EXCEEDED,
                    exceeded_stream=OutputStream.STDOUT,
                )
                return None
            self._stdout_bytes += len(data)
            return StreamChunk(stream=OutputStream.STDOUT, data=data)

        if not data:
            self._stderr_pipe = None
            self._stderr_state = PipeDrainState.COMPLETE
            return None
        if self._stderr_bytes + len(data) > self._policy.output_limits.max_stderr_bytes:
            self._stderr_state = PipeDrainState.TRUNCATED
            await self._abort(
                TerminationReason.OUTPUT_LIMIT_EXCEEDED,
                exceeded_stream=OutputStream.STDERR,
            )
            return None
        self._stderr_bytes += len(data)
        return StreamChunk(stream=OutputStream.STDERR, data=data)

    async def _wait_next_pipe_event(
        self, chunk_size: int, remaining: float
    ) -> set[asyncio.Task[object]] | None:
        """Await the next pipe read or cancellation/timeout; abort on timeout/cancel."""
        cancel_task = (
            asyncio.create_task(self._policy.cancellation.wait())
            if self._policy.cancellation is not None
            else None
        )
        wait_tasks = self._prepare_wait_tasks(chunk_size, cancel_task)
        try:
            done, _ = await asyncio.wait(
                wait_tasks,
                timeout=remaining,
                return_when=asyncio.FIRST_COMPLETED,
            )
        except asyncio.CancelledError:
            if cancel_task is not None:
                await _cancel_tasks([cancel_task])
            await self._cancel_pending_pipe_tasks()
            await asyncio.shield(self.aclose())
            raise

        if cancel_task is not None and cancel_task not in done:
            await _cancel_tasks([cancel_task])
        if not done:
            await self._abort(TerminationReason.TIMED_OUT)
            return None
        if cancel_task is not None and cancel_task in done:
            await self._abort(TerminationReason.CANCELLED)
            return None
        return done

    async def next_chunk(self) -> StreamChunk | None:
        """Pull the next bounded chunk directly from stdout/stderr."""
        if self._terminal is not None:
            return None
        if self._buffered_chunks:
            return self._buffered_chunks.popleft()
        chunk_size = self._policy.output_limits.effective_chunk_size()
        while self._stdout_pipe is not None or self._stderr_pipe is not None:
            if self._policy.is_cancelled():
                await self._abort(TerminationReason.CANCELLED)
                return None
            remaining = self._deadline_at - time.monotonic()
            if remaining <= 0.0:
                await self._abort(TerminationReason.TIMED_OUT)
                return None

            done = await self._wait_next_pipe_event(chunk_size, remaining)
            if done is None:
                return None
            await self._drain_done_pipe_tasks(done)
            if self._terminal is not None:
                return None
            if self._buffered_chunks:
                return self._buffered_chunks.popleft()
        return None

    async def _abort(
        self,
        reason: TerminationReason,
        *,
        exceeded_stream: OutputStream | None = None,
    ) -> None:
        if self._terminal is not None:
            return
        await self._cancel_pending_pipe_tasks()
        self._buffered_chunks.clear()
        cleanup = (
            await _terminate_tree_async(self._proc, self._policy.cleanup_budget_secs)
            if self._proc is not None
            else CleanupState.NOT_NEEDED
        )
        self._stdout_pipe = None
        self._stderr_pipe = None
        self._finished = True
        self._terminal = AsyncCommandOutcome(
            reason=reason,
            returncode=None,
            stdout=b"",
            stderr=b"",
            partial=PartialOutputStatus(
                stdout=self._stdout_state,
                stderr=self._stderr_state,
                cleanup=cleanup,
            ),
            elapsed_secs=time.monotonic() - self._started,
            exceeded_stream=exceeded_stream,
        )

    async def aclose(self) -> None:
        """Terminate and reap any live process owned by this stream."""
        await self._cancel_pending_pipe_tasks()
        if not self._finished and self._proc is not None:
            await self._abort(TerminationReason.CANCELLED)

    async def finish(self) -> AsyncCommandOutcome:
        """Drain remaining chunks and await final process exit under deadline."""
        while await self.next_chunk() is not None:
            pass
        if self._terminal is not None:
            return self._terminal
        assert self._proc is not None
        remaining = max(0.0, self._deadline_at - time.monotonic())
        wait_task = asyncio.create_task(self._proc.wait())
        cancel_task = (
            asyncio.create_task(self._policy.cancellation.wait())
            if self._policy.cancellation is not None
            else None
        )
        watch: set[asyncio.Task[object]] = {wait_task}  # type: ignore[assignment]
        if cancel_task is not None:
            watch.add(cancel_task)  # type: ignore[arg-type]
        done, _ = await asyncio.wait(
            watch,
            timeout=remaining,
            return_when=asyncio.FIRST_COMPLETED,
        )
        if wait_task in done:
            returncode = wait_task.result()
            if cancel_task is not None:
                await _cancel_tasks([cancel_task])
            self._finished = True
            self._terminal = AsyncCommandOutcome(
                reason=TerminationReason.COMPLETED,
                returncode=returncode,
                stdout=b"",
                stderr=b"",
                partial=PartialOutputStatus(
                    stdout=self._stdout_state,
                    stderr=self._stderr_state,
                    cleanup=CleanupState.NOT_NEEDED,
                ),
                elapsed_secs=time.monotonic() - self._started,
            )
            return self._terminal
        reason = (
            TerminationReason.CANCELLED
            if cancel_task is not None and cancel_task in done
            else TerminationReason.TIMED_OUT
        )
        await _cancel_tasks([t for t in (wait_task, cancel_task) if t is not None])
        await self._abort(reason)
        assert self._terminal is not None
        return self._terminal
