#!/usr/bin/env python3
"""Run Cargo commands in one recycled Docker runner with warm volumes.

A ``soldr-perf-local-<slug>-<hash>`` container mounts the repository's shared
git root read-only at ``/repo``. Linked worktrees below that root reuse the
same runner by changing only the ``docker exec`` working directory. Cargo target state,
Toolchain home, Soldr home, uv cache, and the Python environment live in named
volumes and survive runner resets.

The container and volume names are derived from the shared git root, so
sibling checkouts (``soldr``, ``soldr2``, ``soldr3``) each get their own
runner and their own warm volumes. They previously shared one global
``soldr-perf-local`` container while locking per-root, so a run started in
one checkout would ``docker rm -f`` another checkout's running container and
both would fight over a single Cargo target volume across different branches.

Usage::

    uv run --no-project python ci/perf_local.py cargo build --release
    uv run --no-project python ci/perf_local.py cargo test --workspace
    uv run --no-project python ci/perf_local.py smoke
    uv run --no-project python ci/perf_local.py smoke-console
    uv run --no-project python ci/perf_local.py smoke-debug
    uv run --no-project python ci/perf_local.py --status
    uv run --no-project python ci/perf_local.py --stop
    uv run --no-project python ci/perf_local.py --reset-runner
    uv run --no-project python ci/perf_local.py --wipe

``--stop`` and ``--reset-runner`` preserve warm volumes. ``--wipe`` is the
explicit destructive operation that removes both the runner and its volumes.
"""

from __future__ import annotations

import asyncio
import hashlib
import os
import sys
import time
from collections.abc import Awaitable, Callable, Iterator
from contextlib import contextmanager
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import TypedDict

_BOOT_ROOT = Path(__file__).resolve().parents[1]
for _p in (_BOOT_ROOT / "src", _BOOT_ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))
from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncDockerClient,
    AsyncDockerError,
    AsyncDockerErrorKind,
    AsyncDockerManifest,
    AsyncGitClient,
    AsyncGitOptions,
    BindMount,
    BuilderName,
    ContainerCopyPath,
    ContainerName,
    ContainerPath,
    DockerBuildRequest,
    DockerBuildxBuildRequest,
    DockerBuildxPruneRequest,
    DockerCapability,
    DockerCommandResult,
    DockerCreateRequest,
    DockerEnvVar,
    DockerExecRequest,
    DockerLabel,
    DockerSecurityOpt,
    HostCopyPath,
    ImageRef,
    InspectField,
    MountStyle,
    OptionalLocks,
    StdioMode,
    VolumeInspectField,
    VolumeMount,
    VolumeName,
)
from _tools.async_docker_types import (  # noqa: E402  # pylint: disable=wrong-import-position
    MountSource,
)

from soldr import _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position

IMAGE = "soldr-cook-dev"
DOCKERFILE = "docker/cook-shared-cache/Dockerfile"
DOCKER_CONTEXT = "docker/cook-shared-cache"
CONTAINER_PREFIX = "soldr-perf-local"
VOLUME_PREFIX = "soldr-perf"
RUNNER_SCHEMA = "7"
LABEL_PREFIX = "io.soldr.perf-local"
PTRACE_ENV = EnvKey.SOLDR_PERF_LOCAL_PTRACE.value
BUILDER_NAME = "soldr-perf-local"
GC_MAX_AGE_SECS = 24 * 60 * 60
MAX_RUNNER_GROUPS = 3
GC_STATE_DIR = Path.home() / ".soldr" / "perf-local-gc"
RUNNER_VOLUME_BUDGET_BYTES = 50 * (1 << 30)
DEBUG_TRACE_RELATIVE = Path(".perf-local") / "debug-trace"

SHARED_CONTAINER = "soldr-perf-local"
SHARED_VOLUMES = ("soldr-perf-target", "soldr-perf-cargo-home", "soldr-perf-soldr-home")

USAGE = """\
usage: python ci/perf_local.py cargo <args...>
       python ci/perf_local.py smoke
       python ci/perf_local.py smoke-console
       python ci/perf_local.py smoke-debug
       python ci/perf_local.py --status
       python ci/perf_local.py --stop
       python ci/perf_local.py --reset-runner
       python ci/perf_local.py --wipe
       python ci/perf_local.py --job-end

Every argument after `cargo` is forwarded verbatim to Cargo in the recycled
runner. --stop and --reset-runner preserve named volumes; --wipe removes them.
--job-end is --wipe plus the buildx builder and the cook image: a CI job runs it
when it finishes so nothing outlives the job on a shared Docker daemon
(soldr#4995).

The runner and its volumes are per-checkout-root, so sibling checkouts
(soldr, soldr2, soldr3) never share or evict each other's. --status prints
which root the current runner belongs to.
"""


