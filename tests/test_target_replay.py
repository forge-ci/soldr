"""Contract tests for single-target dispatch replay workflow (soldr#5823, Refs #5819)."""

from __future__ import annotations

import ast
import json
import shutil
import sys
from dataclasses import dataclass
from pathlib import Path
from typing import cast

import pytest
import yaml

from soldr._process import run_captured

REPO_ROOT = Path(__file__).resolve().parents[1]
WORKFLOW_PATH = REPO_ROOT / ".github" / "workflows" / "target-replay.yml"
PLAN_SCRIPT = REPO_ROOT / ".github" / "scripts" / "target_replay_plan.py"
CANONICAL_TARGETS_PATH = REPO_ROOT / "ci" / "canonical-targets.json"


@dataclass(frozen=True)
class KeyVal:
    key: str
    value: str


@dataclass(frozen=True)
class CanonicalTargetCase:
    triple: str
    alias: str
    runner: str
    has_run_job: bool


@dataclass(frozen=True)
class PlannerRunResult:
    returncode: int
    stdout: str
    stderr: str


@dataclass(frozen=True)
class DecodedPlan:
    target: str
    source_ref: str
    artifact_name: str
    upload_test_archive: bool
    run_target_run: bool
    runs_on: str
    selector_domains: tuple[str, ...]
    summary: str


@dataclass(frozen=True)
class DispatchInputSpec:
    name: str
    input_type: str
    default: object
    options: tuple[str, ...]


@dataclass(frozen=True)
class WorkflowJobView:
    job_id: str
    needs: tuple[str, ...]
    condition: str | None
    runs_on: str | None
    timeout_minutes: int | None
    uses: str | None
    secrets: object
    with_entries: tuple[KeyVal, ...]
    output_entries: tuple[KeyVal, ...]
    sparse_checkout_entries: tuple[str, ...]

    def with_value(self, key: str) -> str:
        for entry in self.with_entries:
            if entry.key == key:
                return entry.value
        raise KeyError(key)

    def output_value(self, key: str) -> str:
        for entry in self.output_entries:
            if entry.key == key:
                return entry.value
        raise KeyError(key)


@dataclass(frozen=True)
class WorkflowView:
    trigger_names: frozenset[str]
    dispatch_inputs: tuple[DispatchInputSpec, ...]
    permissions: tuple[KeyVal, ...]
    concurrency_group: str
    concurrency_cancel: bool
    jobs: tuple[WorkflowJobView, ...]

    def input(self, name: str) -> DispatchInputSpec:
        for spec in self.dispatch_inputs:
            if spec.name == name:
                return spec
        raise KeyError(name)

    def job(self, job_id: str) -> WorkflowJobView:
        for item in self.jobs:
            if item.job_id == job_id:
                return item
        raise KeyError(job_id)


def _load_canonical_targets() -> tuple[CanonicalTargetCase, ...]:
    raw_doc: object = json.loads(CANONICAL_TARGETS_PATH.read_text(encoding="utf-8"))
    assert isinstance(raw_doc, dict)
    doc = cast(dict[str, object], raw_doc)
    raw_targets = cast(list[object], doc["targets"])
    cases: list[CanonicalTargetCase] = []
    for raw_entry in raw_targets:
        entry = cast(dict[str, object], raw_entry)
        ci_meta = cast(dict[str, object], entry["ci"])
        run_job = ci_meta.get("run_job")
        cases.append(
            CanonicalTargetCase(
                triple=str(entry["triple"]),
                alias=str(entry["alias"]),
                runner=str(ci_meta["runner"]),
                has_run_job=isinstance(run_job, str) and bool(run_job.strip()),
            )
        )
    return tuple(cases)


CANONICAL_TARGETS: tuple[CanonicalTargetCase, ...] = _load_canonical_targets()
CANONICAL_TRIPLES: tuple[str, ...] = tuple(case.triple for case in CANONICAL_TARGETS)


