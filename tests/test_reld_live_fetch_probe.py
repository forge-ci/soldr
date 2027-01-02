"""Offline tests for `ci/reld_live_fetch_probe.py` (soldr#3359)."""

from __future__ import annotations

import json
import sys
from collections.abc import AsyncIterator, Mapping
from pathlib import Path

import pytest

_CI = str(Path(__file__).resolve().parents[1] / "ci")
if _CI not in sys.path:
    sys.path.insert(0, _CI)  # pyright: ignore[reportSysPathMutation]
import reld_live_fetch_probe as probe  # noqa: E402
from _tools import (  # noqa: E402
    AsyncCommandOutcome,
    AsyncSoldrClient,
    AsyncSoldrOptions,
    CleanupState,
    OutputStream,
    PartialOutputStatus,
    PipeDrainState,
    SoldrCliRequest,
    StreamChunk,
    TerminationReason,
)


class _TimedOutStream:
    """An output stream that yields `chunks` and then reports a timeout.

    It records each lifecycle call, so the test can show the probe finished and exited it.
    """

    def __init__(self, chunks: list[StreamChunk]) -> None:
        self._chunks = chunks
        self.finished = False
        self.exited = False

    async def __aenter__(self) -> _TimedOutStream:
        return self

    async def __aexit__(self, *_exc: object) -> None:
        self.exited = True

    def __aiter__(self) -> AsyncIterator[StreamChunk]:
        return self._chunks_iter()

    async def _chunks_iter(self) -> AsyncIterator[StreamChunk]:
        for chunk in self._chunks:
            yield chunk

    async def finish(self) -> AsyncCommandOutcome:
        self.finished = True
        return AsyncCommandOutcome(
            reason=TerminationReason.TIMED_OUT,
            returncode=None,
            stdout=b"",
            stderr=b"",
            partial=PartialOutputStatus(
                stdout=PipeDrainState.COMPLETE,
                stderr=PipeDrainState.COMPLETE,
                cleanup=CleanupState.NOT_NEEDED,
            ),
            elapsed_secs=0.01,
        )


class _SpawnRecorder:
    """`ProbeClient` stand-in: the real manifest, one stream, and each request it saw."""

    def __init__(self, options: AsyncSoldrOptions, stream: _TimedOutStream) -> None:
        self.manifest = AsyncSoldrClient(options).manifest
        self._stream = stream
        self.requests: list[SoldrCliRequest] = []

    async def spawn_stream(
        self,
        request: SoldrCliRequest,
        *,
        cwd: Path | None = None,
        env: Mapping[str, str] | None = None,
    ) -> _TimedOutStream:
        self.requests.append(request)
        return self._stream


def _artifact(name: str, executable: str | None) -> str:
    return json.dumps(
        {
            "reason": "compiler-artifact",
            "target": {"name": name, "kind": ["bin"]},
            "executable": executable,
        }
    )


def test_linked_executable_follows_cargo_into_the_target_triple_dir() -> None:
    # soldr passes `--target <host>` on Windows, so Cargo writes the binary
    # under `target/<triple>/debug`, not `target/debug` (the soldr#3359
    # Windows failure: the probe guessed the wrong directory).
    exe = r"C:\p\target\x86_64-pc-windows-msvc\debug\reld-live-probe.exe"
    stdout = "\n".join(
        [
            "not json",
            _artifact("build-script-build", None),
            _artifact("reld-live-probe", exe),
            json.dumps({"reason": "build-finished", "success": True}),
        ]
    )
    assert probe.linked_executable(stdout) == Path(exe)


def test_linked_executable_is_none_without_an_executable_artifact() -> None:
    assert probe.linked_executable(_artifact("reld-live-probe", None)) is None
    assert probe.linked_executable("") is None


def test_reld_linked_outputs_reads_successful_records_on_any_separator(
    tmp_path: Path,
) -> None:
    log = tmp_path / "inv.jsonl"
    records = [
        {"status": "success", "output": r"C:\stage\.compile-1\reld_live_probe.exe"},
        {"status": "success", "output": "/tmp/stage/reld_live_probe-0123abcd"},
        {"status": "failure", "output": "/tmp/stage/other"},
        {"status": "success"},
    ]
    log.write_text("\n".join(json.dumps(r) for r in records), encoding="utf-8")
    assert probe.reld_linked_outputs(log) == [
        "reld_live_probe.exe",
        "reld_live_probe-0123abcd",
    ]
    assert probe.reld_linked_outputs(tmp_path / "missing.jsonl") == []


def test_run_probe_build_streams_stderr_and_dumps_diagnostics_on_timeout(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    invocation_log = tmp_path / "reld-invocations.jsonl"
    invocation_log.write_text('{"status":"pending"}\n', encoding="utf-8")

    stream = _TimedOutStream(
        [
            StreamChunk(
                stream=OutputStream.STDOUT,
                data=b'{"reason":"compiler-artifact"}\n',
            ),
            StreamChunk(
                stream=OutputStream.STDERR,
                data=b"reld: downloading archive...\n",
            ),
        ]
    )

    recorders: list[_SpawnRecorder] = []

    def make_client(options: AsyncSoldrOptions) -> _SpawnRecorder:
        recorder = _SpawnRecorder(options, stream)
        recorders.append(recorder)
        return recorder

    with pytest.raises(SystemExit, match="timed out after 600s"):
        probe.run_probe_build(
            tmp_path / "soldr",
            tmp_path,
            invocation_log,
            tmp_path,
            timeout=600,
            make_client=make_client,
        )

    assert len(recorders) == 1
    assert len(recorders[0].requests) == 1
    assert recorders[0].requests[0].deadline_secs == 600
    assert stream.finished
    assert stream.exited
    err = capsys.readouterr().err
    assert "build timed out after 600s" in err
    assert "compiler-artifact" in err
    assert "reld: downloading archive..." in err
    assert '"status":"pending"' in err