def _make_docker_client() -> AsyncDockerClient:
    return AsyncDockerClient()


@dataclass(frozen=True)
class Runner:
    """Docker resource names for one shared git root."""

    source_root: Path
    container: str
    target: str
    cargo_home: str
    soldr_home: str
    uv_cache: str
    venv: str

    @property
    def volumes(self) -> tuple[str, ...]:
        return (self.target, self.cargo_home, self.soldr_home, self.uv_cache, self.venv)


@dataclass(frozen=True)
class VolumeRow:
    """A runner volume and where docker mounts it."""

    name: str
    mountpoint: str


class GcCandidate(TypedDict):
    source_root: Path
    last_used_epoch: float


def root_slug(source_root: Path) -> str:
    """Readable, docker-safe fragment of the root's directory name."""
    raw = source_root.resolve().name.lower()
    cleaned = "".join(char if char.isalnum() else "-" for char in raw).strip("-")
    return cleaned[:24] or "repo"


def root_tag(source_root: Path) -> str:
    """Stable per-root suffix (case-folded for Windows paths)."""
    canonical = str(source_root.resolve()).casefold().encode("utf-8")
    return hashlib.sha256(canonical).hexdigest()[:8]


def runner_for(source_root: Path) -> Runner:
    suffix = f"{root_slug(source_root)}-{root_tag(source_root)}"
    return Runner(
        source_root=source_root,
        container=f"{CONTAINER_PREFIX}-{suffix}",
        target=f"{VOLUME_PREFIX}-target-{suffix}",
        cargo_home=f"{VOLUME_PREFIX}-cargo-home-{suffix}",
        soldr_home=f"{VOLUME_PREFIX}-soldr-home-{suffix}",
        uv_cache=f"{VOLUME_PREFIX}-uv-cache-{suffix}",
        venv=f"{VOLUME_PREFIX}-venv-{suffix}",
    )


def _canonical_root(path: Path) -> str:
    return str(path.resolve()).casefold()


def incremental_gc_candidate(
    candidates: list[GcCandidate],
    *,
    current_root: Path,
    now_epoch: float,
    max_age_secs: float = GC_MAX_AGE_SECS,
) -> GcCandidate | None:
    """Choose at most one stale runner, always protecting the current root."""
    current = _canonical_root(current_root)
    count_pressure = len(candidates) > MAX_RUNNER_GROUPS
    eligible = []
    for candidate in candidates:
        source_root = candidate["source_root"]
        if _canonical_root(source_root) == current:
            continue
        missing = not source_root.exists()
        last_used = candidate["last_used_epoch"]
        if missing or count_pressure or now_epoch - last_used >= max_age_secs:
            eligible.append(
                (0 if missing else 1, last_used, str(source_root).casefold(), candidate)
            )
    if not eligible:
        return None
    eligible.sort(key=lambda item: (item[0], item[1]))
    return eligible[0][3]


def activity_marker(source_root: Path, state_dir: Path = GC_STATE_DIR) -> Path:
    return state_dir / f"{root_tag(source_root)}.last-used"


def mark_runner_used(source_root: Path) -> float:
    """Persist host-side activity because Docker volumes expose no last-use time."""
    marker = activity_marker(source_root)
    marker.parent.mkdir(parents=True, exist_ok=True)
    marker.touch()
    return marker.stat().st_mtime


async def _managed_runner_roots_async(docker: AsyncDockerClient) -> list[Path]:
    entries = await docker.ps_labeled(
        f"{LABEL_PREFIX}.source-root", all_containers=True
    )
    roots: set[Path] = set()
    for entry in entries:
        source_root = Path(entry.label_value)
        if entry.name == runner_for(source_root).container:
            roots.add(source_root)
    return sorted(roots, key=lambda path: str(path).casefold())


