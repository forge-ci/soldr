"""Exhaustive unit tests for `.github/scripts/ci_plan.py` (soldr#5404)."""

from __future__ import annotations

import ast
import dataclasses
import json
import sys
from pathlib import Path

import pytest
from ci_plan_helpers import (
    PLAN,
    REPO_ROOT,
    SCRIPT,
    _const_event_paths,
    _inp,
)


@pytest.mark.parametrize("mode", ["minimal", "test", "full"])
@pytest.mark.parametrize(
    "event", ["pull_request", "push", "merge_group", "schedule", "workflow_dispatch"]
)
@pytest.mark.parametrize("owner_verified", ["", "true", "false"])
@pytest.mark.parametrize("gate_skip_lint", [False, True])
@pytest.mark.parametrize("docs_only", [False, True])
def test_run_lint_and_run_lint_docs_are_strictly_mutually_exclusive(
    mode: str,
    event: str,
    owner_verified: str,
    gate_skip_lint: bool,
    docs_only: bool,
) -> None:
    """Fixes the ci.yml:321 vs 334/362 drift where docs-only push could match both."""
    plan = PLAN.compute_ci_plan(
        _inp(
            mode=mode,
            event=event,
            ref="refs/heads/main" if event == "push" else "refs/pull/1/merge",
            owner_verified=owner_verified,
            gate_skip_lint=gate_skip_lint,
            docs_only=docs_only,
        )
    )
    # A queue receipt and a PR receipt have different mode constraints.
    pr_reuse = event == "pull_request" and mode != "full" and owner_verified == "true"
    queue_reuse = (
        event == "merge_group"
        and mode == "minimal"
        and (gate_skip_lint or owner_verified == "true")
    )
    assert plan.skip_lint is (pr_reuse or queue_reuse)
    assert sum((plan.run_lint, plan.run_lint_docs, plan.skip_lint)) == 1
    assert plan.run_lint_full_steps is plan.run_lint
    if plan.run_lint and event in {"pull_request", "push"}:
        assert plan.rust_lint_scope is PLAN.RustLintScope.FULL_CROSS
    if plan.run_lint and event == "merge_group":
        assert plan.rust_lint_scope is PLAN.RustLintScope.HOST_ONLY
    assert plan.run_build_linux_x64 == (
        plan.run_build_linux_x64_serial or plan.run_build_linux_x64_mq
    )
    assert not (plan.run_build_linux_x64_serial and plan.run_build_linux_x64_mq)
    expected_lint = (
        PLAN.ExpectedJobResult.NEVER
        if not plan.run_build_linux_x64_serial
        else (
            PLAN.ExpectedJobResult.SKIPPED
            if plan.skip_lint
            else PLAN.ExpectedJobResult.SUCCESS
        )
    )
    assert plan.expected_lint_result is expected_lint


def test_docs_only_push_to_main_runs_real_lint_never_lint_docs() -> None:
    plan = PLAN.compute_ci_plan(
        _inp(
            mode="test",
            event="push",
            ref="refs/heads/main",
            docs_only=True,
        )
    )
    assert plan.effective_docs_only is False
    assert plan.run_lint is True
    assert plan.run_lint_docs is False
    assert plan.run_lint_full_steps is True
    assert plan.run_build_linux_x64 is False
    assert plan.run_signed_lint is True


def test_docs_only_minimal_pr_runs_lint_docs_and_skips_linux_build() -> None:
    plan = PLAN.compute_ci_plan(
        _inp(mode="minimal", event="pull_request", docs_only=True)
    )
    assert plan.docs_only is True
    assert plan.effective_docs_only is True
    assert plan.run_lint_docs is True
    assert plan.run_lint is False
    assert plan.run_build_linux_x64 is False
    assert plan.run_build_linux_x64_serial is False
    assert plan.run_build_linux_x64_mq is False
    assert plan.expected_lint_result is PLAN.ExpectedJobResult.NEVER


def test_docs_only_unattested_owner_pr_or_full_mode_forces_real_lint_only() -> None:
    unattested = PLAN.compute_ci_plan(
        _inp(
            mode="minimal",
            event="pull_request",
            owner_verified="false",
            docs_only=True,
        )
    )
    assert unattested.owner_unattested is True
    assert unattested.effective_docs_only is False
    assert unattested.run_lint is True
    assert unattested.run_lint_docs is False
    assert unattested.run_lint_full_steps is True
    assert unattested.run_build_linux_x64 is False

    full_docs = PLAN.compute_ci_plan(
        _inp(mode="full", event="pull_request", owner_verified="true", docs_only=True)
    )
    assert full_docs.skip_lint is False
    assert full_docs.effective_docs_only is False
    assert full_docs.run_lint is True
    assert full_docs.run_lint_docs is False
    assert full_docs.run_build_linux_x64 is False


