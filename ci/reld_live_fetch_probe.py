#!/usr/bin/env python3
"""Live, network-touching proof that `SOLDR_LINKER=reld` fetches and links
successfully on the *current* host (soldr#3276 §6/§ live-acceptance gap).

Unlike `.github/scripts/reld_dogfood_proof.py` (which proves the linker
*injection* is well-formed against this repo's own build), this script
proves the *end-to-end* story on a fresh host: a scratch crate, built with
`SOLDR_LINKER=reld` and no `SOLDR_RELD_BIN` override, actually downloads the
pinned `reld` release asset for this platform, links successfully, and the
resulting binary runs. It is deliberately platform-agnostic: reld supports
Linux (native ELF backend), Windows MSVC (bridges to lld-link), and macOS
(bridges to ld64.lld) per `crates/soldr-cli/src/linker.rs`.

Usage:
    uv run --no-project --python 3.13 python ci/reld_live_fetch_probe.py \
        --soldr-bin target/release/soldr[.exe]
"""

from __future__ import annotations

import argparse
import asyncio
import json
import os
import pathlib
import re
import subprocess
import sys
import tempfile
from collections.abc import AsyncIterator, Callable, Mapping
from enum import Enum
from pathlib import Path
from typing import NamedTuple, Protocol

# Use regular-file capture without an installed Python dependency.
_REPO_ROOT = Path(__file__).resolve().parents[1]
for _p in (_REPO_ROOT / "src", _REPO_ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))  # pyright: ignore[reportSysPathMutation]
from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncCommandOutcome,
    AsyncSoldrClient,
    AsyncSoldrError,
    AsyncSoldrErrorKind,
    AsyncSoldrManifest,
    AsyncSoldrOptions,
    OutputStream,
    SoldrCargoBuild,
    SoldrCargoRequest,
    SoldrCliRequest,
    StreamChunk,
    TerminationReason,
)

from soldr import _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import (  # noqa: E402  # pylint: disable=wrong-import-position
    EnvKey,
    EnvMap,
)
from soldr._process import (  # noqa: E402  # pylint: disable=wrong-import-position
    run_captured,
)


class _CliArgs(NamedTuple):
    soldr_bin: str


def parse_args() -> _CliArgs:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--soldr-bin", required=True, help="Path to a built soldr binary."
    )
    raw = parser.parse_args()
    return _CliArgs(soldr_bin=raw.soldr_bin)


def find_reld_under(home: pathlib.Path) -> list[pathlib.Path]:
    hits: list[pathlib.Path] = []
    for candidate_root in (home / ".soldr", home / ".soldr-dev"):
        if not candidate_root.is_dir():
            continue
        for path in candidate_root.rglob("reld*"):
            if path.is_file() and os.access(path, os.X_OK):
                hits.append(path)
    return hits


PROBE_CRATE_NAME = "reld-live-probe"


class _CargoMessageReason(Enum):
    COMPILER_ARTIFACT = "compiler-artifact"
    OTHER = "other"


class _ReldInvocationStatus(Enum):
    SUCCESS = "success"
    OTHER = "other"


def parse_cargo_artifact_executable(message: object) -> pathlib.Path | None:
    if not isinstance(message, dict):
        return None
    reason = (
        _CargoMessageReason.COMPILER_ARTIFACT
        if message.get("reason") == "compiler-artifact"
        else _CargoMessageReason.OTHER
    )
    if (
        reason is _CargoMessageReason.COMPILER_ARTIFACT
        and message.get("target", {}).get("name") == PROBE_CRATE_NAME
        and message.get("executable")
    ):
        return pathlib.Path(message["executable"])
    return None


def parse_reld_invocation_status(raw: object) -> _ReldInvocationStatus:
    if raw == "success":
        return _ReldInvocationStatus.SUCCESS
    return _ReldInvocationStatus.OTHER


def linked_executable(cargo_stdout: str) -> pathlib.Path | None:
    """The executable Cargo reports for the scratch crate, from its JSON messages.

    Cargo's output directory depends on whether `--target` was passed (soldr
    passes the host triple explicitly on Windows, so the binary lands under
    `target/<triple>/debug`), so the probe asks Cargo instead of guessing.
    """
    for line in cargo_stdout.splitlines():
        try:
            message = json.loads(line)
        except json.JSONDecodeError:
            continue
        executable = parse_cargo_artifact_executable(message)
        if executable is not None:
            return executable
    return None


def reld_linked_outputs(invocation_log: pathlib.Path) -> list[str]:
    """File names of outputs reld reports having linked successfully."""
    if not invocation_log.is_file():
        return []
    names: list[str] = []
    for line in invocation_log.read_text(encoding="utf-8").splitlines():
        record = json.loads(line)
        if parse_reld_invocation_status(
            record.get("status")
        ) is _ReldInvocationStatus.SUCCESS and isinstance(record.get("output"), str):
            # reld records the path as the linker saw it; split on either
            # separator so a Windows path parses on any host.
            names.append(re.split(r"[\\/]", record["output"])[-1])
    return names


