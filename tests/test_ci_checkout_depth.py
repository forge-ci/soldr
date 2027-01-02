"""Pin the history each pool job fetches for its soldr checkout.

A full-history checkout of forge-ci/soldr is ~105 MB over 142 branches. On the
Dell runners' ~1 MB/s GitHub link that took 64 s idle and 2-3.5 min under a
backlog, which timed out the (since retired) `Publish ci-attestations` job.

These jobs need commit/tree history (merge base, trailers, first parents,
`git diff --name-only base...head`) but almost no file contents, so they use a
blobless partial clone: full commit and tree history (~8 MB), blobs fetched
lazily only when a script reads one.
"""

from __future__ import annotations

import shutil
import sys
from pathlib import Path

import pytest
import yaml

from soldr._process import run_captured

REPO_ROOT = Path(__file__).resolve().parents[1]
WORKFLOWS = REPO_ROOT / ".github" / "workflows"

# (workflow, job id) -> the first actions/checkout step must be this.
BLOBLESS_JOBS = [
    ("ci.yml", "ci-mode"),
    ("ci.yml", "lint"),
    ("ci.yml", "windows-e2e-policy"),
    ("ci.yml", "wheel-cross-policy"),
    # soldr#5201: ci-test's cargo-audit stage diffs against the merge base.
    ("_build-and-test.yml", "build-and-test"),
]


def _job(workflow: str, job_id: str) -> dict:
    document = yaml.safe_load((WORKFLOWS / workflow).read_text(encoding="utf-8"))
    return document["jobs"][job_id]


def _repo_checkout(job: dict) -> dict:
    checkouts = [s for s in job["steps"] if "actions/checkout@" in s.get("uses", "")]
    return checkouts[0]["with"]


@pytest.mark.parametrize(("workflow", "job_id"), BLOBLESS_JOBS)
def test_history_jobs_use_a_blobless_partial_clone(workflow: str, job_id: str) -> None:
    with_ = _repo_checkout(_job(workflow, job_id))
    assert "repository" not in with_, (workflow, job_id)
    if job_id == "ci-mode":
        assert with_["fetch-depth"] == (
            "${{ github.event.pull_request.number && !github.event.repository.private"
            " && github.event.pull_request.head.repo.full_name == github.repository"
            " && github.event.pull_request.base.ref == 'main' && 12 || 0 }}"
        )
    else:
        assert with_.get("fetch-depth") == 0, (workflow, job_id)
    assert with_.get("filter") == "blob:none", (workflow, job_id)


@pytest.mark.parametrize(
    ("workflow", "job_id"),
    [
        ("ci.yml", "ci-mode"),
        ("ci.yml", "windows-e2e-policy"),
        ("ci.yml", "wheel-cross-policy"),
    ],
)
def test_history_jobs_keep_credentials_out_of_the_checkout(
    workflow: str, job_id: str
) -> None:
    assert _repo_checkout(_job(workflow, job_id))["persist-credentials"] is False


ENV_ADAPTER_FILES = {
    "src/soldr/__init__.py",
    "src/soldr/_env.py",
    "src/soldr/_env_keys.py",
    "src/soldr/_process.py",
}

TOOLS_ADAPTER_FILES = {
    "src/soldr/_async_process.py",
    "src/soldr/_async_pipeline.py",
    "ci/_tools",
}