def _run_planner(
    *args: str, cwd: Path = REPO_ROOT, script: Path = PLAN_SCRIPT
) -> PlannerRunResult:
    result = run_captured(
        [sys.executable, "-I", str(script), *args],
        capture_output=True,
        text=True,
        cwd=cwd,
    )
    return PlannerRunResult(result.returncode, result.stdout, result.stderr)


def _read_plan_output(output_path: Path) -> DecodedPlan:
    lines = output_path.read_text(encoding="utf-8").splitlines()
    plan_lines = [line for line in lines if line.startswith("plan=")]
    assert len(plan_lines) == 1, lines
    raw_json = plan_lines[0].removeprefix("plan=")
    parsed: object = json.loads(raw_json)
    assert isinstance(parsed, dict)
    data = cast(dict[str, object], parsed)
    raw_domains = data["selector_domains"]
    assert isinstance(raw_domains, list)
    domains = tuple(str(item) for item in cast(list[object], raw_domains))
    assert isinstance(data["upload_test_archive"], bool)
    assert isinstance(data["run_target_run"], bool)
    assert isinstance(data["target"], str)
    assert isinstance(data["source_ref"], str)
    assert isinstance(data["artifact_name"], str)
    assert isinstance(data["runs_on"], str)
    assert isinstance(data["summary"], str)
    return DecodedPlan(
        target=data["target"],
        source_ref=data["source_ref"],
        artifact_name=data["artifact_name"],
        upload_test_archive=data["upload_test_archive"],
        run_target_run=data["run_target_run"],
        runs_on=data["runs_on"],
        selector_domains=domains,
        summary=data["summary"],
    )


def _parse_needs(raw: object) -> tuple[str, ...]:
    if isinstance(raw, str):
        return (raw,)
    if isinstance(raw, list):
        return tuple(str(item) for item in cast(list[object], raw))
    return ()


def _parse_keyvals(raw: object) -> tuple[KeyVal, ...]:
    if not isinstance(raw, dict):
        return ()
    return tuple(
        KeyVal(str(k), str(v)) for k, v in cast(dict[str, object], raw).items()
    )


def _parse_dispatch_inputs(raw_dispatch: object) -> tuple[DispatchInputSpec, ...]:
    if not isinstance(raw_dispatch, dict):
        return ()
    raw_inputs = cast(dict[str, object], raw_dispatch).get("inputs")
    if not isinstance(raw_inputs, dict):
        return ()
    specs: list[DispatchInputSpec] = []
    for name, raw_spec in cast(dict[str, object], raw_inputs).items():
        spec = cast(dict[str, object], raw_spec)
        raw_opts = spec.get("options")
        opts = (
            tuple(str(item) for item in cast(list[object], raw_opts))
            if isinstance(raw_opts, list)
            else ()
        )
        specs.append(
            DispatchInputSpec(
                name=str(name),
                input_type=str(spec.get("type", "")),
                default=spec.get("default"),
                options=opts,
            )
        )
    return tuple(specs)


def _extract_sparse_checkout(raw_steps: object) -> tuple[str, ...]:
    if not isinstance(raw_steps, list):
        return ()
    entries: list[str] = []
    for raw_step in cast(list[object], raw_steps):
        if not isinstance(raw_step, dict):
            continue
        step = cast(dict[str, object], raw_step)
        if not str(step.get("uses", "")).startswith("actions/checkout@"):
            continue
        step_with = step.get("with")
        if not isinstance(step_with, dict):
            continue
        sparse = cast(dict[str, object], step_with).get("sparse-checkout")
        if isinstance(sparse, str):
            entries.extend(
                line.strip().lstrip("/") for line in sparse.splitlines() if line.strip()
            )
    return tuple(entries)


def _parse_job(job_id: str, raw_job: object) -> WorkflowJobView:
    job = cast(dict[str, object], raw_job)
    raw_timeout = job.get("timeout-minutes")
    raw_cond = job.get("if")
    raw_runs_on = job.get("runs-on")
    raw_uses = job.get("uses")
    return WorkflowJobView(
        job_id=job_id,
        needs=_parse_needs(job.get("needs")),
        condition=str(raw_cond) if raw_cond is not None else None,
        runs_on=str(raw_runs_on) if raw_runs_on is not None else None,
        timeout_minutes=raw_timeout if isinstance(raw_timeout, int) else None,
        uses=str(raw_uses) if raw_uses is not None else None,
        secrets=job.get("secrets"),
        with_entries=_parse_keyvals(job.get("with")),
        output_entries=_parse_keyvals(job.get("outputs")),
        sparse_checkout_entries=_extract_sparse_checkout(job.get("steps")),
    )