async def incremental_gc_async(current_root: Path, docker: AsyncDockerClient) -> None:
    """Best-effort bounded GC: remove no more than one stale runner group."""
    now = time.time()
    candidates: list[GcCandidate] = []
    for source_root in await _managed_runner_roots_async(docker):
        marker = activity_marker(source_root)
        if source_root.exists() and not marker.exists():
            last_used = mark_runner_used(source_root)
        else:
            try:
                last_used = marker.stat().st_mtime
            except OSError:
                last_used = now
        candidates.append({"source_root": source_root, "last_used_epoch": last_used})
    selected = incremental_gc_candidate(
        candidates, current_root=current_root, now_epoch=now
    )
    if selected is None:
        return
    stale_root = selected["source_root"]
    if not stale_root.exists():
        await _remove_runner_group_async(runner_for(stale_root), docker)
        return
    with runner_lock(stale_root):
        marker = activity_marker(stale_root)
        try:
            last_used = marker.stat().st_mtime
        except OSError:
            last_used = now
        if last_used > selected["last_used_epoch"]:
            return
        count_pressure = len(candidates) > MAX_RUNNER_GROUPS
        if (
            stale_root.exists()
            and not count_pressure
            and time.time() - last_used < GC_MAX_AGE_SECS
        ):
            return
        await _remove_runner_group_async(runner_for(stale_root), docker)


async def _remove_runner_group_async(stale: Runner, docker: AsyncDockerClient) -> None:
    removed = await docker.remove(
        (ContainerName(stale.container),),
        force=True,
        stdio_mode=StdioMode.INHERIT,
        check=False,
    )
    volumes = await docker.volume_remove(
        tuple(VolumeName(v) for v in stale.volumes),
        force=True,
        stdio_mode=StdioMode.INHERIT,
        check=False,
    )
    if removed.returncode == 0 and volumes.returncode == 0:
        print(f"incremental gc: removed stale runner {stale.container}")
    else:
        print(
            f"warning: incremental gc could not fully remove {stale.container}",
            file=sys.stderr,
        )


def buildkit_prune_command() -> list[str]:
    return list(
        AsyncDockerManifest()
        .render(
            DockerBuildxPruneRequest(
                builder=BuilderName(BUILDER_NAME), until="24h", force=True
            )
        )
        .argv
    )


def output_excerpt(result: DockerCommandResult, limit: int = 500) -> str:
    """One-line excerpt of a finished command's stderr (else stdout)."""
    text = (result.stderr or "").strip() or (result.stdout or "").strip()
    flat = " ".join(text.split())
    return flat[:limit] if flat else "<no output>"


def _forward_probe_stderr(prefix: str, result: DockerCommandResult) -> None:
    """Always forward small probe stderr, prefixed (soldr#3386)."""
    for line in (result.stderr or "").splitlines():
        if line.strip():
            print(f"{prefix}: {line}", file=sys.stderr)


async def _builder_exists_async(docker: AsyncDockerClient) -> bool:
    """Return True when the dedicated BuildKit builder already exists.

    A missing builder (`no builder "..." found`) is the normal first-run state
    before `_ensure_builder_async()` creates it, so suppress only that expected
    negative-probe stderr line while still forwarding real docker errors
    (soldr#3386, soldr#5798).
    """
    result = await docker.buildx_inspect(BuilderName(BUILDER_NAME))
    if result.returncode == 0:
        return True
    expected_absent = f'no builder "{BUILDER_NAME}" found'
    for line in (result.stderr or "").splitlines():
        stripped = line.strip()
        if stripped and expected_absent not in stripped:
            print(f"docker buildx inspect: {stripped}", file=sys.stderr)
    return False


async def _ensure_builder_async(docker: AsyncDockerClient) -> bool:
    version = await docker.buildx_version()
    _forward_probe_stderr("docker buildx version", version)
    if version.returncode != 0:
        print(
            "warning: docker buildx unavailable; falling back to docker build: "
            f"{output_excerpt(version)}",
            file=sys.stderr,
        )
        return False
    if await _builder_exists_async(docker):
        return True
    created = await docker.buildx_create(BuilderName(BUILDER_NAME))
    _forward_probe_stderr("docker buildx create", created)
    if created.returncode != 0:
        print(
            f"warning: could not create BuildKit builder {BUILDER_NAME}; "
            f"falling back to docker build: {output_excerpt(created)}",
            file=sys.stderr,
        )
        return False
    return True


def _ensure_builder() -> bool:
    return asyncio.run(_ensure_builder_async(_make_docker_client()))


async def incremental_buildkit_gc_async(
    docker: AsyncDockerClient,
    *,
    builder_exists: Callable[
        [AsyncDockerClient], Awaitable[bool]
    ] = _builder_exists_async,
) -> None:
    """Prune only soldr's BuildKit records; never touch Docker's default builder."""
    if await builder_exists(docker):
        result = await docker.buildx_prune(
            BuilderName(BUILDER_NAME), until="24h", force=True
        )
        _forward_probe_stderr(" ".join(buildkit_prune_command()[:3]), result)
        if result.returncode != 0:
            print(
                f"warning: soldr BuildKit GC failed: {output_excerpt(result)}",
                file=sys.stderr,
            )


