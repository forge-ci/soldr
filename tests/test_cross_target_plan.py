"""Exhaustive unit tests for `.github/scripts/cross_target_plan.py` (soldr#5418)."""

from __future__ import annotations

import ast
import sys
from pathlib import Path
from typing import Any

import pytest
from conftest import load_script_module

REPO_ROOT = Path(__file__).resolve().parents[1]
SCRIPT = REPO_ROOT / ".github" / "scripts" / "cross_target_plan.py"
PLAN: Any = load_script_module(SCRIPT, "cross_target_plan")

ALL_CANONICAL_TARGETS: tuple[str, ...] = (
    "x86_64-unknown-linux-gnu",
    "aarch64-unknown-linux-gnu",
    "x86_64-unknown-linux-musl",
    "aarch64-unknown-linux-musl",
    "x86_64-apple-darwin",
    "aarch64-apple-darwin",
    "x86_64-pc-windows-msvc",
    "aarch64-pc-windows-msvc",
    "x86_64-pc-windows-gnu",
)


def _plan(
    target: str,
    *,
    has_bootstrap_artifact: bool = True,
    forge_node_cache: bool = False,
    event: str = "pull_request",
) -> Any:
    return PLAN.compute_cross_target_plan(
        PLAN.CrossTargetInput(
            target_raw=target,
            has_bootstrap_artifact=has_bootstrap_artifact,
            forge_node_cache=forge_node_cache,
            event=PLAN.parse_event_kind(event),
        )
    )


def test_cook_allowlist_matches_exact_five_reviewed_targets() -> None:
    expected = {
        "aarch64-pc-windows-msvc",
        "x86_64-pc-windows-msvc",
        "x86_64-pc-windows-gnu",
        "x86_64-unknown-linux-gnu",
        "aarch64-unknown-linux-gnu",
    }
    assert PLAN.COOK_ALLOWLIST_TRIPLES == expected
    for target in ALL_CANONICAL_TARGETS:
        assert _plan(target).cook_enabled is (target in expected), target


@pytest.mark.parametrize("target", ALL_CANONICAL_TARGETS)
def test_target_family_flags_are_mutually_exclusive(target: str) -> None:
    plan = _plan(target)
    flags = [
        plan.is_windows_gnu,
        plan.is_windows_msvc,
        plan.is_linux_gnu,
        plan.is_linux_musl,
        plan.is_apple_darwin,
    ]
    assert sum(int(f) for f in flags) == 1, (target, flags)


def test_sdk_cache_restore_and_save_gates_respect_node_cache_and_event() -> None:
    # Node cache suppresses Actions SDK cache restore & save.
    for target in (
        "x86_64-pc-windows-msvc",
        "x86_64-apple-darwin",
        "aarch64-apple-darwin",
    ):
        node = _plan(target, forge_node_cache=True, event="push")
        assert not node.restore_xwin_cache
        assert not node.save_xwin_cache_eligible
        assert not node.restore_apple_sdk_x64
        assert not node.save_apple_sdk_x64_eligible
        assert not node.restore_apple_sdk_arm64
        assert not node.save_apple_sdk_arm64_eligible

    # PR restores SDK caches but never saves them; push restores and saves.
    pr_win = _plan(
        "x86_64-pc-windows-msvc", forge_node_cache=False, event="pull_request"
    )
    assert pr_win.restore_xwin_cache is True
    assert pr_win.save_xwin_cache_eligible is False

    push_win = _plan("x86_64-pc-windows-msvc", forge_node_cache=False, event="push")
    assert push_win.restore_xwin_cache is True
    assert push_win.save_xwin_cache_eligible is True

    push_mac_x64 = _plan("x86_64-apple-darwin", forge_node_cache=False, event="push")
    assert push_mac_x64.restore_apple_sdk_x64 is True
    assert push_mac_x64.save_apple_sdk_x64_eligible is True
    assert push_mac_x64.restore_apple_sdk_arm64 is False

    push_mac_arm = _plan("aarch64-apple-darwin", forge_node_cache=False, event="push")
    assert push_mac_arm.restore_apple_sdk_arm64 is True
    assert push_mac_arm.save_apple_sdk_arm64_eligible is True
    assert push_mac_arm.restore_apple_sdk_x64 is False


