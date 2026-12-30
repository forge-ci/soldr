"""Shape of the fast pre-check workflow and its callers (zackees/ci.yml#6).

`ci-pre.yml` (the owner's name for this workflow) holds the cache janitor and
the Actions-cache budget verdict. These tests pin the parts
of the contract that YAML cannot enforce on itself: it installs nothing, it is
fast, it never blocks a build, and every trigger reaches one janitor.
"""

from __future__ import annotations

import ast
import shutil
import sys
from pathlib import Path

import ci_pre_contract as contract
import pytest
import yaml
from ci_pre_contract import (
    Access,
    Concurrency,
    Event,
    Gate,
    JobId,
    Permissions,
    PreInputs,
    Trigger,
    WorkflowFile,
    load_workflow,
)
from conftest import load_script_module

import soldr._env as _env
from soldr._env import EnvKey
from soldr._process import run_captured

REPO_ROOT = Path(__file__).resolve().parents[1]
WORKFLOWS = REPO_ROOT / ".github" / "workflows"
BUDGET_SCRIPT = REPO_ROOT / ".github" / "scripts" / "check_cache_budget.py"


@pytest.mark.parametrize(
    ("workflow", "job_id"),
    [
        pytest.param(WorkflowFile.PRE, contract.JANITOR),
        pytest.param(WorkflowFile.PRE, contract.BUDGET),
        pytest.param(WorkflowFile.BUDGET, contract.CLEANUP),
    ],
)
def test_cache_script_runs_from_declared_sparse_checkout(
    tmp_path: Path, workflow: WorkflowFile, job_id: JobId
) -> None:
    job = load_workflow(workflow).job(job_id)
    for entry in job.checkouts[0].sparse:
        relative = Path(entry.strip())
        source = REPO_ROOT / relative
        destination = tmp_path / relative
        destination.parent.mkdir(parents=True, exist_ok=True)
        if source.is_dir():
            shutil.copytree(source, destination)
        else:
            shutil.copyfile(source, destination)
    result = run_captured(
        [
            sys.executable,
            "-I",
            str(tmp_path / ".github/scripts/check_cache_budget.py"),
            "--help",
        ],
        capture_output=True,
        text=True,
        cwd=tmp_path,
    )
    assert result.returncode == 0, result.stderr
    assert "--require-live" in result.stdout


def test_ci_pre_is_a_reusable_workflow_only() -> None:
    assert load_workflow(WorkflowFile.PRE).triggers == (Trigger(Event.CALL),)


def test_ci_pre_installs_nothing_and_is_fast() -> None:
    for job in load_workflow(WorkflowFile.PRE).jobs:
        steps = " ".join(f"{step.uses} {step.run}" for step in job.steps)
        for forbidden in ("setup-uv", "setup-python", "uv run", "pip install"):
            assert forbidden not in steps, (job.key, forbidden)
        assert job.timeout is not None and job.timeout <= 5, job.key
        assert job.runs_on == FORGE_QUICK_RUNS_ON, job.key
        assert len(job.checkouts) == (2 if job.key == contract.OWNER else 1), job.key
        assert all(checkout.sparse for checkout in job.checkouts), job.key


def test_admission_rejects_quoted_boolean() -> None:
    with pytest.raises(ValueError, match="expected boolean"):
        contract.parse_inputs(
            yaml.safe_load('run-janitor: false\ncheck-owner-attestation: "false"')
        )


def test_admission_rejects_mapping_instead_of_job_list() -> None:
    with pytest.raises(ValueError, match="expected list"):
        contract.parse_needs(yaml.safe_load("ci-mode: false"))


def test_python_policy_blocks_every_pr_before_receipts_and_heavy_jobs() -> None:
    # #5428: an unattested PR reached the heavy lint runner before PY-002 failed.
    pre = load_workflow(WorkflowFile.PRE)
    assert pre.python_default is False
    admission = pre.job(contract.OWNER)
    assert admission.condition == "${{ inputs.check-owner-attestation }}"
    assert not admission.continue_on_error
    head, tool = admission.checkouts
    assert head.depth == 0 and head.clone_filter == "blob:none"
    assert not head.persist_credentials and not tool.persist_credentials
    assert head.ref == "${{ github.event.pull_request.head.sha }}"
    assert "*.py" in head.sparse and not head.cone
    assert tool.repository == "forge-ci/ci.yml"
    gate = load_script_module(REPO_ROOT / "ci/local_gate.py", "ci_pre_local_gate")
    assert tool.ref == gate.ci_lint_ref()
    policy = admission.step(contract.AdmissionStep.SCAN)
    verifier = admission.step(contract.AdmissionStep.VERIFY)
    assert admission.steps.index(policy) < admission.steps.index(verifier)
    assert all(
        admission.steps.index(step) < admission.steps.index(policy)
        for step in admission.steps
        if step.checkout
    )
    assert head.path == verifier.directory == ".ci-head"
    assert all(
        step.checks_python
        for step in admission.steps
        if step.checkout or step is policy
    )
    assert policy.directory == tool.path == ".ci-lint"
    assert (
        policy.run
        == "python3 -m ci_lint py lint --root ../.ci-head --exclude '_vender/zccache/**'"
    )
    assert not policy.continue_on_error
    ci = load_workflow(WorkflowFile.CI)
    # soldr#5522: ci.yml folds PR Python policy (PY-002/PY-003) and owner
    # receipt verification directly into root job `ci-mode` so no skipped
    # upstream job can transitively poison downstream lanes on push/merge_group.
    assert contract.OWNER not in {job.key for job in ci.jobs}
    mode = ci.job(contract.MODE)
    assert mode.needs == frozenset()
    assert mode.condition == "${{ github.event.action != 'closed' }}"
    assert not mode.continue_on_error
    ci_policy = mode.step(contract.AdmissionStep.SCAN)
    ci_verifier = mode.step(contract.AdmissionStep.VERIFY)
    assert mode.steps.index(ci_policy) < mode.steps.index(ci_verifier)
    assert all(
        mode.steps.index(step) < mode.steps.index(ci_policy)
        for step in mode.steps
        if step.checkout
    )
    assert ".ci-selector/.github/scripts/check_pr_python_policy.py" in ci_policy.run
    assert "--exclude '_vender/zccache/**'" in ci_policy.run
    assert "--baseline" not in ci_policy.run
    assert not ci_policy.continue_on_error
    assert (
        ci_verifier.run
        == "python3 .ci-selector/.github/scripts/verify_owner_attestation.py"
    )
    assert not ci_verifier.continue_on_error
    for key in (contract.LINT, contract.PYTHON, contract.LINUX):
        assert contract.MODE in ci.job(key).needs


