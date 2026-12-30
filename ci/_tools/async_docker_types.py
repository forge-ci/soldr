"""Pure Docker value types, errors, and JSON response decoders (soldr#5717).

Contains zero subprocess calls, zero filesystem I/O, and zero Docker CLI argv
construction (which lives exclusively in ``ci/_tools/async_docker_manifest.py``).
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import json
import re
from collections.abc import Sequence
from dataclasses import dataclass
from enum import Enum
from pathlib import PurePosixPath
from typing import Any, NewType, cast

from ._async_transport import PartialOutputStatus, redact_sensitive

_DOCKER_NAME_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9_.-]*$")
_ENV_NAME_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*$")
_CAPABILITY_RE = re.compile(r"^[A-Z][A-Z0-9_]*$")
_PLATFORM_RE = re.compile(r"^[a-z0-9_.-]+/[a-z0-9_.-]+(?:/[a-z0-9_.-]+)?$")
_SECRET_NAME_TOKENS: tuple[str, ...] = (
    "TOKEN",
    "SECRET",
    "PASSWORD",
    "PRIVATE_KEY",
    "API_KEY",
    "ACCESS_KEY",
)


def reject_control_chars(value: str, label: str) -> None:
    if "\x00" in value or "\n" in value or "\r" in value:
        raise ValueError(f"{label} must not contain NUL or newline characters")


def reject_flag_prefix(value: str, label: str) -> None:
    if value.startswith("-"):
        raise ValueError(f"{label} must not start with '-': {value!r}")


def validate_nonempty_token(value: str, label: str) -> None:
    if not value or any(ch.isspace() for ch in value):
        raise ValueError(f"{label} must be non-empty without whitespace: {value!r}")
    reject_control_chars(value, label)
    reject_flag_prefix(value, label)


@dataclass(frozen=True)
class ImageRef:
    """Validated Docker image reference (tag or digest)."""

    value: str

    def __post_init__(self) -> None:
        validate_nonempty_token(self.value, "image reference")


@dataclass(frozen=True)
class ContainerName:
    """Validated Docker container name."""

    value: str

    def __post_init__(self) -> None:
        reject_control_chars(self.value, "container name")
        if not _DOCKER_NAME_RE.match(self.value):
            raise ValueError(f"invalid container name: {self.value!r}")


@dataclass(frozen=True)
class VolumeName:
    """Validated Docker named volume."""

    value: str

    def __post_init__(self) -> None:
        reject_control_chars(self.value, "volume name")
        if not _DOCKER_NAME_RE.match(self.value):
            raise ValueError(f"invalid volume name: {self.value!r}")


@dataclass(frozen=True)
class BuilderName:
    """Validated Docker Buildx builder name."""

    value: str

    def __post_init__(self) -> None:
        reject_control_chars(self.value, "builder name")
        if not _DOCKER_NAME_RE.match(self.value):
            raise ValueError(f"invalid builder name: {self.value!r}")


@dataclass(frozen=True)
class ContainerPath:
    """Validated absolute POSIX path inside a container."""

    value: str

    def __post_init__(self) -> None:
        reject_control_chars(self.value, "container path")
        if not self.value.startswith("/"):
            raise ValueError(f"container path must be absolute: {self.value!r}")


@dataclass(frozen=True)
class DockerPlatform:
    """Validated ``--platform`` spec such as ``linux/amd64``."""

    value: str

    def __post_init__(self) -> None:
        reject_control_chars(self.value, "platform")
        if not _PLATFORM_RE.match(self.value):
            raise ValueError(f"invalid docker platform: {self.value!r}")


@dataclass(frozen=True)
class DockerLabel:
    """Validated ``key=value`` Docker label."""

    key: str
    value: str

    def __post_init__(self) -> None:
        validate_nonempty_token(self.key, "label key")
        if "=" in self.key:
            raise ValueError(f"label key must not contain '=': {self.key!r}")
        reject_control_chars(self.value, "label value")

    def render(self) -> str:
        return f"{self.key}={self.value}"


@dataclass(frozen=True)
class DockerEnvVar:
    """Validated container environment variable with secret-redaction tracking."""

    name: str
    value: str
    secret: bool = False

    def __post_init__(self) -> None:
        reject_control_chars(self.name, "env var name")
        reject_control_chars(self.value, "env var value")
        if not _ENV_NAME_RE.match(self.name):
            raise ValueError(f"invalid env var name: {self.name!r}")

    @property
    def is_sensitive(self) -> bool:
        upper = self.name.upper()
        return self.secret or any(tok in upper for tok in _SECRET_NAME_TOKENS)

    def render(self) -> str:
        return f"{self.name}={self.value}"


class EnvFlagStyle(Enum):
    """Whether container env flags render as ``-e`` or ``--env``."""

    SHORT = "-e"
    LONG = "--env"


class MountStyle(Enum):
    """Whether bind mounts render as ``-v`` or ``--mount``."""

    VOLUME_FLAG = "volume-flag"
    MOUNT_FLAG = "mount-flag"


MountSource = NewType("MountSource", str)


@dataclass(frozen=True)
class BindMount:
    """Validated host-to-container bind mount."""

    source: MountSource
    target: ContainerPath
    read_only: bool = False
    style: MountStyle = MountStyle.VOLUME_FLAG

    def __init__(
        self,
        source: str,
        target: ContainerPath,
        read_only: bool = False,
        style: MountStyle = MountStyle.VOLUME_FLAG,
    ) -> None:
        object.__setattr__(self, "source", MountSource(source))
        object.__setattr__(self, "target", target)
        object.__setattr__(self, "read_only", read_only)
        object.__setattr__(self, "style", style)
        if not self.source:
            raise ValueError("bind mount source must be non-empty")
        reject_control_chars(self.source, "bind mount source")
        reject_flag_prefix(self.source, "bind mount source")
        if self.style is MountStyle.MOUNT_FLAG and (
            "," in self.source or "," in self.target.value
        ):
            raise ValueError("CSV bind mount source/target must not contain ','")

    def render_args(self) -> tuple[str, ...]:
        if self.style is MountStyle.MOUNT_FLAG:
            spec = f"type=bind,source={self.source},target={self.target.value}"
            if self.read_only:
                spec += ",readonly"
            return ("--mount", spec)
        spec = f"{self.source}:{self.target.value}"
        if self.read_only:
            spec += ":ro"
        return ("-v", spec)


@dataclass(frozen=True)
class VolumeMount:
    """Validated named volume mount."""

    volume: VolumeName
    target: ContainerPath
    read_only: bool = False

    def render_args(self) -> tuple[str, ...]:
        spec = f"{self.volume.value}:{self.target.value}"
        if self.read_only:
            spec += ":ro"
        return ("-v", spec)


@dataclass(frozen=True)
class DockerDevice:
    """Validated ``--device=/dev/...`` device mapping."""

    host_path: str

    def __post_init__(self) -> None:
        validate_nonempty_token(self.host_path, "device path")
        if not self.host_path.startswith("/dev/"):
            raise ValueError(f"device path must start with /dev/: {self.host_path!r}")


@dataclass(frozen=True)
class DockerCapability:
    """Validated Linux capability name for ``--cap-add``."""

    value: str

    def __post_init__(self) -> None:
        reject_control_chars(self.value, "capability")
        if not _CAPABILITY_RE.match(self.value):
            raise ValueError(f"invalid Linux capability: {self.value!r}")


@dataclass(frozen=True)
class DockerSecurityOpt:
    """Validated ``--security-opt`` value such as ``seccomp=unconfined``."""

    value: str

    def __post_init__(self) -> None:
        validate_nonempty_token(self.value, "security-opt")


class DockerNetworkMode(Enum):
    """Sealed ``--network`` mode."""

    NONE = "none"
    HOST = "host"
    BRIDGE = "bridge"


@dataclass(frozen=True)
class DockerCliPath:
    """Validated Windows ``DockerCli.exe`` executable path."""

    value: str

    def __post_init__(self) -> None:
        if not self.value:
            raise ValueError("DockerCli.exe path must be non-empty")
        reject_control_chars(self.value, "DockerCli path")
        reject_flag_prefix(self.value, "DockerCli path")
        base = PurePosixPath(self.value.replace("\\", "/")).name.lower()
        # stringly: edge
        if base != "dockercli.exe":
            raise ValueError(f"expected DockerCli.exe path, got: {self.value!r}")


@dataclass(frozen=True)
class ContainerCopyPath:
    """Container endpoint for ``docker cp``."""

    container: ContainerName
    path: ContainerPath

    def render(self) -> str:
        return f"{self.container.value}:{self.path.value}"


@dataclass(frozen=True)
class HostCopyPath:
    """Host filesystem endpoint for ``docker cp``."""

    path: str

    def __post_init__(self) -> None:
        if not self.path:
            raise ValueError("host copy path must be non-empty")
        reject_control_chars(self.path, "host copy path")
        reject_flag_prefix(self.path, "host copy path")

    def render(self) -> str:
        return self.path


DockerCopyEndpoint = ContainerCopyPath | HostCopyPath


class InspectField(Enum):
    """Sealed ``docker inspect`` Go format template selector."""

    JSON = "json"
    STATE_RUNNING = "{{.State.Running}}"
    STATE_STATUS = "{{.State.Status}}"
    ID = "{{.Id}}"


class VolumeInspectField(Enum):
    """Sealed ``docker volume inspect`` Go format template selector."""

    JSON = "json"
    MOUNTPOINT = "{{.Mountpoint}}"
    NAME = "{{.Name}}"


class AsyncDockerErrorKind(Enum):
    """Typed failure classification for async Docker CLI operations."""

    UNAVAILABLE = "unavailable"
    TIMEOUT = "timeout"
    CANCELLED = "cancelled"
    OUTPUT_LIMIT = "output-limit"
    EXIT_ERROR = "exit-error"
    MALFORMED_OUTPUT = "malformed-output"


class AsyncDockerError(Exception):
    """Structured, redacted error raised by ``AsyncDockerClient``."""

    def __init__(
        self,
        kind: AsyncDockerErrorKind,
        operation: str,
        detail: str,
        *,
        returncode: int | None = None,
        partial: PartialOutputStatus | None = None,
        extra_secrets: Sequence[str] = (),
    ) -> None:
        self.kind = kind
        self.operation = operation
        self.returncode = returncode
        self.partial = partial
        self.detail = redact_sensitive(detail, extra_secrets=extra_secrets)
        super().__init__(
            f"docker {operation} failed ({_docker_error_kind_wire(self.kind)}: {self.detail})"
        )


# stringly: edge
# pyrighter: edge
def _docker_error_kind_wire(kind: AsyncDockerErrorKind) -> str:
    return kind.value


@dataclass(frozen=True)
class DockerCommandResult:
    """Decoded completed Docker CLI result."""

    returncode: int
    stdout: str
    stderr: str
    partial: PartialOutputStatus
    elapsed_secs: float


@dataclass(frozen=True)
class DockerVersion:
    """Decoded ``docker version`` probe."""

    server_version: str


class DockerOsType(Enum):
    """Typed Docker engine OS reported by ``docker info --format {{.OSType}}``."""

    LINUX = "linux"
    WINDOWS = "windows"
    OTHER = "other"


# stringly: edge
def parse_docker_os_type(raw: str) -> DockerOsType | None:
    cleaned = raw.strip().lower()
    if not cleaned:
        return None
    if cleaned == "linux":
        return DockerOsType.LINUX
    if cleaned == "windows":
        return DockerOsType.WINDOWS
    return DockerOsType.OTHER


@dataclass(frozen=True)
class DockerInfo:
    """Decoded ``docker info`` probe."""

    os_type: DockerOsType | None
    raw: str


@dataclass(frozen=True)
class ImageInspect:
    """Decoded subset of ``docker image inspect`` JSON."""

    image_id: str | None
    labels: tuple[DockerLabel, ...] | None

    def label_value(self, key: str) -> str | None:
        for label in self.labels or ():
            if label.key == key:
                return label.value
        return None


@dataclass(frozen=True)
class ContainerMount:
    """One mount entry from ``docker inspect`` JSON."""

    source: MountSource
    destination: str


@dataclass(frozen=True)
class PublishedPort:
    """One published host port binding from ``docker inspect`` JSON."""

    container_port: str
    host_port: str


@dataclass(frozen=True)
class ContainerInspect:
    """Decoded subset of ``docker [container] inspect`` JSON."""

    container_id: str | None
    running: bool
    state_name: str | None
    labels: tuple[DockerLabel, ...] | None
    mounts: tuple[ContainerMount, ...]
    host_ports: tuple[PublishedPort, ...]

    def label_value(self, key: str) -> str | None:
        for label in self.labels or ():
            if label.key == key:
                return label.value
        return None

    def mount_source(self, destination: str) -> str | None:
        for mount in self.mounts:
            if mount.destination == destination:
                return mount.source
        return None

    def first_host_port(self, container_port: str) -> str | None:
        for binding in self.host_ports:
            if binding.container_port == container_port:
                return binding.host_port
        return None


@dataclass(frozen=True)
class VolumeMountpoint:
    """Decoded ``docker volume inspect`` mountpoint/name result."""

    name: str
    mountpoint: str


@dataclass(frozen=True)
class DockerPsEntry:
    """One row from ``docker ps --format '{{.Names}}\\t{{.Label ...}}'``."""

    name: str
    label_value: str


@dataclass(frozen=True)
class DockerStreamSummary:
    """Final typed summary returned by ``AsyncDockerLineStream.finish()``."""

    returncode: int
    lines_emitted: int
    stderr_bytes: int
    partial: PartialOutputStatus


def _parse_labels(raw_labels: object) -> tuple[DockerLabel, ...] | None:
    if not isinstance(raw_labels, dict):
        return None
    items: list[DockerLabel] = []
    for k, v in cast(dict[object, object], raw_labels).items():
        if isinstance(k, str) and isinstance(v, str):
            items.append(DockerLabel(k, v))
    return tuple(items)


def _parse_mounts(raw_mounts: object) -> tuple[ContainerMount, ...]:
    if not isinstance(raw_mounts, list):
        return ()
    mounts_list: list[ContainerMount] = []
    for entry in cast(list[object], raw_mounts):
        if isinstance(entry, dict):
            entry_map = cast(dict[str, Any], entry)
            src = entry_map.get("Source")
            dst = entry_map.get("Destination")
            if isinstance(src, str) and isinstance(dst, str):
                mounts_list.append(
                    ContainerMount(source=MountSource(src), destination=dst)
                )
    return tuple(mounts_list)


def _parse_host_ports(host_cfg: object) -> tuple[PublishedPort, ...]:
    bindings = (
        cast(dict[str, Any], host_cfg).get("PortBindings")
        if isinstance(host_cfg, dict)
        else None
    )
    if not isinstance(bindings, dict):
        return ()
    ports_list: list[PublishedPort] = []
    for port_key, port_vals in cast(dict[object, object], bindings).items():
        if not (isinstance(port_key, str) and isinstance(port_vals, list)):
            continue
        for item in cast(list[object], port_vals):
            if isinstance(item, dict):
                hp = cast(dict[str, Any], item).get("HostPort")
                if isinstance(hp, str) and hp:
                    ports_list.append(
                        PublishedPort(container_port=port_key, host_port=hp)
                    )
    return tuple(ports_list)


def parse_image_inspect(raw: str) -> ImageInspect | None:
    """Decode ``docker image inspect`` JSON array into ``ImageInspect``."""
    try:
        decoded: object = json.loads(raw)
    except json.JSONDecodeError as exc:
        raise AsyncDockerError(
            AsyncDockerErrorKind.MALFORMED_OUTPUT,
            "image_inspect",
            f"invalid JSON from docker image inspect: {exc}",
        ) from exc
    if not isinstance(decoded, list) or not decoded:
        return None
    first = cast(list[object], decoded)[0]
    fields = cast(dict[str, Any], first) if isinstance(first, dict) else {}
    config = fields.get("Config")
    raw_labels = (
        cast(dict[str, Any], config).get("Labels") if isinstance(config, dict) else None
    )
    image_id = fields.get("Id")
    return ImageInspect(
        image_id=str(image_id) if image_id else None,
        labels=_parse_labels(raw_labels),
    )


def parse_container_inspect(raw: str) -> ContainerInspect | None:
    """Decode ``docker [container] inspect`` JSON array into ``ContainerInspect``."""
    try:
        decoded: object = json.loads(raw)
    except json.JSONDecodeError as exc:
        raise AsyncDockerError(
            AsyncDockerErrorKind.MALFORMED_OUTPUT,
            "inspect",
            f"invalid JSON from docker inspect: {exc}",
        ) from exc
    if not isinstance(decoded, list) or not decoded:
        return None
    first = cast(list[object], decoded)[0]
    fields = cast(dict[str, Any], first) if isinstance(first, dict) else {}
    config = fields.get("Config")
    raw_labels = (
        cast(dict[str, Any], config).get("Labels") if isinstance(config, dict) else None
    )
    state = fields.get("State")
    state_map = cast(dict[str, Any], state) if isinstance(state, dict) else {}
    raw_status = state_map.get("Status")
    status = str(raw_status) if isinstance(raw_status, str) and raw_status else None
    cid = fields.get("Id")
    return ContainerInspect(
        container_id=str(cid) if cid else None,
        running=bool(state_map.get("Running", False)),
        state_name=status,
        labels=_parse_labels(raw_labels),
        mounts=_parse_mounts(fields.get("Mounts")),
        host_ports=_parse_host_ports(fields.get("HostConfig")),
    )
