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
from typing import BinaryIO, cast

import soldr._env as _env
from soldr._env import EnvKey, EnvMap


class _HostOs(Enum):
    WINDOWS = "windows"
    POSIX = "posix"


# stringly: edge
def _detect_host_os() -> _HostOs:
    return _HostOs.WINDOWS if sys.platform == "win32" else _HostOs.POSIX


_HOST_OS = _detect_host_os()


DEFAULT_DEADLINE_SECS = 30.0
DEFAULT_CLEANUP_BUDGET_SECS = 2.0


class OutputStream(Enum):
    """Standard output stream identifier."""

    STDOUT = "stdout"
    STDERR = "stderr"


class StdioMode(Enum):
    """Subprocess standard I/O wiring mode."""

    CAPTURE = "capture"
    MERGE_STDERR = "merge-stderr"
    INHERIT = "inherit"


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
        try:
            if not self._cancelled:
                await event.wait()
        finally:
            with contextlib.suppress(ValueError):
                self._waiters.remove(event)


@dataclass(frozen=True)
class OutputLimits:
    """Explicit stdout/stderr memory ceilings and chunk sizing."""

    max_stdout_bytes: int = 16 * 1024 * 1024
    max_stderr_bytes: int = 4 * 1024 * 1024
    read_chunk_bytes: int = 8 * 1024

    def effective_chunk_size(self) -> int:
        return max(256, self.read_chunk_bytes)


DEFAULT_OUTPUT_LIMITS = OutputLimits()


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
    output_limits: OutputLimits = DEFAULT_OUTPUT_LIMITS
    cancellation: CancellationToken | None = None
    env_overrides: tuple[EnvOverride, ...] = ()
    base_env: EnvMap | None = None
    stdin_data: bytes | None = None

    @property
    def env(self) -> EnvMap | None:
        return self.base_env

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


@dataclass(frozen=True)
class _SpawnOpts:
    cwd: Path | None = None
    stdin_bytes: bytes | None = None
    stdio_mode: StdioMode = StdioMode.CAPTURE
    stdout_path: Path | None = None
    stderr_path: Path | None = None
    stdin_pipe: bool = False
    stdin_fd: int | None = None
    stdout_fd: int | None = None


@dataclass(frozen=True)
class _StdioHandles:
    stdin: int | None
    stdout: int | BinaryIO | None
    stderr: int | BinaryIO | None


@dataclass(frozen=True)
class _SpawnAttempt:
    proc: asyncio.subprocess.Process | None = None
    early: AsyncCommandOutcome | None = None


@dataclass(frozen=True)
class _ExitResult:
    reason: TerminationReason
    returncode: int | None = None


def _resolve_stdio(stack: contextlib.ExitStack, opts: _SpawnOpts) -> _StdioHandles:
    isolated = opts.stdio_mode is not StdioMode.INHERIT
    if opts.stdin_fd is not None:
        stdin_arg: int | None = opts.stdin_fd
    else:
        stdin_arg = (
            asyncio.subprocess.PIPE
            if opts.stdin_bytes is not None or opts.stdin_pipe
            else (asyncio.subprocess.DEVNULL if isolated else None)
        )
    if opts.stdout_fd is not None:
        stdout_arg: int | BinaryIO | None = opts.stdout_fd
    elif opts.stdout_path is not None:
        stdout_arg = stack.enter_context(opts.stdout_path.open("wb"))
    else:
        stdout_arg = asyncio.subprocess.PIPE if isolated else None
    if opts.stderr_path is not None:
        stderr_arg: int | BinaryIO | None = stack.enter_context(
            opts.stderr_path.open("wb")
        )
    elif opts.stdio_mode is StdioMode.MERGE_STDERR:
        stderr_arg = asyncio.subprocess.STDOUT
    else:
        stderr_arg = asyncio.subprocess.PIPE if isolated else None
    return _StdioHandles(stdin=stdin_arg, stdout=stdout_arg, stderr=stderr_arg)


