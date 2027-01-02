#!/usr/bin/env python3
"""Measure cold vs warm `soldr cargo dylint` wall time (soldr#1788 Phase 1).

Drives `bench/dylint_fixture/` — a small, self-contained cargo workspace
with a real custom Dylint 6.8.0 lint (`lints/ban_forbidden_fn`) — through
cold and warm `soldr cargo dylint --all --workspace` runs and reports wall
time for each scenario.

Usage::

    # Docker mode (default): drives the soldr-perf-local container the
    # same way ci/perf_local.py does (named volumes for CARGO_HOME/soldr
    # home, /repo bind mount).
    uv run --no-project python bench/dylint_perf.py

    # Host mode: run `soldr cargo dylint` directly on this machine.
    uv run --no-project python bench/dylint_perf.py --host

    # Also run the warm-clean-target scenario.
    uv run --no-project python bench/dylint_perf.py --warm-clean-target

    # Prove the lint still fires (swaps in violation.rs.disabled, asserts
    # failure + diagnostic text, restores main.rs, always).
    uv run --no-project python bench/dylint_perf.py --expect-fail

Scenarios (wall-clock via time.monotonic):

    cold               - wipe the fixture's target/, the dylint driver
                         cache, and the soldr state root, then run the
                         lint command.
    warm               - immediate rerun, nothing cleared.
    warm-clean-target  - (opt-in via --warm-clean-target) wipe only the
                         fixture's target/, keep toolchain/driver/soldr
                         state warm.

Exit code is non-zero if the lint command itself fails on a non-expect-fail
scenario, or if --expect-fail does not observe the expected failure.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import argparse
import asyncio
import importlib.util
import os
import shutil
import sys
import time
from collections.abc import Awaitable, Callable
from dataclasses import dataclass
from pathlib import Path
from types import ModuleType
from typing import NamedTuple, Protocol

REPO_ROOT = Path(__file__).resolve().parent.parent
for _bootstrap_dir in (REPO_ROOT / "src", REPO_ROOT / "ci"):
    if str(_bootstrap_dir) not in sys.path:
        sys.path.insert(0, str(_bootstrap_dir))  # pyright: ignore[reportSysPathMutation]

from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncBenchClient,
    AsyncBenchError,
    AsyncCommandTransport,
    AsyncDockerClient,
    BenchCommandResult,
    ContainerName,
    ContainerPath,
)

FIXTURE_DIR = Path(__file__).resolve().parent / "dylint_fixture"
APP_MAIN = FIXTURE_DIR / "app" / "src" / "main.rs"
VIOLATION_FILE = FIXTURE_DIR / "app" / "src" / "violation.rs.disabled"

DYLINT_CMD = (
    "soldr",
    "cargo",
    "dylint",
    "--all",
    "--workspace",
)  # ci-lint: allow GEN-039 measures this command

# Where `ensure_soldr` puts the binary under test inside the container.
SOLDR_BIN_DIR = "/target/debug"
SOLDR_BIN = f"{SOLDR_BIN_DIR}/soldr"

# What `cold` clears, and where. Docker defaults match the paths the
# soldr-perf-local container actually uses (root home, named /root/.soldr
# volume); host defaults are the ordinary user-home locations. Override via
# --soldr-home / --dylint-driver-dir if your setup differs.
DOCKER_DEFAULT_SOLDR_HOME = "/root/.soldr"
DOCKER_DEFAULT_DYLINT_DRIVER_DIR = "/root/.dylint_drivers"
HOST_DEFAULT_SOLDR_HOME = "~/.soldr"
HOST_DEFAULT_DYLINT_DRIVER_DIR = "~/.dylint_drivers"

DIAGNOSTIC_MARKERS = ("forbidden_marker_fn", "ban_forbidden_fn", "BAN_FORBIDDEN_FN")


def load_perf_local() -> ModuleType:
    """Import ci/perf_local.py by path — it's a script, not a package."""
    spec = importlib.util.spec_from_file_location(
        "perf_local", REPO_ROOT / "ci" / "perf_local.py"
    )
    if spec is None or spec.loader is None:
        raise RuntimeError("unable to load ci/perf_local.py")
    module = importlib.util.module_from_spec(spec)
    # Register before exec: @dataclass resolves annotations through
    # sys.modules[cls.__module__], which is None for an unregistered module.
    # perf_local grew a frozen `Runner` dataclass in #1835, so an
    # unregistered import now dies with "'NoneType' object has no attribute
    # '__dict__'". tests/test_perf_local.py carries the same two lines.
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


@dataclass(frozen=True)
class DisplayPaths:
    """The three locations a cold run clears, as shown to the operator."""

    target_dir: str
    soldr_home: str
    driver_dir: str