def test_attested_pr_and_queue_skip_lint_but_only_queue_builds() -> None:
    pr = PLAN.compute_ci_plan(
        _inp(mode="minimal", event="pull_request", owner_verified="true")
    )
    assert pr.skip_lint is True
    assert pr.run_lint is False
    assert pr.run_lint_docs is False
    assert pr.run_build_linux_x64 is False
    assert pr.run_build_linux_x64_serial is False
    assert pr.run_build_linux_x64_mq is False
    assert pr.expected_lint_result is PLAN.ExpectedJobResult.NEVER
    assert pr.skip_attested_lint is True

    mq = PLAN.compute_ci_plan(
        _inp(mode="minimal", event="merge_group", gate_skip_lint=True)
    )
    assert mq.skip_lint is True
    assert mq.run_lint is False
    assert mq.run_lint_docs is False
    assert mq.run_build_linux_x64 is True
    assert mq.run_build_linux_x64_serial is False
    assert mq.run_build_linux_x64_mq is True
    assert mq.expected_lint_result is PLAN.ExpectedJobResult.NEVER
    assert mq.skip_attested_lint is True


def test_unattested_queue_and_pr_run_host_and_cross_lint_respectively() -> None:
    mq = PLAN.compute_ci_plan(
        _inp(mode="minimal", event="merge_group", gate_skip_lint=False)
    )
    assert mq.run_lint is True
    assert mq.run_build_linux_x64 is True
    assert mq.run_build_linux_x64_mq is True
    assert mq.run_build_linux_x64_serial is False
    assert mq.expected_lint_result is PLAN.ExpectedJobResult.NEVER

    pr = PLAN.compute_ci_plan(_inp(mode="minimal", event="pull_request"))
    assert pr.run_lint is True
    assert pr.run_build_linux_x64 is False
    assert pr.run_build_linux_x64_serial is False
    assert pr.run_build_linux_x64_mq is False
    assert pr.expected_lint_result is PLAN.ExpectedJobResult.NEVER


def test_skip_attested_lint_gates_strictly_on_non_full_proven_pr_or_merge_group() -> (
    None
):
    # Unattested owner PR runs full hosted Lint (including Rust) before Linux x64.
    unattested_owner_pr = PLAN.compute_ci_plan(
        _inp(mode="minimal", event="pull_request", owner_verified="false")
    )
    assert unattested_owner_pr.skip_lint is False
    assert unattested_owner_pr.owner_unattested is True
    assert unattested_owner_pr.skip_attested_lint is True

    # External / fork PR (owner_verified="") runs py-static + guards only in Lint,
    # so ci-test must retain the full Rust lint DAG.
    external_pr = PLAN.compute_ci_plan(
        _inp(mode="minimal", event="pull_request", owner_verified="")
    )
    assert external_pr.skip_lint is False
    assert external_pr.owner_unattested is False
    assert external_pr.skip_attested_lint is False

    # A required hosted fallback owns lint even when queue trust rejects a receipt.
    unattested_mq = PLAN.compute_ci_plan(
        _inp(mode="minimal", event="merge_group", gate_skip_lint=False)
    )
    assert unattested_mq.run_lint and unattested_mq.run_lint_full_steps
    assert unattested_mq.skip_attested_lint is True

    # Main pushes retain full lint coverage without building Linux.
    for push_mode in ("minimal", "test"):
        main_push = PLAN.compute_ci_plan(
            _inp(
                mode=push_mode,
                event="push",
                ref="refs/heads/main",
                owner_verified="",
            )
        )
        assert main_push.run_lint is True
        assert main_push.run_lint_full_steps is True
        assert main_push.run_build_linux_x64_serial is False
        assert main_push.skip_attested_lint is True

    # Full mode (ci-full), push in full mode, schedule, dispatch, and closed PRs never skip lint.
    for case in (
        _inp(mode="full", event="pull_request", owner_verified="true"),
        _inp(mode="full", event="pull_request", owner_verified="false"),
        _inp(mode="full", event="merge_group", gate_skip_lint=True),
        _inp(mode="full", event="push", ref="refs/heads/main", owner_verified="true"),
        _inp(mode="full", event="schedule", ref="refs/heads/main"),
        _inp(mode="full", event="workflow_dispatch", ref="refs/heads/main"),
        _inp(
            mode="minimal",
            event="pull_request",
            pr_action="closed",
            owner_verified="true",
        ),
    ):
        assert PLAN.compute_ci_plan(case).skip_attested_lint is False, case


