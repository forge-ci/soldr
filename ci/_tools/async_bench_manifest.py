"""Pure async host-probe & benchmark tool manifests (soldr#5720, #5548, #5524).

Sole renderer of argv for:
- Windows Defender exclusion & process CPU snapshot probes via checked-in
  ``.ps1`` scripts (zero inline ``powershell -Command``).
- ``soldr`` workspace release builds, Darwin cross-builds, and host Dylint runs.
- Direct ``docker exec`` commands for the Dylint benchmark container (zero
  inline ``sh -c``).
- ``llvm-nm`` and ``llvm-symbolizer`` probes for Darwin DWARF verification.

Rendering performs zero filesystem ``.resolve()`` calls and zero subprocess I/O.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import re
from dataclasses import dataclass, field
from pathlib import Path
from typing import assert_never

from soldr._env import EnvKey

from ._async_transport import (
    AsyncCommandPolicy,
    AsyncInvocationPlan,
    AsyncToolId,
    CancellationToken,
    EnvOverride,
    OutputLimits,
)

_TOOLS_DIR = Path(__file__).parent
DEFENDER_EXCLUSIONS_SCRIPT: Path = _TOOLS_DIR / "defender_exclusions.ps1"
PROCESS_CPU_SNAPSHOT_SCRIPT: Path = _TOOLS_DIR / "process_cpu_snapshot.ps1"

_CONTROL_WS_RE = re.compile(r"[\x00-\x1f\x7f\s]")
_NUL_NL_RE = re.compile(r"[\x00\r\n]")
_HEX_ADDR_RE = re.compile(r"^(?:0x)?[0-9a-fA-F]+$")
_CONTAINER_NAME_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9_.-]*$")


@dataclass(frozen=True)
class DarwinTarget:
    """Validated Apple Darwin Rust target triple."""

    value: str

    def __post_init__(self) -> None:
        if (
            not self.value
            or self.value.startswith("-")
            or _CONTROL_WS_RE.search(self.value)
            or not self.value.endswith("-apple-darwin")
        ):
            raise ValueError(f"invalid Darwin target: {self.value!r}")


@dataclass(frozen=True)
class HexAddress:
    """Validated hexadecimal symbol address for ``llvm-symbolizer``."""

    value: str

    def __post_init__(self) -> None:
        if not _HEX_ADDR_RE.fullmatch(self.value):
            raise ValueError(f"invalid hex symbol address: {self.value!r}")


@dataclass(frozen=True)
class ContainerName:
    """Validated Docker container name."""

    value: str

    def __post_init__(self) -> None:
        if not _CONTAINER_NAME_RE.fullmatch(self.value):
            raise ValueError(f"invalid Docker container name: {self.value!r}")


@dataclass(frozen=True)
class ContainerPath:
    """Validated absolute POSIX path inside a Docker container."""

    value: str

    def __post_init__(self) -> None:
        if (
            not self.value
            or not self.value.startswith("/")
            or _NUL_NL_RE.search(self.value)
        ):
            raise ValueError(f"invalid container path: {self.value!r}")


@dataclass(frozen=True)
class ExecutablePath:
    """Validated filesystem path to an external binary or probe executable."""

    value: Path

    def __post_init__(self) -> None:
        raw = str(self.value)
        if raw.strip() in {"", "."} or _NUL_NL_RE.search(raw):
            raise ValueError(f"invalid executable path: {self.value!r}")


# --- Host-probe `.ps1` requests ---


@dataclass(frozen=True)
class DefenderExclusionsRequest:
    """Query Windows Defender exclusion paths via ``defender_exclusions.ps1``."""

    deadline_secs: float = 10.0


@dataclass(frozen=True)
class ProcessCpuSnapshotRequest:
    """Snapshot per-process CPU/memory/handle stats via ``process_cpu_snapshot.ps1``."""

    deadline_secs: float = 20.0


HostProbeRequest = DefenderExclusionsRequest | ProcessCpuSnapshotRequest


class AsyncHostProbeManifest:
    """Pure renderer for Windows host diagnostic probes via ``-File`` scripts."""

    def __init__(
        self,
        *,
        powershell_program: str = "powershell",
        defender_script: Path = DEFENDER_EXCLUSIONS_SCRIPT,
        process_snapshot_script: Path = PROCESS_CPU_SNAPSHOT_SCRIPT,
        output_limits: OutputLimits | None = None,
        cancellation: CancellationToken | None = None,
    ) -> None:
        self._powershell = powershell_program
        self._defender_script = defender_script
        self._process_snapshot_script = process_snapshot_script
        self._output_limits = output_limits or OutputLimits()
        self._cancellation = cancellation

    def render(self, request: HostProbeRequest) -> AsyncInvocationPlan:
        """Purely render a checked-in ``.ps1`` probe invocation."""
        match request:
            case DefenderExclusionsRequest(deadline_secs=deadline):
                script = self._defender_script
                operation = "defender_exclusions"
            case ProcessCpuSnapshotRequest(deadline_secs=deadline):
                script = self._process_snapshot_script
                operation = "process_cpu_snapshot"
            case _:
                assert_never(request)

        return AsyncInvocationPlan(
            tool=AsyncToolId.HOST_PROBE,
            operation=operation,
            argv=(
                self._powershell,
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
                str(script),
            ),
            policy=AsyncCommandPolicy(
                deadline_secs=deadline,
                output_limits=self._output_limits,
                cancellation=self._cancellation,
            ),
        )


# --- Bench tool requests (soldr, docker exec, llvm-nm, llvm-symbolizer) ---


@dataclass(frozen=True)
class SoldrWorkspaceReleaseBuildRequest:
    """Run ``soldr cargo build --workspace --release`` in ``cwd``."""

    cwd: Path
    env_overrides: tuple[EnvOverride, ...] = ()
    deadline_secs: float = 7200.0
    output_limits: OutputLimits = field(
        default_factory=lambda: OutputLimits(
            max_stdout_bytes=64 * 1024 * 1024,
            max_stderr_bytes=64 * 1024 * 1024,
        )
    )


@dataclass(frozen=True)
class SoldrDarwinReleaseBuildRequest:
    """Run ``soldr build --release --target <target>`` in ``cwd``."""

    cwd: Path
    target: DarwinTarget
    deadline_secs: float = 1800.0


@dataclass(frozen=True)
class SoldrDylintWorkspaceRequest:
    """Run ``soldr cargo dylint --all --workspace`` on the host."""

    cwd: Path
    target_dir: Path
    deadline_secs: float = 1800.0


@dataclass(frozen=True)
class DockerBuildSoldrRequest:
    """Build ``soldr-cli`` inside the perf Docker container (direct argv)."""

    container: ContainerName
    workdir: ContainerPath = field(default_factory=lambda: ContainerPath("/repo"))
    cargo_target_dir: ContainerPath = field(
        default_factory=lambda: ContainerPath("/target")
    )
    deadline_secs: float = 1800.0


@dataclass(frozen=True)
class DockerSoldrStatusRequest:
    """Query ``<soldr_bin> status`` inside the perf Docker container."""

    container: ContainerName
    workdir: ContainerPath
    soldr_bin: ContainerPath = field(
        default_factory=lambda: ContainerPath("/target/debug/soldr")
    )
    deadline_secs: float = 60.0


@dataclass(frozen=True)
class DockerSoldrDylintRequest:
    """Run ``<soldr_bin> cargo dylint --all --workspace`` inside Docker."""

    container: ContainerName
    workdir: ContainerPath
    cargo_target_dir: ContainerPath
    soldr_bin: ContainerPath = field(
        default_factory=lambda: ContainerPath("/target/debug/soldr")
    )
    deadline_secs: float = 1800.0


@dataclass(frozen=True)
class DockerRemovePathRequest:
    """Remove a directory inside the perf Docker container via ``rm -rf``."""

    container: ContainerName
    workdir: ContainerPath
    target_path: ContainerPath
    deadline_secs: float = 120.0


@dataclass(frozen=True)
class LlvmNmDefinedRequest:
    """Inspect defined demangled symbols in a Mach-O binary via ``llvm-nm``."""

    program: ExecutablePath
    binary: ExecutablePath
    cwd: Path
    deadline_secs: float = 60.0


@dataclass(frozen=True)
class LlvmSymbolizerAddressRequest:
    """Resolve one DWARF symbol address via ``llvm-symbolizer``."""

    program: ExecutablePath
    binary: ExecutablePath
    address: HexAddress
    cwd: Path
    deadline_secs: float = 60.0


BenchToolRequest = (
    SoldrWorkspaceReleaseBuildRequest
    | SoldrDarwinReleaseBuildRequest
    | SoldrDylintWorkspaceRequest
    | DockerBuildSoldrRequest
    | DockerSoldrStatusRequest
    | DockerSoldrDylintRequest
    | DockerRemovePathRequest
    | LlvmNmDefinedRequest
    | LlvmSymbolizerAddressRequest
)


class AsyncBenchManifest:
    """Pure renderer for benchmark ``soldr``, ``docker exec``, and LLVM tools."""

    def __init__(
        self,
        *,
        soldr_program: str = "soldr",
        docker_program: str = "docker",
        output_limits: OutputLimits | None = None,
        cancellation: CancellationToken | None = None,
    ) -> None:
        self._soldr = soldr_program
        self._docker = docker_program
        self._output_limits = output_limits or OutputLimits()
        self._cancellation = cancellation

    def _policy(
        self,
        deadline_secs: float,
        *,
        env_overrides: tuple[EnvOverride, ...] = (),
        output_limits: OutputLimits | None = None,
    ) -> AsyncCommandPolicy:
        return AsyncCommandPolicy(
            deadline_secs=deadline_secs,
            output_limits=output_limits or self._output_limits,
            cancellation=self._cancellation,
            env_overrides=env_overrides,
        )

    def render(self, request: BenchToolRequest) -> AsyncInvocationPlan:
        """Purely render ``request`` with zero filesystem or subprocess I/O."""
        match request:
            case SoldrWorkspaceReleaseBuildRequest():
                return AsyncInvocationPlan(
                    tool=AsyncToolId.SOLDR,
                    operation="soldr_workspace_release_build",
                    argv=(self._soldr, "cargo", "build", "--workspace", "--release"),
                    cwd=request.cwd,
                    policy=self._policy(
                        request.deadline_secs,
                        env_overrides=request.env_overrides,
                        output_limits=request.output_limits,
                    ),
                )
            case SoldrDarwinReleaseBuildRequest():
                return AsyncInvocationPlan(
                    tool=AsyncToolId.SOLDR,
                    operation="soldr_darwin_release_build",
                    argv=(
                        self._soldr,
                        "build",
                        "--release",
                        "--target",
                        request.target.value,
                    ),
                    cwd=request.cwd,
                    policy=self._policy(request.deadline_secs),
                )
            case SoldrDylintWorkspaceRequest():
                return AsyncInvocationPlan(
                    tool=AsyncToolId.SOLDR,
                    operation="soldr_dylint_workspace",
                    argv=(self._soldr, "cargo", "dylint", "--all", "--workspace"),
                    cwd=request.cwd,
                    policy=self._policy(
                        request.deadline_secs,
                        env_overrides=(
                            EnvOverride(
                                EnvKey.CARGO_TARGET_DIR, str(request.target_dir)
                            ),
                        ),
                    ),
                )
            case DockerBuildSoldrRequest():
                return AsyncInvocationPlan(
                    tool=AsyncToolId.DOCKER,
                    operation="docker_build_soldr",
                    argv=(
                        self._docker,
                        "exec",
                        "-e",
                        f"CARGO_TARGET_DIR={request.cargo_target_dir.value}",
                        "-w",
                        request.workdir.value,
                        request.container.value,
                        "cargo",
                        "build",
                        "-p",
                        "soldr-cli",
                        "--bin",
                        "soldr",
                    ),
                    policy=self._policy(request.deadline_secs),
                )
            case DockerSoldrStatusRequest():
                return AsyncInvocationPlan(
                    tool=AsyncToolId.DOCKER,
                    operation="docker_soldr_status",
                    argv=(
                        self._docker,
                        "exec",
                        "-w",
                        request.workdir.value,
                        request.container.value,
                        request.soldr_bin.value,
                        "status",
                    ),
                    policy=self._policy(request.deadline_secs),
                )
            case DockerSoldrDylintRequest():
                return AsyncInvocationPlan(
                    tool=AsyncToolId.DOCKER,
                    operation="docker_soldr_dylint",
                    argv=(
                        self._docker,
                        "exec",
                        "-e",
                        f"CARGO_TARGET_DIR={request.cargo_target_dir.value}",
                        "-w",
                        request.workdir.value,
                        request.container.value,
                        request.soldr_bin.value,
                        "cargo",
                        "dylint",
                        "--all",
                        "--workspace",
                    ),
                    policy=self._policy(request.deadline_secs),
                )
            case DockerRemovePathRequest():
                return AsyncInvocationPlan(
                    tool=AsyncToolId.DOCKER,
                    operation="docker_remove_path",
                    argv=(
                        self._docker,
                        "exec",
                        "-w",
                        request.workdir.value,
                        request.container.value,
                        "rm",
                        "-rf",
                        "--",
                        request.target_path.value,
                    ),
                    policy=self._policy(request.deadline_secs),
                )
            case LlvmNmDefinedRequest():
                return AsyncInvocationPlan(
                    tool=AsyncToolId.LLVM_NM,
                    operation="llvm_nm_defined",
                    argv=(
                        str(request.program.value),
                        "--defined-only",
                        "--demangle",
                        "--numeric-sort",
                        str(request.binary.value),
                    ),
                    cwd=request.cwd,
                    policy=self._policy(request.deadline_secs),
                )
            case LlvmSymbolizerAddressRequest():
                return AsyncInvocationPlan(
                    tool=AsyncToolId.LLVM_SYMBOLIZER,
                    operation="llvm_symbolizer_address",
                    argv=(
                        str(request.program.value),
                        "--inlining=false",
                        f"--obj={request.binary.value}",
                        request.address.value,
                    ),
                    cwd=request.cwd,
                    policy=self._policy(request.deadline_secs),
                )
            case _:
                assert_never(request)


__all__ = [
    "DEFENDER_EXCLUSIONS_SCRIPT",
    "PROCESS_CPU_SNAPSHOT_SCRIPT",
    "AsyncBenchManifest",
    "AsyncHostProbeManifest",
    "BenchToolRequest",
    "ContainerName",
    "ContainerPath",
    "DarwinTarget",
    "DefenderExclusionsRequest",
    "DockerBuildSoldrRequest",
    "DockerRemovePathRequest",
    "DockerSoldrDylintRequest",
    "DockerSoldrStatusRequest",
    "ExecutablePath",
    "HexAddress",
    "HostProbeRequest",
    "LlvmNmDefinedRequest",
    "LlvmSymbolizerAddressRequest",
    "ProcessCpuSnapshotRequest",
    "SoldrDarwinReleaseBuildRequest",
    "SoldrDylintWorkspaceRequest",
    "SoldrWorkspaceReleaseBuildRequest",
]