@dataclass(frozen=True)
class TimedRun:
    """One timed lint invocation."""

    elapsed: float
    result: BenchCommandResult


@dataclass(frozen=True)
class Scenario:
    """A named wall-clock measurement."""

    name: str
    elapsed: float


class DylintRunner(Protocol):
    """Typed execution interface shared by host and Docker runners."""

    def display_paths(self, soldr_home: str, driver_dir: str) -> DisplayPaths: ...

    async def run_dylint(self) -> BenchCommandResult: ...

    async def clear_cold_state(self, soldr_home: str, driver_dir: str) -> None: ...

    async def clear_target_only(self) -> None: ...


class HostRunner:
    """Runs the lint command directly on the host via ``AsyncBenchClient``."""

    def __init__(self, *, client: AsyncBenchClient | None = None) -> None:
        self.target_dir = FIXTURE_DIR / "target"
        self._client = client or AsyncBenchClient()

    def display_paths(self, soldr_home: str, driver_dir: str) -> DisplayPaths:
        return DisplayPaths(str(self.target_dir), soldr_home, driver_dir)

    async def run_dylint(self) -> BenchCommandResult:
        return await self._client.soldr_dylint_workspace(FIXTURE_DIR, self.target_dir)

    @staticmethod
    def _rm_rf(path: Path) -> None:
        if path.exists():
            shutil.rmtree(path, ignore_errors=True)

    async def clear_cold_state(self, soldr_home: str, driver_dir: str) -> None:
        self._rm_rf(self.target_dir)
        self._rm_rf(Path(os.path.expanduser(soldr_home)))
        self._rm_rf(Path(os.path.expanduser(driver_dir)))

    async def clear_target_only(self) -> None:
        self._rm_rf(self.target_dir)


class DockerRunner:
    """Runs the lint command inside the soldr-perf-local container via direct ``docker exec``."""

    def __init__(
        self,
        perf_local: ModuleType,
        source_root: Path,
        *,
        client: AsyncBenchClient | None = None,
    ) -> None:
        self.perf_local = perf_local
        self.source_root = source_root
        # Runners are per-checkout-root since #1835, so the container name has
        # to be derived rather than read off a module-level constant.
        self.container: str = str(perf_local.runner_for(source_root).container)
        self.container_name = ContainerName(self.container)
        self.container_fixture_dir: str = str(
            perf_local.container_workdir(source_root, FIXTURE_DIR)
        )
        self.container_fixture_path = ContainerPath(self.container_fixture_dir)
        self.target_dir = f"{self.container_fixture_dir}/target"
        self.target_path = ContainerPath(self.target_dir)
        self.soldr_bin = ContainerPath(SOLDR_BIN)
        self._client = client or AsyncBenchClient()

    def display_paths(self, soldr_home: str, driver_dir: str) -> DisplayPaths:
        return DisplayPaths(self.target_dir, soldr_home, driver_dir)

    async def ensure_soldr(self) -> None:
        """Build the soldr under test into the container's target volume.

        The soldr-cook-dev image ships a bare Rust toolchain and perf_local
        only ever invokes `cargo`, so nothing puts `soldr` on PATH. Build it
        once, before any timed scenario, and invoke `/target/debug/soldr`
        directly without any shell wrapper.
        """
        print("[setup] building soldr in container (one-time)...", file=sys.stderr)
        try:
            result = await self._client.docker_build_soldr(self.container_name)
        except AsyncBenchError as exc:
            raise RuntimeError(
                f"failed to build soldr in the container: {exc}"
            ) from exc
        if result.returncode != 0:
            raise RuntimeError(
                "failed to build soldr in the container "
                f"(exit {result.returncode})\n{result.stdout}\n{result.stderr}"
            )

    async def run_dylint(self) -> BenchCommandResult:
        return await self._client.docker_soldr_dylint(
            self.container_name,
            self.container_fixture_path,
            self.target_path,
            soldr_bin=self.soldr_bin,
        )

    async def _rm_rf(self, container_path: str) -> None:
        await self._client.docker_remove_path(
            self.container_name,
            self.container_fixture_path,
            ContainerPath(container_path),
        )

    async def detect_soldr_home(self) -> str | None:
        """Ask the in-container soldr for its actual state root."""
        try:
            result = await self._client.docker_soldr_status(
                self.container_name,
                self.container_fixture_path,
                soldr_bin=self.soldr_bin,
            )
        except AsyncBenchError:
            return None
        if result.returncode != 0:
            return None
        for line in result.stdout.splitlines():
            if line.startswith("root dir:"):
                root = line.split(":", 1)[1].strip()
                if root.startswith("/"):
                    return root
        return None

    async def clear_cold_state(self, soldr_home: str, driver_dir: str) -> None:
        await self._rm_rf(self.target_dir)
        await self._rm_rf(soldr_home)
        await self._rm_rf(driver_dir)

    async def clear_target_only(self) -> None:
        await self._rm_rf(self.target_dir)


