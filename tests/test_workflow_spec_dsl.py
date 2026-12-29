"""Tests for shared `_workflow_spec_dsl.py`, artifact-pair & job-ID parity, and local_gate wiring (#5753)."""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import ast
import sys
from pathlib import Path

import yaml

REPO_ROOT = Path(__file__).resolve().parents[1]
SCRIPTS_DIR = REPO_ROOT / ".github" / "scripts"
WORKFLOWS_DIR = REPO_ROOT / ".github" / "workflows"
DSL_SCRIPT = SCRIPTS_DIR / "_workflow_spec_dsl.py"

for _p in (SCRIPTS_DIR, REPO_ROOT / "ci", REPO_ROOT / "src"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))

import _workflow_spec_dsl as dsl_mod  # noqa: E402
import auto_release_workflow_spec as release_spec_mod  # noqa: E402
import ci_summary_diagnostics as diag_mod  # noqa: E402
import ci_workflow_spec as ci_spec_mod  # noqa: E402
import local_gate as local_gate_mod  # noqa: E402
import release_plan as release_plan_mod  # noqa: E402


def test_workflow_spec_dsl_is_stdlib_only() -> None:
    tree = ast.parse(DSL_SCRIPT.read_text(encoding="utf-8"))
    imported: set[str] = set()
    for node in ast.walk(tree):
        if isinstance(node, ast.Import):
            imported.update(alias.name.split(".")[0] for alias in node.names)
        elif isinstance(node, ast.ImportFrom) and node.module:
            imported.add(node.module.split(".")[0])
    non_stdlib = {
        name
        for name in imported
        if name != "__future__" and name not in sys.stdlib_module_names
    }
    assert not non_stdlib, non_stdlib


def test_all_workflows_pass_artifact_pair_and_reusable_call_verification() -> None:
    report = dsl_mod.check_all_workflow_artifacts_and_calls(WORKFLOWS_DIR)
    assert report.in_sync, report.issues
    assert dsl_mod.main(["--check-all", "--workflows-dir", str(WORKFLOWS_DIR)]) == 0


def test_artifact_pair_mismatch_direct_upload_download_red_to_green(
    tmp_path: Path,
) -> None:
    """RED -> GREEN: a mismatched direct upload/download artifact name fails verification."""
    wf = tmp_path / "sample.yml"
    broken_yaml = """\
name: Sample
on: workflow_dispatch
jobs:
  build:
    runs-on: ubuntu-24.04
    steps:
      - name: Upload binary
        uses: actions/upload-artifact@v7
        with:
          name: soldr-bin-linux
          path: dist/soldr
  verify:
    needs: build
    runs-on: ubuntu-24.04
    steps:
      - name: Download binary
        uses: actions/download-artifact@v8
        with:
          name: soldr-bin-linux-typo
          path: dist
"""
    wf.write_text(broken_yaml, encoding="utf-8")
    red = dsl_mod.check_workflow_artifacts_and_calls(wf, workflows_dir=tmp_path)
    assert not red.in_sync
    assert any("soldr-bin-linux-typo" in issue for issue in red.issues), red.issues

    fixed_yaml = broken_yaml.replace("soldr-bin-linux-typo", "soldr-bin-linux")
    wf.write_text(fixed_yaml, encoding="utf-8")
    green = dsl_mod.check_workflow_artifacts_and_calls(wf, workflows_dir=tmp_path)
    assert green.in_sync, green.issues


def test_artifact_pair_mismatch_across_reusable_workflows_and_patterns_red_to_green(
    tmp_path: Path,
) -> None:
    """RED -> GREEN: mismatched artifact_name across reusable calls and bad pattern fail."""
    callee_up = tmp_path / "_up.yml"
    callee_up.write_text(
        """\
name: Up
on:
  workflow_call:
    inputs:
      artifact_name:
        type: string
        required: true
jobs:
  up:
    runs-on: ubuntu-24.04
    steps:
      - name: Upload
        uses: actions/upload-artifact@v7
        with:
          name: ${{ inputs.artifact_name }}
          path: dist
""",
        encoding="utf-8",
    )
    callee_dl = tmp_path / "_dl.yml"
    callee_dl.write_text(
        """\
name: Dl
on:
  workflow_call:
    inputs:
      artifact_name:
        type: string
        required: true
jobs:
  dl:
    runs-on: ubuntu-24.04
    steps:
      - name: Download
        uses: actions/download-artifact@v8
        with:
          name: ${{ inputs.artifact_name }}
          path: dist
""",
        encoding="utf-8",
    )
    caller = tmp_path / "caller.yml"
    broken = """\
name: Caller
on: workflow_dispatch
jobs:
  build:
    uses: ./.github/workflows/_up.yml
    with:
      artifact_name: soldr-e2e-x64
      bogus_input: nope
  run:
    needs: build
    uses: ./.github/workflows/_dl.yml
    with:
      artifact_name: soldr-e2e-x64-mismatch
  collect:
    needs: build
    runs-on: ubuntu-24.04
    steps:
      - name: Download pattern
        uses: actions/download-artifact@v8
        with:
          pattern: soldr-wrong-*
          path: dist
"""
    caller.write_text(broken, encoding="utf-8")
    red = dsl_mod.check_workflow_artifacts_and_calls(caller, workflows_dir=tmp_path)
    assert not red.in_sync
    joined = "\n".join(red.issues)
    assert "bogus_input" in joined
    assert "soldr-e2e-x64-mismatch" in joined
    assert "soldr-wrong-*" in joined

    fixed = (
        broken.replace("      bogus_input: nope\n", "")
        .replace("soldr-e2e-x64-mismatch", "soldr-e2e-x64")
        .replace("soldr-wrong-*", "soldr-e2e-*")
    )
    caller.write_text(fixed, encoding="utf-8")
    green = dsl_mod.check_workflow_artifacts_and_calls(caller, workflows_dir=tmp_path)
    assert green.in_sync, green.issues