def test_base_helper_checkouts_are_sparse_and_blobless() -> None:
    ci_mode_steps = _job("ci.yml", "ci-mode")["steps"]
    ci_mode_checkouts = [
        s for s in ci_mode_steps if "actions/checkout@" in s.get("uses", "")
    ]
    primary = ci_mode_checkouts[0]["with"]
    assert primary.get("filter") == "blob:none"
    assert primary.get("sparse-checkout-cone-mode") is False
    # PR code stays in the object store. Last matching rule wins in
    # non-cone mode, so no PR file can shadow a reviewed import.
    entries = primary["sparse-checkout"].splitlines()
    assert entries[-1] == "${{ github.event.pull_request.number && '!/**' || '' }}"
    assert set(entries[:-1]) == {
        "ci.toml",
        "local-gate.toml",
        "ci-attestations.yml",
        ".github/scripts/forge_route.py",
        ".github/scripts/ci_event.py",
        ".github/scripts/ci_mode.py",
        ".github/scripts/network_client.py",
        ".github/scripts/ci_path_policy.py",
        ".github/scripts/ci_plan.py",
        ".github/scripts/ci_plan_model.py",
        ".github/scripts/prefetch_proof_blobs.py",
        "ci/local_gate.py",
        "ci/local_gate_notice.py",
        "ci/hosted_lint.py",
        ".github/scripts/verify_owner_attestation.py",
        ".github/scripts/owner_external_attestation.py",
        ".github/scripts/verified_job_proofs.py",
        "ci/python_test_attestation.py",
        "ci/rust_attestation.py",
        *ENV_ADAPTER_FILES,
        *TOOLS_ADAPTER_FILES,
    }

    selector_step = next(
        s for s in ci_mode_checkouts if s["with"].get("path") == ".ci-selector"
    )
    # soldr#5442: skip redundant base checkout on merge_group/push/schedule;
    # retain it on pull_request/workflow_dispatch for base-repo isolation.
    assert selector_step.get("if") == (
        "${{ github.base_ref || github.event.pull_request || inputs.candidate_sha }}"
    )
    selector = selector_step["with"]
    assert selector.get("filter") == "blob:none"
    assert set(selector["sparse-checkout"].splitlines()) == {
        ".github/scripts/check_pr_python_policy.py",
        ".github/scripts/prefetch_proof_blobs.py",
        ".github/scripts/forge_route.py",
        ".github/scripts/ci_event.py",
        ".github/scripts/ci_mode.py",
        ".github/scripts/network_client.py",
        ".github/scripts/ci_path_policy.py",
        ".github/scripts/ci_plan.py",
        ".github/scripts/ci_plan_model.py",
        ".github/scripts/verify_owner_attestation.py",
        ".github/scripts/owner_external_attestation.py",
        ".github/scripts/verified_job_proofs.py",
        "ci/python_test_attestation.py",
        "ci/rust_attestation.py",
        *ENV_ADAPTER_FILES,
        *TOOLS_ADAPTER_FILES,
    }
    assert selector.get("sparse-checkout-cone-mode") is False

    # soldr#5798: no redundant `.ci-head` full-repo `*.py` checkout; changed
    # Python files are read strictly as data from the primary checkout's `.git`
    # object store by `.ci-selector/.github/scripts/check_pr_python_policy.py`.
    assert not any(s["with"].get("path") == ".ci-head" for s in ci_mode_checkouts)
    lint_step = next(
        s for s in ci_mode_checkouts if s["with"].get("path") == ".ci-lint"
    )
    lint_with = lint_step["with"]
    assert lint_with.get("filter") == "blob:none"
    assert lint_with.get("persist-credentials") is False
    assert lint_with.get("sparse-checkout-cone-mode") is False
    assert set(lint_with["sparse-checkout"].splitlines()) == {
        "/ci_lint/",
        "!/ci_lint/tests/",
    }
    # PR and queue selector checkouts are mutually exclusive.
    assert len(ci_mode_checkouts) == 4
    assert ci_mode_checkouts[-1]["if"] == (
        "${{ fromJSON(steps.edge.outputs.event).is_queue }}"
    )

    # soldr#5442, #5601: path-selection is retired completely; ci-mode owns
    # ci_path_policy.py via ci_plan.py without setup-uv.
    ci_doc = yaml.safe_load((WORKFLOWS / "ci.yml").read_text(encoding="utf-8"))
    assert "path-selection" not in ci_doc["jobs"]
    steps_text = " ".join(
        f"{s.get('uses', '')} {s.get('run', '')}" for s in ci_mode_steps
    )
    assert "setup-uv" not in steps_text
    assert "uv run" not in steps_text


