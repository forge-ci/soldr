"""Async subprocess and typed Git helpers for the root `./push` launcher (soldr#5720).

Routes all Git probes/fetches/archives through ``ci._tools.AsyncGitClient`` and
all child process execution/streaming/cancellation through
``soldr._async_process``.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import asyncio
import sys
from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from pathlib import Path

_REPO_ROOT = Path(__file__).resolve().parents[1]
for _bootstrap_dir in (_REPO_ROOT / "src", _REPO_ROOT / "ci"):
    if str(_bootstrap_dir) not in sys.path:
        sys.path.insert(0, str(_bootstrap_dir))  # pyright: ignore[reportSysPathMutation]

from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncCommandPolicy,
    AsyncCommandStream,
    AsyncGitClient,
    AsyncGitError,
    AsyncGitOptions,
    CancellationToken,
    DiffHead,
    EnvOverride,
    OutputLimits,
    OutputStream,
    ProbeDeadline,
    RefSpec,
    RemoteName,
    Revision,
    TerminationReason,
)

import soldr._env as _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._async_process import (  # noqa: E402  # pylint: disable=wrong-import-position
    execute_async,
)
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position

_STREAM_DEADLINE_SECS = 7200.0
_STREAM_LIMIT_BYTES = 128 * 1024 * 1024
_ARCHIVE_LIMIT_BYTES = 64 * 1024 * 1024
_ENV_KEY_BY_NAME: dict[str, EnvKey] = {member.value: member for member in EnvKey}


@dataclass(frozen=True)
class CapturedAsyncOutput:
    """Return code and combined output from one captured async command."""

    returncode: int
    output: str


@dataclass(frozen=True)
class MappedEnvOverrides:
    """Result of projecting a child env mapping onto typed ``EnvOverride``s."""

    supported: bool
    overrides: tuple[EnvOverride, ...] = ()


@dataclass(frozen=True)
class ConcurrentExitCodes:
    """Exit codes returned by concurrent remote-gate and local test runs."""

    remote_rc: int
    test_rc: int


def env_overrides_for(
    child_env: Mapping[str, str] | None,
) -> MappedEnvOverrides:
    """Map ``child_env`` diff against current process env into typed ``EnvOverride``s."""
    if child_env is None:
        return MappedEnvOverrides(supported=True)
    current = _env.snapshot()
    overrides: list[EnvOverride] = []
    for key, value in child_env.items():
        if current.get(key) != value:
            env_key = _ENV_KEY_BY_NAME.get(key)
            if env_key is None:
                return MappedEnvOverrides(supported=False)
            overrides.append(EnvOverride(env_key, value))
    for key in current:
        if key not in child_env:
            env_key = _ENV_KEY_BY_NAME.get(key)
            if env_key is None:
                return MappedEnvOverrides(supported=False)
            overrides.append(EnvOverride(env_key, None))
    return MappedEnvOverrides(supported=True, overrides=tuple(overrides))


async def stream_to_stdio(
    cmd: Sequence[str],
    *,
    cwd: Path | None = None,
    overrides: tuple[EnvOverride, ...] = (),
    cancellation: CancellationToken | None = None,
) -> int:
    """Stream one command through ``AsyncCommandStream`` to stdout/stderr."""
    policy = AsyncCommandPolicy(
        deadline_secs=_STREAM_DEADLINE_SECS,
        output_limits=OutputLimits(
            max_stdout_bytes=_STREAM_LIMIT_BYTES,
            max_stderr_bytes=_STREAM_LIMIT_BYTES,
        ),
        cancellation=cancellation,
        env_overrides=overrides,
    )
    stream = await AsyncCommandStream.spawn(cmd, cwd=cwd, policy=policy)
    async with stream:
        async for chunk in stream:
            target = (
                sys.stdout.buffer
                if chunk.stream is OutputStream.STDOUT
                else sys.stderr.buffer
            )
            target.write(chunk.data)
            target.flush()
        outcome = await stream.finish()
    if outcome.reason is TerminationReason.COMPLETED and outcome.returncode is not None:
        return outcome.returncode
    return 1


async def run_concurrent_fail_fast(
    remote_cmd: Sequence[str],
    local_test_cmd: Sequence[str],
    *,
    ex_tempfail: int,
    cwd: Path | None = None,
) -> ConcurrentExitCodes:
    """Run remote gate and local ``soldr test`` concurrently with fail-fast cancel."""
    remote_token = CancellationToken()
    test_token = CancellationToken()

    async def _run_remote() -> int:
        rc = await stream_to_stdio(remote_cmd, cwd=cwd, cancellation=remote_token)
        if rc != 0 and rc != ex_tempfail:
            test_token.cancel()
        return rc

    async def _run_test() -> int:
        rc = await stream_to_stdio(local_test_cmd, cwd=cwd, cancellation=test_token)
        if rc != 0:
            remote_token.cancel()
        return rc

    remote_rc, test_rc = await asyncio.gather(_run_remote(), _run_test())
    return ConcurrentExitCodes(remote_rc=remote_rc, test_rc=test_rc)


async def run_capturing_output(cmd: Sequence[str], cwd: Path) -> CapturedAsyncOutput:
    """Run ``cmd`` via ``execute_async``, echoing bounded stdout+stderr."""
    outcome = await execute_async(
        cmd,
        cwd=cwd,
        policy=AsyncCommandPolicy(
            deadline_secs=1800.0,
            output_limits=OutputLimits(
                max_stdout_bytes=64 * 1024 * 1024,
                max_stderr_bytes=16 * 1024 * 1024,
            ),
        ),
    )
    text = outcome.stdout.decode("utf-8", errors="replace") + outcome.stderr.decode(
        "utf-8", errors="replace"
    )
    if text:
        sys.stdout.write(text)
        sys.stdout.flush()
    rc = (
        outcome.returncode
        if outcome.reason is TerminationReason.COMPLETED
        and outcome.returncode is not None
        else 1
    )
    return CapturedAsyncOutput(returncode=rc, output=text)


async def git_common_dir(repo_root: Path) -> Path | None:
    """Resolve ``--git-common-dir`` via ``AsyncGitClient``."""
    try:
        return await AsyncGitClient(repo_root).git_common_dir()
    except AsyncGitError:
        return None


async def resolve_remote_gate_commit(root: Path, ref: str) -> str | None:
    """Fetch ``origin/main`` (if requested) and resolve ``ref`` via ``AsyncGitClient``.

    Returns ``""`` when ``root`` is not a Git repository, ``None`` when ``ref``
    cannot be resolved, or the resolved 40-hex commit SHA string.
    """
    client = AsyncGitClient(root, AsyncGitOptions(deadline=ProbeDeadline.STANDARD))
    try:
        if await client.git_dir() is None:
            return ""
    except AsyncGitError:
        return ""

    if ref == "origin/main":
        remote_client = AsyncGitClient(
            root, AsyncGitOptions(deadline=ProbeDeadline.REMOTE)
        )
        try:
            await remote_client.fetch_ref(
                RemoteName("origin"),
                RefSpec("main"),
                no_tags=False,
                quiet=True,
            )
        except (AsyncGitError, ValueError):
            print(
                f"push: could not fetch {root} origin/main; using the last fetched one",
                file=sys.stderr,
            )

    try:
        commit = await client.resolve_commit(Revision(ref))
    except (AsyncGitError, ValueError):
        return None
    return commit.value


async def archive_commit_tar(root: Path, sha: str) -> bytes:
    """Export commit ``sha`` from ``root`` as uncompressed tar bytes."""
    client = AsyncGitClient(
        root,
        AsyncGitOptions(
            deadline=ProbeDeadline.REMOTE,
            output_limits=OutputLimits(max_stdout_bytes=_ARCHIVE_LIMIT_BYTES),
        ),
    )
    return await client.archive_tar_bytes(Revision(sha))


async def changed_paths(root: Path, base: str, remote: str) -> list[str] | None:
    """List changed paths vs ``<base-ref>...HEAD`` plus working-tree status."""
    cleaned = base.strip()
    is_sha = len(cleaned) == 40 and all(
        ch in "0123456789abcdefABCDEF" for ch in cleaned
    )
    base_ref = (
        cleaned
        if is_sha or cleaned.startswith("refs/") or cleaned.startswith(f"{remote}/")
        else f"{remote}/{cleaned}"
    )
    client = AsyncGitClient(root)
    try:
        paths = list(
            await client.changed_paths(Revision(base_ref), DiffHead(), triple_dot=True)
        )
    except (AsyncGitError, ValueError):
        return None
    try:
        status_raw = await client.worktree_status_raw()
    except AsyncGitError:
        status_raw = ""
    for line in status_raw.splitlines():
        if len(line) > 3:
            paths.append(line[3:].strip())
    return paths
