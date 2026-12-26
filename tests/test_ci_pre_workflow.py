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
from dataclasses import dataclass
from enum import Enum
from pathlib import Path

import pytest
import yaml
from conftest import load_script_module

import soldr._env as _env
from soldr._env import EnvKey
from soldr._process import run_captured

REPO_ROOT = Path(__file__).resolve().parents[1]
WORKFLOWS = REPO_ROOT / ".github" / "workflows"
BUDGET_SCRIPT = REPO_ROOT / ".github" / "scripts" / "check_cache_budget.py"


@pytest.mark.parametrize(
    "cell",
    [
        "ci-pre.yml/cache-janitor",
        "ci-pre.yml/cache-budget",
        "cache-budget.yml/closed-pr-cleanup",
    ],
)
def test_cache_script_runs_from_declared_sparse_checkout(
    tmp_path: Path, cell: str
) -> None:
    workflow, job_id = cell.split("/")
    job = _load(workflow)["jobs"][job_id]
    checkout = next(step for step in job["steps"] if "checkout" in step.get("uses", ""))
    for entry in checkout["with"]["sparse-checkout"].splitlines():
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


def _load(name: str) -> dict:
    return yaml.safe_load((WORKFLOWS / name).read_text(encoding="utf-8"))


def _triggers(document: dict) -> dict:
    # PyYAML's YAML 1.1 resolver turns the unquoted key `on` into True.
    triggers = document.get("on", document.get(True))
    return triggers if isinstance(triggers, dict) else {triggers: None}


def test_ci_pre_is_a_reusable_workflow_only() -> None:
    assert set(_triggers(_load("ci-pre.yml"))) == {"workflow_call"}


def test_ci_pre_installs_nothing_and_is_fast() -> None:
    for job_id, job in _load("ci-pre.yml")["jobs"].items():
        steps = " ".join(
            f"{step.get('uses', '')} {step.get('run', '')}" for step in job["steps"]
        )
        for forbidden in ("setup-uv", "setup-python", "uv run", "pip install"):
            assert forbidden not in steps, (job_id, forbidden)
        assert job["timeout-minutes"] <= 5, job_id
        assert job["runs-on"] == FORGE_QUICK_RUNS_ON, job_id
        checkouts = [s for s in job["steps"] if "checkout" in s.get("uses", "")]
        assert len(checkouts) == (2 if job_id == "owner-attestation" else 1), job_id
        assert all(step["with"]["sparse-checkout"] for step in checkouts), job_id


class AdmissionJob(Enum):
    OWNER = "owner-attestation"
    MODE = "ci-mode"
    LINT = "lint"
    PYTHON = "python-tests"
    LINUX = "build-linux-x64"
    ROUTE = "route"
    PATHS = "path-selection"
    LINT_POOL = "lint-pool"


class PolicyStep(Enum):
    SCAN = "python-policy"
    VERIFY = "verify"


@dataclass(frozen=True)
class AdmissionInputs:
    check_owner: bool
    check_every_pr: bool


def parse_admission_inputs(raw: object) -> AdmissionInputs:
    match raw:
        case {
            "check-owner-attestation": bool() as owner,
            "check-pr-python": str() as gate,
        }:
            return AdmissionInputs(
                check_owner=owner,
                check_every_pr=gate
                == "${{ github.event.pull_request.number != null }}",
            )
        case _:
            raise ValueError("expected a boolean owner switch and a PR gate expression")


@dataclass(frozen=True)
class Admission:
    check_owner: bool
    check_every_pr: bool
    scan_before_verify: bool
    fail_closed: bool
    mode_needs: frozenset[AdmissionJob]
    gated_jobs: frozenset[AdmissionJob]


def parse_needs(raw: object) -> frozenset[AdmissionJob]:
    if isinstance(raw, str):
        return frozenset({AdmissionJob(raw)})
    if not isinstance(raw, list) or not all(isinstance(name, str) for name in raw):
        raise ValueError("needs must be a job name or list of job names")
    return frozenset(AdmissionJob(name) for name in raw)