def test_cache_control_never_executes_pr_authored_helper_with_write_token() -> None:
    pre = load_workflow(WorkflowFile.PRE)
    for key in (contract.JANITOR, contract.BUDGET):
        checkout = pre.job(key).checkouts[0]
        assert checkout.ref == "${{ github.event.pull_request.base.sha || github.sha }}"
        assert not checkout.persist_credentials


FORGE_QUICK_RUNS_ON = (
    "${{ vars.FORGE_QUICK_LABELS != '' && (github.event_name != 'pull_request'"
    " || github.event.pull_request.head.repo.full_name == github.repository)"
    " && fromJSON(vars.FORGE_QUICK_LABELS) || 'ubuntu-24.04' }}"
)
JANITOR_LOCK = Concurrency(group="cache-janitor", cancel_in_progress=False)


def test_ci_attestation_side_entries_are_retired() -> None:
    """CI Pre reads commit receipts directly, without publishing cache entries
    or burning a separate `plan` container hop (soldr#5601)."""
    jobs = load_workflow(WorkflowFile.PRE).jobs
    assert {job.key for job in jobs} == {
        contract.JANITOR,
        contract.BUDGET,
        contract.OWNER,
    }
    text = (WORKFLOWS / "ci-pre.yml").read_text(encoding="utf-8")
    for retired in ("attest keys", "att1-", "steps.att.outputs"):
        assert retired not in text, retired


def test_the_janitor_is_one_repo_wide_uncancelled_sweep() -> None:
    pre = load_workflow(WorkflowFile.PRE)
    janitor = pre.job(contract.JANITOR)
    assert janitor.concurrency == JANITOR_LOCK
    assert janitor.permissions.actions is Access.WRITE
    for flag in ("--prune", "--apply", "--sweep-only", "--require-live"):
        assert flag in janitor.commands
    # soldr#5391, #5418, #5601: job-level `inputs.run-janitor` keeps ci.yml
    # runs out of the concurrency group, and Step 1 runs cache_budget_plan.py
    # in the same container as defense-in-depth (no extra `plan` container hop).
    assert "cache_budget_plan.py" in janitor.commands
    assert "--surface ci-pre" in janitor.commands
    assert "--run-janitor" in janitor.commands
    assert janitor.needs == frozenset()
    assert (
        janitor.condition
        == "${{ !inputs.check-owner-attestation && inputs.run-janitor }}"
    )


def test_the_verdict_keeps_its_check_name_and_never_waits() -> None:
    verdict = load_workflow(WorkflowFile.PRE).job(contract.BUDGET)
    assert verdict.name == "Repository Actions cache budget"
    # soldr#3047: the verdict prunes an over-budget family, so it can write,
    # but only on same-repository events (REQUIRE_LIVE gates the flag).
    assert verdict.permissions.actions is Access.WRITE
    # soldr#3342, #5418, #5601: `cache_budget_plan.py --surface ci-pre` runs in
    # Step 1 of the same container (no separate `plan` job hop) and computes
    # `require_live_budget` once.
    assert verdict.needs == frozenset()
    assert (
        verdict.condition
        == "${{ !inputs.check-owner-attestation && inputs.run-budget }}"
    )
    assert "cache_budget_plan.py" in verdict.commands
    assert "--event-name" in verdict.commands and "--ref" in verdict.commands
    assert (
        'if [[ "$REQUIRE_LIVE" == "true" ]]; then args+=(--require-live --prune-over-budget'
        in verdict.commands
    )
    assert (
        verdict.steps[-1].require_live
        == "${{ steps.plan.outputs.require_live_budget }}"
    )


def test_only_the_janitor_is_serialized() -> None:
    pre = load_workflow(WorkflowFile.PRE)
    assert not pre.has_concurrency
    assert pre.name == "CI Pre"
    assert pre.job(contract.JANITOR).concurrency == JANITOR_LOCK
    for job in pre.jobs:
        if job.key != contract.JANITOR:
            assert job.concurrency is None, job.key
            assert contract.JANITOR not in job.needs, job.key


