"""Pilot #1 tests for `PlanRef[T]`/`Expr[T]` typed workflow DSL + `GEN-043f` (soldr#5607)."""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import ast
import importlib
import json
import shutil
import sys
from collections.abc import Callable
from dataclasses import dataclass
from pathlib import Path
from typing import Protocol, TypeVar, cast

import pytest
import yaml

REPO_ROOT = Path(__file__).resolve().parents[1]
SCRIPTS_DIR = REPO_ROOT / ".github" / "scripts"
WORKFLOW_PATH = REPO_ROOT / ".github" / "workflows" / "cache-budget.yml"
SPEC_SCRIPT = SCRIPTS_DIR / "cache_budget_workflow_spec.py"

if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

import cache_budget_plan as plan_mod  # noqa: E402
import cache_budget_workflow_spec as spec_mod  # noqa: E402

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
    def forge_quick_runs_on(self) -> str | tuple[str, ...]: ...
    def routed_quick_runs_on(self, router_job: str) -> str: ...


def test_cache_budget_workflow_spec_is_in_sync_with_yaml() -> None:
    report = spec_mod.check_workflow_drift(WORKFLOW_PATH)
    assert report.in_sync, report.issues
    assert spec_mod.main(["--check", "--workflow", str(WORKFLOW_PATH)]) == 0


def test_cache_budget_workflow_spec_catches_drift_red_to_green(tmp_path: Path) -> None:
    original = WORKFLOW_PATH.read_text(encoding="utf-8")
    drifted = tmp_path / "cache-budget.yml"

    # RED: revert to flat stringly gate and drop `# ci-plan:` header.
    broken = original.replace(
        "  # ci-plan: .github/scripts/cache_budget_plan.py::CacheBudgetPlan\n", ""
    ).replace(
        "${{ fromJSON(needs.plan.outputs.plan).run_ci_pre }}",
        "${{ needs.plan.outputs.run_ci_pre == 'true' }}",
    )
    drifted.write_text(broken, encoding="utf-8")
    red = spec_mod.check_workflow_drift(drifted)
    assert not red.in_sync
    joined = "\n".join(red.issues)
    assert "# ci-plan:" in joined
    assert "jobs.ci-pre.if" in joined
    assert "legacy flat string-boolean gate" in joined
    assert spec_mod.main(["--check", "--workflow", str(drifted)]) == 1

    # GREEN: exact typed contract passes cleanly.
    drifted.write_text(original, encoding="utf-8")
    green = spec_mod.check_workflow_drift(drifted)
    assert green.in_sync, green.issues
    assert spec_mod.main(["--check", "--workflow", str(drifted)]) == 0


def test_cache_budget_workflow_spec_rejects_push_trigger_red_to_green(
    tmp_path: Path,
) -> None:
    """RED -> GREEN (soldr#5628): re-adding `on: push:` fails workflow drift check."""
    original = WORKFLOW_PATH.read_text(encoding="utf-8")
    drifted = tmp_path / "cache-budget.yml"

    # RED: re-introducing `on: push:` triggers feature-branch churn and fails spec.
    with_push = original.replace(
        "on:\n",
        "on:\n  push:\n    branches-ignore:\n      - main\n",
        1,
    )
    drifted.write_text(with_push, encoding="utf-8")
    red = spec_mod.check_workflow_drift(drifted)
    assert not red.in_sync
    joined = "\n".join(red.issues)
    assert "push" in joined
    assert spec_mod.main(["--check", "--workflow", str(drifted)]) == 1

    # GREEN: actual workflow without `on: push:` passes cleanly.
    drifted.write_text(original, encoding="utf-8")
    green = spec_mod.check_workflow_drift(drifted)
    assert green.in_sync, green.issues
    assert spec_mod.main(["--check", "--workflow", str(drifted)]) == 0


def test_cache_budget_workflow_spec_is_stdlib_only() -> None:
    tree = ast.parse(SPEC_SCRIPT.read_text(encoding="utf-8"))
    imported: set[str] = set()
    for node in ast.walk(tree):
        if isinstance(node, ast.Import):
            imported.update(alias.name.split(".")[0] for alias in node.names)
        elif isinstance(node, ast.ImportFrom) and node.module:
            imported.add(node.module.split(".")[0])
    non_stdlib = {
        name
        for name in imported
        if name not in {"__future__", "_workflow_spec_dsl", "cache_budget_plan"}
        and name not in sys.stdlib_module_names
    }
    assert not non_stdlib, non_stdlib