def _decode_stream(data: bytes | str | None) -> str:
    if data is None:
        return ""
    if isinstance(data, bytes):
        return data.decode("utf-8", errors="replace")
    return data


async def _stream_probe_build(
    client: ProbeClient,
    req: SoldrCargoRequest,
    cmd: list[str],
    project: pathlib.Path,
    child_env: EnvMap,
    timeout: float,
) -> subprocess.CompletedProcess[str]:
    stream = await client.spawn_stream(req, cwd=project, env=_env.child_env(child_env))
    stdout_buf = bytearray()
    stderr_buf = bytearray()
    async with stream:
        async for chunk in stream:
            if chunk.stream is OutputStream.STDOUT:
                stdout_buf.extend(chunk.data)
            else:
                stderr_buf.extend(chunk.data)
                sys.stderr.write(chunk.data.decode("utf-8", errors="replace"))
                sys.stderr.flush()
        outcome = await stream.finish()
    if outcome.reason is TerminationReason.TIMED_OUT:
        raise subprocess.TimeoutExpired(
            cmd=cmd,
            timeout=timeout,
            output=bytes(stdout_buf),
            stderr=bytes(stderr_buf),
        )
    if outcome.reason is TerminationReason.SPAWN_FAILED:
        raise AsyncSoldrError(
            AsyncSoldrErrorKind.UNAVAILABLE
            if outcome.missing_executable
            else AsyncSoldrErrorKind.EXIT_ERROR,
            "cargo-build",
            outcome.spawn_error or "failed to spawn soldr",
        )
    return subprocess.CompletedProcess(
        args=cmd,
        returncode=outcome.returncode if outcome.returncode is not None else 1,
        stdout=bytes(stdout_buf).decode("utf-8", errors="replace"),
        stderr=bytes(stderr_buf).decode("utf-8", errors="replace"),
    )


class ProbeStream(Protocol):
    """The slice of `AsyncCommandStream` the probe uses: chunks, then one outcome."""

    async def __aenter__(self) -> ProbeStream: ...

    async def __aexit__(self, *exc: object) -> None: ...

    def __aiter__(self) -> AsyncIterator[StreamChunk]: ...

    async def finish(self) -> AsyncCommandOutcome: ...


class ProbeClient(Protocol):
    """The slice of `AsyncSoldrClient` the probe uses: its manifest and one streamed build."""

    @property
    def manifest(self) -> AsyncSoldrManifest: ...

    async def spawn_stream(
        self,
        request: SoldrCliRequest,
        *,
        cwd: Path | None = None,
        env: Mapping[str, str] | None = None,
    ) -> ProbeStream: ...


def run_probe_build(
    soldr_bin: pathlib.Path,
    project: pathlib.Path,
    invocation_log: pathlib.Path,
    home: pathlib.Path,
    *,
    timeout: float = 600,
    make_client: Callable[[AsyncSoldrOptions], ProbeClient] = AsyncSoldrClient,
) -> subprocess.CompletedProcess[str]:
    """Run the scratch `SOLDR_LINKER=reld` build with live stderr streaming.

    stderr is echoed live so CI logs receive real-time progress even before a
    timeout fires (soldr#5669 F2-09). stdout is captured so Cargo's JSON
    artifact messages remain parseable.
    """
    client = make_client(AsyncSoldrOptions(program=str(soldr_bin), cwd=project))
    req = SoldrCargoRequest(
        SoldrCargoBuild(message_format="json-render-diagnostics"),
        deadline_secs=timeout,
    )
    cmd = list(client.manifest.render(req).argv)
    # reld's own evidence that it performed the link: the route line on
    # stderr and a JSONL record per successful invocation.
    child_env = _env.child_env(
        values={
            EnvKey.SOLDR_LINKER: "reld",
            EnvKey.RELD_LOG_ENGINE: "1",
            EnvKey.RELD_INVOCATION_LOG: str(invocation_log),
        },
        remove=[EnvKey.SOLDR_RELD_BIN],
    )
    try:
        return asyncio.run(
            _stream_probe_build(client, req, cmd, project, child_env, timeout)
        )
    except subprocess.TimeoutExpired as exc:
        partial_stdout = _decode_stream(exc.output)
        partial_stderr = _decode_stream(exc.stderr)
        print(
            f"reld_live_fetch_probe: build timed out after {exc.timeout}s "
            f"(cmd={cmd!r})",
            file=sys.stderr,
            flush=True,
        )
        if partial_stdout:
            print(
                "reld_live_fetch_probe: partial stdout before timeout:\n"
                + partial_stdout,
                file=sys.stderr,
                flush=True,
            )
        if partial_stderr:
            print(
                "reld_live_fetch_probe: partial stderr before timeout:\n"
                + partial_stderr,
                file=sys.stderr,
                flush=True,
            )
        if invocation_log.is_file():
            log_text = invocation_log.read_text(encoding="utf-8", errors="replace")
            print(
                f"reld_live_fetch_probe: partial invocation log ({invocation_log}):\n"
                + log_text,
                file=sys.stderr,
                flush=True,
            )
        else:
            print(
                f"reld_live_fetch_probe: no invocation log written at {invocation_log}",
                file=sys.stderr,
                flush=True,
            )
        present = sorted(str(p) for p in find_reld_under(home))
        print(
            f"reld_live_fetch_probe: reld executables present under {home}: {present}",
            file=sys.stderr,
            flush=True,
        )
        raise SystemExit(
            "reld_live_fetch_probe: SOLDR_LINKER=reld build timed out after "
            f"{exc.timeout}s on this host."
        ) from exc