def test_ci_calls_ci_pre_first_and_nothing_waits_for_it() -> None:
    jobs = load_workflow(WorkflowFile.CI).jobs
    first = jobs[0]
    assert first.key == contract.PRE
    assert first.uses == contract.PRE_WORKFLOW
    assert first.inputs == PreInputs(run_janitor=False)
    assert first.condition == (
        "${{ github.event_name != 'pull_request' && github.event_name != 'merge_group' }}"
    )
    assert first.permissions == Permissions(
        contents=Access.READ, actions=Access.WRITE, pull_requests=Access.READ
    )
    assert (
        load_workflow(WorkflowFile.BUDGET).job(contract.PRE).permissions.pull_requests
        is Access.READ
    )
    for job in jobs:
        # The terminal janitor depends on every job; it delays no build.
        if job.key != contract.QUEUE_JANITOR:
            assert contract.PRE not in job.needs, job.key
        assert job.key != contract.BUDGET, "the verdict moved into CI Pre"


def test_cache_budget_yml_is_a_thin_caller_with_one_janitor() -> None:
    budget = load_workflow(WorkflowFile.BUDGET)
    # soldr#5628: cache-budget.yml must NOT trigger on `push` (eliminates
    # 3 forge-quick jobs per feature-branch/draft push). Open PRs run ci.yml
    # -> ci-pre, closed PRs run pull_request[closed], main runs ci.yml +
    # post-CI workflow_run, and merge-queue runs sweep via workflow_run.
    trigger_events = {trigger.event for trigger in budget.triggers}
    assert Event.PUSH not in trigger_events
    assert trigger_events == {
        Event.PR,
        Event.RUN,
        Event.SCHEDULE,
        Event.DISPATCH,
    }
    assert budget.trigger(Event.RUN) == Trigger(
        Event.RUN,
        workflows=("CI",),
        actions=("completed",),
        branches=("main", "gh-readonly-queue/main/**"),
    )
    assert budget.trigger(Event.PR) == Trigger(Event.PR, actions=("closed",))
    assert budget.has_concurrency
    assert budget.concurrency is not None
    assert budget.concurrency.group.startswith("cache-budget-${{ github.event_name }}-")
    assert "github.event.pull_request.number" in budget.concurrency.group
    assert "github.event.workflow_run.head_branch" in budget.concurrency.group
    assert budget.concurrency.cancel_in_progress == (
        "${{ github.event_name == 'schedule'"
        " || (github.event_name == 'workflow_run'"
        " && github.event.workflow_run.head_branch == 'main') }}"
    )
    plan = budget.job(contract.PLAN)
    assert plan.timeout == 5
    assert (
        plan.condition == "${{ github.event.workflow_run.conclusion != 'cancelled' }}"
    )
    assert plan.outputs == ("plan", "quick-runs-on")
    assert "run_closed_pr_cleanup" not in plan.outputs
    assert "cache_budget_plan.py" in plan.commands
    assert "forge_route.py" in plan.commands
    pre = budget.job(contract.PRE)
    assert pre.uses == contract.PRE_WORKFLOW
    assert pre.needs == {contract.PLAN}
    assert pre.condition == "${{ fromJSON(needs.plan.outputs.plan).run_ci_pre }}"
    assert pre.inputs == PreInputs(
        run_janitor=Gate.RUN_JANITOR, run_budget=Gate.RUN_BUDGET
    )
    text = (WORKFLOWS / "cache-budget.yml").read_text(encoding="utf-8")
    assert "--prune" not in text, "sweeping lives only in ci-pre.yml"


def test_the_closed_pr_job_targets_only_that_prs_ref() -> None:
    # GEN-043g (soldr#5798): route closed-pr-cleanup decisions and refs through
    # CacheBudgetPlan (`needs: plan`) with zero raw `github.event.*` bypasses.
    job = load_workflow(WorkflowFile.BUDGET).job(contract.CLEANUP)
    assert job.needs == {contract.PLAN}
    assert (
        job.condition
        == "${{ fromJSON(needs.plan.outputs.plan).run_closed_pr_cleanup }}"
    )
    step = next(step for step in job.steps if step.run)
    assert (
        step.pr_ref == "${{ fromJSON(needs.plan.outputs.plan || '{}').closed_pr_ref }}"
    )
    assert step.run.strip().endswith('--delete-ref "$PR_REF"')
    assert "--prune" not in step.run
    assert (
        job.checkouts[0].ref
        == "${{ fromJSON(needs.plan.outputs.plan || '{}').default_branch }}"
    )


def test_the_budget_script_is_stdlib_only_with_a_runtime_floor() -> None:
    # The script's local capture module must retain the same stdlib-only
    # bootstrap property; checking both prevents a dependency hidden there.
    sources = [
        BUDGET_SCRIPT,
        REPO_ROOT / "src/soldr/_process.py",
        REPO_ROOT / "src/soldr/_async_process.py",
        REPO_ROOT / "src/soldr/__init__.py",
        REPO_ROOT / "src/soldr/_env.py",
        REPO_ROOT / "src/soldr/_env_keys.py",
        REPO_ROOT / ".github/scripts/cache_families.py",
        *sorted((REPO_ROOT / "ci/_tools").glob("*.py")),
    ]
    # Every local import allowed below has its source scanned as well.
    local_modules = {
        path.parent.name if path.name == "__init__.py" else path.stem
        for path in sources
    } | {"_tools"}
    imported: set[str] = set()
    for node in ast.walk(
        ast.parse("\n".join(path.read_text(encoding="utf-8") for path in sources))
    ):
        if isinstance(node, ast.Import):
            imported.update(alias.name.split(".")[0] for alias in node.names)
        elif isinstance(node, ast.ImportFrom) and node.module:
            imported.add(node.module.split(".")[0])
    non_stdlib = {
        name
        for name in imported
        if name not in local_modules
        and name != "__future__"
        and name not in sys.stdlib_module_names
    }
    assert not non_stdlib, non_stdlib
    assert "STDLIB_PYTHON_FLOOR = (3, 11)" in BUDGET_SCRIPT.read_text(encoding="utf-8")