def test_closed_pr_disables_all_work_lanes() -> None:
    closed = PLAN.compute_ci_plan(
        _inp(mode="minimal", event="pull_request", pr_action="closed")
    )
    assert closed.run_lint is False
    assert closed.run_lint_docs is False
    assert closed.run_build_linux_x64 is False
    assert closed.run_signed_lint is False
    assert closed.run_full_e2e is False
    assert closed.run_test_tier is False


def test_signed_lint_requires_public_main_push() -> None:
    assert (
        PLAN.compute_ci_plan(
            _inp(mode="test", event="push", ref="refs/heads/main", repo_private=False)
        ).run_signed_lint
        is True
    )
    assert (
        PLAN.compute_ci_plan(
            _inp(mode="test", event="push", ref="refs/heads/main", repo_private=True)
        ).run_signed_lint
        is False
    )
    assert (
        PLAN.compute_ci_plan(
            _inp(mode="test", event="push", ref="refs/heads/other", repo_private=False)
        ).run_signed_lint
        is False
    )


def test_cli_writes_all_expected_outputs(tmp_path: Path) -> None:
    out = tmp_path / "ci_plan.out"
    event = tmp_path / "event.json"
    base_sha = "a" * 40
    head_sha = "b" * 40
    event.write_text(
        json.dumps(
            {
                "action": "synchronize",
                "pull_request": {
                    "base": {"sha": base_sha},
                    "head": {"sha": head_sha},
                },
            }
        ),
        encoding="utf-8",
    )
    rc = PLAN.main(
        [
            "--mode",
            "minimal",
            "--tests-verified",
            "true",
            "--owner-verified",
            "true",
            "--gate-skip-lint",
            "false",
            "--repo-private",
            "false",
            "--docs-only",
            "false",
            "--event-name",
            "pull_request",
            "--event-path",
            str(event),
            "--ref",
            "refs/pull/7/merge",
            "--github-output",
            str(out),
        ]
    )
    assert rc == 0
    kv = dict(
        line.split("=", 1) for line in out.read_text(encoding="utf-8").splitlines()
    )
    assert set(kv) == {"plan"}
    assert json.loads(kv["plan"]) == {
        "reasons": {
            "gate": "",
            "lint": "verified-writer-proof",
            "python": "deferred-to-merge-queue",
            "linux_queue": "event-policy",
        },
        "draft_skip": False,
        "docs_only": False,
        "skip_lint": True,
        "skip_python_tests": True,
        "skip_sdist": True,
        "skip_python_job": True,
        "owner_unattested": False,
        "effective_docs_only": False,
        "rust_changed": True,
        "ui_changed": True,
        "cache_invalidation_expected": False,
        "run_lint": False,
        "run_lint_docs": False,
        "run_lint_full_steps": False,
        "allow_lint_pool": False,
        "run_lint_lease": False,
        "run_pr_attest": False,
        "run_build_linux_x64": False,
        "run_build_linux_x64_serial": False,
        "run_build_linux_x64_mq": False,
        "expected_lint_result": "never",
        "skip_attested_lint": True,
        "headless_ci_test": False,
        "run_signed_lint": False,
        "run_signed_reused_lint": False,
        "run_full_e2e": False,
        "run_test_tier": False,
        "run_e2e_bootstrap": False,
        "run_linux_gnu_e2e": False,
        "run_linux_musl_e2e": False,
        "run_windows_msvc_e2e": False,
        "run_windows_gnu_e2e": False,
        "run_macos_e2e": False,
        "run_wheel_cross": False,
        "run_pep517_smoke": False,
        "run_smoke_gates": False,
        "selector_domains": "",
        "run_macos_recovery_replay": False,
        "run_queue_cache_janitor": False,
        "diff_base_sha": base_sha,
        "signed_main_lint": False,
        "rust_lint_scope": "full_cross",
        "is_pull_request": True,
        "expected_head_sha": head_sha,
        "trusted_script_ref": base_sha,
    }


@pytest.mark.parametrize("event", ["pull_request", "merge_group"])
@pytest.mark.parametrize("mode", ["minimal", "test"])
def test_headless_ci_test_enabled_only_on_non_full_non_ui_pr_or_merge_group(
    event: str, mode: str
) -> None:
    headless = PLAN.compute_ci_plan(
        _inp(mode=mode, event=event, rust_changed=True, ui_changed=False)
    )
    assert headless.ui_changed is False
    assert headless.headless_ci_test is True

    with_ui = PLAN.compute_ci_plan(
        _inp(mode=mode, event=event, rust_changed=True, ui_changed=True)
    )
    assert with_ui.ui_changed is True
    assert with_ui.headless_ci_test is False


