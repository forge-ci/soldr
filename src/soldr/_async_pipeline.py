"""Managed 2-stage async pipelines and streaming byte counters (soldr#5721).

Routes every spawn and process-group teardown strictly through
``soldr._async_process`` so ``asyncio.create_subprocess_exec`` stays confined to
the single transport owner while providing:

- Kernel-pipe 2-stage pipelines (``tar | zstd``, ``zstd -d | tar``,
  ``zstd -d | zstd``) with single monotonic deadline, cooperative cancellation,
  bounded stderr/stdout draining, and process-group reaping of BOTH stages on
  any error, timeout, overflow, or cancellation.
- Streaming stdout byte counting (``zstd -c``) in fixed chunks with zero
  unbounded RAM accumulation.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import asyncio
import contextlib
import os
import time
from collections.abc import Sequence
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import cast

from soldr._async_process import (
    AsyncCommandPolicy,
    CleanupState,
    DrainTracker,
    OutputStream,
    PartialOutputStatus,
    PipeDrainState,
    SpawnOpts,
    StdioMode,
    TerminationReason,
    await_process_exit,
    cancel_tasks,
    spawn_checked,
    task_drain_state,
    terminate_tree_async,
    wait_for_drainers,
)

DEFAULT_BYTE_COUNT_CHUNK_BYTES = 1024 * 1024


class PipelineStage(Enum):
    """Identifies which stage of a 2-stage async pipeline failed."""

    UPSTREAM = "upstream"
    DOWNSTREAM = "downstream"


@dataclass(frozen=True)
class AsyncPipelineOutcome:
    """Complete typed outcome of a 2-stage managed async pipeline."""

    reason: TerminationReason
    upstream_returncode: int | None
    downstream_returncode: int | None
    stdout: bytes
    upstream_stderr: bytes
    downstream_stderr: bytes
    upstream_partial: PartialOutputStatus
    downstream_partial: PartialOutputStatus
    elapsed_secs: float
    failed_stage: PipelineStage | None = None
    exceeded_stream: OutputStream | None = None
    missing_executable: bool = False
    spawn_error: str | None = None


@dataclass(frozen=True)
class AsyncByteCountOutcome:
    """Complete typed outcome of streaming stdout through a byte counter."""

    reason: TerminationReason
    returncode: int | None
    stdout_bytes_counted: int
    stderr: bytes
    partial: PartialOutputStatus
    elapsed_secs: float
    exceeded_stream: OutputStream | None = None
    missing_executable: bool = False
    spawn_error: str | None = None


def _partial_status(
    stdout: PipeDrainState = PipeDrainState.PARTIAL,
    stderr: PipeDrainState = PipeDrainState.PARTIAL,
    cleanup: CleanupState = CleanupState.NOT_NEEDED,
) -> PartialOutputStatus:
    return PartialOutputStatus(stdout=stdout, stderr=stderr, cleanup=cleanup)


def _close_fd(fd: int) -> None:
    if fd >= 0:
        with contextlib.suppress(OSError):
            os.close(fd)


@dataclass(frozen=True)
class _CleanupPair:
    upstream: CleanupState
    downstream: CleanupState


@dataclass(frozen=True)
class _PipelineExitResult:
    reason: TerminationReason
    upstream_returncode: int | None = None
    downstream_returncode: int | None = None


async def _terminate_both(
    upstream: asyncio.subprocess.Process,
    downstream: asyncio.subprocess.Process,
    cleanup_budget_secs: float,
) -> _CleanupPair:
    up_clean, down_clean = await asyncio.gather(
        terminate_tree_async(upstream, cleanup_budget_secs, isolated_group=True),
        terminate_tree_async(downstream, cleanup_budget_secs, isolated_group=True),
    )
    return _CleanupPair(upstream=up_clean, downstream=down_clean)


async def _await_both_exits(
    upstream: asyncio.subprocess.Process,
    downstream: asyncio.subprocess.Process,
    deadline_at: float,
    cancel_task: asyncio.Task[None] | None,
) -> _PipelineExitResult:
    up_wait = asyncio.create_task(upstream.wait())
    down_wait = asyncio.create_task(downstream.wait())
    pending: set[asyncio.Task[object]] = {
        cast(asyncio.Task[object], up_wait),
        cast(asyncio.Task[object], down_wait),
    }
    watchers: set[asyncio.Task[object]] = (
        {cast(asyncio.Task[object], cancel_task)} if cancel_task is not None else set()
    )
    while pending:
        remaining = deadline_at - time.monotonic()
        if remaining <= 0.0:
            await cancel_tasks([*pending])
            return _PipelineExitResult(TerminationReason.TIMED_OUT)
        done, _ = await asyncio.wait(
            pending | watchers,
            timeout=remaining,
            return_when=asyncio.FIRST_COMPLETED,
        )
        if not done:
            await cancel_tasks([*pending])
            return _PipelineExitResult(TerminationReason.TIMED_OUT)
        if cancel_task is not None and cancel_task in done:
            await cancel_tasks([*pending])
            return _PipelineExitResult(TerminationReason.CANCELLED)
        for finished in done:
            pending.discard(finished)
    return _PipelineExitResult(
        TerminationReason.COMPLETED,
        upstream_returncode=up_wait.result(),
        downstream_returncode=down_wait.result(),
    )


async def _supervise_pipeline(
    upstream: asyncio.subprocess.Process,
    downstream: asyncio.subprocess.Process,
    policy: AsyncCommandPolicy,
    started: float,
    deadline_at: float,
    *,
    has_stdout_path: bool,
) -> AsyncPipelineOutcome:
    up_tracker = DrainTracker()
    down_tracker = DrainTracker()
    chunk_size = policy.output_limits.effective_chunk_size()
    up_err_task = asyncio.create_task(
        up_tracker.drain_pipe(
            upstream.stderr,
            OutputStream.STDERR,
            up_tracker.stderr_buf,
            policy.output_limits.max_stderr_bytes,
            chunk_size,
        )
    )
    down_err_task = asyncio.create_task(
        down_tracker.drain_pipe(
            downstream.stderr,
            OutputStream.STDERR,
            down_tracker.stderr_buf,
            policy.output_limits.max_stderr_bytes,
            chunk_size,
        )
    )
    down_out_task = asyncio.create_task(
        down_tracker.drain_pipe(
            None if has_stdout_path else downstream.stdout,
            OutputStream.STDOUT,
            down_tracker.stdout_buf,
            policy.output_limits.max_stdout_bytes,
            chunk_size,
        )
    )

    overflow_event = asyncio.Event()

    async def _watch_overflow(tracker: DrainTracker) -> None:
        await tracker.overflow_event.wait()
        overflow_event.set()

    up_ov_task = asyncio.create_task(_watch_overflow(up_tracker))
    down_ov_task = asyncio.create_task(_watch_overflow(down_tracker))
    overflow_task = asyncio.create_task(overflow_event.wait())
    cancel_task = (
        asyncio.create_task(policy.cancellation.wait())
        if policy.cancellation is not None
        else None
    )
    all_tasks: list[asyncio.Task[object]] = [
        cast(asyncio.Task[object], t)
        for t in (
            up_err_task,
            down_err_task,
            down_out_task,
            up_ov_task,
            down_ov_task,
            overflow_task,
            cancel_task,
        )
        if t is not None
    ]

    try:
        drainers: set[asyncio.Task[object]] = {
            cast(asyncio.Task[object], up_err_task),
            cast(asyncio.Task[object], down_err_task),
            cast(asyncio.Task[object], down_out_task),
        }
        abort_reason = await wait_for_drainers(
            drainers, overflow_task, cancel_task, deadline_at
        )
        up_err_state = task_drain_state(up_err_task, PipeDrainState.PARTIAL)
        down_err_state = task_drain_state(down_err_task, PipeDrainState.PARTIAL)
        down_out_state = task_drain_state(
            down_out_task,
            PipeDrainState.COMPLETE if has_stdout_path else PipeDrainState.PARTIAL,
        )
        if abort_reason is not None:
            await cancel_tasks(all_tasks)
            cleaned = await _terminate_both(
                upstream, downstream, policy.cleanup_budget_secs
            )
            failed_stage = (
                PipelineStage.UPSTREAM
                if up_tracker.overflow_stream is not None
                else (
                    PipelineStage.DOWNSTREAM
                    if down_tracker.overflow_stream is not None
                    else None
                )
            )
            exceeded = up_tracker.overflow_stream or down_tracker.overflow_stream
            if up_tracker.overflow_stream is OutputStream.STDERR:
                up_err_state = PipeDrainState.TRUNCATED
            if down_tracker.overflow_stream is OutputStream.STDERR:
                down_err_state = PipeDrainState.TRUNCATED
            elif down_tracker.overflow_stream is OutputStream.STDOUT:
                down_out_state = PipeDrainState.TRUNCATED
            return AsyncPipelineOutcome(
                reason=abort_reason,
                upstream_returncode=None,
                downstream_returncode=None,
                stdout=bytes(down_tracker.stdout_buf),
                upstream_stderr=bytes(up_tracker.stderr_buf),
                downstream_stderr=bytes(down_tracker.stderr_buf),
                upstream_partial=_partial_status(
                    PipeDrainState.COMPLETE, up_err_state, cleaned.upstream
                ),
                downstream_partial=_partial_status(
                    down_out_state, down_err_state, cleaned.downstream
                ),
                elapsed_secs=time.monotonic() - started,
                failed_stage=failed_stage,
                exceeded_stream=exceeded,
            )

        exit_res = await _await_both_exits(
            upstream, downstream, deadline_at, cancel_task
        )
        await cancel_tasks(
            [
                cast(asyncio.Task[object], t)
                for t in (up_ov_task, down_ov_task, overflow_task, cancel_task)
                if t is not None
            ]
        )
        if exit_res.reason is TerminationReason.COMPLETED:
            cleaned = _CleanupPair(CleanupState.NOT_NEEDED, CleanupState.NOT_NEEDED)
            failed_stage = (
                PipelineStage.UPSTREAM
                if (
                    exit_res.upstream_returncode is not None
                    and exit_res.upstream_returncode != 0
                )
                else (
                    PipelineStage.DOWNSTREAM
                    if (
                        exit_res.downstream_returncode is not None
                        and exit_res.downstream_returncode != 0
                    )
                    else None
                )
            )
        else:
            cleaned = await _terminate_both(
                upstream, downstream, policy.cleanup_budget_secs
            )
            failed_stage = None
        return AsyncPipelineOutcome(
            reason=exit_res.reason,
            upstream_returncode=exit_res.upstream_returncode,
            downstream_returncode=exit_res.downstream_returncode,
            stdout=bytes(down_tracker.stdout_buf),
            upstream_stderr=bytes(up_tracker.stderr_buf),
            downstream_stderr=bytes(down_tracker.stderr_buf),
            upstream_partial=_partial_status(
                PipeDrainState.COMPLETE, up_err_state, cleaned.upstream
            ),
            downstream_partial=_partial_status(
                down_out_state, down_err_state, cleaned.downstream
            ),
            elapsed_secs=time.monotonic() - started,
            failed_stage=failed_stage,
        )
    except asyncio.CancelledError:
        await cancel_tasks(all_tasks)
        await asyncio.shield(
            _terminate_both(upstream, downstream, policy.cleanup_budget_secs)
        )
        raise


async def execute_pipeline_async(
    upstream_argv: Sequence[str],
    downstream_argv: Sequence[str],
    *,
    upstream_cwd: Path | None = None,
    downstream_cwd: Path | None = None,
    policy: AsyncCommandPolicy | None = None,
    stdout_path: Path | None = None,
) -> AsyncPipelineOutcome:
    """Execute ``upstream_argv | downstream_argv`` under one deadline & cleanup policy."""
    active_policy = policy or AsyncCommandPolicy()
    started = time.monotonic()
    deadline_at = started + max(0.0, active_policy.deadline_secs)

    if active_policy.is_cancelled():
        return AsyncPipelineOutcome(
            reason=TerminationReason.CANCELLED,
            upstream_returncode=None,
            downstream_returncode=None,
            stdout=b"",
            upstream_stderr=b"",
            downstream_stderr=b"",
            upstream_partial=_partial_status(),
            downstream_partial=_partial_status(),
            elapsed_secs=time.monotonic() - started,
        )

    read_fd, write_fd = os.pipe()
    upstream_proc: asyncio.subprocess.Process | None = None
    try:
        up_opts = SpawnOpts(
            cwd=upstream_cwd,
            stdio_mode=StdioMode.CAPTURE,
            stdout_fd=write_fd,
        )
        up_attempt = await spawn_checked(upstream_argv, active_policy, started, up_opts)
        _close_fd(write_fd)
        write_fd = -1
        if up_attempt.early is not None or up_attempt.proc is None:
            _close_fd(read_fd)
            read_fd = -1
            assert up_attempt.early is not None
            return AsyncPipelineOutcome(
                reason=up_attempt.early.reason,
                upstream_returncode=None,
                downstream_returncode=None,
                stdout=b"",
                upstream_stderr=b"",
                downstream_stderr=b"",
                upstream_partial=up_attempt.early.partial,
                downstream_partial=_partial_status(),
                elapsed_secs=time.monotonic() - started,
                failed_stage=PipelineStage.UPSTREAM,
                missing_executable=up_attempt.early.missing_executable,
                spawn_error=up_attempt.early.spawn_error,
            )
        upstream_proc = up_attempt.proc

        down_opts = SpawnOpts(
            cwd=downstream_cwd,
            stdio_mode=StdioMode.CAPTURE,
            stdin_fd=read_fd,
            stdout_path=stdout_path,
        )
        down_attempt = await spawn_checked(
            downstream_argv, active_policy, started, down_opts
        )
        _close_fd(read_fd)
        read_fd = -1
        if down_attempt.early is not None or down_attempt.proc is None:
            up_clean = await terminate_tree_async(
                upstream_proc, active_policy.cleanup_budget_secs, isolated_group=True
            )
            assert down_attempt.early is not None
            return AsyncPipelineOutcome(
                reason=down_attempt.early.reason,
                upstream_returncode=None,
                downstream_returncode=None,
                stdout=b"",
                upstream_stderr=b"",
                downstream_stderr=b"",
                upstream_partial=_partial_status(cleanup=up_clean),
                downstream_partial=down_attempt.early.partial,
                elapsed_secs=time.monotonic() - started,
                failed_stage=PipelineStage.DOWNSTREAM,
                missing_executable=down_attempt.early.missing_executable,
                spawn_error=down_attempt.early.spawn_error,
            )
        downstream_proc = down_attempt.proc
    finally:
        _close_fd(write_fd)
        _close_fd(read_fd)

    return await _supervise_pipeline(
        upstream_proc,
        downstream_proc,
        active_policy,
        started,
        deadline_at,
        has_stdout_path=stdout_path is not None,
    )


async def count_stdout_bytes_async(
    argv: Sequence[str],
    *,
    cwd: Path | None = None,
    policy: AsyncCommandPolicy | None = None,
    chunk_bytes: int = DEFAULT_BYTE_COUNT_CHUNK_BYTES,
) -> AsyncByteCountOutcome:
    """Stream stdout in bounded chunks, counting total bytes with O(chunk) RAM."""
    active_policy = policy or AsyncCommandPolicy()
    started = time.monotonic()
    deadline_at = started + max(0.0, active_policy.deadline_secs)
    opts = SpawnOpts(cwd=cwd, stdio_mode=StdioMode.CAPTURE)
    attempt = await spawn_checked(argv, active_policy, started, opts)
    if attempt.early is not None or attempt.proc is None:
        assert attempt.early is not None
        return AsyncByteCountOutcome(
            reason=attempt.early.reason,
            returncode=None,
            stdout_bytes_counted=0,
            stderr=b"",
            partial=attempt.early.partial,
            elapsed_secs=attempt.early.elapsed_secs,
            missing_executable=attempt.early.missing_executable,
            spawn_error=attempt.early.spawn_error,
        )

    proc = attempt.proc
    read_size = max(4096, chunk_bytes)
    counted = 0
    tracker = DrainTracker()

    async def _count_stdout() -> PipeDrainState:
        nonlocal counted
        if proc.stdout is None:
            return PipeDrainState.COMPLETE
        while chunk := await proc.stdout.read(read_size):
            counted += len(chunk)
        return PipeDrainState.COMPLETE

    stdout_task = asyncio.create_task(_count_stdout())
    stderr_task = asyncio.create_task(
        tracker.drain_pipe(
            proc.stderr,
            OutputStream.STDERR,
            tracker.stderr_buf,
            active_policy.output_limits.max_stderr_bytes,
            active_policy.output_limits.effective_chunk_size(),
        )
    )
    overflow_task = asyncio.create_task(tracker.overflow_event.wait())
    cancel_task = (
        asyncio.create_task(active_policy.cancellation.wait())
        if active_policy.cancellation is not None
        else None
    )
    all_tasks: list[asyncio.Task[object]] = [
        cast(asyncio.Task[object], t)
        for t in (stdout_task, stderr_task, overflow_task, cancel_task)
        if t is not None
    ]

    try:
        drainers: set[asyncio.Task[object]] = {
            cast(asyncio.Task[object], stdout_task),
            cast(asyncio.Task[object], stderr_task),
        }
        abort_reason = await wait_for_drainers(
            drainers, overflow_task, cancel_task, deadline_at
        )
        out_state = task_drain_state(stdout_task, PipeDrainState.PARTIAL)
        err_state = task_drain_state(stderr_task, PipeDrainState.PARTIAL)
        if abort_reason is not None:
            await cancel_tasks(all_tasks)
            cleanup = await terminate_tree_async(
                proc, active_policy.cleanup_budget_secs, isolated_group=True
            )
            if tracker.overflow_stream is OutputStream.STDERR:
                err_state = PipeDrainState.TRUNCATED
            return AsyncByteCountOutcome(
                reason=abort_reason,
                returncode=None,
                stdout_bytes_counted=counted,
                stderr=bytes(tracker.stderr_buf),
                partial=_partial_status(out_state, err_state, cleanup),
                elapsed_secs=time.monotonic() - started,
                exceeded_stream=tracker.overflow_stream,
            )

        exit_res = await await_process_exit(proc, deadline_at, cancel_task)
        await cancel_tasks(
            [
                cast(asyncio.Task[object], t)
                for t in (overflow_task, cancel_task)
                if t is not None
            ]
        )
        cleanup = (
            CleanupState.NOT_NEEDED
            if exit_res.reason is TerminationReason.COMPLETED
            else await terminate_tree_async(
                proc, active_policy.cleanup_budget_secs, isolated_group=True
            )
        )
        return AsyncByteCountOutcome(
            reason=exit_res.reason,
            returncode=exit_res.returncode,
            stdout_bytes_counted=counted,
            stderr=bytes(tracker.stderr_buf),
            partial=_partial_status(out_state, err_state, cleanup),
            elapsed_secs=time.monotonic() - started,
        )
    except asyncio.CancelledError:
        await cancel_tasks(all_tasks)
        await asyncio.shield(
            terminate_tree_async(
                proc, active_policy.cleanup_budget_secs, isolated_group=True
            )
        )
        raise