def _load_workflow() -> WorkflowView:
    raw_doc: object = yaml.safe_load(WORKFLOW_PATH.read_text(encoding="utf-8"))
    assert isinstance(raw_doc, dict)
    doc = cast(dict[object, object], raw_doc)
    # PyYAML 1.1 resolves unquoted `on` to boolean True.
    raw_triggers = doc.get("on", doc.get(True))
    assert isinstance(raw_triggers, dict)
    triggers = cast(dict[str, object], raw_triggers)

    raw_conc = doc.get("concurrency")
    assert isinstance(raw_conc, dict)
    conc = cast(dict[str, object], raw_conc)
    conc_cancel = conc.get("cancel-in-progress")
    assert isinstance(conc_cancel, bool)

    raw_jobs = doc.get("jobs")
    assert isinstance(raw_jobs, dict)
    jobs = tuple(
        _parse_job(str(job_id), raw_job)
        for job_id, raw_job in cast(dict[str, object], raw_jobs).items()
    )

    return WorkflowView(
        trigger_names=frozenset(str(k) for k in triggers),
        dispatch_inputs=_parse_dispatch_inputs(triggers.get("workflow_dispatch")),
        permissions=_parse_keyvals(doc.get("permissions")),
        concurrency_group=str(conc["group"]),
        concurrency_cancel=conc_cancel,
        jobs=jobs,
    )


# --- Planner CLI tests --------------------------------------------------------


@pytest.mark.parametrize(
    "case",
    CANONICAL_TARGETS,
    ids=[case.triple for case in CANONICAL_TARGETS],
)
@pytest.mark.parametrize("run_target_tests", [False, True])
def test_planner_emits_typed_plan_for_all_nine_canonical_targets(
    tmp_path: Path,
    case: CanonicalTargetCase,
    run_target_tests: bool,
) -> None:
    out_file = tmp_path / "github_output.txt"
    run = _run_planner(
        "--target",
        case.triple,
        "--source-ref",
        "deadbeef1234",
        "--run-target-tests",
        "true" if run_target_tests else "false",
        "--selector-domains",
        "fetch, cache , fetch",
        "--github-output",
        str(out_file),
    )
    assert run.returncode == 0, f"stdout={run.stdout}\nstderr={run.stderr}"
    plan = _read_plan_output(out_file)

    assert plan.target == case.triple
    assert plan.source_ref == "deadbeef1234"
    assert plan.artifact_name == f"soldr-target-replay-{case.alias}"
    assert plan.upload_test_archive is (run_target_tests and case.has_run_job)
    assert plan.run_target_run is (run_target_tests and case.has_run_job)
    assert plan.runs_on == case.runner
    assert plan.selector_domains == ("cache", "fetch")
    assert case.triple in plan.summary


def test_planner_defaults_empty_source_ref_and_selector_domains(
    tmp_path: Path,
) -> None:
    out_file = tmp_path / "github_output.txt"
    run = _run_planner(
        "--target",
        "x86_64-unknown-linux-gnu",
        "--source-ref",
        "   ",
        "--run-target-tests",
        "false",
        "--selector-domains",
        " , ",
        "--github-output",
        str(out_file),
    )
    assert run.returncode == 0, f"stdout={run.stdout}\nstderr={run.stderr}"
    plan = _read_plan_output(out_file)

    assert plan.target == "x86_64-unknown-linux-gnu"
    assert plan.source_ref == ""
    assert plan.upload_test_archive is False
    assert plan.run_target_run is False
    assert plan.runs_on == "ubuntu-24.04"
    assert plan.selector_domains == ()


