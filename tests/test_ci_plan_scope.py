"""`ci_plan.py` lint scope, cache invalidation, target family and routing tests."""

from __future__ import annotations

import dataclasses
import json
from pathlib import Path
from unittest.mock import AsyncMock

import pytest
from ci_plan_helpers import (
    PLAN,
    REPO_ROOT,
    _assert_no_builds,
    _assert_no_cross_or_smoke_jobs,
    _const_event_paths,
    _const_push_paths,
    _inp,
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
    deps = dataclasses.replace(
        PLAN.DEFAULT_CI_PLAN_DEPS,
        push_paths=_const_push_paths(["crates/soldr-daemon/src/lib.rs"]),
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
            ],
            deps,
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
        AsyncMock(return_value=parent_sha),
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
            ],
            deps,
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
    deps = dataclasses.replace(
        deps,
        event_paths=_const_event_paths(
            [".github/workflows/ci.yml", "tests/test_ci_plan.py"]
        ),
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
            ],
            deps,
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
            ],
            deps,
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
            ],
            deps,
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


def test_cli_auto_detects_cache_invalidation_expected_from_diff(tmp_path: Path) -> None:
    event = tmp_path / "event.json"
    event.write_text(
        json.dumps(
            {"pull_request": {"base": {"sha": "a" * 40}, "head": {"sha": "b" * 40}}}
        ),
        encoding="utf-8",
    )

    out_bump = tmp_path / "bump.out"
    deps = dataclasses.replace(
        PLAN.DEFAULT_CI_PLAN_DEPS,
        event_paths=_const_event_paths(["Cargo.lock", "crates/soldr-cli/src/main.rs"]),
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
            ],
            deps,
        )
        == 0
    )
    bump_plan = json.loads(
        out_bump.read_text(encoding="utf-8").strip().split("=", 1)[1]
    )
    assert bump_plan["cache_invalidation_expected"] is True

    # Unreadable diff fails closed to cache_invalidation_expected=False.
    out_none = tmp_path / "none.out"
    deps = dataclasses.replace(
        PLAN.DEFAULT_CI_PLAN_DEPS, event_paths=_const_event_paths(None)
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
                str(out_none),
            ],
            deps,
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
    tmp_path: Path,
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
    out_with = tmp_path / "with_classifier.out"
    deps = dataclasses.replace(
        PLAN.DEFAULT_CI_PLAN_DEPS,
        event_paths=_const_event_paths(["crates/soldr-cli/src/alsa_sysroot.rs"]),
        classify_scope=lambda _paths: PLAN.TargetScopePlan(
            linux_gnu=True, selector_domains=("sysroot",)
        ),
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
            ],
            deps,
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
    deps = dataclasses.replace(
        deps,
        classify_scope=None,
        select=lambda *_args: PLAN.ci_path_policy.PathSelection(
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
            ],
            deps,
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
def test_defer_python_to_queue_which_requires_separate_exact_test_proof(
    event: str, tests_verified: bool
) -> None:
    plan = PLAN.compute_ci_plan(
        _inp(event=event, owner_verified="true", tests_verified=tests_verified)
    )
    assert not plan.run_lint
    deferred = event == "pull_request"
    assert plan.skip_python_job is (deferred or tests_verified)
    assert plan.skip_python_tests is (deferred or tests_verified)
    assert plan.skip_sdist is (deferred or tests_verified)
    if deferred:
        assert plan.reasons.python is PLAN.DecisionReason.DEFER_TO_QUEUE
        assert not plan.run_build_linux_x64
        assert not plan.run_pr_attest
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


def test_only_verified_main_push_reuses_lint_and_signs_its_receipts() -> None:
    from dataclasses import replace

    inp = replace(
        _inp(mode="test", event="push", ref="refs/heads/main", tests_verified=True),
        main_verified=True,
        gate_reason=PLAN.GateReason.POST_MERGE,
        lint_pool_eligible=True,
        lint_lease_eligible=True,
    )
    plan = PLAN.compute_ci_plan(inp)
    assert plan.skip_lint and plan.skip_attested_lint
    assert not (plan.run_lint or plan.allow_lint_pool or plan.run_lint_lease)
    assert plan.skip_python_job and plan.skip_sdist
    assert plan.run_signed_reused_lint and not plan.run_signed_lint
    lint_only = PLAN.compute_ci_plan(replace(inp, tests_verified=False))
    assert (
        lint_only.skip_lint
        and not lint_only.skip_python_job
        and not lint_only.skip_sdist
    )
    for change in (
        {"main_verified": False},
        {"ref": "refs/heads/staging"},
        {"gate_reason": PLAN.GateReason.AUDIT},
        {"gate_reason": PLAN.GateReason.OTHER},
        {"event": PLAN.CiEventKind.SCHEDULE},
        {"event": PLAN.CiEventKind.WORKFLOW_DISPATCH},
        {"mode": PLAN.CiModeKind.FULL},
        {"repo_private": True},
    ):
        fallback = PLAN.compute_ci_plan(replace(inp, **change))
        assert fallback.run_lint and not fallback.skip_python_job
        assert not fallback.run_signed_reused_lint