def incremental_buildkit_gc() -> None:
    asyncio.run(incremental_buildkit_gc_async(_make_docker_client()))


def runner_over_budget(usage_bytes: int) -> bool:
    return usage_bytes > RUNNER_VOLUME_BUDGET_BYTES


async def runner_volume_usage_bytes_async(
    runner: Runner, docker: AsyncDockerClient
) -> int | None:
    result = await docker.exec_cmd(
        DockerExecRequest(
            container=ContainerName(runner.container),
            command=("du", "-sb", "/target", "/root/.cargo", "/root/.soldr"),
        ),
        deadline_secs=120.0,
        check=False,
    )
    if result.returncode != 0:
        return None
    try:
        return sum(int(line.split()[0]) for line in result.stdout.splitlines())
    except (IndexError, ValueError):
        return None


async def enforce_runner_budget_async(
    runner: Runner, image_id: str, docker: AsyncDockerClient
) -> None:
    usage = await runner_volume_usage_bytes_async(runner, docker)
    if usage is None or not runner_over_budget(usage):
        return
    print(f"incremental gc: {runner.container} exceeds 50 GiB; rotating warm volumes")
    if await wipe_async(runner, docker) != 0:
        raise RuntimeError(f"unable to rotate over-budget runner {runner.container}")
    await ensure_runner_async(runner, image_id, docker)


class _LifecycleAction(Enum):
    STATUS = "--status"
    STOP = "--stop"
    RESET_RUNNER = "--reset-runner"
    WIPE = "--wipe"
    JOB_END = "--job-end"


# stringly: edge
def _parse_lifecycle_action(arg: str) -> _LifecycleAction | None:
    for action in _LifecycleAction:
        if arg == action.value:
            return action
    return None


# stringly: edge
def _validate_run_argv(argv: list[str]) -> str | None:
    smoke_command = argv in (["smoke"], ["smoke-console"], ["smoke-debug"])
    if argv[0].startswith("smoke") and not smoke_command:
        return f"error: smoke commands take no arguments\n\n{USAGE}"
    if not smoke_command and argv[0] != "cargo":
        return f"error: expected `cargo` as the first arg, got {argv[0]!r}\n\n{USAGE}"
    return None


async def _main_async(argv: list[str]) -> int:  # noqa: C901
    repo_root = Path(__file__).resolve().parent.parent
    source_root = await shared_source_root_async(repo_root)
    runner = runner_for(source_root)
    os.chdir(repo_root)

    if not argv:
        print(USAGE, file=sys.stderr)
        return 2
    if argv[0] in ("-h", "--help"):
        print(USAGE)
        return 0

    docker = _make_docker_client()
    try:
        action = _parse_lifecycle_action(argv[0])
        if action is _LifecycleAction.STATUS:
            return await status_async(runner, docker)
        if action is not None:
            with runner_lock(source_root):
                if action is _LifecycleAction.JOB_END:
                    return await job_end_async(runner, docker)
                if action is _LifecycleAction.STOP:
                    return await stop_runner_async(runner, docker)
                if action is _LifecycleAction.RESET_RUNNER:
                    return await reset_runner_async(runner, docker)
                return await wipe_async(runner, docker)
        command_argv = container_argv(argv)
        arg_error = _validate_run_argv(argv)
        if arg_error is not None:
            print(arg_error, file=sys.stderr)
            return 2

        mark_runner_used(source_root)
        await incremental_gc_async(source_root, docker)
        await incremental_buildkit_gc_async(docker)
        with runner_lock(source_root):
            try:
                image_id = await ensure_image_async(repo_root, docker)
            except RuntimeError as error:
                print(f"error: {error}", file=sys.stderr)
                return 1
            await ensure_runner_async(runner, image_id, docker)
            await enforce_runner_budget_async(runner, image_id, docker)
            workdir = container_workdir(source_root, repo_root)
            try:
                completed = await docker.exec_cmd(
                    _exec_request(runner, command_argv, workdir, tty=tty_enabled()),
                    deadline_secs=14400.0,
                    stdio_mode=StdioMode.INHERIT,
                    check=False,
                )
                if argv == ["smoke-debug"]:
                    await retain_debug_trace_async(runner, docker)
                return completed.returncode
            finally:
                mark_runner_used(source_root)
    except AsyncDockerError as exc:
        if exc.kind is AsyncDockerErrorKind.UNAVAILABLE:
            print("error: docker not on PATH", file=sys.stderr)
            return 2
        print(f"error: {exc}", file=sys.stderr)
        return exc.returncode or 1