def test_planner_disables_target_run_when_target_lacks_run_job(
    tmp_path: Path,
) -> None:
    custom_targets = tmp_path / "canonical-targets.json"
    custom_targets.write_text(
        json.dumps(
            {
                "schema_version": 1,
                "targets": [
                    {
                        "triple": "x86_64-unknown-linux-gnu",
                        "alias": "linux-x64",
                        "ci": {
                            "kind": "native",
                            "build_job": "e2e-linux-x64",
                            "run_job": None,
                            "runner": "ubuntu-24.04",
                        },
                    }
                ],
            }
        ),
        encoding="utf-8",
    )
    out_file = tmp_path / "github_output.txt"
    run = _run_planner(
        "--target",
        "x86_64-unknown-linux-gnu",
        "--source-ref",
        "",
        "--run-target-tests",
        "true",
        "--selector-domains",
        "",
        "--targets-file",
        str(custom_targets),
        "--github-output",
        str(out_file),
    )
    assert run.returncode == 0, f"stdout={run.stdout}\nstderr={run.stderr}"
    plan = _read_plan_output(out_file)
    assert plan.upload_test_archive is False
    assert plan.run_target_run is False


@pytest.mark.parametrize(
    "bad_target",
    [
        "",
        "linux-x64",
        "riscv64gc-unknown-linux-gnu",
        "x86_64-unknown-freebsd",
        "x86_64-pc-windows-gnullvm",
    ],
)
def test_planner_rejects_unknown_targets_fail_closed(
    tmp_path: Path, bad_target: str
) -> None:
    out_file = tmp_path / "github_output.txt"
    run = _run_planner(
        "--target",
        bad_target,
        "--source-ref",
        "",
        "--run-target-tests",
        "false",
        "--selector-domains",
        "",
        "--github-output",
        str(out_file),
    )
    assert run.returncode != 0
    assert "unknown canonical target triple" in run.stderr
    assert not out_file.exists()


def test_planner_rejects_invalid_run_target_tests_boolean(tmp_path: Path) -> None:
    out_file = tmp_path / "github_output.txt"
    run = _run_planner(
        "--target",
        "x86_64-unknown-linux-gnu",
        "--run-target-tests",
        "maybe",
        "--github-output",
        str(out_file),
    )
    assert run.returncode != 0
    assert "invalid boolean value" in run.stderr
    assert not out_file.exists()


def test_planner_is_stdlib_only_and_runs_from_isolated_sparse_checkout(
    tmp_path: Path,
) -> None:
    source = PLAN_SCRIPT.read_text(encoding="utf-8")
    assert "STDLIB_PYTHON_FLOOR" in source
    assert "# pyright: strict" in source

    imported: set[str] = set()
    for node in ast.walk(ast.parse(source)):
        if isinstance(node, ast.Import):
            imported.update(alias.name.split(".")[0] for alias in node.names)
        elif isinstance(node, ast.ImportFrom) and node.module:
            imported.add(node.module.split(".")[0])
    non_stdlib = {
        name
        for name in imported
        if name != "__future__" and name not in sys.stdlib_module_names
    }
    assert non_stdlib == set(), non_stdlib

    # Copy ONLY the files listed in target-replay.yml's sparse-checkout.
    workflow = _load_workflow()
    plan_job = workflow.job("plan")
    assert plan_job.sparse_checkout_entries
    staged = tmp_path / "staged"
    for rel in plan_job.sparse_checkout_entries:
        src = REPO_ROOT / rel
        dst = staged / rel
        dst.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(src, dst)

    out_file = tmp_path / "out.txt"
    run = _run_planner(
        "--target",
        "aarch64-apple-darwin",
        "--run-target-tests",
        "true",
        "--github-output",
        str(out_file),
        cwd=staged,
        script=staged / ".github" / "scripts" / "target_replay_plan.py",
    )
    assert run.returncode == 0, f"stdout={run.stdout}\nstderr={run.stderr}"
    plan = _read_plan_output(out_file)
    assert plan.target == "aarch64-apple-darwin"
    assert plan.runs_on == "macos-15"
    assert plan.run_target_run is True


# --- Workflow YAML contract tests --------------------------------------------


