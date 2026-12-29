"""Pure typed invocation manifest for `.github/actions/setup-soldr/` (soldr#5725).

Owns every external executable and flag spelling used by the standalone
`setup-soldr` GitHub Action (`soldr`, `tar`, `zstd`, `rustup`, `rustup-init`,
`cargo`, `rustc`). Rendering performs zero filesystem or subprocess I/O and
rejects empty, control-character, or flag-injecting arguments.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import NoReturn

from soldr._async_process import AsyncCommandPolicy, OutputLimits


class BootstrapToolId(Enum):
    """Typed identifier for each executable invoked by setup-soldr."""

    SOLDR = "soldr"
    TAR = "tar"
    ZSTD = "zstd"
    RUSTUP_INIT = "rustup-init"
    RUSTUP = "rustup"
    CARGO = "cargo"
    RUSTC = "rustc"


class TarZstdMode(Enum):
    """Supported `tar` zstd decompression/compression flag spellings."""

    FLAG_ZSTD = "flag-zstd"
    UNZSTD_PROGRAM = "unzstd-program"
    ZSTD_T0_PROGRAM = "zstd-t0-program"


@dataclass(frozen=True)
class BootstrapInvocationPlan:
    """Pure rendered command plan executed by ``AsyncBootstrapToolsClient``."""

    tool: BootstrapToolId
    operation: str
    argv: tuple[str, ...]
    cwd: Path | None
    policy: AsyncCommandPolicy


@dataclass(frozen=True)
class SoldrVersionRequest:
    """Query ``<soldr> version --json``."""

    binary: Path | str = "soldr"
    deadline_secs: float = 30.0


@dataclass(frozen=True)
class SoldrStatusRequest:
    """Query ``<soldr> status --json``."""

    binary: Path | str = "soldr"
    deadline_secs: float = 30.0


@dataclass(frozen=True)
class TarZstdExtractRequest:
    """Extract a ``.tar.zst`` archive with ``tar``."""

    archive: Path
    out_dir: Path
    mode: TarZstdMode = TarZstdMode.FLAG_ZSTD
    deadline_secs: float = 120.0


@dataclass(frozen=True)
class TarZstdCreateRequest:
    """Create a ``.tar.zst`` archive with ``tar --use-compress-program=zstd -T0``."""

    archive: Path
    source_dir: Path
    member: str = "."
    deadline_secs: float = 600.0


@dataclass(frozen=True)
class ZstdDecompressRequest:
    """Decompress a ``.zst`` file with ``zstd -d -o <output> <source>``."""

    source: Path
    output: Path
    deadline_secs: float = 120.0


@dataclass(frozen=True)
class TarExtractRequest:
    """Extract an uncompressed ``.tar`` archive with ``tar -xf``."""

    archive: Path
    out_dir: Path
    deadline_secs: float = 120.0


@dataclass(frozen=True)
class RustupInitRequest:
    """Run ``rustup-init -y --no-modify-path --default-toolchain none``."""

    installer: Path
    deadline_secs: float = 600.0


@dataclass(frozen=True)
class RustupWhichRequest:
    """Resolve a toolchain binary with ``rustup which <tool>``."""

    rustup: str
    tool: str
    deadline_secs: float = 30.0


@dataclass(frozen=True)
class RustupSetProfileRequest:
    """Configure ``rustup set profile <profile>``."""

    rustup: str
    profile: str
    deadline_secs: float = 600.0


@dataclass(frozen=True)
class RustupToolchainInstallRequest:
    """Install a Rust toolchain via ``rustup toolchain install``."""

    rustup: str
    channel: str
    profile: str
    components: tuple[str, ...] = ()
    targets: tuple[str, ...] = ()
    deadline_secs: float = 600.0


@dataclass(frozen=True)
class RustupDefaultRequest:
    """Select default Rust toolchain via ``rustup default <channel>``."""

    rustup: str
    channel: str
    deadline_secs: float = 600.0


@dataclass(frozen=True)
class CargoVersionRequest:
    """Run ``<cargo> --version``."""

    cargo: str = "cargo"
    deadline_secs: float = 30.0


@dataclass(frozen=True)
class RustcVersionRequest:
    """Run ``<rustc> --version``."""

    rustc: str = "rustc"
    deadline_secs: float = 30.0


BootstrapRequest = (
    SoldrVersionRequest
    | SoldrStatusRequest
    | TarZstdExtractRequest
    | TarZstdCreateRequest
    | ZstdDecompressRequest
    | TarExtractRequest
    | RustupInitRequest
    | RustupWhichRequest
    | RustupSetProfileRequest
    | RustupToolchainInstallRequest
    | RustupDefaultRequest
    | CargoVersionRequest
    | RustcVersionRequest
)


def _assert_never(value: NoReturn) -> NoReturn:
    raise AssertionError(f"unhandled bootstrap request: {value!r}")


def _validate_executable(value: Path | str, label: str) -> str:
    text = str(value)
    if not text or not text.strip():
        raise ValueError(f"{label} must not be empty")
    if "\x00" in text or "\n" in text or "\r" in text:
        raise ValueError(f"{label} contains forbidden control characters")
    if text.startswith("-"):
        raise ValueError(f"{label} must not start with '-': {text!r}")
    return text


def _validate_path_arg(path: Path, label: str) -> str:
    text = str(path)
    if not text or not text.strip():
        raise ValueError(f"{label} path must not be empty")
    if "\x00" in text or "\n" in text or "\r" in text:
        raise ValueError(f"{label} path contains forbidden control characters")
    if text.startswith("-"):
        raise ValueError(
            f"{label} path must not start with '-' (flag injection): {text!r}"
        )
    return text


def _validate_token(value: str, label: str) -> str:
    if not value or not value.strip():
        raise ValueError(f"{label} must not be empty")
    if any(ch.isspace() for ch in value) or "\x00" in value:
        raise ValueError(f"{label} must not contain whitespace or NUL: {value!r}")
    if value.startswith("-"):
        raise ValueError(f"{label} must not start with '-' (flag injection): {value!r}")
    return value


def _validate_tar_member(member: str) -> str:
    if not member or not member.strip():
        raise ValueError("tar member must not be empty")
    if "\x00" in member or "\n" in member or "\r" in member:
        raise ValueError("tar member contains forbidden control characters")
    if member.startswith("-"):
        raise ValueError(
            f"tar member must not start with '-' (flag injection): {member!r}"
        )
    parts = member.replace("\\", "/").split("/")
    if ".." in parts:
        raise ValueError(f"tar member must not contain '..': {member!r}")
    return member


def _validate_deadline(deadline_secs: float) -> float:
    if deadline_secs <= 0:
        raise ValueError(f"deadline_secs must be positive, got {deadline_secs}")
    return deadline_secs


def _tar_zstd_flag(mode: TarZstdMode) -> str:
    match mode:
        case TarZstdMode.FLAG_ZSTD:
            return "--zstd"
        case TarZstdMode.UNZSTD_PROGRAM:
            return "--use-compress-program=unzstd"
        case TarZstdMode.ZSTD_T0_PROGRAM:
            return "--use-compress-program=zstd -T0"
        case _:
            _assert_never(mode)


def _render_soldr_or_archive(
    request: (
        SoldrVersionRequest
        | SoldrStatusRequest
        | TarZstdExtractRequest
        | TarZstdCreateRequest
        | ZstdDecompressRequest
        | TarExtractRequest
    ),
    policy: AsyncCommandPolicy,
) -> BootstrapInvocationPlan:
    match request:
        case SoldrVersionRequest(binary=binary):
            exe = _validate_executable(binary, "soldr binary")
            return BootstrapInvocationPlan(
                tool=BootstrapToolId.SOLDR,
                operation="version",
                argv=(exe, "version", "--json"),
                cwd=None,
                policy=policy,
            )
        case SoldrStatusRequest(binary=binary):
            exe = _validate_executable(binary, "soldr binary")
            return BootstrapInvocationPlan(
                tool=BootstrapToolId.SOLDR,
                operation="status",
                argv=(exe, "status", "--json"),
                cwd=None,
                policy=policy,
            )
        case TarZstdExtractRequest(archive=archive, out_dir=out_dir, mode=mode):
            return BootstrapInvocationPlan(
                tool=BootstrapToolId.TAR,
                operation="extract-zstd",
                argv=(
                    "tar",
                    _tar_zstd_flag(mode),
                    "-xf",
                    _validate_path_arg(archive, "archive"),
                    "-C",
                    _validate_path_arg(out_dir, "out_dir"),
                ),
                cwd=None,
                policy=policy,
            )
        case TarZstdCreateRequest(
            archive=archive, source_dir=source_dir, member=member
        ):
            return BootstrapInvocationPlan(
                tool=BootstrapToolId.TAR,
                operation="create-zstd",
                argv=(
                    "tar",
                    _tar_zstd_flag(TarZstdMode.ZSTD_T0_PROGRAM),
                    "-cf",
                    _validate_path_arg(archive, "archive"),
                    "-C",
                    _validate_path_arg(source_dir, "source_dir"),
                    _validate_tar_member(member),
                ),
                cwd=None,
                policy=policy,
            )
        case ZstdDecompressRequest(source=source, output=output):
            return BootstrapInvocationPlan(
                tool=BootstrapToolId.ZSTD,
                operation="decompress",
                argv=(
                    "zstd",
                    "-d",
                    "-o",
                    _validate_path_arg(output, "output"),
                    _validate_path_arg(source, "source"),
                ),
                cwd=None,
                policy=policy,
            )
        case TarExtractRequest(archive=archive, out_dir=out_dir):
            return BootstrapInvocationPlan(
                tool=BootstrapToolId.TAR,
                operation="extract",
                argv=(
                    "tar",
                    "-xf",
                    _validate_path_arg(archive, "archive"),
                    "-C",
                    _validate_path_arg(out_dir, "out_dir"),
                ),
                cwd=None,
                policy=policy,
            )
        case _:
            _assert_never(request)


def _render_rustup_toolchain_install(
    request: RustupToolchainInstallRequest, policy: AsyncCommandPolicy
) -> BootstrapInvocationPlan:
    exe = _validate_executable(request.rustup, "rustup")
    safe_channel = _validate_token(request.channel, "channel")
    safe_profile = _validate_token(request.profile, "profile")
    argv: list[str] = [
        exe,
        "toolchain",
        "install",
        safe_channel,
        "--profile",
        safe_profile,
    ]
    for component in request.components:
        argv.extend(["--component", _validate_token(component, "component")])
    for target in request.targets:
        argv.extend(["--target", _validate_token(target, "target")])
    return BootstrapInvocationPlan(
        tool=BootstrapToolId.RUSTUP,
        operation="toolchain-install",
        argv=tuple(argv),
        cwd=None,
        policy=policy,
    )


def _render_rustup_or_version(
    request: (
        RustupInitRequest
        | RustupWhichRequest
        | RustupSetProfileRequest
        | RustupToolchainInstallRequest
        | RustupDefaultRequest
        | CargoVersionRequest
        | RustcVersionRequest
    ),
    policy: AsyncCommandPolicy,
) -> BootstrapInvocationPlan:
    match request:
        case RustupInitRequest(installer=installer):
            exe = _validate_executable(installer, "rustup-init")
            return BootstrapInvocationPlan(
                tool=BootstrapToolId.RUSTUP_INIT,
                operation="init",
                argv=(exe, "-y", "--no-modify-path", "--default-toolchain", "none"),
                cwd=None,
                policy=policy,
            )
        case RustupWhichRequest(rustup=rustup, tool=tool):
            exe = _validate_executable(rustup, "rustup")
            safe_tool = _validate_token(tool, "tool")
            if "/" in safe_tool or "\\" in safe_tool:
                raise ValueError(f"tool must be a bare executable name, got {tool!r}")
            return BootstrapInvocationPlan(
                tool=BootstrapToolId.RUSTUP,
                operation="which",
                argv=(exe, "which", safe_tool),
                cwd=None,
                policy=policy,
            )
        case RustupSetProfileRequest(rustup=rustup, profile=profile):
            exe = _validate_executable(rustup, "rustup")
            safe_profile = _validate_token(profile, "profile")
            return BootstrapInvocationPlan(
                tool=BootstrapToolId.RUSTUP,
                operation="set-profile",
                argv=(exe, "set", "profile", safe_profile),
                cwd=None,
                policy=policy,
            )
        case RustupToolchainInstallRequest():
            return _render_rustup_toolchain_install(request, policy)
        case RustupDefaultRequest(rustup=rustup, channel=channel):
            exe = _validate_executable(rustup, "rustup")
            safe_channel = _validate_token(channel, "channel")
            return BootstrapInvocationPlan(
                tool=BootstrapToolId.RUSTUP,
                operation="default",
                argv=(exe, "default", safe_channel),
                cwd=None,
                policy=policy,
            )
        case CargoVersionRequest(cargo=cargo):
            exe = _validate_executable(cargo, "cargo")
            return BootstrapInvocationPlan(
                tool=BootstrapToolId.CARGO,
                operation="version",
                argv=(exe, "--version"),
                cwd=None,
                policy=policy,
            )
        case RustcVersionRequest(rustc=rustc):
            exe = _validate_executable(rustc, "rustc")
            return BootstrapInvocationPlan(
                tool=BootstrapToolId.RUSTC,
                operation="version",
                argv=(exe, "--version"),
                cwd=None,
                policy=policy,
            )
        case _:
            _assert_never(request)


class BootstrapManifest:
    """Pure renderer translating typed setup-soldr requests into invocation plans."""

    def render(self, request: BootstrapRequest) -> BootstrapInvocationPlan:
        """Purely render ``request`` with zero filesystem or subprocess I/O."""
        deadline = _validate_deadline(request.deadline_secs)
        policy = AsyncCommandPolicy(
            deadline_secs=deadline,
            output_limits=OutputLimits(),
        )
        if isinstance(
            request,
            (
                SoldrVersionRequest,
                SoldrStatusRequest,
                TarZstdExtractRequest,
                TarZstdCreateRequest,
                ZstdDecompressRequest,
                TarExtractRequest,
            ),
        ):
            return _render_soldr_or_archive(request, policy)
        return _render_rustup_or_version(request, policy)