def test_a_merge_group_run_holds_no_job_in_the_cache_janitor_group() -> None:
    """A displaced pending sweep cancels its run (runs 41335680472, 42312793051)."""
    pre = load_workflow(WorkflowFile.PRE)
    ci = load_workflow(WorkflowFile.CI)
    planner = load_script_module(
        REPO_ROOT / ".github" / "scripts" / "cache_budget_plan.py",
        "cache_budget_plan_ci_pre_guard",
    )
    assert (
        pre.job(contract.JANITOR).condition
        == "${{ !inputs.check-owner-attestation && inputs.run-janitor }}"
    )
    merge_ctx = planner.EventContext(
        event_kind=planner.EventKind.MERGE_GROUP,
        ref="refs/heads/gh-readonly-queue/main/pr-1-abc",
        pr_action=planner.PullRequestAction.OTHER,
        workflow_run_event=planner.EventKind.OTHER,
        is_fork_pr=False,
    )
    assert (
        planner.decide_ci_pre(merge_ctx, run_janitor_input=True).run_cache_janitor
        is False
    )
    assert (
        ci.job(contract.QUEUE_JANITOR).condition
        == "${{ always() && needs.ci-mode.result == 'success' && fromJSON(needs.ci-mode.outputs.plan).run_queue_cache_janitor }}"
    )
    ci_planner = load_script_module(
        REPO_ROOT / ".github" / "scripts" / "ci_plan.py",
        "ci_plan_queue_janitor_guard",
    )
    assert (
        ci_planner.compute_ci_plan(
            ci_planner.CiPlanInput(
                mode=ci_planner.CiModeKind.MINIMAL,
                event=ci_planner.CiEventKind.MERGE_GROUP,
                pr_action=ci_planner.PrEventAction.OTHER,
                ref="refs/heads/gh-readonly-queue/main/pr-1-abc",
                repo_private=False,
                owner_verdict=ci_planner.AttestationVerdict.NONE,
                gate_skip_lint=False,
                docs_only=False,
            )
        ).run_queue_cache_janitor
        is False
    )
    assert (
        ci_planner.compute_ci_plan(
            ci_planner.CiPlanInput(
                mode=ci_planner.CiModeKind.MINIMAL,
                event=ci_planner.CiEventKind.PUSH,
                pr_action=ci_planner.PrEventAction.OTHER,
                ref="refs/heads/main",
                repo_private=False,
                owner_verdict=ci_planner.AttestationVerdict.NONE,
                gate_skip_lint=False,
                docs_only=False,
            )
        ).run_queue_cache_janitor
        is True
    )
    for workflow, owner in [(ci, contract.QUEUE_JANITOR), (pre, contract.JANITOR)]:
        holders = {
            job.key
            for job in workflow.jobs
            if job.concurrency and job.concurrency.group == JANITOR_LOCK.group
        }
        assert holders == {owner}


def test_queue_traffic_is_still_swept_after_the_run_completes() -> None:
    job = load_workflow(WorkflowFile.BUDGET).job(contract.SWEEP)
    assert job.needs == {contract.PLAN}
    assert job.condition == "${{ fromJSON(needs.plan.outputs.plan).run_queue_sweep }}"
    assert job.concurrency == JANITOR_LOCK
    assert job.permissions.actions is Access.WRITE
    step = next(step for step in job.steps if step.run)
    assert step.run == "python3 -m ci_lint cache janitor --repo ."


