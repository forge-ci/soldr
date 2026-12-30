"""Pure typed invocation manifests for `uv`, `uvx`, and `maturin` (soldr#5727).

Only this module spells ``uv``, ``uvx``, and ``maturin`` executable names,
subcommands, and flags. Rendering performs zero filesystem or subprocess I/O
and rejects empty, control-character, or flag-injecting arguments.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

from dataclasses import dataclass, field
from enum import Enum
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
) -> str:
    if not value or not value.strip():
        raise ValueError(f"{label} must not be empty")
    if "\x00" in value or "\n" in value or "\r" in value:
        raise ValueError(f"{label} contains forbidden control characters")
    if not allow_whitespace and any(ch.isspace() for ch in value):
        raise ValueError(f"{label} must not contain whitespace: {value!r}")
    if value.startswith("-"):
        raise ValueError(f"{label} must not start with '-' (flag injection): {value!r}")
    return value


def _validate_path(path: Path, label: str) -> str:
    return _validate_value(str(path), label, allow_whitespace=True)


def _validate_deadline(deadline_secs: float) -> float:
    if deadline_secs <= 0:
        raise ValueError(f"deadline_secs must be positive, got {deadline_secs}")
    return deadline_secs


class MaturinCompatibility(Enum):
    """Supported Maturin ``--compatibility`` wheel policy values."""

    MANYLINUX_2_17 = "manylinux_2_17"
    MUSLLINUX_1_2 = "musllinux_1_2"
    PYPI = "pypi"


# stringly: edge
def _compat_wire(val: MaturinCompatibility) -> str:
    return val.value


def parse_maturin_compatibility(raw: str) -> MaturinCompatibility:
    """Parse a wire compatibility string into ``MaturinCompatibility``."""
    for member in MaturinCompatibility:
        if member.value == raw:
            return member
    raise ValueError(f"unsupported maturin compatibility: {raw!r}")


@dataclass(frozen=True)
class PythonSpec:
    """Validated Python version or interpreter path for ``uv``."""

    value: str

    def __post_init__(self) -> None:
        _validate_value(self.value, "python", allow_whitespace=True)


@dataclass(frozen=True)
class RequirementSpec:
    """Validated PEP 508 requirement or local distribution path for ``uv``."""

    value: str

    def __post_init__(self) -> None:
        _validate_value(self.value, "requirement", allow_whitespace=True)


@dataclass(frozen=True)
class PackageNameSpec:
    """Validated Python package name for ``--no-binary``."""

    value: str

    def __post_init__(self) -> None:
        _validate_value(self.value, "package")


@dataclass(frozen=True)
class IndexUrl:
    """Validated PyPI simple index URL."""

    value: str

    def __post_init__(self) -> None:
        cleaned = _validate_value(self.value, "index_url")
        if not cleaned.startswith(("http://", "https://")):
            raise ValueError(f"index_url must be http(s)://, got {cleaned!r}")


@dataclass(frozen=True)
class OnlyBinarySpec:
    """Validated ``--only-binary=<spec>`` selector (e.g. ``:all:``)."""

    value: str

    def __post_init__(self) -> None:
        _validate_value(self.value, "only_binary")


@dataclass(frozen=True)
class AsyncUvOptions:
    """Immutable options for ``AsyncUvClient`` / ``AsyncUvManifest``."""

    uv_program: str = "uv"
    uvx_program: str = "uvx"
    cwd: Path | None = None
    output_limits: OutputLimits = field(default_factory=OutputLimits)
    cancellation: CancellationToken | None = None

    def __post_init__(self) -> None:
        _validate_value(self.uv_program, "uv_program", allow_whitespace=True)
        _validate_value(self.uvx_program, "uvx_program", allow_whitespace=True)


@dataclass(frozen=True)
class UvVersionRequest:
    """Query ``uv --version``."""

    deadline_secs: float = 30.0


@dataclass(frozen=True)
class UvVenvRequest:
    """Create a virtual environment via ``uv venv ...``."""

    venv_dir: Path
    python: PythonSpec | None = None
    clear: bool = False
    seed: bool = False
    deadline_secs: float = 300.0

    def __post_init__(self) -> None:
        _validate_path(self.venv_dir, "venv_dir")


@dataclass(frozen=True)
class UvPipInstallRequest:
    """Install requirements via ``uv pip install ...``."""

    python: Path
    requirements: tuple[RequirementSpec, ...]
    no_cache: bool = False
    no_config: bool = False
    refresh: bool = False
    no_index: bool = False
    no_deps: bool = False
    no_build_isolation: bool = False
    reinstall: bool = False
    editable: bool = False
    no_binary: tuple[PackageNameSpec, ...] = ()
    index_url: IndexUrl | None = None
    only_binary: OnlyBinarySpec | None = None
    deadline_secs: float = 600.0

    def __post_init__(self) -> None:
        _validate_path(self.python, "python")
        if not self.requirements:
            raise ValueError("uv pip install requires at least one requirement")
        if self.editable and len(self.requirements) != 1:
            raise ValueError("editable uv pip install requires exactly one target")


@dataclass(frozen=True)
class UvPythonInstallRequest:
    """Install a managed Python interpreter via ``uv python install <spec>``."""

    version: PythonSpec
    deadline_secs: float = 600.0


@dataclass(frozen=True)
class UvRunPytestRequest:
    """Run pytest via ``uv run [--no-project] --with ... python -m pytest ...``."""

    test_paths: tuple[Path, ...]
    with_specs: tuple[RequirementSpec, ...] = ()
    no_project: bool = True
    quiet: bool = True
    deadline_secs: float = 600.0

    def __post_init__(self) -> None:
        if not self.test_paths:
            raise ValueError("test_paths must not be empty")
        for idx, path in enumerate(self.test_paths):
            _validate_path(path, f"test_paths[{idx}]")


@dataclass(frozen=True)
class UvxMaturinSdistRequest:
    """Run ``uvx --from <spec> maturin sdist --manifest-path ... --out ...``."""

    from_spec: RequirementSpec
    manifest_path: Path
    out_dir: Path
    deadline_secs: float = 300.0

    def __post_init__(self) -> None:
        _validate_path(self.manifest_path, "manifest_path")
        _validate_path(self.out_dir, "out_dir")


UvRequest = (
    UvVersionRequest
    | UvVenvRequest
    | UvPipInstallRequest
    | UvPythonInstallRequest
    | UvRunPytestRequest
    | UvxMaturinSdistRequest
)


@dataclass(frozen=True)
class AsyncMaturinOptions:
    """Immutable options for ``AsyncMaturinClient`` / ``AsyncMaturinManifest``."""

    program: str = "maturin"
    cwd: Path | None = None
    output_limits: OutputLimits = field(default_factory=OutputLimits)
    cancellation: CancellationToken | None = None

    def __post_init__(self) -> None:
        _validate_value(self.program, "maturin program", allow_whitespace=True)


@dataclass(frozen=True)
class MaturinSdistRequest:
    """Run ``maturin sdist --manifest-path ... --out ...``."""

    manifest_path: Path
    out_dir: Path
    deadline_secs: float = 300.0

    def __post_init__(self) -> None:
        _validate_path(self.manifest_path, "manifest_path")
        _validate_path(self.out_dir, "out_dir")


@dataclass(frozen=True)
class MaturinBuildRequest:
    """Run ``maturin build ...`` for a release wheel."""

    target: str
    target_dir: Path
    out_dir: Path
    compatibility: MaturinCompatibility
    release: bool = True
    locked: bool = True
    strip: bool = True
    deadline_secs: float = 1800.0

    def __post_init__(self) -> None:
        _validate_value(self.target, "target")
        _validate_path(self.target_dir, "target_dir")
        _validate_path(self.out_dir, "out_dir")


MaturinRequest = MaturinSdistRequest | MaturinBuildRequest


def _render_uv_pip_install(
    program: str, request: UvPipInstallRequest
) -> tuple[str, ...]:
    argv: list[str] = [program, "pip", "install", "--python", str(request.python)]
    bool_flags = (
        (request.no_cache, "--no-cache"),
        (request.no_config, "--no-config"),
        (request.refresh, "--refresh"),
        (request.no_index, "--no-index"),
        (request.no_deps, "--no-deps"),
        (request.no_build_isolation, "--no-build-isolation"),
        (request.reinstall, "--reinstall"),
    )
    for enabled, flag in bool_flags:
        if enabled:
            argv.append(flag)
    for pkg in request.no_binary:
        argv.extend(["--no-binary", pkg.value])
    if request.index_url is not None:
        argv.extend(["--index-url", request.index_url.value])
    if request.only_binary is not None:
        argv.append(f"--only-binary={request.only_binary.value}")
    if request.editable:
        argv.append("-e")
    argv.extend(req.value for req in request.requirements)
    return tuple(argv)


def _render_uv_venv(program: str, request: UvVenvRequest) -> tuple[str, ...]:
    argv: list[str] = [program, "venv"]
    if request.python is not None:
        argv.extend(["--python", request.python.value])
    if request.clear:
        argv.append("--clear")
    if request.seed:
        argv.append("--seed")
    argv.append(str(request.venv_dir))
    return tuple(argv)


def _render_uv_run_pytest(program: str, request: UvRunPytestRequest) -> tuple[str, ...]:
    argv: list[str] = [program, "run"]
    if request.no_project:
        argv.append("--no-project")
    for spec in request.with_specs:
        argv.extend(["--with", spec.value])
    argv.extend(["python", "-m", "pytest"])
    if request.quiet:
        argv.append("-q")
    argv.extend(str(p) for p in request.test_paths)
    return tuple(argv)


class AsyncUvManifest:
    """Pure renderer translating typed ``uv`` / ``uvx`` requests."""

    def __init__(self, options: AsyncUvOptions | None = None) -> None:
        self._options = options or AsyncUvOptions()

    @property
    def options(self) -> AsyncUvOptions:
        return self._options

    def render(
        self,
        request: UvRequest,
        *,
        cwd: Path | None = None,
        base_env: EnvMap | None = None,
        stdio_mode: StdioMode = StdioMode.CAPTURE,
    ) -> AsyncInvocationPlan:
        """Purely render ``request`` with zero filesystem or subprocess I/O."""
        effective_cwd = cwd if cwd is not None else self._options.cwd
        match request:
            case UvVersionRequest(deadline_secs=deadline_secs):
                deadline = _validate_deadline(deadline_secs)
                operation = "version"
                argv: tuple[str, ...] = (self._options.uv_program, "--version")
            case UvVenvRequest():
                deadline = _validate_deadline(request.deadline_secs)
                operation = "venv"
                argv = _render_uv_venv(self._options.uv_program, request)
            case UvPipInstallRequest():
                deadline = _validate_deadline(request.deadline_secs)
                operation = "pip-install"
                argv = _render_uv_pip_install(self._options.uv_program, request)
            case UvPythonInstallRequest(version=version, deadline_secs=deadline_secs):
                deadline = _validate_deadline(deadline_secs)
                operation = "python-install"
                argv = (
                    self._options.uv_program,
                    "python",
                    "install",
                    version.value,
                )
            case UvRunPytestRequest():
                deadline = _validate_deadline(request.deadline_secs)
                operation = "run-pytest"
                argv = _render_uv_run_pytest(self._options.uv_program, request)
            case UvxMaturinSdistRequest(
                from_spec=from_spec,
                manifest_path=manifest_path,
                out_dir=out_dir,
                deadline_secs=deadline_secs,
            ):
                deadline = _validate_deadline(deadline_secs)
                operation = "uvx-maturin-sdist"
                argv = (
                    self._options.uvx_program,
                    "--from",
                    from_spec.value,
                    "maturin",
                    "sdist",
                    "--manifest-path",
                    str(manifest_path),
                    "--out",
                    str(out_dir),
                )
            case _:
                assert_never(request)

        return AsyncInvocationPlan(
            tool=AsyncToolId.UV,
            operation=operation,
            argv=argv,
            cwd=effective_cwd,
            policy=AsyncCommandPolicy(
                deadline_secs=deadline,
                output_limits=self._options.output_limits,
                cancellation=self._options.cancellation,
                base_env=base_env,
            ),
            stdio_mode=stdio_mode,
        )


class AsyncMaturinManifest:
    """Pure renderer translating typed ``maturin`` requests."""

    def __init__(self, options: AsyncMaturinOptions | None = None) -> None:
        self._options = options or AsyncMaturinOptions()

    @property
    def options(self) -> AsyncMaturinOptions:
        return self._options

    def render(
        self,
        request: MaturinRequest,
        *,
        cwd: Path | None = None,
        base_env: EnvMap | None = None,
        stdio_mode: StdioMode = StdioMode.CAPTURE,
    ) -> AsyncInvocationPlan:
        """Purely render ``request`` with zero filesystem or subprocess I/O."""
        effective_cwd = cwd if cwd is not None else self._options.cwd
        match request:
            case MaturinSdistRequest(
                manifest_path=manifest_path,
                out_dir=out_dir,
                deadline_secs=deadline_secs,
            ):
                deadline = _validate_deadline(deadline_secs)
                operation = "sdist"
                argv: tuple[str, ...] = (
                    self._options.program,
                    "sdist",
                    "--manifest-path",
                    str(manifest_path),
                    "--out",
                    str(out_dir),
                )
            case MaturinBuildRequest():
                deadline = _validate_deadline(request.deadline_secs)
                operation = "build"
                argv_b: list[str] = [self._options.program, "build"]
                if request.release:
                    argv_b.append("--release")
                if request.locked:
                    argv_b.append("--locked")
                if request.strip:
                    argv_b.append("--strip")
                argv_b.extend(
                    [
                        "--target",
                        request.target,
                        "--target-dir",
                        str(request.target_dir),
                        "--out",
                        str(request.out_dir),
                        "--compatibility",
                        _compat_wire(request.compatibility),
                    ]
                )
                argv = tuple(argv_b)
            case _:
                assert_never(request)

        return AsyncInvocationPlan(
            tool=AsyncToolId.MATURIN,
            operation=operation,
            argv=argv,
            cwd=effective_cwd,
            policy=AsyncCommandPolicy(
                deadline_secs=deadline,
                output_limits=self._options.output_limits,
                cancellation=self._options.cancellation,
                base_env=base_env,
            ),
            stdio_mode=stdio_mode,
        )
