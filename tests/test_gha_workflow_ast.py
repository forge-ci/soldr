"""Unit tests for `.github/scripts/gha_workflow_ast.py` (GEN-043g / EXPR-009, #5798)."""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import sys
from pathlib import Path

import pytest

REPO_ROOT = Path(__file__).resolve().parents[1]
SCRIPTS_DIR = REPO_ROOT / ".github" / "scripts"
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

import gha_workflow_ast as gha_ast  # noqa: E402


def _write_sample_plan_script(root: Path, rel: str = "plan.py") -> None:
    target = root / rel
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_text(
        """\
from dataclasses import dataclass

@dataclass(frozen=True)
class NestedConfig:
    enable_retry: bool

@dataclass(frozen=True)
class SamplePlan:
    run_lint: bool
    run_full_e2e: bool
    is_push: bool
    base_sha: str
    expected_sha: str
    nested: NestedConfig
""",
        encoding="utf-8",
    )


# --- Layer 1: YAML Workflow AST tests -----------------------------------------


def test_parse_workflow_ast_preserves_exact_lines_bindings_and_transitive_needs() -> (
    None
):
    yaml_text = """\
name: Demo
run-name: ${{ github.event.pull_request.title || 'Demo' }}
env:
  TOP_TAG: ${{ github.event_name == 'pull_request' && 'pr' || '' }}
jobs:
  root-helper:
    if: ${{ !cancelled() && github.event_name == 'merge_group' }}
    runs-on: ubuntu-24.04
    steps:
      - run: echo ok

  # Planner job comment
  # ci-plan: .github/scripts/plan.py::SamplePlan
  planner:
    runs-on: ubuntu-24.04
    outputs:
      plan: ${{ steps.p.outputs.plan }}
    steps:
      - id: p
        run: echo plan

  middle:
    needs: planner
    runs-on: ubuntu-24.04
    steps:
      - name: Run script
        run: |
          echo first
          echo "${{ github.event.pull_request.head.sha }}"

  leaf:
    needs:
      - middle
    runs-on: ubuntu-24.04
    steps:
      - id: check
        if: ${{ github.ref == 'refs/heads/main' }}
        run: echo leaf
"""
    wf = gha_ast.parse_workflow_ast(yaml_text, path="demo.yml")
    assert wf.name is not None and wf.name.span.line == 1
    assert wf.run_name is not None and wf.run_name.span.line == 2
    assert len(wf.top_env) == 1 and wf.top_env[0].span.line == 4

    planner = wf.job_by_id("planner")
    assert planner is not None
    assert planner.span.line == 14
    assert planner.ci_plan_binding == gha_ast.CiPlanBinding(
        script_path=".github/scripts/plan.py",
        dataclass_name="SamplePlan",
        output_key="plan",
        line=13,
    )

    assert [j.job_id for j in wf.planner_jobs()] == ["planner"]
    assert [j.job_id for j in wf.downstream_jobs()] == ["middle", "leaf"]
    assert wf.transitive_needs("leaf") == frozenset({"middle", "planner"})

    middle = wf.job_by_id("middle")
    assert middle is not None
    run_scalar = middle.steps[0].run
    assert run_scalar is not None
    spans = gha_ast.extract_expr_spans(run_scalar)
    assert len(spans) == 1
    assert spans[0].source == "github.event.pull_request.head.sha"
    assert spans[0].line == 29


# --- Layer 2: `${{ ... }}` extraction & recursive-descent expression parser ---


def test_extract_expr_spans_respects_single_quoted_braces_and_escapes() -> None:
    scalar = gha_ast.ScalarField(
        key="VAL",
        value="prefix ${{ format('it''s }} ok', github.sha) }} mid ${{ inputs.x }}",
        span=gha_ast.SourceSpan(10, 5),
        value_span=gha_ast.SourceSpan(10, 10),
    )
    spans = gha_ast.extract_expr_spans(scalar)
    assert [s.source for s in spans] == [
        "format('it''s }} ok', github.sha)",
        "inputs.x",
    ]
    parsed = gha_ast.parse_gha_expr(spans[0].source)
    assert parsed == gha_ast.CallNode(
        name="format",
        args=(
            gha_ast.LiteralNode("it's }} ok"),
            gha_ast.PropAccessNode(gha_ast.IdentNode("github"), "sha"),
        ),
    )


