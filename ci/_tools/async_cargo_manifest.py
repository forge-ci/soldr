"""Pure Cargo streaming invocation manifest (Pilot #2, soldr#5548).

Only this module spells ``cargo`` flags and subcommands. Rendering performs
zero I/O and produces deterministic ``AsyncInvocationPlan`` records.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

from dataclasses import dataclass, field
from enum import Enum
from pathlib import Path
from typing import assert_never

from ._async_transport import (
    AsyncCommandPolicy,
    AsyncInvocationPlan,
    AsyncToolId,
    CancellationToken,
    OutputLimits,
)


class CargoColor(Enum):
    """Explicit color flag value for Cargo commands."""

    NEVER = "never"
    ALWAYS = "always"


class CargoResolutionMode(Enum):
    """Whether ``--locked --offline`` is enforced for reproducible queries."""

    DEFAULT = "default"
    LOCKED_OFFLINE = "locked-offline"


@dataclass(frozen=True)
class AsyncCargoOptions:
    """Immutable options for ``AsyncCargoClient`` / ``AsyncCargoManifest``."""

    program: str = "cargo"
    color: CargoColor = CargoColor.NEVER
    resolution: CargoResolutionMode = CargoResolutionMode.DEFAULT
    deadline_secs: float = 30.0
    output_limits: OutputLimits = field(default_factory=OutputLimits)
    cancellation: CancellationToken | None = None


@dataclass(frozen=True)
class CargoVersionRequest:
    """Query ``cargo --version``."""


@dataclass(frozen=True)
class CargoTreeRequest:
    """Stream ``cargo tree`` lines."""

    manifest_path: Path | None = None
    depth: int | None = None


@dataclass(frozen=True)
class CargoMetadataRequest:
    """Stream ``cargo metadata --format-version 1``."""

    manifest_path: Path | None = None
    no_deps: bool = False


AsyncCargoRequest = CargoVersionRequest | CargoTreeRequest | CargoMetadataRequest


class AsyncCargoManifest:
    """Pure renderer translating typed Cargo requests into ``AsyncInvocationPlan``."""

    def __init__(self, root: Path, options: AsyncCargoOptions | None = None) -> None:
        self._root = root
        self._options = options or AsyncCargoOptions()

    @property
    def root(self) -> Path:
        return self._root

    @property
    def options(self) -> AsyncCargoOptions:
        return self._options

    def render(self, request: AsyncCargoRequest) -> AsyncInvocationPlan:
        """Purely render ``request`` with zero filesystem or subprocess I/O."""
        rendered = _render_cargo_tail(request, self._options)
        policy = AsyncCommandPolicy(
            deadline_secs=self._options.deadline_secs,
            output_limits=self._options.output_limits,
            cancellation=self._options.cancellation,
        )
        return AsyncInvocationPlan(
            tool=AsyncToolId.CARGO,
            operation=rendered.operation,
            argv=(self._options.program, *rendered.tail),
            cwd=self._root,
            policy=policy,
        )


@dataclass(frozen=True)
class _RenderedTail:
    operation: str
    tail: tuple[str, ...]


def _append_common_cargo_flags(
    argv: list[str],
    options: AsyncCargoOptions,
    manifest_path: Path | None,
) -> None:
    if options.resolution is CargoResolutionMode.LOCKED_OFFLINE:
        argv.extend(["--locked", "--offline"])
    if manifest_path is not None:
        argv.extend(["--manifest-path", str(manifest_path)])


def _render_cargo_tail(
    request: AsyncCargoRequest, options: AsyncCargoOptions
) -> _RenderedTail:
    match request:
        case CargoVersionRequest():
            return _RenderedTail("version", ("--version",))
        case CargoTreeRequest(manifest_path=manifest_path, depth=depth):
            argv = ["tree", "--color", options.color.value]
            _append_common_cargo_flags(argv, options, manifest_path)
            if depth is not None:
                if depth < 0:
                    raise ValueError(f"depth must be non-negative, got {depth}")
                argv.extend(["--depth", str(depth)])
            return _RenderedTail("tree", tuple(argv))
        case CargoMetadataRequest(manifest_path=manifest_path, no_deps=no_deps):
            argv = [
                "metadata",
                "--format-version",
                "1",
                "--color",
                options.color.value,
            ]
            if options.resolution is CargoResolutionMode.LOCKED_OFFLINE:
                argv.extend(["--locked", "--offline"])
            if no_deps:
                argv.append("--no-deps")
            if manifest_path is not None:
                argv.extend(["--manifest-path", str(manifest_path)])
            return _RenderedTail("metadata", tuple(argv))
        case _:
            assert_never(request)
