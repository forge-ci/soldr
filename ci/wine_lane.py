"""The `wine` lane: soldr's Windows-MSVC unit tests under Wine, in a container.

zackees/ci.yml#202 (non-native platform lanes) and #198 (ci-attestations),
soldr#3534 phase 3. It attests `rust/x86_64-pc-windows-msvc/unit`: the
library unit tests of the crates below, cross-built on this Linux host with
soldr (xwin), then executed by Wine inside `docker/wine-test` -- never on the
host (GATE-005; the container sees the tree read-only).

Scope is evidence-based: the pilot ran every workspace test binary under
Wine 10 and these crates passed in full. Crates with Wine API gaps
(directory ACLs, named pipes, junctions, a Windows toolchain inside the
prefix) are not claimed here; native Windows runners keep covering them,
and a release always runs them natively.
"""

# pyright: strict

from __future__ import annotations

import asyncio
import hashlib
import json
import subprocess
import sys
import tempfile
import time
import tomllib
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import cast

ROOT = Path(__file__).resolve().parent.parent
for _p in (ROOT / "src", ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))  # pyright: ignore[reportSysPathMutation]

# pylint: disable-next=wrong-import-position
from _tools import (  # noqa: E402 -- script-relative import precedes this
    AsyncDockerClient,
    AsyncDockerOptions,
    BindMount,
    ContainerPath,
    DockerBuildRequest,
    DockerNetworkMode,
    DockerRunRequest,
    ImageRef,
    StdioMode,
)

# pylint: disable-next=wrong-import-position
from crate_graph import (  # noqa: E402 -- script-relative import precedes this
    changed_paths,
    dependency_closure,
    parse_crate_path_member,
    workspace_crates,
)

TARGET = "x86_64-pc-windows-msvc"
CRATES = ("soldr-platform", "soldr-fetch", "soldr-nextest-wrapper")
IMAGE_DIR = ROOT / "docker" / "wine-test"
TEST_THREADS = "4"


# soldr#3704: skip only on proof. The lane's binaries are built from CRATES
# and their workspace path-dependency closure (normal, dev and build deps,
# every target table). A change set made only of files inside workspace
# crates OUTSIDE that closure cannot change them; any other path -- the root
# manifests, Cargo.lock, toolchain, this script, the image, an unknown crate,
# or an undeterminable diff -- runs the lane. The graph and the change set
# come from ci/crate_graph.py, shared with the tests lane (soldr#3731).
def skip_reason(root: Path, changed: list[str] | None) -> str | None:
    """A logged reason to skip, or None to run (the default)."""
    if not changed:
        return None
    try:
        crates = {c.name for c in workspace_crates(root)}
        closure = dependency_closure(root, CRATES)
    except (OSError, ValueError, tomllib.TOMLDecodeError):
        return None
    touched: set[str] = set()
    for path in changed:
        crate_name = parse_crate_path_member(path, crates)
        if crate_name is None:
            return None
        if crate_name in closure:
            return None
        touched.add(crate_name)
    return (
        f"wine lane: SKIPPED (soldr#3704) -- changes touch only {sorted(touched)}, "
        f"outside the dependency closure {sorted(closure)} of the tested crates"
    )


@dataclass(frozen=True)
class TestExe:
    crate: str
    path: Path


@dataclass(frozen=True)
class ExeResult:
    exe: TestExe
    returncode: int
    secs: float
    log: Path


def _run_to_file(argv: list[str], log: Path, err: Path | None = None) -> int:
    """Output goes to files, never a pipe (zackees/ci.yml PY-003). With
    `err`, stderr is kept apart so `log` holds only the tool's stdout."""
    with open(log, "wb") as out:
        if err is None:
            return subprocess.run(
                argv, cwd=ROOT, stdout=out, stderr=subprocess.STDOUT, check=False
            ).returncode
        with open(err, "wb") as errfh:
            return subprocess.run(
                argv, cwd=ROOT, stdout=out, stderr=errfh, check=False
            ).returncode


class _CargoMessageReason(Enum):
    COMPILER_ARTIFACT = "compiler-artifact"
    OTHER = "other"


def parse_cargo_message_reason(raw: object) -> _CargoMessageReason:
    if raw == "compiler-artifact":
        return _CargoMessageReason.COMPILER_ARTIFACT
    return _CargoMessageReason.OTHER


