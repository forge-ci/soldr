"""Deterministic RED -> GREEN tests for Python managed async typed commands (soldr#5548).

Exercises ``soldr._async_process``, ``ci._tools.async_git``,
``ci._tools.async_cargo``, ``.github/scripts/async_tool_boundary_guard.py``,
and ``ci/async_command_inventory.py`` using deterministic synchronization
(no fragile sleep races).
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import asyncio
import os
import sys
import time
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parent.parent
for _p in (ROOT / "src", ROOT / "ci", ROOT / ".github" / "scripts"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))

import async_command_inventory  # noqa: E402  # pylint: disable=wrong-import-position
import async_tool_boundary_guard  # noqa: E402  # pylint: disable=wrong-import-position
from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncCargoClient,
    AsyncCargoError,
    AsyncCargoErrorKind,
    AsyncCargoManifest,
    AsyncCargoOptions,
    AsyncCommandOutcome,
    AsyncCommandPolicy,
    AsyncCommandStream,
    AsyncGitClient,
    AsyncGitError,
    AsyncGitErrorKind,
    AsyncGitManifest,
    AsyncGitOptions,
    AsyncInvocationPlan,
    CancellationToken,
    CargoResolutionMode,
    CleanupState,
    CommitId,
    DiffWorktree,
    HeadState,
    OptionalLocks,
    OutputLimits,
    OutputStream,
    PartialOutputStatus,
    PipeDrainState,
    ProbeDeadline,
    RepositoryTrust,
    Revision,
    TerminationReason,
    WorktreeState,
)
from _tools.async_cargo_manifest import (  # noqa: E402  # pylint: disable=wrong-import-position
    CargoMetadataRequest,
    CargoTreeRequest,
    CargoVersionRequest,
)
from _tools.async_git_manifest import (  # noqa: E402  # pylint: disable=wrong-import-position
    WorktreeStateRequest,
)

from soldr._async_process import (  # noqa: E402  # pylint: disable=wrong-import-position
    execute_async,
)


def _pid_is_alive(pid: int) -> bool:
    if pid <= 0:
        return False
    if sys.platform == "win32":
        return False
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    return True


async def _wait_for_pid_file(path: Path) -> int:
    deadline = time.monotonic() + 5.0
    while time.monotonic() < deadline:
        if path.is_file():
            raw = path.read_text(encoding="utf-8").strip()
            if raw.isdigit() and int(raw) > 0:
                return int(raw)
        await asyncio.sleep(0.01)
    raise AssertionError(f"timed out waiting for pid file {path}")


async def _wait_until_dead(pid: int) -> None:
    deadline = time.monotonic() + 5.0
    while time.monotonic() < deadline:
        if not _pid_is_alive(pid):
            return
        await asyncio.sleep(0.01)
    raise AssertionError(f"owned process pid={pid} stayed alive after teardown")


def _py_cmd(code: str) -> list[str]:
    return [sys.executable, "-u", "-c", code]


async def _run_git_fixture(repo: Path, *args: str) -> None:
    outcome = await execute_async(
        ("git", *args),
        cwd=repo,
        policy=AsyncCommandPolicy(deadline_secs=15.0),
    )
    assert outcome.reason is TerminationReason.COMPLETED and outcome.returncode == 0, (
        f"git {' '.join(args)} failed ({outcome.reason}, rc={outcome.returncode}): "
        f"{(outcome.stderr or outcome.stdout).decode('utf-8', errors='replace')}"
    )


async def _init_git_repo(repo: Path) -> None:
    await _run_git_fixture(repo, "init", "-q", "-b", "main")
    await _run_git_fixture(repo, "config", "user.name", "Test")
    await _run_git_fixture(repo, "config", "user.email", "test@example.invalid")
    await _run_git_fixture(repo, "config", "commit.gpgsign", "false")


async def _git_commit(repo: Path, filename: str, body: str, message: str) -> None:
    (repo / filename).write_text(body, encoding="utf-8")
    await _run_git_fixture(repo, "add", ".")
    await _run_git_fixture(repo, "commit", "-q", "-m", message)


def test_independent_coroutine_advances_while_child_blocks(tmp_path: Path) -> None:
    async def _run() -> None:
        pid_file = tmp_path / "child.pid"
        code = (
            "import os, pathlib, time; "
            f"p = pathlib.Path({str(pid_file)!r}); "
            "p.write_text(str(os.getpid()), encoding='utf-8'); "
            "time.sleep(30)"
        )
        token = CancellationToken()
        policy = AsyncCommandPolicy(deadline_secs=15.0, cancellation=token)
        ticks = 0

        async def _heartbeat() -> int:
            nonlocal ticks
            pid = await _wait_for_pid_file(pid_file)
            for _ in range(30):
                ticks += 1
                await asyncio.sleep(0)
            token.cancel()
            return pid

        outcome, child_pid = await asyncio.gather(
            execute_async(_py_cmd(code), policy=policy),
            _heartbeat(),
        )
        assert ticks >= 30
        assert outcome.reason is TerminationReason.CANCELLED
        assert outcome.partial.cleanup is CleanupState.TREE_VERIFIED
        await _wait_until_dead(child_pid)

    asyncio.run(_run())


def test_cancellation_before_start_never_spawns(tmp_path: Path) -> None:
    async def _run() -> None:
        sentinel = tmp_path / "spawned.txt"
        code = f"import pathlib; pathlib.Path({str(sentinel)!r}).write_text('yes')"
        token = CancellationToken()
        token.cancel()
        policy = AsyncCommandPolicy(deadline_secs=5.0, cancellation=token)
        outcome = await execute_async(_py_cmd(code), policy=policy)
        assert outcome.reason is TerminationReason.CANCELLED
        assert outcome.partial.cleanup is CleanupState.NOT_NEEDED
        assert not sentinel.exists()

    asyncio.run(_run())


def test_cancellation_during_output_saturation_and_task_cancel(tmp_path: Path) -> None:
    async def _run() -> None:
        pid_file = tmp_path / "flood.pid"
        code = (
            "import os, pathlib, sys; "
            f"pathlib.Path({str(pid_file)!r}).write_text(str(os.getpid())); "
            "line = 'SATURATION_0123456789abcdef\\n'; "
            "\nwhile True:\n"
            "    sys.stdout.write(line)\n"
            "    sys.stdout.flush()\n"
        )
        token = CancellationToken()
        policy = AsyncCommandPolicy(
            deadline_secs=15.0,
            output_limits=OutputLimits(
                max_stdout_bytes=8 * 1024 * 1024,
                max_stderr_bytes=1024 * 1024,
                read_chunk_bytes=1024,
            ),
            cancellation=token,
        )
        stream = await AsyncCommandStream.spawn(_py_cmd(code), policy=policy)
        child_pid = await _wait_for_pid_file(pid_file)
        collected = bytearray()
        async with stream:
            while len(collected) < 4096:
                chunk = await stream.next_chunk()
                assert chunk is not None
                if chunk.stream is OutputStream.STDOUT:
                    collected.extend(chunk.data)
            token.cancel()
            outcome = await stream.finish()
        assert outcome.reason is TerminationReason.CANCELLED
        assert outcome.partial.stdout is PipeDrainState.PARTIAL
        assert outcome.partial.cleanup is CleanupState.TREE_VERIFIED
        assert b"SATURATION_" in collected
        await _wait_until_dead(child_pid)

        # Also prove native asyncio.Task.cancel() cleans up child before propagating CancelledError.
        pid_file_2 = tmp_path / "task_cancel.pid"
        code_2 = (
            "import os, pathlib, time; "
            f"pathlib.Path({str(pid_file_2)!r}).write_text(str(os.getpid())); "
            "time.sleep(30)"
        )
        task = asyncio.create_task(
            execute_async(
                _py_cmd(code_2), policy=AsyncCommandPolicy(deadline_secs=15.0)
            )
        )
        child_pid_2 = await _wait_for_pid_file(pid_file_2)
        task.cancel()
        with pytest.raises(asyncio.CancelledError):
            await task
        await _wait_until_dead(child_pid_2)

    asyncio.run(_run())


def test_output_limit_exceeded_stops_child_and_preserves_bounded_bytes(
    tmp_path: Path,
) -> None:
    async def _run() -> None:
        pid_file = tmp_path / "limit.pid"
        code = (
            "import os, pathlib, sys; "
            f"pathlib.Path({str(pid_file)!r}).write_text(str(os.getpid())); "
            "\nwhile True:\n"
            "    sys.stdout.write('A' * 512)\n"
            "    sys.stdout.flush()\n"
        )
        policy = AsyncCommandPolicy(
            deadline_secs=15.0,
            output_limits=OutputLimits(
                max_stdout_bytes=512,
                max_stderr_bytes=512,
                read_chunk_bytes=256,
            ),
        )
        outcome = await execute_async(_py_cmd(code), policy=policy)
        assert outcome.reason is TerminationReason.OUTPUT_LIMIT_EXCEEDED
        assert outcome.exceeded_stream is OutputStream.STDOUT
        assert len(outcome.stdout) == 512
        assert outcome.partial.stdout is PipeDrainState.TRUNCATED
        assert outcome.partial.cleanup is CleanupState.TREE_VERIFIED
        if pid_file.is_file():
            raw = pid_file.read_text(encoding="utf-8").strip()
            if raw.isdigit():
                await _wait_until_dead(int(raw))

    asyncio.run(_run())


def test_timeout_preserves_partial_output_and_reaps_child(tmp_path: Path) -> None:
    async def _run() -> None:
        pid_file = tmp_path / "timeout.pid"
        code = (
            "import os, pathlib, sys, time; "
            f"pathlib.Path({str(pid_file)!r}).write_text(str(os.getpid())); "
            "sys.stdout.write('PARTIAL_PY_MARKER\\n'); sys.stdout.flush(); "
            "time.sleep(30)"
        )
        policy = AsyncCommandPolicy(deadline_secs=0.35, cleanup_budget_secs=2.0)
        outcome = await execute_async(_py_cmd(code), policy=policy)
        assert outcome.reason is TerminationReason.TIMED_OUT
        assert outcome.partial.stdout is PipeDrainState.PARTIAL
        assert outcome.partial.cleanup is CleanupState.TREE_VERIFIED
        assert b"PARTIAL_PY_MARKER" in outcome.stdout
        if pid_file.is_file():
            raw = pid_file.read_text(encoding="utf-8").strip()
            if raw.isdigit():
                await _wait_until_dead(int(raw))

    asyncio.run(_run())


@pytest.mark.skipif(sys.platform == "win32", reason="POSIX process-group pipe test")
def test_descendant_holding_pipe_open_after_root_exit_is_killed() -> None:
    async def _run() -> None:
        cmd = ["sh", "-c", 'sleep 30 & echo "GC:$!" ; exit 0']

        # Case A: timeout kills surviving grandchild holding stdout open.
        outcome = await execute_async(
            cmd,
            policy=AsyncCommandPolicy(deadline_secs=0.35, cleanup_budget_secs=2.0),
        )
        assert outcome.reason is TerminationReason.TIMED_OUT
        assert outcome.partial.stdout is PipeDrainState.PARTIAL
        assert outcome.partial.cleanup is CleanupState.TREE_VERIFIED
        text = outcome.stdout.decode("utf-8", errors="replace")
        gc_lines = [line for line in text.splitlines() if line.startswith("GC:")]
        assert gc_lines, f"expected GC pid in partial stdout, got {text!r}"
        gc_pid = int(gc_lines[0].split(":", 1)[1].strip())
        await _wait_until_dead(gc_pid)

        # Case B: cancellation after root exits kills surviving grandchild.
        token = CancellationToken()
        stream = await AsyncCommandStream.spawn(
            cmd,
            policy=AsyncCommandPolicy(
                deadline_secs=15.0, cleanup_budget_secs=2.0, cancellation=token
            ),
        )
        buf = ""
        async with stream:
            while "GC:" not in buf or "\n" not in buf:
                chunk = await stream.next_chunk()
                assert chunk is not None
                buf += chunk.data.decode("utf-8", errors="replace")
            gc_pid_2 = int(
                next(line for line in buf.splitlines() if line.startswith("GC:"))
                .split(":", 1)[1]
                .strip()
            )
            token.cancel()
            outcome_2 = await stream.finish()
        assert outcome_2.reason is TerminationReason.CANCELLED
        assert outcome_2.partial.cleanup is CleanupState.TREE_VERIFIED
        await _wait_until_dead(gc_pid_2)

    asyncio.run(_run())


def test_dropped_stream_consumer_cleans_up_without_orphans(tmp_path: Path) -> None:
    async def _run() -> None:
        pid_file = tmp_path / "drop_stream.pid"
        code = (
            "import os, pathlib, time; "
            f"pathlib.Path({str(pid_file)!r}).write_text(str(os.getpid())); "
            "time.sleep(30)"
        )
        stream = await AsyncCommandStream.spawn(
            _py_cmd(code), policy=AsyncCommandPolicy(deadline_secs=15.0)
        )
        async with stream:
            child_pid = await _wait_for_pid_file(pid_file)
        # Exiting `async with` without finish() must kill and reap the child.
        await _wait_until_dead(child_pid)

    asyncio.run(_run())


def test_stream_concurrent_stdout_and_stderr_burst_drops_zero_bytes() -> None:
    """P1 regression: simultaneous stdout+stderr readiness must not drop bytes."""

    async def _run() -> None:
        code = (
            "import sys; "
            "out = ''.join(f'OUT:{i:04d}\\n' for i in range(120)); "
            "err = ''.join(f'ERR:{i:04d}\\n' for i in range(120)); "
            "sys.stdout.write(out); sys.stdout.flush(); "
            "sys.stderr.write(err); sys.stderr.flush()"
        )
        expected_out = "".join(f"OUT:{i:04d}\n" for i in range(120)).encode("utf-8")
        expected_err = "".join(f"ERR:{i:04d}\n" for i in range(120)).encode("utf-8")
        for trial in range(20):
            stream = await AsyncCommandStream.spawn(
                _py_cmd(code),
                policy=AsyncCommandPolicy(
                    deadline_secs=15.0,
                    output_limits=OutputLimits(read_chunk_bytes=256),
                ),
            )
            got_out = bytearray()
            got_err = bytearray()
            async with stream:
                async for chunk in stream:
                    if chunk.stream is OutputStream.STDOUT:
                        got_out.extend(chunk.data)
                    else:
                        got_err.extend(chunk.data)
                outcome = await stream.finish()
            assert outcome.reason is TerminationReason.COMPLETED, trial
            assert outcome.returncode == 0, trial
            assert bytes(got_out) == expected_out, (
                f"stdout dropped bytes on trial {trial}"
            )
            assert bytes(got_err) == expected_err, (
                f"stderr dropped bytes on trial {trial}"
            )

    asyncio.run(_run())


def test_stream_spawn_empty_argv_returns_spawn_failed() -> None:
    """AsyncCommandStream.spawn([]) returns SPAWN_FAILED cleanly like execute_async."""

    async def _run() -> None:
        stream = await AsyncCommandStream.spawn([])
        async with stream:
            assert await stream.next_chunk() is None
            outcome = await stream.finish()
        assert outcome.reason is TerminationReason.SPAWN_FAILED
        assert outcome.returncode is None
        assert outcome.spawn_error == "empty command argv"
        assert outcome.partial.cleanup is CleanupState.NOT_NEEDED

    asyncio.run(_run())


def test_async_git_client_valid_negative_invalid_missing_and_plan_equivalence(
    tmp_path: Path,
) -> None:
    # Pure manifest equivalence: zero I/O, exact golden argv, deferred trust root.
    repo_with_spaces = tmp_path / "repo with spaces"
    manifest = AsyncGitManifest(
        repo_with_spaces,
        AsyncGitOptions(
            trust=RepositoryTrust.WORKSPACE,
            locks=OptionalLocks.DISABLED,
            deadline=ProbeDeadline.ATTESTATION,
        ),
    )
    plan = manifest.render(WorktreeStateRequest())
    assert plan.argv == (
        "git",
        "-c",
        f"safe.directory={repo_with_spaces}",
        "--no-optional-locks",
        "status",
        "--porcelain",
    )
    assert plan.deferred_trust_root == repo_with_spaces
    assert plan.trust_arg_index == 2
    assert not repo_with_spaces.exists(), "render() must perform zero filesystem I/O"

    async def _run() -> None:
        repo_with_spaces.mkdir()
        await _init_git_repo(repo_with_spaces)
        await _git_commit(repo_with_spaces, "a.txt", "one\n", "first")
        await _git_commit(repo_with_spaces, "b.txt", "two\n", "second")

        git = AsyncGitClient.for_attestation(repo_with_spaces)
        assert await git.worktree_state() is WorktreeState.CLEAN
        assert await git.head_state() is HeadState.ATTACHED
        first = await git.resolve_commit(Revision("HEAD~1"))
        second = await git.resolve_commit(Revision("HEAD"))
        assert await git.is_ancestor(first, second) is True
        assert await git.is_ancestor(second, first) is False
        assert await git.symbolic_ref(Revision("HEAD")) == "refs/heads/main"
        assert await git.symbolic_ref(Revision("refs/remotes/origin/HEAD")) is None

        (repo_with_spaces / "b.txt").write_text("dirty\n", encoding="utf-8")
        assert await git.worktree_state() is WorktreeState.DIRTY
        assert await git.changed_paths(second, DiffWorktree()) == ("b.txt",)

        # Expected negative result: detached HEAD.
        await _run_git_fixture(repo_with_spaces, "checkout", "-q", "--detach", "HEAD")
        assert await git.head_state() is HeadState.DETACHED

        # Missing program -> UNAVAILABLE (distinct from EXIT_ERROR).
        missing_git = AsyncGitClient(
            repo_with_spaces,
            AsyncGitOptions(program="soldr-definitely-missing-git-5548"),
        )
        with pytest.raises(AsyncGitError) as missing_exc:
            await missing_git.worktree_state()
        assert missing_exc.value.kind is AsyncGitErrorKind.UNAVAILABLE

        # Nonzero exit outside a git repo -> EXIT_ERROR.
        non_repo = tmp_path / "non-repo"
        non_repo.mkdir()
        with pytest.raises(AsyncGitError) as exit_exc:
            await AsyncGitClient(non_repo).worktree_state()
        assert exit_exc.value.kind is AsyncGitErrorKind.EXIT_ERROR

        # Malformed output -> MALFORMED_OUTPUT.
        async def _bad_transport(_plan: AsyncInvocationPlan) -> AsyncCommandOutcome:
            return AsyncCommandOutcome(
                reason=TerminationReason.COMPLETED,
                returncode=0,
                stdout=b"not-a-valid-oid\n",
                stderr=b"",
                partial=PartialOutputStatus(
                    stdout=PipeDrainState.COMPLETE,
                    stderr=PipeDrainState.COMPLETE,
                    cleanup=CleanupState.NOT_NEEDED,
                ),
                elapsed_secs=0.001,
            )

        bad_git = AsyncGitClient(repo_with_spaces, transport=_bad_transport)
        with pytest.raises(AsyncGitError) as malformed_exc:
            await bad_git.resolve_commit(Revision("HEAD"))
        assert malformed_exc.value.kind is AsyncGitErrorKind.MALFORMED_OUTPUT
        assert isinstance(CommitId("a" * 40), CommitId)

    asyncio.run(_run())


def test_async_cargo_client_streaming_and_error_classification(tmp_path: Path) -> None:
    manifest = AsyncCargoManifest(
        ROOT,
        AsyncCargoOptions(resolution=CargoResolutionMode.LOCKED_OFFLINE),
    )
    assert manifest.render(CargoVersionRequest()).argv == ("cargo", "--version")
    assert manifest.render(
        CargoTreeRequest(manifest_path=Path("/ws/Cargo.toml"), depth=1)
    ).argv == (
        "cargo",
        "tree",
        "--color",
        "never",
        "--locked",
        "--offline",
        "--manifest-path",
        "/ws/Cargo.toml",
        "--depth",
        "1",
    )
    assert manifest.render(
        CargoMetadataRequest(manifest_path=Path("/ws/Cargo.toml"), no_deps=True)
    ).argv == (
        "cargo",
        "metadata",
        "--format-version",
        "1",
        "--color",
        "never",
        "--locked",
        "--offline",
        "--no-deps",
        "--manifest-path",
        "/ws/Cargo.toml",
    )

    async def _run() -> None:
        # Missing program -> UNAVAILABLE.
        missing = AsyncCargoClient(
            tmp_path,
            AsyncCargoOptions(program="soldr-definitely-missing-cargo-5548"),
        )
        with pytest.raises(AsyncCargoError) as missing_exc:
            await missing.version()
        assert missing_exc.value.kind is AsyncCargoErrorKind.UNAVAILABLE

        # Malformed output -> MALFORMED_OUTPUT.
        async def _bad_transport(_plan: AsyncInvocationPlan) -> AsyncCommandOutcome:
            return AsyncCommandOutcome(
                reason=TerminationReason.COMPLETED,
                returncode=0,
                stdout=b"not-cargo 0.0.0\n",
                stderr=b"",
                partial=PartialOutputStatus(
                    stdout=PipeDrainState.COMPLETE,
                    stderr=PipeDrainState.COMPLETE,
                    cleanup=CleanupState.NOT_NEEDED,
                ),
                elapsed_secs=0.001,
            )

        with pytest.raises(AsyncCargoError) as bad_ver:
            await AsyncCargoClient(tmp_path, transport=_bad_transport).version()
        assert bad_ver.value.kind is AsyncCargoErrorKind.MALFORMED_OUTPUT

        # Live streaming test against a self-contained temp cargo-like Python stub
        # (fast, deterministic, exercises real OS pipe streaming + exit codes).
        stub = tmp_path / "fake_cargo.py"
        stub.write_text(
            "import json, sys\n"
            "args = sys.argv[1:]\n"
            "if args == ['--version']:\n"
            "    print('cargo 1.100.1 (deadbeef 2026-10-01)')\n"
            "elif args and args[0] == 'tree':\n"
            "    for i in range(5):\n"
            "        print(f'soldr-core v0.9.70 line-{i}')\n"
            "elif args and args[0] == 'metadata':\n"
            "    if '--manifest-path' in args and 'missing' in args[-1]:\n"
            "        sys.stderr.write('error: manifest not found\\n')\n"
            "        sys.exit(101)\n"
            "    print(json.dumps({'workspace_root': '/ws', 'packages': [{'name': 'soldr-core'}], 'workspace_members': ['soldr-core 0.9.70']}))\n",
            encoding="utf-8",
        )

        # Wrap stub through a tiny launcher script so argv[0] is directly executable.
        if sys.platform != "win32":
            launcher = tmp_path / "fake-cargo"
            launcher.write_text(
                f'#!/bin/sh\nexec {sys.executable!r} {str(stub)!r} "$@"\n',
                encoding="utf-8",
            )
            launcher.chmod(0o755)
            client = AsyncCargoClient(
                tmp_path, AsyncCargoOptions(program=str(launcher))
            )
            ver = await client.version()
            assert ver.release == "1.100.1"

            lines: list[str] = []
            async with await client.stream_tree(depth=0) as stream:
                async for line in stream:
                    lines.append(line)
                summary = await stream.finish()
            assert summary.returncode == 0
            assert summary.lines_emitted == 5
            assert len(lines) == 5

            meta = await client.metadata_summary(no_deps=True)
            assert meta.package_count == 1
            assert meta.workspace_members == ("soldr-core 0.9.70",)

            with pytest.raises(AsyncCargoError) as exit_exc:
                await client.metadata_summary(
                    manifest_path=tmp_path / "missing" / "Cargo.toml", no_deps=True
                )
            assert exit_exc.value.kind is AsyncCargoErrorKind.EXIT_ERROR
            assert exit_exc.value.returncode == 101

    asyncio.run(_run())


def test_async_tool_boundary_guard_red_to_green() -> None:
    # Live repository must pass with zero violations.
    assert async_tool_boundary_guard.check_tree(ROOT) == []

    # RED: sync public method, blocking subprocess.run, raw create_subprocess_exec,
    # missing pyright: strict, and blocking .resolve() in manifest.
    bad_client = """