def main(argv: list[str]) -> int:
    return asyncio.run(_main_async(argv))


async def retain_debug_trace_async(
    runner: Runner, docker: AsyncDockerClient | None = None
) -> None:
    """Copy the smoke run's process-trace JSONL out of the runner (soldr#2546)."""
    client = docker or _make_docker_client()
    output_dir = debug_trace_output_dir(runner)
    output_dir.mkdir(parents=True, exist_ok=True)
    container = ContainerName(runner.container)
    for source_dir in (
        "/root/.soldr-dev/logs/debug-trace",
        "/root/.soldr/logs/debug-trace",
    ):
        exists = await client.exec_cmd(
            DockerExecRequest(container=container, command=("test", "-d", source_dir)),
            stdio_mode=StdioMode.INHERIT,
            check=False,
        )
        if exists.returncode == 0:
            await client.cp(
                ContainerCopyPath(container, ContainerPath(f"{source_dir}/.")),
                HostCopyPath(str(output_dir)),
                stdio_mode=StdioMode.INHERIT,
                check=False,
            )
    retained = sorted(output_dir.glob("*.jsonl"))
    if retained:
        print(
            "smoke-debug: process timelines retained in .perf-local/debug-trace/ "
            f"(latest: {retained[-1].name})"
        )
    else:
        print("smoke-debug: no process timelines were produced by this run")


def retain_debug_trace(runner: Runner, docker: AsyncDockerClient | None = None) -> None:
    asyncio.run(retain_debug_trace_async(runner, docker))


async def shared_source_root_async(repo_root: Path) -> Path:
    """Return the checkout root whose .git directory owns all worktrees."""
    common = await AsyncGitClient(
        repo_root, AsyncGitOptions(locks=OptionalLocks.GIT_DEFAULT)
    ).git_common_dir(absolute=True)
    if common is not None and common.name == ".git":
        return common.parent
    return repo_root.resolve()


def shared_source_root(repo_root: Path) -> Path:
    return asyncio.run(shared_source_root_async(repo_root))


def debug_trace_output_dir(runner: Runner) -> Path:
    """The only checkout-relative output written by the managed runner."""
    return runner.source_root / DEBUG_TRACE_RELATIVE


def container_workdir(source_root: Path, repo_root: Path) -> str:
    relative = repo_root.resolve().relative_to(source_root.resolve())
    return "/repo" if relative == Path(".") else f"/repo/{relative.as_posix()}"


def tty_enabled() -> bool:
    return _env.flag(EnvKey.SOLDR_PERF_LOCAL_TTY)


def container_argv(argv: list[str]) -> list[str]:
    """Resolve a public runner command to the process executed in Linux."""
    if argv == ["smoke"]:
        return ["bash", "ci/smoke_local.sh"]
    if argv == ["smoke-console"]:
        return ["env", "SOLDR_SMOKE_TOKIO_CONSOLE=1", "bash", "ci/smoke_local.sh"]
    if argv == ["smoke-debug"]:
        return ["env", "SOLDR_DEBUG_TRACE=1", "bash", "ci/smoke_local.sh"]
    return argv


@dataclass(frozen=True)
class Label:
    """One docker label."""

    key: str
    value: str


@dataclass(frozen=True)
class InspectedObject:
    """The fields of `docker inspect` output this module consults."""

    image_id: str | None
    labels: tuple[Label, ...] | None

    def label_value(self, key: str) -> str | None:
        return next((lbl.value for lbl in self.labels or () if lbl.key == key), None)


def inspected_object(raw: object) -> InspectedObject:
    """Parse one `docker inspect` JSON object, tolerating absent sections."""
    fields = raw if isinstance(raw, dict) else {}
    config = fields.get("Config")
    raw_labels = config.get("Labels") if isinstance(config, dict) else None
    labels = (
        tuple(
            Label(key, value)
            for key, value in raw_labels.items()
            if isinstance(value, str)
        )
        if isinstance(raw_labels, dict)
        else None
    )
    image_id = fields.get("Id")
    return InspectedObject(str(image_id) if image_id else None, labels)