def test_ci_and_release_job_id_enums_match_yaml_jobs_1_to_1_red_to_green(
    tmp_path: Path,
) -> None:
    """RED -> GREEN: CiJobId and ReleaseJob match YAML `jobs:` keys 1-to-1 and catch typos."""
    ci_doc = yaml.safe_load((WORKFLOWS_DIR / "ci.yml").read_text(encoding="utf-8"))
    rel_doc = yaml.safe_load(
        (WORKFLOWS_DIR / "auto-release.yml").read_text(encoding="utf-8")
    )
    assert diag_mod.ci_workflow_job_ids() == frozenset(ci_doc["jobs"].keys())
    assert release_plan_mod.workflow_release_job_ids() == frozenset(
        rel_doc["jobs"].keys()
    )

    # RED: introduce an undeclared job in ci.yml copy -> ci_workflow_spec fails parity.
    ci_copy = tmp_path / "ci.yml"
    ci_orig = (WORKFLOWS_DIR / "ci.yml").read_text(encoding="utf-8")
    ci_copy.write_text(
        ci_orig + "\n  undeclared-mystery-job:\n    runs-on: ubuntu-24.04\n",
        encoding="utf-8",
    )
    ci_red = ci_spec_mod.check_workflow_drift(ci_copy)
    assert not ci_red.in_sync
    assert any("undeclared-mystery-job" in issue for issue in ci_red.issues), (
        ci_red.issues
    )

    # RED: introduce an undeclared job in auto-release.yml copy -> spec fails parity.
    rel_copy = tmp_path / "auto-release.yml"
    rel_orig = (WORKFLOWS_DIR / "auto-release.yml").read_text(encoding="utf-8")
    rel_copy.write_text(
        rel_orig + "\n  undeclared_release_job:\n    runs-on: ubuntu-24.04\n",
        encoding="utf-8",
    )
    rel_red = release_spec_mod.check_workflow_drift(rel_copy)
    assert not rel_red.in_sync
    assert any("undeclared_release_job" in issue for issue in rel_red.issues), (
        rel_red.issues
    )


def test_stringly_full_mode_and_target_execution_regressions_fail_red_to_green(
    tmp_path: Path,
) -> None:
    """RED -> GREEN: re-introducing stringly mode/target_execution checks fails specs."""
    ci_orig = (WORKFLOWS_DIR / "ci.yml").read_text(encoding="utf-8")
    assert "needs.ci-mode.outputs.mode == 'full'" not in ci_orig
    ci_copy = tmp_path / "ci.yml"
    ci_copy.write_text(
        ci_orig.replace(
            "${{ fromJSON(needs.ci-mode.outputs.plan).run_full_e2e }}",
            "${{ needs.ci-mode.outputs.mode == 'full' }}",
            1,
        ),
        encoding="utf-8",
    )
    ci_red = ci_spec_mod.check_workflow_drift(ci_copy)
    assert not ci_red.in_sync
    assert any("legacy stringly full-mode check" in issue for issue in ci_red.issues), (
        ci_red.issues
    )

    tr_orig = (WORKFLOWS_DIR / "_ci-target-run.yml").read_text(encoding="utf-8")
    tr_copy = tmp_path / "_ci-target-run.yml"
    tr_copy.write_text(
        tr_orig.replace(
            "if: ${{ fromJSON(needs.plan.outputs.is_recovery) }}",
            "if: ${{ inputs.target_execution == 'x86_64-recovery' }}",
            1,
        ),
        encoding="utf-8",
    )
    tr_red = dsl_mod.check_target_run_typed_execution(tr_copy)
    assert not tr_red.in_sync
    assert any("stringly target_execution check" in issue for issue in tr_red.issues), (
        tr_red.issues
    )

    tr_copy.write_text(tr_orig, encoding="utf-8")
    tr_green = dsl_mod.check_target_run_typed_execution(tr_copy)
    assert tr_green.in_sync, tr_green.issues


def test_workflow_spec_checks_are_wired_into_local_gate_guards_lane() -> None:
    guard_argvs = {
        check.argv
        for check in local_gate_mod.checks()
        if check.lane is local_gate_mod.Lane.GUARDS
    }
    joined = [" ".join(argv) for argv in guard_argvs]
    for expected in (
        ".github/scripts/ci_workflow_spec.py --check",
        ".github/scripts/auto_release_workflow_spec.py --check",
        ".github/scripts/cache_budget_workflow_spec.py --check",
        ".github/scripts/_workflow_spec_dsl.py --check-all",
        ".github/scripts/gha_workflow_ast.py --check-all",
    ):
        assert any(expected in cmd for cmd in joined), (
            f"missing {expected!r} in local_gate Lane.GUARDS"
        )