async def _run_and_time(runner: DylintRunner, label: str) -> TimedRun:
    print(f"[{label}] running: {' '.join(DYLINT_CMD)}", file=sys.stderr)
    start = time.monotonic()
    result = await runner.run_dylint()
    elapsed = time.monotonic() - start
    return TimedRun(elapsed, result)


def _fail(label: str, result: BenchCommandResult) -> int:
    print(
        f"error: [{label}] soldr cargo dylint failed (exit {result.returncode})",
        file=sys.stderr,
    )
    print(result.stdout, file=sys.stderr)
    print(result.stderr, file=sys.stderr)
    return 1


async def run_bench(
    runner: DylintRunner,
    soldr_home: str,
    driver_dir: str,
    include_warm_clean_target: bool,
) -> int:
    paths = runner.display_paths(soldr_home, driver_dir)
    scenarios: list[Scenario] = []

    print(
        f"[cold] clearing: {paths.target_dir}, {paths.soldr_home}, {paths.driver_dir}",
        file=sys.stderr,
    )
    await runner.clear_cold_state(soldr_home, driver_dir)
    timed = await _run_and_time(runner, "cold")
    result = timed.result
    if result.returncode != 0:
        return _fail("cold", result)
    scenarios.append(Scenario("cold", timed.elapsed))

    timed = await _run_and_time(runner, "warm")
    result = timed.result
    if result.returncode != 0:
        return _fail("warm", result)
    scenarios.append(Scenario("warm", timed.elapsed))

    if include_warm_clean_target:
        print(f"[warm-clean-target] clearing: {paths.target_dir}", file=sys.stderr)
        await runner.clear_target_only()
        timed = await _run_and_time(runner, "warm-clean-target")
        result = timed.result
        if result.returncode != 0:
            return _fail("warm-clean-target", result)
        scenarios.append(Scenario("warm-clean-target", timed.elapsed))

    print_table(scenarios)
    return 0


def print_table(scenarios: list[Scenario]) -> None:
    label_width = max(len(scenario.name) for scenario in scenarios)
    print()
    print(f"{'scenario':<{label_width}}  wall seconds")
    for scenario in scenarios:
        print(f"{scenario.name:<{label_width}}  {scenario.elapsed:>12.2f}")

    by_name = {scenario.name: scenario.elapsed for scenario in scenarios}
    cold = by_name.get("cold")
    warm = by_name.get("warm")
    if cold is not None and warm is not None and warm > 0:
        print(f"\ncold/warm ratio: {cold / warm:.2f}x")


async def run_expect_fail(runner: DylintRunner) -> int:
    original = APP_MAIN.read_text(encoding="utf-8")
    violation = VIOLATION_FILE.read_text(encoding="utf-8")
    try:
        APP_MAIN.write_text(violation, encoding="utf-8")
        timed = await _run_and_time(runner, "expect-fail")
        result = timed.result
        combined = f"{result.stdout}\n{result.stderr}"
        if result.returncode == 0:
            print(
                "error: expected soldr cargo dylint to fail with the "
                "ban_forbidden_fn diagnostic, but it exited 0",
                file=sys.stderr,
            )
            print(combined, file=sys.stderr)
            return 1
        if not any(marker in combined for marker in DIAGNOSTIC_MARKERS):
            print(
                "error: soldr cargo dylint failed, but none of the expected "
                f"diagnostic markers {DIAGNOSTIC_MARKERS!r} appeared in its "
                "output — it may have failed for an unrelated reason",
                file=sys.stderr,
            )
            print(combined, file=sys.stderr)
            return 1
        print(
            f"expect-fail OK ({timed.elapsed:.2f}s): ban_forbidden_fn fired as expected"
        )
        print(combined)
        return 0
    finally:
        APP_MAIN.write_text(original, encoding="utf-8")


class _CliArgs(NamedTuple):
    docker: bool
    host: bool
    expect_fail: bool
    warm_clean_target: bool
    soldr_home: str | None
    dylint_driver_dir: str | None


def _parse_cli_args(
    parser: argparse.ArgumentParser, argv: list[str] | None
) -> _CliArgs:
    raw = parser.parse_args(argv)
    if (
        not isinstance(raw.docker, bool)
        or not isinstance(raw.host, bool)
        or not isinstance(raw.expect_fail, bool)
        or not isinstance(raw.warm_clean_target, bool)
        or not isinstance(raw.soldr_home, str | None)
        or not isinstance(raw.dylint_driver_dir, str | None)
    ):
        raise ValueError("Invalid parsed command-line arguments")
    return _CliArgs(
        docker=raw.docker,
        host=raw.host,
        expect_fail=raw.expect_fail,
        warm_clean_target=raw.warm_clean_target,
        soldr_home=raw.soldr_home,
        dylint_driver_dir=raw.dylint_driver_dir,
    )


