from __future__ import annotations

import asyncio
import importlib.util
from pathlib import Path

from conftest import fake_tool_transport

REPO_ROOT = Path(__file__).resolve().parents[1]
SCRIPT = REPO_ROOT / ".github" / "scripts" / "native_release_build.py"


def load_module():
    spec = importlib.util.spec_from_file_location("native_release_build", SCRIPT)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


MODULE = load_module()


async def _skip_restore(paths: tuple[object, ...], *, check: bool) -> None:
    """Stands in for `git restore`, which would rewrite this checkout's manifests."""
    del paths, check


def test_cargo_command_routes_through_pinned_soldr_rustup() -> None:
    driver = Path("release-tools") / "soldr"
    command = MODULE.cargo_command(driver, "build", "--release")
    assert command == [
        str(driver),
        "rustup",
        "run",
        "nightly-2026-11-13",
        "cargo",
        "build",
        "--release",
    ]


def test_release_build_environment_is_managed_and_reproducible() -> None:
    env = MODULE.release_build_environment(
        {"KEEP": "yes", "SOLDR_JOBS": "99", "RUSTC_WRAPPER": "stale-wrapper"},
        target="aarch64-unknown-linux-musl",
    )
    assert env["KEEP"] == "yes"
    assert env["SOLDR_RELEASE_CI"] == "1"
    assert env["CARGO_PROFILE_RELEASE_LTO"] == "thin"
    assert env["CARGO_PROFILE_RELEASE_CODEGEN_UNITS"] == "1"
    assert "CARGO_BUILD_JOBS" not in env
    assert "SOLDR_JOBS" not in env
    assert "RUSTC_WRAPPER" not in env
    # soldr#3038: ARM64 musl is ELF -- the post-link objcopy carve-out
    # handles it, so it must NOT get the macOS-only packed override.
    assert "CARGO_PROFILE_RELEASE_SPLIT_DEBUGINFO" not in env


def test_release_build_environment_keeps_packed_split_debuginfo_for_darwin() -> None:
    """soldr#3038: macOS keeps `split-debuginfo = "packed"` (dsymutil's
    `.dSYM` model has no duplication problem, unlike Linux's packed split
    which left std/C-dependency DWARF embedded in the shipped binary AND
    duplicated into the `.dwp`). This is injected here, per-target, because
    Cargo.toml profiles cannot themselves vary by target triple.
    """
    for target in ("x86_64-apple-darwin", "aarch64-apple-darwin"):
        env = MODULE.release_build_environment({}, target=target)
        assert env["CARGO_PROFILE_RELEASE_SPLIT_DEBUGINFO"] == "packed", target


def test_matrix_driver_is_exe_suffixed_on_windows(monkeypatch) -> None:
    monkeypatch.setenv("RUNNER_OS", "Windows")
    assert MODULE.matrix_driver().name == "soldr.exe"
    monkeypatch.setenv("RUNNER_OS", "Linux")
    assert MODULE.matrix_driver().name == "soldr"
    monkeypatch.delenv("RUNNER_OS", raising=False)
    assert MODULE.matrix_driver().name == "soldr"


def _record_matrix_build(monkeypatch, target: str, *, github_env: str | None):
    """Run `build_matrix_binary` with every subprocess captured."""
    commands: list[list[str]] = []

    async def capture_restore(paths, *, check):
        assert check is False
        commands.append(["git", "restore", *(path.value for path in paths)])

    def fake_run(command, env=None):  # `run` helper: check=True calls
        commands.append(list(command))

    fake_tool_transport(
        monkeypatch,
        "soldr",
        lambda plan: fake_run(list(plan.argv), plan.policy.base_env)
        if "clean" not in plan.argv
        else None,
    )

    if github_env is None:
        monkeypatch.delenv("GITHUB_ENV", raising=False)
    else:
        monkeypatch.setenv("GITHUB_ENV", github_env)
    asyncio.run(
        MODULE.build_matrix_binary(
            Path("target/release/soldr"), target, restore=capture_restore
        )
    )
    return commands


def test_matrix_build_uses_the_blessed_build_surface(monkeypatch) -> None:
    """Not `rustup run cargo build`: this lane drives `soldr build`.

    The distinction is why this path is extracted separately from
    `build_binary` rather than merged with it.
    """
    commands = _record_matrix_build(
        monkeypatch, "x86_64-pc-windows-msvc", github_env=None
    )
    build = [c for c in commands if "build" in c and "clean" not in c]
    assert len(build) == 1
    assert build[0][1:3] == ["build", "--release"]
    assert "--no-cache" not in build[0]
    assert "rustup" not in build[0]
    # `--locked` is deliberately absent here; adding it is a behavior change.
    assert "--locked" not in build[0]
    assert build[0][build[0].index("--features") + 1] == "tokio-console"