def expected_labels(source_root: Path, image_id: str) -> tuple[Label, ...]:
    return (
        Label(f"{LABEL_PREFIX}.managed", "true"),
        Label(f"{LABEL_PREFIX}.schema", RUNNER_SCHEMA),
        Label(f"{LABEL_PREFIX}.image-id", image_id),
        Label(f"{LABEL_PREFIX}.source-root", str(source_root.resolve())),
        Label(f"{LABEL_PREFIX}.ptrace", "1" if ptrace_enabled() else "0"),
    )


def dockerfile_digest(repo_root: Path) -> str:
    return hashlib.sha256((repo_root / DOCKERFILE).read_bytes()).hexdigest()


async def image_info_async(docker: AsyncDockerClient) -> InspectedObject | None:
    info = await docker.image_inspect(ImageRef(IMAGE))
    if info is None:
        return None
    labels = (
        tuple(Label(lbl.key, lbl.value) for lbl in info.labels)
        if info.labels is not None
        else None
    )
    return InspectedObject(info.image_id, labels)


async def ensure_image_async(repo_root: Path, docker: AsyncDockerClient) -> str:
    digest = dockerfile_digest(repo_root)
    digest_label = f"{LABEL_PREFIX}.dockerfile-sha256"
    info = await image_info_async(docker)
    if info is not None and info.label_value(digest_label) == digest and info.image_id:
        return info.image_id

    labels = (
        DockerLabel(f"{LABEL_PREFIX}.managed", "true"),
        DockerLabel(digest_label, digest),
    )
    if await _ensure_builder_async(docker):
        built = await docker.buildx_build(
            DockerBuildxBuildRequest(
                builder=BuilderName(BUILDER_NAME),
                tag=ImageRef(IMAGE),
                context_path=DOCKER_CONTEXT,
                dockerfile=DOCKERFILE,
                load=True,
                provenance_false=True,
                labels=labels,
            ),
            deadline_secs=3600.0,
            stdio_mode=StdioMode.INHERIT,
            check=False,
        )
    else:
        built = await docker.build(
            DockerBuildRequest(
                tag=ImageRef(IMAGE),
                context_path=DOCKER_CONTEXT,
                dockerfile=DOCKERFILE,
                provenance_false=True,
                labels=labels,
            ),
            deadline_secs=3600.0,
            stdio_mode=StdioMode.INHERIT,
            check=False,
        )
    if built.returncode != 0:
        raise RuntimeError(f"docker build failed with exit code {built.returncode}")
    info = await image_info_async(docker)
    image_id = info.image_id if info is not None else None
    if not image_id:
        raise RuntimeError(f"unable to inspect image {IMAGE} after build")
    return str(image_id)


def runner_matches(info: InspectedObject, labels: tuple[Label, ...]) -> bool:
    return info.labels is not None and all(
        info.label_value(label.key) == label.value for label in labels
    )


def _create_request(runner: Runner, image_id: str) -> DockerCreateRequest:
    caps = (DockerCapability("SYS_PTRACE"),) if ptrace_enabled() else ()
    sec_opts = (DockerSecurityOpt("seccomp=unconfined"),) if ptrace_enabled() else ()
    labels = tuple(
        DockerLabel(lbl.key, lbl.value)
        for lbl in expected_labels(runner.source_root, image_id)
    )
    return DockerCreateRequest(
        name=ContainerName(runner.container),
        image=ImageRef(IMAGE),
        init=True,
        capabilities=caps,
        security_opts=sec_opts,
        labels=labels,
        bind_mounts=(
            BindMount(
                source=MountSource(str(runner.source_root.resolve())),
                target=ContainerPath("/repo"),
                read_only=True,
                style=MountStyle.MOUNT_FLAG,
            ),
        ),
        volume_mounts=(
            VolumeMount(VolumeName(runner.soldr_home), ContainerPath("/root/.soldr")),
            VolumeMount(VolumeName(runner.uv_cache), ContainerPath("/root/.cache/uv")),
            VolumeMount(VolumeName(runner.venv), ContainerPath("/venv")),
            VolumeMount(VolumeName(runner.target), ContainerPath("/target")),
            VolumeMount(VolumeName(runner.cargo_home), ContainerPath("/root/.cargo")),
        ),
        env_vars=(
            DockerEnvVar("CARGO_TARGET_DIR", "/target"),
            DockerEnvVar("TMPDIR", "/target/tmp"),
            DockerEnvVar("UV_CACHE_DIR", "/root/.cache/uv"),
            DockerEnvVar("UV_PROJECT_ENVIRONMENT", "/venv"),
            DockerEnvVar("NEXTEST_TEST_THREADS", "2"),
        ),
        workdir=ContainerPath("/repo"),
        command=("tail", "-f", "/dev/null"),
    )


