"""Pilot #2 tests for `PlanRef[T]`/`Expr[T]` typed workflow DSL + `GEN-043f` (soldr#5607).

Covers `.github/workflows/ci.yml` (`CiPlan`, `WindowsE2ePlan`) and
`.github/workflows/auto-release.yml` (`ReleasePlan`, 6 gate plan dataclasses,
`DevGatePlan`).
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import ast
import importlib
import json
import shutil
import sys
from collections.abc import Callable
from dataclasses import dataclass, fields
from pathlib import Path
from typing import Protocol, TypeVar, cast

import pytest
import yaml

REPO_ROOT = Path(__file__).resolve().parents[1]
SCRIPTS_DIR = REPO_ROOT / ".github" / "scripts"
CI_WORKFLOW = REPO_ROOT / ".github" / "workflows" / "ci.yml"
AUTO_RELEASE_WORKFLOW = REPO_ROOT / ".github" / "workflows" / "auto-release.yml"
CI_SPEC_SCRIPT = SCRIPTS_DIR / "ci_workflow_spec.py"
AUTO_RELEASE_SPEC_SCRIPT = SCRIPTS_DIR / "auto_release_workflow_spec.py"

if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

import auto_release_workflow_spec as release_spec_mod  # noqa: E402
import ci_plan as ci_plan_mod  # noqa: E402
import ci_workflow_spec as ci_spec_mod  # noqa: E402
import release_plan as release_plan_mod  # noqa: E402

from soldr._process import run_captured  # noqa: E402

_TSchema = TypeVar("_TSchema", covariant=True)
_TVal = TypeVar("_TVal", covariant=True)


class _FindingLike(Protocol):
    status: object
    path: str
    message: str


class _TypedPlanModule(Protocol):
    def check_typed_plan_contract(
        self, repo_root: Path, wf_path: str, doc: object, text: str
    ) -> list[_FindingLike]: ...


class _BindingLike(Protocol):
    def comment(self) -> str: ...


class _FieldLike(Protocol[_TVal]):
    def as_gha(self) -> str: ...


class _GateLike(Protocol):
    expression: str


class _PlanRefLike(Protocol[_TSchema]):
    def field(self, getter: Callable[[_TSchema], _TVal]) -> _FieldLike[_TVal]: ...
    def binding(self, script_path: str | None = None) -> _BindingLike: ...


class _WorkflowDslModule(Protocol):
    def serialize_typed_plan(self, plan: object) -> str: ...
    def write_typed_plan(
        self, plan: object, output_path: Path | str | None, *, key: str = "plan"
    ) -> str: ...
    def plan_ref(
        self,
        job_id: str,
        schema: type[_TSchema],
        *,
        output_key: str = "plan",
        script_path: str | None = None,
    ) -> _PlanRefLike[_TSchema]: ...
    def when_plan(self, expr: _FieldLike[bool]) -> _GateLike: ...
    def when_gated(
        self, expr: _FieldLike[bool], *, gate_job: str | None = None
    ) -> _GateLike: ...
    def and_expr(self, *exprs: _FieldLike[bool]) -> _FieldLike[bool]: ...
    def not_expr(self, expr: _FieldLike[bool]) -> _FieldLike[bool]: ...


def test_ci_and_auto_release_workflow_specs_are_in_sync_with_yaml() -> None:
    ci_report = ci_spec_mod.check_workflow_drift(CI_WORKFLOW)
    assert ci_report.in_sync, ci_report.issues
    assert ci_spec_mod.main(["--check", "--workflow", str(CI_WORKFLOW)]) == 0
    ci_gates = {
        g.job_id: g.gate.expression for g in ci_spec_mod.build_contract().job_gates
    }
    assert "run_linux_gnu_e2e" in ci_gates["e2e-linux-arm64-build"]
    assert "run_linux_musl_e2e" in ci_gates["e2e-linux-x64-musl-build"]
    assert "run_windows_msvc_e2e" in ci_gates["e2e-windows-x64-build"]
    assert "run_windows_gnu_e2e" in ci_gates["e2e-windows-x64-gnu-build"]
    assert "run_macos_e2e" in ci_gates["e2e-macos-x64-build"]
    assert "run_wheel_cross" in ci_gates["wheel-cross-verify"]
    assert "run_pep517_smoke" in ci_gates["pep517-daemon-smoke"]
    assert "run_smoke_gates" in ci_gates["setup-soldr-action"]

    rel_report = release_spec_mod.check_workflow_drift(AUTO_RELEASE_WORKFLOW)
    assert rel_report.in_sync, rel_report.issues
    assert (
        release_spec_mod.main(["--check", "--workflow", str(AUTO_RELEASE_WORKFLOW)])
        == 0
    )


def test_ci_workflow_spec_catches_drift_red_to_green(tmp_path: Path) -> None:
    original = CI_WORKFLOW.read_text(encoding="utf-8")
    drifted = tmp_path / "ci.yml"

    broken = original.replace(
        "  # ci-plan: .github/scripts/ci_plan.py::CiPlan\n", ""
    ).replace(
        "${{ fromJSON(needs.ci-mode.outputs.plan).run_lint_docs }}",
        "${{ needs.ci-mode.outputs.run_lint_docs == 'true' }}",
    )
    drifted.write_text(broken, encoding="utf-8")
    red = ci_spec_mod.check_workflow_drift(drifted)
    assert not red.in_sync
    joined = "\n".join(red.issues)
    assert "# ci-plan:" in joined
    assert "jobs.lint-docs.if" in joined
    assert "legacy flat string-boolean gate" in joined
    assert ci_spec_mod.main(["--check", "--workflow", str(drifted)]) == 1

    drifted.write_text(original, encoding="utf-8")
    green = ci_spec_mod.check_workflow_drift(drifted)
    assert green.in_sync, green.issues
    assert ci_spec_mod.main(["--check", "--workflow", str(drifted)]) == 0


def test_ci_workflow_spec_catches_gen043g_raw_event_bypass_red_to_green(
    tmp_path: Path,
) -> None:
    """RED -> GREEN (GEN-043g): injecting raw event/ref predicates or single-event
    payload refs into downstream ci.yml jobs fails ci_workflow_spec drift check."""
    original = CI_WORKFLOW.read_text(encoding="utf-8")
    drifted = tmp_path / "ci.yml"
    broken = (
        original.replace(
            "SOLDR_SIGNED_MAIN_LINT: ${{ fromJSON(needs.ci-mode.outputs.plan || '{}').signed_main_lint }}",
            "SOLDR_SIGNED_MAIN_LINT: ${{ github.event_name == 'push' }}",
        )
        .replace(
            "BASE_SHA: ${{ fromJSON(needs.ci-mode.outputs.plan || '{}').diff_base_sha }}",
            "BASE_SHA: ${{ github.event.merge_group.base_sha }}",
        )
        .replace(
            "- if: ${{ fromJSON(needs.ci-mode.outputs.plan || '{}').is_pull_request }}",
            "- if: ${{ github.event_name == 'pull_request' }}",
        )
    )
    drifted.write_text(broken, encoding="utf-8")
    red = ci_spec_mod.check_workflow_drift(drifted)
    assert not red.in_sync
    joined = "\n".join(red.issues)
    assert "GEN-043g jobs.lint" in joined
    assert "github.event.merge_group." in joined
    assert "github.event_name ==" in joined
    assert "GEN-043g jobs.cancel-on-bootstrap-failure" in joined

    drifted.write_text(original, encoding="utf-8")
    green = ci_spec_mod.check_workflow_drift(drifted)
    assert green.in_sync, green.issues


def test_auto_release_workflow_spec_catches_drift_red_to_green(tmp_path: Path) -> None:
    original = AUTO_RELEASE_WORKFLOW.read_text(encoding="utf-8")
    drifted = tmp_path / "auto-release.yml"

    broken = original.replace(
        "  # ci-plan: .github/scripts/release_plan.py::PrePublishGatePlan\n", ""
    ).replace(
        "${{ always() && !cancelled() && needs.pre_publish_gate.result == 'success' && fromJSON(needs.pre_publish_gate.outputs.plan).allow_publish_github }}",
        "${{ always() && !cancelled() && needs.pre_publish_gate.outputs.allow_publish_github == 'true' }}",
    )
    drifted.write_text(broken, encoding="utf-8")
    red = release_spec_mod.check_workflow_drift(drifted)
    assert not red.in_sync
    joined = "\n".join(red.issues)
    assert "# ci-plan:" in joined
    assert "jobs.publish.if" in joined
    assert "legacy flat string-boolean gate" in joined
    assert release_spec_mod.main(["--check", "--workflow", str(drifted)]) == 1

    drifted.write_text(original, encoding="utf-8")
    green = release_spec_mod.check_workflow_drift(drifted)
    assert green.in_sync, green.issues
    assert release_spec_mod.main(["--check", "--workflow", str(drifted)]) == 0


def test_auto_release_workflow_spec_catches_gen043g_raw_event_bypass_red_to_green(
    tmp_path: Path,
) -> None:
    """RED -> GREEN (GEN-043g, soldr#5798): re-introducing raw `github.event_name ==`
    or `inputs.npm_release_ref != ''` in `publish-npm` fails workflow spec drift."""
    original = AUTO_RELEASE_WORKFLOW.read_text(encoding="utf-8")
    drifted = tmp_path / "auto-release.yml"

    reverted = original.replace(
        "if: ${{ fromJSON(needs.prepare.outputs.plan || '{}').use_explicit_npm_release_ref }}",
        "if: github.event_name == 'workflow_dispatch' && inputs.npm_release_ref != ''",
    )
    assert reverted != original
    drifted.write_text(reverted, encoding="utf-8")
    red = release_spec_mod.check_workflow_drift(drifted)
    assert not red.in_sync
    joined = "\n".join(red.issues)
    assert "GEN-043g" in joined
    assert "publish-npm" in joined
    assert "use_explicit_npm_release_ref" in joined
    assert release_spec_mod.main(["--check", "--workflow", str(drifted)]) == 1

    drifted.write_text(original, encoding="utf-8")
    green = release_spec_mod.check_workflow_drift(drifted)
    assert green.in_sync, green.issues
    assert release_spec_mod.main(["--check", "--workflow", str(drifted)]) == 0


@pytest.mark.parametrize(
    ("script_path", "allowed_local"),
    [
        (
            CI_SPEC_SCRIPT,
            {
                "__future__",
                "_workflow_spec_dsl",
                "ci_plan",
                "ci_summary_diagnostics",
                "windows_e2e_policy",
            },
        ),
        (
            AUTO_RELEASE_SPEC_SCRIPT,
            {"__future__", "_workflow_spec_dsl", "release_plan", "dev_build_gate"},
        ),
    ],
)
def test_workflow_spec_scripts_are_stdlib_only(
    script_path: Path, allowed_local: set[str]
) -> None:
    tree = ast.parse(script_path.read_text(encoding="utf-8"))
    imported: set[str] = set()
    for node in ast.walk(tree):
        if isinstance(node, ast.Import):
            imported.update(alias.name.split(".")[0] for alias in node.names)
        elif isinstance(node, ast.ImportFrom) and node.module:
            imported.add(node.module.split(".")[0])
    non_stdlib = {
        name
        for name in imported
        if name not in allowed_local and name not in sys.stdlib_module_names
    }
    assert not non_stdlib, non_stdlib


def test_typed_plan_serialization_matches_ci_lint_workflow_dsl_byte_for_byte(
    tmp_path: Path,
) -> None:
    dsl = cast(_WorkflowDslModule, pytest.importorskip("ci_lint.workflow_dsl"))

    ci_sample = ci_plan_mod.compute_ci_plan(
        ci_plan_mod.CiPlanInput(
            mode=ci_plan_mod.CiModeKind.MINIMAL,
            event=ci_plan_mod.CiEventKind.PULL_REQUEST,
            pr_action=ci_plan_mod.PrEventAction.OTHER,
            ref="refs/pull/42/merge",
            repo_private=False,
            owner_verdict=ci_plan_mod.AttestationVerdict.VERIFIED,
            gate_skip_lint=False,
            docs_only=False,
            rust_changed=True,
            ui_changed=False,
        )
    )
    assert ci_plan_mod.serialize_typed_plan(ci_sample) == dsl.serialize_typed_plan(
        ci_sample
    )
    ci_local_out = tmp_path / "ci_local.out"
    ci_upstream_out = tmp_path / "ci_upstream.out"
    assert ci_plan_mod.write_typed_plan(
        ci_sample, ci_local_out
    ) == dsl.write_typed_plan(ci_sample, ci_upstream_out)
    assert ci_local_out.read_bytes() == ci_upstream_out.read_bytes()

    rel_sample = release_plan_mod.compute_plan(
        release_plan_mod.ReleasePlanInput(
            dry_run=False,
            should_release=True,
            should_publish_github_release=True,
            should_publish_pypi=True,
            should_publish_npm=True,
            github_release_immutable=False,
            promote_run_id="",
            npm_release_ref="",
            ref="refs/heads/main",
            macos_arm64_runner="macos-15",
        )
    )
    assert release_plan_mod.serialize_typed_plan(
        rel_sample
    ) == dsl.serialize_typed_plan(rel_sample)

    gate_samples: tuple[object, ...] = (
        release_plan_mod.PreSmokeGatePlan(allow_smoke=True),
        release_plan_mod.PrePublishGatePlan(
            pre_publish_ok=True,
            allow_publish_github=True,
            allow_publish_pypi_base=True,
            allow_publish_npm_base=False,
        ),
        release_plan_mod.PostGithubGatePlan(allow_verify_github=True),
        release_plan_mod.PostVerifyGatePlan(allow_publish_pypi=False),
        release_plan_mod.PostPypiGatePlan(
            allow_smoke_dylint=True, allow_publish_npm=True
        ),
        release_plan_mod.PostPublishGatePlan(allow_completeness=True),
    )
    for sample in gate_samples:
        assert release_plan_mod.serialize_typed_plan(
            sample
        ) == dsl.serialize_typed_plan(sample)


def test_planner_json_keys_are_exactly_the_declared_fields() -> None:
    """Each serialized plan has one JSON key per declared field, so none can drop out."""
    ci = ci_plan_mod.compute_ci_plan(
        ci_plan_mod.CiPlanInput(
            mode=ci_plan_mod.CiModeKind.MINIMAL,
            event=ci_plan_mod.CiEventKind.PULL_REQUEST,
            pr_action=ci_plan_mod.PrEventAction.OTHER,
            ref="refs/pull/42/merge",
            repo_private=False,
            owner_verdict=ci_plan_mod.AttestationVerdict.VERIFIED,
            gate_skip_lint=False,
            docs_only=False,
            rust_changed=True,
            ui_changed=False,
        )
    )
    rel = release_plan_mod.compute_plan(
        release_plan_mod.ReleasePlanInput(
            dry_run=False,
            should_release=True,
            should_publish_github_release=True,
            should_publish_pypi=True,
            should_publish_npm=True,
            github_release_immutable=False,
            promote_run_id="",
            npm_release_ref="",
            ref="refs/heads/main",
            macos_arm64_runner="macos-15",
        )
    )
    ci_keys = set(json.loads(ci_plan_mod.serialize_typed_plan(ci)))
    assert ci_keys == {item.name for item in fields(ci)}
    reasons_keys = set(json.loads(ci_plan_mod.serialize_typed_plan(ci.reasons)))
    assert reasons_keys == {item.name for item in fields(ci.reasons)}
    rel_keys = set(json.loads(release_plan_mod.serialize_typed_plan(rel)))
    assert rel_keys == {item.name for item in fields(rel)}
    gate_plans = (
        release_plan_mod.PreSmokeGatePlan(allow_smoke=True),
        release_plan_mod.PrePublishGatePlan(
            pre_publish_ok=True,
            allow_publish_github=True,
            allow_publish_pypi_base=True,
            allow_publish_npm_base=False,
        ),
        release_plan_mod.PostGithubGatePlan(allow_verify_github=True),
        release_plan_mod.PostVerifyGatePlan(allow_publish_pypi=False),
        release_plan_mod.PostPypiGatePlan(
            allow_smoke_dylint=True, allow_publish_npm=True
        ),
        release_plan_mod.PostPublishGatePlan(allow_completeness=True),
    )
    assert len(gate_plans) == 6
    assert set(json.loads(release_plan_mod.serialize_typed_plan(gate_plans[0]))) == {
        "allow_smoke"
    }
    assert set(json.loads(release_plan_mod.serialize_typed_plan(gate_plans[1]))) == {
        item.name for item in fields(gate_plans[1])
    }
    assert set(json.loads(release_plan_mod.serialize_typed_plan(gate_plans[4]))) == {
        item.name for item in fields(gate_plans[4])
    }


def test_dsl_expressions_match_ci_lint_workflow_dsl_byte_for_byte() -> None:
    dsl = cast(_WorkflowDslModule, pytest.importorskip("ci_lint.workflow_dsl"))

    up_ci = dsl.plan_ref(
        "ci-mode", ci_plan_mod.CiPlan, script_path=".github/scripts/ci_plan.py"
    )
    ci_contract = ci_spec_mod.build_contract()
    ci_gates = {g.job_id: g.gate.expression for g in ci_contract.job_gates}
    assert ci_contract.planners[0].binding.comment() == up_ci.binding().comment()
    assert (
        ci_gates["lint-docs"]
        == dsl.when_plan(up_ci.field(lambda p: p.run_lint_docs)).expression
    )
    assert (
        ci_gates["lint-pool"] == "${{ fromJSON(needs.ci-mode.outputs.plan).run_lint }}"
    )
    assert ci_gates["lint"] == "${{ fromJSON(needs.ci-mode.outputs.plan).run_lint }}"
    assert (
        ci_gates["build-linux-x64"]
        == dsl.when_plan(up_ci.field(lambda p: p.run_build_linux_x64_serial)).expression
    )
    assert (
        ci_gates["build-linux-x64-mq"]
        == dsl.when_plan(up_ci.field(lambda p: p.run_build_linux_x64_mq)).expression
    )

    up_pre_pub = dsl.plan_ref(
        "pre_publish_gate",
        release_plan_mod.PrePublishGatePlan,
        script_path=".github/scripts/release_plan.py",
    )
    up_post_pypi = dsl.plan_ref(
        "post_pypi_gate",
        release_plan_mod.PostPypiGatePlan,
        script_path=".github/scripts/release_plan.py",
    )
    rel_contract = release_spec_mod.build_contract()
    rel_gates = {g.job_id: g.gate.expression for g in rel_contract.job_gates}
    assert (
        rel_gates["publish"]
        == dsl.when_gated(up_pre_pub.field(lambda p: p.allow_publish_github)).expression
    )
    assert (
        rel_gates["smoke-published-dylint"]
        == dsl.when_gated(up_post_pypi.field(lambda p: p.allow_smoke_dylint)).expression
    )
    assert (
        rel_gates["publish-npm"]
        == dsl.when_gated(up_post_pypi.field(lambda p: p.allow_publish_npm)).expression
    )


@dataclass(frozen=True)
class _TypecheckRun:
    returncode: int
    output: str


def _run_basedpyright_snippet(
    basedpyright_bin: str,
    tmp_path: Path,
    name: str,
    source: str,
    extra_paths: tuple[Path, ...],
) -> _TypecheckRun:
    target = tmp_path / name
    target.write_text(source, encoding="utf-8")
    cfg = tmp_path / f"{target.stem}_pyrightconfig.json"
    cfg.write_text(
        json.dumps(
            {
                "typeCheckingMode": "strict",
                "pythonVersion": "3.13",
                "reportUnnecessaryComparison": "error",
                "reportUnnecessaryContains": "error",
                "reportMatchNotExhaustive": "error",
                "extraPaths": [str(path) for path in extra_paths],
                "include": [target.name],
            }
        ),
        encoding="utf-8",
    )
    res = run_captured(
        [basedpyright_bin, "-p", str(cfg), "--baselinemode", "discard"],
        cwd=tmp_path,
        capture_output=True,
        text=True,
    )
    return _TypecheckRun(res.returncode, res.stdout + res.stderr)


@pytest.mark.parametrize(
    (
        "dsl_module",
        "plan_import",
        "plan_cls",
        "good_field",
        "typo_field",
        "bad_field",
        "gate_fn",
    ),
    [
        (
            "ci_workflow_spec",
            "from ci_plan import CiPlan",
            "CiPlan",
            "run_lint",
            "run_lintt",
            "expected_lint_result",
            "when_plan",
        ),
        (
            "auto_release_workflow_spec",
            "from release_plan import ReleasePlan",
            "ReleasePlan",
            "run_build",
            "run_buildd",
            "macos_arm64_runner",
            "when_gated",
        ),
        (
            "ci_lint.workflow_dsl",
            "from ci_plan import CiPlan",
            "CiPlan",
            "run_build_linux_x64_mq",
            "run_build_linux_x64_mqq",
            "expected_lint_result",
            "when_plan",
        ),
        (
            "ci_lint.workflow_dsl",
            "from release_plan import ReleasePlan",
            "ReleasePlan",
            "run_execution_contract",
            "run_execution_contractt",
            "macos_arm64_runner",
            "when_gated",
        ),
    ],
)
def test_basedpyright_strict_rejects_typo_and_non_bool_gate_red_to_green(
    tmp_path: Path,
    dsl_module: str,
    plan_import: str,
    plan_cls: str,
    good_field: str,
    typo_field: str,
    bad_field: str,
    gate_fn: str,
) -> None:
    """RED -> GREEN: prove `basedpyright --strict` catches misspelled fields and
    non-bool fields passed to `when_plan(Expr[bool])` / `when_gated(Expr[bool])`."""
    basedpyright_bin = shutil.which("pyrighter") or shutil.which("basedpyright")
    if basedpyright_bin is None:
        pytest.skip("pyrighter not on PATH")

    extra_paths: list[Path] = [SCRIPTS_DIR, REPO_ROOT / "src"]
    if dsl_module == "ci_lint.workflow_dsl":
        mod = pytest.importorskip("ci_lint.workflow_dsl")
        mod_file = mod.__file__
        assert isinstance(mod_file, str)
        extra_paths.append(Path(mod_file).resolve().parents[1])

    slug = f"{dsl_module.replace('.', '_')}_{plan_cls}"
    header = (
        "# pyright: strict, reportUnnecessaryComparison=error, "
        "reportUnnecessaryContains=error, reportMatchNotExhaustive=error\n"
        f"{plan_import}\n"
        f"from {dsl_module} import plan_ref, {gate_fn}\n"
        f'PLAN = plan_ref("plan", {plan_cls})\n'
    )

    ok_run = _run_basedpyright_snippet(
        basedpyright_bin,
        tmp_path,
        f"good_{slug}.py",
        header + f"_gate = {gate_fn}(PLAN.field(lambda p: p.{good_field}))\n",
        tuple(extra_paths),
    )
    assert ok_run.returncode == 0, ok_run.output

    typo_run = _run_basedpyright_snippet(
        basedpyright_bin,
        tmp_path,
        f"bad_typo_{slug}.py",
        header + f"_gate = {gate_fn}(PLAN.field(lambda p: p.{typo_field}))\n",
        tuple(extra_paths),
    )
    assert typo_run.returncode != 0
    assert typo_field in typo_run.output

    type_run = _run_basedpyright_snippet(
        basedpyright_bin,
        tmp_path,
        f"bad_type_{slug}.py",
        header + f"_gate = {gate_fn}(PLAN.field(lambda p: p.{bad_field}))\n",
        tuple(extra_paths),
    )
    assert type_run.returncode != 0
    assert "Expr[bool]" in type_run.output or "PlanField[" in type_run.output


def test_ci_and_auto_release_pass_gen043f_and_catch_mutations() -> None:
    """Prove `ci.yml` and `auto-release.yml` have 0 violations + 0 needs_review
    under `GEN-043f`, and that field typos, non-bool bare `if:`, and unguarded
    bridged `fromJSON` trigger `GEN-043f` violations."""
    typed_plan = cast(_TypedPlanModule, pytest.importorskip("ci_lint.rules.typed_plan"))
    finding_mod = importlib.import_module("ci_lint.finding")
    status_violation = finding_mod.Status.VIOLATION

    # GREEN: ci.yml
    ci_rel = ".github/workflows/ci.yml"
    ci_text = CI_WORKFLOW.read_text(encoding="utf-8")
    ci_doc: object = yaml.safe_load(ci_text)
    assert (
        typed_plan.check_typed_plan_contract(REPO_ROOT, ci_rel, ci_doc, ci_text) == []
    )

    # RED: ci.yml typo + non-bool bare if:
    ci_mutated = ci_text.replace(
        "fromJSON(needs.ci-mode.outputs.plan).run_lint_docs",
        "fromJSON(needs.ci-mode.outputs.plan).run_lint_docss",
    ).replace(
        "fromJSON(needs.ci-mode.outputs.plan).run_signed_lint",
        "fromJSON(needs.ci-mode.outputs.plan).expected_lint_result",
    )
    ci_findings = typed_plan.check_typed_plan_contract(
        REPO_ROOT, ci_rel, yaml.safe_load(ci_mutated), ci_mutated
    )
    ci_msgs = "\n".join(f.message for f in ci_findings if f.status == status_violation)
    assert "run_lint_docss" in ci_msgs, ci_msgs
    assert "expected_lint_result" in ci_msgs, ci_msgs

    # GREEN: auto-release.yml
    rel_rel = ".github/workflows/auto-release.yml"
    rel_text = AUTO_RELEASE_WORKFLOW.read_text(encoding="utf-8")
    rel_doc: object = yaml.safe_load(rel_text)
    assert (
        typed_plan.check_typed_plan_contract(REPO_ROOT, rel_rel, rel_doc, rel_text)
        == []
    )

    # RED: auto-release.yml typo + unguarded bridged fromJSON
    rel_mutated = rel_text.replace(
        "needs.pre_publish_gate.result == 'success' && fromJSON(needs.pre_publish_gate.outputs.plan).allow_publish_github",
        "fromJSON(needs.pre_publish_gate.outputs.plan).allow_publish_githubb",
    )
    rel_findings = typed_plan.check_typed_plan_contract(
        REPO_ROOT, rel_rel, yaml.safe_load(rel_mutated), rel_mutated
    )
    rel_msgs = "\n".join(
        f.message for f in rel_findings if f.status == status_violation
    )
    assert "allow_publish_githubb" in rel_msgs, rel_msgs
    assert "unguarded" in rel_msgs.lower(), rel_msgs


def test_ci_summary_and_release_plan_needs_parse_typed_plan_json() -> None:
    """Verify `ci_summary.py` and `release_plan.py` read booleans directly from
    `outputs.plan` JSON payloads when legacy flat outputs are omitted."""
    import ci_summary as summary_mod

    ci_plan = ci_plan_mod.compute_ci_plan(
        ci_plan_mod.CiPlanInput(
            mode=ci_plan_mod.CiModeKind.MINIMAL,
            event=ci_plan_mod.CiEventKind.PULL_REQUEST,
            pr_action=ci_plan_mod.PrEventAction.OTHER,
            ref="refs/pull/99/merge",
            repo_private=False,
            owner_verdict=ci_plan_mod.AttestationVerdict.UNATTESTED,
            gate_skip_lint=False,
            docs_only=True,
            rust_changed=False,
            ui_changed=False,
        )
    )
    ci_needs = summary_mod.JsonDocument(
        {
            "ci-mode": {
                "result": "success",
                "outputs": {"plan": ci_plan.to_plan_json()},
            }
        }
    )
    assert (
        summary_mod.parse_ci_mode_output_bool(
            ci_needs, "run_build_linux_x64", default=True
        )
        is False
    )
    assert (
        summary_mod.parse_ci_mode_output_bool(
            ci_needs, "owner_unattested", default=False
        )
        is True
    )
    assert (
        summary_mod.parse_ci_mode_output_bool(ci_needs, "docs_only", default=False)
        is True
    )

    pre_pub_plan = release_plan_mod.PrePublishGatePlan(
        pre_publish_ok=True,
        allow_publish_github=True,
        allow_publish_pypi_base=True,
        allow_publish_npm_base=False,
    )
    rel_needs = release_plan_mod.parse_needs_json(
        json.dumps(
            {
                "pre_publish_gate": {
                    "result": "success",
                    "outputs": {
                        "plan": release_plan_mod.serialize_typed_plan(pre_pub_plan)
                    },
                }
            }
        )
    )
    assert rel_needs.output_bool("pre_publish_gate", "pre_publish_ok") is True
    assert rel_needs.output_bool("pre_publish_gate", "allow_publish_npm_base") is False