@pytest.mark.parametrize(
    ("proof", "accepted"),
    [
        ("complete", True),
        ("missing", False),
        ("partial", False),
        ("target-added", False),
        ("target-removed", False),
        ("bad-stamp", False),
        ("malformed", False),
        ("stale", False),
        ("wrong-tree", False),
        ("python-changed", True),
        ("python-missing", False),
    ],
)
def test_owner_attestation_checks_the_exact_head(
    tmp_path: Path, proof: str, accepted: bool
) -> None:
    attestations = pytest.importorskip("ci_lint.attestations")
    job = load_workflow(WorkflowFile.PRE).job(contract.OWNER)
    verifier = job.step(contract.AdmissionStep.VERIFY)
    assert job.permissions == Permissions(contents=Access.READ)
    checkout = job.checkouts[0]
    assert checkout.ref == "${{ github.event.pull_request.head.sha }}"
    sparse = [line.strip().lstrip("/") for line in checkout.sparse]
    script = REPO_ROOT / sparse[0]
    assert verifier.run == f"python3 {script.relative_to(REPO_ROOT)}"
    # The verifier imports soldr's env adapter, so the sparse checkout must
    # ship it (tests/test_sparse_checkout_soldr_imports.py checks the closure).
    assert {"src/soldr/_env.py", "src/soldr/_env_keys.py"} <= set(sparse)

    def git(*args: str) -> str:
        result = run_captured(
            ["git", *args], cwd=tmp_path, capture_output=True, text=True
        )
        assert result.returncode == 0, result.stderr
        return result.stdout.strip()

    git("init", "-q")
    git("config", "user.name", "Test")
    git("config", "user.email", "test@example.com")
    git("config", "commit.gpgsign", "false")
    manifest = tmp_path / "Cargo.toml"
    target = "x86_64-unknown-linux-gnu"
    cross = "aarch64-apple-darwin"

    def write_targets(targets: list[str]) -> None:
        manifest.write_text(
            f"[workspace.metadata.soldr]\ntargets = {targets!r}\n",
            encoding="utf-8",
        )
        git("add", "Cargo.toml")

    write_targets([target, cross] if proof == "target-removed" else [target])
    git("commit", "-qm", "Base")
    base = git("rev-parse", "HEAD")
    path = tmp_path / ("feature.py" if proof.startswith("python-") else "feature")
    path.write_text("version = 1\n", encoding="utf-8")
    git("add", ".")
    write_targets([target, cross] if proof == "target-added" else [target])
    git("commit", "-qm", "Change")
    tree = git("rev-parse", "HEAD^{tree}")
    gates = {
        f"rust/{target}/clippy": "rust",
        f"rust/{target}/dylint": "rust",
        "general/all/lint-policy": "rust",
        "python/all/unchanged": "py-static",
    }
    if proof == "partial":
        del gates["general/all/lint-policy"]
    if proof == "python-changed":
        del gates["python/all/unchanged"]
        gates.update(
            (f"python/all/{check}", "py-static")
            for check in ("pyrighter", "ruff-check", "ruff-format")
        )
    if proof != "missing":
        trailers = [
            attestations.make(
                gate,
                tree=tree,
                parents=(base,),
                lane=lane,
                key="",
                via="run",
                secs=0,
                at=1 if proof == "stale" else None,
            ).trailer()
            for gate, lane in gates.items()
        ]
        if proof == "bad-stamp":
            trailers[0] = trailers[0].replace('"via":"run"', '"via":"reused"')
        if proof == "malformed":
            trailers[0] = "Ci-Attestation: {"
        git("commit", "--amend", "-qm", "Change\n\n" + "\n".join(trailers))
    if proof == "wrong-tree":
        path.write_text("version = 2\n", encoding="utf-8")
        git("add", ".")
        git("commit", "--amend", "--no-edit", "-q")

    output = tmp_path / "output"
    summary = tmp_path / "summary"
    result = run_captured(
        [sys.executable, str(script)],
        cwd=tmp_path,
        env=_env.child_env(
            values={
                EnvKey.PYTHONPATH: str(
                    Path(attestations.__file__).resolve().parents[1]
                ),
                EnvKey.BASE_SHA: base,
                EnvKey.HEAD_SHA: git("rev-parse", "HEAD"),
                EnvKey.GITHUB_OUTPUT: str(output),
                EnvKey.GITHUB_STEP_SUMMARY: str(summary),
            }
        ),
        capture_output=True,
        text=True,
    )
    assert result.returncode == 0, result.stdout + result.stderr
    if accepted:
        assert output.read_text(encoding="utf-8") == "verified=true\n"
        assert "::warning::" not in result.stdout
        assert not summary.exists()
    else:
        out_map = dict(
            line.split("=", 1)
            for line in output.read_text(encoding="utf-8").splitlines()
            if "=" in line
        )
        assert out_map["verified"] == "false"
        assert out_map.get("reason")
        warning = "UNATTESTED: running hosted soldr lint"
        assert f"::warning::{warning}" in result.stdout
        assert warning in summary.read_text(encoding="utf-8")
        assert "./push" in result.stdout
        assert "./push" in summary.read_text(encoding="utf-8")
        assert "Ci-Attestation:" not in result.stdout
        assert "Ci-Attestation:" not in summary.read_text(encoding="utf-8")