def test_headless_ci_test_never_enabled_on_full_push_schedule_dispatch_or_closed() -> (
    None
):
    for case in (
        _inp(mode="full", event="pull_request", ui_changed=False),
        _inp(mode="full", event="merge_group", ui_changed=False),
        _inp(mode="test", event="push", ref="refs/heads/main", ui_changed=False),
        _inp(mode="full", event="schedule", ref="refs/heads/main", ui_changed=False),
        _inp(
            mode="full",
            event="workflow_dispatch",
            ref="refs/heads/main",
            ui_changed=False,
        ),
        _inp(
            mode="minimal",
            event="pull_request",
            pr_action="closed",
            ui_changed=False,
        ),
    ):
        assert PLAN.compute_ci_plan(case).headless_ci_test is False, case


@pytest.mark.parametrize("event", ["pull_request", "merge_group"])
def test_non_rust_minimal_pr_and_queue_keep_lint_but_only_queue_builds(
    event: str,
) -> None:
    plan = PLAN.compute_ci_plan(
        _inp(mode="minimal", event=event, docs_only=False, rust_changed=False)
    )
    assert plan.rust_changed is False
    assert plan.effective_docs_only is False
    assert plan.run_lint is True
    assert plan.run_lint_docs is False
    assert plan.run_build_linux_x64 is (event == "merge_group")


def test_docs_only_merge_group_runs_lint_docs_and_builds_linux() -> None:
    plan = PLAN.compute_ci_plan(
        _inp(mode="minimal", event="merge_group", docs_only=True, rust_changed=False)
    )
    assert plan.effective_docs_only is True
    assert plan.rust_changed is False
    assert plan.run_lint_docs is True
    assert plan.run_lint is False
    assert plan.run_build_linux_x64 is True


@pytest.mark.parametrize(
    ("event", "mode"),
    [
        ("push", "test"),
        ("schedule", "full"),
        ("workflow_dispatch", "full"),
        ("pull_request", "full"),
        ("merge_group", "full"),
        ("pull_request", "test"),
    ],
)
def test_linux_builds_run_for_queue_schedule_and_release(event: str, mode: str) -> None:
    plan = PLAN.compute_ci_plan(
        _inp(
            mode=mode,
            event=event,
            ref="refs/heads/main" if event == "push" else "refs/pull/1/merge",
            docs_only=True,
            rust_changed=False,
        )
    )
    assert plan.run_build_linux_x64 is (
        event in {"merge_group", "schedule", "workflow_dispatch"}
    )


def test_cli_auto_detects_merge_group_non_rust_and_fails_closed_on_unreadable_diff(
    tmp_path: Path,
) -> None:
    event = tmp_path / "event.json"
    event.write_text(
        json.dumps({"merge_group": {"base_sha": "a" * 40, "head_sha": "b" * 40}}),
        encoding="utf-8",
    )

    out_skip = tmp_path / "skip.out"
    deps = dataclasses.replace(
        PLAN.DEFAULT_CI_PLAN_DEPS,
        event_paths=_const_event_paths(
            [".claude/skills/foo/SKILL.md", "tests/test_foo.py"]
        ),
    )
    rc = PLAN.main(
        [
            "--mode",
            "minimal",
            "--event-name",
            "merge_group",
            "--event-path",
            str(event),
            "--github-output",
            str(out_skip),
        ],
        deps,
    )
    assert rc == 0
    kv_skip = dict(
        line.split("=", 1) for line in out_skip.read_text(encoding="utf-8").splitlines()
    )
    plan_skip = json.loads(kv_skip["plan"])
    assert plan_skip["rust_changed"] is False
    assert plan_skip["run_build_linux_x64"] is True
    assert plan_skip["run_lint"] is True

    # Unknown changes are treated as Rust changes. The queue builds either way.
    out_closed = tmp_path / "closed.out"
    deps = dataclasses.replace(
        PLAN.DEFAULT_CI_PLAN_DEPS, event_paths=_const_event_paths(None)
    )
    rc = PLAN.main(
        [
            "--mode",
            "minimal",
            "--event-name",
            "merge_group",
            "--event-path",
            str(event),
            "--github-output",
            str(out_closed),
        ],
        deps,
    )
    assert rc == 0
    kv_closed = dict(
        line.split("=", 1)
        for line in out_closed.read_text(encoding="utf-8").splitlines()
    )
    plan_closed = json.loads(kv_closed["plan"])
    assert plan_closed["rust_changed"] is True
    assert plan_closed["run_build_linux_x64"] is True


