"""Shared loader and input builders for the `ci_plan.py` tests."""

from __future__ import annotations

from collections.abc import Awaitable, Callable
from pathlib import Path

from conftest import load_script_module

REPO_ROOT = Path(__file__).resolve().parents[1]


SCRIPT = REPO_ROOT / ".github" / "scripts" / "ci_plan.py"


PLAN = load_script_module(SCRIPT, "ci_plan")


def _const_event_paths(
    paths: list[str] | None,
) -> Callable[[str, str], Awaitable[list[str] | None]]:
    async def fake(_event_name: str, _event_text: str) -> list[str] | None:
        return None if paths is None else list(paths)

    return fake


def _const_push_paths(paths: list[str] | None):
    # Return type is inferred: `PLAN` is a runtime-loaded `ModuleType`, so the
    # `PathsForPush` Protocol cannot be named statically from this file.
    async def fake(_event_text: str, *, diff_base_sha: str = "") -> list[str] | None:
        return None if paths is None else list(paths)

    return fake


def _inp(
    *,
    mode: str = "minimal",
    event: str = "pull_request",
    pr_action: str = "opened",
    ref: str = "refs/pull/1/merge",
    repo_private: bool = False,
    owner_verified: str = "",
    gate_skip_lint: bool = False,
    tests_verified: bool | None = None,
    docs_only: bool = False,
    rust_changed: bool = True,
    ui_changed: bool = True,
    cache_invalidation_expected: bool = False,
    pr_label: str = "",
    is_external_pr: bool = False,
    is_draft_pr: bool = False,
    pr_labels: tuple[str, ...] = (),
    target_scope: object | None = None,
):
    return PLAN.CiPlanInput(
        mode=PLAN.parse_ci_mode(mode),
        event=PLAN.parse_ci_event(event),
        pr_action=PLAN.parse_pr_action(pr_action),
        pr_label=pr_label,
        ref=ref,
        repo_private=repo_private,
        owner_verdict=PLAN.parse_attestation_verdict(owner_verified),
        tests_verified=(
            owner_verified == "true" if tests_verified is None else tests_verified
        ),
        gate_skip_lint=gate_skip_lint,
        docs_only=docs_only,
        rust_changed=rust_changed,
        ui_changed=ui_changed,
        cache_invalidation_expected=cache_invalidation_expected,
        is_external_pr=is_external_pr,
        is_draft_pr=is_draft_pr,
        pr_labels=pr_labels,
        target_scope=target_scope,
    )


def _assert_no_builds(plan) -> None:
    assert plan.run_lint_full_steps is plan.run_lint
    if plan.run_lint:
        assert plan.rust_lint_scope is PLAN.RustLintScope.FULL_CROSS
    assert not plan.run_build_linux_x64
    assert not plan.run_build_linux_x64_mq
    assert not plan.run_build_linux_x64_serial
    _assert_no_cross_or_smoke_jobs(plan)


def _assert_no_cross_or_smoke_jobs(plan) -> None:
    assert not plan.run_test_tier
    assert not plan.run_macos_recovery_replay
    assert not plan.run_full_e2e
    assert not plan.run_e2e_bootstrap
    assert not plan.run_linux_gnu_e2e
    assert not plan.run_linux_musl_e2e
    assert not plan.run_windows_msvc_e2e
    assert not plan.run_windows_gnu_e2e
    assert not plan.run_macos_e2e
    assert not plan.run_wheel_cross
    assert not plan.run_pep517_smoke
    assert not plan.run_smoke_gates
    assert plan.selector_domains == ""