@pytest.mark.parametrize(
    ("scenario", "accepted"),
    [
        ("docs-only-verified-base", True),
        ("docs-only-unverified-base", False),
        ("docs-only-squash-merged-origin-main", True),
        ("embedded-py-changed", False),
        ("embedded-py-on-squash-merged-origin-main", False),
    ],
)
def test_owner_attestation_accepts_rust_unchanged_only_fail_closed(
    tmp_path: Path, scenario: str, accepted: bool
) -> None:
    attestations = pytest.importorskip("ci_lint.attestations")
    script = REPO_ROOT / ".github" / "scripts" / "verify_owner_attestation.py"

    def git(*args: str) -> str:
        result = run_captured(
            ["git", *args], cwd=tmp_path, capture_output=True, text=True
        )
        assert result.returncode == 0, result.stderr
        return result.stdout.strip()

    git("init", "-q")
    git("config", "user.name", "Test")
    git("config", "user.email", "test@example.com")
    git("config", "commit.gpgsign", "false")
    target = "x86_64-unknown-linux-gnu"
    (tmp_path / "Cargo.toml").write_text(
        f'[workspace.metadata.soldr]\ntargets = ["{target}"]\n',
        encoding="utf-8",
    )
    shutil.copy2(REPO_ROOT / "local-gate.toml", tmp_path / "local-gate.toml")
    (tmp_path / "docs").mkdir()
    (tmp_path / "docs" / "guide.md").write_text("base\n", encoding="utf-8")
    (tmp_path / "src" / "soldr").mkdir(parents=True)
    (tmp_path / "src" / "soldr" / "_env.py").write_text("# base\n", encoding="utf-8")
    git("add", ".")
    git("commit", "-qm", "Base")
    is_squash_origin_main = scenario in {
        "docs-only-squash-merged-origin-main",
        "embedded-py-on-squash-merged-origin-main",
    }
    if scenario not in {"docs-only-unverified-base"} and not is_squash_origin_main:
        base_tree = git("rev-parse", "HEAD^{tree}")
        base_trailers = [
            attestations.make(
                f"rust/{target}/{check}",
                tree=base_tree,
                parents=(),
                lane="rust",
                key="",
                via="run",
                secs=0,
            ).trailer()
            for check in ("clippy", "dylint")
        ]
        git("commit", "--amend", "-qm", "Base\n\n" + "\n".join(base_trailers))
    base = git("rev-parse", "HEAD")
    if is_squash_origin_main:
        git("update-ref", "refs/remotes/origin/main", base)

    embedded_changed = scenario in {
        "embedded-py-changed",
        "embedded-py-on-squash-merged-origin-main",
    }
    if embedded_changed:
        (tmp_path / "src" / "soldr" / "_env.py").write_text(
            "# modified\n", encoding="utf-8"
        )
    else:
        (tmp_path / "docs" / "guide.md").write_text("updated\n", encoding="utf-8")
    git("add", ".")
    git("commit", "-qm", "Change")
    head_tree = git("rev-parse", "HEAD^{tree}")
    head_gates = {
        "rust/all/unchanged": "rust",
        "general/all/lint-policy": "rust",
    }
    if embedded_changed:
        for check in ("pyrighter", "ruff-check", "ruff-format"):
            head_gates[f"python/all/{check}"] = "py-static"
    else:
        head_gates["python/all/unchanged"] = "py-static"
    head_trailers = [
        attestations.make(
            gate,
            tree=head_tree,
            parents=(base,),
            lane=lane,
            key="",
            via="run",
            secs=0,
        ).trailer()
        for gate, lane in head_gates.items()
    ]
    git("commit", "--amend", "-qm", "Change\n\n" + "\n".join(head_trailers))

    output = tmp_path / "output"
    summary = tmp_path / "summary"
    result = run_captured(
        [sys.executable, str(script)],
        cwd=tmp_path,
        env=_env.child_env(
            values={
                EnvKey.PYTHONPATH: str(
                    Path(attestations.__file__).resolve().parents[1]
                ),
                EnvKey.BASE_SHA: base,
                EnvKey.HEAD_SHA: git("rev-parse", "HEAD"),
                EnvKey.GITHUB_OUTPUT: str(output),
                EnvKey.GITHUB_STEP_SUMMARY: str(summary),
            }
        ),
        capture_output=True,
        text=True,
    )
    assert result.returncode == 0, result.stdout + result.stderr
    out_map = dict(
        line.split("=", 1)
        for line in output.read_text(encoding="utf-8").splitlines()
        if "=" in line
    )
    assert out_map["verified"] == ("true" if accepted else "false")
    if not accepted:
        assert out_map.get("reason")


@pytest.mark.parametrize(
    ("include_base_helper", "head_uses_full_rust", "expected_verified"),
    [
        (True, False, "true"),
        (False, True, "true"),
        (False, False, "false"),
    ],
)
def test_owner_attestation_runs_under_isolated_staging_without_ci_rust_attestation(
    tmp_path: Path,
    include_base_helper: bool,
    head_uses_full_rust: bool,
    expected_verified: str,
) -> None:
    """soldr#5556 Bug A: staging only `.github/scripts/verify_owner_attestation.py`
    and `src/soldr/{__init__,_env,_env_keys,_process}.py` in a temp dir and
    running `python -I` must never crash with ModuleNotFoundError."""
    attestations = pytest.importorskip("ci_lint.attestations")

    # Stage ONLY verifier + src/soldr env/process helpers (no ci/rust_attestation.py).
    staged = tmp_path / "staged"
    for rel in (
        ".github/scripts/verify_owner_attestation.py",
        "src/soldr/__init__.py",
        "src/soldr/_env.py",
        "src/soldr/_env_keys.py",
        "src/soldr/_process.py",
        "src/soldr/_async_process.py",
    ):
        dest = staged / rel
        dest.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(REPO_ROOT / rel, dest)
    shutil.copytree(REPO_ROOT / "ci" / "_tools", staged / "ci" / "_tools")

    repo = tmp_path / "repo"
    repo.mkdir()

    def git(*args: str) -> str:
        result = run_captured(["git", *args], cwd=repo, capture_output=True, text=True)
        assert result.returncode == 0, result.stderr
        return result.stdout.strip()

    git("init", "-q")
    git("config", "user.name", "Test")
    git("config", "user.email", "test@example.com")
    git("config", "commit.gpgsign", "false")
    target = "x86_64-unknown-linux-gnu"
    (repo / "Cargo.toml").write_text(
        f'[workspace.metadata.soldr]\ntargets = ["{target}"]\n',
        encoding="utf-8",
    )
    shutil.copy2(REPO_ROOT / "local-gate.toml", repo / "local-gate.toml")
    if include_base_helper:
        (repo / "ci").mkdir()
        shutil.copy2(
            REPO_ROOT / "ci" / "rust_attestation.py",
            repo / "ci" / "rust_attestation.py",
        )
    (repo / "docs").mkdir()
    (repo / "docs" / "guide.md").write_text("base\n", encoding="utf-8")
    git("add", ".")
    git("commit", "-qm", "Squash base")
    base = git("rev-parse", "HEAD")
    git("update-ref", "refs/remotes/origin/main", base)

    (repo / "docs" / "guide.md").write_text("updated\n", encoding="utf-8")
    git("add", ".")
    git("commit", "-qm", "Docs change")
    head_tree = git("rev-parse", "HEAD^{tree}")
    head_gates: dict[str, str] = {
        "general/all/lint-policy": "rust",
        "python/all/unchanged": "py-static",
    }
    if head_uses_full_rust:
        head_gates[f"rust/{target}/clippy"] = "rust"
        head_gates[f"rust/{target}/dylint"] = "rust"
    else:
        head_gates["rust/all/unchanged"] = "rust"
    head_trailers = [
        attestations.make(
            gate,
            tree=head_tree,
            parents=(base,),
            lane=lane,
            key="",
            via="run",
            secs=0,
        ).trailer()
        for gate, lane in head_gates.items()
    ]
    git("commit", "--amend", "-qm", "Docs change\n\n" + "\n".join(head_trailers))
    head = git("rev-parse", "HEAD")

    output = tmp_path / "output"
    summary = tmp_path / "summary"
    ci_lint_root = str(Path(attestations.__file__).resolve().parents[1])
    # Execute under isolated mode (`-I`) using sitecustomize-free sys.path via
    # a tiny `-c` shim that adds only the ci_lint wheel/checkout path, matching
    # `uv run --with ci-lint python -I <staged_verifier>`.
    result = run_captured(
        [
            sys.executable,
            "-I",
            "-c",
            (
                "import runpy, sys; "
                f"sys.path.insert(0, {ci_lint_root!r}); "
                f"runpy.run_path({str(staged / '.github/scripts/verify_owner_attestation.py')!r}, run_name='__main__')"
            ),
        ],
        cwd=repo,
        env=_env.child_env(
            values={
                EnvKey.BASE_SHA: base,
                EnvKey.HEAD_SHA: head,
                EnvKey.GITHUB_OUTPUT: str(output),
                EnvKey.GITHUB_STEP_SUMMARY: str(summary),
            }
        ),
        capture_output=True,
        text=True,
    )
    assert result.returncode == 0, result.stdout + result.stderr
    assert "ModuleNotFoundError" not in result.stderr
    out_map = dict(
        line.split("=", 1)
        for line in output.read_text(encoding="utf-8").splitlines()
        if "=" in line
    )
    assert out_map["verified"] == expected_verified