# stringly: edge
def _has_process_groups() -> bool:
    """POSIX only: ``os.killpg`` and process groups do not exist on Windows."""
    return sys.platform != "win32"


# stringly: edge
def _sigkill_number() -> int:
    """SIGKILL, or the POSIX number where Windows has no such signal (kept as before)."""
    return 9 if sys.platform == "win32" else signal.SIGKILL


# stringly: edge
def _windows_creation_flags(isolated: bool) -> int:
    """Creation flags for a Windows child: its own group, and no console window."""
    if not isolated or sys.platform != "win32":
        return 0
    return subprocess.CREATE_NEW_PROCESS_GROUP | subprocess.CREATE_NO_WINDOW


async def _spawn_isolated(
    argv: Sequence[str], policy: AsyncCommandPolicy, opts: _SpawnOpts
) -> asyncio.subprocess.Process:
    cwd_str = str(opts.cwd) if opts.cwd is not None else None
    env_map = _env.child_env(
        base=policy.base_env,
        values={
            ov.key: ov.value for ov in policy.env_overrides if ov.value is not None
        },
        remove=tuple(ov.key for ov in policy.env_overrides if ov.value is None),
    )
    isolated = opts.stdio_mode is not StdioMode.INHERIT
    with contextlib.ExitStack() as stack:
        io = _resolve_stdio(stack, opts)
        if _HOST_OS is _HostOs.WINDOWS:
            flags = _windows_creation_flags(isolated)
            return await asyncio.create_subprocess_exec(
                *argv,
                cwd=cwd_str,
                env=env_map,
                stdin=io.stdin,
                stdout=io.stdout,
                stderr=io.stderr,
                creationflags=flags,
            )
        return await asyncio.create_subprocess_exec(
            *argv,
            cwd=cwd_str,
            env=env_map,
            stdin=io.stdin,
            stdout=io.stdout,
            stderr=io.stderr,
            start_new_session=isolated,
        )


async def _write_stdin_async(writer: asyncio.StreamWriter | None, data: bytes) -> None:
    """Deliver ``data`` to child stdin with backpressure and EOF without hanging."""
    if writer is None:
        return
    try:
        for offset in range(0, len(data), 64 * 1024):
            writer.write(data[offset : offset + 64 * 1024])
            await writer.drain()
        if writer.can_write_eof():
            writer.write_eof()
    except (BrokenPipeError, ConnectionResetError, OSError):
        pass
    finally:
        with contextlib.suppress(BrokenPipeError, ConnectionResetError, OSError):
            writer.close()
            await writer.wait_closed()


def _kill_process_group_posix(pid: int, sig: int) -> bool:
    # os.killpg does not exist on Windows.
    if not _has_process_groups() or pid <= 0:
        return False
    try:
        os.killpg(pid, sig)
        return True
    except ProcessLookupError:
        return True
    except PermissionError:
        return False


async def _group_exited(pid: int, deadline: float) -> bool:
    """Allow the OS to reap descendants before reporting verified cleanup."""
    if not _has_process_groups():
        return False
    while True:
        try:
            os.killpg(pid, 0)
        except ProcessLookupError:
            return True
        except PermissionError:
            return False
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            return False
        await asyncio.sleep(min(0.01, remaining))