@pytest.mark.parametrize(
    ("event", "action", "label", "expected"),
    [
        ("pull_request", "labeled", "macos-replay", False),
        ("pull_request", "labeled", "ci-full", False),
        ("pull_request", "synchronize", "macos-replay", False),
        ("push", "labeled", "macos-replay", False),
    ],
)
def test_macos_recovery_replay_flag(
    event: str, action: str, label: str, expected: bool
) -> None:
    plan = PLAN.compute_ci_plan(_inp(event=event, pr_action=action, pr_label=label))
    assert plan.run_macos_recovery_replay is expected


@pytest.mark.parametrize(
    (
        "ci_mode_res",
        "path_res",
        "lint_res",
        "run_build",
        "expected_lint",
        "cancelled",
        "allow",
    ),
    [
        ("success", "success", "success", "true", "success", False, "true"),
        ("success", "success", "skipped", "true", "skipped", False, "true"),
        ("success", "success", "failure", "true", "success", False, "false"),
        ("success", "success", "skipped", "true", "success", False, "false"),
        ("success", "failure", "success", "true", "success", False, "false"),
        ("success", "success", "success", "false", "success", False, "false"),
        ("failure", "success", "success", "true", "success", False, "false"),
        ("success", "success", "success", "true", "success", True, "false"),
        ("success", "success", "success", "true", "never", False, "false"),
        ("success", "success", "success", "true", "", False, "false"),
    ],
)
def test_build_linux_gate_evaluation(
    ci_mode_res: str,
    path_res: str,
    lint_res: str,
    run_build: str,
    expected_lint: str,
    cancelled: bool,
    allow: str,
) -> None:
    needs = PLAN.parse_needs_json(
        json.dumps(
            {
                "ci-mode": {
                    "result": ci_mode_res,
                    "outputs": {
                        "run_build_linux_x64": run_build,
                        "expected_lint_result": expected_lint,
                    },
                },
                "path-selection": {"result": path_res},
                "lint": {"result": lint_res},
            }
        )
    )
    entries = PLAN.evaluate_build_linux_gate(needs, cancelled=cancelled)
    assert {e.key: e.value for e in entries} == {"allow_build_linux_x64": allow}