def parse_admission() -> Admission:
    """Decode the GitHub Actions wire format once, at the YAML boundary."""
    workflow = _load("ci-pre.yml")
    declared = _triggers(workflow)["workflow_call"]["inputs"]["check-pr-python"]
    assert declared["type"] == "boolean" and declared["default"] is False
    steps = workflow["jobs"][AdmissionJob.OWNER.value]["steps"]
    head, tool, policy, verifier = steps
    assert head["with"]["ref"] == "${{ github.event.pull_request.head.sha }}"
    assert "*.py" in head["with"]["sparse-checkout"].splitlines()
    assert head["with"]["sparse-checkout-cone-mode"] is False
    assert tool["with"]["repository"] == "zackees/ci.yml"
    gate = load_script_module(REPO_ROOT / "ci/local_gate.py", "ci_pre_local_gate")
    assert tool["with"]["ref"] == gate.ci_lint_ref()
    assert policy["working-directory"] == tool["with"]["path"] == ".ci-lint"
    assert (
        policy["run"]
        == "python3 -m ci_lint py lint --root .. --exclude '_vender/zccache/**'"
    )
    jobs = _load("ci.yml")["jobs"]
    caller = parse_admission_inputs(jobs[AdmissionJob.OWNER.value]["with"])
    return Admission(
        check_owner=caller.check_owner,
        check_every_pr=caller.check_every_pr
        and all(step["if"] == "${{ inputs.check-pr-python }}" for step in steps[:3]),
        scan_before_verify=PolicyStep(policy["id"]) is PolicyStep.SCAN
        and PolicyStep(verifier["id"]) is PolicyStep.VERIFY,
        fail_closed=policy.get("continue-on-error", False) is False,
        mode_needs=parse_needs(jobs[AdmissionJob.MODE.value]["needs"]),
        gated_jobs=frozenset(
            job
            for job in (AdmissionJob.LINT, AdmissionJob.PYTHON, AdmissionJob.LINUX)
            if AdmissionJob.MODE in parse_needs(jobs[job.value]["needs"])
        ),
    )


def test_admission_rejects_quoted_boolean() -> None:
    with pytest.raises(ValueError):
        parse_admission_inputs(
            yaml.safe_load('check-owner-attestation: "false"\ncheck-pr-python: gate')
        )


def test_admission_rejects_mapping_instead_of_job_list() -> None:
    with pytest.raises(ValueError):
        parse_needs(yaml.safe_load("ci-mode: false"))


def test_python_policy_blocks_every_pr_before_receipts_and_heavy_jobs() -> None:
    # #5428: an unattested PR reached the heavy lint runner before PY-002 failed.
    admission = parse_admission()
    assert admission.check_owner is True
    assert admission.check_every_pr
    assert admission.scan_before_verify
    assert admission.fail_closed
    assert admission.mode_needs == {AdmissionJob.OWNER}
    assert admission.gated_jobs == {
        AdmissionJob.LINT,
        AdmissionJob.PYTHON,
        AdmissionJob.LINUX,
    }


def test_cache_control_never_executes_pr_authored_helper_with_write_token() -> None:
    for job_id in ("cache-janitor", "cache-budget"):
        job = _load("ci-pre.yml")["jobs"][job_id]
        checkout = next(
            step for step in job["steps"] if "checkout" in step.get("uses", "")
        )
        assert (
            checkout["with"].get("ref")
            == "${{ github.event.pull_request.base.sha || github.sha }}"
        )
        assert checkout["with"]["persist-credentials"] is False


# soldr#4351, ci.yml RUN-004: ci-pre's light jobs go to forge-quick through the kill
# switch, and fork PRs never land on the self-hosted class.
FORGE_QUICK_RUNS_ON = (
    "${{ vars.FORGE_QUICK_LABELS != '' && (github.event_name != 'pull_request'"
    " || github.event.pull_request.head.repo.full_name == github.repository)"
    " && fromJSON(vars.FORGE_QUICK_LABELS) || 'ubuntu-24.04' }}"
)


def test_ci_attestation_side_entries_are_retired() -> None:
    """CI Pre reads commit receipts directly, without publishing cache entries."""
    jobs = _load("ci-pre.yml")["jobs"]
    assert set(jobs) == {"cache-janitor", "cache-budget", "owner-attestation"}
    text = (WORKFLOWS / "ci-pre.yml").read_text(encoding="utf-8")
    for retired in ("attest keys", "att1-", "steps.att.outputs"):
        assert retired not in text, retired