def create_command(runner: Runner, image_id: str) -> list[str]:
    return list(AsyncDockerManifest().render(_create_request(runner, image_id)).argv)


def ptrace_enabled() -> bool:
    return _env.flag(EnvKey.SOLDR_PERF_LOCAL_PTRACE)


def _exec_request(
    runner: Runner, argv: list[str], workdir: str, *, tty: bool
) -> DockerExecRequest:
    return DockerExecRequest(
        container=ContainerName(runner.container),
        command=tuple(argv),
        interactive=tty,
        tty=tty,
        workdir=ContainerPath(workdir),
    )


def exec_command(
    runner: Runner, argv: list[str], workdir: str, *, tty: bool
) -> list[str]:
    return list(
        AsyncDockerManifest().render(_exec_request(runner, argv, workdir, tty=tty)).argv
    )


async def ensure_runner_async(
    runner: Runner, image_id: str, docker: AsyncDockerClient
) -> None:
    labels = expected_labels(runner.source_root, image_id)
    container = ContainerName(runner.container)
    inspected = await docker.inspect_container(container)
    exists = inspected is not None
    if exists and inspected is not None:
        info = InspectedObject(
            inspected.container_id,
            tuple(Label(lbl.key, lbl.value) for lbl in inspected.labels)
            if inspected.labels is not None
            else None,
        )
        if not runner_matches(info, labels):
            await docker.remove(
                (container,), force=True, stdio_mode=StdioMode.INHERIT, check=True
            )
            exists = False
    if not exists:
        vol_labels = (
            DockerLabel(f"{LABEL_PREFIX}.managed", "true"),
            DockerLabel(
                f"{LABEL_PREFIX}.source-root", str(runner.source_root.resolve())
            ),
        )
        for volume in runner.volumes:
            await docker.volume_create(
                VolumeName(volume),
                labels=vol_labels,
                stdio_mode=StdioMode.INHERIT,
                check=True,
            )
        await docker.create(
            _create_request(runner, image_id),
            stdio_mode=StdioMode.INHERIT,
            check=True,
        )

    running_res = await docker.inspect_raw(container, field=InspectField.STATE_RUNNING)
    running = running_res.stdout.strip() if running_res.returncode == 0 else ""
    if not parse_docker_bool(running):
        await docker.start(container, stdio_mode=StdioMode.INHERIT, check=True)
    await docker.exec_cmd(
        DockerExecRequest(container=container, command=("mkdir", "-p", "/target/tmp")),
        stdio_mode=StdioMode.INHERIT,
        check=True,
    )


def parse_docker_bool(raw: str) -> bool:
    return raw.strip().lower() == "true"


def parse_gitdir_common_dir(root: Path, gitdir_text: str) -> Path | None:
    if not gitdir_text.startswith("gitdir:"):
        return None
    target = Path(gitdir_text[len("gitdir:") :].strip())
    if not target.is_absolute():
        target = (root / target).resolve()
    if target.parent.name == "worktrees":
        return target.parent.parent
    return target


# stringly: edge
def git_common_dir(root: Path) -> Path:
    """The `.git` directory shared by a checkout and all its worktrees (soldr#2008)."""
    candidate = root / ".git"
    if candidate.is_dir():
        return candidate
    if candidate.is_file():
        try:
            text = candidate.read_text(encoding="utf-8").strip()
        except OSError:
            return candidate
        resolved = parse_gitdir_common_dir(root, text)
        if resolved is not None:
            return resolved
    return candidate


@contextmanager
# stringly: edge
def runner_lock(source_root: Path) -> Iterator[None]:
    lock_path = git_common_dir(source_root) / "soldr-perf-local.lock"
    lock_path.parent.mkdir(parents=True, exist_ok=True)
    with lock_path.open("a+b") as handle:
        if sys.platform == "win32":
            # pylint: disable-next=import-outside-toplevel,import-error
            import msvcrt  # Windows-only; cannot be imported at module scope

            handle.seek(0, os.SEEK_END)
            if handle.tell() == 0:
                handle.write(b"0")
                handle.flush()
            handle.seek(0)
            msvcrt.locking(handle.fileno(), msvcrt.LK_LOCK, 1)
            try:
                yield
            finally:
                handle.seek(0)
                msvcrt.locking(handle.fileno(), msvcrt.LK_UNLCK, 1)
        else:
            # pylint: disable-next=import-outside-toplevel,import-error
            import fcntl  # Unix-only; unresolvable when linting on Windows

            fcntl.flock(handle.fileno(), fcntl.LOCK_EX)
            try:
                yield
            finally:
                fcntl.flock(handle.fileno(), fcntl.LOCK_UN)


