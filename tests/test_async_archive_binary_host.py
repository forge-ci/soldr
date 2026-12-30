"""Unit, manifest validation, and async pipeline runtime tests for soldr#5721.

Covers:
1. Pure ``AsyncArchiveManifest`` golden argv rendering and validation
   (path/level/long-window/exclude/Windows-tar/elevate_tar safety).
2. Pure ``AsyncBinaryHostManifest`` golden argv rendering and validation
   (readelf/file/objcopy/strip/du and closed privileged ``sudo`` ops
   rejecting ``/``, top-level roots, relative paths, ``..``, and bad octal modes).
3. Real 2-stage async pipeline runtime tests (``execute_pipeline_async``):
   - Upstream AND downstream non-zero exit propagation.
   - Single monotonic deadline timeout reaping BOTH process groups (zero orphans).
   - Cooperative ``CancellationToken`` reaping BOTH process groups (zero orphans).
   - Multi-MiB streaming byte counter (``count_stdout_bytes_async``) with tiny
     ``OutputLimits`` proving constant-memory streaming without overflow.
   - Real ``tar | zstd``, ``zstd -d | zstd``, and ``zstd -d | tar`` roundtrips
     through ``AsyncArchiveClient`` when ``tar`` + ``zstd`` are installed.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import asyncio
import os
import shutil
import sys
import time
from pathlib import Path

import pytest

REPO_ROOT = Path(__file__).resolve().parents[1]
for _p in (REPO_ROOT / "src", REPO_ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))  # pyright: ignore[reportSysPathMutation]

from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncArchiveClient,
    AsyncArchiveError,
    AsyncArchiveErrorKind,
    AsyncArchiveManifest,
    AsyncBinaryHostClient,
    AsyncBinaryHostError,
    AsyncBinaryHostErrorKind,
    AsyncBinaryHostManifest,
    AsyncCommandOutcome,
    AsyncCommandPolicy,
    AsyncInvocationPlan,
    AsyncToolId,
    CancellationToken,
    CleanupState,
    DeviceNodePath,
    DiskUsageRequest,
    ExportSparseTarZstRequest,
    ExtractSparseTarZstRequest,
    ExtractTarRequest,
    ExtractTarZstStrategyRequest,
    FileMetadataRequest,
    ListTarMembersRequest,
    MeasureZstdBytesRequest,
    ObjcopyAddGnuDebuglinkRequest,
    ObjcopyOnlyKeepDebugRequest,
    ObjcopyToolPath,
    ObjcopyVersionRequest,
    OctalMode,
    OutputLimits,
    PackTarZstRequest,
    PartialOutputStatus,
    PipeDrainState,
    PipelineStage,
    ReadelfMode,
    ReadelfRequest,
    ReadelfToolPath,
    RecompressZstRequest,
    SafeAbsolutePath,
    StripBinaryRequest,
    StripMode,
    StripToolPath,
    SudoChmodDeviceRequest,
    SudoInstallDirRequest,
    SudoRmScratchTreeRequest,
    SudoRmTreeOneFsRequest,
    TarZstdExtractStrategy,
    TerminationReason,
    ZstdDecompressStdoutRequest,
    ZstdDecompressToFileRequest,
)

from soldr._async_pipeline import (  # noqa: E402  # pylint: disable=wrong-import-position
    count_stdout_bytes_async,
    execute_pipeline_async,
)


def _pid_alive(pid: int) -> bool:
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    return True


def _wait_pid_file(pid_file: Path, *, timeout_secs: float = 5.0) -> int:
    deadline = time.monotonic() + timeout_secs
    while time.monotonic() < deadline:
        if pid_file.is_file():
            text = pid_file.read_text(encoding="utf-8").strip()
            if text.isdigit():
                return int(text)
        time.sleep(0.02)
    raise AssertionError(f"timed out waiting for child pid file {pid_file}")


# --- Pure Archive Manifest Golden & Validation Tests ------------------------


def test_archive_manifest_golden_single_and_pipeline_plans() -> None:
    manifest = AsyncArchiveManifest()

    pack_plan = manifest.render_pipeline(
        PackTarZstRequest(
            stage_dir=Path("/work/stage"),
            output=Path("/work/out.tar.zst"),
            zstd_level=9,
        )
    )
    assert pack_plan.upstream.tool is AsyncToolId.TAR
    assert pack_plan.upstream.argv == ("tar", "-cf", "-", "-C", "/work/stage", ".")
    assert pack_plan.downstream.tool is AsyncToolId.ZSTD
    assert pack_plan.downstream.argv == (
        "zstd",
        "-9",
        "-T0",
        "-f",
        "-q",
        "-o",
        "/work/out.tar.zst",
    )

    recomp_plan = manifest.render_pipeline(
        RecompressZstRequest(
            archive=Path("/work/a.tar.zst"),
            output=Path("/work/a.tmp"),
            zstd_level=9,
            long_window_log=27,
        )
    )
    assert recomp_plan.upstream.argv == ("zstd", "-d", "-c", "/work/a.tar.zst")
    assert recomp_plan.downstream.argv == (
        "zstd",
        "-9",
        "--long=27",
        "-T0",
        "-f",
        "-q",
        "-o",
        "/work/a.tmp",
    )

    recomp_no_long = manifest.render_pipeline(
        RecompressZstRequest(
            archive=Path("/work/a.tar.zst"),
            output=Path("/work/a.tmp"),
            zstd_level=3,
            long_window_log=0,
        )
    )
    assert all(not arg.startswith("--long=") for arg in recomp_no_long.downstream.argv)

    export_plan = manifest.render_pipeline(
        ExportSparseTarZstRequest(
            source_dir=Path("/mnt/guest/storage"),
            output=Path("/mnt/guest/disk.tar.zst"),
            excludes=("*.iso", "./tmp"),
            zstd_level=3,
            elevate_tar=True,
        )
    )
    assert export_plan.upstream.tool is AsyncToolId.SUDO
    assert export_plan.upstream.argv == (
        "sudo",
        "tar",
        "--sparse",
        "--exclude=*.iso",
        "--exclude=./tmp",
        "-C",
        "/mnt/guest/storage",
        "-cf",
        "-",
        ".",
    )
    assert export_plan.downstream.argv == ("zstd", "-q", "-T0", "-3", "-c")
    assert export_plan.stdout_path == Path("/mnt/guest/disk.tar.zst")

    extract_sparse = manifest.render_pipeline(
        ExtractSparseTarZstRequest(
            archive=Path("/mnt/guest/disk.tar.zst"),
            dest_dir=Path("/mnt/guest/storage"),
        )
    )
    assert extract_sparse.upstream.argv == (
        "zstd",
        "-q",
        "-d",
        "-c",
        "/mnt/guest/disk.tar.zst",
    )
    assert extract_sparse.downstream.argv == (
        "tar",
        "--sparse",
        "-xf",
        "-",
        "-C",
        "/mnt/guest/storage",
    )

    win_extract = manifest.render_single(
        ExtractTarZstStrategyRequest(
            archive=Path("pkg.tar.zst"),
            dest=Path("dest"),
            strategy=TarZstdExtractStrategy.WINDOWS_SYSTEM_TAR,
            windows_system_tar=Path(r"C:\Windows\System32\tar.exe"),
        )
    )
    assert win_extract.argv == (
        r"C:\Windows\System32\tar.exe",
        "-xf",
        "pkg.tar.zst",
        "-C",
        "dest",
    )

    flag_zstd = manifest.render_single(
        ExtractTarZstStrategyRequest(
            archive=Path("pkg.tar.zst"),
            dest=Path("dest"),
            strategy=TarZstdExtractStrategy.TAR_FLAG_ZSTD,
        )
    )
    assert flag_zstd.argv == ("tar", "--zstd", "-xf", "pkg.tar.zst", "-C", "dest")

    unzstd_prog = manifest.render_single(
        ExtractTarZstStrategyRequest(
            archive=Path("pkg.tar.zst"),
            dest=Path("dest"),
            strategy=TarZstdExtractStrategy.TAR_USE_UNZSTD,
        )
    )
    assert unzstd_prog.argv == (
        "tar",
        "--use-compress-program=unzstd",
        "-xf",
        "pkg.tar.zst",
        "-C",
        "dest",
    )

    assert manifest.render_single(ExtractTarRequest(Path("a.tar"), Path("d"))).argv == (
        "tar",
        "-xf",
        "a.tar",
        "-C",
        "d",
    )
    assert manifest.render_single(ListTarMembersRequest(Path("a.tar.zst"))).argv == (
        "tar",
        "--list",
        "--file",
        "a.tar.zst",
    )
    assert manifest.render_single(
        ZstdDecompressToFileRequest(Path("a.zst"), Path("a.tar"))
    ).argv == ("zstd", "-d", "-f", "-q", "-o", "a.tar", "a.zst")
    assert manifest.render_single(ZstdDecompressStdoutRequest(Path("a.zst"))).argv == (
        "zstd",
        "-d",
        "-c",
        "a.zst",
    )
    assert manifest.render_single(
        MeasureZstdBytesRequest(Path("/mnt/data.img"), zstd_level=3)
    ).argv == ("zstd", "-q", "-T0", "-3", "-c", "/mnt/data.img")


@pytest.mark.parametrize("bad_level", [0, -1, 23, 99])
def test_archive_manifest_rejects_invalid_zstd_levels(bad_level: int) -> None:
    with pytest.raises(ValueError, match="zstd compression level"):
        PackTarZstRequest(Path("stage"), Path("out.tar.zst"), zstd_level=bad_level)


@pytest.mark.parametrize("bad_log", [-1, 5, 9, 32])
def test_archive_manifest_rejects_invalid_long_window_log(bad_log: int) -> None:
    with pytest.raises(ValueError, match="long_window_log"):
        RecompressZstRequest(
            Path("in.tar.zst"), Path("out.tar.zst"), long_window_log=bad_log
        )


def test_archive_manifest_rejects_flag_injection_and_unsafe_elevated_paths() -> None:
    with pytest.raises(ValueError, match="must not start with '-'"):
        ExtractTarRequest(Path("--checkpoint=1"), Path("dest"))
    with pytest.raises(ValueError, match="NUL or newline"):
        ListTarMembersRequest(Path("bad\npath.tar"))
    with pytest.raises(ValueError, match="Windows tar.exe"):
        ExtractTarZstStrategyRequest(
            Path("a.tar.zst"),
            Path("dest"),
            strategy=TarZstdExtractStrategy.WINDOWS_SYSTEM_TAR,
            windows_system_tar=Path("/usr/bin/bash"),
        )
    for unsafe_dir in (
        Path("/"),
        Path("/mnt"),
        Path("relative/dir"),
        Path("/mnt/a/../b"),
    ):
        with pytest.raises(ValueError):
            ExportSparseTarZstRequest(
                source_dir=unsafe_dir,
                output=Path("/tmp/out.tar.zst"),
                elevate_tar=True,
            )


# --- Pure Binary/Host Manifest Golden & Validation Tests --------------------


def test_binary_host_manifest_golden_renders() -> None:
    manifest = AsyncBinaryHostManifest()

    assert manifest.render(
        ReadelfRequest(ReadelfToolPath("readelf"), ReadelfMode.VERSIONS, Path("a.elf"))
    ).argv == ("readelf", "-V", "a.elf")
    assert manifest.render(
        ReadelfRequest(
            ReadelfToolPath("/usr/bin/llvm-readelf"),
            ReadelfMode.PROGRAM_HEADERS,
            Path("a.elf"),
        )
    ).argv == ("/usr/bin/llvm-readelf", "-l", "a.elf")
    assert manifest.render(
        ReadelfRequest(
            ReadelfToolPath("llvm-readelf"), ReadelfMode.DYNAMIC, Path("a.elf")
        )
    ).argv == ("llvm-readelf", "-d", "a.elf")

    assert manifest.render(FileMetadataRequest(Path("bin/soldr"))).argv == (
        "file",
        "bin/soldr",
    )
    assert manifest.render(
        ObjcopyVersionRequest(
            ObjcopyToolPath("/opt/rustlib/aarch64-apple-darwin/bin/rust-objcopy")
        )
    ).argv == ("/opt/rustlib/aarch64-apple-darwin/bin/rust-objcopy", "--version")
    assert manifest.render(
        ObjcopyOnlyKeepDebugRequest(
            ObjcopyToolPath("llvm-objcopy"), Path("soldr"), Path("soldr.debug")
        )
    ).argv == ("llvm-objcopy", "--only-keep-debug", "soldr", "soldr.debug")
    assert manifest.render(
        ObjcopyAddGnuDebuglinkRequest(
            ObjcopyToolPath("aarch64-conda-linux-gnu-objcopy"),
            Path("soldr"),
            Path("soldr.debug"),
        )
    ).argv == (
        "aarch64-conda-linux-gnu-objcopy",
        "--add-gnu-debuglink=soldr.debug",
        "soldr",
    )
    assert manifest.render(
        StripBinaryRequest(
            StripToolPath("llvm-strip"), StripMode.STRIP_DEBUG, Path("soldr")
        )
    ).argv == ("llvm-strip", "--strip-debug", "soldr")
    assert manifest.render(
        StripBinaryRequest(
            StripToolPath("strip"), StripMode.LOCAL_SYMBOLS, Path("soldr")
        )
    ).argv == ("strip", "-x", "soldr")
    assert manifest.render(DiskUsageRequest(Path("/opt"))).argv == ("du", "-sh", "/opt")
    assert manifest.render(
        SudoChmodDeviceRequest(DeviceNodePath("/dev/kvm"), OctalMode("0666"))
    ).argv == ("sudo", "chmod", "0666", "/dev/kvm")
    assert manifest.render(
        SudoInstallDirRequest(SafeAbsolutePath("/mnt/run-123"), uid=1000, gid=1000)
    ).argv == ("sudo", "install", "-d", "-o", "1000", "-g", "1000", "/mnt/run-123")
    assert manifest.render(
        SudoRmTreeOneFsRequest(SafeAbsolutePath("/usr/share/dotnet"))
    ).argv == ("sudo", "rm", "-rf", "--one-file-system", "--", "/usr/share/dotnet")
    assert manifest.render(
        SudoRmScratchTreeRequest(SafeAbsolutePath("/mnt/soldr-windows-guest-42"))
    ).argv == ("sudo", "rm", "-rf", "--", "/mnt/soldr-windows-guest-42")


@pytest.mark.parametrize(
    "bad_path",
    [
        "/",
        "/usr",
        "/opt",
        "/mnt",
        "/etc",
        "relative/path",
        "/mnt/soldr/../etc",
        "/mnt/bad\npath",
        "-rf",
    ],
)
def test_binary_host_manifest_rejects_unsafe_sudo_paths(bad_path: str) -> None:
    with pytest.raises(ValueError):
        SafeAbsolutePath(bad_path)


def test_binary_host_manifest_rejects_bad_tools_devices_and_modes() -> None:
    with pytest.raises(ValueError):
        ReadelfToolPath("/bin/sh")
    with pytest.raises(ValueError):
        ObjcopyToolPath("/bin/rm")
    with pytest.raises(ValueError):
        StripToolPath("/usr/bin/python3")
    with pytest.raises(ValueError):
        DeviceNodePath("/etc/passwd")
    with pytest.raises(ValueError):
        DeviceNodePath("/dev/")
    with pytest.raises(ValueError):
        DeviceNodePath("/dev/../etc/shadow")
    with pytest.raises(ValueError):
        OctalMode("0999")
    with pytest.raises(ValueError):
        OctalMode("+x")
    with pytest.raises(ValueError):
        SudoInstallDirRequest(SafeAbsolutePath("/mnt/run-1"), uid=-1, gid=0)


# --- Real Async Pipeline & Byte-Counter Runtime Tests -----------------------


def test_pipeline_propagates_upstream_and_downstream_nonzero_exits() -> None:
    async def _run() -> None:
        # Upstream fails with exit 7 while downstream succeeds.
        up_fail = await execute_pipeline_async(
            (
                sys.executable,
                "-c",
                "import sys; sys.stderr.write('up-boom\\n'); sys.exit(7)",
            ),
            (sys.executable, "-c", "import sys; sys.stdin.read(); sys.exit(0)"),
            policy=AsyncCommandPolicy(deadline_secs=10.0),
        )
        assert up_fail.reason is TerminationReason.COMPLETED
        assert up_fail.upstream_returncode == 7
        assert up_fail.downstream_returncode == 0
        assert up_fail.failed_stage is PipelineStage.UPSTREAM
        assert b"up-boom" in up_fail.upstream_stderr

        # Drain stdin before failing so the producer can flush successfully.
        # Otherwise Python may exit 120 on a broken pipe instead of zero.
        down_fail = await execute_pipeline_async(
            (sys.executable, "-c", "import sys; sys.stdout.write('hello\\n')"),
            (
                sys.executable,
                "-c",
                "import sys; sys.stdin.read(); sys.stderr.write('down-boom\\n'); sys.exit(9)",
            ),
            policy=AsyncCommandPolicy(deadline_secs=10.0),
        )
        assert down_fail.reason is TerminationReason.COMPLETED
        assert down_fail.upstream_returncode == 0
        assert down_fail.downstream_returncode == 9
        assert down_fail.failed_stage is PipelineStage.DOWNSTREAM
        assert b"down-boom" in down_fail.downstream_stderr

    asyncio.run(_run())


def test_pipeline_timeout_and_cancellation_reap_both_process_groups(
    tmp_path: Path,
) -> None:
    spawn_grandchild = (
        "import subprocess, sys, time, pathlib\n"
        "gc = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(60)'])\n"
        "pathlib.Path(sys.argv[1]).write_text(str(gc.pid), encoding='utf-8')\n"
        "time.sleep(60)\n"
    )

    async def _run_timeout() -> None:
        up_pid_file = tmp_path / "up_timeout.pid"
        down_pid_file = tmp_path / "down_timeout.pid"
        outcome = await execute_pipeline_async(
            (sys.executable, "-c", spawn_grandchild, str(up_pid_file)),
            (sys.executable, "-c", spawn_grandchild, str(down_pid_file)),
            policy=AsyncCommandPolicy(deadline_secs=0.6, cleanup_budget_secs=1.5),
        )
        assert outcome.reason is TerminationReason.TIMED_OUT
        assert outcome.upstream_partial.cleanup is CleanupState.TREE_VERIFIED
        assert outcome.downstream_partial.cleanup is CleanupState.TREE_VERIFIED
        for pid_file in (up_pid_file, down_pid_file):
            if pid_file.is_file():
                pid = int(pid_file.read_text(encoding="utf-8").strip())
                assert not _pid_alive(pid), f"orphaned grandchild pid {pid}"

    async def _run_cancel() -> None:
        up_pid_file = tmp_path / "up_cancel.pid"
        down_pid_file = tmp_path / "down_cancel.pid"
        token = CancellationToken()

        async def _trigger_cancel() -> None:
            up_pid = await asyncio.to_thread(_wait_pid_file, up_pid_file)
            down_pid = await asyncio.to_thread(_wait_pid_file, down_pid_file)
            assert _pid_alive(up_pid) and _pid_alive(down_pid)
            token.cancel()

        canceller = asyncio.create_task(_trigger_cancel())
        try:
            outcome = await execute_pipeline_async(
                (sys.executable, "-c", spawn_grandchild, str(up_pid_file)),
                (sys.executable, "-c", spawn_grandchild, str(down_pid_file)),
                policy=AsyncCommandPolicy(
                    deadline_secs=15.0,
                    cleanup_budget_secs=1.5,
                    cancellation=token,
                ),
            )
        finally:
            await canceller
        assert outcome.reason is TerminationReason.CANCELLED
        up_pid = int(up_pid_file.read_text(encoding="utf-8").strip())
        down_pid = int(down_pid_file.read_text(encoding="utf-8").strip())
        assert not _pid_alive(up_pid), f"orphaned upstream grandchild {up_pid}"
        assert not _pid_alive(down_pid), f"orphaned downstream grandchild {down_pid}"

    asyncio.run(_run_timeout())
    asyncio.run(_run_cancel())


def test_streaming_byte_counter_counts_multi_mib_without_unbounded_buffering() -> None:
    expected_bytes = 4 * 1024 * 1024
    producer = (
        "import sys\n"
        "chunk = b'A' * (64 * 1024)\n"
        "for _ in range(64):\n"
        "    sys.stdout.buffer.write(chunk)\n"
        "sys.stdout.buffer.flush()\n"
    )

    async def _run() -> None:
        # Deliberately tiny max_stdout_bytes (1 KiB) proves stdout is streamed
        # directly into the counter without accumulating in memory.
        outcome = await count_stdout_bytes_async(
            (sys.executable, "-c", producer),
            policy=AsyncCommandPolicy(
                deadline_secs=15.0,
                output_limits=OutputLimits(max_stdout_bytes=1024),
            ),
            chunk_bytes=64 * 1024,
        )
        assert outcome.reason is TerminationReason.COMPLETED
        assert outcome.returncode == 0
        assert outcome.stdout_bytes_counted == expected_bytes

    asyncio.run(_run())


@pytest.mark.skipif(
    shutil.which("tar") is None or shutil.which("zstd") is None,
    reason="tar and zstd are required for live archive pipeline roundtrip",
)
def test_async_archive_client_live_tar_zstd_roundtrips(tmp_path: Path) -> None:
    stage = tmp_path / "stage"
    stage.mkdir()
    payload = b"soldr-archive-payload-" * 4096
    (stage / "hello.bin").write_bytes(payload)

    packed = tmp_path / "packed.tar.zst"
    recomp = tmp_path / "recomp.tar.zst"
    extracted = tmp_path / "extracted"
    extracted.mkdir()
    sparse_out = tmp_path / "sparse.tar.zst"
    sparse_dest = tmp_path / "sparse_dest"
    sparse_dest.mkdir()

    async def _run() -> None:
        client = AsyncArchiveClient()
        await client.pack_tar_zst(stage, packed, zstd_level=3)
        assert packed.is_file() and packed.stat().st_size > 0

        await client.recompress_zst(packed, recomp, zstd_level=5, long_window_log=27)
        assert recomp.is_file() and recomp.stat().st_size > 0

        members = await client.list_tar_members(recomp)
        assert any("hello.bin" in m for m in members), members

        await client.unpack_tar_zst(recomp, extracted)
        assert (extracted / "hello.bin").read_bytes() == payload

        measured = await client.measure_zstd_compressed_bytes(stage / "hello.bin")
        assert measured is not None and 0 < measured < len(payload)

        await client.export_sparse_tar_zst(
            stage, sparse_out, excludes=("*.iso",), zstd_level=3, elevate_tar=False
        )
        assert sparse_out.is_file() and sparse_out.stat().st_size > 0
        await client.extract_sparse_tar_zst(sparse_out, sparse_dest)
        assert (sparse_dest / "hello.bin").read_bytes() == payload

        raw_tar = await client.decompress_zstd_bytes(packed)
        assert len(raw_tar) >= len(payload)

    asyncio.run(_run())


def test_async_binary_host_client_structured_errors_and_decoding() -> None:
    async def _run() -> None:
        async def _missing_transport(_plan: AsyncInvocationPlan) -> AsyncCommandOutcome:
            return AsyncCommandOutcome(
                reason=TerminationReason.SPAWN_FAILED,
                returncode=None,
                stdout=b"",
                stderr=b"",
                partial=PartialOutputStatus(
                    stdout=PipeDrainState.PARTIAL,
                    stderr=PipeDrainState.PARTIAL,
                    cleanup=CleanupState.NOT_NEEDED,
                ),
                elapsed_secs=0.01,
                missing_executable=True,
                spawn_error="not found",
            )

        client = AsyncBinaryHostClient(transport=_missing_transport)
        with pytest.raises(AsyncBinaryHostError) as exc_info:
            await client.file_metadata(Path("bin/soldr"))
        assert exc_info.value.kind is AsyncBinaryHostErrorKind.UNAVAILABLE

        async def _du_transport(_plan: AsyncInvocationPlan) -> AsyncCommandOutcome:
            return AsyncCommandOutcome(
                reason=TerminationReason.COMPLETED,
                returncode=0,
                stdout=b"12.3G\t/opt\n",
                stderr=b"",
                partial=PartialOutputStatus(
                    stdout=PipeDrainState.COMPLETE,
                    stderr=PipeDrainState.COMPLETE,
                    cleanup=CleanupState.NOT_NEEDED,
                ),
                elapsed_secs=0.01,
            )

        du_client = AsyncBinaryHostClient(transport=_du_transport)
        summary = await du_client.disk_usage_summary(Path("/opt"))
        assert summary.human_size == "12.3G"
        assert summary.returncode == 0

        async def _missing_archive_transport(
            _plan: AsyncInvocationPlan,
        ) -> AsyncCommandOutcome:
            return await _missing_transport(_plan)

        arch_client = AsyncArchiveClient(transport=_missing_archive_transport)
        with pytest.raises(AsyncArchiveError) as arch_exc:
            await arch_client.extract_tar(Path("a.tar"), Path("d"))
        assert arch_exc.value.kind is AsyncArchiveErrorKind.UNAVAILABLE

    asyncio.run(_run())