def test_ci_mode_reclaims_ci_head_and_prefetches_rust_blobs_with_low_mem_git() -> None:
    """soldr#5609, #5798, #5809: prevent forge-quick 256 MiB OOM & serial promisor
    fetches during proof_v3 and merge_group local-gate verify."""
    steps = _job("ci.yml", "ci-mode")["steps"]
    py_idx = next(i for i, s in enumerate(steps) if s.get("id") == "python-policy")
    prep_idx = next(
        i
        for i, s in enumerate(steps)
        if s.get("name")
        == "Reclaim tmpfs and prefetch Rust blobs for proof verification"
    )
    verify_idx = next(i for i, s in enumerate(steps) if s.get("id") == "verify")
    gate_idx = next(i for i, s in enumerate(steps) if s.get("id") == "gate")
    assert prep_idx < verify_idx < py_idx < gate_idx
    policy = steps[py_idx]
    assert policy["if"] == (
        "${{ fromJSON(steps.edge.outputs.event).is_review "
        "&& steps.verify.outputs.writer_verified != 'true' "
        "&& steps.verify.outputs.tests_verified != 'true' }}"
    )
    queue = steps[py_idx - 1]
    checkout = steps[py_idx - 2]
    assert queue["id"] == "queue-python-policy"
    assert queue["if"] == checkout["if"]
    assert checkout["if"] == "${{ fromJSON(steps.edge.outputs.event).is_queue }}"
    assert checkout["with"]["ref"] == "${{ github.event.merge_group.base_sha }}"
    assert checkout["with"]["path"] == ".ci-policy"
    assert checkout["with"]["persist-credentials"] is False
    assert queue["env"]["BASE_SHA"] == checkout["with"]["ref"]
    assert queue["env"]["HEAD_SHA"] == "${{ github.event.merge_group.head_sha }}"
    assert queue["run"] == policy["run"].replace(".ci-selector/", ".ci-policy/")

    prep = steps[prep_idx]
    assert prep.get("if") == "${{ fromJSON(steps.edge.outputs.event).prefetch_proofs }}"
    env = prep.get("env") or {}
    assert (
        env.get("BASE_SHA")
        == "${{ github.event.pull_request.base.sha || github.event.merge_group.base_sha }}"
    )
    assert (
        env.get("HEAD_SHA")
        == "${{ github.event.pull_request.head.sha || github.event.merge_group.head_sha || github.sha }}"
    )
    body = str(prep.get("run") or "")
    assert env["SCRIPT_DIR"] == "${{ fromJSON(steps.edge.outputs.event).script_dir }}"
    assert 'python3 "$SCRIPT_DIR/prefetch_proof_blobs.py" prefetch' in body
    assert "--base-sha" in body
    assert "--head-sha" in body
    assert "--reclaim-dir .ci-head" in body
    helper = (REPO_ROOT / ".github" / "scripts" / "prefetch_proof_blobs.py").read_text(
        encoding="utf-8"
    )
    manifest = (REPO_ROOT / "ci" / "_tools" / "async_git_manifest.py").read_text(
        encoding="utf-8"
    )
    assert "CORE_PACKED_GIT_LIMIT" in helper
    assert "MAINTENANCE_AUTO" in helper
    assert "GC_AUTO" in helper
    assert ".github/workflows/" in helper
    assert "Cargo.toml" in helper
    assert "local-gate.toml" in helper
    assert "ci-attestations.yml" in helper
    assert "--no-lazy-fetch" in manifest
    assert "--filter=blob:none" in manifest
    assert "--stdin" in manifest


