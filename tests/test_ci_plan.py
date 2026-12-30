"""Exhaustive unit tests for `.github/scripts/ci_plan.py` (soldr#5404)."""

from __future__ import annotations

import ast
import json
import sys
from pathlib import Path

import pytest
from conftest import load_script_module

REPO_ROOT = Path(__file__).resolve().parents[1]
SCRIPT = REPO_ROOT / ".github" / "scripts" / "ci_plan.py"
PLAN = load_script_module(SCRIPT, "ci_plan")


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
            "python": "verified-pytest-and-sdist",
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
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    event = tmp_path / "event.json"
    event.write_text(
        json.dumps({"merge_group": {"base_sha": "a" * 40, "head_sha": "b" * 40}}),
        encoding="utf-8",
    )

    out_skip = tmp_path / "skip.out"
    monkeypatch.setattr(
        PLAN,
        "changed_paths_for_event",
        lambda *_args: [".claude/skills/foo/SKILL.md", "tests/test_foo.py"],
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
        ]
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
    monkeypatch.setattr(PLAN, "changed_paths_for_event", lambda *_args: None)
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
        ]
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
        if name not in {"__future__", "soldr", "ci_path_policy"}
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


@pytest.mark.parametrize(
    ("changed_paths", "mode", "event", "expected_scope"),
    [
        (
            [".github/workflows/ci.yml", "docs/CI_MODES.md", "tests/test_ci_plan.py"],
            "minimal",
            "pull_request",
            "skip_no_rust",
        ),
        (
            ["docs/ARCHITECTURE.md", "ci.toml", "README.md"],
            "test",
            "push",
            "skip_no_rust",
        ),
        (
            ["crates/soldr-daemon/src/server.rs", "crates/soldr-cache/src/lib.rs"],
            "test",
            "push",
            "host_only",
        ),
        (
            ["crates/soldr-cli/src/main.rs", "tests/test_ci_plan.py"],
            "minimal",
            "pull_request",
            "host_only",
        ),
        (
            ["crates/soldr-platform/src/platform_linux/mod.rs"],
            "minimal",
            "pull_request",
            "full_cross",
        ),
        (
            ["crates/soldr-daemon/Cargo.toml"],
            "test",
            "push",
            "full_cross",
        ),
        (
            ["crates/soldr-cli/build.rs"],
            "test",
            "push",
            "full_cross",
        ),
        (
            ["dylints/soldr_dylints/src/lib.rs"],
            "test",
            "push",
            "full_cross",
        ),
        (
            ["tests/fixtures/sample.rs"],
            "minimal",
            "pull_request",
            "full_cross",
        ),
        (
            ["src/soldr/_env.py"],
            "minimal",
            "pull_request",
            "full_cross",
        ),
        (
            [".github/workflows/ci.yml"],
            "full",
            "pull_request",
            "full_cross",
        ),
        (
            ["crates/soldr-daemon/src/server.rs"],
            "full",
            "workflow_dispatch",
            "full_cross",
        ),
        (None, "test", "push", "full_cross"),
        ([], "minimal", "merge_group", "full_cross"),
    ],
)
def test_classify_rust_lint_scope_matrix(
    changed_paths: list[str] | None,
    mode: str,
    event: str,
    expected_scope: str,
) -> None:
    """GEN-043g: RustLintScope classifies diffs once in ci-mode and fails closed."""
    scope = PLAN.classify_rust_lint_scope(
        changed_paths,
        mode=PLAN.parse_ci_mode(mode),
        event=PLAN.parse_ci_event(event),
    )
    assert PLAN.rust_lint_scope_wire(scope) == expected_scope


