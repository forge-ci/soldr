"""Pure, side-effect-free Docker & DockerCli invocation manifest (soldr#5717).

Only this module spells ``docker`` / ``DockerCli.exe`` flags, subcommands,
and Go ``--format`` templates. Rendering performs zero filesystem or subprocess
I/O (no ``.resolve()``) and produces deterministic ``AsyncInvocationPlan``
records with secret-value tracking for redaction.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import re
from dataclasses import dataclass, field
from pathlib import Path
from typing import assert_never

from ._async_transport import (
    AsyncCommandPolicy,
    AsyncInvocationPlan,
    AsyncToolId,
    CancellationToken,
    OutputLimits,
    StdioMode,
)
from .async_docker_types import (
    BindMount,
    BuilderName,
    ContainerCopyPath,
    ContainerName,
    ContainerPath,
    DockerCapability,
    DockerCliPath,
    DockerCopyEndpoint,
    DockerDevice,
    DockerEnvVar,
    DockerLabel,
    DockerNetworkMode,
    DockerPlatform,
    DockerSecurityOpt,
    EnvFlagStyle,
    HostCopyPath,
    ImageRef,
    InspectField,
    MountStyle,
    VolumeInspectField,
    VolumeMount,
    VolumeName,
    reject_control_chars,
    reject_flag_prefix,
    validate_nonempty_token,
)

_DURATION_RE = re.compile(r"^[0-9]+[smhd]$")
_reject_control_chars = reject_control_chars
_reject_flag_prefix = reject_flag_prefix
_validate_nonempty_token = validate_nonempty_token


@dataclass(frozen=True)
class AsyncDockerOptions:
    """Immutable options for ``AsyncDockerManifest`` / ``AsyncDockerClient``."""

    program: str = "docker"
    cwd: Path | None = None
    deadline_secs: float = 120.0
    cleanup_budget_secs: float = 2.0
    output_limits: OutputLimits = field(default_factory=OutputLimits)
    cancellation: CancellationToken | None = None

    def __post_init__(self) -> None:
        if self.deadline_secs <= 0:
            raise ValueError(
                f"deadline_secs must be positive, got {self.deadline_secs!r}"
            )
        _validate_nonempty_token(self.program, "docker program")


# --- Typed Request Union ----------------------------------------------------


@dataclass(frozen=True)
class DockerVersionRequest:
    """Run ``docker version [--format {{.Server.Version}}]``."""

    server_version_only: bool = False


@dataclass(frozen=True)
class DockerInfoRequest:
    """Run ``docker info [--format {{.OSType}}]``."""

    os_type_only: bool = False


@dataclass(frozen=True)
class DockerSwitchLinuxEngineRequest:
    """Run Windows ``DockerCli.exe -SwitchLinuxEngine``."""

    cli_path: DockerCliPath


@dataclass(frozen=True)
class DockerImageInspectRequest:
    """Run ``docker image inspect <image>``."""

    image: ImageRef


@dataclass(frozen=True)
class DockerImageListRequest:
    """Run ``docker images [reference]``."""

    reference: ImageRef | None = None


@dataclass(frozen=True)
class DockerImagePullRequest:
    """Acquire the requested image and platform before container execution."""

    image: ImageRef
    platform: DockerPlatform


@dataclass(frozen=True)
class DockerImageRemoveRequest:
    """Run ``docker image rm [--force] <images...>``."""

    images: tuple[ImageRef, ...]
    force: bool = False

    def __post_init__(self) -> None:
        if not self.images:
            raise ValueError("image remove requires at least one image reference")


@dataclass(frozen=True)
class DockerBuildRequest:
    """Run ``docker build`` from either a context directory or stdin Dockerfile."""

    tag: ImageRef
    context_path: str | None = None
    dockerfile: str | None = None
    stdin_dockerfile: bytes | None = None
    no_cache: bool = False
    provenance_false: bool = False
    labels: tuple[DockerLabel, ...] = ()

    def __post_init__(self) -> None:
        if (self.context_path is None) == (self.stdin_dockerfile is None):
            raise ValueError(
                "exactly one of context_path or stdin_dockerfile must be provided"
            )
        if self.context_path is not None:
            if not self.context_path:
                raise ValueError("context_path must be non-empty")
            _reject_control_chars(self.context_path, "context_path")
            _reject_flag_prefix(self.context_path, "context_path")
        if self.dockerfile is not None:
            if not self.dockerfile:
                raise ValueError("dockerfile path must be non-empty")
            _reject_control_chars(self.dockerfile, "dockerfile")
            _reject_flag_prefix(self.dockerfile, "dockerfile")


@dataclass(frozen=True)
class DockerBuildxVersionRequest:
    """Run ``docker buildx version``."""


@dataclass(frozen=True)
class DockerBuildxInspectRequest:
    """Run ``docker buildx inspect <builder>``."""

    builder: BuilderName


@dataclass(frozen=True)
class DockerBuildxCreateRequest:
    """Run ``docker buildx create --name <builder>``."""

    builder: BuilderName


@dataclass(frozen=True)
class DockerBuildxBuildRequest:
    """Run ``docker buildx build --builder <builder> ...``."""

    builder: BuilderName
    tag: ImageRef
    context_path: str
    dockerfile: str | None = None
    load: bool = True
    provenance_false: bool = False
    labels: tuple[DockerLabel, ...] = ()

    def __post_init__(self) -> None:
        if not self.context_path:
            raise ValueError("context_path must be non-empty")
        _reject_control_chars(self.context_path, "context_path")
        _reject_flag_prefix(self.context_path, "context_path")
        if self.dockerfile is not None:
            if not self.dockerfile:
                raise ValueError("dockerfile path must be non-empty")
            _reject_control_chars(self.dockerfile, "dockerfile")
            _reject_flag_prefix(self.dockerfile, "dockerfile")


@dataclass(frozen=True)
class DockerBuildxPruneRequest:
    """Prune BuildKit cache records scoped strictly to one named builder."""

    builder: BuilderName
    until: str = "24h"
    force: bool = True

    def __post_init__(self) -> None:
        _reject_control_chars(self.until, "until duration")
        if not _DURATION_RE.match(self.until):
            raise ValueError(f"invalid buildx prune duration: {self.until!r}")


@dataclass(frozen=True)
class DockerBuildxRemoveRequest:
    """Run ``docker buildx rm [--force] <builder>``."""

    builder: BuilderName
    force: bool = False


@dataclass(frozen=True)
class DockerCreateRequest:
    """Run ``docker create --name <name> ... <image> [command...]``."""

    name: ContainerName
    image: ImageRef
    init: bool = False
    capabilities: tuple[DockerCapability, ...] = ()
    security_opts: tuple[DockerSecurityOpt, ...] = ()
    labels: tuple[DockerLabel, ...] = ()
    bind_mounts: tuple[BindMount, ...] = ()
    volume_mounts: tuple[VolumeMount, ...] = ()
    env_vars: tuple[DockerEnvVar, ...] = ()
    workdir: ContainerPath | None = None
    command: tuple[str, ...] = ()


@dataclass(frozen=True)
class DockerStartRequest:
    """Run ``docker start <container>``."""

    container: ContainerName


@dataclass(frozen=True)
class DockerStopRequest:
    """Run ``docker stop [--time N | --timeout N] <container>``."""

    container: ContainerName
    timeout_secs: int | None = None
    use_short_time_flag: bool = False

    def __post_init__(self) -> None:
        if self.timeout_secs is not None and self.timeout_secs < 0:
            raise ValueError(
                f"timeout_secs must be non-negative, got {self.timeout_secs}"
            )


@dataclass(frozen=True)
class DockerRemoveRequest:
    """Run ``docker rm [-f] <containers...>``."""

    containers: tuple[ContainerName, ...]
    force: bool = False

    def __post_init__(self) -> None:
        if not self.containers:
            raise ValueError("container remove requires at least one container name")


@dataclass(frozen=True)
class DockerInspectRequest:
    """Run ``docker [container] inspect [--format ...] <container>``."""

    container: ContainerName
    field: InspectField = InspectField.JSON
    explicit_container_subcommand: bool = False


@dataclass(frozen=True)
class DockerPsRequest:
    """Run ``docker ps [-a] [--filter label=<key>] [--format ...]``."""

    all_containers: bool = False
    label_filter: str | None = None
    label_column: str | None = None

    def __post_init__(self) -> None:
        if self.label_filter is not None:
            _validate_nonempty_token(self.label_filter, "label filter")
        if self.label_column is not None:
            _validate_nonempty_token(self.label_column, "label column")
            if (
                '"' in self.label_column
                or "{" in self.label_column
                or "}" in self.label_column
            ):
                raise ValueError(
                    f"label column must not contain quotes or braces: {self.label_column!r}"
                )


@dataclass(frozen=True)
class DockerLogsRequest:
    """Run ``docker logs [--timestamps] <container>``."""

    container: ContainerName
    timestamps: bool = False


@dataclass(frozen=True)
class DockerCpRequest:
    """Run ``docker cp <source> <destination>``."""

    source: DockerCopyEndpoint
    destination: DockerCopyEndpoint


@dataclass(frozen=True)
class DockerRunRequest:
    """Run ``docker run ... <image> [command...]``."""

    image: ImageRef
    command: tuple[str, ...] = ()
    remove: bool = False
    detach: bool = False
    init: bool = False
    interactive: bool = False
    name: ContainerName | None = None
    platform: DockerPlatform | None = None
    network: DockerNetworkMode | None = None
    devices: tuple[DockerDevice, ...] = ()
    capabilities: tuple[DockerCapability, ...] = ()
    stop_timeout_secs: int | None = None
    bind_mounts: tuple[BindMount, ...] = ()
    volume_mounts: tuple[VolumeMount, ...] = ()
    env_vars: tuple[DockerEnvVar, ...] = ()
    env_flag_style: EnvFlagStyle = EnvFlagStyle.SHORT
    workdir: ContainerPath | None = None
    stdin_bytes: bytes | None = None
    require_local_image: bool = False

    def __post_init__(self) -> None:
        if self.remove and self.detach:
            raise ValueError("docker run cannot combine remove=True and detach=True")
        if self.stop_timeout_secs is not None and self.stop_timeout_secs < 0:
            raise ValueError(
                f"stop_timeout_secs must be non-negative, got {self.stop_timeout_secs}"
            )


@dataclass(frozen=True)
class DockerExecRequest:
    """Run ``docker exec ... <container> <command...>``."""

    container: ContainerName
    command: tuple[str, ...]
    interactive: bool = False
    tty: bool = False
    env_vars: tuple[DockerEnvVar, ...] = ()
    workdir: ContainerPath | None = None
    stdin_bytes: bytes | None = None

    def __post_init__(self) -> None:
        if not self.command:
            raise ValueError("docker exec requires a non-empty command")


@dataclass(frozen=True)
class DockerVolumeCreateRequest:
    """Run ``docker volume create [--label k=v]... <volume>``."""

    volume: VolumeName
    labels: tuple[DockerLabel, ...] = ()


@dataclass(frozen=True)
class DockerVolumeInspectRequest:
    """Run ``docker volume inspect [--format ...] <volume>``."""

    volume: VolumeName
    field: VolumeInspectField = VolumeInspectField.JSON


@dataclass(frozen=True)
class DockerVolumeListRequest:
    """Run ``docker volume ls [--filter name=<prefix>]``."""

    name_filter: str | None = None

    def __post_init__(self) -> None:
        if self.name_filter is not None:
            _validate_nonempty_token(self.name_filter, "volume name filter")


@dataclass(frozen=True)
class DockerVolumeRemoveRequest:
    """Run ``docker volume rm [--force] <volumes...>``."""

    volumes: tuple[VolumeName, ...]
    force: bool = False

    def __post_init__(self) -> None:
        if not self.volumes:
            raise ValueError("volume remove requires at least one volume name")


AsyncDockerRequest = (
    DockerVersionRequest
    | DockerInfoRequest
    | DockerSwitchLinuxEngineRequest
    | DockerImageInspectRequest
    | DockerImageListRequest
    | DockerImagePullRequest
    | DockerImageRemoveRequest
    | DockerBuildRequest
    | DockerBuildxVersionRequest
    | DockerBuildxInspectRequest
    | DockerBuildxCreateRequest
    | DockerBuildxBuildRequest
    | DockerBuildxPruneRequest
    | DockerBuildxRemoveRequest
    | DockerCreateRequest
    | DockerStartRequest
    | DockerStopRequest
    | DockerRemoveRequest
    | DockerInspectRequest
    | DockerPsRequest
    | DockerLogsRequest
    | DockerCpRequest
    | DockerRunRequest
    | DockerExecRequest
    | DockerVolumeCreateRequest
    | DockerVolumeInspectRequest
    | DockerVolumeListRequest
    | DockerVolumeRemoveRequest
)


@dataclass(frozen=True)
class _RenderedDockerOp:
    tool: AsyncToolId
    operation: str
    argv: tuple[str, ...]
    stdin_bytes: bytes | None = None
    extra_secrets: tuple[str, ...] = ()


def _collect_secrets(env_vars: tuple[DockerEnvVar, ...]) -> tuple[str, ...]:
    return tuple(var.value for var in env_vars if var.is_sensitive and var.value)


# stringly: edge
# pyrighter: edge
def _network_mode_wire(mode: DockerNetworkMode) -> str:
    return mode.value


# stringly: edge
# pyrighter: edge
def _env_flag_style_wire(style: EnvFlagStyle) -> str:
    return style.value


# stringly: edge
# pyrighter: edge
def _inspect_field_wire(field: InspectField) -> str:
    return field.value


# stringly: edge
# pyrighter: edge
def _volume_inspect_field_wire(field: VolumeInspectField) -> str:
    return field.value


def _append_run_runtime_flags(argv: list[str], req: DockerRunRequest) -> None:
    for flag, enabled in (
        ("--rm", req.remove),
        ("--pull=never", req.require_local_image),
        ("-d", req.detach),
        ("--init", req.init),
        ("-i", req.interactive),
    ):
        if enabled:
            argv.append(flag)
    if req.name is not None:
        argv.extend(["--name", req.name.value])
    if req.platform is not None:
        argv.extend(["--platform", req.platform.value])
    if req.network is not None:
        argv.append(f"--network={_network_mode_wire(req.network)}")
    argv.extend(f"--device={device.host_path}" for device in req.devices)
    argv.extend(f"--cap-add={cap.value}" for cap in req.capabilities)
    if req.stop_timeout_secs is not None:
        argv.append(f"--stop-timeout={req.stop_timeout_secs}")


def _render_run(program: str, req: DockerRunRequest) -> _RenderedDockerOp:
    argv: list[str] = [program, "run"]
    _append_run_runtime_flags(argv, req)
    for env_var in req.env_vars:
        argv.extend([_env_flag_style_wire(req.env_flag_style), env_var.render()])
    for bind in req.bind_mounts:
        argv.extend(bind.render_args())
    for vol in req.volume_mounts:
        argv.extend(vol.render_args())
    if req.workdir is not None:
        argv.extend(["-w", req.workdir.value])
    argv.append(req.image.value)
    argv.extend(req.command)
    return _RenderedDockerOp(
        tool=AsyncToolId.DOCKER,
        operation="run",
        argv=tuple(argv),
        stdin_bytes=req.stdin_bytes,
        extra_secrets=_collect_secrets(req.env_vars),
    )


def _render_create(program: str, req: DockerCreateRequest) -> _RenderedDockerOp:
    argv: list[str] = [program, "create", "--name", req.name.value]
    if req.init:
        argv.append("--init")
    for cap in req.capabilities:
        argv.append(f"--cap-add={cap.value}")
    for opt in req.security_opts:
        argv.extend(["--security-opt", opt.value])
    for label in req.labels:
        argv.extend(["--label", label.render()])
    for bind in req.bind_mounts:
        argv.extend(bind.render_args())
    for vol in req.volume_mounts:
        argv.extend(vol.render_args())
    for env_var in req.env_vars:
        argv.extend(["-e", env_var.render()])
    if req.workdir is not None:
        argv.extend(["-w", req.workdir.value])
    argv.append(req.image.value)
    argv.extend(req.command)
    return _RenderedDockerOp(
        tool=AsyncToolId.DOCKER,
        operation="create",
        argv=tuple(argv),
        extra_secrets=_collect_secrets(req.env_vars),
    )


def _render_exec(program: str, req: DockerExecRequest) -> _RenderedDockerOp:
    argv: list[str] = [program, "exec"]
    if req.interactive and req.tty:
        argv.append("-it")
    elif req.interactive:
        argv.append("-i")
    elif req.tty:
        argv.append("-t")
    for env_var in req.env_vars:
        argv.extend(["-e", env_var.render()])
    if req.workdir is not None:
        argv.extend(["-w", req.workdir.value])
    argv.append(req.container.value)
    argv.extend(req.command)
    return _RenderedDockerOp(
        tool=AsyncToolId.DOCKER,
        operation="exec",
        argv=tuple(argv),
        stdin_bytes=req.stdin_bytes,
        extra_secrets=_collect_secrets(req.env_vars),
    )


def _render_build(program: str, req: DockerBuildRequest) -> _RenderedDockerOp:
    argv: list[str] = [program, "build"]
    if req.no_cache:
        argv.append("--no-cache")
    if req.provenance_false:
        argv.append("--provenance=false")
    for label in req.labels:
        argv.extend(["--label", label.render()])
    if req.dockerfile is not None:
        argv.extend(["-f", req.dockerfile])
    argv.extend(["-t", req.tag.value])
    argv.append("-" if req.stdin_dockerfile is not None else (req.context_path or "."))
    return _RenderedDockerOp(
        tool=AsyncToolId.DOCKER,
        operation="build",
        argv=tuple(argv),
        stdin_bytes=req.stdin_dockerfile,
    )


def _render_buildx_build(
    program: str, req: DockerBuildxBuildRequest
) -> _RenderedDockerOp:
    argv: list[str] = [program, "buildx", "build", "--builder", req.builder.value]
    if req.load:
        argv.append("--load")
    if req.provenance_false:
        argv.append("--provenance=false")
    for label in req.labels:
        argv.extend(["--label", label.render()])
    if req.dockerfile is not None:
        argv.extend(["-f", req.dockerfile])
    argv.extend(["-t", req.tag.value, req.context_path])
    return _RenderedDockerOp(
        tool=AsyncToolId.DOCKER, operation="buildx_build", argv=tuple(argv)
    )


def _render_docker_op(program: str, request: AsyncDockerRequest) -> _RenderedDockerOp:  # noqa: C901
    match request:
        case DockerVersionRequest(server_version_only=server_only):
            tail = (
                ("version", "--format", "{{.Server.Version}}")
                if server_only
                else ("version",)
            )
            return _RenderedDockerOp(AsyncToolId.DOCKER, "version", (program, *tail))
        case DockerInfoRequest(os_type_only=os_only):
            tail = ("info", "--format", "{{.OSType}}") if os_only else ("info",)
            return _RenderedDockerOp(AsyncToolId.DOCKER, "info", (program, *tail))
        case DockerSwitchLinuxEngineRequest(cli_path=cli_path):
            return _RenderedDockerOp(
                AsyncToolId.DOCKER_CLI,
                "switch_linux_engine",
                (cli_path.value, "-SwitchLinuxEngine"),
            )
        case DockerImageInspectRequest(image=image):
            return _RenderedDockerOp(
                AsyncToolId.DOCKER,
                "image_inspect",
                (program, "image", "inspect", image.value),
            )
        case DockerImageListRequest(reference=ref):
            argv = (
                (program, "images", ref.value)
                if ref is not None
                else (program, "images")
            )
            return _RenderedDockerOp(AsyncToolId.DOCKER, "image_list", argv)
        case DockerImagePullRequest(image=image, platform=platform):
            return _RenderedDockerOp(
                AsyncToolId.DOCKER,
                "image_pull",
                (program, "pull", "--platform", platform.value, image.value),
            )
        case DockerImageRemoveRequest(images=images, force=force):
            argv_l = [program, "image", "rm"]
            if force:
                argv_l.append("--force")
            argv_l.extend(img.value for img in images)
            return _RenderedDockerOp(AsyncToolId.DOCKER, "image_remove", tuple(argv_l))
        case DockerBuildRequest():
            return _render_build(program, request)
        case DockerBuildxVersionRequest():
            return _RenderedDockerOp(
                AsyncToolId.DOCKER, "buildx_version", (program, "buildx", "version")
            )
        case DockerBuildxInspectRequest(builder=builder):
            return _RenderedDockerOp(
                AsyncToolId.DOCKER,
                "buildx_inspect",
                (program, "buildx", "inspect", builder.value),
            )
        case DockerBuildxCreateRequest(builder=builder):
            return _RenderedDockerOp(
                AsyncToolId.DOCKER,
                "buildx_create",
                (program, "buildx", "create", "--name", builder.value),
            )
        case DockerBuildxBuildRequest():
            return _render_buildx_build(program, request)
        case DockerBuildxPruneRequest(builder=builder, until=until, force=force):
            argv_l = [
                program,
                "buildx",
                "prune",
                "--builder",
                builder.value,
                "--filter",
                f"until={until}",
            ]
            if force:
                argv_l.append("--force")
            return _RenderedDockerOp(AsyncToolId.DOCKER, "buildx_prune", tuple(argv_l))
        case DockerBuildxRemoveRequest(builder=builder, force=force):
            argv_l = [program, "buildx", "rm"]
            if force:
                argv_l.append("--force")
            argv_l.append(builder.value)
            return _RenderedDockerOp(AsyncToolId.DOCKER, "buildx_remove", tuple(argv_l))
        case DockerCreateRequest():
            return _render_create(program, request)
        case DockerStartRequest(container=container):
            return _RenderedDockerOp(
                AsyncToolId.DOCKER, "start", (program, "start", container.value)
            )
        case DockerStopRequest(
            container=container, timeout_secs=timeout, use_short_time_flag=short_flag
        ):
            argv_l = [program, "stop"]
            if timeout is not None:
                argv_l.extend(["--time" if short_flag else "--timeout", str(timeout)])
            argv_l.append(container.value)
            return _RenderedDockerOp(AsyncToolId.DOCKER, "stop", tuple(argv_l))
        case DockerRemoveRequest(containers=containers, force=force):
            argv_l = [program, "rm"]
            if force:
                argv_l.append("-f")
            argv_l.extend(c.value for c in containers)
            return _RenderedDockerOp(AsyncToolId.DOCKER, "remove", tuple(argv_l))
        case DockerInspectRequest(
            container=container, field=field_sel, explicit_container_subcommand=explicit
        ):
            argv_l = (
                [program, "container", "inspect"] if explicit else [program, "inspect"]
            )
            if field_sel is not InspectField.JSON:
                argv_l.extend(["--format", _inspect_field_wire(field_sel)])
            argv_l.append(container.value)
            return _RenderedDockerOp(AsyncToolId.DOCKER, "inspect", tuple(argv_l))
        case DockerPsRequest(
            all_containers=all_c, label_filter=label_filter, label_column=label_col
        ):
            argv_l = [program, "ps"]
            if all_c:
                argv_l.append("-a")
            if label_filter is not None:
                argv_l.extend(["--filter", f"label={label_filter}"])
            if label_col is not None:
                argv_l.extend(
                    ["--format", f'{{{{.Names}}}}\t{{{{.Label "{label_col}"}}}}']
                )
            return _RenderedDockerOp(AsyncToolId.DOCKER, "ps", tuple(argv_l))
        case DockerLogsRequest(container=container, timestamps=timestamps):
            argv_l = [program, "logs"]
            if timestamps:
                argv_l.append("--timestamps")
            argv_l.append(container.value)
            return _RenderedDockerOp(AsyncToolId.DOCKER, "logs", tuple(argv_l))
        case DockerCpRequest(source=source, destination=destination):
            return _RenderedDockerOp(
                AsyncToolId.DOCKER,
                "cp",
                (program, "cp", source.render(), destination.render()),
            )
        case DockerRunRequest():
            return _render_run(program, request)
        case DockerExecRequest():
            return _render_exec(program, request)
        case DockerVolumeCreateRequest(volume=volume, labels=labels):
            argv_l = [program, "volume", "create"]
            for label in labels:
                argv_l.extend(["--label", label.render()])
            argv_l.append(volume.value)
            return _RenderedDockerOp(AsyncToolId.DOCKER, "volume_create", tuple(argv_l))
        case DockerVolumeInspectRequest(volume=volume, field=field_sel):
            argv_l = [program, "volume", "inspect"]
            if field_sel is not VolumeInspectField.JSON:
                argv_l.extend(["--format", _volume_inspect_field_wire(field_sel)])
            argv_l.append(volume.value)
            return _RenderedDockerOp(
                AsyncToolId.DOCKER, "volume_inspect", tuple(argv_l)
            )
        case DockerVolumeListRequest(name_filter=name_filter):
            argv_l = [program, "volume", "ls"]
            if name_filter is not None:
                argv_l.extend(["--filter", f"name={name_filter}"])
            return _RenderedDockerOp(AsyncToolId.DOCKER, "volume_list", tuple(argv_l))
        case DockerVolumeRemoveRequest(volumes=volumes, force=force):
            argv_l = [program, "volume", "rm"]
            if force:
                argv_l.append("--force")
            argv_l.extend(v.value for v in volumes)
            return _RenderedDockerOp(AsyncToolId.DOCKER, "volume_remove", tuple(argv_l))
        case _:
            assert_never(request)


def redact_plan_argv(plan: AsyncInvocationPlan) -> tuple[str, ...]:
    """Return a display-safe argv tuple with all secret env values redacted."""
    if not plan.extra_secrets:
        return plan.argv
    redacted: list[str] = []
    for token in plan.argv:
        cleaned = token
        for secret in plan.extra_secrets:
            if secret and secret in cleaned:
                cleaned = cleaned.replace(secret, "[REDACTED]")
        redacted.append(cleaned)
    return tuple(redacted)


class AsyncDockerManifest:
    """Pure renderer translating typed Docker requests into ``AsyncInvocationPlan``."""

    def __init__(self, options: AsyncDockerOptions | None = None) -> None:
        self._options = options or AsyncDockerOptions()

    @property
    def options(self) -> AsyncDockerOptions:
        return self._options

    def render(
        self,
        request: AsyncDockerRequest,
        *,
        deadline_secs: float | None = None,
        stdio_mode: StdioMode = StdioMode.CAPTURE,
        stdout_path: Path | None = None,
        stderr_path: Path | None = None,
        cwd: Path | None = None,
    ) -> AsyncInvocationPlan:
        """Purely render ``request`` with zero filesystem or subprocess I/O."""
        effective_deadline = (
            self._options.deadline_secs if deadline_secs is None else deadline_secs
        )
        if effective_deadline <= 0:
            raise ValueError(
                f"deadline_secs must be positive, got {effective_deadline!r}"
            )
        rendered = _render_docker_op(self._options.program, request)
        policy = AsyncCommandPolicy(
            deadline_secs=effective_deadline,
            cleanup_budget_secs=self._options.cleanup_budget_secs,
            output_limits=self._options.output_limits,
            cancellation=self._options.cancellation,
        )
        return AsyncInvocationPlan(
            tool=rendered.tool,
            operation=rendered.operation,
            argv=rendered.argv,
            cwd=self._options.cwd if cwd is None else cwd,
            policy=policy,
            stdin_bytes=rendered.stdin_bytes,
            stdio_mode=stdio_mode,
            stdout_path=stdout_path,
            stderr_path=stderr_path,
            extra_secrets=rendered.extra_secrets,
        )


__all__ = [
    "AsyncDockerManifest",
    "AsyncDockerOptions",
    "AsyncDockerRequest",
    "BindMount",
    "BuilderName",
    "ContainerCopyPath",
    "ContainerName",
    "ContainerPath",
    "DockerBuildRequest",
    "DockerBuildxBuildRequest",
    "DockerBuildxCreateRequest",
    "DockerBuildxInspectRequest",
    "DockerBuildxPruneRequest",
    "DockerBuildxRemoveRequest",
    "DockerBuildxVersionRequest",
    "DockerCapability",
    "DockerCliPath",
    "DockerCopyEndpoint",
    "DockerCpRequest",
    "DockerCreateRequest",
    "DockerDevice",
    "DockerEnvVar",
    "DockerExecRequest",
    "DockerImageInspectRequest",
    "DockerImageListRequest",
    "DockerImagePullRequest",
    "DockerImageRemoveRequest",
    "DockerInfoRequest",
    "DockerInspectRequest",
    "DockerLabel",
    "DockerLogsRequest",
    "DockerNetworkMode",
    "DockerPlatform",
    "DockerPsRequest",
    "DockerRemoveRequest",
    "DockerRunRequest",
    "DockerSecurityOpt",
    "DockerStartRequest",
    "DockerStopRequest",
    "DockerSwitchLinuxEngineRequest",
    "DockerVersionRequest",
    "DockerVolumeCreateRequest",
    "DockerVolumeInspectRequest",
    "DockerVolumeListRequest",
    "DockerVolumeRemoveRequest",
    "EnvFlagStyle",
    "HostCopyPath",
    "ImageRef",
    "InspectField",
    "MountStyle",
    "VolumeInspectField",
    "VolumeMount",
    "VolumeName",
    "redact_plan_argv",
]