def main() -> int:
    args = parse_args()
    soldr_bin = pathlib.Path(args.soldr_bin).resolve()
    if not soldr_bin.is_file():
        raise SystemExit(f"reld_live_fetch_probe: soldr binary not found: {soldr_bin}")

    home = pathlib.Path.home()
    before = set(find_reld_under(home))

    # `ignore_cleanup_errors=True`: soldr's daemon can still hold an open
    # handle inside this directory on Windows when the `with` block exits,
    # which otherwise raises `PermissionError` during cleanup and masks
    # whatever real failure (or success) happened above it.
    with tempfile.TemporaryDirectory(
        prefix="soldr-reld-live-probe-", ignore_cleanup_errors=True
    ) as tmp:
        project = pathlib.Path(tmp) / "probe"
        project.mkdir()
        (project / "Cargo.toml").write_text(
            '[package]\nname = "reld-live-probe"\nversion = "0.1.0"\nedition = "2021"\n'
        )
        (project / "src").mkdir()
        (project / "src" / "main.rs").write_text(
            'fn main() { println!("soldr-reld-live-probe ok"); }\n'
        )
        # soldr refuses an unpinned PATH-rustc fallback (cache-contract
        # safety); pin the scratch crate to stable so the probe doesn't need
        # to know this repo's exact toolchain version.
        (project / "rust-toolchain.toml").write_text(
            '[toolchain]\nchannel = "stable"\n'
        )

        invocation_log = pathlib.Path(tmp) / "reld-invocations.jsonl"
        result = run_probe_build(
            soldr_bin,
            project,
            invocation_log,
            home,
            timeout=600,
        )
        # Always surface the build's captured stdout (stderr already streamed
        # live to sys.stderr): a returncode of 0 with a missing binary is just
        # as diagnosable as a nonzero returncode.
        if result.stdout:
            print(result.stdout, file=sys.stderr)
        if result.stderr:
            print(result.stderr, file=sys.stderr)
        if result.returncode != 0:
            raise SystemExit(
                "reld_live_fetch_probe: SOLDR_LINKER=reld build of a scratch crate "
                f"failed (exit {result.returncode}) on this host."
            )
        built_bin = linked_executable(result.stdout)
        if built_bin is None or not built_bin.is_file():
            raise SystemExit(
                "reld_live_fetch_probe: cargo reported no linked executable for "
                f"reld-live-probe (reported: {built_bin}; build exited "
                f"{result.returncode} with no reported error)"
            )
        linked = reld_linked_outputs(invocation_log)
        print(f"reld_live_fetch_probe: reld invocation records: {linked}")
        if not any(name.startswith("reld_live_probe") for name in linked):
            raise SystemExit(
                "reld_live_fetch_probe: reld recorded no successful link of "
                f"reld-live-probe in {invocation_log}; the binary was not linked by reld."
            )
        run_result = run_captured(
            [str(built_bin)], capture_output=True, text=True, timeout=30, check=False
        )
        if (
            run_result.returncode != 0
            or "soldr-reld-live-probe ok" not in run_result.stdout
        ):
            raise SystemExit(
                "reld_live_fetch_probe: the reld-linked scratch binary did not run "
                f"correctly: stdout={run_result.stdout!r} stderr={run_result.stderr!r}"
            )

    after = set(find_reld_under(home))
    fetched = after - before
    if not fetched and not before:
        raise SystemExit(
            "reld_live_fetch_probe: build succeeded but no reld executable was found "
            "under ~/.soldr or ~/.soldr-dev -- cannot confirm a live fetch happened "
            "rather than reusing a pre-seeded binary."
        )

    print(
        "reld_live_fetch_probe: OK -- SOLDR_LINKER=reld built and ran a scratch "
        f"crate on this host. reld executable(s) present: {sorted(str(p) for p in after)}"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