async def _container_id_async(container: str, docker: AsyncDockerClient) -> str:
    res = await docker.inspect_raw(ContainerName(container), field=InspectField.ID)
    return res.stdout.strip() if res.returncode == 0 else ""


async def reset_runner_async(runner: Runner, docker: AsyncDockerClient) -> int:
    if not await _container_id_async(runner.container, docker):
        return 0
    res = await docker.remove(
        (ContainerName(runner.container),),
        force=True,
        stdio_mode=StdioMode.INHERIT,
        check=False,
    )
    return res.returncode


def reset_runner(runner: Runner) -> int:
    return asyncio.run(reset_runner_async(runner, _make_docker_client()))


async def stop_runner_async(runner: Runner, docker: AsyncDockerClient) -> int:
    if not await _container_id_async(runner.container, docker):
        return 0
    res = await docker.stop(
        ContainerName(runner.container), stdio_mode=StdioMode.INHERIT, check=False
    )
    return res.returncode


def stop_runner(runner: Runner) -> int:
    return asyncio.run(stop_runner_async(runner, _make_docker_client()))


async def wipe_async(runner: Runner, docker: AsyncDockerClient) -> int:
    await reset_runner_async(runner, docker)
    out = await docker.volume_remove(
        tuple(VolumeName(v) for v in runner.volumes),
        force=True,
        stdio_mode=StdioMode.INHERIT,
        check=False,
    )
    return out.returncode


def wipe(runner: Runner) -> int:
    return asyncio.run(wipe_async(runner, _make_docker_client()))


async def job_end_async(runner: Runner, docker: AsyncDockerClient | None = None) -> int:
    """Remove everything this job left on the Docker daemon (soldr#4995)."""
    client = docker or _make_docker_client()
    result = await wipe_async(runner, client)
    await client.buildx_remove(
        BuilderName(BUILDER_NAME), force=True, stdio_mode=StdioMode.INHERIT, check=False
    )
    await client.image_remove(
        (ImageRef(IMAGE),), force=True, stdio_mode=StdioMode.INHERIT, check=False
    )
    return result


def job_end(runner: Runner, docker: AsyncDockerClient | None = None) -> int:
    return asyncio.run(job_end_async(runner, docker))


async def status_async(runner: Runner, docker: AsyncDockerClient) -> int:
    state_res = await docker.inspect_raw(
        ContainerName(runner.container), field=InspectField.STATE_STATUS
    )
    state = (
        state_res.stdout.strip()
        if state_res.returncode == 0 and state_res.stdout.strip()
        else "(absent)"
    )
    print(f"root: {runner.source_root}")
    print(f"{runner.container}  {state}")
    rows: list[VolumeRow] = []
    for name in runner.volumes:
        mountpoint = await docker.volume_inspect_field(
            VolumeName(name), VolumeInspectField.MOUNTPOINT
        )
        rows.append(VolumeRow(name, mountpoint or "(absent)"))
    width = max(len(row.name) for row in rows)
    for row in rows:
        print(f"{row.name:<{width}}  {row.mountpoint}")
    await report_shared_resources_async(docker)
    return 0


def ensure_image(repo_root: Path) -> str:
    return asyncio.run(ensure_image_async(repo_root, _make_docker_client()))


_DEFAULT_ENSURE_IMAGE = ensure_image


def ensure_runner(runner: Runner, image_id: str) -> None:
    asyncio.run(ensure_runner_async(runner, image_id, _make_docker_client()))


def status(runner: Runner) -> int:
    return asyncio.run(status_async(runner, _make_docker_client()))


async def report_shared_resources_async(docker: AsyncDockerClient) -> None:
    """Report the non-per-root resources, which this runner no longer uses."""
    present: list[str] = []
    if await _container_id_async(SHARED_CONTAINER, docker):
        present.append(f"container {SHARED_CONTAINER}")
    for name in SHARED_VOLUMES:
        if await docker.volume_inspect_field(VolumeName(name), VolumeInspectField.NAME):
            present.append(f"volume {name}")
    if not present:
        return
    print()
    print("machine-wide resources (NOT owned by this root's runner):")
    for item in present:
        print(f"  {item}")
    print("  Left over from before per-root isolation. A sibling checkout")
    print("  still on the old scripts may be using them — check before")
    print("  removing, then reclaim the disk.")


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