def build(out_dir: Path) -> list[TestExe]:
    messages = out_dir / "build.jsonl"
    # --lib --bins: soldr-nextest-wrapper's unit tests live in its binary.
    argv = [
        "soldr",
        "cargo",
        "test",
        "--no-run",
        "--lib",
        "--bins",
        "--target",
        TARGET,
        "--message-format=json",
    ]
    for crate in CRATES:
        argv += ["-p", crate]
    print(f"wine lane: building {', '.join(CRATES)} for {TARGET}", flush=True)
    errors = out_dir / "build.stderr"
    code = _run_to_file(argv, messages, errors)
    if code != 0:
        sys.stdout.write(errors.read_text(encoding="utf-8", errors="replace")[-8000:])
        raise SystemExit(f"wine lane: cross-build failed (exit {code})")
    exes: list[TestExe] = []
    for line in messages.read_text(encoding="utf-8", errors="replace").splitlines():
        if not line.startswith("{"):
            continue
        try:
            msg = json.loads(line)
        except ValueError:
            continue  # a non-message line; artifacts are checked for below
        if parse_cargo_message_reason(
            msg.get("reason")
        ) is not _CargoMessageReason.COMPILER_ARTIFACT or not msg.get("executable"):
            continue
        profile_obj: object = msg.get("profile")
        if not (
            isinstance(profile_obj, dict)
            and cast(dict[str, object], profile_obj).get("test")
        ):
            continue
        name = Path(msg.get("manifest_path", "")).parent.name
        if name in CRATES:
            exes.append(TestExe(name, Path(msg["executable"])))
    missing = sorted(set(CRATES) - {e.crate for e in exes})
    if missing:
        raise SystemExit(f"wine lane: no test executable for {', '.join(missing)}")
    return exes


def image_tag() -> str:
    digest = hashlib.sha256((IMAGE_DIR / "Dockerfile").read_bytes()).hexdigest()[:12]
    return f"soldr-wine-test:{digest}"


async def ensure_image_async(
    out_dir: Path, *, client: AsyncDockerClient | None = None
) -> str:
    docker = client or AsyncDockerClient(AsyncDockerOptions(cwd=ROOT))
    tag = image_tag()
    log = out_dir / "image.log"
    inspected = await docker.image_inspect(
        ImageRef(tag),
        stdout_path=log,
        stdio_mode=StdioMode.MERGE_STDERR,
        deadline_secs=60.0,
    )
    if inspected is None:
        print(f"wine lane: building image {tag}", flush=True)
        built = await docker.build(
            DockerBuildRequest(tag=ImageRef(tag), context_path=str(IMAGE_DIR)),
            deadline_secs=1800.0,
            stdout_path=log,
            stdio_mode=StdioMode.MERGE_STDERR,
            check=False,
        )
        if built.returncode != 0:
            sys.stdout.write(log.read_text(encoding="utf-8", errors="replace")[-8000:])
            raise SystemExit("wine lane: image build failed")
    return tag


def ensure_image(out_dir: Path) -> str:
    return asyncio.run(ensure_image_async(out_dir))


async def run_exe_async(
    tag: str,
    exe: TestExe,
    out_dir: Path,
    *,
    client: AsyncDockerClient | None = None,
) -> ExeResult:
    docker = client or AsyncDockerClient(AsyncDockerOptions(cwd=ROOT))
    log = out_dir / f"{exe.crate}.log"
    request = DockerRunRequest(
        image=ImageRef(tag),
        command=("wine", str(exe.path), f"--test-threads={TEST_THREADS}"),
        remove=True,
        network=DockerNetworkMode.NONE,
        bind_mounts=(
            BindMount(
                source=str(ROOT),
                target=ContainerPath(str(ROOT)),
                read_only=True,
            ),
        ),
        workdir=ContainerPath(str(ROOT)),
    )
    start = time.monotonic()
    res = await docker.run(
        request,
        deadline_secs=1800.0,
        stdout_path=log,
        stdio_mode=StdioMode.MERGE_STDERR,
        check=False,
    )
    return ExeResult(exe, res.returncode, time.monotonic() - start, log)


def run_exe(tag: str, exe: TestExe, out_dir: Path) -> ExeResult:
    return asyncio.run(run_exe_async(tag, exe, out_dir))


async def _run_lane_async(out_dir: Path, exes: list[TestExe]) -> int:
    docker = AsyncDockerClient(AsyncDockerOptions(cwd=ROOT))
    tag = await ensure_image_async(out_dir, client=docker)
    failed: list[ExeResult] = []
    for exe in exes:
        result = await run_exe_async(tag, exe, out_dir, client=docker)
        summary = next(
            (
                ln
                for ln in result.log.read_text(
                    encoding="utf-8", errors="replace"
                ).splitlines()
                if ln.startswith("test result:")
            ),
            "no libtest summary",
        )
        print(
            f"wine lane: {exe.crate}: exit {result.returncode} in {result.secs:.0f}s -- {summary}",
            flush=True,
        )
        if result.returncode != 0:
            failed.append(result)
    for result in failed:
        sys.stdout.write(f"\n===== {result.exe.crate} (wine) =====\n")
        sys.stdout.write(
            result.log.read_text(encoding="utf-8", errors="replace")[-12000:]
        )
    return 1 if failed else 0


def main() -> int:
    changed = changed_paths(ROOT)
    reason = skip_reason(ROOT, changed)
    if reason is not None:
        print(reason, flush=True)
        return 0
    print(
        f"wine lane: running ({'change set unknown' if changed is None else str(len(changed)) + ' changed path(s) reach the tested crates or root inputs'})",
        flush=True,
    )
    with tempfile.TemporaryDirectory(prefix="soldr-wine-lane-") as tmp:
        out_dir = Path(tmp)
        exes = build(out_dir)
        return asyncio.run(_run_lane_async(out_dir, exes))


if __name__ == "__main__":
    raise SystemExit(main())
