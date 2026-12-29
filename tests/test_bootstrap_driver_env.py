"""RED/GREEN tests for `.github/scripts/bootstrap_driver_env.py` and `_build-and-test.yml` wiring (soldr#5798)."""

from __future__ import annotations

import json
import shlex
import subprocess
from pathlib import Path

from conftest import load_script_module

REPO_ROOT = Path(__file__).resolve().parents[1]
SCRIPT_PATH = REPO_ROOT / ".github" / "scripts" / "bootstrap_driver_env.py"
WORKFLOW_PATH = REPO_ROOT / ".github" / "workflows" / "_build-and-test.yml"


def _load_module():
    return load_script_module(SCRIPT_PATH, "bootstrap_driver_env")


def test_target_rustflags_env_key_uppercases_and_replaces_hyphens() -> None:
    mod = _load_module()
    assert (
        mod.target_rustflags_env_key("x86_64-unknown-linux-gnu")
        == "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS"
    )
    assert (
        mod.target_rustflags_env_key("aarch64-apple-darwin")
        == "CARGO_TARGET_AARCH64_APPLE_DARWIN_RUSTFLAGS"
    )


def test_coalesce_rustflags_preserves_order_and_deduplicates_pairs() -> None:
    mod = _load_module()
    existing = "-Lnative=/opt/lzma/lib -C link-arg=--sysroot=/sysroot"
    prepared = (
        "-C link-arg=--sysroot=/sysroot "
        "-C link-arg=-L/opt/libuuid/lib "
        "-C link-self-contained=no"
    )
    merged = mod.coalesce_rustflags(existing, prepared)
    assert merged == (
        "-Lnative=/opt/lzma/lib "
        "-C link-arg=--sysroot=/sysroot "
        "-C link-arg=-L/opt/libuuid/lib "
        "-C link-self-contained=no"
    )


def test_resolve_plan_extracts_only_target_rustflags_and_readable_mirror(
    tmp_path: Path,
) -> None:
    mod = _load_module()
    mirror = tmp_path / "forge-cargo-mirror.toml"
    mirror.write_text("[source.crates-io]\nreplace-with = 'forge'\n", encoding="utf-8")

    fake_env_json = json.dumps(
        {
            "env": {
                "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS": (
                    "-C link-arg=--sysroot=/sysroot "
                    "-C link-arg=-L/opt/libuuid/lib "
                    "-C link-self-contained=no"
                ),
                "CARGO_ENCODED_RUSTFLAGS": "MUST_NOT_LEAK",
                "CC": "/opt/conda/gcc",
                "SOLDR_GNU_LINUX_SYSROOT": "/sysroot",
            }
        }
    )

    def _fake_run(
        argv: list[str],
    ) -> subprocess.CompletedProcess[str]:
        assert argv == [
            "soldr",
            "env",
            "--target",
            "x86_64-unknown-linux-gnu",
            "--json",
        ]
        return subprocess.CompletedProcess(argv, 0, stdout=fake_env_json, stderr="")

    plan = mod.resolve_bootstrap_driver_plan(
        target="x86_64-unknown-linux-gnu",
        soldr_bin="soldr",
        existing_env={"FORGE_CARGO_MIRROR_CONFIG": str(mirror)},
        run_cmd=_fake_run,
    )

    assert plan.rustflags_key == "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS"
    assert plan.rustflags_value == (
        "-C link-arg=--sysroot=/sysroot "
        "-C link-arg=-L/opt/libuuid/lib "
        "-C link-self-contained=no"
    )
    assert plan.mirror_config == mirror
    shell_lines = mod.render_shell_exports(plan)
    assert (
        f"export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS={shlex.quote(plan.rustflags_value)}"
        in shell_lines
    )
    assert f"driver_extra_args+=(--config {shlex.quote(str(mirror))})" in shell_lines
    assert "MUST_NOT_LEAK" not in shell_lines
    assert "CC=" not in shell_lines
    assert "SOLDR_GNU_LINUX_SYSROOT" not in shell_lines


def test_resolve_plan_degrades_gracefully_when_soldr_env_fails_or_mirror_missing(
    tmp_path: Path,
) -> None:
    mod = _load_module()
    missing = tmp_path / "does-not-exist.toml"

    def _failing_run(argv: list[str]) -> subprocess.CompletedProcess[str]:
        return subprocess.CompletedProcess(argv, 1, stdout="", stderr="unsupported")

    plan = mod.resolve_bootstrap_driver_plan(
        target="x86_64-unknown-linux-gnu",
        soldr_bin="soldr",
        existing_env={"FORGE_CARGO_MIRROR_CONFIG": str(missing)},
        run_cmd=_failing_run,
    )

    assert plan.rustflags_value is None
    assert plan.mirror_config is None
    assert mod.render_shell_exports(plan) == ""


def test_build_and_test_workflow_wires_bootstrap_driver_env_before_driver_build() -> (
    None
):
    workflow = WORKFLOW_PATH.read_text(encoding="utf-8")
    marker = "- name: Build ci-test driver\n"
    start = workflow.index(marker)
    next_step = workflow.index("\n      - name:", start + len(marker))
    step_body = workflow[start:next_step]

    helper_pos = step_body.index(".github/scripts/bootstrap_driver_env.py")
    build_pos = step_body.index("soldr cargo build --profile dev -p soldr-cli")
    assert helper_pos < build_pos
    assert "--target ${{ inputs.target }}" in step_body
    assert 'SOLDR_CANONICAL: "off"' in step_body
    assert "driver_extra_args+=(--no-default-features)" in step_body