def test_parse_gha_expr_precedence_hyphen_idents_wildcards_and_indexing() -> None:
    expr = gha_ast.parse_gha_expr(
        "!contains(needs.*.result, 'failure') && "
        "fromJSON(needs.ci-mode.outputs.plan || '{}').run_lint == true || "
        "github['event']['pull_request'].labels[0].name != null"
    )
    assert isinstance(expr, gha_ast.BinaryOpNode)
    assert expr.op is gha_ast.BinaryOp.OR
    assert isinstance(expr.left, gha_ast.BinaryOpNode)
    assert expr.left.op is gha_ast.BinaryOp.AND

    neg_call = expr.left.left
    assert isinstance(neg_call, gha_ast.UnaryOpNode)
    assert neg_call.op is gha_ast.UnaryOp.NOT
    assert isinstance(neg_call.operand, gha_ast.CallNode)
    assert neg_call.operand.name == "contains"

    # Verify wildcard property access `needs.*.result`.
    wildcard_arg = neg_call.operand.args[0]
    assert wildcard_arg == gha_ast.PropAccessNode(
        gha_ast.PropAccessNode(gha_ast.IdentNode("needs"), "*"), "result"
    )

    # Verify right side bracket indexing chain.
    assert isinstance(expr.right, gha_ast.BinaryOpNode)
    assert expr.right.op is gha_ast.BinaryOp.NE
    assert expr.right.right == gha_ast.LiteralNode(None)


def test_parse_gha_expr_numbers_and_errors() -> None:
    assert gha_ast.parse_gha_expr("0x10") == gha_ast.LiteralNode(16)
    assert gha_ast.parse_gha_expr("-42") == gha_ast.LiteralNode(-42)
    assert gha_ast.parse_gha_expr("3.5") == gha_ast.LiteralNode(3.5)

    with pytest.raises(gha_ast.ExprParseError):
        gha_ast.parse_gha_expr("'unterminated")
    with pytest.raises(gha_ast.ExprParseError):
        gha_ast.parse_gha_expr("github.event_name ==")
    with pytest.raises(gha_ast.ExprParseError):
        gha_ast.parse_gha_expr("a && b )")


# --- Layer 3: AST Walker & GEN-043g (EXPR-009) rule enforcement ---------------


def test_gen043g_checks_nested_dataclass_fields_and_bracket_indexing(
    tmp_path: Path,
) -> None:
    _write_sample_plan_script(tmp_path, ".github/scripts/plan.py")
    wf_text = """\
name: Nested
on: [push]
jobs:
  # ci-plan: .github/scripts/plan.py::SamplePlan
  plan:
    runs-on: ubuntu-24.04
    outputs:
      plan: ${{ steps.p.outputs.plan }}
    steps:
      - id: p
        run: echo ok

  consumer:
    needs: plan
    if: ${{ fromJSON(needs.plan.outputs.plan).nested.enable_retry }}
    runs-on: ubuntu-24.04
    env:
      BAD_NESTED: ${{ fromJSON(needs.plan.outputs.plan).nested.missing_leaf }}
      BAD_BRACKET: ${{ fromJSON(needs.plan.outputs.plan)['bogus_key'] }}
      BAD_SCALAR_SUB: ${{ fromJSON(needs.plan.outputs.plan).run_lint.extra }}
      BAD_INDEX_PAYLOAD: ${{ github['event']['merge_group']['base_sha'] }}
    steps:
      - run: echo ok
"""
    wf = gha_ast.parse_workflow_ast(wf_text, path="nested.yml")
    violations = gha_ast.check_gen043g_workflow(wf, repo_root=tmp_path)
    codes_by_site = {(v.site, v.code) for v in violations}
    assert (
        "job.env.BAD_NESTED",
        gha_ast.ViolationCode.UNKNOWN_PLAN_FIELD,
    ) in codes_by_site
    assert (
        "job.env.BAD_BRACKET",
        gha_ast.ViolationCode.UNKNOWN_PLAN_FIELD,
    ) in codes_by_site
    assert (
        "job.env.BAD_SCALAR_SUB",
        gha_ast.ViolationCode.UNKNOWN_PLAN_FIELD,
    ) in codes_by_site
    assert (
        "job.env.BAD_INDEX_PAYLOAD",
        gha_ast.ViolationCode.RAW_EVENT_PAYLOAD,
    ) in codes_by_site
    assert len(violations) == 4