def test_owner_attestation_isolated_staging_loads_base_blob_without_ci_lint(
    tmp_path: Path,
) -> None:
    """soldr#5556 Bug A (offline): running staged `verify_owner_attestation.py`
    with `python -I` and NO `ci/rust_attestation.py` staged never raises
    ModuleNotFoundError, loads `ci/rust_attestation.py` from `git show <base>:`,
    and degrades to UNAVAILABLE when absent at base."""
    staged = tmp_path / "staged"
    for rel in (
        ".github/scripts/verify_owner_attestation.py",
        "src/soldr/__init__.py",
        "src/soldr/_env.py",
        "src/soldr/_env_keys.py",
        "src/soldr/_process.py",
        "src/soldr/_async_process.py",
    ):
        dest = staged / rel
        dest.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(REPO_ROOT / rel, dest)
    shutil.copytree(REPO_ROOT / "ci" / "_tools", staged / "ci" / "_tools")

    repo = tmp_path / "repo"
    repo.mkdir()

    def git(*args: str) -> str:
        res = run_captured(["git", *args], cwd=repo, capture_output=True, text=True)
        assert res.returncode == 0, res.stderr
        return res.stdout.strip()

    git("init", "-q", "-b", "main")
    git("config", "user.name", "Test")
    git("config", "user.email", "test@example.com")
    git("config", "commit.gpgsign", "false")
    target = "x86_64-unknown-linux-gnu"
    (repo / "Cargo.toml").write_text(
        f'[workspace.metadata.soldr]\ntargets = ["{target}"]\n', encoding="utf-8"
    )
    shutil.copy2(REPO_ROOT / "local-gate.toml", repo / "local-gate.toml")
    (repo / "docs").mkdir()
    (repo / "docs" / "guide.md").write_text("v1\n", encoding="utf-8")
    git("add", ".")
    git("commit", "-qm", "base without helper")
    base_no_helper = git("rev-parse", "HEAD")

    (repo / "ci").mkdir()
    shutil.copy2(
        REPO_ROOT / "ci" / "rust_attestation.py",
        repo / "ci" / "rust_attestation.py",
    )
    git("add", ".")
    git("commit", "-qm", "base with helper")
    base_with_helper = git("rev-parse", "HEAD")
    git("update-ref", "refs/remotes/origin/main", base_with_helper)

    (repo / "docs" / "guide.md").write_text("v2\n", encoding="utf-8")
    # Poison PR working tree copy to prove isolated loader ignores worktree.
    (repo / "ci" / "rust_attestation.py").write_text(
        "raise RuntimeError('PR worktree must never execute')\n", encoding="utf-8"
    )
    git("add", ".")
    git("commit", "-qm", "pr docs change")
    head = git("rev-parse", "HEAD")

    verifier_path = str(staged / ".github/scripts/verify_owner_attestation.py")
    probe_code = (
        "import importlib.util, pathlib, sys; "
        f"spec = importlib.util.spec_from_file_location('voa', {verifier_path!r}); "
        "mod = importlib.util.module_from_spec(spec); "
        "sys.modules['voa'] = mod; spec.loader.exec_module(mod); "
        f"r1 = mod.load_rust_attestation(pathlib.Path.cwd(), {base_with_helper!r}); "
        "assert r1.source is mod.RustAttestationLoadSource.TRUSTED_BASE_BLOB, r1; "
        f"assert r1.module.can_use_rust_unchanged(pathlib.Path.cwd(), {base_with_helper!r}, {head!r}, rules_rev={base_with_helper!r}, targets=[{target!r}]) is False; "
        f"r2 = mod.load_rust_attestation(pathlib.Path.cwd(), {base_no_helper!r}); "
        "assert r2.source is mod.RustAttestationLoadSource.UNAVAILABLE and r2.module is None, r2"
    )
    res = run_captured(
        [sys.executable, "-I", "-c", probe_code],
        cwd=repo,
        capture_output=True,
        text=True,
    )
    assert res.returncode == 0, res.stdout + res.stderr