def test_workflow_is_workflow_dispatch_only_with_all_nine_canonical_targets() -> None:
    workflow = _load_workflow()
    assert workflow.trigger_names == frozenset({"workflow_dispatch"})
    assert {spec.name for spec in workflow.dispatch_inputs} == {
        "target",
        "source_ref",
        "run_target_tests",
        "selector_domains",
    }

    target_in = workflow.input("target")
    assert target_in.input_type == "choice"
    assert target_in.default == "x86_64-unknown-linux-gnu"
    assert target_in.options == CANONICAL_TRIPLES

    source_ref_in = workflow.input("source_ref")
    assert source_ref_in.input_type == "string"
    assert source_ref_in.default == ""

    run_tests_in = workflow.input("run_target_tests")
    assert run_tests_in.input_type == "boolean"
    assert run_tests_in.default is False

    domains_in = workflow.input("selector_domains")
    assert domains_in.input_type == "string"
    assert domains_in.default == ""


def test_workflow_permissions_concurrency_and_jobs_contract() -> None:
    workflow = _load_workflow()
    assert workflow.permissions == (KeyVal("contents", "read"),)
    assert (
        workflow.concurrency_group
        == "target-replay-${{ inputs.target }}-${{ inputs.source_ref || github.ref }}"
    )
    assert workflow.concurrency_cancel is True

    job_ids = {job.job_id for job in workflow.jobs}
    assert {"plan", "cross-build", "target-run"} <= job_ids

    plan_job = workflow.job("plan")
    assert plan_job.timeout_minutes == 5
    assert plan_job.output_value("plan") == "${{ steps.plan.outputs.plan }}"
    assert plan_job.runs_on not in {"ubuntu-24.04", "ubuntu-latest"}
    assert "fromJSON(vars.FORGE_POOL_LABELS)" not in (plan_job.runs_on or "")

    cross_build = workflow.job("cross-build")
    assert "plan" in cross_build.needs
    assert cross_build.uses == "./.github/workflows/_ci-cross-build-linux.yml"
    assert cross_build.secrets == "inherit"
    assert (
        cross_build.with_value("target")
        == "${{ fromJSON(needs.plan.outputs.plan).target }}"
    )
    assert (
        cross_build.with_value("artifact_name")
        == "${{ fromJSON(needs.plan.outputs.plan).artifact_name }}"
    )
    assert (
        cross_build.with_value("source_ref")
        == "${{ fromJSON(needs.plan.outputs.plan).source_ref }}"
    )
    assert (
        cross_build.with_value("upload_test_archive")
        == "${{ fromJSON(needs.plan.outputs.plan).upload_test_archive }}"
    )

    target_run = workflow.job("target-run")
    assert {"plan", "cross-build"} <= set(target_run.needs)
    assert (
        target_run.condition
        == "${{ fromJSON(needs.plan.outputs.plan).run_target_run }}"
    )
    assert target_run.uses == "./.github/workflows/_ci-target-run.yml"
    assert target_run.secrets == "inherit"
    assert (
        target_run.with_value("target")
        == "${{ fromJSON(needs.plan.outputs.plan).target }}"
    )
    assert (
        target_run.with_value("runs_on")
        == "${{ fromJSON(needs.plan.outputs.plan).runs_on }}"
    )
    assert (
        target_run.with_value("artifact_name")
        == "${{ fromJSON(needs.plan.outputs.plan).artifact_name }}"
    )
    assert (
        target_run.with_value("source_ref")
        == "${{ fromJSON(needs.plan.outputs.plan).source_ref }}"
    )


def test_workflow_gates_follow_gen043_flat_plan_contract() -> None:
    text = WORKFLOW_PATH.read_text(encoding="utf-8")
    assert "# ci-plan: .github/scripts/target_replay_plan.py::TargetReplayPlan" in text

    workflow = _load_workflow()
    for job in workflow.jobs:
        if job.condition is not None:
            assert "&&" not in job.condition and "||" not in job.condition, (
                job.job_id,
                job.condition,
            )
            assert "fromJSON(needs.plan.outputs.plan)." in job.condition, (
                job.job_id,
                job.condition,
            )
