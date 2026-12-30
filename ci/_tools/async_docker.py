"""Awaitable typed Python Docker CLI client (soldr#5717).

Exposes exclusively ``async def`` operations and a demand-driven async line
stream (``AsyncDockerLineStream``) backed by ``AsyncDockerManifest`` and
``soldr._async_process``. Zero ``docker`` / ``DockerCli.exe`` argv assembly
lives outside ``async_docker_manifest.py``.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

from collections import deque
from collections.abc import AsyncIterator, Sequence
from pathlib import Path
from typing import assert_never

from ._async_transport import (
    AsyncCommandOutcome,
    AsyncCommandStream,
    AsyncCommandTransport,
    AsyncInvocationPlan,
    AsyncStreamTransport,
    OutputStream,
    StdioMode,
    TerminationReason,
    default_async_stream_transport,
    default_async_transport,
)
from .async_docker_manifest import (
    AsyncDockerManifest,
    AsyncDockerOptions,
    AsyncDockerRequest,
    BuilderName,
    ContainerName,
    DockerBuildRequest,
    DockerBuildxBuildRequest,
    DockerBuildxCreateRequest,
    DockerBuildxInspectRequest,
    DockerBuildxPruneRequest,
    DockerBuildxRemoveRequest,
    DockerBuildxVersionRequest,
    DockerCliPath,
    DockerCopyEndpoint,
    DockerCpRequest,
    DockerCreateRequest,
    DockerExecRequest,
    DockerImageInspectRequest,
    DockerImageListRequest,
    DockerImagePullRequest,
    DockerImageRemoveRequest,
    DockerInfoRequest,
    DockerInspectRequest,
    DockerLabel,
    DockerLogsRequest,
    DockerPlatform,
    DockerPsRequest,
    DockerRemoveRequest,
    DockerRunRequest,
    DockerStartRequest,
    DockerStopRequest,
    DockerSwitchLinuxEngineRequest,
    DockerVersionRequest,
    DockerVolumeCreateRequest,
    DockerVolumeInspectRequest,
    DockerVolumeListRequest,
    DockerVolumeRemoveRequest,
    ImageRef,
    InspectField,
    VolumeInspectField,
    VolumeName,
)
from .async_docker_types import (
    AsyncDockerError,
    AsyncDockerErrorKind,
    ContainerInspect,
    ContainerMount,
    DockerCommandResult,
    DockerInfo,
    DockerOsType,
    DockerPsEntry,
    DockerStreamSummary,
    DockerVersion,
    ImageInspect,
    PublishedPort,
    VolumeMountpoint,
    parse_container_inspect,
    parse_docker_os_type,
    parse_image_inspect,
)


def _check_outcome(
    plan: AsyncInvocationPlan,
    outcome: AsyncCommandOutcome,
    *,
    stderr_tail: bytes = b"",
    check_exit: bool = False,
    include_timeout_progress: bool = False,
) -> int:
    match outcome.reason:
        case TerminationReason.COMPLETED:
            rc = outcome.returncode if outcome.returncode is not None else 1
            if check_exit and rc != 0:
                excerpt = (
                    (outcome.stderr or stderr_tail or outcome.stdout)
                    .decode("utf-8", errors="replace")
                    .strip()
                )
                raise AsyncDockerError(
                    AsyncDockerErrorKind.EXIT_ERROR,
                    plan.operation,
                    excerpt or f"exit {rc}",
                    returncode=rc,
                    partial=outcome.partial,
                    extra_secrets=plan.extra_secrets,
                )
            return rc
        case TerminationReason.TIMED_OUT:
            detail = "docker command timed out"
            if include_timeout_progress:
                progress = (outcome.stderr or outcome.stdout)[-1024:].decode(
                    "utf-8", errors="replace"
                )
                detail += f" after {plan.policy.deadline_secs:g}s: {progress.strip()}"
            raise AsyncDockerError(
                AsyncDockerErrorKind.TIMEOUT,
                plan.operation,
                detail,
                partial=outcome.partial,
                extra_secrets=plan.extra_secrets,
            )
        case TerminationReason.CANCELLED:
            raise AsyncDockerError(
                AsyncDockerErrorKind.CANCELLED,
                plan.operation,
                "docker command cancelled",
                partial=outcome.partial,
                extra_secrets=plan.extra_secrets,
            )
        case TerminationReason.OUTPUT_LIMIT_EXCEEDED:
            raise AsyncDockerError(
                AsyncDockerErrorKind.OUTPUT_LIMIT,
                plan.operation,
                f"docker output limit exceeded on {outcome.exceeded_stream}",
                partial=outcome.partial,
                extra_secrets=plan.extra_secrets,
            )
        case TerminationReason.SPAWN_FAILED:
            kind = (
                AsyncDockerErrorKind.UNAVAILABLE
                if outcome.missing_executable
                else AsyncDockerErrorKind.EXIT_ERROR
            )
            raise AsyncDockerError(
                kind,
                plan.operation,
                outcome.spawn_error or "failed to spawn docker",
                partial=outcome.partial,
                extra_secrets=plan.extra_secrets,
            )
        case _:
            assert_never(outcome.reason)


class AsyncDockerLineStream:
    """Demand-driven UTF-8 line stream for long-lived Docker commands."""

    def __init__(self, plan: AsyncInvocationPlan, stream: AsyncCommandStream) -> None:
        self._plan = plan
        self._stream = stream
        self._pending = bytearray()
        self._ready: deque[str] = deque()
        self._stderr_tail = bytearray()
        self._stderr_bytes = 0
        self._lines_emitted = 0
        self._eof = False

    async def __aenter__(self) -> AsyncDockerLineStream:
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
        while (line := await self.next_line()) is not None:
            yield line

    async def next_line(self) -> str | None:
        """Yield the next decoded line (including trailing ``\\n`` when present)."""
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
                    tail = self._pending.decode("utf-8", errors="replace")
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
            raw_line = bytes(self._pending[: nl + 1])
            del self._pending[: nl + 1]
            self._ready.append(raw_line.decode("utf-8", errors="replace"))

    async def aclose(self) -> None:
        """Terminate and reap any still-running Docker process."""
        await self._stream.aclose()

    async def finish(self, *, check: bool = False) -> DockerStreamSummary:
        """Await final process exit and return a typed ``DockerStreamSummary``."""
        outcome = await self._stream.finish()
        rc = _check_outcome(
            self._plan,
            outcome,
            stderr_tail=bytes(self._stderr_tail),
            check_exit=check,
        )
        return DockerStreamSummary(
            returncode=rc,
            lines_emitted=self._lines_emitted,
            stderr_bytes=self._stderr_bytes,
            partial=outcome.partial,
        )


class AsyncDockerClient:
    """Awaitable typed Docker & DockerCli client (soldr#5717)."""

    def __init__(
        self,
        options: AsyncDockerOptions | None = None,
        *,
        transport: AsyncCommandTransport | None = None,
        stream_transport: AsyncStreamTransport | None = None,
    ) -> None:
        self._manifest = AsyncDockerManifest(options)
        self._transport: AsyncCommandTransport = transport or default_async_transport
        self._stream_transport: AsyncStreamTransport = (
            stream_transport or default_async_stream_transport
        )

    @property
    def manifest(self) -> AsyncDockerManifest:
        return self._manifest

    async def _execute(
        self,
        request: AsyncDockerRequest,
        *,
        deadline_secs: float | None = None,
        stdio_mode: StdioMode = StdioMode.CAPTURE,
        stdout_path: Path | None = None,
        stderr_path: Path | None = None,
        cwd: Path | None = None,
        check: bool = False,
    ) -> DockerCommandResult:
        plan = self._manifest.render(
            request,
            deadline_secs=deadline_secs,
            stdio_mode=stdio_mode,
            stdout_path=stdout_path,
            stderr_path=stderr_path,
            cwd=cwd,
        )
        outcome = await self._transport(plan)
        rc = _check_outcome(
            plan,
            outcome,
            check_exit=check,
            include_timeout_progress=isinstance(request, DockerImagePullRequest),
        )
        return DockerCommandResult(
            returncode=rc,
            stdout=outcome.stdout.decode("utf-8", errors="replace"),
            stderr=outcome.stderr.decode("utf-8", errors="replace"),
            partial=outcome.partial,
            elapsed_secs=outcome.elapsed_secs,
        )

    # --- Engine / daemon probes ---------------------------------------------

    async def version(
        self,
        *,
        server_version_only: bool = False,
        deadline_secs: float | None = None,
        stdio_mode: StdioMode = StdioMode.CAPTURE,
        check: bool = False,
    ) -> DockerCommandResult:
        return await self._execute(
            DockerVersionRequest(server_version_only=server_version_only),
            deadline_secs=deadline_secs,
            stdio_mode=stdio_mode,
            check=check,
        )

    async def info(
        self,
        *,
        os_type_only: bool = False,
        deadline_secs: float | None = None,
        check: bool = False,
    ) -> DockerCommandResult:
        return await self._execute(
            DockerInfoRequest(os_type_only=os_type_only),
            deadline_secs=deadline_secs,
            check=check,
        )

    async def info_os_type(
        self, *, deadline_secs: float | None = None
    ) -> DockerInfo | None:
        try:
            res = await self.info(os_type_only=True, deadline_secs=deadline_secs)
        except AsyncDockerError:
            return None
        if res.returncode != 0:
            return None
        return DockerInfo(os_type=parse_docker_os_type(res.stdout), raw=res.stdout)

    async def switch_linux_engine(
        self,
        cli_path: DockerCliPath,
        *,
        deadline_secs: float | None = None,
        stdio_mode: StdioMode = StdioMode.CAPTURE,
        check: bool = True,
    ) -> DockerCommandResult:
        return await self._execute(
            DockerSwitchLinuxEngineRequest(cli_path=cli_path),
            deadline_secs=deadline_secs,
            stdio_mode=stdio_mode,
            check=check,
        )

    # --- Image & BuildKit ops -----------------------------------------------

    async def image_inspect(
        self,
        image: ImageRef,
        *,
        stdout_path: Path | None = None,
        stdio_mode: StdioMode = StdioMode.CAPTURE,
        deadline_secs: float | None = None,
    ) -> ImageInspect | None:
        res = await self._execute(
            DockerImageInspectRequest(image=image),
            deadline_secs=deadline_secs,
            stdio_mode=stdio_mode,
            stdout_path=stdout_path,
        )
        if res.returncode != 0:
            return None
        if stdout_path is not None:
            return parse_image_inspect(stdout_path.read_text(encoding="utf-8"))
        return parse_image_inspect(res.stdout)

    async def image_pull(
        self,
        image: ImageRef,
        *,
        platform: DockerPlatform,
        deadline_secs: float,
    ) -> DockerCommandResult:
        return await self._execute(
            DockerImagePullRequest(image=image, platform=platform),
            deadline_secs=deadline_secs,
            check=True,
        )

    async def image_list(
        self,
        reference: ImageRef | None = None,
        *,
        stdio_mode: StdioMode = StdioMode.CAPTURE,
        deadline_secs: float | None = None,
    ) -> DockerCommandResult:
        return await self._execute(
            DockerImageListRequest(reference=reference),
            deadline_secs=deadline_secs,
            stdio_mode=stdio_mode,
        )

    async def image_remove(
        self,
        images: Sequence[ImageRef],
        *,
        force: bool = False,
        stdio_mode: StdioMode = StdioMode.CAPTURE,
        check: bool = False,
        deadline_secs: float | None = None,
    ) -> DockerCommandResult:
        return await self._execute(
            DockerImageRemoveRequest(images=tuple(images), force=force),
            deadline_secs=deadline_secs,
            stdio_mode=stdio_mode,
            check=check,
        )

    async def build(
        self,
        request: DockerBuildRequest,
        *,
        deadline_secs: float | None = None,
        stdio_mode: StdioMode = StdioMode.CAPTURE,
        stdout_path: Path | None = None,
        check: bool = False,
    ) -> DockerCommandResult:
        return await self._execute(
            request,
            deadline_secs=deadline_secs,
            stdio_mode=stdio_mode,
            stdout_path=stdout_path,
            check=check,
        )

    async def buildx_version(
        self, *, deadline_secs: float | None = None
    ) -> DockerCommandResult:
        return await self._execute(
            DockerBuildxVersionRequest(), deadline_secs=deadline_secs
        )

    async def buildx_inspect(
        self, builder: BuilderName, *, deadline_secs: float | None = None
    ) -> DockerCommandResult:
        return await self._execute(
            DockerBuildxInspectRequest(builder=builder), deadline_secs=deadline_secs
        )

    async def buildx_create(
        self, builder: BuilderName, *, deadline_secs: float | None = None
    ) -> DockerCommandResult:
        return await self._execute(
            DockerBuildxCreateRequest(builder=builder), deadline_secs=deadline_secs
        )

    async def buildx_build(
        self,
        request: DockerBuildxBuildRequest,
        *,
        deadline_secs: float | None = None,
        stdio_mode: StdioMode = StdioMode.CAPTURE,
        check: bool = False,
    ) -> DockerCommandResult:
        return await self._execute(
            request,
            deadline_secs=deadline_secs,
            stdio_mode=stdio_mode,
            check=check,
        )

    async def buildx_prune(
        self,
        builder: BuilderName,
        *,
        until: str = "24h",
        force: bool = True,
        deadline_secs: float | None = None,
    ) -> DockerCommandResult:
        return await self._execute(
            DockerBuildxPruneRequest(builder=builder, until=until, force=force),
            deadline_secs=deadline_secs,
        )

    async def buildx_remove(
        self,
        builder: BuilderName,
        *,
        force: bool = False,
        stdio_mode: StdioMode = StdioMode.CAPTURE,
        check: bool = False,
        deadline_secs: float | None = None,
    ) -> DockerCommandResult:
        return await self._execute(
            DockerBuildxRemoveRequest(builder=builder, force=force),
            deadline_secs=deadline_secs,
            stdio_mode=stdio_mode,
            check=check,
        )

    # --- Container lifecycle & exec -----------------------------------------

    async def create(
        self,
        request: DockerCreateRequest,
        *,
        stdio_mode: StdioMode = StdioMode.CAPTURE,
        check: bool = True,
        deadline_secs: float | None = None,
    ) -> DockerCommandResult:
        return await self._execute(
            request,
            deadline_secs=deadline_secs,
            stdio_mode=stdio_mode,
            check=check,
        )

    async def start(
        self,
        container: ContainerName,
        *,
        stdout_path: Path | None = None,
        stdio_mode: StdioMode = StdioMode.CAPTURE,
        check: bool = False,
        deadline_secs: float | None = None,
    ) -> DockerCommandResult:
        return await self._execute(
            DockerStartRequest(container=container),
            deadline_secs=deadline_secs,
            stdio_mode=stdio_mode,
            stdout_path=stdout_path,
            check=check,
        )

    async def stop(
        self,
        container: ContainerName,
        *,
        timeout_secs: int | None = None,
        use_short_time_flag: bool = False,
        stdout_path: Path | None = None,
        stdio_mode: StdioMode = StdioMode.CAPTURE,
        check: bool = False,
        deadline_secs: float | None = None,
    ) -> DockerCommandResult:
        return await self._execute(
            DockerStopRequest(
                container=container,
                timeout_secs=timeout_secs,
                use_short_time_flag=use_short_time_flag,
            ),
            deadline_secs=deadline_secs,
            stdio_mode=stdio_mode,
            stdout_path=stdout_path,
            check=check,
        )

    async def remove(
        self,
        containers: Sequence[ContainerName],
        *,
        force: bool = False,
        stdio_mode: StdioMode = StdioMode.CAPTURE,
        check: bool = False,
        deadline_secs: float | None = None,
    ) -> DockerCommandResult:
        return await self._execute(
            DockerRemoveRequest(containers=tuple(containers), force=force),
            deadline_secs=deadline_secs,
            stdio_mode=stdio_mode,
            check=check,
        )

    async def inspect_container(
        self,
        container: ContainerName,
        *,
        explicit_container_subcommand: bool = False,
        stdout_path: Path | None = None,
        stdio_mode: StdioMode = StdioMode.CAPTURE,
        deadline_secs: float | None = None,
    ) -> ContainerInspect | None:
        res = await self._execute(
            DockerInspectRequest(
                container=container,
                field=InspectField.JSON,
                explicit_container_subcommand=explicit_container_subcommand,
            ),
            deadline_secs=deadline_secs,
            stdio_mode=stdio_mode,
            stdout_path=stdout_path,
        )
        if res.returncode != 0:
            return None
        if stdout_path is not None:
            return parse_container_inspect(stdout_path.read_text(encoding="utf-8"))
        return parse_container_inspect(res.stdout)

    async def inspect_raw(
        self,
        container: ContainerName,
        *,
        field: InspectField = InspectField.JSON,
        explicit_container_subcommand: bool = False,
        deadline_secs: float | None = None,
    ) -> DockerCommandResult:
        return await self._execute(
            DockerInspectRequest(
                container=container,
                field=field,
                explicit_container_subcommand=explicit_container_subcommand,
            ),
            deadline_secs=deadline_secs,
        )

    async def ps_labeled(
        self,
        label_key: str,
        *,
        all_containers: bool = True,
        deadline_secs: float | None = None,
    ) -> tuple[DockerPsEntry, ...]:
        res = await self._execute(
            DockerPsRequest(
                all_containers=all_containers,
                label_filter=label_key,
                label_column=label_key,
            ),
            deadline_secs=deadline_secs,
        )
        if res.returncode != 0:
            return ()
        entries: list[DockerPsEntry] = []
        for line in res.stdout.splitlines():
            name, sep, raw_val = line.partition("\t")
            if sep and raw_val.strip():
                entries.append(
                    DockerPsEntry(name=name.strip(), label_value=raw_val.strip())
                )
        return tuple(entries)

    async def logs(
        self,
        container: ContainerName,
        *,
        timestamps: bool = False,
        check: bool = False,
        deadline_secs: float | None = None,
    ) -> DockerCommandResult:
        return await self._execute(
            DockerLogsRequest(container=container, timestamps=timestamps),
            deadline_secs=deadline_secs,
            check=check,
        )

    async def cp(
        self,
        source: DockerCopyEndpoint,
        destination: DockerCopyEndpoint,
        *,
        stdio_mode: StdioMode = StdioMode.CAPTURE,
        check: bool = False,
        deadline_secs: float | None = None,
    ) -> DockerCommandResult:
        return await self._execute(
            DockerCpRequest(source=source, destination=destination),
            deadline_secs=deadline_secs,
            stdio_mode=stdio_mode,
            check=check,
        )

    async def run(
        self,
        request: DockerRunRequest,
        *,
        deadline_secs: float | None = None,
        stdio_mode: StdioMode = StdioMode.CAPTURE,
        stdout_path: Path | None = None,
        check: bool = False,
    ) -> DockerCommandResult:
        return await self._execute(
            request,
            deadline_secs=deadline_secs,
            stdio_mode=stdio_mode,
            stdout_path=stdout_path,
            check=check,
        )

    async def stream_run(
        self,
        request: DockerRunRequest,
        *,
        deadline_secs: float | None = None,
        merge_stderr: bool = True,
    ) -> AsyncDockerLineStream:
        plan = self._manifest.render(
            request,
            deadline_secs=deadline_secs,
            stdio_mode=StdioMode.MERGE_STDERR if merge_stderr else StdioMode.CAPTURE,
        )
        stream = await self._stream_transport(plan)
        return AsyncDockerLineStream(plan, stream)

    async def exec_cmd(
        self,
        request: DockerExecRequest,
        *,
        deadline_secs: float | None = None,
        stdio_mode: StdioMode = StdioMode.CAPTURE,
        check: bool = False,
    ) -> DockerCommandResult:
        return await self._execute(
            request,
            deadline_secs=deadline_secs,
            stdio_mode=stdio_mode,
            check=check,
        )

    async def stream_exec(
        self,
        request: DockerExecRequest,
        *,
        deadline_secs: float | None = None,
        merge_stderr: bool = True,
        cwd: Path | None = None,
    ) -> AsyncDockerLineStream:
        plan = self._manifest.render(
            request,
            deadline_secs=deadline_secs,
            stdio_mode=StdioMode.MERGE_STDERR if merge_stderr else StdioMode.CAPTURE,
            cwd=cwd,
        )
        stream = await self._stream_transport(plan)
        return AsyncDockerLineStream(plan, stream)

    # --- Volume ops ---------------------------------------------------------

    async def volume_create(
        self,
        volume: VolumeName,
        *,
        labels: Sequence[DockerLabel] = (),
        stdio_mode: StdioMode = StdioMode.CAPTURE,
        check: bool = False,
        deadline_secs: float | None = None,
    ) -> DockerCommandResult:
        return await self._execute(
            DockerVolumeCreateRequest(volume=volume, labels=tuple(labels)),
            deadline_secs=deadline_secs,
            stdio_mode=stdio_mode,
            check=check,
        )

    async def volume_inspect_field(
        self,
        volume: VolumeName,
        field: VolumeInspectField,
        *,
        deadline_secs: float | None = None,
    ) -> str | None:
        res = await self._execute(
            DockerVolumeInspectRequest(volume=volume, field=field),
            deadline_secs=deadline_secs,
        )
        if res.returncode != 0:
            return None
        val = res.stdout.strip()
        return val or None

    async def volume_mountpoint(
        self, volume: VolumeName, *, deadline_secs: float | None = None
    ) -> VolumeMountpoint | None:
        mp = await self.volume_inspect_field(
            volume, VolumeInspectField.MOUNTPOINT, deadline_secs=deadline_secs
        )
        if mp is None:
            return None
        return VolumeMountpoint(name=volume.value, mountpoint=mp)

    async def volume_list(
        self,
        *,
        name_filter: str | None = None,
        stdio_mode: StdioMode = StdioMode.CAPTURE,
        deadline_secs: float | None = None,
    ) -> DockerCommandResult:
        return await self._execute(
            DockerVolumeListRequest(name_filter=name_filter),
            deadline_secs=deadline_secs,
            stdio_mode=stdio_mode,
        )

    async def volume_remove(
        self,
        volumes: Sequence[VolumeName],
        *,
        force: bool = False,
        stdio_mode: StdioMode = StdioMode.CAPTURE,
        check: bool = False,
        deadline_secs: float | None = None,
    ) -> DockerCommandResult:
        return await self._execute(
            DockerVolumeRemoveRequest(volumes=tuple(volumes), force=force),
            deadline_secs=deadline_secs,
            stdio_mode=stdio_mode,
            check=check,
        )


__all__ = [
    "AsyncDockerClient",
    "AsyncDockerError",
    "AsyncDockerErrorKind",
    "AsyncDockerLineStream",
    "ContainerInspect",
    "ContainerMount",
    "DockerCommandResult",
    "DockerInfo",
    "DockerOsType",
    "DockerPsEntry",
    "DockerStreamSummary",
    "DockerVersion",
    "ImageInspect",
    "PublishedPort",
    "VolumeMountpoint",
    "parse_container_inspect",
    "parse_docker_os_type",
    "parse_image_inspect",
]