def test_typed_plan_serialization_matches_ci_lint_workflow_dsl_byte_for_byte(
    tmp_path: Path,
) -> None:
    dsl = cast(_WorkflowDslModule, pytest.importorskip("ci_lint.workflow_dsl"))
    samples = (
        plan_mod.CacheBudgetPlan(
            run_ci_pre=True,
            run_janitor=True,
            run_budget=True,
            run_queue_sweep=False,
            summary="schedule",
        ),
        plan_mod.CacheBudgetPlan(
            run_ci_pre=True,
            run_janitor=False,
            run_budget=True,
            run_queue_sweep=True,
            summary="workflow-dispatch",
        ),
        plan_mod.CacheBudgetPlan(
            run_ci_pre=False,
            run_janitor=False,
            run_budget=False,
            run_queue_sweep=True,
            summary="workflow-run-merge-group",
        ),
    )
    for idx, sample in enumerate(samples):
        assert plan_mod.serialize_typed_plan(sample) == dsl.serialize_typed_plan(sample)
        local_out = tmp_path / f"local_{idx}.out"
        upstream_out = tmp_path / f"upstream_{idx}.out"
        local_json = plan_mod.write_typed_plan(sample, local_out)
        upstream_json = dsl.write_typed_plan(sample, upstream_out)
        assert local_json == upstream_json
        assert local_out.read_bytes() == upstream_out.read_bytes()


def test_dsl_expressions_match_ci_lint_workflow_dsl_byte_for_byte() -> None:
    dsl = cast(_WorkflowDslModule, pytest.importorskip("ci_lint.workflow_dsl"))
    upstream_plan = dsl.plan_ref(
        "plan",
        plan_mod.CacheBudgetPlan,
        script_path=".github/scripts/cache_budget_plan.py",
    )
    contract = spec_mod.build_contract()
    assert contract.plan_binding.comment() == upstream_plan.binding().comment()
    assert contract.plan_runs_on == dsl.forge_quick_runs_on()
    assert contract.queue_sweep_runs_on == dsl.routed_quick_runs_on("plan")
    assert (
        contract.ci_pre_gate.expression
        == dsl.when_plan(upstream_plan.field(lambda p: p.run_ci_pre)).expression
    )
    assert (
        contract.ci_pre_run_janitor.as_gha()
        == upstream_plan.field(lambda p: p.run_janitor).as_gha()
    )
    assert (
        contract.ci_pre_run_budget.as_gha()
        == upstream_plan.field(lambda p: p.run_budget).as_gha()
    )
    assert (
        contract.queue_sweep_gate.expression
        == dsl.when_plan(upstream_plan.field(lambda p: p.run_queue_sweep)).expression
    )
    assert (
        contract.closed_pr_cleanup_gate.expression
        == dsl.when_plan(
            upstream_plan.field(lambda p: p.run_closed_pr_cleanup)
        ).expression
    )
    assert contract.closed_pr_cleanup_runs_on == dsl.routed_quick_runs_on("plan")