def test_matrix_build_injects_packed_split_debuginfo_for_darwin(monkeypatch) -> None:
    """soldr#3071: both apple-darwin triples now build through this lane
    (Linux cross, same as Windows) rather than the native `build_binary`
    path, so the macOS-only split-debuginfo override (soldr#3038) must move
    here with them instead of silently disappearing.
    """
    captured_envs: list[dict[str, str] | None] = []

    def fake_run(command, env=None):
        captured_envs.append(env)

    fake_tool_transport(
        monkeypatch,
        "soldr",
        lambda plan: fake_run(list(plan.argv), plan.policy.base_env)
        if "clean" not in plan.argv
        else None,
    )

    monkeypatch.delenv("CARGO_PROFILE_RELEASE_SPLIT_DEBUGINFO", raising=False)

    asyncio.run(
        MODULE.build_matrix_binary(
            Path("target/release/soldr"),
            "aarch64-apple-darwin",
            restore=_skip_restore,
        )
    )
    assert captured_envs[0] is not None
    assert captured_envs[0]["CARGO_PROFILE_RELEASE_SPLIT_DEBUGINFO"] == "packed"

    captured_envs.clear()
    asyncio.run(
        MODULE.build_matrix_binary(
            Path("target/release/soldr"),
            "x86_64-pc-windows-msvc",
            restore=_skip_restore,
        )
    )
    assert captured_envs[0] is not None
    assert "CARGO_PROFILE_RELEASE_SPLIT_DEBUGINFO" not in captured_envs[0]


def test_matrix_build_restores_manifests_before_building(monkeypatch) -> None:
    commands = _record_matrix_build(
        monkeypatch, "x86_64-unknown-linux-musl", github_env=None
    )
    assert commands[0][:2] == ["git", "restore"]
    assert "Cargo.lock" in commands[0]


def test_gnu_linux_runs_prepare_and_other_targets_do_not(monkeypatch) -> None:
    gnu = _record_matrix_build(
        monkeypatch, "x86_64-unknown-linux-gnu", github_env="/tmp/env"
    )
    assert any("prepare" in c for c in gnu)

    msvc = _record_matrix_build(
        monkeypatch, "x86_64-pc-windows-msvc", github_env="/tmp/env"
    )
    assert not any("prepare" in c for c in msvc)


def test_prepare_is_skipped_when_github_env_is_absent(monkeypatch) -> None:
    """Outside Actions there is no file to write; the build must still run."""
    commands = _record_matrix_build(
        monkeypatch, "x86_64-unknown-linux-gnu", github_env=None
    )
    assert not any("prepare" in c for c in commands)
    assert any("build" in c and "clean" not in c for c in commands)


def test_the_workflow_invokes_matrix_binary_and_keeps_the_profile_env() -> None:
    workflow = (
        Path(__file__).parents[1] / ".github" / "workflows" / "auto-release.yml"
    ).read_text(encoding="utf-8")
    assert "native_release_build.py matrix-binary" in workflow
    # The profile values are derived per-target by release_plan.py and consumed
    # from the enriched build matrix.
    assert "CARGO_PROFILE_RELEASE_LTO: ${{ matrix.release_lto }}" in workflow
    assert (
        "CARGO_PROFILE_RELEASE_CODEGEN_UNITS: ${{ matrix.release_codegen_units }}"
        in workflow
    )
    # The inline implementation must be gone, not merely bypassed.
    blessed_step = workflow.split("Build ARM64 musl")[0].split(
        "Build release binary (soldr-driven)"
    )[-1]
    assert 'case "$RUNNER_OS" in' not in blessed_step
    # Clear stale pre-select setup-soldr target vars (including CC/CXX wrappers
    # whose baked-in /imsvc paths point at setup-soldr's root) so `soldr build`
    # emits one consistent toolchain from the selected SOLDR_CACHE_DIR.
    assert (
        'unset "CC_${target_u}" "CXX_${target_u}" "AR_${target_u}" "RANLIB_${target_u}" "CFLAGS_${target_u}" "CXXFLAGS_${target_u}"'
        in blessed_step
    )


def test_release_matrix_build_uses_managed_cache(monkeypatch) -> None:
    commands = _record_matrix_build(
        monkeypatch, "x86_64-unknown-linux-gnu", github_env=None
    )
    build = [c for c in commands if "build" in c and "clean" not in c]
    assert build[0][1:3] == ["build", "--release"]
    assert "--no-cache" not in build[0]


def test_dev_build_is_cached_and_is_main_cis_driver_build(monkeypatch) -> None:
    commands: list[list[str]] = []
    fake_tool_transport(
        monkeypatch,
        "soldr",
        lambda plan: commands.append(list(plan.argv))
        if "clean" not in plan.argv
        else None,
    )

    monkeypatch.delenv("GITHUB_ENV", raising=False)
    asyncio.run(
        MODULE.build_dev_binary(
            Path("target/release/soldr"),
            "x86_64-unknown-linux-gnu",
            restore=_skip_restore,
        )
    )
    assert commands == [
        [
            "target/release/soldr",
            "cargo",
            "build",
            "--profile",
            "dev",
            "-p",
            "soldr-cli",
            "--bin",
            "soldr",
            "--target",
            "x86_64-unknown-linux-gnu",
        ]
    ]


def test_dev_build_command_is_the_main_ci_driver_command() -> None:
    """Drift guard: the cache is shared only while both commands are equal."""
    workflow = (REPO_ROOT / ".github/workflows/_build-and-test.yml").read_text()
    expected = "soldr " + " ".join(MODULE.HOST_CI_DRIVER_BUILD) + " --bin soldr \\"
    assert expected in workflow
