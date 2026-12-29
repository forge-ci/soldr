"""Golden argv and async transport tests for setup-soldr and src/soldr manifests (soldr#5725)."""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import asyncio
import sys
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parent.parent
_SETUP_SOLDR = ROOT / ".github" / "actions" / "setup-soldr"
if str(_SETUP_SOLDR) not in sys.path:
    sys.path.insert(0, str(_SETUP_SOLDR))  # pyright: ignore[reportSysPathMutation]

from _bootstrap_manifest import (  # noqa: E402  # pylint: disable=wrong-import-position
    BootstrapManifest,
    BootstrapToolId,
    CargoVersionRequest,
    RustcVersionRequest,
    RustupDefaultRequest,
    RustupInitRequest,
    RustupSetProfileRequest,
    RustupToolchainInstallRequest,
    RustupWhichRequest,
    SoldrStatusRequest,
    SoldrVersionRequest,
    TarExtractRequest,
    TarZstdCreateRequest,
    TarZstdExtractRequest,
    TarZstdMode,
    ZstdDecompressRequest,
)

from soldr._async_process import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncCommandPolicy,
    AsyncStdinLease,
    TerminationReason,
    execute_async,
)
from soldr._soldr_client import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncSoldrClient,
    hold_build_lease_sync,
)
from soldr._soldr_manifest import (  # noqa: E402  # pylint: disable=wrong-import-position
    BundleBinBuildRequest,
    HoldBuildLeaseRequest,
    MaturinPep517Request,
    MaturinPep517Subcommand,
    SessionEndRequest,
    SessionStartRequest,
    SoldrInvocationPlan,
    SoldrManifest,
    StatusJsonRequest,
    VersionJsonRequest,
)


def test_bootstrap_manifest_golden_argv_for_every_request_variant() -> None:
    manifest = BootstrapManifest()

    p = manifest.render(SoldrVersionRequest(Path("/opt/with space/soldr")))
    assert p.tool is BootstrapToolId.SOLDR
    assert p.argv == ("/opt/with space/soldr", "version", "--json")

    p = manifest.render(SoldrStatusRequest())
    assert p.tool is BootstrapToolId.SOLDR
    assert p.argv == ("soldr", "status", "--json")

    p = manifest.render(
        TarZstdExtractRequest(
            archive=Path("/tmp/my archive.tar.zst"),
            out_dir=Path("/tmp/out dir"),
            mode=TarZstdMode.FLAG_ZSTD,
        )
    )
    assert p.tool is BootstrapToolId.TAR
    assert p.argv == (
        "tar",
        "--zstd",
        "-xf",
        "/tmp/my archive.tar.zst",
        "-C",
        "/tmp/out dir",
    )

    p = manifest.render(
        TarZstdExtractRequest(
            archive=Path("/tmp/a.tar.zst"),
            out_dir=Path("/tmp/out"),
            mode=TarZstdMode.UNZSTD_PROGRAM,
        )
    )
    assert p.argv == (
        "tar",
        "--use-compress-program=unzstd",
        "-xf",
        "/tmp/a.tar.zst",
        "-C",
        "/tmp/out",
    )

    p = manifest.render(
        TarZstdExtractRequest(
            archive=Path("/tmp/a.tar.zst"),
            out_dir=Path("/tmp/out"),
            mode=TarZstdMode.ZSTD_T0_PROGRAM,
        )
    )
    assert p.argv == (
        "tar",
        "--use-compress-program=zstd -T0",
        "-xf",
        "/tmp/a.tar.zst",
        "-C",
        "/tmp/out",
    )

    p = manifest.render(
        TarZstdCreateRequest(
            archive=Path("/tmp/save.tar.zst"),
            source_dir=Path("/tmp/cache root"),
        )
    )
    assert p.argv == (
        "tar",
        "--use-compress-program=zstd -T0",
        "-cf",
        "/tmp/save.tar.zst",
        "-C",
        "/tmp/cache root",
        ".",
    )

    p = manifest.render(
        ZstdDecompressRequest(
            source=Path("/tmp/a.tar.zst"),
            output=Path("/tmp/a.tar"),
        )
    )
    assert p.tool is BootstrapToolId.ZSTD
    assert p.argv == ("zstd", "-d", "-o", "/tmp/a.tar", "/tmp/a.tar.zst")

    p = manifest.render(
        TarExtractRequest(
            archive=Path("/tmp/a.tar"),
            out_dir=Path("/tmp/out"),
        )
    )
    assert p.argv == ("tar", "-xf", "/tmp/a.tar", "-C", "/tmp/out")

    p = manifest.render(RustupInitRequest(Path("/tmp/rustup-init")))
    assert p.tool is BootstrapToolId.RUSTUP_INIT
    assert p.argv == (
        "/tmp/rustup-init",
        "-y",
        "--no-modify-path",
        "--default-toolchain",
        "none",
    )

    p = manifest.render(RustupWhichRequest("/usr/bin/rustup", "cargo"))
    assert p.tool is BootstrapToolId.RUSTUP
    assert p.argv == ("/usr/bin/rustup", "which", "cargo")

    p = manifest.render(RustupSetProfileRequest("/usr/bin/rustup", "minimal"))
    assert p.argv == ("/usr/bin/rustup", "set", "profile", "minimal")

    p = manifest.render(
        RustupToolchainInstallRequest(
            rustup="/usr/bin/rustup",
            channel="1.95.0",
            profile="minimal",
            components=("rustfmt", "clippy"),
            targets=("x86_64-unknown-linux-musl",),
        )
    )
    assert p.argv == (
        "/usr/bin/rustup",
        "toolchain",
        "install",
        "1.95.0",
        "--profile",
        "minimal",
        "--component",
        "rustfmt",
        "--component",
        "clippy",
        "--target",
        "x86_64-unknown-linux-musl",
    )

    p = manifest.render(RustupDefaultRequest("/usr/bin/rustup", "1.95.0"))
    assert p.argv == ("/usr/bin/rustup", "default", "1.95.0")

    assert manifest.render(CargoVersionRequest("/opt/cargo")).argv == (
        "/opt/cargo",
        "--version",
    )
    assert manifest.render(RustcVersionRequest("/opt/rustc")).argv == (
        "/opt/rustc",
        "--version",
    )


