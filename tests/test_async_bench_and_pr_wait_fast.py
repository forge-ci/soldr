"""Golden argv, validation, and RED -> GREEN tests for soldr#5720 additions.

Covers:
1. New ``AsyncGitManifest`` requests: ``CloneRequest``, ``WorktreeAddRequest``,
   ``WorktreeRemoveRequest``, ``RevParseGitDirRequest`` (+ real git round-trip).
2. New ``AsyncGitHubManifest`` requests: ``PrChecksRequest``,
   ``PrHeadShaRequest``, ``ListCommitRunsRequest``, ``CancelRunRequest``
   (with and without ``--repo``, plus client decoding & redaction).
3. New ``AsyncHostProbeManifest`` / ``AsyncHostProbeClient`` (``.ps1`` ``-File``
   probes with zero inline ``-Command``) and ``AsyncBenchManifest`` /
   ``AsyncBenchClient`` (``soldr``, direct ``docker exec`` without ``sh -c``,
   ``llvm-nm``, ``llvm-symbolizer``).
4. ``.claude/skills/pr-wait-fast/pr_wait_fast.py`` async waiter using typed
   ``AsyncGitHubReadClient`` / ``AsyncGitHubMutationClient``.
5. ``ci/async_command_inventory.py`` coverage of ``bench/`` and ``.claude/``.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import argparse
import asyncio
import json
import sys
from pathlib import Path

import pytest
from conftest import load_script_module

ROOT = Path(__file__).resolve().parent.parent
for _p in (ROOT / "src", ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))  # pyright: ignore[reportSysPathMutation]

import async_command_inventory  # noqa: E402  # pylint: disable=wrong-import-position
from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    DEFENDER_EXCLUSIONS_SCRIPT,
    PROCESS_CPU_SNAPSHOT_SCRIPT,
    AsyncBenchClient,
    AsyncBenchError,
    AsyncBenchErrorKind,
    AsyncBenchManifest,
    AsyncCommandOutcome,
    AsyncCommandPolicy,
    AsyncGhOptions,
    AsyncGitClient,
    AsyncGitHubError,
    AsyncGitHubErrorKind,
    AsyncGitHubManifest,
    AsyncGitHubMutationClient,
    AsyncGitHubReadClient,
    AsyncGitManifest,
    AsyncGitOptions,
    AsyncHostProbeClient,
    AsyncHostProbeManifest,
    AsyncInvocationPlan,
    CancelRunRequest,
    CleanupState,
    CloneRequest,
    CloneUrl,
    CommitId,
    ContainerName,
    ContainerPath,
    DarwinTarget,
    DefenderExclusionsRequest,
    DockerBuildSoldrRequest,
    DockerRemovePathRequest,
    DockerSoldrDylintRequest,
    DockerSoldrStatusRequest,
    EnvOverride,
    ExecutablePath,
    HexAddress,
    ListCommitRunsRequest,
    LlvmNmDefinedRequest,
    LlvmSymbolizerAddressRequest,
    OptionalLocks,
    PartialOutputStatus,
    PipeDrainState,
    PrChecksRequest,
    PrHeadShaRequest,
    ProcessCpuSnapshotRequest,
    PrSelector,
    RepositoryTrust,
    RepoSlug,
    Revision,
    RunId,
    SoldrDarwinReleaseBuildRequest,
    SoldrDylintWorkspaceRequest,
    SoldrWorkspaceReleaseBuildRequest,
    TerminationReason,
    WorktreeAddRequest,
    WorktreeRemoveRequest,
)
from _tools.async_git_manifest import (  # noqa: E402  # pylint: disable=wrong-import-position
    RevParseGitDirRequest,
)

from soldr._async_process import (  # noqa: E402  # pylint: disable=wrong-import-position
    execute_async,
)
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position


def _completed(
    stdout: str = "", *, stderr: str = "", returncode: int = 0
) -> AsyncCommandOutcome:
    return AsyncCommandOutcome(
        reason=TerminationReason.COMPLETED,
        returncode=returncode,
        stdout=stdout.encode("utf-8"),
        stderr=stderr.encode("utf-8"),
        partial=PartialOutputStatus(
            stdout=PipeDrainState.COMPLETE,
            stderr=PipeDrainState.COMPLETE,
            cleanup=CleanupState.NOT_NEEDED,
        ),
        elapsed_secs=0.001,
    )


def test_async_git_clone_and_worktree_golden_argv_and_validation(
    tmp_path: Path,
) -> None:
    manifest = AsyncGitManifest(
        tmp_path,
        AsyncGitOptions(
            trust=RepositoryTrust.GIT_DEFAULT, locks=OptionalLocks.GIT_DEFAULT
        ),
    )
    dest_with_spaces = tmp_path / "dest dir" / "clone target"
    wt_with_spaces = tmp_path / "worktree dir" / "sibling b"

    assert manifest.render(RevParseGitDirRequest()).argv == (
        "git",
        "rev-parse",
        "--git-dir",
    )
    assert manifest.render(
        CloneRequest(
            source=CloneUrl("https://github.com/zackees/zccache"),
            dest=dest_with_spaces,
            depth=1,
            quiet=True,
        )
    ).argv == (
        "git",
        "clone",
        "--quiet",
        "--depth",
        "1",
        "--",
        "https://github.com/zackees/zccache",
        str(dest_with_spaces),
    )
    assert manifest.render(
        WorktreeAddRequest(path=wt_with_spaces, ref=Revision("HEAD"), detach=True)
    ).argv == (
        "git",
        "worktree",
        "add",
        "--detach",
        str(wt_with_spaces),
        "HEAD",
    )
    assert manifest.render(
        WorktreeRemoveRequest(path=wt_with_spaces, force=True)
    ).argv == (
        "git",
        "worktree",
        "remove",
        "--force",
        str(wt_with_spaces),
    )

    with pytest.raises(ValueError):
        CloneUrl("--upload-pack=evil")
    with pytest.raises(ValueError):
        CloneRequest(source=CloneUrl("https://example.com/r"), dest=Path("-bad"))
    with pytest.raises(ValueError):
        CloneRequest(
            source=CloneUrl("https://example.com/r"), dest=tmp_path / "x", depth=0
        )
    with pytest.raises(ValueError):
        WorktreeAddRequest(path=Path("-flag"))
    with pytest.raises(ValueError):
        WorktreeRemoveRequest(path=Path("-flag"))


def test_async_git_clone_worktree_live_roundtrip(tmp_path: Path) -> None:
    async def _run() -> None:
        upstream = tmp_path / "upstream repo"
        upstream.mkdir()
        for args in (
            ("git", "init", "-q", "-b", "main"),
            ("git", "config", "user.name", "Test"),
            ("git", "config", "user.email", "t@example.invalid"),
            ("git", "config", "commit.gpgsign", "false"),
        ):
            res = await execute_async(
                args, cwd=upstream, policy=AsyncCommandPolicy(deadline_secs=15.0)
            )
            assert res.returncode == 0
        (upstream / "README.md").write_text("hello\n", encoding="utf-8")
        await execute_async(
            ("git", "add", "."),
            cwd=upstream,
            policy=AsyncCommandPolicy(deadline_secs=15.0),
        )
        await execute_async(
            ("git", "commit", "-q", "-m", "init"),
            cwd=upstream,
            policy=AsyncCommandPolicy(deadline_secs=15.0),
        )

        clone_dest = tmp_path / "cloned copy"
        git_root = AsyncGitClient(tmp_path)
        await git_root.clone(CloneUrl(str(upstream)), clone_dest, depth=1, quiet=True)
        assert (clone_dest / "README.md").read_text(encoding="utf-8") == "hello\n"

        clone_git = AsyncGitClient(clone_dest)
        assert await clone_git.git_dir() is not None

        wt_dest = tmp_path / "sibling worktree"
        await clone_git.worktree_add(wt_dest, ref=Revision("HEAD"), detach=True)
        assert (wt_dest / "README.md").is_file()
        assert await clone_git.worktree_remove(wt_dest, force=True) is True
        assert not wt_dest.exists()

    asyncio.run(_run())


def test_async_github_pr_and_run_cancel_golden_argv_and_client() -> None:
    sha = CommitId("a" * 40)
    slug = RepoSlug.parse("forge-ci/soldr")
    manifest_no_repo = AsyncGitHubManifest(AsyncGhOptions())
    manifest_with_repo = AsyncGitHubManifest(AsyncGhOptions(repo=slug))

    assert manifest_no_repo.render_read(PrChecksRequest(PrSelector("5720"))).argv == (
        "gh",
        "pr",
        "checks",
        "5720",
        "--json",
        "name,state,bucket,link,workflow",
    )
    assert manifest_with_repo.render_read(PrChecksRequest(PrSelector("5720"))).argv == (
        "gh",
        "pr",
        "checks",
        "5720",
        "--json",
        "name,state,bucket,link,workflow",
        "--repo",
        "forge-ci/soldr",
    )
    assert manifest_no_repo.render_read(PrHeadShaRequest(PrSelector("5720"))).argv == (
        "gh",
        "pr",
        "view",
        "5720",
        "--json",
        "headRefOid",
        "-q",
        ".headRefOid",
    )
    assert manifest_with_repo.render_read(
        ListCommitRunsRequest(commit=sha, limit=50)
    ).argv == (
        "gh",
        "run",
        "list",
        "--commit",
        sha.value,
        "--json",
        "databaseId,status,name",
        "--limit",
        "50",
        "--repo",
        "forge-ci/soldr",
    )
    assert manifest_no_repo.render_mutation(CancelRunRequest(RunId(98765))).argv == (
        "gh",
        "run",
        "cancel",
        "98765",
    )
    assert manifest_with_repo.render_mutation(CancelRunRequest(RunId(98765))).argv == (
        "gh",
        "run",
        "cancel",
        "98765",
        "--repo",
        "forge-ci/soldr",
    )

    with pytest.raises(ValueError):
        PrSelector("--repo=evil")
    with pytest.raises(ValueError):
        ListCommitRunsRequest(commit=sha, limit=0)

    async def _run() -> None:
        # Pending exit 8 with JSON payload still parses cleanly.
        async def _pending(_plan: AsyncInvocationPlan) -> AsyncCommandOutcome:
            payload = json.dumps(
                [{"name": "lint", "bucket": "pending", "link": "https://example/1"}]
            )
            return _completed(payload, returncode=8)

        reader = AsyncGitHubReadClient(AsyncGhOptions(), transport=_pending)
        checks = await reader.pr_checks(PrSelector("5720"))
        assert len(checks) == 1 and checks[0].bucket == "pending"

        # Fresh push "no checks reported" returns empty tuple.
        async def _no_checks(_plan: AsyncInvocationPlan) -> AsyncCommandOutcome:
            return _completed(
                "", stderr="no checks reported on the 'feat' branch", returncode=1
            )

        assert (
            await AsyncGitHubReadClient(
                AsyncGhOptions(), transport=_no_checks
            ).pr_checks(PrSelector("5720"))
            == ()
        )

        # Auth error is classified & redacted.
        secret = "ghp_WaitSecretToken1234567890"

        async def _denied(_plan: AsyncInvocationPlan) -> AsyncCommandOutcome:
            return _completed("", stderr=f"HTTP 403 Bearer {secret}", returncode=1)

        with pytest.raises(AsyncGitHubError) as exc_info:
            await AsyncGitHubReadClient(AsyncGhOptions(), transport=_denied).pr_checks(
                PrSelector("5720")
            )
        assert exc_info.value.kind is AsyncGitHubErrorKind.ACCESS_DENIED
        assert secret not in str(exc_info.value)

        # Cancel run mutation returns redacted MutationOutcome.
        mut_res = await AsyncGitHubMutationClient(
            AsyncGhOptions(), transport=_denied
        ).cancel_run(RunId(42))
        assert mut_res.ok is False
        assert secret not in mut_res.stderr

    asyncio.run(_run())


def test_host_probe_and_bench_manifests_golden_argv_and_no_shell(
    tmp_path: Path,
) -> None:
    assert DEFENDER_EXCLUSIONS_SCRIPT.is_file()
    assert PROCESS_CPU_SNAPSHOT_SCRIPT.is_file()

    host_manifest = AsyncHostProbeManifest()
    defender_plan = host_manifest.render(DefenderExclusionsRequest())
    assert defender_plan.argv == (
        "powershell",
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-File",
        str(DEFENDER_EXCLUSIONS_SCRIPT),
    )
    assert "-Command" not in defender_plan.argv

    proc_plan = host_manifest.render(ProcessCpuSnapshotRequest())
    assert proc_plan.argv == (
        "powershell",
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-File",
        str(PROCESS_CPU_SNAPSHOT_SCRIPT),
    )
    assert "-Command" not in proc_plan.argv

    bench_manifest = AsyncBenchManifest()
    ws_plan = bench_manifest.render(
        SoldrWorkspaceReleaseBuildRequest(
            cwd=tmp_path,
            env_overrides=(EnvOverride(EnvKey.ZCCACHE_PATH_REMAP, "auto"),),
        )
    )
    assert ws_plan.argv == ("soldr", "cargo", "build", "--workspace", "--release")

    darwin_plan = bench_manifest.render(
        SoldrDarwinReleaseBuildRequest(
            cwd=tmp_path, target=DarwinTarget("aarch64-apple-darwin")
        )
    )
    assert darwin_plan.argv == (
        "soldr",
        "build",
        "--release",
        "--target",
        "aarch64-apple-darwin",
    )

    host_dylint_plan = bench_manifest.render(
        SoldrDylintWorkspaceRequest(cwd=tmp_path, target_dir=tmp_path / "target")
    )
    assert host_dylint_plan.argv == ("soldr", "cargo", "dylint", "--all", "--workspace")

    docker_build = bench_manifest.render(
        DockerBuildSoldrRequest(container=ContainerName("soldr-perf-abc"))
    )
    assert docker_build.argv == (
        "docker",
        "exec",
        "-e",
        "CARGO_TARGET_DIR=/target",
        "-w",
        "/repo",
        "soldr-perf-abc",
        "cargo",
        "build",
        "-p",
        "soldr-cli",
        "--bin",
        "soldr",
    )
    assert "sh" not in docker_build.argv and "-c" not in docker_build.argv

    docker_status = bench_manifest.render(
        DockerSoldrStatusRequest(
            container=ContainerName("soldr-perf-abc"),
            workdir=ContainerPath("/repo/bench/dylint_fixture"),
        )
    )
    assert docker_status.argv == (
        "docker",
        "exec",
        "-w",
        "/repo/bench/dylint_fixture",
        "soldr-perf-abc",
        "/target/debug/soldr",
        "status",
    )

    docker_dylint = bench_manifest.render(
        DockerSoldrDylintRequest(
            container=ContainerName("soldr-perf-abc"),
            workdir=ContainerPath("/repo/bench/dylint_fixture"),
            cargo_target_dir=ContainerPath("/repo/bench/dylint_fixture/target"),
        )
    )
    assert docker_dylint.argv == (
        "docker",
        "exec",
        "-e",
        "CARGO_TARGET_DIR=/repo/bench/dylint_fixture/target",
        "-w",
        "/repo/bench/dylint_fixture",
        "soldr-perf-abc",
        "/target/debug/soldr",
        "cargo",
        "dylint",
        "--all",
        "--workspace",
    )
    assert "sh" not in docker_dylint.argv and "-c" not in docker_dylint.argv

    docker_rm = bench_manifest.render(
        DockerRemovePathRequest(
            container=ContainerName("soldr-perf-abc"),
            workdir=ContainerPath("/repo/bench/dylint_fixture"),
            target_path=ContainerPath("/root/.soldr"),
        )
    )
    assert docker_rm.argv == (
        "docker",
        "exec",
        "-w",
        "/repo/bench/dylint_fixture",
        "soldr-perf-abc",
        "rm",
        "-rf",
        "--",
        "/root/.soldr",
    )

    nm_bin = ExecutablePath(tmp_path / "bin with space" / "llvm-nm")
    macho = ExecutablePath(tmp_path / "out dir" / "darwin-symbol-probe")
    nm_plan = bench_manifest.render(
        LlvmNmDefinedRequest(program=nm_bin, binary=macho, cwd=tmp_path)
    )
    assert nm_plan.argv == (
        str(nm_bin.value),
        "--defined-only",
        "--demangle",
        "--numeric-sort",
        str(macho.value),
    )

    sym_bin = ExecutablePath(tmp_path / "bin with space" / "llvm-symbolizer")
    sym_plan = bench_manifest.render(
        LlvmSymbolizerAddressRequest(
            program=sym_bin,
            binary=macho,
            address=HexAddress("0x100003f40"),
            cwd=tmp_path,
        )
    )
    assert sym_plan.argv == (
        str(sym_bin.value),
        "--inlining=false",
        f"--obj={macho.value}",
        "0x100003f40",
    )

    # Validation rejects injection/bad values.
    with pytest.raises(ValueError):
        DarwinTarget("x86_64-unknown-linux-gnu")
    with pytest.raises(ValueError):
        HexAddress("--help")
    with pytest.raises(ValueError):
        ContainerName("-bad")
    with pytest.raises(ValueError):
        ContainerPath("relative/path")

    # HostProbeClient decodes ps1 output & AsyncBenchClient redacts errors.
    async def _run() -> None:
        async def _probe_transport(plan: AsyncInvocationPlan) -> AsyncCommandOutcome:
            if plan.operation == "defender_exclusions":
                return _completed("C:\\Users\\dev\\.soldr\\bench\n\nD:\\cache\n")
            return _completed(
                json.dumps(
                    {
                        "Name": "MsMpEng",
                        "Id": 4242,
                        "CPU": 12.5,
                        "WorkingSet": 2097152,
                        "Handles": 100,
                    }
                )
            )

        probe = AsyncHostProbeClient(transport=_probe_transport)
        assert await probe.defender_exclusions() == (
            "C:\\Users\\dev\\.soldr\\bench",
            "D:\\cache",
        )
        samples = await probe.process_cpu_snapshot()
        assert samples is not None and len(samples) == 1
        assert samples[0].name == "MsMpEng" and samples[0].pid == 4242

        missing_client = AsyncBenchClient(
            AsyncBenchManifest(soldr_program="soldr-definitely-missing-5720")
        )
        with pytest.raises(AsyncBenchError) as exc_info:
            await missing_client.soldr_darwin_release_build(
                tmp_path, DarwinTarget("x86_64-apple-darwin")
            )
        assert exc_info.value.kind is AsyncBenchErrorKind.UNAVAILABLE

    asyncio.run(_run())


def test_pr_wait_fast_async_pass_and_fail_cancel(
    capsys: pytest.CaptureFixture[str],
) -> None:
    pr_wait = load_script_module(
        ROOT / ".claude" / "skills" / "pr-wait-fast" / "pr_wait_fast.py",
        "soldr_pr_wait_fast_under_test",
    )
    sha = "b" * 40
    cancelled_argvs: list[tuple[str, ...]] = []

    async def _run() -> None:
        async def _pass_transport(_plan: AsyncInvocationPlan) -> AsyncCommandOutcome:
            return _completed(
                json.dumps(
                    [
                        {"name": "lint", "bucket": "pass", "link": "https://x/1"},
                        {"name": "docs", "bucket": "skipping", "link": "https://x/2"},
                    ]
                )
            )

        args = argparse.Namespace(
            pr="5720",
            repo="forge-ci/soldr",
            interval=0.01,
            timeout=10.0,
            cancel=True,
            grace=5.0,
        )
        opts = AsyncGhOptions(repo=RepoSlug.parse("forge-ci/soldr"))
        rc_pass = await pr_wait.wait_for_pr(
            args,
            read_client=AsyncGitHubReadClient(opts, transport=_pass_transport),
            mutation_client=AsyncGitHubMutationClient(opts, transport=_pass_transport),
        )
        assert rc_pass == 0

        async def _fail_read_transport(
            plan: AsyncInvocationPlan,
        ) -> AsyncCommandOutcome:
            if plan.operation == "pr_checks":
                return _completed(
                    json.dumps(
                        [
                            {
                                "name": "rust-test",
                                "bucket": "fail",
                                "link": "https://x/3",
                            },
                            {
                                "name": "win-test",
                                "bucket": "pending",
                                "link": "https://x/4",
                            },
                        ]
                    ),
                    returncode=1,
                )
            if plan.operation == "pr_head_sha":
                return _completed(f"{sha}\n")
            if plan.operation == "list_commit_runs":
                return _completed(
                    json.dumps(
                        [
                            {"databaseId": 1001, "status": "in_progress", "name": "CI"},
                            {"databaseId": 1002, "status": "completed", "name": "Lint"},
                        ]
                    )
                )
            raise AssertionError(f"unexpected read op: {plan.operation}")

        async def _cancel_transport(plan: AsyncInvocationPlan) -> AsyncCommandOutcome:
            cancelled_argvs.append(plan.argv)
            return _completed("")

        rc_fail = await pr_wait.wait_for_pr(
            args,
            read_client=AsyncGitHubReadClient(opts, transport=_fail_read_transport),
            mutation_client=AsyncGitHubMutationClient(
                opts, transport=_cancel_transport
            ),
        )
        assert rc_fail == 1
        assert cancelled_argvs == [
            ("gh", "run", "cancel", "1001", "--repo", "forge-ci/soldr")
        ]

    asyncio.run(_run())
    out = capsys.readouterr().out
    assert "ALL PASSED" in out
    assert "rust-test" in out
    assert "CI (#1001)" in out


def test_async_command_inventory_scans_bench_and_claude_and_migrated_files_are_zero(
    tmp_path: Path,
) -> None:
    (tmp_path / "bench").mkdir()
    (tmp_path / "bench" / "probe.py").write_text(
        'import subprocess\nsubprocess.run(["echo", "hi"])\n', encoding="utf-8"
    )
    skill = tmp_path / ".claude" / "skills" / "demo"
    skill.mkdir(parents=True)
    (skill / "helper.py").write_text('run_captured(["echo", "hi"])\n', encoding="utf-8")

    synthetic = async_command_inventory.collect_inventory(tmp_path)
    paths = {item.path for item in synthetic}
    assert "bench/probe.py" in paths
    assert ".claude/skills/demo/helper.py" in paths

    live_findings = async_command_inventory.collect_inventory(ROOT)
    live_paths = {item.path for item in live_findings}
    for migrated in (
        "push",
        "bench/parent_cache_bench.py",
        "bench/dylint_perf.py",
        "bench/test_darwin_symbols.py",
        ".claude/skills/pr-wait-fast/pr_wait_fast.py",
    ):
        assert migrated not in live_paths, f"sync site left in {migrated}"