def test_ci_pre_and_ci_wire_owner_attestation_reason_output() -> None:
    """soldr#5453: verify ci-pre.yml (#5436) and ci.yml forward the sanitized
    rejection reason into hosted lint fallback diagnostics."""
    pre_doc = yaml.safe_load((WORKFLOWS / "ci-pre.yml").read_text(encoding="utf-8"))
    pre_on = pre_doc.get("on", pre_doc.get(True))
    assert (
        pre_on["workflow_call"]["outputs"]["reason"]["value"]
        == "${{ jobs.owner-attestation.outputs.reason }}"
    )
    assert (
        pre_doc["jobs"]["owner-attestation"]["outputs"]["reason"]
        == "${{ steps.verify.outputs.reason }}"
    )
    ci_doc = yaml.safe_load((WORKFLOWS / "ci.yml").read_text(encoding="utf-8"))
    assert (
        ci_doc["jobs"]["ci-mode"]["outputs"]["owner_attestation_reason"]
        == "${{ steps.verify.outputs.reason }}"
    )
    build_step = next(
        step
        for step in ci_doc["jobs"]["lint"]["steps"]
        if step.get("name") == "Record hosted attestation reason"
    )
    assert (
        build_step["env"]["OWNER_ATTESTATION_REASON"]
        == "${{ needs.ci-mode.outputs.owner_attestation_reason }}"
    )
    assert "owner-attestation-reason.txt" in build_step["run"]


def test_owner_attestation_accepts_compact_ci_proof_v3_and_rejects_tampered(
    tmp_path: Path,
) -> None:
    """soldr#5579: verify_owner_attestation.py dual-verifies compact Ci-Proof v3."""
    proof_v3 = pytest.importorskip("ci_lint.proof_v3")
    attest = pytest.importorskip("ci_lint.attestations")
    script = REPO_ROOT / ".github" / "scripts" / "verify_owner_attestation.py"

    def git(*args: str) -> str:
        result = run_captured(
            ["git", *args], cwd=tmp_path, capture_output=True, text=True
        )
        assert result.returncode == 0, result.stderr
        return result.stdout.strip()

    git("init", "-q", "-b", "main")
    git("config", "user.name", "Test")
    git("config", "user.email", "test@example.com")
    git("config", "commit.gpgsign", "false")
    target = "x86_64-unknown-linux-gnu"
    (tmp_path / "Cargo.toml").write_text(
        f'[workspace.metadata.soldr]\ntargets = ["{target}"]\n',
        encoding="utf-8",
    )
    shutil.copy2(REPO_ROOT / "ci-attestations.yml", tmp_path / "ci-attestations.yml")
    shutil.copy2(REPO_ROOT / "local-gate.toml", tmp_path / "local-gate.toml")
    (tmp_path / "docs").mkdir()
    (tmp_path / "docs" / "note.md").write_text("base\n", encoding="utf-8")
    git("add", "-A")
    git("commit", "-qm", "base")
    base = git("rev-parse", "HEAD")

    (tmp_path / "docs" / "note.md").write_text("v3 change\n", encoding="utf-8")
    git("add", "-A")
    git("commit", "-qm", "v3 change")
    head = git("rev-parse", "HEAD")
    loaded = attest.load_definition(tmp_path, rev=base)
    assert loaded is not None and loaded.definition is not None
    policy = loaded.definition.proof_policy
    assert policy is not None
    surf = policy.surface("soldr-local-gate")
    py_surf = policy.surface("soldr-python-tests")
    assert surf is not None and py_surf is not None
    all_digests = {
        d.domain: d for d in proof_v3.compute_policy_digests(tmp_path, head, policy)
    }
    trailers = [
        proof_v3.make_proof(
            s.name,
            cmd=s.canonical_cmd,
            domains=tuple(all_digests[d] for d in s.proves_domains),
            tree=git("rev-parse", f"{head}^{{tree}}"),
            parents=(base,),
            scope="forge-ci/soldr",
            secs=9,
        ).trailer()
        for s in (surf, py_surf)
    ]
    for line in trailers:
        assert len(line.encode("utf-8")) <= 512
    git("commit", "--amend", "-qm", "v3 change\n\n" + "\n".join(trailers))
    stamped_head = git("rev-parse", "HEAD")

    output = tmp_path / "output"
    summary = tmp_path / "summary"
    res = run_captured(
        [sys.executable, str(script)],
        cwd=tmp_path,
        env=_env.child_env(
            values={
                EnvKey.PYTHONPATH: str(Path(proof_v3.__file__).resolve().parents[1]),
                EnvKey.BASE_SHA: base,
                EnvKey.HEAD_SHA: stamped_head,
                EnvKey.GITHUB_OUTPUT: str(output),
                EnvKey.GITHUB_STEP_SUMMARY: str(summary),
            }
        ),
        capture_output=True,
        text=True,
    )
    assert res.returncode == 0, res.stdout + res.stderr
    assert output.read_text(encoding="utf-8") == "verified=true\n"
    assert not summary.exists()
