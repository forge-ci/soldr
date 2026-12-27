"""Awaitable typed Python Cargo streaming client (Pilot #2, soldr#5548).

Exposes only ``async def`` operations and a demand-driven async line stream
with an awaitable final outcome. Zero argv assembly lives outside
``async_cargo_manifest.py``.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import json
from collections import deque
from collections.abc import AsyncIterator
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import Any, assert_never, cast

from ._async_transport import (
    AsyncCommandOutcome,
    AsyncCommandStream,
    AsyncCommandTransport,
    AsyncStreamTransport,
    OutputStream,
    PartialOutputStatus,
    TerminationReason,
    default_async_stream_transport,
    default_async_transport,
    redact_sensitive,
)
from .async_cargo_manifest import (
    AsyncCargoManifest,
    AsyncCargoOptions,
    CargoMetadataRequest,
    CargoTreeRequest,
    CargoVersionRequest,
)


class AsyncCargoErrorKind(Enum):
    """Typed failure classification for async Cargo streaming operations."""

    UNAVAILABLE = "unavailable"
    TIMEOUT = "timeout"
    CANCELLED = "cancelled"
    OUTPUT_LIMIT = "output-limit"
    EXIT_ERROR = "exit-error"
    MALFORMED_OUTPUT = "malformed-output"


class AsyncCargoError(Exception):
    """Structured, redacted error raised by ``AsyncCargoClient``."""

    def __init__(
        self,
        kind: AsyncCargoErrorKind,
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
        super().__init__(f"cargo {operation} failed ({self.kind.value}: {self.detail})")


@dataclass(frozen=True)
class CargoVersion:
    """Decoded ``cargo --version`` banner."""

    raw: str
    release: str


@dataclass(frozen=True)
class CargoMetadataSummary:
    """Decoded summary of streamed ``cargo metadata --format-version 1``."""

    workspace_root: Path
    package_count: int
    workspace_members: tuple[str, ...]


@dataclass(frozen=True)
class CargoStreamSummary:
    """Final typed summary returned by ``AsyncCargoLineStream.finish()``."""

    returncode: int
    lines_emitted: int
    stderr_bytes: int
    partial: PartialOutputStatus


def parse_cargo_version(raw: str) -> CargoVersion:
    """Decode ``cargo --version`` text into ``CargoVersion``."""
    trimmed = raw.strip()
    parts = trimmed.split()
    if len(parts) < 2 or parts[0] != "cargo" or not parts[1][0].isdigit():
        raise AsyncCargoError(
            AsyncCargoErrorKind.MALFORMED_OUTPUT,
            "version",
            f"unexpected cargo --version banner: {trimmed!r}",
        )
    return CargoVersion(raw=trimmed, release=parts[1])


def parse_cargo_metadata(raw: bytes) -> CargoMetadataSummary:
    """Decode ``cargo metadata --format-version 1`` JSON bytes."""
    try:
        parsed: object = json.loads(raw.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise AsyncCargoError(
            AsyncCargoErrorKind.MALFORMED_OUTPUT,
            "metadata",
            f"invalid JSON metadata: {exc}",
        ) from exc
    if not isinstance(parsed, dict):
        raise AsyncCargoError(
            AsyncCargoErrorKind.MALFORMED_OUTPUT,
            "metadata",
            "expected JSON object",
        )
    data = cast(dict[str, Any], parsed)
    ws_root = data.get("workspace_root")
    packages = data.get("packages")
    members = data.get("workspace_members")
    if (
        not isinstance(ws_root, str)
        or not ws_root
        or not isinstance(packages, list)
        or not isinstance(members, list)
    ):
        raise AsyncCargoError(
            AsyncCargoErrorKind.MALFORMED_OUTPUT,
            "metadata",
            "missing required workspace_root/packages/workspace_members fields",
        )
    raw_members = cast(list[object], members)
    typed_members_list: list[str] = []
    for item in raw_members:
        if not isinstance(item, str):
            raise AsyncCargoError(
                AsyncCargoErrorKind.MALFORMED_OUTPUT,
                "metadata",
                "non-string entry in workspace_members",
            )
        typed_members_list.append(item)
    typed_members = tuple(typed_members_list)
    typed_packages = cast(list[object], packages)
    return CargoMetadataSummary(
        workspace_root=Path(ws_root),
        package_count=len(typed_packages),
        workspace_members=typed_members,
    )


def _raise_for_outcome(
    operation: str, outcome: AsyncCommandOutcome, stderr_tail: bytes
) -> int:
    match outcome.reason:
        case TerminationReason.COMPLETED:
            rc = outcome.returncode if outcome.returncode is not None else 1
            if rc != 0:
                excerpt = (
                    (outcome.stderr or stderr_tail)
                    .decode("utf-8", errors="replace")
                    .strip()
                )
                raise AsyncCargoError(
                    AsyncCargoErrorKind.EXIT_ERROR,
                    operation,
                    excerpt or f"exit {rc}",
                    returncode=rc,
                    partial=outcome.partial,
                )
            return rc
        case TerminationReason.TIMED_OUT:
            raise AsyncCargoError(
                AsyncCargoErrorKind.TIMEOUT,
                operation,
                "cargo command timed out",
                partial=outcome.partial,
            )
        case TerminationReason.CANCELLED:
            raise AsyncCargoError(
                AsyncCargoErrorKind.CANCELLED,
                operation,
                "cargo command cancelled",
                partial=outcome.partial,
            )
        case TerminationReason.OUTPUT_LIMIT_EXCEEDED:
            raise AsyncCargoError(
                AsyncCargoErrorKind.OUTPUT_LIMIT,
                operation,
                f"cargo output limit exceeded on {outcome.exceeded_stream}",
                partial=outcome.partial,
            )
        case TerminationReason.SPAWN_FAILED:
            kind = (
                AsyncCargoErrorKind.UNAVAILABLE
                if outcome.missing_executable
                else AsyncCargoErrorKind.EXIT_ERROR
            )
            raise AsyncCargoError(
                kind,
                operation,
                outcome.spawn_error or "failed to spawn cargo",
                partial=outcome.partial,
            )
        case _:
            assert_never(outcome.reason)


class AsyncCargoLineStream:
    """Demand-driven UTF-8 line stream with bounded backpressure and ``finish()``."""

    def __init__(self, operation: str, stream: AsyncCommandStream) -> None:
        self._operation = operation
        self._stream = stream
        self._pending = bytearray()
        self._ready: deque[str] = deque()
        self._stderr_tail = bytearray()
        self._stderr_bytes = 0
        self._lines_emitted = 0
        self._eof = False

    async def __aenter__(self) -> AsyncCargoLineStream:
        return self

    async def __aexit__(
        self,
        exc_type: type[BaseException] | None,
        exc: BaseException | None,
        tb: object,
    ) -> None:
        await self.aclose()

    def __aiter__(self) -> AsyncIterator[str]:
        return self._iterate()

    async def _iterate(self) -> AsyncIterator[str]:
        while True:
            line = await self.next_line()
            if line is None:
                return
            yield line

    async def next_line(self) -> str | None:
        """Yield the next decoded UTF-8 stdout line on demand."""
        while True:
            if self._ready:
                self._lines_emitted += 1
                return self._ready.popleft()
            if self._eof:
                return None
            chunk = await self._stream.next_chunk()
            if chunk is None:
                self._eof = True
                if self._pending:
                    try:
                        tail = self._pending.decode("utf-8").rstrip("\r")
                    except UnicodeDecodeError as exc:
                        raise AsyncCargoError(
                            AsyncCargoErrorKind.MALFORMED_OUTPUT,
                            self._operation,
                            f"non-UTF-8 stdout line: {exc}",
                        ) from exc
                    self._pending.clear()
                    self._ready.append(tail)
                continue
            if chunk.stream is OutputStream.STDOUT:
                self._pending.extend(chunk.data)
                self._extract_lines()
            else:
                self._stderr_bytes += len(chunk.data)
                if len(self._stderr_tail) < 4096:
                    take = min(4096 - len(self._stderr_tail), len(chunk.data))
                    self._stderr_tail.extend(chunk.data[:take])

    def _extract_lines(self) -> None:
        while True:
            nl = self._pending.find(b"\n")
            if nl < 0:
                return
            raw_line = bytes(self._pending[:nl])
            del self._pending[: nl + 1]
            try:
                decoded = raw_line.decode("utf-8").rstrip("\r")
            except UnicodeDecodeError as exc:
                raise AsyncCargoError(
                    AsyncCargoErrorKind.MALFORMED_OUTPUT,
                    self._operation,
                    f"non-UTF-8 stdout line: {exc}",
                ) from exc
            self._ready.append(decoded)

    async def aclose(self) -> None:
        """Terminate and reap any still-running Cargo process."""
        await self._stream.aclose()

    async def finish(self) -> CargoStreamSummary:
        """Await the final process exit and return a typed ``CargoStreamSummary``."""
        outcome = await self._stream.finish()
        rc = _raise_for_outcome(self._operation, outcome, bytes(self._stderr_tail))
        return CargoStreamSummary(
            returncode=rc,
            lines_emitted=self._lines_emitted,
            stderr_bytes=self._stderr_bytes,
            partial=outcome.partial,
        )


class AsyncCargoClient:
    """Awaitable typed Cargo streaming client (Pilot #2, soldr#5548)."""

    def __init__(
        self,
        root: Path,
        options: AsyncCargoOptions | None = None,
        *,
        transport: AsyncCommandTransport | None = None,
        stream_transport: AsyncStreamTransport | None = None,
    ) -> None:
        self._manifest = AsyncCargoManifest(root, options)
        self._transport: AsyncCommandTransport = transport or default_async_transport
        self._stream_transport: AsyncStreamTransport = (
            stream_transport or default_async_stream_transport
        )

    @property
    def manifest(self) -> AsyncCargoManifest:
        return self._manifest

    async def version(self) -> CargoVersion:
        """Query ``cargo --version`` asynchronously."""
        plan = self._manifest.render(CargoVersionRequest())
        outcome = await self._transport(plan)
        _raise_for_outcome(plan.operation, outcome, b"")
        try:
            text = outcome.stdout.decode("utf-8")
        except UnicodeDecodeError as exc:
            raise AsyncCargoError(
                AsyncCargoErrorKind.MALFORMED_OUTPUT,
                plan.operation,
                f"non-UTF-8 version output: {exc}",
            ) from exc
        return parse_cargo_version(text)

    async def stream_tree(
        self,
        *,
        manifest_path: Path | None = None,
        depth: int | None = None,
    ) -> AsyncCargoLineStream:
        """Start streaming ``cargo tree`` lines with bounded backpressure."""
        plan = self._manifest.render(
            CargoTreeRequest(manifest_path=manifest_path, depth=depth)
        )
        stream = await self._stream_transport(plan)
        return AsyncCargoLineStream(plan.operation, stream)

    async def metadata_summary(
        self,
        *,
        manifest_path: Path | None = None,
        no_deps: bool = False,
    ) -> CargoMetadataSummary:
        """Stream ``cargo metadata --format-version 1`` and decode summary."""
        plan = self._manifest.render(
            CargoMetadataRequest(manifest_path=manifest_path, no_deps=no_deps)
        )
        stream = await self._stream_transport(plan)
        stdout = bytearray()
        stderr_tail = bytearray()
        async with stream:
            async for chunk in stream:
                if chunk.stream is OutputStream.STDOUT:
                    stdout.extend(chunk.data)
                elif len(stderr_tail) < 4096:
                    take = min(4096 - len(stderr_tail), len(chunk.data))
                    stderr_tail.extend(chunk.data[:take])
            outcome = await stream.finish()
        _raise_for_outcome(plan.operation, outcome, bytes(stderr_tail))
        return parse_cargo_metadata(bytes(stdout))