def test_bootstrap_manifest_rejects_invalid_and_flag_injecting_arguments() -> None:
    manifest = BootstrapManifest()

    with pytest.raises(ValueError, match="start with '-'"):
        manifest.render(SoldrVersionRequest("--version"))
    with pytest.raises(ValueError, match="start with '-'"):
        manifest.render(TarExtractRequest(Path("-rf"), Path("/tmp/out")))
    with pytest.raises(ValueError, match="start with '-'"):
        manifest.render(
            TarZstdCreateRequest(
                Path("/tmp/a.tar.zst"), Path("/tmp"), member="--checkpoint=1"
            )
        )
    with pytest.raises(ValueError, match=r"\.\."):
        manifest.render(
            TarZstdCreateRequest(
                Path("/tmp/a.tar.zst"), Path("/tmp"), member="../escape"
            )
        )
    with pytest.raises(ValueError, match="start with '-'"):
        manifest.render(RustupWhichRequest("rustup", "--help"))
    with pytest.raises(ValueError, match="bare executable name"):
        manifest.render(RustupWhichRequest("rustup", "bin/cargo"))
    with pytest.raises(ValueError, match="start with '-'"):
        manifest.render(RustupSetProfileRequest("rustup", "-minimal"))
    with pytest.raises(ValueError, match="start with '-'"):
        manifest.render(
            RustupToolchainInstallRequest(
                rustup="rustup",
                channel="stable",
                profile="minimal",
                components=("--force",),
            )
        )
    with pytest.raises(ValueError, match="start with '-'"):
        manifest.render(RustupDefaultRequest("rustup", "--help"))
    with pytest.raises(ValueError, match="positive"):
        manifest.render(CargoVersionRequest(deadline_secs=0.0))
    with pytest.raises(ValueError, match="control characters"):
        manifest.render(RustcVersionRequest("rustc\x00evil"))