async def _terminate_tree_async(
    proc: asyncio.subprocess.Process,
    cleanup_budget_secs: float,
    *,
    isolated_group: bool = True,
) -> CleanupState:
    """Terminate ``proc`` and its owned process group within ``cleanup_budget_secs``."""
    started = time.monotonic()
    pid = proc.pid
    if pid <= 0:
        return CleanupState.NOT_NEEDED

    if _HOST_OS is _HostOs.WINDOWS:
        return await _terminate_tree_windows(proc, pid, started, cleanup_budget_secs)

    sigterm = signal.SIGTERM
    sigkill = _sigkill_number()
    if isolated_group:
        _kill_process_group_posix(pid, sigterm)
    else:
        with contextlib.suppress(ProcessLookupError):
            proc.terminate()
    grace = min(0.1, max(0.0, cleanup_budget_secs))
    reaped = False
    if grace > 0.0:
        with contextlib.suppress(asyncio.TimeoutError):
            await asyncio.wait_for(proc.wait(), timeout=grace)
            reaped = True
    # Always SIGKILL the process group even if the leader already exited: a
    # descendant may still hold inherited stdout/stderr pipes open.
    if isolated_group:
        verified = _kill_process_group_posix(pid, sigkill)
        if not verified:
            with contextlib.suppress(ProcessLookupError):
                proc.kill()
    else:
        verified = False
        if not reaped:
            with contextlib.suppress(ProcessLookupError):
                proc.kill()
    if not reaped:
        remaining = max(0.0, cleanup_budget_secs - (time.monotonic() - started))
        try:
            await asyncio.wait_for(proc.wait(), timeout=max(0.05, remaining))
        except asyncio.TimeoutError:
            verified = False
    verified = verified and await _group_exited(pid, started + cleanup_budget_secs)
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
        await asyncio.wait_for(
            killer.communicate(),
            timeout=max(0.1, cleanup_budget_secs - (time.monotonic() - started)),
        )
    except (OSError, asyncio.TimeoutError):
        verified = False
        with contextlib.suppress(ProcessLookupError):
            proc.kill()
    try:
        await asyncio.wait_for(
            proc.wait(),
            timeout=max(0.05, cleanup_budget_secs - (time.monotonic() - started)),
        )
    except asyncio.TimeoutError:
        verified = False
    return CleanupState.TREE_VERIFIED if verified else CleanupState.PROCESS_FALLBACK


def _make_outcome(
    reason: TerminationReason,
    started: float,
    *,
    returncode: int | None = None,
    stdout: bytes = b"",
    stderr: bytes = b"",
    stdout_state: PipeDrainState = PipeDrainState.PARTIAL,
    stderr_state: PipeDrainState = PipeDrainState.PARTIAL,
    cleanup: CleanupState = CleanupState.NOT_NEEDED,
    exceeded_stream: OutputStream | None = None,
    missing_executable: bool = False,
    spawn_error: str | None = None,
) -> AsyncCommandOutcome:
    return AsyncCommandOutcome(
        reason=reason,
        returncode=returncode,
        stdout=stdout,
        stderr=stderr,
        partial=PartialOutputStatus(
            stdout=stdout_state, stderr=stderr_state, cleanup=cleanup
        ),
        elapsed_secs=time.monotonic() - started,
        exceeded_stream=exceeded_stream,
        missing_executable=missing_executable,
        spawn_error=spawn_error,
    )


def _pre_cancelled_outcome(started: float) -> AsyncCommandOutcome:
    return _make_outcome(TerminationReason.CANCELLED, started)


def _spawn_failed_outcome(
    started: float, error: str, *, missing_executable: bool = False
) -> AsyncCommandOutcome:
    return _make_outcome(
        TerminationReason.SPAWN_FAILED,
        started,
        missing_executable=missing_executable,
        spawn_error=error,
    )


async def _cancel_tasks(tasks: Sequence[asyncio.Task[object]]) -> None:
    pending = [task for task in tasks if not task.done()]
    for task in pending:
        task.cancel()
    if pending:
        await asyncio.gather(*pending, return_exceptions=True)


async def _spawn_checked(
    argv: Sequence[str],
    policy: AsyncCommandPolicy,
    started: float,
    opts: _SpawnOpts,
) -> _SpawnAttempt:
    if policy.is_cancelled():
        return _SpawnAttempt(early=_pre_cancelled_outcome(started))
    if not argv:
        return _SpawnAttempt(early=_spawn_failed_outcome(started, "empty command argv"))
    try:
        return _SpawnAttempt(proc=await _spawn_isolated(argv, policy, opts))
    except FileNotFoundError as exc:
        return _SpawnAttempt(
            early=_spawn_failed_outcome(started, str(exc), missing_executable=True)
        )
    except OSError as exc:
        return _SpawnAttempt(early=_spawn_failed_outcome(started, str(exc)))