def test_cache_budget_workflow_spec_catches_gen043g_raw_event_bypass_red_to_green(
    tmp_path: Path,
) -> None:
    """RED -> GREEN (GEN-043g, soldr#5798): re-introducing raw `github.event_name ==`
    or `github.event.pull_request.number` in `closed-pr-cleanup` fails drift check."""
    original = WORKFLOW_PATH.read_text(encoding="utf-8")
    drifted = tmp_path / "cache-budget.yml"

    reverted = (
        original.replace(
            "if: ${{ fromJSON(needs.plan.outputs.plan).run_closed_pr_cleanup }}",
            "if: ${{ github.event_name == 'pull_request' }}",
        )
        .replace(
            "ref: ${{ fromJSON(needs.plan.outputs.plan || '{}').default_branch }}",
            "ref: ${{ github.event.repository.default_branch }}",
        )
        .replace(
            "PR_REF: ${{ fromJSON(needs.plan.outputs.plan || '{}').closed_pr_ref }}",
            "PR_REF: refs/pull/${{ github.event.pull_request.number }}/merge",
        )
    )
    assert reverted != original
    drifted.write_text(reverted, encoding="utf-8")
    red = spec_mod.check_workflow_drift(drifted)
    assert not red.in_sync
    joined = "\n".join(red.issues)
    assert "GEN-043g" in joined
    assert "closed-pr-cleanup" in joined
    assert "github.event.pull_request.number" in joined
    assert "github.event.repository.default_branch" in joined
    assert spec_mod.main(["--check", "--workflow", str(drifted)]) == 1

    drifted.write_text(original, encoding="utf-8")
    green = spec_mod.check_workflow_drift(drifted)
    assert green.in_sync, green.issues
    assert spec_mod.main(["--check", "--workflow", str(drifted)]) == 0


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
    "dsl_module", ["cache_budget_workflow_spec", "ci_lint.workflow_dsl"]
)
def test_basedpyright_strict_rejects_typo_and_str_gate_red_to_green(
    tmp_path: Path, dsl_module: str
) -> None:
    """RED -> GREEN: prove `basedpyright --strict` catches misspelled fields and
    passing `Expr[str]` (`p.summary`) into `when_plan(Expr[bool])` statically."""
    basedpyright_bin = shutil.which("pyrighter") or shutil.which("basedpyright")
    if basedpyright_bin is None:
        pytest.skip("pyrighter not on PATH")

    extra_paths: list[Path] = [SCRIPTS_DIR]
    if dsl_module == "ci_lint.workflow_dsl":
        mod = pytest.importorskip("ci_lint.workflow_dsl")
        mod_file = getattr(mod, "__file__", None)
        assert isinstance(mod_file, str)
        extra_paths.append(Path(mod_file).resolve().parents[1])

    header = (
        "# pyright: strict, reportUnnecessaryComparison=error, "
        "reportUnnecessaryContains=error, reportMatchNotExhaustive=error\n"
        "from cache_budget_plan import CacheBudgetPlan\n"
        f"from {dsl_module} import plan_ref, when_plan\n"
        'PLAN = plan_ref("plan", CacheBudgetPlan)\n'
    )

    # GREEN: valid bool field passes strict type-checking.
    ok_run = _run_basedpyright_snippet(
        basedpyright_bin,
        tmp_path,
        f"good_{dsl_module.replace('.', '_')}.py",
        header + "_gate = when_plan(PLAN.field(lambda p: p.run_ci_pre))\n",
        tuple(extra_paths),
    )
    assert ok_run.returncode == 0, ok_run.output

    # RED #1: misspelled field `p.run_ci_pree` fails statically.
    typo_run = _run_basedpyright_snippet(
        basedpyright_bin,
        tmp_path,
        f"bad_typo_{dsl_module.replace('.', '_')}.py",
        header + "_gate = when_plan(PLAN.field(lambda p: p.run_ci_pree))\n",
        tuple(extra_paths),
    )
    assert typo_run.returncode != 0
    assert "run_ci_pree" in typo_run.output

    # RED #2: passing `Expr[str]` (`p.summary`) to `when_plan(Expr[bool])` fails statically.
    type_run = _run_basedpyright_snippet(
        basedpyright_bin,
        tmp_path,
        f"bad_type_{dsl_module.replace('.', '_')}.py",
        header + "_gate = when_plan(PLAN.field(lambda p: p.summary))\n",
        tuple(extra_paths),
    )
    assert type_run.returncode != 0
    assert "PlanField[str]" in type_run.output or "Expr[bool]" in type_run.output


def test_cache_budget_yml_passes_gen043f_zero_findings_and_catches_mutations(
    tmp_path: Path,
) -> None:
    """Prove `cache-budget.yml` has 0 violations and 0 needs_review under `GEN-043f`,
    and that mutating a field typo or non-bool gate triggers `GEN-043f` violations."""
    typed_plan = cast(_TypedPlanModule, pytest.importorskip("ci_lint.rules.typed_plan"))
    finding_mod = importlib.import_module("ci_lint.finding")
    status_violation = finding_mod.Status.VIOLATION

    wf_rel = ".github/workflows/cache-budget.yml"
    text = WORKFLOW_PATH.read_text(encoding="utf-8")
    doc: object = yaml.safe_load(text)
    findings = typed_plan.check_typed_plan_contract(REPO_ROOT, wf_rel, doc, text)
    assert findings == [], [(f.status, f.message) for f in findings]

    # RED: typo field `run_ci_pree` + non-bool `summary` in `if:` both fail GEN-043f.
    mutated_text = text.replace(
        "fromJSON(needs.plan.outputs.plan).run_ci_pre",
        "fromJSON(needs.plan.outputs.plan).run_ci_pree",
    ).replace(
        "fromJSON(needs.plan.outputs.plan).run_queue_sweep",
        "fromJSON(needs.plan.outputs.plan).summary",
    )
    mutated_doc: object = yaml.safe_load(mutated_text)
    mutated_findings = typed_plan.check_typed_plan_contract(
        REPO_ROOT, wf_rel, mutated_doc, mutated_text
    )
    violations = [f for f in mutated_findings if f.status == status_violation]
    messages = "\n".join(f.message for f in violations)
    assert "run_ci_pree" in messages, messages
    assert "summary" in messages, messages
