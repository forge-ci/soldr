"""Pure typed invocation manifest for shipped `src/soldr/` package commands (soldr#5725).

Owns every package-internal ``soldr`` subcommand and flag spelling used by the
PEP 517 build backend (``src/soldr/__init__.py``) and wheel bundle-bin stager
(``src/soldr/_bundle_bins.py``). Rendering performs zero filesystem or
subprocess I/O and rejects empty, control-character, or flag-injecting
arguments.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import NoReturn

from soldr._async_process import AsyncCommandPolicy, OutputLimits
from soldr._env import EnvMap


class MaturinPep517Subcommand(Enum):
    """Supported ``soldr maturin pep517`` hook subcommands."""

    WRITE_DIST_INFO = "write-dist-info"
    BUILD_WHEEL = "build-wheel"
    WRITE_SDIST = "write-sdist"


def parse_maturin_pep517_subcommand(raw: str) -> MaturinPep517Subcommand:
    """Parse a raw PEP 517 maturin subcommand name into its enum variant."""
    for member in MaturinPep517Subcommand:
        if member.value == raw:
            return member
    raise ValueError(f"unsupported maturin pep517 subcommand: {raw!r}")


@dataclass(frozen=True)
class SoldrInvocationPlan:
    """Pure rendered command plan executed by ``AsyncSoldrClient``."""

    operation: str
    argv: tuple[str, ...]
    cwd: Path | None
    policy: AsyncCommandPolicy


@dataclass(frozen=True)
class HoldBuildLeaseRequest:
    """Spawn ``soldr gc hold-build-lease`` holding an OS-backed root lease."""

    soldr: str = "soldr"


@dataclass(frozen=True)
class SessionStartRequest:
    """Start a zccache PEP 517 stats session (``soldr session-start --json``)."""

    soldr: str = "soldr"
    deadline_secs: float = 30.0


@dataclass(frozen=True)
class SessionEndRequest:
    """End a zccache PEP 517 stats session (``soldr session-end --id <id> --json``)."""

    session_id: str
    soldr: str = "soldr"
    deadline_secs: float = 30.0


@dataclass(frozen=True)
class VersionJsonRequest:
    """Query ``soldr version --json``."""

    soldr: str = "soldr"
    deadline_secs: float = 5.0


@dataclass(frozen=True)
class StatusJsonRequest:
    """Query ``soldr status --json``."""

    soldr: str = "soldr"
    deadline_secs: float = 5.0


@dataclass(frozen=True)
class MaturinPep517Request:
    """Run ``soldr maturin pep517 <subcommand> ...``."""

    subcommand: MaturinPep517Subcommand
    metadata_directory: str | None = None
    interpreter: str | None = None
    out: str | None = None
    sdist_directory: str | None = None
    editable: bool = False
    profile: str | None = None
    release: bool = False
    target: str | None = None
    soldr: str = "soldr"

    @classmethod
    def from_hook_args(
        cls,
        subcommand: str,
        args: Sequence[str],
        *,
        soldr: str = "soldr",
    ) -> MaturinPep517Request:
        """Parse PEP 517 hook arguments into a validated ``MaturinPep517Request``."""
        parsed_sub = parse_maturin_pep517_subcommand(subcommand)
        return _parse_maturin_hook_args(parsed_sub, args, soldr=soldr)


@dataclass(frozen=True)
class BundleBinBuildRequest:
    """Run ``soldr build --bin <name> --message-format=json-render-diagnostics ...``."""

    bin_name: str
    package: str | None = None
    features: tuple[str, ...] = ()
    manifest_path: Path | None = None
    profile_args: tuple[str, ...] = ()
    target: str | None = None
    soldr: str = "soldr"
    deadline_secs: float = 3600.0


SoldrRequest = (
    HoldBuildLeaseRequest
    | SessionStartRequest
    | SessionEndRequest
    | VersionJsonRequest
    | StatusJsonRequest
    | MaturinPep517Request
    | BundleBinBuildRequest
)


def _assert_never(value: NoReturn) -> NoReturn:
    raise AssertionError(f"unhandled soldr request: {value!r}")


def _validate_executable(value: str, label: str = "soldr") -> str:
    if not value or not value.strip():
        raise ValueError(f"{label} executable must not be empty")
    if "\x00" in value or "\n" in value or "\r" in value:
        raise ValueError(f"{label} executable contains forbidden control characters")
    if value.startswith("-"):
        raise ValueError(f"{label} executable must not start with '-': {value!r}")
    return value


def _validate_value(value: str, label: str, *, allow_whitespace: bool = False) -> str:
    if not value or not value.strip():
        raise ValueError(f"{label} must not be empty")
    if "\x00" in value or "\n" in value or "\r" in value:
        raise ValueError(f"{label} contains forbidden control characters")
    if not allow_whitespace and any(ch.isspace() for ch in value):
        raise ValueError(f"{label} must not contain whitespace: {value!r}")
    if value.startswith("-"):
        raise ValueError(f"{label} must not start with '-' (flag injection): {value!r}")
    return value


def _validate_deadline(deadline_secs: float) -> float:
    if deadline_secs <= 0:
        raise ValueError(f"deadline_secs must be positive, got {deadline_secs}")
    return deadline_secs


def _validate_profile_args(profile_args: Sequence[str]) -> tuple[str, ...]:
    items = tuple(profile_args)
    if not items:
        return ()
    if items == ("--release",):
        return items
    if len(items) == 2 and items[0] == "--profile":
        return ("--profile", _validate_value(items[1], "profile"))
    if len(items) == 1 and items[0].startswith("--profile="):
        profile_name = items[0][len("--profile=") :]
        return (f"--profile={_validate_value(profile_name, 'profile')}",)
    raise ValueError(f"unsupported Cargo profile args: {items!r}")


def _next_flag_value(args: Sequence[str], index: int, flag: str) -> str:
    if index + 1 >= len(args):
        raise ValueError(f"missing value for {flag}")
    return args[index + 1]


def _parse_maturin_hook_args(
    subcommand: MaturinPep517Subcommand,
    args: Sequence[str],
    *,
    soldr: str,
) -> MaturinPep517Request:
    metadata_directory: str | None = None
    interpreter: str | None = None
    out: str | None = None
    sdist_directory: str | None = None
    editable = False
    profile: str | None = None
    release = False
    target: str | None = None

    idx = 0
    while idx < len(args):
        token = args[idx]
        if token == "--metadata-directory":
            metadata_directory = _next_flag_value(args, idx, token)
            idx += 2
        elif token == "--interpreter":
            interpreter = _next_flag_value(args, idx, token)
            idx += 2
        elif token == "--out":
            out = _next_flag_value(args, idx, token)
            idx += 2
        elif token == "--sdist-directory":
            sdist_directory = _next_flag_value(args, idx, token)
            idx += 2
        elif token == "--editable":
            editable = True
            idx += 1
        elif token == "--profile":
            profile = _next_flag_value(args, idx, token)
            idx += 2
        elif token == "--release":
            release = True
            idx += 1
        elif token == "--target":
            target = _next_flag_value(args, idx, token)
            idx += 2
        else:
            raise ValueError(f"unsupported maturin pep517 argument: {token!r}")

    return MaturinPep517Request(
        subcommand=subcommand,
        metadata_directory=metadata_directory,
        interpreter=interpreter,
        out=out,
        sdist_directory=sdist_directory,
        editable=editable,
        profile=profile,
        release=release,
        target=target,
        soldr=soldr,
    )


def _to_env_map(env: Mapping[str, str] | None) -> EnvMap | None:
    if env is None:
        return None
    return env if isinstance(env, EnvMap) else EnvMap(env)


# stringly: edge
# pyrighter: edge
def _subcommand_wire(subcommand: MaturinPep517Subcommand) -> str:
    return subcommand.value


def _render_maturin_pep517(
    request: MaturinPep517Request,
    *,
    base_env: Mapping[str, str] | None,
) -> SoldrInvocationPlan:
    exe = _validate_executable(request.soldr)
    sub_wire = _subcommand_wire(request.subcommand)
    argv: list[str] = [exe, "maturin", "pep517", sub_wire]
    if request.metadata_directory is not None:
        argv.extend(
            [
                "--metadata-directory",
                _validate_value(
                    request.metadata_directory,
                    "metadata_directory",
                    allow_whitespace=True,
                ),
            ]
        )
    if request.interpreter is not None:
        argv.extend(
            [
                "--interpreter",
                _validate_value(
                    request.interpreter, "interpreter", allow_whitespace=True
                ),
            ]
        )
    if request.out is not None:
        argv.extend(
            ["--out", _validate_value(request.out, "out", allow_whitespace=True)]
        )
    if request.sdist_directory is not None:
        argv.extend(
            [
                "--sdist-directory",
                _validate_value(
                    request.sdist_directory,
                    "sdist_directory",
                    allow_whitespace=True,
                ),
            ]
        )
    if request.editable:
        argv.append("--editable")
    if request.release and request.profile is not None:
        raise ValueError("cannot specify both release=True and profile")
    if request.release:
        argv.append("--release")
    elif request.profile is not None:
        argv.extend(["--profile", _validate_value(request.profile, "profile")])
    if request.target is not None:
        argv.extend(["--target", _validate_value(request.target, "target")])

    policy = AsyncCommandPolicy(
        deadline_secs=86400.0 * 365.0,
        output_limits=OutputLimits(
            max_stdout_bytes=1024 * 1024 * 1024,
            max_stderr_bytes=1024 * 1024 * 1024,
        ),
        base_env=_to_env_map(base_env),
    )
    return SoldrInvocationPlan(
        operation=f"maturin-pep517-{sub_wire}",
        argv=tuple(argv),
        cwd=None,
        policy=policy,
    )


def _render_bundle_bin_build(
    request: BundleBinBuildRequest,
    *,
    base_env: Mapping[str, str] | None,
) -> SoldrInvocationPlan:
    exe = _validate_executable(request.soldr)
    bin_name = _validate_value(request.bin_name, "bin_name")
    deadline = _validate_deadline(request.deadline_secs)
    argv: list[str] = [
        exe,
        "build",
        "--bin",
        bin_name,
        "--message-format=json-render-diagnostics",
    ]
    if request.package is not None:
        argv.extend(["--package", _validate_value(request.package, "package")])
    if request.features:
        safe_features = [_validate_value(feat, "feature") for feat in request.features]
        argv.extend(["--features", ",".join(safe_features)])
    if request.manifest_path is not None:
        argv.extend(
            [
                "--manifest-path",
                _validate_value(
                    str(request.manifest_path),
                    "manifest_path",
                    allow_whitespace=True,
                ),
            ]
        )
    argv.extend(_validate_profile_args(request.profile_args))
    if request.target is not None:
        argv.extend(["--target", _validate_value(request.target, "target")])
    policy = AsyncCommandPolicy(
        deadline_secs=deadline,
        output_limits=OutputLimits(
            max_stdout_bytes=64 * 1024 * 1024,
            max_stderr_bytes=16 * 1024 * 1024,
        ),
        base_env=_to_env_map(base_env),
    )
    return SoldrInvocationPlan(
        operation="bundle-bin-build",
        argv=tuple(argv),
        cwd=None,
        policy=policy,
    )


class SoldrManifest:
    """Pure renderer translating typed package-internal ``soldr`` requests."""

    def render(
        self,
        request: SoldrRequest,
        *,
        base_env: Mapping[str, str] | None = None,
    ) -> SoldrInvocationPlan:
        """Purely render ``request`` with zero filesystem or subprocess I/O."""
        env_map = _to_env_map(base_env)
        match request:
            case HoldBuildLeaseRequest(soldr=soldr):
                exe = _validate_executable(soldr)
                return SoldrInvocationPlan(
                    operation="hold-build-lease",
                    argv=(exe, "gc", "hold-build-lease"),
                    cwd=None,
                    policy=AsyncCommandPolicy(base_env=env_map),
                )
            case SessionStartRequest(soldr=soldr, deadline_secs=deadline_secs):
                exe = _validate_executable(soldr)
                return SoldrInvocationPlan(
                    operation="session-start",
                    argv=(exe, "session-start", "--json"),
                    cwd=None,
                    policy=AsyncCommandPolicy(
                        deadline_secs=_validate_deadline(deadline_secs),
                        base_env=env_map,
                    ),
                )
            case SessionEndRequest(
                session_id=session_id,
                soldr=soldr,
                deadline_secs=deadline_secs,
            ):
                exe = _validate_executable(soldr)
                safe_id = _validate_value(session_id, "session_id")
                return SoldrInvocationPlan(
                    operation="session-end",
                    argv=(exe, "session-end", "--id", safe_id, "--json"),
                    cwd=None,
                    policy=AsyncCommandPolicy(
                        deadline_secs=_validate_deadline(deadline_secs),
                        base_env=env_map,
                    ),
                )
            case VersionJsonRequest(soldr=soldr, deadline_secs=deadline_secs):
                exe = _validate_executable(soldr)
                return SoldrInvocationPlan(
                    operation="version-json",
                    argv=(exe, "version", "--json"),
                    cwd=None,
                    policy=AsyncCommandPolicy(
                        deadline_secs=_validate_deadline(deadline_secs),
                        base_env=env_map,
                    ),
                )
            case StatusJsonRequest(soldr=soldr, deadline_secs=deadline_secs):
                exe = _validate_executable(soldr)
                return SoldrInvocationPlan(
                    operation="status-json",
                    argv=(exe, "status", "--json"),
                    cwd=None,
                    policy=AsyncCommandPolicy(
                        deadline_secs=_validate_deadline(deadline_secs),
                        base_env=env_map,
                    ),
                )
            case MaturinPep517Request():
                return _render_maturin_pep517(request, base_env=base_env)
            case BundleBinBuildRequest():
                return _render_bundle_bin_build(request, base_env=base_env)
            case _:
                _assert_never(request)