import asyncio, subprocess, time

class AsyncDemoClient:
    def status(self) -> str:
        subprocess.run(["demo"])
        time.sleep(1)
        asyncio.create_subprocess_exec("demo")
        return "ok"
"""
    violations = async_tool_boundary_guard.audit_python_async_source(
        "ci/_tools/async_demo.py", bad_client
    )
    assert any("pyright: strict" in v for v in violations)
    assert any("AsyncDemoClient.status" in v for v in violations)
    assert any("subprocess.run" in v for v in violations)
    assert any("time.sleep" in v for v in violations)
    assert any("asyncio.create_subprocess_exec" in v for v in violations)

    bad_manifest = """
# pyright: strict
from pathlib import Path
def render(root: Path) -> Path:
    return root.resolve()
"""
    manifest_violations = async_tool_boundary_guard.audit_python_async_source(
        "ci/_tools/async_demo_manifest.py", bad_manifest
    )
    assert any(".resolve()" in v for v in manifest_violations)

    # GREEN: compliant async client.
    good_client = """
# pyright: strict
class AsyncDemoClient:
    @property
    def name(self) -> str:
        return "demo"
    async def status(self) -> str:
        return "ok"
"""
    assert (
        async_tool_boundary_guard.audit_python_async_source(
            "ci/_tools/async_demo.py", good_client
        )
        == []
    )


def test_sync_command_inventory_is_measurement_only_and_deterministic() -> None:
    findings = async_command_inventory.collect_inventory(ROOT)
    report = async_command_inventory.summarize(findings)
    assert report.measurement_only is True
    assert report.allowlist is False
    assert report.total_sites > 0
    assert report.by_category
    assert report.by_primitive