async def execute_async(
    argv: Sequence[str],
    *,
    cwd: Path | None = None,
    policy: AsyncCommandPolicy | None = None,
    stdin_bytes: bytes | None = None,
    stdio_mode: StdioMode = StdioMode.CAPTURE,
    stdout_path: Path | None = None,
    stderr_path: Path | None = None,
) -> AsyncCommandOutcome:
    """Execute ``argv`` asynchronously with bounded drains, deadline, and cleanup."""
    active_policy = policy or AsyncCommandPolicy()
    started = time.monotonic()
    deadline_at = started + max(0.0, active_policy.deadline_secs)
    effective_stdin = (
        stdin_bytes if stdin_bytes is not None else active_policy.stdin_data
    )
    opts = _SpawnOpts(cwd, effective_stdin, stdio_mode, stdout_path, stderr_path)
    attempt = await _spawn_checked(argv, active_policy, started, opts)
    if attempt.early is not None or attempt.proc is None:
        assert attempt.early is not None
        return attempt.early
    return await _supervise_buffered(
        attempt.proc, active_policy, started, deadline_at, opts=opts
    )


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
        while chunk := await reader.read(chunk_size):
            available = max(0, limit - len(dest))
            if len(chunk) > available:
                if available > 0:
                    dest.extend(chunk[:available])
                if self.overflow_stream is None:
                    self.overflow_stream = stream
                    self.overflow_event.set()
                return PipeDrainState.TRUNCATED
            dest.extend(chunk)
        return PipeDrainState.COMPLETE


async def _wait_for_drainers(
    drainers: set[asyncio.Task[object]],
    overflow_task: asyncio.Task[bool],
    cancel_task: asyncio.Task[None] | None,
    deadline_at: float,
) -> TerminationReason | None:
    watchers: set[asyncio.Task[object]] = {cast(asyncio.Task[object], overflow_task)}
    if cancel_task is not None:
        watchers.add(cast(asyncio.Task[object], cancel_task))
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
    return task.result() if task.done() and not task.cancelled() else default


async def _await_process_exit(
    proc: asyncio.subprocess.Process,
    deadline_at: float,
    cancel_task: asyncio.Task[None] | None,
) -> _ExitResult:
    wait_task = asyncio.create_task(proc.wait())
    watch: set[asyncio.Task[object]] = {cast(asyncio.Task[object], wait_task)}
    if cancel_task is not None:
        watch.add(cast(asyncio.Task[object], cancel_task))
    done, _ = await asyncio.wait(
        watch,
        timeout=max(0.0, deadline_at - time.monotonic()),
        return_when=asyncio.FIRST_COMPLETED,
    )
    if wait_task in done:
        return _ExitResult(TerminationReason.COMPLETED, wait_task.result())
    await _cancel_tasks([wait_task])
    if cancel_task is not None and cancel_task in done:
        return _ExitResult(TerminationReason.CANCELLED)
    return _ExitResult(TerminationReason.TIMED_OUT)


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
    *,
    isolated_group: bool = True,
) -> AsyncCommandOutcome:
    exit_res = await _await_process_exit(proc, deadline_at, cancel_task)
    await _cancel_tasks([t for t in (overflow_task, cancel_task) if t is not None])
    cleanup = (
        CleanupState.NOT_NEEDED
        if exit_res.reason is TerminationReason.COMPLETED
        else await _terminate_tree_async(
            proc, policy.cleanup_budget_secs, isolated_group=isolated_group
        )
    )
    return _make_outcome(
        exit_res.reason,
        started,
        returncode=exit_res.returncode,
        stdout=bytes(tracker.stdout_buf),
        stderr=bytes(tracker.stderr_buf),
        stdout_state=stdout_state,
        stderr_state=stderr_state,
        cleanup=cleanup,
    )


