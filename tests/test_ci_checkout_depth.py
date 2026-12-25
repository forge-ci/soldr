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
    ("ci.yml", "path-selection"),
    ("ci.yml", "lint"),
    ("ci.yml", "windows-e2e-policy"),
    ("ci.yml", "wheel-cross-policy"),
    # soldr#5201: ci-test's cargo-audit stage diffs against the merge base.
    ("_build-and-test.yml", "build-and-test"),
]


linux_step = pytest.mark.skipif(
    sys.platform == "win32", reason="the step is a Linux runner script"
)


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
    assert with_.get("fetch-depth") == 0, (workflow, job_id)
    assert with_.get("filter") == "blob:none", (workflow, job_id)


@pytest.mark.parametrize(
    ("workflow", "job_id"),
    [
        ("ci.yml", "ci-mode"),
        ("ci.yml", "path-selection"),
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


SELECTOR_FILES = [".github/scripts/ci_mode.py", *sorted(ENV_ADAPTER_FILES)]


def _base_step(job_id: str) -> dict:
    steps = _job("ci.yml", job_id)["steps"]
    return next(s for s in steps if "BASE_SHA" in s.get("env", {}))


def test_ci_mode_clones_this_repository_once() -> None:
    """signal#363: the second checkout cost 5 s (p90 26 s) of a 120 s budget."""
    own = [
        s["with"]
        for s in _job("ci.yml", "ci-mode")["steps"]
        if "actions/checkout@" in s.get("uses", "")
        and "repository" not in s.get("with", {})
    ]
    assert len(own) == 1, own
    assert set(SELECTOR_FILES) <= set(own[0]["sparse-checkout"].splitlines())
    assert own[0]["sparse-checkout-cone-mode"] is False
    step = _base_step("ci-mode")
    assert step["env"]["BASE_SHA"] == (
        "${{ github.event.pull_request.base.sha || github.sha }}"
    )
    for entry in SELECTOR_FILES:
        assert entry in step["run"], entry
    mode = next(s for s in _job("ci.yml", "ci-mode")["steps"] if s.get("id") == "mode")
    assert mode["run"].startswith("python3 .ci-selector/.github/scripts/ci_mode.py ")


@linux_step
def test_ci_mode_runs_the_base_branch_selector(tmp_path: Path) -> None:
    def git(*args: str) -> str:
        identity = ["-c", "user.name=t", "-c", "user.email=t@example.invalid"]
        result = run_captured(
            ["git", "-C", str(tmp_path), *identity, *args],
            check=True,
            capture_output=True,
            text=True,
        )
        return result.stdout.strip()

    git("init", "-q")
    for entry in SELECTOR_FILES:
        destination = tmp_path / entry
        destination.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(REPO_ROOT / entry, destination)
    git("add", ".")
    git("commit", "-qm", "base")
    base = git("rev-parse", "HEAD")
    (tmp_path / SELECTOR_FILES[0]).write_text("raise SystemExit(99)\n", "utf-8")
    git("commit", "-qam", "head")

    script = f"cd '{tmp_path}'\nexport BASE_SHA={base}\n{_base_step('ci-mode')['run']}"
    run_captured(
        ["bash", "--noprofile", "--norc", "-e", "-c", script],
        check=True,
        capture_output=True,
        text=True,
    )
    for entry in SELECTOR_FILES:
        materialized = (tmp_path / ".ci-selector" / entry).read_bytes()
        assert materialized == (REPO_ROOT / entry).read_bytes(), entry


POLICY_FILES = [".github/scripts/ci_path_policy.py", *sorted(ENV_ADAPTER_FILES)]


def _policy_step() -> dict:
    steps = _job("ci.yml", "path-selection")["steps"]
    return next(s for s in steps if "BASE_SHA" in s.get("env", {}))


def test_path_selection_clones_once() -> None:
    """signal#363: a second checkout cost ~10 s (p90 30 s) of a 120 s budget."""
    path_job = _job("ci.yml", "path-selection")
    checkouts = [
        s for s in path_job["steps"] if "actions/checkout@" in s.get("uses", "")
    ]
    assert len(checkouts) == 1
    # One checkout fetches the helper blobs in one batch, so `git show` of an
    # unchanged base file needs no further request.
    assert set(checkouts[0]["with"]["sparse-checkout"].splitlines()) == set(
        POLICY_FILES
    )
    assert checkouts[0]["with"]["sparse-checkout-cone-mode"] is False
    assert _policy_step()["env"]["BASE_SHA"] == (
        "${{ github.event.pull_request.base.sha || github.sha }}"
    )
    # path-selection runs stdlib Python directly without setup-uv (soldr#4548).
    steps_text = " ".join(
        f"{s.get('uses', '')} {s.get('run', '')}" for s in path_job["steps"]
    )
    assert "python3 .ci-policy/.github/scripts/ci_path_policy.py" in steps_text
    assert "setup-uv" not in steps_text
    assert "uv run" not in steps_text


@linux_step
def test_path_selection_runs_the_base_branch_policy(tmp_path: Path) -> None:
    def git(*args: str) -> str:
        identity = ["-c", "user.name=t", "-c", "user.email=t@example.invalid"]
        result = run_captured(
            ["git", "-C", str(tmp_path), *identity, *args],
            check=True,
            capture_output=True,
            text=True,
        )
        return result.stdout.strip()

    git("init", "-q")
    for entry in POLICY_FILES:
        destination = tmp_path / entry
        destination.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(REPO_ROOT / entry, destination)
    git("add", ".")
    git("commit", "-qm", "base")
    base = git("rev-parse", "HEAD")
    # The PR head tampers with the policy; the step must not pick that up.
    (tmp_path / POLICY_FILES[0]).write_text("raise SystemExit(99)\n", encoding="utf-8")
    git("commit", "-qam", "head")

    run_captured(
        [
            "bash",
            "--noprofile",
            "--norc",
            "-e",
            "-o",
            "pipefail",
            "-c",
            f"cd '{tmp_path}'\nexport BASE_SHA={base}\n{_policy_step()['run']}",
        ],
        check=True,
        capture_output=True,
        text=True,
    )
    for entry in POLICY_FILES:
        materialized = (tmp_path / ".ci-policy" / entry).read_bytes()
        assert materialized == (REPO_ROOT / entry).read_bytes(), entry
    result = run_captured(
        [
            sys.executable,
            "-I",
            str(tmp_path / ".ci-policy" / POLICY_FILES[0]),
            "--help",
        ],
        check=False,
        capture_output=True,
        text=True,
    )
    assert result.returncode == 0, result.stderr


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
                *ENV_ADAPTER_FILES,
                ".github/scripts/ci_failure_reasons.py",
                ".github/scripts/ci_full_coverage.py",
                ".github/scripts/ci_mode.py",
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
