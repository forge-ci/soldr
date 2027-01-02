"""Typed collaborators of the PEP 517 backend in ``soldr/__init__.py``.

pip calls the backend's hooks with a fixed signature, so the hooks cannot take
these as parameters. Each public hook builds the real set when it is called
and hands it to an internal function; a test hands a fake set to the same
internal function. Nothing here imports the project at runtime, because the
backend is also loaded standalone by path.
"""

# pyright: strict

from __future__ import annotations

from collections.abc import Callable, Coroutine, Mapping
from contextlib import AbstractContextManager
from dataclasses import dataclass
from pathlib import Path
from types import FrameType
from typing import TYPE_CHECKING, Protocol

if TYPE_CHECKING:
    # The child environment is the one blessed env map (PY-002).
    from ._env import EnvMap


class ConfigSettings(Protocol):
    """The one lookup the backend makes on PEP 517 `config_settings`."""

    def get(self, key: str, /) -> object: ...


class SessionStarted(Protocol):
    @property
    def session_id(self) -> str | None: ...


class SessionEnded(Protocol):
    @property
    def stats_json(self) -> str | None: ...


class SoldrClient(Protocol):
    """The slice of `AsyncSoldrClient` the backend calls."""

    def query_root_dir(
        self, *, env: Mapping[str, str]
    ) -> Coroutine[object, object, Path | None]: ...

    def session_start(
        self, *, env: Mapping[str, str]
    ) -> Coroutine[object, object, SessionStarted | None]: ...

    def session_end(
        self, session_id: str, *, env: Mapping[str, str]
    ) -> Coroutine[object, object, SessionEnded | None]: ...


class HostFacts(Protocol):
    """The host a bin is built on, as `_bundle_bins.HostPlatform` reports it."""

    @property
    def platform(self) -> str: ...

    @property
    def machine(self) -> str: ...


class PrepEnv(Protocol):
    """`_prep_env`: the child-build environment for one hook call."""

    def __call__(
        self,
        config_settings: ConfigSettings | None,
        /,
        *,
        editable: bool,
        query_soldr_root: QuerySoldrRoot,
    ) -> EnvMap: ...


class QuerySoldrRoot(Protocol):
    """`_query_soldr_root`: the root the selected soldr binary reports, or None."""

    def __call__(self, environment: Mapping[str, str], /) -> Path | None: ...


class MakeSoldrClient(Protocol):
    def __call__(self, /) -> SoldrClient: ...


class HoldBuildLease(Protocol):
    """`_hold_build_lease`: keep soldr's root lease for the block."""

    def __call__(
        self, environment: dict[str, str], /
    ) -> AbstractContextManager[None]: ...


class RunStreaming(Protocol):
    """`_run_pep517_streaming`: run one soldr command and relay its output."""

    def __call__(self, cmd: list[str], /, *, env: dict[str, str]) -> None: ...


class QuietTtyEcho(Protocol):
    def __call__(self, /) -> AbstractContextManager[None]: ...


SignalHandler = Callable[[int, FrameType | None], object] | int | None


class InstallSignal(Protocol):
    """`signal.signal`: install a handler and return the one it replaced."""

    def __call__(self, signum: int, handler: SignalHandler, /) -> SignalHandler: ...


class BuildBundleBin(Protocol):
    """`_bundle_bins.build_bundle_bin`: build one bundled bin, return its path."""

    def __call__(
        self, entry: object, command: list[str], env: dict[str, str], /
    ) -> Path: ...


class HostProbe(Protocol):
    def __call__(self, /) -> HostFacts: ...


class Clock(Protocol):
    """`time.perf_counter`: seconds on a monotonic clock."""

    def __call__(self, /) -> float: ...


@dataclass(frozen=True)
class Pep517Deps:
    """Every collaborator the PEP 517 hooks reach; the real functions by default.

    The backend builds the real set with `soldr._default_pep517_deps()`. A test
    builds a set whose fields fail on any call it does not expect.
    """

    prep_env: PrepEnv
    query_soldr_root: QuerySoldrRoot
    make_soldr_client: MakeSoldrClient
    hold_build_lease: HoldBuildLease
    run_streaming: RunStreaming
    quiet_tty_echo: QuietTtyEcho
    install_signal: InstallSignal
    clock: Clock
    build_bundle_bin: BuildBundleBin
    host_platform: HostProbe
