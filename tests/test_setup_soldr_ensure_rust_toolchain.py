from __future__ import annotations

from pathlib import Path

from conftest import load_script_module

REPO_ROOT = Path(__file__).resolve().parents[1]
SCRIPT_PATH = (
    REPO_ROOT / ".github" / "actions" / "setup-soldr" / "ensure_rust_toolchain.py"
)


def _load_module():
    return load_script_module(SCRIPT_PATH, "ensure_rust_toolchain")


def test_rustup_init_url_uses_official_static_download() -> None:
    module = _load_module()

    assert (
        module.rustup_init_url(
            host_system=lambda: "Windows", host_machine=lambda: "AMD64"
        )
        == "https://static.rust-lang.org/rustup/dist/x86_64-pc-windows-msvc/rustup-init.exe"
    )


def test_main_bootstraps_rustup_when_missing_and_exports_rustup_toolchain(
    tmp_path: Path, monkeypatch
) -> None:
    module = _load_module()
    github_env = tmp_path / "github.env"
    github_output = tmp_path / "github.output"

    monkeypatch.setenv("CARGO_HOME", str(tmp_path / "cargo"))
    monkeypatch.setenv("RUSTUP_HOME", str(tmp_path / "rustup"))
    monkeypatch.setenv("SOLDR_CACHE_DIR", str(tmp_path / "soldr"))
    monkeypatch.setenv("SETUP_SOLDR_TOOLCHAIN_CHANNEL", "1.95.0")
    monkeypatch.setenv("SETUP_SOLDR_TOOLCHAIN_PROFILE", "minimal")
    monkeypatch.setenv("SETUP_SOLDR_TOOLCHAIN_COMPONENTS", '["rustfmt", "clippy"]')
    monkeypatch.setenv("SETUP_SOLDR_TOOLCHAIN_TARGETS", '["x86_64-unknown-linux-musl"]')
    monkeypatch.setenv("GITHUB_ENV", str(github_env))
    monkeypatch.setenv("GITHUB_OUTPUT", str(github_output))

    from soldr._async_process import (
        AsyncCommandOutcome,
        CleanupState,
        PartialOutputStatus,
        PipeDrainState,
        TerminationReason,
    )

    commands: list[list[str]] = []
    bootstrap_installed = {"value": False}

    def fake_which(name: str) -> str | None:
        if name == "rustup":
            return "C:/tools/rustup.exe" if bootstrap_installed["value"] else None
        return {
            "cargo": "C:/tools/cargo.exe",
            "rustc": "C:/tools/rustc.exe",
        }.get(name)

    def fake_download(_destination_dir: Path, /) -> Path:
        return Path("C:/tools/rustup-init.exe")

    tools = module.BootstrapTools(which=fake_which, download_rustup_init=fake_download)

    async def fake_transport(plan) -> AsyncCommandOutcome:
        cmd = list(plan.argv)
        commands.append(cmd)
        if cmd[0] == "C:/tools/rustup-init.exe":
            bootstrap_installed["value"] = True
        return AsyncCommandOutcome(
            reason=TerminationReason.COMPLETED,
            returncode=0,
            stdout=b"",
            stderr=b"",
            partial=PartialOutputStatus(
                stdout=PipeDrainState.COMPLETE,
                stderr=PipeDrainState.COMPLETE,
                cleanup=CleanupState.NOT_NEEDED,
            ),
            elapsed_secs=0.01,
        )

    client = module.AsyncBootstrapToolsClient(transport=fake_transport)
    module.main(client=client, tools=tools)

    assert commands == [
        [
            "C:/tools/rustup-init.exe",
            "-y",
            "--no-modify-path",
            "--default-toolchain",
            "none",
        ],
        ["C:/tools/rustup.exe", "set", "profile", "minimal"],
        [
            "C:/tools/rustup.exe",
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
        ],
        ["C:/tools/rustup.exe", "default", "1.95.0"],
        ["C:/tools/cargo.exe", "--version"],
        ["C:/tools/rustc.exe", "--version"],
    ]
    assert github_env.read_text(encoding="utf-8") == "RUSTUP_TOOLCHAIN=1.95.0\n"
    assert github_output.read_text(encoding="utf-8") == "toolchain=1.95.0\n"