def test_the_janitor_is_one_repo_wide_uncancelled_sweep() -> None:
    janitor = _load("ci-pre.yml")["jobs"]["cache-janitor"]
    assert janitor["concurrency"] == {
        "group": "cache-janitor",
        "cancel-in-progress": False,
    }
    assert janitor["permissions"]["actions"] == "write"
    run = " ".join(step.get("run", "") for step in janitor["steps"])
    for flag in ("--prune", "--apply", "--sweep-only", "--require-live"):
        assert flag in run
    # soldr#5391: PRs and merge_group never enter the janitor concurrency group,
    # and callers can opt out via `inputs.run-janitor`.
    assert "inputs.run-janitor" in janitor["if"]
    assert "github.event_name != 'pull_request'" in janitor["if"]
    assert "github.event_name != 'merge_group'" in janitor["if"]


def test_the_verdict_keeps_its_check_name_and_never_waits() -> None:
    verdict = _load("ci-pre.yml")["jobs"]["cache-budget"]
    assert verdict["name"] == "Repository Actions cache budget"
    # soldr#3047: the verdict prunes an over-budget family, so it can write,
    # but only on same-repository events (REQUIRE_LIVE gates the flag).
    assert verdict["permissions"]["actions"] == "write"
    # soldr#3342: the post-main-CI sweep event must not run a verdict that races
    # the deletions it triggers, while every other event keeps it.
    assert verdict["if"] == (
        "${{ !inputs.check-owner-attestation && github.event_name != 'workflow_run' }}"
    )
    run = " ".join(step.get("run", "") for step in verdict["steps"])
    assert "--event-name" in run and "--ref" in run
    assert (
        'if [[ "$REQUIRE_LIVE" == "true" ]]; then args+=(--require-live --prune-over-budget'
        in run
    )
    env = verdict["steps"][-1]["env"]
    assert "head.repo.full_name == github.repository" in env["REQUIRE_LIVE"]


def test_only_the_janitor_is_serialized() -> None:
    document = _load("ci-pre.yml")
    assert "concurrency" not in document, "no workflow-level group"
    assert document["name"] == "CI Pre"
    jobs = document["jobs"]
    assert jobs["cache-janitor"]["concurrency"] == {
        "group": "cache-janitor",
        "cancel-in-progress": False,
    }
    for job_id, job in jobs.items():
        if job_id == "cache-janitor":
            continue
        assert "concurrency" not in job, job_id
        needs = job.get("needs") or []
        needs = [needs] if isinstance(needs, str) else needs
        assert "cache-janitor" not in needs, job_id


def test_ci_calls_ci_pre_first_and_nothing_waits_for_it() -> None:
    document = _load("ci.yml")
    jobs = document["jobs"]
    assert next(iter(jobs)) == "ci-pre"
    assert jobs["ci-pre"]["uses"] == "./.github/workflows/ci-pre.yml"
    assert jobs["ci-pre"]["with"] == {"run-janitor": False}
    assert jobs["ci-pre"]["permissions"] == {
        "contents": "read",
        "actions": "write",
        "pull-requests": "read",
    }
    assert (
        _load("cache-budget.yml")["jobs"]["ci-pre"]["permissions"]["pull-requests"]
        == "read"
    )
    for job_id, job in jobs.items():
        if job_id == "queue-cache-janitor":
            # GEN-022 (forge-ci/ci.yml#405): the end-of-queue janitor is the
            # run's terminal job and must need every other job; it delays no
            # build.
            continue
        needs = job.get("needs") or []
        needs = [needs] if isinstance(needs, str) else needs
        assert "ci-pre" not in needs, job_id
    assert "cache-budget" not in jobs, "the verdict moved into ci-pre.yml"


def test_cache_budget_yml_is_a_thin_caller_with_one_janitor() -> None:
    document = _load("cache-budget.yml")
    triggers = _triggers(document)
    # Every push except main and merge-queue temp branches (soldr#5391).
    assert triggers["push"] == {"branches-ignore": ["main", "gh-readonly-queue/**"]}
    assert "schedule" in triggers and "workflow_dispatch" in triggers
    # soldr#3342: sweep again after main's CI has saved its new cache generation.
    assert triggers["workflow_run"] == {
        "workflows": ["CI"],
        "types": ["completed"],
        "branches": ["main", "gh-readonly-queue/main/**"],
    }
    assert triggers["pull_request"] == {"types": ["closed"]}
    assert "concurrency" not in document, "the janitor job owns concurrency"
    jobs = document["jobs"]
    assert jobs["plan"]["timeout-minutes"] == 5
    assert "cache_budget_plan.py" in " ".join(
        step.get("run", "") for step in jobs["plan"]["steps"]
    )
    assert jobs["ci-pre"]["uses"] == "./.github/workflows/ci-pre.yml"
    assert jobs["ci-pre"]["needs"] == "plan"
    assert jobs["ci-pre"]["if"] == "${{ needs.plan.outputs.run_ci_pre == 'true' }}"
    assert jobs["ci-pre"]["with"] == {
        "run-janitor": "${{ needs.plan.outputs.run_janitor == 'true' }}"
    }
    text = (WORKFLOWS / "cache-budget.yml").read_text(encoding="utf-8")
    assert "--prune" not in text, "sweeping lives only in ci-pre.yml"