async def _supervise_buffered(
    proc: asyncio.subprocess.Process,
    policy: AsyncCommandPolicy,
    started: float,
    deadline_at: float,
    *,
    opts: _SpawnOpts,
) -> AsyncCommandOutcome:
    isolated_group = opts.stdio_mode is not StdioMode.INHERIT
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
        asyncio.create_task(_write_stdin_async(proc.stdin, opts.stdin_bytes))
        if opts.stdin_bytes is not None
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
        drainers: set[asyncio.Task[object]] = {
            cast(asyncio.Task[object], stdout_task),
            cast(asyncio.Task[object], stderr_task),
        }
        if stdin_task is not None:
            drainers.add(cast(asyncio.Task[object], stdin_task))
        abort_reason = await _wait_for_drainers(
            drainers, overflow_task, cancel_task, deadline_at
        )
        stdout_state = _task_drain_state(
            stdout_task,
            PipeDrainState.COMPLETE if proc.stdout is None else PipeDrainState.PARTIAL,
        )
        stderr_state = _task_drain_state(
            stderr_task,
            PipeDrainState.COMPLETE if proc.stderr is None else PipeDrainState.PARTIAL,
        )
        if abort_reason is not None:
            await _cancel_tasks(all_tasks)
            cleanup = await _terminate_tree_async(
                proc, policy.cleanup_budget_secs, isolated_group=isolated_group
            )
            if tracker.overflow_stream is OutputStream.STDOUT:
                stdout_state = PipeDrainState.TRUNCATED
            elif tracker.overflow_stream is OutputStream.STDERR:
                stderr_state = PipeDrainState.TRUNCATED
            return _make_outcome(
                abort_reason,
                started,
                stdout=bytes(tracker.stdout_buf),
                stderr=bytes(tracker.stderr_buf),
                stdout_state=stdout_state,
                stderr_state=stderr_state,
                cleanup=cleanup,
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
            isolated_group=isolated_group,
        )
    except asyncio.CancelledError:
        await _cancel_tasks(all_tasks)
        await asyncio.shield(
            _terminate_tree_async(
                proc, policy.cleanup_budget_secs, isolated_group=isolated_group
            )
        )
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
        stdin_bytes: bytes | None = None,
        isolated_group: bool = True,
    ) -> None:
        self._proc = proc
        self._policy = policy
        self._started = started
        self._deadline_at = deadline_at
        self._isolated_group = isolated_group
        self._stdout_pipe = proc.stdout if proc is not None else None
        self._stderr_pipe = proc.stderr if proc is not None else None
        self._stdout_task: asyncio.Task[bytes] | None = None
        self._stderr_task: asyncio.Task[bytes] | None = None
        self._stdin_task: asyncio.Task[None] | None = (
            asyncio.create_task(_write_stdin_async(proc.stdin, stdin_bytes))
            if proc is not None and stdin_bytes is not None
            else None
        )
        self._buffered_chunks: deque[StreamChunk] = deque()
        self._stdout_bytes = 0
        self._stderr_bytes = 0
        self._stdout_state = (
            PipeDrainState.PARTIAL if self._stdout_pipe else PipeDrainState.COMPLETE
        )
        self._stderr_state = (
            PipeDrainState.PARTIAL if self._stderr_pipe else PipeDrainState.COMPLETE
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
        stdin_bytes: bytes | None = None,
        stdio_mode: StdioMode = StdioMode.CAPTURE,
    ) -> AsyncCommandStream:
        active_policy = policy or AsyncCommandPolicy()
        started = time.monotonic()
        deadline_at = started + max(0.0, active_policy.deadline_secs)
        effective_stdin = (
            stdin_bytes if stdin_bytes is not None else active_policy.stdin_data
        )
        opts = _SpawnOpts(cwd=cwd, stdin_bytes=effective_stdin, stdio_mode=stdio_mode)
        attempt = await _spawn_checked(argv, active_policy, started, opts)
        if attempt.early is not None:
            return cls(
                None, active_policy, started, deadline_at, terminal=attempt.early
            )
        return cls(
            attempt.proc,
            active_policy,
            started,
            deadline_at,
            stdin_bytes=effective_stdin,
            isolated_group=stdio_mode is not StdioMode.INHERIT,
        )

    def __aiter__(self) -> AsyncIterator[StreamChunk]:
        return self._iterate()

    async def _iterate(self) -> AsyncIterator[StreamChunk]:
        while (chunk := await self.next_chunk()) is not None:
            yield chunk

    async def __aenter__(self) -> AsyncCommandStream:
        return self

    async def __aexit__(self, *_exc: object) -> None:
        await self.aclose()

    async def _cancel_pending_pipe_tasks(self, *, include_stdin: bool = False) -> None:
        tasks: list[asyncio.Task[object]] = [
            cast(asyncio.Task[object], t)
            for t in (
                self._stdout_task,
                self._stderr_task,
                self._stdin_task if include_stdin else None,
            )
            if t is not None
        ]
        self._stdout_task = self._stderr_task = None
        if include_stdin:
            self._stdin_task = None
        if tasks:
            await _cancel_tasks(tasks)

    def _prepare_wait_tasks(
        self, chunk_size: int, cancel_task: asyncio.Task[None] | None
    ) -> list[asyncio.Task[object]]:
        if self._stdout_task is None and self._stdout_pipe is not None:
            self._stdout_task = asyncio.create_task(self._stdout_pipe.read(chunk_size))
        if self._stderr_task is None and self._stderr_pipe is not None:
            self._stderr_task = asyncio.create_task(self._stderr_pipe.read(chunk_size))
        return [
            cast(asyncio.Task[object], t)
            for t in (self._stdout_task, self._stderr_task, cancel_task)
            if t is not None
        ]

    async def _drain_done_pipe_tasks(self, done: set[asyncio.Task[object]]) -> None:
        """Process every completed pipe read deterministically (stdout then stderr)."""
        ready: list[StreamChunk] = []
        if self._stdout_task is not None and self._stdout_task in done:
            ready.append(StreamChunk(OutputStream.STDOUT, self._stdout_task.result()))
            self._stdout_task = None
        if self._stderr_task is not None and self._stderr_task in done:
            ready.append(StreamChunk(OutputStream.STDERR, self._stderr_task.result()))
            self._stderr_task = None
        for item in ready:
            emitted = await self._handle_stream_bytes(item.stream, item.data)
            if self._terminal is not None:
                return
            if emitted is not None:
                self._buffered_chunks.append(emitted)

    def _reset_stream(self, stream: OutputStream, state: PipeDrainState) -> None:
        if stream is OutputStream.STDOUT:
            self._stdout_pipe, self._stdout_state = None, state
        else:
            self._stderr_pipe, self._stderr_state = None, state

    async def _handle_stream_bytes(
        self, stream: OutputStream, data: bytes
    ) -> StreamChunk | None:
        if not data:
            self._reset_stream(stream, PipeDrainState.COMPLETE)
            return None
        is_out = stream is OutputStream.STDOUT
        current = self._stdout_bytes if is_out else self._stderr_bytes
        limit = (
            self._policy.output_limits.max_stdout_bytes
            if is_out
            else self._policy.output_limits.max_stderr_bytes
        )
        if current + len(data) > limit:
            self._reset_stream(stream, PipeDrainState.TRUNCATED)
            await self._abort(
                TerminationReason.OUTPUT_LIMIT_EXCEEDED, exceeded_stream=stream
            )
            return None
        if is_out:
            self._stdout_bytes += len(data)
        else:
            self._stderr_bytes += len(data)
        return StreamChunk(stream=stream, data=data)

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
        if not done or (cancel_task is not None and cancel_task in done):
            await self._abort(
                TerminationReason.CANCELLED
                if cancel_task is not None and cancel_task in done
                else TerminationReason.TIMED_OUT
            )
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
        await self._cancel_pending_pipe_tasks(include_stdin=True)
        self._buffered_chunks.clear()
        cleanup = (
            await _terminate_tree_async(
                self._proc,
                self._policy.cleanup_budget_secs,
                isolated_group=self._isolated_group,
            )
            if self._proc is not None
            else CleanupState.NOT_NEEDED
        )
        self._stdout_pipe = self._stderr_pipe = None
        self._finished = True
        self._terminal = _make_outcome(
            reason,
            self._started,
            stdout_state=self._stdout_state,
            stderr_state=self._stderr_state,
            cleanup=cleanup,
            exceeded_stream=exceeded_stream,
        )

    async def aclose(self) -> None:
        """Terminate and reap any live process owned by this stream."""
        await self._cancel_pending_pipe_tasks(include_stdin=True)
        if not self._finished and self._proc is not None:
            await self._abort(TerminationReason.CANCELLED)

    async def finish(self) -> AsyncCommandOutcome:
        """Drain remaining chunks and await final process exit under deadline."""
        while await self.next_chunk() is not None:
            pass
        if self._stdin_task is not None:
            await _cancel_tasks([cast(asyncio.Task[object], self._stdin_task)])
            self._stdin_task = None
        if self._terminal is not None:
            return self._terminal
        assert self._proc is not None
        cancel_task = (
            asyncio.create_task(self._policy.cancellation.wait())
            if self._policy.cancellation is not None
            else None
        )
        exit_res = await _await_process_exit(self._proc, self._deadline_at, cancel_task)
        if cancel_task is not None:
            await _cancel_tasks([cancel_task])
        if exit_res.reason is TerminationReason.COMPLETED:
            self._finished = True
            self._terminal = _make_outcome(
                TerminationReason.COMPLETED,
                self._started,
                returncode=exit_res.returncode,
                stdout_state=self._stdout_state,
                stderr_state=self._stderr_state,
            )
            return self._terminal
        await self._abort(exit_res.reason)
        assert self._terminal is not None
        return self._terminal