def test_gen043g_rejects_unguarded_fromjson_in_outputs_and_bridged_contexts(
    tmp_path: Path,
) -> None:
    _write_sample_plan_script(tmp_path, ".github/scripts/plan.py")
    wf_text = """\
name: Guarded
on: [push]
jobs:
  # ci-plan: .github/scripts/plan.py::SamplePlan
  plan:
    runs-on: ubuntu-24.04
    outputs:
      plan: ${{ steps.p.outputs.plan }}
    steps:
      - id: p
        run: echo ok

  bad-outputs:
    needs: plan
    runs-on: ubuntu-24.04
    outputs:
      flag: ${{ fromJSON(needs.plan.outputs.plan).run_lint }}
    steps:
      - run: echo ok

  good-outputs:
    needs: plan
    runs-on: ubuntu-24.04
    outputs:
      flag: ${{ fromJSON(needs.plan.outputs.plan || '{}').run_lint }}
    steps:
      - run: echo ok

  bad-always:
    needs: plan
    if: ${{ always() && fromJSON(needs.plan.outputs.plan).run_full_e2e }}
    runs-on: ubuntu-24.04
    steps:
      - run: echo ok

  bad-not-cancelled:
    needs: plan
    if: ${{ !cancelled() && fromJSON(needs.plan.outputs.plan).run_full_e2e }}
    runs-on: ubuntu-24.04
    steps:
      - run: echo ok

  bad-bridged-env:
    needs: plan
    if: ${{ always() && github.event.action != 'closed' }}
    runs-on: ubuntu-24.04
    env:
      UNSAFE: ${{ fromJSON(needs.plan.outputs.plan).run_lint }}
      SAFE: ${{ fromJSON(needs.plan.outputs.plan || '{}').run_lint }}
    steps:
      - run: echo ok

  good-bridged-result-guard:
    needs: plan
    if: ${{ always() && !cancelled() && needs.plan.result == 'success' && fromJSON(needs.plan.outputs.plan).run_full_e2e }}
    runs-on: ubuntu-24.04
    steps:
      - run: echo ok
"""
    wf = gha_ast.parse_workflow_ast(wf_text, path="guarded.yml")
    violations = gha_ast.check_gen043g_workflow(wf, repo_root=tmp_path)
    sites = [(v.job_id, v.site, v.code) for v in violations]
    assert sites == [
        (
            "bad-outputs",
            "job.outputs.flag",
            gha_ast.ViolationCode.UNGUARDED_FROMJSON_PLAN,
        ),
        (
            "bad-always",
            "job.if",
            gha_ast.ViolationCode.UNGUARDED_FROMJSON_PLAN,
        ),
        (
            "bad-not-cancelled",
            "job.if",
            gha_ast.ViolationCode.UNGUARDED_FROMJSON_PLAN,
        ),
        (
            "bad-bridged-env",
            "job.env.UNSAFE",
            gha_ast.ViolationCode.UNGUARDED_FROMJSON_PLAN,
        ),
    ]