def test_path_selection_script_runs_from_declared_sparse_checkout(
    tmp_path: Path,
) -> None:
    ci_mode_job = _job("ci.yml", "ci-mode")
    selector = next(
        s["with"]
        for s in ci_mode_job["steps"]
        if "actions/checkout@" in s.get("uses", "")
        and s.get("with", {}).get("path") == ".ci-selector"
    )
    for entry in selector["sparse-checkout"].splitlines():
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
            str(tmp_path / ".github/scripts/ci_path_policy.py"),
            "--help",
        ],
        capture_output=True,
        text=True,
        cwd=tmp_path,
    )
    assert result.returncode == 0, result.stderr
    assert "--github-output" in result.stdout


@pytest.mark.parametrize(
    ("job_id", "expected_files"),
    [
        (
            "full-coverage",
            {
                ".github/scripts/ci_full_coverage.py",
                "ci/canonical-targets.json",
                *ENV_ADAPTER_FILES,
            },
        ),
        (
            "ci-summary",
            {
                ".github/scripts/ci_summary.py",
                ".github/scripts/ci_summary_diagnostics.py",
                ".github/scripts/ci_plan.py",
                ".github/scripts/ci_plan_model.py",
                ".github/scripts/ci_path_policy.py",
                *ENV_ADAPTER_FILES,
                *TOOLS_ADAPTER_FILES,
                ".github/scripts/ci_failure_reasons.py",
                ".github/scripts/ci_full_coverage.py",
                ".github/scripts/ci_mode.py",
                ".github/scripts/network_client.py",
                ".github/scripts/forge_artifact_transfer.py",
                "ci/summary-contract.json",
                "ci/canonical-targets.json",
            },
        ),
        ("queue-cache-janitor", {"ci.toml"}),
    ],
)
def test_summary_and_janitor_checkouts_are_sparse(
    job_id: str, expected_files: set[str]
) -> None:
    checkout = _repo_checkout(_job("ci.yml", job_id))
    assert checkout.get("sparse-checkout-cone-mode") is False
    declared = {
        line.strip()
        for line in checkout["sparse-checkout"].splitlines()
        if line.strip()
    }
    assert declared == expected_files


def test_ci_summary_purge_script_runs_from_declared_sparse_checkout(
    tmp_path: Path,
) -> None:
    # soldr#5011: ci-summary's R2 artifact purge step invokes
    # forge_artifact_transfer.py purge-prefix; prove the declared sparse
    # checkout contains the script and every local import it needs.
    checkout = _repo_checkout(_job("ci.yml", "ci-summary"))
    for entry in checkout["sparse-checkout"].splitlines():
        stripped = entry.strip()
        if not stripped:
            continue
        relative = Path(stripped)
        source = REPO_ROOT / relative
        destination = tmp_path / relative
        destination.parent.mkdir(parents=True, exist_ok=True)
        if source.is_dir():
            shutil.copytree(source, destination)
        else:
            shutil.copyfile(source, destination)
    script = tmp_path / ".github/scripts/forge_artifact_transfer.py"
    assert script.is_file(), (
        "forge_artifact_transfer.py missing from ci-summary sparse-checkout"
    )
    result = run_captured(
        [sys.executable, "-I", str(script), "purge-prefix", "--help"],
        capture_output=True,
        text=True,
        cwd=tmp_path,
    )
    assert result.returncode == 0, result.stderr
    assert "--prefix" in result.stdout


def test_prepare_reviewed_history_before_admission() -> None:
    steps = _job("ci.yml", "ci-mode")["steps"]
    history = next(step for step in steps if step.get("id") == "pr-history")
    assert history["if"] == "${{ fromJSON(steps.edge.outputs.event).is_review }}"
    assert history["env"]["BASE_SHA"] == "${{ github.event.pull_request.base.sha }}"
    assert history["env"]["HEAD_SHA"] == "${{ github.event.pull_request.head.sha }}"
    assert (
        ".ci-selector/.github/scripts/prefetch_proof_blobs.py prepare-pr"
        in history["run"]
    )
    assert not history.get("continue-on-error")
    assert all(
        steps.index(history) < i
        for i, step in enumerate(steps)
        if step.get("id") in {"python-policy", "plan", "verify"}
    )