def test_cli_resolves_gen043g_fields_across_push_pr_merge_group_and_dispatch(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """GEN-043g: verify diff_base_sha, signed_main_lint, rust_lint_scope,
    is_pull_request, expected_head_sha, trusted_script_ref, run_queue_cache_janitor."""
    base_sha = "1" * 40
    head_sha = "2" * 40
    cand_sha = "3" * 40
    parent_sha = "4" * 40

    # 1. Push with valid `before` SHA and non-platform Rust edit -> host_only
    push_event = tmp_path / "push.json"
    push_event.write_text(
        json.dumps({"before": base_sha, "after": head_sha}), encoding="utf-8"
    )
    push_out = tmp_path / "push.out"
    monkeypatch.setattr(
        PLAN,
        "changed_paths_for_push",
        lambda *_a, **_kw: ["crates/soldr-daemon/src/lib.rs"],
    )
    assert (
        PLAN.main(
            [
                "--mode",
                "test",
                "--event-name",
                "push",
                "--event-path",
                str(push_event),
                "--ref",
                "refs/heads/main",
                "--github-sha",
                head_sha,
                "--github-output",
                str(push_out),
            ]
        )
        == 0
    )
    push_plan = json.loads(
        push_out.read_text(encoding="utf-8").strip().split("=", 1)[1]
    )
    assert push_plan["diff_base_sha"] == base_sha
    assert push_plan["signed_main_lint"] is True
    assert push_plan["run_queue_cache_janitor"] is True
    assert push_plan["is_pull_request"] is False
    assert push_plan["rust_lint_scope"] == "full_cross"
    assert push_plan["expected_head_sha"] == head_sha
    assert push_plan["trusted_script_ref"] == head_sha

    # 2. Push with all-zeros `before` falls back to HEAD^ (never empty)
    zero_push = tmp_path / "zero_push.json"
    zero_push.write_text(
        json.dumps({"before": "0" * 40, "after": head_sha}), encoding="utf-8"
    )
    zero_out = tmp_path / "zero_push.out"
    monkeypatch.setitem(
        PLAN.resolve_diff_base_sha.__globals__,
        "resolve_head_parent_sha",
        lambda: parent_sha,
    )
    assert (
        PLAN.main(
            [
                "--mode",
                "test",
                "--event-name",
                "push",
                "--event-path",
                str(zero_push),
                "--ref",
                "refs/heads/main",
                "--github-sha",
                head_sha,
                "--github-output",
                str(zero_out),
            ]
        )
        == 0
    )
    zero_plan = json.loads(
        zero_out.read_text(encoding="utf-8").strip().split("=", 1)[1]
    )
    assert zero_plan["diff_base_sha"] == parent_sha

    # 3. Queue lint stays host-only even on a docs/tests diff.
    mg_event = tmp_path / "mg.json"
    mg_event.write_text(
        json.dumps({"merge_group": {"base_sha": base_sha, "head_sha": head_sha}}),
        encoding="utf-8",
    )
    mg_out = tmp_path / "mg.out"
    monkeypatch.setattr(
        PLAN,
        "changed_paths_for_event",
        lambda *_a: [".github/workflows/ci.yml", "tests/test_ci_plan.py"],
    )
    assert (
        PLAN.main(
            [
                "--mode",
                "minimal",
                "--event-name",
                "merge_group",
                "--event-path",
                str(mg_event),
                "--github-sha",
                head_sha,
                "--github-output",
                str(mg_out),
            ]
        )
        == 0
    )
    mg_plan = json.loads(mg_out.read_text(encoding="utf-8").strip().split("=", 1)[1])
    assert mg_plan["diff_base_sha"] == base_sha
    assert mg_plan["signed_main_lint"] is False
    assert mg_plan["run_queue_cache_janitor"] is False
    assert mg_plan["is_pull_request"] is False
    assert mg_plan["rust_lint_scope"] == "host_only"
    assert mg_plan["expected_head_sha"] == head_sha
    assert mg_plan["trusted_script_ref"] == head_sha

    # ci_mode.py emits "unknown" outside PR events. Only the verified queue
    # receipt determines writer trust on a merge group.
    monkeypatch.setenv("AUTHOR_PERMISSION", "unknown")
    proof_out = tmp_path / "queue-proof.out"
    assert (
        PLAN.main(
            [
                "--mode",
                "minimal",
                "--event-name",
                "merge_group",
                "--event-path",
                str(mg_event),
                "--github-sha",
                head_sha,
                "--owner-verified",
                "true",
                "--tests-verified",
                "true",
                "--github-output",
                str(proof_out),
            ]
        )
        == 0
    )
    verified = json.loads(proof_out.read_text(encoding="utf-8").split("=", 1)[1])
    assert verified["skip_lint"] and verified["skip_python_job"]
    assert not verified["run_lint"] and verified["run_build_linux_x64_mq"]

    # 4. workflow_dispatch with CANDIDATE_SHA -> expected_head_sha=cand_sha, full_cross
    wd_out = tmp_path / "wd.out"
    monkeypatch.setenv("CANDIDATE_SHA", cand_sha)
    assert (
        PLAN.main(
            [
                "--mode",
                "full",
                "--event-name",
                "workflow_dispatch",
                "--ref",
                "refs/heads/main",
                "--github-sha",
                head_sha,
                "--github-output",
                str(wd_out),
            ]
        )
        == 0
    )
    wd_plan = json.loads(wd_out.read_text(encoding="utf-8").strip().split("=", 1)[1])
    assert wd_plan["expected_head_sha"] == cand_sha
    assert wd_plan["trusted_script_ref"] == head_sha
    assert wd_plan["rust_lint_scope"] == "full_cross"
    assert wd_plan["signed_main_lint"] is False
    assert wd_plan["is_pull_request"] is False


@pytest.mark.parametrize("event", ["pull_request", "merge_group", "push"])
def test_cache_invalidation_expected_propagates_only_when_active(event: str) -> None:
    """soldr#5748: cache_invalidation_expected flows through CiPlan for PR/MQ/push."""
    flagged = PLAN.compute_ci_plan(
        _inp(
            mode="test" if event == "push" else "minimal",
            event=event,
            ref="refs/heads/main" if event == "push" else "refs/pull/1/merge",
            cache_invalidation_expected=True,
        )
    )
    assert flagged.cache_invalidation_expected is True

    normal = PLAN.compute_ci_plan(
        _inp(
            mode="test" if event == "push" else "minimal",
            event=event,
            ref="refs/heads/main" if event == "push" else "refs/pull/1/merge",
            cache_invalidation_expected=False,
        )
    )
    assert normal.cache_invalidation_expected is False


def test_cache_invalidation_expected_is_false_for_schedule_dispatch_closed_or_draft() -> (
    None
):
    for case in (
        _inp(
            mode="full",
            event="schedule",
            ref="refs/heads/main",
            cache_invalidation_expected=True,
        ),
        _inp(
            mode="full",
            event="workflow_dispatch",
            ref="refs/heads/main",
            cache_invalidation_expected=True,
        ),
        _inp(
            mode="minimal",
            event="pull_request",
            pr_action="closed",
            cache_invalidation_expected=True,
        ),
        _inp(
            mode="minimal",
            event="pull_request",
            is_draft_pr=True,
            cache_invalidation_expected=True,
        ),
    ):
        assert PLAN.compute_ci_plan(case).cache_invalidation_expected is False, case


def test_cli_auto_detects_cache_invalidation_expected_from_diff(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    event = tmp_path / "event.json"
    event.write_text(
        json.dumps(
            {"pull_request": {"base": {"sha": "a" * 40}, "head": {"sha": "b" * 40}}}
        ),
        encoding="utf-8",
    )

    out_bump = tmp_path / "bump.out"
    monkeypatch.setattr(
        PLAN,
        "changed_paths_for_event",
        lambda *_args: ["Cargo.lock", "crates/soldr-cli/src/main.rs"],
    )
    assert (
        PLAN.main(
            [
                "--mode",
                "minimal",
                "--event-name",
                "pull_request",
                "--event-path",
                str(event),
                "--github-output",
                str(out_bump),
            ]
        )
        == 0
    )
    bump_plan = json.loads(
        out_bump.read_text(encoding="utf-8").strip().split("=", 1)[1]
    )
    assert bump_plan["cache_invalidation_expected"] is True

    # Unreadable diff fails closed to cache_invalidation_expected=False.
    out_none = tmp_path / "none.out"
    monkeypatch.setattr(PLAN, "changed_paths_for_event", lambda *_args: None)
    assert (
        PLAN.main(
            [
                "--mode",
                "minimal",
                "--event-name",
                "pull_request",
                "--event-path",
                str(event),
                "--github-output",
                str(out_none),
            ]
        )
        == 0
    )
    none_plan = json.loads(
        out_none.read_text(encoding="utf-8").strip().split("=", 1)[1]
    )
    assert none_plan["cache_invalidation_expected"] is False


@pytest.mark.parametrize(
    "scope",
    [
        PLAN.TargetScopePlan(linux_gnu=True, selector_domains=("sysroot",)),
        PLAN.TargetScopePlan(linux_musl=True, selector_domains=("toolchain",)),
        PLAN.TargetScopePlan(windows_msvc=True, selector_domains=("platform",)),
        PLAN.TargetScopePlan(windows_gnu=True, selector_domains=("toolchain",)),
        PLAN.TargetScopePlan(macos=True, selector_domains=("platform", "sysroot")),
        PLAN.TargetScopePlan(packaging_wheels=True, selector_domains=("wheel",)),
        PLAN.TargetScopePlan(pep517=True, selector_domains=("wheel",)),
        PLAN.TargetScopePlan(smoke_gates=True),
        PLAN.TargetScopePlan(cross_shared=True, selector_domains=("core", "sysroot")),
    ],
)
def test_target_family_changes_preserve_attestation_without_builds(
    scope: object,
) -> None:
    plan = PLAN.compute_ci_plan(
        _inp(
            mode="minimal",
            event="pull_request",
            owner_verified="true",
            docs_only=False,
            rust_changed=False,
            target_scope=scope,
        )
    )
    _assert_no_builds(plan)
    assert plan.skip_lint is True
    assert plan.run_lint is False
    assert plan.run_lint_docs is False
    assert plan.run_lint_full_steps is False
    assert plan.skip_python_tests is True
    assert plan.skip_attested_lint is True
    assert plan.expected_lint_result is PLAN.ExpectedJobResult.NEVER


@pytest.mark.parametrize("event", ["workflow_dispatch", "schedule"])
def test_full_mode_clean_room_enables_all_target_flags_and_disables_all_skips(
    event: str,
) -> None:
    scope = PLAN.TargetScopePlan(linux_gnu=True, selector_domains=("sysroot",))
    plan = PLAN.compute_ci_plan(
        _inp(
            mode="full",
            event=event,
            ref="refs/heads/main",
            owner_verified="true",
            target_scope=scope,
        )
    )
    assert plan.run_macos_recovery_replay is False
    assert plan.run_build_linux_x64_serial is True
    assert plan.run_build_linux_x64_mq is False
    assert plan.run_test_tier is True
    assert plan.run_full_e2e is True
    assert plan.run_e2e_bootstrap is True
    assert plan.run_linux_gnu_e2e is True
    assert plan.run_linux_musl_e2e is True
    assert plan.run_windows_msvc_e2e is True
    assert plan.run_windows_gnu_e2e is True
    assert plan.run_macos_e2e is True
    assert plan.run_wheel_cross is True
    assert plan.run_pep517_smoke is True
    assert plan.run_smoke_gates is True
    assert plan.selector_domains == ""
    assert plan.skip_lint is False
    assert plan.skip_python_tests is False
    assert plan.skip_attested_lint is False


def test_compute_required_job_plan_includes_active_target_family_jobs() -> None:
    contract_raw = json.loads(
        (REPO_ROOT / "ci" / "summary-contract.json").read_text(encoding="utf-8")
    )
    adapter = PLAN.parse_adapter_contract(contract_raw)
    req = PLAN.compute_required_job_plan(
        adapter=adapter,
        full_required_jobs=frozenset(),
        mode=PLAN.CiModeKind.MINIMAL,
        event=PLAN.CiEventKind.WORKFLOW_DISPATCH,
        docs_only=False,
        skip_lint=False,
        run_build_linux_x64=True,
        run_e2e_bootstrap=True,
        run_linux_gnu_e2e=True,
    )
    assert req.divergences == ()
    assert req.host_build_job == "build-linux-x64"
    assert {
        "e2e-cross-bootstrap-soldr",
        "windows-e2e-policy",
        "e2e-linux-x64-gnu-build",
        "e2e-linux-arm64-build",
        "e2e-linux-arm64",
    } <= req.required_jobs
    assert "e2e-macos-arm64" not in req.required_jobs
    assert "e2e-windows-x64" not in req.required_jobs


def test_cli_consumes_classify_target_scope_when_present_and_falls_back_cleanly(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    event = tmp_path / "event.json"
    event.write_text(
        json.dumps(
            {
                "action": "synchronize",
                "pull_request": {
                    "base": {"sha": "a" * 40},
                    "head": {"sha": "b" * 40},
                },
            }
        ),
        encoding="utf-8",
    )
    monkeypatch.setattr(
        PLAN,
        "changed_paths_for_event",
        lambda *_args: ["crates/soldr-cli/src/alsa_sysroot.rs"],
    )

    out_with = tmp_path / "with_classifier.out"
    monkeypatch.setattr(
        PLAN.ci_path_policy,
        "classify_target_scope",
        lambda _paths: PLAN.TargetScopePlan(
            linux_gnu=True, selector_domains=("sysroot",)
        ),
        raising=False,
    )
    assert (
        PLAN.main(
            [
                "--mode",
                "minimal",
                "--tests-verified",
                "true",
                "--owner-verified",
                "true",
                "--event-name",
                "pull_request",
                "--event-path",
                str(event),
                "--github-output",
                str(out_with),
            ]
        )
        == 0
    )
    plan_with = json.loads(
        dict(
            line.split("=", 1)
            for line in out_with.read_text(encoding="utf-8").splitlines()
        )["plan"]
    )
    assert plan_with["run_linux_gnu_e2e"] is False
    assert plan_with["run_e2e_bootstrap"] is False
    assert plan_with["run_macos_e2e"] is False
    assert plan_with["selector_domains"] == ""
    assert plan_with["skip_python_tests"] is True
    assert plan_with["skip_attested_lint"] is True
    assert plan_with["skip_lint"] is True
    assert plan_with["run_lint"] is False
    assert plan_with["run_lint_docs"] is False
    assert plan_with["expected_lint_result"] == "never"

    out_without = tmp_path / "without_classifier.out"
    monkeypatch.delattr(PLAN.ci_path_policy, "classify_target_scope", raising=False)
    monkeypatch.setattr(
        PLAN,
        "select_paths",
        lambda *_args: PLAN.ci_path_policy.PathSelection(
            docs_only=False, rust_changed=True, ui_changed=False
        ),
    )
    assert (
        PLAN.main(
            [
                "--mode",
                "minimal",
                "--owner-verified",
                "true",
                "--event-name",
                "pull_request",
                "--event-path",
                str(event),
                "--github-output",
                str(out_without),
            ]
        )
        == 0
    )
    plan_without = json.loads(
        dict(
            line.split("=", 1)
            for line in out_without.read_text(encoding="utf-8").splitlines()
        )["plan"]
    )
    assert plan_without["run_linux_gnu_e2e"] is False
    assert plan_without["run_e2e_bootstrap"] is False
    assert plan_without["skip_lint"] is True


@pytest.mark.parametrize("mode", ["minimal", "test"])
@pytest.mark.parametrize(
    "scope",
    [
        PLAN.TargetScopePlan(),
        PLAN.TargetScopePlan(cross_shared=True),
        PLAN.TargetScopePlan(linux_gnu=True),
        PLAN.TargetScopePlan(linux_musl=True),
        PLAN.TargetScopePlan(windows_msvc=True),
        PLAN.TargetScopePlan(windows_gnu=True),
        PLAN.TargetScopePlan(macos=True),
        PLAN.TargetScopePlan(packaging_wheels=True),
        PLAN.TargetScopePlan(pep517=True),
        PLAN.TargetScopePlan(smoke_gates=True),
    ],
)
def test_attest_no_hosted_lint_matrix_across_modes_and_target_families(
    mode: str, scope: object
) -> None:
    """Attested writer PRs skip hosted lint and target builds together."""
    contract_raw = json.loads(
        (REPO_ROOT / "ci" / "summary-contract.json").read_text(encoding="utf-8")
    )
    adapter = PLAN.parse_adapter_contract(contract_raw)
    plan = PLAN.compute_ci_plan(
        _inp(
            mode=mode,
            event="pull_request",
            owner_verified="true",
            is_external_pr=False,
            is_draft_pr=False,
            docs_only=False,
            rust_changed=True,
            target_scope=scope,
        )
    )
    assert plan.skip_lint is True, (mode, scope)
    assert plan.run_lint is False, (mode, scope)
    assert plan.run_lint_docs is False, (mode, scope)
    assert plan.run_lint_full_steps is False, (mode, scope)

    req = PLAN.compute_required_job_plan(
        adapter=adapter,
        full_required_jobs=frozenset(),
        mode=PLAN.parse_ci_mode(mode),
        event=PLAN.CiEventKind.PULL_REQUEST,
        docs_only=plan.effective_docs_only,
        raw_docs_only=plan.docs_only,
        skip_lint=plan.skip_lint,
        run_build_linux_x64=plan.run_build_linux_x64,
        owner_unattested=plan.owner_unattested,
        draft_skip=plan.draft_skip,
        run_e2e_bootstrap=plan.run_e2e_bootstrap,
        run_linux_gnu_e2e=plan.run_linux_gnu_e2e,
        run_linux_musl_e2e=plan.run_linux_musl_e2e,
        run_windows_msvc_e2e=plan.run_windows_msvc_e2e,
        run_windows_gnu_e2e=plan.run_windows_gnu_e2e,
        run_macos_e2e=plan.run_macos_e2e,
        run_wheel_cross=plan.run_wheel_cross,
        run_pep517_smoke=plan.run_pep517_smoke,
        run_smoke_gates=plan.run_smoke_gates,
    )
    assert req.divergences == (), req.divergences
    assert req.skip_lint is True
    assert "lint" not in req.required_jobs
    assert "lint-docs" not in req.required_jobs
    assert "lint" in req.intentionally_skipped_jobs
    assert req.expected_lint_result is plan.expected_lint_result

    _assert_no_builds(plan)
    assert plan.expected_lint_result is PLAN.ExpectedJobResult.NEVER
    assert not req.required_jobs & (
        {"build-linux-x64", "build-linux-x64-mq"}
        | adapter.test_jobs
        | PLAN.LINUX_GNU_E2E_JOBS
        | PLAN.LINUX_MUSL_E2E_JOBS
        | PLAN.WINDOWS_MSVC_E2E_JOBS
        | PLAN.WINDOWS_GNU_E2E_JOBS
        | PLAN.MACOS_E2E_JOBS
        | PLAN.WHEEL_CROSS_JOBS
        | PLAN.PEP517_SMOKE_JOBS
        | PLAN.SMOKE_GATE_JOBS
        | PLAN.E2E_PLATFORM_POLICY_JOBS
    )


def test_attest_no_hosted_lint_ci_yml_dag_never_skips_stage3_when_lint_skipped() -> (
    None
):
    """ATTEST-NO-HOSTED-LINT: prove in `.github/workflows/ci.yml` that
    `lint-pool` and `lint` both consume only `plan.run_lint`, and that
    `lint` is NOT a transitive ancestor of `build-linux-x64` or any Stage-3
    job so `lint.result == 'skipped'` never poisons Stage-3 scheduling."""
    import yaml

    doc = yaml.safe_load(
        (REPO_ROOT / ".github" / "workflows" / "ci.yml").read_text(encoding="utf-8")
    )
    jobs = doc["jobs"]
    expected_lint_gate = "${{ fromJSON(needs.ci-mode.outputs.plan).run_lint }}"
    assert jobs["lint-pool"]["if"] == expected_lint_gate
    assert jobs["lint"]["if"] == expected_lint_gate

    def _ancestors(job_id: str) -> set[str]:
        seen: set[str] = set()
        raw_needs = jobs[job_id].get("needs", [])
        stack = [raw_needs] if isinstance(raw_needs, str) else list(raw_needs)
        while stack:
            cur = stack.pop()
            if cur in seen:
                continue
            seen.add(cur)
            nxt = jobs[cur].get("needs", [])
            stack.extend([nxt] if isinstance(nxt, str) else list(nxt))
        return seen

    stage3_and_host = (
        {"build-linux-x64", "build-linux-x64-mq"}
        | PLAN.LINUX_GNU_E2E_JOBS
        | PLAN.LINUX_MUSL_E2E_JOBS
        | PLAN.WINDOWS_MSVC_E2E_JOBS
        | PLAN.WINDOWS_GNU_E2E_JOBS
        | PLAN.MACOS_E2E_JOBS
        | PLAN.WHEEL_CROSS_JOBS
        | PLAN.PEP517_SMOKE_JOBS
        | PLAN.SMOKE_GATE_JOBS
        | PLAN.E2E_PLATFORM_POLICY_JOBS
        | {"e2e-linux-x64", "reld-dogfood-proof-linux", "reld-live-fetch-windows-x64"}
    )
    for jid in sorted(stage3_and_host):
        anc = _ancestors(jid)
        assert "lint" not in anc, f"{jid} must not transitively need lint: {anc}"
        assert "lint-pool" not in anc, (
            f"{jid} must not transitively need lint-pool: {anc}"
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


@pytest.mark.parametrize("event", ["pull_request", "push"])
@pytest.mark.parametrize("mode", ["minimal", "test", "full"])
@pytest.mark.parametrize("external", [False, True])
def test_pr_and_push_never_schedule_builds_even_with_all_targets(
    event: str, mode: str, external: bool
) -> None:
    plan = PLAN.compute_ci_plan(
        _inp(
            event=event,
            mode=mode,
            ref="refs/heads/main" if event == "push" else "refs/pull/1/merge",
            is_external_pr=external and event == "pull_request",
            owner_verified="false",
            target_scope=PLAN.TargetScopePlan(
                linux_gnu=True,
                linux_musl=True,
                cross_shared=True,
                packaging_wheels=True,
                pep517=True,
                smoke_gates=True,
                selector_domains=("sysroot",),
            ),
        )
    )
    _assert_no_builds(plan)


@pytest.mark.parametrize("mode", ["minimal", "test", "full"])
@pytest.mark.parametrize("gate_skip_lint", [False, True])
@pytest.mark.parametrize("docs_only", [False, True])
@pytest.mark.parametrize("rust_changed", [False, True])
def test_queue_always_tests_python_and_only_builds_linux_x64(
    mode: str, gate_skip_lint: bool, docs_only: bool, rust_changed: bool
) -> None:
    plan = PLAN.compute_ci_plan(
        _inp(
            mode=mode,
            event="merge_group",
            gate_skip_lint=gate_skip_lint,
            docs_only=docs_only,
            rust_changed=rust_changed,
            target_scope=PLAN.TargetScopePlan(
                cross_shared=True,
                packaging_wheels=True,
                pep517=True,
                smoke_gates=True,
                selector_domains=("sysroot",),
            ),
        )
    )
    assert plan.run_build_linux_x64
    assert plan.run_build_linux_x64_mq
    assert not plan.run_build_linux_x64_serial
    assert not plan.skip_python_tests
    assert plan.skip_lint is (gate_skip_lint and mode == "minimal")
    if plan.run_lint:
        assert plan.rust_lint_scope is PLAN.RustLintScope.HOST_ONLY
    _assert_no_cross_or_smoke_jobs(plan)


@pytest.mark.parametrize("event", ["pull_request", "merge_group"])
@pytest.mark.parametrize("tests_verified", [False, True])
def test_python_job_requires_separate_exact_test_proof(
    event: str, tests_verified: bool
) -> None:
    plan = PLAN.compute_ci_plan(
        _inp(event=event, owner_verified="true", tests_verified=tests_verified)
    )
    assert not plan.run_lint
    assert plan.skip_python_job is tests_verified
    assert plan.skip_python_tests is tests_verified
    assert plan.skip_sdist is tests_verified
    assert plan.run_build_linux_x64_mq is (event == "merge_group")


@pytest.mark.parametrize("pool", [False, True])
@pytest.mark.parametrize("lease", [False, True])
@pytest.mark.parametrize("external", [False, True])
@pytest.mark.parametrize("attested", [False, True])
def test_lint_routing_requires_hosted_work_and_eligible_policy(
    pool: bool, lease: bool, external: bool, attested: bool
) -> None:
    from dataclasses import replace

    request = _inp(
        owner_verified="true" if attested else "false", is_external_pr=external
    )
    plan = PLAN.compute_ci_plan(
        replace(request, lint_pool_eligible=pool, lint_lease_eligible=lease)
    )
    assert plan.allow_lint_pool is (pool and not external and not attested)
    assert plan.run_lint_lease is (plan.allow_lint_pool and lease)


@pytest.mark.parametrize(
    ("writer_proof", "tests_proof", "lint", "python"),
    [
        (False, False, True, True),
        (False, True, True, True),
        (True, False, False, True),
        (True, True, False, False),
    ],
)
def test_queue_52683754791_decisions(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    writer_proof: bool,
    tests_proof: bool,
    lint: bool,
    python: bool,
) -> None:
    """Replay the actual queue environment with missing, partial and complete evidence."""
    base = "d1ee5748d963e0eec60f6a6ac823fd7f0ebe4d1a"
    head = "46c872eca1e8d225a0b623b66177c1b274d661c9"
    ref = f"refs/heads/gh-readonly-queue/main/pr-5892-{base}"
    event = tmp_path / "event.json"
    event.write_text(
        json.dumps(
            {
                "merge_group": {
                    "base_sha": base,
                    "head_sha": head,
                    "head_ref": ref,
                    "base_ref": "refs/heads/main",
                }
            }
        ),
        encoding="utf-8",
    )
    output = tmp_path / "outputs"
    for key, value in {
        "GITHUB_EVENT_PATH": str(event),
        "GITHUB_EVENT_NAME": "merge_group",
        "GITHUB_OUTPUT": str(output),
        "GITHUB_SHA": head,
        "GITHUB_REF": ref,
        "AUTHOR_PERMISSION": "unknown",
        "FORGE_PR_IS_FORK": "false",
    }.items():
        monkeypatch.setenv(key, value)
    monkeypatch.setattr(
        PLAN,
        "changed_paths_for_event",
        lambda *_: [".github/workflows/ci.yml", "Cargo.lock", "tests/test_ci_plan.py"],
    )
    assert (
        PLAN.main(
            [
                "--mode",
                "minimal",
                "--gate-skip-lint",
                "false",
                "--gate-reason",
                "surface-changed",
                "--owner-verified",
                str(writer_proof).lower(),
                "--tests-verified",
                str(tests_proof).lower(),
            ]
        )
        == 0
    )
    (record,) = output.read_text(encoding="utf-8").splitlines()
    key, data = record.split("=", 1)
    assert key == "plan"
    plan = json.loads(data)
    assert plan["expected_head_sha"] == head
    assert plan["run_lint"] is lint
    assert plan["skip_python_job"] is not python
    assert plan["run_build_linux_x64_mq"]
    assert not plan["run_full_e2e"]
    assert plan["reasons"] == {
        "gate": "surface-changed",
        "lint": "missing-or-invalid-proof" if lint else "verified-writer-proof",
        "python": "missing-or-invalid-proof" if python else "verified-pytest-and-sdist",
        "linux_queue": "queue-requires-runtime-tests",
    }
    contract = PLAN.parse_adapter_contract(
        json.loads(
            (REPO_ROOT / "ci" / "summary-contract.json").read_text(encoding="utf-8")
        )
    )
    required = PLAN.compute_required_job_plan(
        adapter=contract,
        full_required_jobs=frozenset(),
        mode=PLAN.CiModeKind.MINIMAL,
        event=PLAN.CiEventKind.MERGE_GROUP,
        docs_only=False,
        skip_lint=plan["skip_lint"],
        skip_python_job=plan["skip_python_job"],
    )
    assert ("lint" in required.required_jobs) is lint
    assert ("python-tests" in required.required_jobs) is python
    assert "build-linux-x64-mq" in required.required_jobs
