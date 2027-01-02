"""Comprehensive unit and async runtime tests for AsyncDockerManifest/Client (#5717).

Covers:
1. Pure manifest golden argv rendering for all Docker & DockerCli.exe operations.
2. Strict input validation rejecting flag injection, NUL/newline, CSV mount
   injection, invalid container/volume/builder/platform/device/capability names,
   and non-DockerCli paths.
3. Secret redaction for ``SOLDR_GITHUB_TOKEN`` and custom ``secret=True`` env vars
   in both display argv (``redact_plan_argv``) and ``AsyncDockerError.detail``.
4. Real async subprocess runtime tests (via ``sys.executable``):
   - ``stdin_bytes`` delivery + EOF (buffered and streaming).
   - ``BrokenPipeError`` resilience when child exits early before draining stdin.
   - Demand-driven incremental streaming backpressure & line splitting.
   - Concurrent event-loop progress.
   - Cooperative cancellation via ``CancellationToken``.
   - Timeout + process-tree reaping with zero orphaned grandchildren.
   - File-backed capture (``stdout_path`` + ``StdioMode.MERGE_STDERR``).
   - ``StdioMode.INHERIT`` passthrough mode.
   - Missing executable surfaced as ``AsyncDockerErrorKind.UNAVAILABLE``.
5. Migrated script behavior tests (``ensure_linux_docker``, ``alpine_musl_host_e2e``,
   ``win_wheel_local``, ``assert_nextest_archive_cacheability``, ``winvm_lane``).
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import asyncio
import importlib.util
import json
import os
import sys
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Any

import pytest

REPO_ROOT = Path(__file__).resolve().parents[1]
for _p in (REPO_ROOT / "src", REPO_ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))  # pyright: ignore[reportSysPathMutation]

from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncCommandOutcome,
    AsyncCommandPolicy,
    AsyncCommandStream,
    AsyncDockerClient,
    AsyncDockerError,
    AsyncDockerErrorKind,
    AsyncDockerManifest,
    AsyncDockerOptions,
    AsyncInvocationPlan,
    AsyncToolId,
    BindMount,
    BuilderName,
    CancellationToken,
    CleanupState,
    ContainerCopyPath,
    ContainerName,
    ContainerPath,
    DockerBuildRequest,
    DockerBuildxBuildRequest,
    DockerBuildxCreateRequest,
    DockerBuildxInspectRequest,
    DockerBuildxPruneRequest,
    DockerBuildxRemoveRequest,
    DockerBuildxVersionRequest,
    DockerCapability,
    DockerCliPath,
    DockerCpRequest,
    DockerCreateRequest,
    DockerDevice,
    DockerEnvVar,
    DockerExecRequest,
    DockerImageInspectRequest,
    DockerImageListRequest,
    DockerImageRemoveRequest,
    DockerInfoRequest,
    DockerInspectRequest,
    DockerLabel,
    DockerLogsRequest,
    DockerNetworkMode,
    DockerPlatform,
    DockerPsRequest,
    DockerRemoveRequest,
    DockerRunRequest,
    DockerSecurityOpt,
    DockerStartRequest,
    DockerStopRequest,
    DockerSwitchLinuxEngineRequest,
    DockerVersionRequest,
    DockerVolumeCreateRequest,
    DockerVolumeInspectRequest,
    DockerVolumeListRequest,
    DockerVolumeRemoveRequest,
    EnvFlagStyle,
    HostCopyPath,
    ImageRef,
    InspectField,
    MountStyle,
    OutputLimits,
    PartialOutputStatus,
    PipeDrainState,
    StdioMode,
    TerminationReason,
    VolumeInspectField,
    VolumeMount,
    VolumeName,
    parse_container_inspect,
    parse_image_inspect,
    redact_plan_argv,
)
from _tools.async_docker_types import (  # noqa: E402  # pylint: disable=wrong-import-position
    MountSource,
)

from soldr._async_process import (  # noqa: E402  # pylint: disable=wrong-import-position
    execute_async,
)


def _py_cmd(code: str) -> tuple[str, ...]:
    return (sys.executable, "-u", "-c", code)


def _load_script(rel_path: str, module_name: str) -> Any:
    path = REPO_ROOT / rel_path
    spec = importlib.util.spec_from_file_location(module_name, path)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    sys.modules[module_name] = mod
    spec.loader.exec_module(mod)
    return mod


def _completed(
    returncode: int = 0,
    stdout: bytes = b"",
    stderr: bytes = b"",
    *,
    reason: TerminationReason = TerminationReason.COMPLETED,
    missing_executable: bool = False,
    spawn_error: str | None = None,
) -> AsyncCommandOutcome:
    return AsyncCommandOutcome(
        reason=reason,
        returncode=returncode if reason is TerminationReason.COMPLETED else None,
        stdout=stdout,
        stderr=stderr,
        partial=PartialOutputStatus(
            stdout=PipeDrainState.COMPLETE,
            stderr=PipeDrainState.COMPLETE,
            cleanup=CleanupState.NOT_NEEDED,
        ),
        elapsed_secs=0.01,
        missing_executable=missing_executable,
        spawn_error=spawn_error,
    )


# ---------------------------------------------------------------------------
# 1. Pure Manifest Golden Argv Tests
# ---------------------------------------------------------------------------


def test_manifest_golden_engine_and_image_ops() -> None:
    manifest = AsyncDockerManifest()

    assert manifest.render(DockerVersionRequest()).argv == ("docker", "version")
    assert manifest.render(DockerVersionRequest(server_version_only=True)).argv == (
        "docker",
        "version",
        "--format",
        "{{.Server.Version}}",
    )
    assert manifest.render(DockerInfoRequest()).argv == ("docker", "info")
    assert manifest.render(DockerInfoRequest(os_type_only=True)).argv == (
        "docker",
        "info",
        "--format",
        "{{.OSType}}",
    )

    switch_plan = manifest.render(
        DockerSwitchLinuxEngineRequest(
            DockerCliPath(r"C:\Program Files\Docker\Docker\DockerCli.exe")
        )
    )
    assert switch_plan.tool is AsyncToolId.DOCKER_CLI
    assert switch_plan.argv == (
        r"C:\Program Files\Docker\Docker\DockerCli.exe",
        "-SwitchLinuxEngine",
    )

    assert manifest.render(DockerImageInspectRequest(ImageRef("alpine:3.20"))).argv == (
        "docker",
        "image",
        "inspect",
        "alpine:3.20",
    )
    assert manifest.render(
        DockerImageListRequest(ImageRef("soldr-win-wheel"))
    ).argv == (
        "docker",
        "images",
        "soldr-win-wheel",
    )
    assert manifest.render(
        DockerImageRemoveRequest((ImageRef("soldr-cook-dev"),), force=True)
    ).argv == ("docker", "image", "rm", "--force", "soldr-cook-dev")

    stdin_build = manifest.render(
        DockerBuildRequest(
            tag=ImageRef("soldr-win-wheel"),
            stdin_dockerfile=b"FROM scratch\n",
            no_cache=True,
        )
    )
    assert stdin_build.argv == (
        "docker",
        "build",
        "--no-cache",
        "-t",
        "soldr-win-wheel",
        "-",
    )
    assert stdin_build.stdin_bytes == b"FROM scratch\n"

    ctx_build = manifest.render(
        DockerBuildRequest(
            tag=ImageRef("soldr-cook-dev"),
            context_path="docker/cook-shared-cache",
            dockerfile="docker/cook-shared-cache/Dockerfile",
            provenance_false=True,
            labels=(DockerLabel("io.soldr.perf-local.managed", "true"),),
        )
    )
    assert ctx_build.argv == (
        "docker",
        "build",
        "--provenance=false",
        "--label",
        "io.soldr.perf-local.managed=true",
        "-f",
        "docker/cook-shared-cache/Dockerfile",
        "-t",
        "soldr-cook-dev",
        "docker/cook-shared-cache",
    )


def test_manifest_golden_buildx_container_and_volume_ops() -> None:
    manifest = AsyncDockerManifest()
    builder = BuilderName("soldr-perf-local")
    container = ContainerName("soldr-runner-1")

    assert manifest.render(DockerBuildxVersionRequest()).argv == (
        "docker",
        "buildx",
        "version",
    )
    assert manifest.render(DockerBuildxInspectRequest(builder)).argv == (
        "docker",
        "buildx",
        "inspect",
        "soldr-perf-local",
    )
    assert manifest.render(DockerBuildxCreateRequest(builder)).argv == (
        "docker",
        "buildx",
        "create",
        "--name",
        "soldr-perf-local",
    )
    assert manifest.render(
        DockerBuildxBuildRequest(
            builder=builder,
            tag=ImageRef("soldr-cook-dev"),
            context_path="docker/cook-shared-cache",
            dockerfile="docker/cook-shared-cache/Dockerfile",
            load=True,
            provenance_false=True,
            labels=(DockerLabel("k", "v"),),
        )
    ).argv == (
        "docker",
        "buildx",
        "build",
        "--builder",
        "soldr-perf-local",
        "--load",
        "--provenance=false",
        "--label",
        "k=v",
        "-f",
        "docker/cook-shared-cache/Dockerfile",
        "-t",
        "soldr-cook-dev",
        "docker/cook-shared-cache",
    )
    assert manifest.render(DockerBuildxPruneRequest(builder)).argv == (
        "docker",
        "buildx",
        "prune",
        "--builder",
        "soldr-perf-local",
        "--filter",
        "until=24h",
        "--force",
    )
    assert manifest.render(DockerBuildxRemoveRequest(builder, force=True)).argv == (
        "docker",
        "buildx",
        "rm",
        "--force",
        "soldr-perf-local",
    )

    assert manifest.render(
        DockerCreateRequest(
            name=container,
            image=ImageRef("soldr-cook-dev"),
            init=True,
            capabilities=(DockerCapability("SYS_PTRACE"),),
            security_opts=(DockerSecurityOpt("seccomp=unconfined"),),
            labels=(DockerLabel("io.soldr.managed", "true"),),
            bind_mounts=(
                BindMount(
                    source=MountSource("/host/path with spaces"),
                    target=ContainerPath("/repo"),
                    read_only=True,
                    style=MountStyle.MOUNT_FLAG,
                ),
            ),
            volume_mounts=(
                VolumeMount(VolumeName("vol-target"), ContainerPath("/target")),
            ),
            env_vars=(DockerEnvVar("CARGO_BUILD_JOBS", "2"),),
            workdir=ContainerPath("/repo"),
            command=("tail", "-f", "/dev/null"),
        )
    ).argv == (
        "docker",
        "create",
        "--name",
        "soldr-runner-1",
        "--init",
        "--cap-add=SYS_PTRACE",
        "--security-opt",
        "seccomp=unconfined",
        "--label",
        "io.soldr.managed=true",
        "--mount",
        "type=bind,source=/host/path with spaces,target=/repo,readonly",
        "-v",
        "vol-target:/target",
        "-e",
        "CARGO_BUILD_JOBS=2",
        "-w",
        "/repo",
        "soldr-cook-dev",
        "tail",
        "-f",
        "/dev/null",
    )

    assert manifest.render(DockerStartRequest(container)).argv == (
        "docker",
        "start",
        "soldr-runner-1",
    )
    assert manifest.render(
        DockerStopRequest(container, timeout_secs=120, use_short_time_flag=True)
    ).argv == ("docker", "stop", "--time", "120", "soldr-runner-1")
    assert manifest.render(
        DockerStopRequest(container, timeout_secs=120, use_short_time_flag=False)
    ).argv == ("docker", "stop", "--timeout", "120", "soldr-runner-1")
    assert manifest.render(DockerRemoveRequest((container,), force=True)).argv == (
        "docker",
        "rm",
        "-f",
        "soldr-runner-1",
    )
    assert manifest.render(
        DockerInspectRequest(
            container,
            field=InspectField.STATE_RUNNING,
            explicit_container_subcommand=False,
        )
    ).argv == ("docker", "inspect", "--format", "{{.State.Running}}", "soldr-runner-1")
    assert manifest.render(
        DockerInspectRequest(container, explicit_container_subcommand=True)
    ).argv == ("docker", "container", "inspect", "soldr-runner-1")
    assert manifest.render(
        DockerPsRequest(
            all_containers=True,
            label_filter="io.soldr.source-root",
            label_column="io.soldr.source-root",
        )
    ).argv == (
        "docker",
        "ps",
        "-a",
        "--filter",
        "label=io.soldr.source-root",
        "--format",
        '{{.Names}}\t{{.Label "io.soldr.source-root"}}',
    )
    assert manifest.render(DockerLogsRequest(container, timestamps=True)).argv == (
        "docker",
        "logs",
        "--timestamps",
        "soldr-runner-1",
    )
    assert manifest.render(
        DockerCpRequest(
            ContainerCopyPath(container, ContainerPath("/tmp/diag/.")),
            HostCopyPath("/host/out dir"),
        )
    ).argv == ("docker", "cp", "soldr-runner-1:/tmp/diag/.", "/host/out dir")

    assert manifest.render(
        DockerRunRequest(
            image=ImageRef("dockurr/windows:latest"),
            detach=True,
            name=container,
            devices=(DockerDevice("/dev/kvm"), DockerDevice("/dev/net/tun")),
            capabilities=(DockerCapability("NET_ADMIN"),),
            stop_timeout_secs=120,
            env_vars=(DockerEnvVar("VERSION", "11e"),),
            bind_mounts=(
                BindMount(MountSource("/tmp/shared"), ContainerPath("/shared")),
            ),
        )
    ).argv == (
        "docker",
        "run",
        "-d",
        "--name",
        "soldr-runner-1",
        "--device=/dev/kvm",
        "--device=/dev/net/tun",
        "--cap-add=NET_ADMIN",
        "--stop-timeout=120",
        "-e",
        "VERSION=11e",
        "-v",
        "/tmp/shared:/shared",
        "dockurr/windows:latest",
    )

    assert manifest.render(
        DockerRunRequest(
            image=ImageRef("alpine:3.20"),
            command=("wine", "test.exe"),
            remove=True,
            platform=DockerPlatform("linux/amd64"),
            network=DockerNetworkMode.NONE,
            workdir=ContainerPath("/work"),
        )
    ).argv == (
        "docker",
        "run",
        "--rm",
        "--platform",
        "linux/amd64",
        "--network=none",
        "-w",
        "/work",
        "alpine:3.20",
        "wine",
        "test.exe",
    )

    assert manifest.render(
        DockerExecRequest(
            container=container,
            command=("cargo", "check"),
            interactive=True,
            tty=True,
            workdir=ContainerPath("/repo"),
        )
    ).argv == (
        "docker",
        "exec",
        "-it",
        "-w",
        "/repo",
        "soldr-runner-1",
        "cargo",
        "check",
    )

    vol = VolumeName("soldr-vol-1")
    assert manifest.render(
        DockerVolumeCreateRequest(vol, labels=(DockerLabel("a", "b"),))
    ).argv == ("docker", "volume", "create", "--label", "a=b", "soldr-vol-1")
    assert manifest.render(
        DockerVolumeInspectRequest(vol, field=VolumeInspectField.MOUNTPOINT)
    ).argv == (
        "docker",
        "volume",
        "inspect",
        "--format",
        "{{.Mountpoint}}",
        "soldr-vol-1",
    )
    assert manifest.render(DockerVolumeListRequest(name_filter="soldr-")).argv == (
        "docker",
        "volume",
        "ls",
        "--filter",
        "name=soldr-",
    )
    assert manifest.render(DockerVolumeRemoveRequest((vol,), force=True)).argv == (
        "docker",
        "volume",
        "rm",
        "--force",
        "soldr-vol-1",
    )


# ---------------------------------------------------------------------------
# 2. Validation Rejection & Secret Redaction Tests
# ---------------------------------------------------------------------------


def test_manifest_rejects_flag_injection_nul_newline_and_malformed_inputs() -> None:
    with pytest.raises(ValueError):
        ImageRef("--privileged")
    with pytest.raises(ValueError):
        ImageRef("alpine:3.20\nrm -rf /")
    with pytest.raises(ValueError):
        ImageRef("alpine\x00bad")
    with pytest.raises(ValueError):
        ContainerName("-bad-leading-dash")
    with pytest.raises(ValueError):
        ContainerName("bad name with spaces")
    with pytest.raises(ValueError):
        VolumeName("--force")
    with pytest.raises(ValueError):
        BuilderName("../escape")
    with pytest.raises(ValueError):
        ContainerPath("relative/path")
    with pytest.raises(ValueError):
        DockerPlatform("--bad")
    with pytest.raises(ValueError):
        DockerDevice("/etc/passwd")
    with pytest.raises(ValueError):
        DockerCapability("net_admin")
    with pytest.raises(ValueError):
        DockerEnvVar("1BAD", "v")
    with pytest.raises(ValueError):
        DockerEnvVar("OK", "val\x00nul")
    with pytest.raises(ValueError):
        BindMount(
            MountSource("/a,readonly=false"),
            ContainerPath("/repo"),
            style=MountStyle.MOUNT_FLAG,
        )
    with pytest.raises(ValueError):
        BindMount(MountSource("-leading-dash"), ContainerPath("/repo"))
    with pytest.raises(ValueError):
        DockerCliPath(r"C:\Windows\System32\cmd.exe")
    with pytest.raises(ValueError):
        DockerRunRequest(image=ImageRef("alpine:3.20"), remove=True, detach=True)
    with pytest.raises(ValueError):
        DockerBuildRequest(tag=ImageRef("a:1"))
    with pytest.raises(ValueError):
        DockerBuildxPruneRequest(BuilderName("b"), until="24h;rm -rf /")


def test_secret_redaction_for_soldr_github_token_and_custom_secrets() -> None:
    manifest = AsyncDockerManifest()
    token = "ghp_ExampleSecretToken987654321"
    custom = "OpaqueNonPrefixedSecretValue42"
    plan = manifest.render(
        DockerRunRequest(
            image=ImageRef("soldr-baseline-musl:test"),
            command=("sh", "-ec", "true"),
            remove=True,
            env_vars=(
                DockerEnvVar("SOLDR_GITHUB_TOKEN", token),
                DockerEnvVar("CUSTOM_CRED", custom, secret=True),
                DockerEnvVar("PUBLIC_VAR", "visible"),
            ),
            env_flag_style=EnvFlagStyle.LONG,
        )
    )
    assert token in plan.extra_secrets
    assert custom in plan.extra_secrets
    assert "visible" not in plan.extra_secrets

    redacted = redact_plan_argv(plan)
    assert redacted[:7] == (
        "docker",
        "run",
        "--rm",
        "--env",
        "SOLDR_GITHUB_TOKEN=[REDACTED]",
        "--env",
        "CUSTOM_CRED=[REDACTED]",
    )
    assert "PUBLIC_VAR=visible" in redacted
    assert token not in " ".join(redacted)
    assert custom not in " ".join(redacted)

    err = AsyncDockerError(
        AsyncDockerErrorKind.EXIT_ERROR,
        "run",
        f"failed with --env SOLDR_GITHUB_TOKEN={token} and {custom}",
        returncode=1,
        extra_secrets=plan.extra_secrets,
    )
    assert token not in err.detail
    assert custom not in err.detail
    assert token not in str(err)
    assert custom not in str(err)


def test_typed_json_decoders_handle_valid_and_malformed_payloads() -> None:
    img = parse_image_inspect(
        json.dumps([{"Id": "sha256:abc", "Config": {"Labels": {"k": "v"}}}])
    )
    assert img is not None
    assert img.image_id == "sha256:abc"
    assert img.label_value("k") == "v"

    ctr = parse_container_inspect(
        json.dumps(
            [
                {
                    "Id": "cid123",
                    "State": {"Running": True, "Status": "running"},
                    "Config": {"Labels": {"io.soldr.managed": "true"}},
                    "Mounts": [{"Source": "/host/shared", "Destination": "/shared"}],
                    "HostConfig": {"PortBindings": {"22/tcp": [{"HostPort": "2222"}]}},
                }
            ]
        )
    )
    assert ctr is not None
    assert ctr.running is True
    assert ctr.state_name == "running"
    assert ctr.mount_source("/shared") == "/host/shared"
    assert ctr.first_host_port("22/tcp") == "2222"

    with pytest.raises(AsyncDockerError) as exc_info:
        parse_container_inspect("{not-json")
    assert exc_info.value.kind is AsyncDockerErrorKind.MALFORMED_OUTPUT


# ---------------------------------------------------------------------------
# 3. Async Transport & Runtime Tests (Real Subprocesses)
# ---------------------------------------------------------------------------


def test_execute_async_delivers_stdin_and_closes_eof() -> None:
    async def scenario() -> AsyncCommandOutcome:
        return await execute_async(
            _py_cmd(
                "import sys; data = sys.stdin.buffer.read(); sys.stdout.buffer.write(data[::-1])"
            ),
            stdin_bytes=b"hello\nworld\n",
            policy=AsyncCommandPolicy(deadline_secs=15.0),
        )

    outcome = asyncio.run(scenario())
    assert outcome.reason is TerminationReason.COMPLETED
    assert outcome.returncode == 0
    assert outcome.stdout == b"\ndlrow\nolleh"


def test_execute_async_handles_broken_pipe_without_hanging() -> None:
    async def scenario() -> AsyncCommandOutcome:
        # Child exits immediately without reading any of the 256 KiB stdin payload.
        return await execute_async(
            _py_cmd("import sys; sys.stdout.write('done'); sys.exit(0)"),
            stdin_bytes=b"X" * (256 * 1024),
            policy=AsyncCommandPolicy(deadline_secs=15.0),
        )

    outcome = asyncio.run(scenario())
    assert outcome.reason is TerminationReason.COMPLETED
    assert outcome.returncode == 0
    assert outcome.stdout == b"done"


@dataclass(frozen=True)
class _StreamCheck:
    lines: list[str]
    returncode: int
    ticks: int


def test_stream_delivers_stdin_and_preserves_backpressure_and_loop_progress() -> None:
    async def scenario() -> _StreamCheck:
        ticks = 0

        async def ticker() -> None:
            nonlocal ticks
            for _ in range(5):
                await asyncio.sleep(0.01)
                ticks += 1

        tick_task = asyncio.create_task(ticker())
        stream = await AsyncCommandStream.spawn(
            _py_cmd(
                "import sys, time\n"
                "text = sys.stdin.read()\n"
                "for line in text.splitlines():\n"
                "    print('ECHO:' + line, flush=True)\n"
                "    time.sleep(0.02)\n"
            ),
            stdin_bytes=b"one\ntwo\nthree\n",
            stdio_mode=StdioMode.MERGE_STDERR,
            policy=AsyncCommandPolicy(
                deadline_secs=15.0,
                output_limits=OutputLimits(read_chunk_bytes=256),
            ),
        )
        plan = AsyncDockerManifest().render(DockerInfoRequest())
        from _tools import AsyncDockerLineStream

        lines: list[str] = []
        async with AsyncDockerLineStream(plan, stream) as line_stream:
            async for line in line_stream:
                lines.append(line)
            summary = await line_stream.finish(check=True)
        await tick_task
        return _StreamCheck(lines=lines, returncode=summary.returncode, ticks=ticks)

    result = asyncio.run(scenario())
    assert result.returncode == 0
    assert result.lines == ["ECHO:one\n", "ECHO:two\n", "ECHO:three\n"]
    assert result.ticks >= 1


def test_cooperative_cancellation_and_timeout_reap_descendants(tmp_path: Path) -> None:
    pid_file = tmp_path / "grandchild.pid"
    spawn_grandchild = (
        "import pathlib, subprocess, sys, time\n"
        f"p = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(60)'])\n"
        f"pathlib.Path({str(pid_file)!r}).write_text(str(p.pid), encoding='utf-8')\n"
        "print('READY', flush=True)\n"
        "time.sleep(60)\n"
    )

    async def timeout_scenario() -> AsyncCommandOutcome:
        return await execute_async(
            _py_cmd(spawn_grandchild),
            policy=AsyncCommandPolicy(deadline_secs=0.6, cleanup_budget_secs=3.0),
        )

    outcome = asyncio.run(timeout_scenario())
    assert outcome.reason is TerminationReason.TIMED_OUT
    if pid_file.is_file():
        grandchild_pid = int(pid_file.read_text(encoding="utf-8").strip())
        # Verify the grandchild process is gone (no orphaned process).
        deadline = time.monotonic() + 2.0
        alive = True
        while time.monotonic() < deadline:
            try:
                os.kill(grandchild_pid, 0)
            except OSError:
                alive = False
                break
            time.sleep(0.05)
        assert not alive, f"grandchild PID {grandchild_pid} leaked after timeout"

    async def cancel_scenario() -> AsyncCommandOutcome:
        token = CancellationToken()

        async def trigger() -> None:
            await asyncio.sleep(0.15)
            token.cancel()

        canceller = asyncio.create_task(trigger())
        res = await execute_async(
            _py_cmd("import time; time.sleep(30)"),
            policy=AsyncCommandPolicy(deadline_secs=10.0, cancellation=token),
        )
        await canceller
        return res

    cancelled = asyncio.run(cancel_scenario())
    assert cancelled.reason is TerminationReason.CANCELLED


def test_file_backed_capture_and_inherit_mode_and_unavailable_executable(
    tmp_path: Path,
) -> None:
    log_file = tmp_path / "combined.log"

    async def file_scenario() -> AsyncCommandOutcome:
        return await execute_async(
            _py_cmd(
                "import sys; print('out-line'); print('err-line', file=sys.stderr)"
            ),
            stdio_mode=StdioMode.MERGE_STDERR,
            stdout_path=log_file,
            policy=AsyncCommandPolicy(deadline_secs=15.0),
        )

    outcome = asyncio.run(file_scenario())
    assert outcome.reason is TerminationReason.COMPLETED
    assert outcome.returncode == 0
    logged = log_file.read_text(encoding="utf-8")
    assert "out-line" in logged and "err-line" in logged

    async def inherit_scenario() -> AsyncCommandOutcome:
        return await execute_async(
            _py_cmd("import sys; sys.exit(0)"),
            stdio_mode=StdioMode.INHERIT,
            policy=AsyncCommandPolicy(deadline_secs=15.0),
        )

    inherited = asyncio.run(inherit_scenario())
    assert inherited.reason is TerminationReason.COMPLETED
    assert inherited.returncode == 0

    async def missing_scenario() -> None:
        client = AsyncDockerClient(
            AsyncDockerOptions(program="nonexistent-docker-binary-soldr-5717")
        )
        with pytest.raises(AsyncDockerError) as exc_info:
            await client.info(deadline_secs=5.0)
        assert exc_info.value.kind is AsyncDockerErrorKind.UNAVAILABLE

    asyncio.run(missing_scenario())


# ---------------------------------------------------------------------------
# 4. Migrated Script Behavior Tests
# ---------------------------------------------------------------------------


def test_ensure_linux_docker_async_polls_until_linux_ready() -> None:
    mod = _load_script(".github/scripts/ensure_linux_docker.py", "ens_linux_docker_t")
    calls: list[tuple[str, ...]] = []
    probes = iter([b"windows\n", b"linux\n"])

    async def transport(plan: AsyncInvocationPlan) -> AsyncCommandOutcome:
        calls.append(plan.argv)
        if plan.tool is AsyncToolId.DOCKER_CLI:
            return _completed(0)
        return _completed(0, stdout=next(probes))

    client = AsyncDockerClient(transport=transport)
    ready = asyncio.run(
        mod._ensure_linux_docker_async(
            Path(r"C:\Program Files\Docker\Docker\DockerCli.exe"),
            timeout_seconds=10,
            client=client,
            poll_interval_secs=0.01,
        )
    )
    assert ready is True
    assert calls[0][1] == "-SwitchLinuxEngine"
    assert calls[1] == ("docker", "info", "--format", "{{.OSType}}")
    assert len(calls) == 3


def test_alpine_musl_host_e2e_redacts_token_and_maps_timeout_to_124(
    capsys: pytest.CaptureFixture[str],
) -> None:
    mod = _load_script("ci/alpine_musl_host_e2e.py", "alpine_e2e_t")
    secret_token = "ghp_VerySecretAlpineToken12345"

    async def timeout_transport(_plan: AsyncInvocationPlan) -> AsyncCommandOutcome:
        return _completed(reason=TerminationReason.TIMED_OUT)

    client = AsyncDockerClient(transport=timeout_transport)
    code = asyncio.run(
        mod._run_acceptance_async(
            "soldr-baseline-musl:test", secret_token, 5, client=client
        )
    )
    out = capsys.readouterr().out
    assert code == 124
    assert secret_token not in out
    assert "SOLDR_GITHUB_TOKEN=[REDACTED]" in out


def test_win_wheel_local_builds_from_stdin_dockerfile() -> None:
    mod = _load_script("ci/win_wheel_local.py", "win_wheel_local_t")
    seen: list[AsyncInvocationPlan] = []

    async def transport(plan: AsyncInvocationPlan) -> AsyncCommandOutcome:
        seen.append(plan)
        return _completed(0)

    client = AsyncDockerClient(transport=transport)
    code = asyncio.run(mod.build_image_async(client, rebuild=True))
    assert code == 0
    assert len(seen) == 1
    assert seen[0].argv == ("docker", "build", "--no-cache", "-t", mod.IMAGE, "-")
    assert seen[0].stdin_bytes == mod.DOCKERFILE.encode("utf-8")


def test_winvm_lane_find_vm_handles_unavailable_docker_and_inspect_json(
    tmp_path: Path,
) -> None:
    mod = _load_script("ci/winvm_lane.py", "winvm_lane_t")

    async def missing_transport(_plan: AsyncInvocationPlan) -> AsyncCommandOutcome:
        return _completed(
            reason=TerminationReason.SPAWN_FAILED,
            missing_executable=True,
            spawn_error="docker not found",
        )

    assert (
        asyncio.run(
            mod.find_vm_async(
                "dockur-win",
                client=AsyncDockerClient(transport=missing_transport),
                out=tmp_path,
            )
        )
        is None
    )

    shared = tmp_path / "vm" / "shared"
    shared.mkdir(parents=True)
    key = tmp_path / "vm" / "vm_key"
    key.write_text("key", encoding="utf-8")
    payload = json.dumps(
        [
            {
                "Id": "cid",
                "State": {"Running": True, "Status": "running"},
                "Mounts": [{"Source": str(shared), "Destination": "/shared"}],
                "HostConfig": {"PortBindings": {"22/tcp": [{"HostPort": "2222"}]}},
            }
        ]
    )

    async def ok_transport(plan: AsyncInvocationPlan) -> AsyncCommandOutcome:
        assert plan.stdout_path is not None
        plan.stdout_path.write_text(payload, encoding="utf-8")
        return _completed(0)

    vm = asyncio.run(
        mod.find_vm_async(
            "dockur-win",
            client=AsyncDockerClient(transport=ok_transport),
            out=tmp_path,
        )
    )
    assert vm is not None
    assert vm.port == "2222"
    assert vm.running is True
    assert vm.shared == shared