def test_the_closed_pr_job_targets_only_that_prs_ref() -> None:
    job = _load("cache-budget.yml")["jobs"]["closed-pr-cleanup"]
    assert job["needs"] == "plan"
    assert job["if"] == "${{ needs.plan.outputs.run_closed_pr_cleanup == 'true' }}"
    step = next(s for s in job["steps"] if "run" in s)
    assert step["env"]["PR_REF"] == (
        "refs/pull/${{ github.event.pull_request.number }}/merge"
    )
    assert step["run"].strip().endswith('--delete-ref "$PR_REF"')
    assert "--prune" not in step["run"]
    checkout = next(s for s in job["steps"] if "checkout" in s.get("uses", ""))
    assert checkout["with"]["ref"] == "${{ github.event.repository.default_branch }}"


def test_the_budget_script_is_stdlib_only_with_a_runtime_floor() -> None:
    # The script's local capture module must retain the same stdlib-only
    # bootstrap property; checking both prevents a dependency hidden there.
    sources = [
        BUDGET_SCRIPT,
        REPO_ROOT / "src/soldr/_process.py",
        REPO_ROOT / "src/soldr/__init__.py",
        REPO_ROOT / "src/soldr/_env.py",
        REPO_ROOT / "src/soldr/_env_keys.py",
        REPO_ROOT / ".github/scripts/cache_families.py",
    ]
    # Every local import allowed below has its source scanned as well.
    local_modules = {
        path.parent.name if path.name == "__init__.py" else path.stem
        for path in sources
    }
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
    assert (
        "github.event_name != 'merge_group'"
        in _load("ci-pre.yml")["jobs"]["cache-janitor"]["if"]
    )
    assert (
        _load("ci.yml")["jobs"]["queue-cache-janitor"]["if"]
        == "always() && github.event_name == 'push'"
    )
    # Exhaustive, so a new job in the group cannot reintroduce the artifact
    # unnoticed: these two are the only holders reachable from a queue run.
    holders = {
        f"{name}/{job_id}"
        for name in ("ci.yml", "ci-pre.yml")
        for job_id, job in _load(name)["jobs"].items()
        if (job.get("concurrency") or {}).get("group") == "cache-janitor"
    }
    assert holders == {"ci.yml/queue-cache-janitor", "ci-pre.yml/cache-janitor"}


def test_queue_traffic_is_still_swept_after_the_run_completes() -> None:
    job = _load("cache-budget.yml")["jobs"]["queue-cache-sweep"]
    assert job["needs"] == "plan"
    assert job["if"] == "${{ needs.plan.outputs.run_queue_sweep == 'true' }}"
    assert job["concurrency"] == {"group": "cache-janitor", "cancel-in-progress": False}
    assert job["permissions"]["actions"] == "write"
    step = next(s for s in job["steps"] if "run" in s)
    assert step["run"] == "python3 -m ci_lint cache janitor --repo ."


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
    job = _load("ci-pre.yml")["jobs"]["owner-attestation"]
    verifier = next(step for step in job["steps"] if step.get("id") == "verify")
    assert job["permissions"] == {"contents": "read"}
    checkout = job["steps"][0]["with"]
    assert checkout["ref"] == "${{ github.event.pull_request.head.sha }}"
    sparse = [line.strip().lstrip("/") for line in checkout["sparse-checkout"].split()]
    script = REPO_ROOT / sparse[0]
    assert verifier["run"] == f"python3 {script.relative_to(REPO_ROOT)}"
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
            for check in ("basedpyright", "ruff-check", "ruff-format")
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
        assert output.read_text(encoding="utf-8") == "verified=false\n"
        warning = "UNATTESTED: running hosted soldr lint"
        assert f"::warning::{warning}" in result.stdout
        assert warning in summary.read_text(encoding="utf-8")