class AsyncStdinLease:
    """Async subprocess holding an OS stdin pipe open until ``close()``."""

    def __init__(
        self,
        proc: asyncio.subprocess.Process,
        cleanup_budget_secs: float,
    ) -> None:
        self._proc = proc
        self._cleanup_budget_secs = cleanup_budget_secs
        self._closed = False

    @classmethod
    async def spawn(
        cls,
        argv: Sequence[str],
        *,
        cwd: Path | None = None,
        policy: AsyncCommandPolicy | None = None,
        ready_line: bytes = b"ready\n",
        startup_timeout_secs: float = 30.0,
    ) -> AsyncStdinLease:
        active_policy = policy or AsyncCommandPolicy()
        proc = await _spawn_isolated(
            argv, active_policy, _SpawnOpts(cwd=cwd, stdin_pipe=True)
        )
        assert proc.stdin is not None
        assert proc.stdout is not None
        assert proc.stderr is not None
        try:
            ready = await asyncio.wait_for(
                proc.stdout.readline(), timeout=startup_timeout_secs
            )
        except (asyncio.TimeoutError, asyncio.CancelledError):
            await _terminate_tree_async(proc, active_policy.cleanup_budget_secs)
            raise
        if ready != ready_line:
            err_bytes = await proc.stderr.read()
            await proc.wait()
            error = err_bytes.decode("utf-8", errors="replace").strip()
            raise RuntimeError(f"soldr build lease helper failed to start: {error}")
        return cls(proc, active_policy.cleanup_budget_secs)

    @property
    def is_closed(self) -> bool:
        return self._closed

    async def close(self, timeout_secs: float = 10.0) -> None:
        if self._closed:
            return
        self._closed = True
        if self._proc.stdin is not None:
            self._proc.stdin.close()
            with contextlib.suppress(OSError):
                await self._proc.stdin.wait_closed()
        try:
            await asyncio.wait_for(self._proc.wait(), timeout=timeout_secs)
        except asyncio.TimeoutError:
            await _terminate_tree_async(self._proc, self._cleanup_budget_secs)


SpawnOpts = _SpawnOpts
DrainTracker = _DrainTracker
spawn_checked = _spawn_checked
terminate_tree_async = _terminate_tree_async
await_process_exit = _await_process_exit
cancel_tasks = _cancel_tasks
wait_for_drainers = _wait_for_drainers
task_drain_state = _task_drain_state
