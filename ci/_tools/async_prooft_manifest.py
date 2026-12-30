"""Pure typed invocation manifest for `prooft` CLI commands (soldr#5727).

Only this module spells ``prooft`` subcommands, flags, and output formats.
Rendering performs zero filesystem or subprocess I/O and rejects empty,
control-character, or flag-injecting arguments.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

from dataclasses import dataclass, field
from pathlib import Path
from typing import assert_never

from soldr._env import EnvMap

from ._async_transport import (
    AsyncCommandPolicy,
    AsyncInvocationPlan,
    AsyncToolId,
    CancellationToken,
    OutputLimits,
    StdioMode,
)


def _validate_value(
    value: str,
    label: str,
    *,
    allow_whitespace: bool = False,
    allow_leading_dash: bool = False,
) -> str:
    if not value or not value.strip():
        raise ValueError(f"{label} must not be empty")
    if "\x00" in value or "\n" in value or "\r" in value:
        raise ValueError(f"{label} contains forbidden control characters")
    if not allow_whitespace and any(ch.isspace() for ch in value):
        raise ValueError(f"{label} must not contain whitespace: {value!r}")
    if not allow_leading_dash and value.startswith("-"):
        raise ValueError(f"{label} must not start with '-' (flag injection): {value!r}")
    return value


def _validate_path(path: Path, label: str) -> str:
    return _validate_value(str(path), label, allow_whitespace=True)


def _validate_deadline(deadline_secs: float) -> float:
    if deadline_secs <= 0:
        raise ValueError(f"deadline_secs must be positive, got {deadline_secs}")
    return deadline_secs


@dataclass(frozen=True)
class ProoftCommitSha:
    """Validated commit SHA / revision argument for ``prooft``."""

    value: str

    def __post_init__(self) -> None:
        _validate_value(self.value, "sha")


@dataclass(frozen=True)
class ProoftLaneName:
    """Validated lane name for ``prooft run <lane> -- ...``."""

    value: str

    def __post_init__(self) -> None:
        _validate_value(self.value, "lane")


@dataclass(frozen=True)
class ProoftGateName:
    """Validated gate identifier passed to ``prooft verify-signed --check``."""

    value: str

    def __post_init__(self) -> None:
        _validate_value(self.value, "gate")


@dataclass(frozen=True)
class ProoftVerifyIdentity:
    """Typed OIDC identity flags for ``prooft verify-signed``."""

    repository: str
    workflow: str
    ref: str
    head: ProoftCommitSha

    def __post_init__(self) -> None:
        _validate_value(self.repository, "repository")
        _validate_value(self.workflow, "workflow")
        _validate_value(self.ref, "ref")


@dataclass(frozen=True)
class ProoftLaneCommand:
    """Typed lane-command payload executed after ``--`` by ``prooft run``."""

    lane: ProoftLaneName
    argv: tuple[str, ...]

    def __post_init__(self) -> None:
        if not self.argv:
            raise ValueError("lane command argv must not be empty")
        _validate_value(self.argv[0], "lane executable", allow_whitespace=True)
        for idx, token in enumerate(self.argv[1:], 1):
            if "\x00" in token or "\n" in token or "\r" in token:
                raise ValueError(
                    f"lane argv[{idx}] contains forbidden control characters"
                )


@dataclass(frozen=True)
class AsyncProoftOptions:
    """Immutable options for ``AsyncProoftClient`` / ``AsyncProoftManifest``."""

    program: str = "prooft"
    cwd: Path | None = None
    output_limits: OutputLimits = field(default_factory=OutputLimits)
    cancellation: CancellationToken | None = None

    def __post_init__(self) -> None:
        _validate_value(self.program, "prooft program", allow_whitespace=True)


@dataclass(frozen=True)
class ProoftVerifySignedRequest:
    """Run ``prooft verify-signed <attestation> <bundle> ...``."""

    attestation_path: Path
    bundle_path: Path
    identity: ProoftVerifyIdentity
    checks: tuple[ProoftGateName, ...] = ()
    deadline_secs: float = 120.0

    def __post_init__(self) -> None:
        _validate_path(self.attestation_path, "attestation_path")
        _validate_path(self.bundle_path, "bundle_path")


@dataclass(frozen=True)
class ProoftEmitRequest:
    """Run ``prooft emit <sha>``."""

    sha: ProoftCommitSha
    deadline_secs: float = 30.0


@dataclass(frozen=True)
class ProoftRunLaneRequest:
    """Run ``prooft run <lane> -- <argv...>``."""

    command: ProoftLaneCommand
    deadline_secs: float = 3600.0
    stdio_mode: StdioMode = StdioMode.INHERIT


ProoftRequest = ProoftVerifySignedRequest | ProoftEmitRequest | ProoftRunLaneRequest


class AsyncProoftManifest:
    """Pure renderer translating typed ``prooft`` requests into ``AsyncInvocationPlan``."""

    def __init__(self, options: AsyncProoftOptions | None = None) -> None:
        self._options = options or AsyncProoftOptions()

    @property
    def options(self) -> AsyncProoftOptions:
        return self._options

    def render(
        self,
        request: ProoftRequest,
        *,
        cwd: Path | None = None,
        base_env: EnvMap | None = None,
    ) -> AsyncInvocationPlan:
        """Purely render ``request`` with zero filesystem or subprocess I/O."""
        effective_cwd = cwd if cwd is not None else self._options.cwd
        match request:
            case ProoftVerifySignedRequest(
                attestation_path=attestation_path,
                bundle_path=bundle_path,
                identity=identity,
                checks=checks,
                deadline_secs=deadline_secs,
            ):
                deadline = _validate_deadline(deadline_secs)
                argv: list[str] = [
                    self._options.program,
                    "verify-signed",
                    _validate_path(attestation_path, "attestation_path"),
                    _validate_path(bundle_path, "bundle_path"),
                    "--repository",
                    identity.repository,
                    "--workflow",
                    identity.workflow,
                    "--ref",
                    identity.ref,
                    "--head",
                    identity.head.value,
                ]
                for gate in checks:
                    argv.extend(["--check", gate.value])
                return AsyncInvocationPlan(
                    tool=AsyncToolId.PROOFT,
                    operation="verify-signed",
                    argv=tuple(argv),
                    cwd=effective_cwd,
                    policy=AsyncCommandPolicy(
                        deadline_secs=deadline,
                        output_limits=self._options.output_limits,
                        cancellation=self._options.cancellation,
                        base_env=base_env,
                    ),
                    stdio_mode=StdioMode.CAPTURE,
                )
            case ProoftEmitRequest(sha=sha, deadline_secs=deadline_secs):
                deadline = _validate_deadline(deadline_secs)
                return AsyncInvocationPlan(
                    tool=AsyncToolId.PROOFT,
                    operation="emit",
                    argv=(self._options.program, "emit", sha.value),
                    cwd=effective_cwd,
                    policy=AsyncCommandPolicy(
                        deadline_secs=deadline,
                        output_limits=self._options.output_limits,
                        cancellation=self._options.cancellation,
                        base_env=base_env,
                    ),
                    stdio_mode=StdioMode.CAPTURE,
                )
            case ProoftRunLaneRequest(
                command=command,
                deadline_secs=deadline_secs,
                stdio_mode=stdio_mode,
            ):
                deadline = _validate_deadline(deadline_secs)
                return AsyncInvocationPlan(
                    tool=AsyncToolId.PROOFT,
                    operation="run-lane",
                    argv=(
                        self._options.program,
                        "run",
                        command.lane.value,
                        "--",
                        *command.argv,
                    ),
                    cwd=effective_cwd,
                    policy=AsyncCommandPolicy(
                        deadline_secs=deadline,
                        output_limits=self._options.output_limits,
                        cancellation=self._options.cancellation,
                        base_env=base_env,
                    ),
                    stdio_mode=stdio_mode,
                )
            case _:
                assert_never(request)