def test_soldr_manifest_golden_argv_for_every_request_variant() -> None:
    manifest = SoldrManifest()

    assert manifest.render(HoldBuildLeaseRequest()).argv == (
        "soldr",
        "gc",
        "hold-build-lease",
    )
    assert manifest.render(SessionStartRequest()).argv == (
        "soldr",
        "session-start",
        "--json",
    )
    assert manifest.render(SessionEndRequest("pep517-42")).argv == (
        "soldr",
        "session-end",
        "--id",
        "pep517-42",
        "--json",
    )
    assert manifest.render(VersionJsonRequest()).argv == (
        "soldr",
        "version",
        "--json",
    )
    assert manifest.render(StatusJsonRequest()).argv == (
        "soldr",
        "status",
        "--json",
    )

    dist_info = MaturinPep517Request.from_hook_args(
        "write-dist-info",
        [
            "--metadata-directory",
            "/tmp/meta dir",
            "--interpreter",
            "/usr/bin/python3",
            "--target",
            "aarch64-unknown-linux-gnu",
        ],
    )
    assert manifest.render(dist_info).argv == (
        "soldr",
        "maturin",
        "pep517",
        "write-dist-info",
        "--metadata-directory",
        "/tmp/meta dir",
        "--interpreter",
        "/usr/bin/python3",
        "--target",
        "aarch64-unknown-linux-gnu",
    )

    editable = MaturinPep517Request.from_hook_args(
        "build-wheel",
        [
            "--interpreter",
            "/usr/bin/python3",
            "--out",
            "/tmp/wheels",
            "--editable",
            "--profile",
            "dev",
        ],
    )
    assert manifest.render(editable).argv == (
        "soldr",
        "maturin",
        "pep517",
        "build-wheel",
        "--interpreter",
        "/usr/bin/python3",
        "--out",
        "/tmp/wheels",
        "--editable",
        "--profile",
        "dev",
    )

    sdist = MaturinPep517Request.from_hook_args(
        "write-sdist",
        ["--sdist-directory", "/tmp/sdist"],
    )
    assert manifest.render(sdist).argv == (
        "soldr",
        "maturin",
        "pep517",
        "write-sdist",
        "--sdist-directory",
        "/tmp/sdist",
    )

    bundle = BundleBinBuildRequest(
        bin_name="demo-cli",
        package="demo",
        features=("cli", "extra"),
        manifest_path=Path("/repo/with space/Cargo.toml"),
        profile_args=("--profile=release-lto",),
        target="x86_64-unknown-linux-musl",
        soldr="/opt/soldr",
    )
    assert manifest.render(bundle).argv == (
        "/opt/soldr",
        "build",
        "--bin",
        "demo-cli",
        "--message-format=json-render-diagnostics",
        "--package",
        "demo",
        "--features",
        "cli,extra",
        "--manifest-path",
        "/repo/with space/Cargo.toml",
        "--profile=release-lto",
        "--target",
        "x86_64-unknown-linux-musl",
    )


def test_soldr_manifest_rejects_invalid_and_flag_injecting_arguments() -> None:
    manifest = SoldrManifest()

    with pytest.raises(ValueError, match="start with '-'"):
        manifest.render(HoldBuildLeaseRequest(soldr="-bad"))
    with pytest.raises(ValueError, match="start with '-'"):
        manifest.render(SessionEndRequest("--force"))
    with pytest.raises(ValueError, match="unsupported maturin pep517 subcommand"):
        MaturinPep517Request.from_hook_args("arbitrary-subcommand", [])
    with pytest.raises(ValueError, match="unsupported maturin pep517 argument"):
        MaturinPep517Request.from_hook_args("build-wheel", ["--evil-flag"])
    with pytest.raises(ValueError, match="cannot specify both"):
        manifest.render(
            MaturinPep517Request(
                subcommand=MaturinPep517Subcommand.BUILD_WHEEL,
                release=True,
                profile="dev",
            )
        )
    with pytest.raises(ValueError, match="start with '-'"):
        manifest.render(BundleBinBuildRequest(bin_name="--all-targets"))
    with pytest.raises(ValueError, match="unsupported Cargo profile args"):
        manifest.render(
            BundleBinBuildRequest(
                bin_name="demo",
                profile_args=("--locked",),
            )
        )
    with pytest.raises(ValueError, match="start with '-'"):
        manifest.render(
            BundleBinBuildRequest(
                bin_name="demo",
                profile_args=("--profile", "--bad"),
            )
        )
    with pytest.raises(ValueError, match="start with '-'"):
        manifest.render(
            BundleBinBuildRequest(
                bin_name="demo",
                target="--release",
            )
        )


def test_hold_build_lease_sync_keeps_stdin_open_across_nested_asyncio_run(
    tmp_path: Path,
) -> None:
    """Real OS stdin-pipe lease survives a nested ``asyncio.run(...)`` inside the block."""
    exited_marker = tmp_path / "lease-exited.txt"
    lease_script = (
        "import pathlib, sys\n"
        "sys.stdout.write('ready\\n')\n"
        "sys.stdout.flush()\n"
        "sys.stdin.read()\n"
        f"pathlib.Path({str(exited_marker)!r}).write_text('closed', encoding='utf-8')\n"
    )

    async def spawn_fake_lease(plan: SoldrInvocationPlan) -> AsyncStdinLease:
        assert plan.argv == ("soldr", "gc", "hold-build-lease")
        return await AsyncStdinLease.spawn(
            [sys.executable, "-u", "-c", lease_script],
            policy=AsyncCommandPolicy(base_env=plan.policy.base_env),
        )

    client = AsyncSoldrClient(lease_transport=spawn_fake_lease)
    with hold_build_lease_sync({"SOLDR_CACHE_DIR": str(tmp_path)}, client=client):
        assert not exited_marker.exists()
        nested = asyncio.run(
            execute_async([sys.executable, "-c", "print('nested-ok')"])
        )
        assert nested.reason is TerminationReason.COMPLETED
        assert nested.returncode == 0
        assert nested.stdout.strip() == b"nested-ok"
        assert not exited_marker.exists()

    assert exited_marker.read_text(encoding="utf-8") == "closed"