def parse_args(argv: list[str]) -> _CliArgs:
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument(
        "--docker",
        action="store_true",
        help="run inside the soldr-perf-local Docker container (default)",
    )
    mode.add_argument(
        "--host", action="store_true", help="run directly on the host, bypassing Docker"
    )
    parser.add_argument(
        "--expect-fail",
        action="store_true",
        help="swap in violation.rs.disabled, assert the lint fires, restore main.rs, then exit",
    )
    parser.add_argument(
        "--warm-clean-target",
        action="store_true",
        help="also run the warm-clean-target scenario (wipe only fixture target/)",
    )
    parser.add_argument(
        "--soldr-home",
        default=None,
        help="soldr state root to clear on `cold` "
        f"(default: {DOCKER_DEFAULT_SOLDR_HOME} in Docker, {HOST_DEFAULT_SOLDR_HOME} on host)",
    )
    parser.add_argument(
        "--dylint-driver-dir",
        default=None,
        help="dylint driver cache to clear on `cold` "
        f"(default: {DOCKER_DEFAULT_DYLINT_DRIVER_DIR} in Docker, "
        f"{HOST_DEFAULT_DYLINT_DRIVER_DIR} on host)",
    )
    return _parse_cli_args(parser, argv)


@dataclass(frozen=True)
class DockerSeams:
    """Host collaborators of the Docker path; a ``None`` field means perf_local's own."""

    which: Callable[[str], str | None] = shutil.which
    make_docker_client: Callable[[], AsyncDockerClient] | None = None
    shared_source_root_async: Callable[[Path], Awaitable[Path]] | None = None
    ensure_image_async: Callable[[Path, AsyncDockerClient], Awaitable[str]] | None = (
        None
    )


REAL_DOCKER_SEAMS = DockerSeams()


async def _main_async(
    argv: list[str],
    *,
    transport: AsyncCommandTransport | None = None,
    seams: DockerSeams = REAL_DOCKER_SEAMS,
) -> int:
    args = parse_args(argv)
    use_docker = not args.host
    client = AsyncBenchClient(transport=transport)

    if use_docker:
        if not seams.which("docker"):
            print(
                "error: docker not on PATH (use --host to skip Docker)", file=sys.stderr
            )
            return 2
        perf_local = load_perf_local()
        shared_root = (
            seams.shared_source_root_async or perf_local.shared_source_root_async
        )
        source_root = await shared_root(REPO_ROOT)
        soldr_home: str = args.soldr_home or DOCKER_DEFAULT_SOLDR_HOME
        driver_dir: str = args.dylint_driver_dir or DOCKER_DEFAULT_DYLINT_DRIVER_DIR
        with perf_local.runner_lock(source_root):
            make_client = seams.make_docker_client or perf_local._make_docker_client
            docker_client = make_client()
            ensure_image = seams.ensure_image_async or perf_local.ensure_image_async
            try:
                image_id = await ensure_image(REPO_ROOT, docker_client)
            except RuntimeError as error:
                print(f"error: {error}", file=sys.stderr)
                return 1
            await perf_local.ensure_runner_async(
                perf_local.runner_for(source_root), image_id, docker_client
            )
            runner = DockerRunner(perf_local, source_root, client=client)
            try:
                await runner.ensure_soldr()
            except RuntimeError as error:
                print(f"error: {error}", file=sys.stderr)
                return 1
            if args.soldr_home is None:
                detected = await runner.detect_soldr_home()
                if detected:
                    soldr_home = detected
                    print(
                        f"[setup] detected in-container soldr root: {soldr_home}",
                        file=sys.stderr,
                    )
            if args.expect_fail:
                return await run_expect_fail(runner)
            return await run_bench(
                runner, soldr_home, driver_dir, args.warm_clean_target
            )

    host_runner = HostRunner(client=client)
    soldr_home = args.soldr_home or HOST_DEFAULT_SOLDR_HOME
    driver_dir = args.dylint_driver_dir or HOST_DEFAULT_DYLINT_DRIVER_DIR
    if args.expect_fail:
        return await run_expect_fail(host_runner)
    return await run_bench(host_runner, soldr_home, driver_dir, args.warm_clean_target)


def main(
    argv: list[str],
    *,
    transport: AsyncCommandTransport | None = None,
    seams: DockerSeams = REAL_DOCKER_SEAMS,
) -> int:
    return asyncio.run(_main_async(argv, transport=transport, seams=seams))


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
