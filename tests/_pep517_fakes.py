"""Typed fakes for the PEP 517 backend's collaborators (`soldr._pep517_deps`).

Every field of `Pep517Deps` has a fake here. A field a test does not configure
is `unexpected(...)`, which raises `AssertionError` when called. So a code path
that reaches a collaborator the test did not expect fails the test; it never
runs real maturin, a real soldr process, or a real signal handler.
"""

from __future__ import annotations

import contextlib
import time
from collections.abc import Callable, Generator, Mapping
from dataclasses import dataclass
from pathlib import Path
from typing import Any, NoReturn

from soldr._async_process import (
    AsyncCommandOutcome,
    CleanupState,
    PartialOutputStatus,
    PipeDrainState,
    TerminationReason,
)
from soldr._env import EnvMap
from soldr._pep517_deps import (
    BuildBundleBin,
    Clock,
    ConfigSettings,
    HoldBuildLease,
    HostProbe,
    InstallSignal,
    MakeSoldrClient,
    Pep517Deps,
    PrepEnv,
    QuerySoldrRoot,
    QuietTtyEcho,
    RunStreaming,
    SignalHandler,
)
from soldr._soldr_client import AsyncSoldrClient


def unexpected(name: str) -> Callable[..., NoReturn]:
    """A fake for a collaborator the test did not expect to be called."""

    def _fail(*args: object, **kwargs: object) -> NoReturn:
        raise AssertionError(
            f"unexpected call to fake `{name}`: args={args!r} kwargs={kwargs!r}"
        )

    return _fail


@dataclass(frozen=True)
class FakeHost:
    """A host the bin builds on, as `HostPlatform` reports it."""

    platform: str
    machine: str


@contextlib.contextmanager
def no_lease(_environment: dict[str, str]) -> Generator[None, None, None]:
    """The root lease for a test: it holds nothing and releases nothing."""
    yield


@contextlib.contextmanager
def no_tty_echo() -> Generator[None, None, None]:
    """The tty echo guard for a test: stdin is not touched."""
    yield


def no_signal(_number: int, _handler: SignalHandler) -> SignalHandler:
    """A signal installer that installs nothing and replaces nothing."""
    return None


def fake_deps(
    *,
    prep_env: PrepEnv | None = None,
    query_soldr_root: QuerySoldrRoot | None = None,
    make_soldr_client: MakeSoldrClient | None = None,
    hold_build_lease: HoldBuildLease | None = None,
    run_streaming: RunStreaming | None = None,
    quiet_tty_echo: QuietTtyEcho | None = None,
    install_signal: InstallSignal | None = None,
    clock: Clock | None = None,
    build_bundle_bin: BuildBundleBin | None = None,
    host_platform: HostProbe | None = None,
) -> Pep517Deps:
    """A full set of collaborators: the ones given, and `unexpected` for the rest."""
    return Pep517Deps(
        prep_env=prep_env or unexpected("prep_env"),
        query_soldr_root=query_soldr_root or unexpected("query_soldr_root"),
        make_soldr_client=make_soldr_client or unexpected("make_soldr_client"),
        hold_build_lease=hold_build_lease or no_lease,
        run_streaming=run_streaming or unexpected("run_streaming"),
        quiet_tty_echo=quiet_tty_echo or no_tty_echo,
        install_signal=install_signal or no_signal,
        clock=clock or time.perf_counter,
        build_bundle_bin=build_bundle_bin or unexpected("build_bundle_bin"),
        host_platform=host_platform or unexpected("host_platform"),
    )


def maturin_subcommand(cmd: list[str]) -> str:
    """The maturin subcommand in a rendered `soldr maturin pep517 ...` argv."""
    assert cmd[:3] == ["soldr", "maturin", "pep517"], cmd
    return cmd[3]


def option_value(cmd: list[str], flag: str) -> str:
    """The value after `flag` in a rendered argv; the flag must be present."""
    return cmd[cmd.index(flag) + 1]


def _home_root(_environment: Mapping[str, str]) -> Path:
    """The root an unconfigured build reports: the production root."""
    return Path.home() / ".soldr"


# soldr's JSON replies to the session verbs, as the CLI prints them.
_SESSION_START_REPLY = b'{"command": "session-start", "session_id": "pep517-1"}'
_SESSION_END_REPLY = b'{"command": "session-end", "stats": {"hits": 0, "misses": 0}}'


def _completed(stdout: bytes) -> AsyncCommandOutcome:
    return AsyncCommandOutcome(
        reason=TerminationReason.COMPLETED,
        returncode=0,
        stdout=stdout,
        stderr=b"",
        partial=PartialOutputStatus(
            stdout=PipeDrainState.COMPLETE,
            stderr=PipeDrainState.COMPLETE,
            cleanup=CleanupState.NOT_NEEDED,
        ),
        elapsed_secs=0.01,
    )


def _session_client() -> AsyncSoldrClient:
    """A soldr client whose transport answers the session verbs, and nothing else."""

    async def transport(plan) -> AsyncCommandOutcome:
        verb = plan.argv[1]
        if verb == "session-start":
            return _completed(_SESSION_START_REPLY)
        if verb == "session-end":
            return _completed(_SESSION_END_REPLY)
        raise AssertionError(f"unexpected soldr argv: {plan.argv!r}")

    return AsyncSoldrClient(transport=transport)


def _ticks(values: list[float]) -> Clock:
    """A clock that reads each value in turn, then fails if asked again."""
    readings = iter(values)

    def tick() -> float:
        return next(readings)

    return tick


@dataclass(frozen=True)
class PrepCall:
    """One `prep_env` call: the settings and editable flag it was given."""

    config_settings: ConfigSettings | None
    editable: bool


@dataclass(frozen=True)
class MaturinCall:
    """One maturin run: the subcommand and the arguments after it."""

    subcommand: str
    args: tuple[str, ...]


def _recording_prep(backend: Any, seen: list[PrepCall]) -> PrepEnv:
    """The real `_prep_env`, with each call's settings and editable flag recorded."""

    def prep(
        config_settings: ConfigSettings | None,
        *,
        editable: bool,
        query_soldr_root: QuerySoldrRoot,
    ) -> EnvMap:
        seen.append(PrepCall(config_settings, editable))
        return backend._prep_env(
            config_settings, editable=editable, query_soldr_root=query_soldr_root
        )

    return prep


def _fixed_env(env: Mapping[str, str]) -> PrepEnv:
    """A `prep_env` that returns ``env`` and ignores the build it is asked for."""

    def prep(
        config_settings: ConfigSettings | None,
        *,
        editable: bool,
        query_soldr_root: QuerySoldrRoot,
    ) -> EnvMap:
        return EnvMap(env)

    return prep


def _record_wheel_build(calls: list[MaturinCall]) -> RunStreaming:
    """A maturin stand-in: records each subcommand and writes the wheel to `--out`."""

    def run(cmd: list[str], *, env: dict[str, str]) -> None:
        calls.append(MaturinCall(maturin_subcommand(cmd), tuple(cmd[4:])))
        out = Path(option_value(cmd, "--out"))
        (out / "demo-0.1.0-py3-none-any.whl").write_bytes(b"wheel")

    return run
