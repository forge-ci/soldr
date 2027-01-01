"""Guard bench/dylint_perf.py's import of ci/perf_local.py and direct Docker argv.

dylint_perf.py loads perf_local by path. A module loaded that way must be
registered in sys.modules *before* exec_module, because @dataclass resolves
annotations through sys.modules[cls.__module__]. perf_local grew a frozen
`Runner` dataclass in #1835, which turned an unregistered import into

    AttributeError: 'NoneType' object has no attribute '__dict__'

and broke the benchmark harness on main. The unit tests for perf_local were
updated at the time; this loader was missed, so pin it separately.

Also verifies soldr#5720: DockerRunner invokes `/target/debug/soldr` directly
via `AsyncBenchClient` with zero inline `sh -c` wrapper.
"""

from __future__ import annotations

import asyncio
import sys
from dataclasses import is_dataclass
from pathlib import Path

from conftest import load_script_module

ROOT = Path(__file__).parents[1]
for _p in (ROOT / "src", ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))  # pyright: ignore[reportSysPathMutation]

from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncBenchClient,
    AsyncCommandOutcome,
    AsyncDockerClient,
    AsyncInvocationPlan,
    CleanupState,
    PartialOutputStatus,
    PipeDrainState,
    TerminationReason,
)


def load_dylint_perf():
    path = ROOT / "bench" / "dylint_perf.py"
    return load_script_module(path, "dylint_perf_under_test")


def _ok_outcome(
    stdout: bytes = b"", stderr: bytes = b"", *, returncode: int = 0
) -> AsyncCommandOutcome:
    return AsyncCommandOutcome(
        reason=TerminationReason.COMPLETED,
        returncode=returncode,
        stdout=stdout,
        stderr=stderr,
        partial=PartialOutputStatus(
            stdout=PipeDrainState.COMPLETE,
            stderr=PipeDrainState.COMPLETE,
            cleanup=CleanupState.NOT_NEEDED,
        ),
        elapsed_secs=0.01,
    )


def test_load_perf_local_survives_dataclass_annotation_resolution() -> None:
    dylint_perf = load_dylint_perf()
    perf_local = dylint_perf.load_perf_local()

    # The dataclass is the thing that actually needs sys.modules registration.
    assert is_dataclass(perf_local.Runner)
    runner = perf_local.runner_for(Path.cwd())
    assert runner.container.startswith(perf_local.CONTAINER_PREFIX)


def test_docker_runner_targets_the_per_root_container_without_shell() -> None:
    """DockerRunner resolves the per-root container and executes `/target/debug/soldr`
    directly via `docker exec` (no `sh -c` shell wrapper)."""
    dylint_perf = load_dylint_perf()
    perf_local = dylint_perf.load_perf_local()

    source_root = Path(dylint_perf.REPO_ROOT)
    expected = perf_local.runner_for(source_root).container

    seen: list[tuple[str, ...]] = []

    async def fake_transport(plan: AsyncInvocationPlan) -> AsyncCommandOutcome:
        seen.append(plan.argv)
        return _ok_outcome()

    runner = dylint_perf.DockerRunner(
        perf_local, source_root, client=AsyncBenchClient(transport=fake_transport)
    )
    asyncio.run(runner.run_dylint())

    assert len(seen) == 1
    command = seen[0]
    assert command[:2] == ("docker", "exec")
    assert "sh" not in command
    assert "-c" not in command
    assert expected in command, f"container {expected!r} missing from {command!r}"
    at = command.index(expected)
    assert command[at - 1] == runner.container_fixture_dir
    assert command[at + 1 :] == (
        f"{dylint_perf.SOLDR_BIN_DIR}/soldr",
        "cargo",
        "dylint",
        "--all",
        "--workspace",
    )


def test_main_drives_a_full_docker_bench_without_api_drift() -> None:
    """Run main() with perf_local AsyncDockerClient and AsyncCommandTransport stubbed."""
    dylint_perf = load_dylint_perf()

    async def fake_docker_transport(plan: AsyncInvocationPlan) -> AsyncCommandOutcome:
        if plan.operation == "inspect" and "--format" not in plan.argv:
            return _ok_outcome(returncode=1)
        return _ok_outcome()

    async def fake_transport(plan: AsyncInvocationPlan) -> AsyncCommandOutcome:
        assert "sh" not in plan.argv and "-c" not in plan.argv
        if plan.operation == "docker_soldr_status":
            return _ok_outcome(stdout=b"root dir: /root/.soldr\n")
        return _ok_outcome()

    async def fake_ensure_image(_root: Path, _docker: AsyncDockerClient) -> str:
        return "sha256:test-image"

    async def fake_shared_source_root(root: Path) -> Path:
        return root

    seams = dylint_perf.DockerSeams(
        which=lambda _name: "/usr/bin/docker",
        make_docker_client=lambda: AsyncDockerClient(transport=fake_docker_transport),
        shared_source_root_async=fake_shared_source_root,
        ensure_image_async=fake_ensure_image,
    )

    assert dylint_perf.main([], transport=fake_transport, seams=seams) == 0


def test_docker_path_resolves_the_shared_root_from_inside_the_loop() -> None:
    """The real default for the shared-root step runs inside main's event loop.

    Only Docker is faked. The shared root comes from perf_local's own default,
    which resolves the git common dir; a sync wrapper there calls asyncio.run
    inside the running loop and fails with RuntimeError before any Docker call.
    """
    dylint_perf = load_dylint_perf()

    async def fake_docker_transport(plan: AsyncInvocationPlan) -> AsyncCommandOutcome:
        if plan.operation == "inspect" and "--format" not in plan.argv:
            return _ok_outcome(returncode=1)
        return _ok_outcome()

    async def fake_transport(plan: AsyncInvocationPlan) -> AsyncCommandOutcome:
        if plan.operation == "docker_soldr_status":
            return _ok_outcome(stdout=b"root dir: /root/.soldr\n")
        return _ok_outcome()

    async def fake_ensure_image(_root: Path, _docker: AsyncDockerClient) -> str:
        return "sha256:test-image"

    seams = dylint_perf.DockerSeams(
        which=lambda _name: "/usr/bin/docker",
        make_docker_client=lambda: AsyncDockerClient(transport=fake_docker_transport),
        ensure_image_async=fake_ensure_image,
    )

    assert dylint_perf.main([], transport=fake_transport, seams=seams) == 0