def test_bootstrap_and_target_specific_probes() -> None:
    # Without shared bootstrap artifact, darwin + windows-msvc build locally;
    # linux-gnu builds local gnu proof driver; musl does neither.
    mac_manual = _plan("x86_64-apple-darwin", has_bootstrap_artifact=False)
    assert mac_manual.need_local_bootstrap is True
    assert mac_manual.expose_bootstrap is True

    mac_shared = _plan("x86_64-apple-darwin", has_bootstrap_artifact=True)
    assert mac_shared.need_local_bootstrap is False
    assert mac_shared.expose_bootstrap is True

    gnu_manual = _plan("x86_64-unknown-linux-gnu", has_bootstrap_artifact=False)
    assert gnu_manual.build_local_gnu_proof_driver is True
    assert gnu_manual.run_glibc_container_smoke is True
    assert gnu_manual.expose_bootstrap is False

    gnu_arm = _plan("aarch64-unknown-linux-gnu", has_bootstrap_artifact=True)
    assert gnu_arm.build_local_gnu_proof_driver is False
    assert gnu_arm.run_glibc_container_smoke is False
    assert gnu_arm.expose_bootstrap is True

    win_x64 = _plan("x86_64-pc-windows-msvc")
    win_arm = _plan("aarch64-pc-windows-msvc")
    assert win_x64.run_windows_archive_roundtrip is True
    assert win_arm.run_windows_archive_roundtrip is False


def test_cli_writes_every_output(tmp_path: Path) -> None:
    out = tmp_path / "target_plan.out"
    rc = PLAN.main(
        [
            "--target",
            "x86_64-pc-windows-msvc",
            "--bootstrap-artifact",
            "soldr-ci-bootstrap-linux-gnu",
            "--forge-node-cache",
            "0",
            "--event-name",
            "push",
            "--github-output",
            str(out),
        ]
    )
    assert rc == 0
    kv = dict(
        line.split("=", 1) for line in out.read_text(encoding="utf-8").splitlines()
    )
    assert kv == {
        "is_windows_gnu": "false",
        "is_windows_msvc": "true",
        "is_linux_gnu": "false",
        "is_linux_musl": "false",
        "is_apple_darwin": "false",
        "restore_xwin_cache": "true",
        "save_xwin_cache_eligible": "true",
        "restore_apple_sdk_x64": "false",
        "restore_apple_sdk_arm64": "false",
        "save_apple_sdk_x64_eligible": "false",
        "save_apple_sdk_arm64_eligible": "false",
        "need_local_bootstrap": "false",
        "expose_bootstrap": "true",
        "cook_enabled": "true",
        "cook_save_profile": "cook",
        "build_local_gnu_proof_driver": "false",
        "run_glibc_container_smoke": "false",
        "run_windows_archive_roundtrip": "true",
    }


def test_cross_target_plan_is_stdlib_only() -> None:
    tree = ast.parse(SCRIPT.read_text(encoding="utf-8"))
    imported: set[str] = set()
    for node in ast.walk(tree):
        if isinstance(node, ast.Import):
            imported.update(alias.name.split(".")[0] for alias in node.names)
        elif isinstance(node, ast.ImportFrom) and node.module:
            imported.add(node.module.split(".")[0])
    non_stdlib = {
        name
        for name in imported
        if name not in {"__future__", "soldr", "_tools"}
        and name not in sys.stdlib_module_names
    }
    assert not non_stdlib, non_stdlib


def test_only_the_bootstrap_soldr_gets_the_cook_save_profile() -> None:
    target = "x86_64-pc-windows-msvc"
    assert _plan(target, has_bootstrap_artifact=True).cook_save_profile == "cook"
    assert _plan(target, has_bootstrap_artifact=False).cook_save_profile == ""