def test_gen043g_ignores_comments_string_literals_stage1_and_run004_runs_on(
    tmp_path: Path,
) -> None:
    _write_sample_plan_script(tmp_path, ".github/scripts/plan.py")
    wf_text = """\
name: Clean
run-name: ${{ github.event.pull_request.title || 'Clean' }}
concurrency:
  group: ci-${{ github.event.pull_request.number || github.ref }}
  cancel-in-progress: ${{ github.event_name == 'pull_request' }}
env:
  PR_TAG: ${{ github.event_name == 'pull_request' && format('-pr-{0}', github.event.pull_request.number) || '' }}
jobs:
  cancel-superseded:
    if: ${{ !cancelled() && github.event_name == 'merge_group' }}
    runs-on: ubuntu-24.04
    steps:
      - run: echo root

  # ci-plan: .github/scripts/plan.py::SamplePlan
  plan:
    if: ${{ github.event_name != 'push' }}
    runs-on: ${{ vars.FORGE_QUICK_LABELS != '' && (github.event_name != 'pull_request' || github.event.pull_request.head.repo.full_name == github.repository) && fromJSON(vars.FORGE_QUICK_LABELS) || 'ubuntu-24.04' }}
    outputs:
      plan: ${{ steps.p.outputs.plan }}
    steps:
      - id: p
        env:
          PR_HEAD: ${{ github.event.pull_request.head.sha }}
        run: echo plan

  # Comment mentioning github.event_name == 'pull_request' and github.event.merge_group.base_sha
  consumer:
    needs: plan
    if: ${{ fromJSON(needs.plan.outputs.plan).run_lint }}
    runs-on: ${{ vars.FORGE_QUICK_LABELS != '' && (github.event_name != 'pull_request' || github.event.pull_request.head.repo.full_name == github.repository) && fromJSON(vars.FORGE_QUICK_LABELS) || 'ubuntu-24.04' }}
    env:
      LITERAL_MSG: ${{ 'github.event_name == ''push'' && github.event.pull_request.head.sha' }}
      BASE_SHA: ${{ fromJSON(needs.plan.outputs.plan).base_sha }}
    steps:
      - name: Plain shell text is not a GHA expression
        run: |
          # github.event_name == 'push'
          echo "github.event.pull_request.head.sha"
"""
    wf = gha_ast.parse_workflow_ast(wf_text, path="clean.yml")
    assert gha_ast.check_gen043g_workflow(wf, repo_root=tmp_path) == ()


def test_gen043g_cli_exit_codes_and_path_traversal_rejection(tmp_path: Path) -> None:
    wf_dir = tmp_path / ".github" / "workflows"
    wf_dir.mkdir(parents=True)
    _write_sample_plan_script(tmp_path, ".github/scripts/plan.py")
    wf = wf_dir / "sample.yml"
    wf.write_text(
        """\
name: Sample
on: [push]
jobs:
  # ci-plan: .github/scripts/plan.py::SamplePlan
  plan:
    runs-on: ubuntu-24.04
    outputs:
      plan: ${{ steps.p.outputs.plan }}
    steps:
      - id: p
        run: echo ok
  consumer:
    needs: plan
    if: ${{ fromJSON(needs.plan.outputs.plan).run_lint }}
    runs-on: ubuntu-24.04
    steps:
      - run: echo ok
""",
        encoding="utf-8",
    )
    assert (
        gha_ast.main(
            [
                "--check-all",
                "--workflows-dir",
                str(wf_dir),
                "--repo-root",
                str(tmp_path),
            ]
        )
        == 0
    )

    # Path traversal in `# ci-plan:` is rejected cleanly.
    traversal = wf_dir / "escape.yml"
    traversal.write_text(
        """\
name: Escape
on: [push]
jobs:
  # ci-plan: ../outside.py::SamplePlan
  plan:
    runs-on: ubuntu-24.04
    outputs:
      plan: ${{ steps.p.outputs.plan }}
    steps:
      - id: p
        run: echo ok
  consumer:
    needs: plan
    if: ${{ fromJSON(needs.plan.outputs.plan).run_lint }}
    runs-on: ubuntu-24.04
    steps:
      - run: echo ok
""",
        encoding="utf-8",
    )
    assert (
        gha_ast.main(
            [
                "--check-all",
                "--workflows-dir",
                str(wf_dir),
                "--repo-root",
                str(tmp_path),
            ]
        )
        == 1
    )