def test_cli_gate_build_linux_x64(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    out = tmp_path / "gate.out"
    monkeypatch.setenv(
        "NEEDS_JSON",
        json.dumps(
            {
                "ci-mode": {
                    "result": "success",
                    "outputs": {
                        "run_build_linux_x64": "true",
                        "expected_lint_result": "skipped",
                    },
                },
                "path-selection": {"result": "success"},
                "lint": {"result": "skipped"},
            }
        ),
    )
    rc = PLAN.main(["--gate", "build-linux-x64", "--github-output", str(out)])
    assert rc == 0
    assert out.read_text(encoding="utf-8").strip() == "allow_build_linux_x64=true"


def test_ci_plan_script_is_stdlib_only() -> None:
    trees = [
        ast.parse(path.read_text(encoding="utf-8"))
        for path in (SCRIPT, SCRIPT.with_name("ci_plan_model.py"))
    ]
    imported: set[str] = set()
    for node in (node for tree in trees for node in ast.walk(tree)):
        if isinstance(node, ast.Import):
            imported.update(alias.name.split(".")[0] for alias in node.names)
        elif isinstance(node, ast.ImportFrom) and node.module:
            imported.add(node.module.split(".")[0])
    non_stdlib = {
        name
        for name in imported
        if name not in {"__future__", "soldr", "ci_path_policy", "ci_plan_model"}
        and name not in sys.stdlib_module_names
    }
    assert not non_stdlib, non_stdlib


@pytest.mark.parametrize("mode", ["minimal", "test", "full"])
@pytest.mark.parametrize(
    "event", ["pull_request", "merge_group", "push", "schedule", "workflow_dispatch"]
)
@pytest.mark.parametrize("docs_only", [False, True])
@pytest.mark.parametrize("rust_changed", [False, True])
@pytest.mark.parametrize("owner_verified", ["", "true", "false"])
@pytest.mark.parametrize("gate_skip_lint", [False, True])
def test_planner_and_required_job_plan_agree_across_full_matrix(
    mode: str,
    event: str,
    docs_only: bool,
    rust_changed: bool,
    owner_verified: str,
    gate_skip_lint: bool,
) -> None:
    """soldr#5447: scheduling (compute_ci_plan) and summary obligations (compute_required_job_plan)
    share one unified decision model with zero divergences across every tier/event/trust combination."""
    contract_raw = json.loads(
        (REPO_ROOT / "ci" / "summary-contract.json").read_text(encoding="utf-8")
    )
    adapter = PLAN.parse_adapter_contract(contract_raw)
    sched = PLAN.compute_ci_plan(
        _inp(
            mode=mode,
            event=event,
            ref="refs/heads/main" if event == "push" else "refs/pull/1/merge",
            owner_verified=owner_verified,
            gate_skip_lint=gate_skip_lint,
            docs_only=docs_only,
            rust_changed=rust_changed,
        )
    )
    req = PLAN.compute_required_job_plan(
        adapter=adapter,
        full_required_jobs=frozenset({"e2e-windows-x64", "setup-soldr-action"}),
        mode=PLAN.parse_ci_mode(mode),
        event=PLAN.parse_ci_event(event),
        docs_only=sched.effective_docs_only,
        raw_docs_only=sched.docs_only,
        skip_lint=sched.skip_lint,
        skip_python_job=sched.skip_python_job,
        run_build_linux_x64=sched.run_build_linux_x64,
        owner_unattested=sched.owner_unattested,
    )
    assert req.divergences == (), req.divergences
    assert req.effective_docs_only == sched.effective_docs_only
    assert req.run_build_linux_x64 == sched.run_build_linux_x64
    assert req.expected_lint_result is sched.expected_lint_result
    assert sched.skip_sdist is (sched.skip_lint and owner_verified == "true")
    assert sched.skip_python_job is (sched.skip_sdist and sched.skip_python_tests)
    assert ("python-tests" in req.required_jobs) is not sched.skip_python_tests
    if event == "merge_group":
        assert req.host_build_job == "build-linux-x64-mq"
        assert req.run_build_linux_x64 and sched.run_build_linux_x64_mq
        assert not sched.run_build_linux_x64_serial
        expected = {"ci-mode", "build-linux-x64-mq"}
        if not sched.skip_python_job:
            expected.add("python-tests")
        if not sched.skip_lint:
            expected.add("lint-docs" if sched.run_lint_docs else "lint")
        assert req.required_jobs == expected
    if mode in ("test", "full"):
        assert req.effective_docs_only is False
        builds_allowed = event in {"schedule", "workflow_dispatch"}
        assert ("build-linux-x64" in req.required_jobs) is builds_allowed
        assert ("e2e-linux-x64" in req.required_jobs) is builds_allowed
        if mode == "full" or event != "pull_request" or owner_verified != "true":
            assert sched.skip_lint is False
            assert sched.skip_python_tests is False
        else:
            assert sched.skip_lint is True
            assert sched.run_lint is False
            assert sched.run_lint_docs is False
            assert sched.run_lint_full_steps is False
            assert sched.expected_lint_result is PLAN.ExpectedJobResult.NEVER
            assert "lint" not in req.required_jobs
            assert "lint-docs" not in req.required_jobs
            assert "lint" in req.intentionally_skipped_jobs
            assert sched.skip_python_tests is True


def test_skip_python_tests_decoupled_for_attested_writer_prs_and_closed_elsewhere() -> (
    None
):
    """soldr#5634, #5821: attested writer PRs keep skip_python_tests=True on both
    minimal and test/target-scoped runs. Merge groups, pushes, full mode, schedules,
    external/fork PRs, and unattested PRs ALWAYS keep skip_python_tests=False."""
    assert (
        PLAN.compute_ci_plan(
            _inp(mode="minimal", event="pull_request", owner_verified="true")
        ).skip_python_tests
        is True
    )
    assert (
        PLAN.compute_ci_plan(
            _inp(mode="test", event="pull_request", owner_verified="true")
        ).skip_python_tests
        is True
    )
    assert (
        PLAN.compute_ci_plan(
            _inp(mode="minimal", event="merge_group", gate_skip_lint=True)
        ).skip_python_tests
        is False
    )
    for case in (
        _inp(mode="minimal", event="pull_request", owner_verified="false"),
        _inp(mode="minimal", event="pull_request", owner_verified=""),
        _inp(
            mode="minimal",
            event="pull_request",
            owner_verified="true",
            is_external_pr=True,
        ),
        _inp(
            mode="test",
            event="pull_request",
            owner_verified="true",
            is_external_pr=True,
        ),
        _inp(mode="minimal", event="merge_group", gate_skip_lint=False),
        _inp(mode="test", event="push", ref="refs/heads/main", owner_verified="true"),
        _inp(mode="full", event="pull_request", owner_verified="true"),
        _inp(mode="full", event="schedule", ref="refs/heads/main"),
        _inp(mode="full", event="workflow_dispatch", ref="refs/heads/main"),
        _inp(
            mode="minimal",
            event="pull_request",
            pr_action="closed",
            owner_verified="true",
        ),
    ):
        assert PLAN.compute_ci_plan(case).skip_python_tests is False, case


@pytest.mark.parametrize("mode", ["minimal", "full"])
@pytest.mark.parametrize("owner_verified", ["", "true", "false"])
def test_draft_pr_without_opt_in_label_skips_heavy_ci_lanes(
    mode: str, owner_verified: str
) -> None:
    """soldr#5798 Item #11: Draft PRs without opt-in labels skip heavy build/test/lint lanes."""
    plan = PLAN.compute_ci_plan(
        _inp(
            mode=mode,
            event="pull_request",
            pr_action="synchronize",
            owner_verified=owner_verified,
            is_draft_pr=True,
            pr_labels=("wip", "docs"),
        )
    )
    assert plan.draft_skip is True
    assert plan.skip_lint is False
    assert plan.skip_python_tests is True
    assert plan.effective_docs_only is False
    assert plan.run_lint is False
    assert plan.run_lint_docs is False
    assert plan.run_lint_full_steps is False
    assert plan.run_pr_attest is False
    assert plan.run_build_linux_x64 is False
    assert plan.run_build_linux_x64_serial is False
    assert plan.run_build_linux_x64_mq is False
    assert plan.expected_lint_result is PLAN.ExpectedJobResult.NEVER
    assert plan.skip_attested_lint is False
    assert plan.headless_ci_test is False
    assert plan.run_signed_lint is False
    assert plan.run_full_e2e is False
    assert plan.run_test_tier is False


@pytest.mark.parametrize(
    ("opt_in_label", "mode", "expected_full", "expected_test_tier"),
    [
        ("ci-test", "test", False, False),
        ("ci-run-draft", "minimal", False, False),
    ],
)
def test_draft_pr_with_opt_in_label_runs_requested_lanes(
    opt_in_label: str,
    mode: str,
    expected_full: bool,
    expected_test_tier: bool,
) -> None:
    plan = PLAN.compute_ci_plan(
        _inp(
            mode=mode,
            event="pull_request",
            pr_action="synchronize",
            owner_verified="false",
            is_draft_pr=True,
            pr_labels=(opt_in_label,),
        )
    )
    assert plan.draft_skip is False
    assert plan.run_lint is True
    assert plan.run_build_linux_x64 is False
    assert plan.run_full_e2e is expected_full
    assert plan.run_test_tier is expected_test_tier


def test_ready_for_review_and_non_draft_pr_run_required_lanes() -> None:
    ready = PLAN.compute_ci_plan(
        _inp(
            mode="minimal",
            event="pull_request",
            pr_action="ready_for_review",
            owner_verified="true",
            is_draft_pr=False,
        )
    )
    assert ready.draft_skip is False
    assert ready.run_build_linux_x64 is False
    assert ready.run_build_linux_x64_mq is False
    assert ready.run_lint_docs is False

    # Defense in depth: even if a payload sets both ready_for_review and draft=true,
    # ready_for_review never suppresses CI.
    ready_defensive = PLAN.compute_ci_plan(
        _inp(
            mode="minimal",
            event="pull_request",
            pr_action="ready_for_review",
            owner_verified="false",
            is_draft_pr=True,
        )
    )
    assert ready_defensive.draft_skip is False
    assert ready_defensive.run_lint is True
    assert ready_defensive.run_build_linux_x64 is False


@pytest.mark.parametrize(
    ("event", "mode"),
    [
        ("merge_group", "minimal"),
        ("push", "test"),
        ("schedule", "full"),
        ("workflow_dispatch", "full"),
    ],
)
def test_non_pr_events_never_allow_draft_skip(event: str, mode: str) -> None:
    sched = PLAN.compute_ci_plan(
        _inp(
            mode=mode,
            event=event,
            ref="refs/heads/main" if event != "merge_group" else "refs/pull/1/merge",
            is_draft_pr=True,
        )
    )
    assert sched.draft_skip is False
    assert sched.run_build_linux_x64 is (
        event in {"merge_group", "schedule", "workflow_dispatch"}
    )

    contract_raw = json.loads(
        (REPO_ROOT / "ci" / "summary-contract.json").read_text(encoding="utf-8")
    )
    adapter = PLAN.parse_adapter_contract(contract_raw)
    req = PLAN.compute_required_job_plan(
        adapter=adapter,
        full_required_jobs=frozenset({"e2e-windows-x64"}),
        mode=PLAN.parse_ci_mode(mode),
        event=PLAN.parse_ci_event(event),
        docs_only=False,
        run_build_linux_x64=False,
        draft_skip=True,
    )
    assert req.draft_skip is False
    assert any(
        div.code is PLAN.PlanDivergenceKind.DRAFT_SKIP_ON_NON_PR
        for div in req.divergences
    ), req.divergences


def test_cli_reads_pull_request_draft_and_opt_in_labels_from_event_json(
    tmp_path: Path,
) -> None:
    draft_event = tmp_path / "draft.json"
    draft_event.write_text(
        json.dumps(
            {
                "action": "synchronize",
                "pull_request": {"draft": True, "labels": []},
            }
        ),
        encoding="utf-8",
    )
    draft_out = tmp_path / "draft.out"
    assert (
        PLAN.main(
            [
                "--mode",
                "minimal",
                "--owner-verified",
                "true",
                "--docs-only",
                "false",
                "--event-name",
                "pull_request",
                "--event-path",
                str(draft_event),
                "--ref",
                "refs/pull/9/merge",
                "--github-output",
                str(draft_out),
            ]
        )
        == 0
    )
    draft_plan = json.loads(
        draft_out.read_text(encoding="utf-8").strip().split("=", 1)[1]
    )
    assert draft_plan["draft_skip"] is True
    assert draft_plan["run_build_linux_x64"] is False
    assert draft_plan["run_build_linux_x64_mq"] is False
    assert draft_plan["skip_python_tests"] is True

    opt_in_event = tmp_path / "draft_ci_test.json"
    opt_in_event.write_text(
        json.dumps(
            {
                "action": "labeled",
                "label": {"name": "ci-test"},
                "pull_request": {"draft": True, "labels": [{"name": "ci-test"}]},
            }
        ),
        encoding="utf-8",
    )
    opt_in_out = tmp_path / "draft_ci_test.out"
    assert (
        PLAN.main(
            [
                "--mode",
                "test",
                "--owner-verified",
                "false",
                "--docs-only",
                "false",
                "--event-name",
                "pull_request",
                "--event-path",
                str(opt_in_event),
                "--ref",
                "refs/pull/9/merge",
                "--github-output",
                str(opt_in_out),
            ]
        )
        == 0
    )
    opt_in_plan = json.loads(
        opt_in_out.read_text(encoding="utf-8").strip().split("=", 1)[1]
    )
    assert opt_in_plan["draft_skip"] is False
    assert opt_in_plan["run_build_linux_x64"] is False
    assert opt_in_plan["run_test_tier"] is False
    assert opt_in_plan["skip_python_tests"] is False


@pytest.mark.parametrize("mode", ["minimal", "full"])
@pytest.mark.parametrize("owner_verified", ["", "true", "false"])
def test_planner_and_required_job_plan_agree_for_draft_pr_skip(
    mode: str, owner_verified: str
) -> None:
    contract_raw = json.loads(
        (REPO_ROOT / "ci" / "summary-contract.json").read_text(encoding="utf-8")
    )
    adapter = PLAN.parse_adapter_contract(contract_raw)
    sched = PLAN.compute_ci_plan(
        _inp(
            mode=mode,
            event="pull_request",
            owner_verified=owner_verified,
            is_draft_pr=True,
        )
    )
    req = PLAN.compute_required_job_plan(
        adapter=adapter,
        full_required_jobs=frozenset({"e2e-windows-x64", "setup-soldr-action"}),
        mode=PLAN.parse_ci_mode(mode),
        event=PLAN.CiEventKind.PULL_REQUEST,
        docs_only=sched.effective_docs_only,
        raw_docs_only=sched.docs_only,
        skip_lint=sched.skip_lint,
        skip_python_job=sched.skip_python_job,
        run_build_linux_x64=sched.run_build_linux_x64,
        owner_unattested=sched.owner_unattested,
        draft_skip=sched.draft_skip,
    )
    assert sched.draft_skip is True
    assert req.draft_skip is True
    assert req.divergences == ()
    assert req.required_jobs == frozenset({"ci-mode"})
    assert req.expected_build_linux_x64 is PLAN.ExpectedJobResult.SKIPPED
    assert req.expected_lint_result is PLAN.ExpectedJobResult.NEVER
    assert {"python-tests", "lint", "build-linux-x64", "build-linux-x64-mq"} <= (
        req.intentionally_skipped_jobs
    )
