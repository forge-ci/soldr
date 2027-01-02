"""soldr#3343: ci/release.py starts and resumes one exact-SHA release."""

from __future__ import annotations

import json
import subprocess
from collections.abc import Sequence
from dataclasses import dataclass, field
from datetime import datetime, timedelta, timezone
from pathlib import Path
from typing import TYPE_CHECKING

import pytest
from conftest import load_script_module

if TYPE_CHECKING:
    # Static names for annotations only; the runtime copy is still `REL` below.
    import release as release_types

ROOT = Path(__file__).resolve().parent.parent
REL = load_script_module(ROOT / "ci" / "release.py", "soldr_release_front_door")
SHA = "a" * 40
OTHER = "b" * 40
CARGO = '[workspace.package]\nversion = "1.2.3"\n'


@dataclass(frozen=True)
class Job:
    """One `gh run view --json jobs` entry."""

    name: str
    status: str = "completed"
    conclusion: str = "success"
    started_at: str | None = None
    completed_at: str | None = None

    def to_json(self) -> dict:
        payload = {
            "name": self.name,
            "status": self.status,
            "conclusion": self.conclusion,
        }
        if self.started_at is not None:
            payload["started_at"] = self.started_at
        if self.completed_at is not None:
            payload["completed_at"] = self.completed_at
        return payload


@dataclass(frozen=True)
class GhRun:
    """One `gh run list --json` row (field names are gh's)."""

    run_id: int
    title: str
    status: str
    conclusion: str
    jobs: tuple[Job, ...] = ()
    created_at: str = ""

    def to_json(self) -> dict:
        return {
            "databaseId": self.run_id,
            "displayTitle": self.title,
            "status": self.status,
            "conclusion": self.conclusion,
            "createdAt": self.created_at,
        }


@dataclass(frozen=True)
class FakeIssue:
    number: int
    title: str

    def to_json(self) -> dict:
        return {"number": self.number, "title": self.title}


@dataclass
class FakeGit:
    """Answers git/gh calls from a scripted repository state."""

    ancestor: bool = True
    tag_sha: str | None = None
    ci_runs: list[GhRun] = field(default_factory=list)
    main_push_runs: list[GhRun] = field(
        default_factory=lambda: [GhRun(101, "main push", "completed", "success")]
    )
    open_attempt: int | None = None
    competing_attempts: list[FakeIssue] = field(default_factory=list)
    calls: list[list[str]] = field(default_factory=list)

    def __call__(self, argv: Sequence[str]) -> subprocess.CompletedProcess[str]:
        args = list(argv)
        self.calls.append(args)
        out, code = "", 0
        if args[:3] == ["git", "merge-base", "--is-ancestor"]:
            code = 0 if self.ancestor else 1
        elif args[:2] == ["git", "show"]:
            out = CARGO
        elif args[:2] == ["git", "ls-remote"]:
            out = f"{self.tag_sha}\trefs/tags/v1.2.3\n" if self.tag_sha else ""
        elif args[:3] == ["gh", "run", "list"]:
            if "--event" in args and args[args.index("--event") + 1] == "push":
                out = json.dumps([row.to_json() for row in self.main_push_runs])
            else:
                out = json.dumps([row.to_json() for row in self.ci_runs])
        elif args[:3] == ["gh", "run", "view"]:
            row = next(r for r in self.ci_runs if r.run_id == int(args[3]))
            out = json.dumps({"jobs": [job.to_json() for job in row.jobs]})
        elif args[:3] == ["gh", "issue", "list"]:
            issues = list(self.competing_attempts)
            if self.open_attempt:
                issues.append(
                    FakeIssue(
                        self.open_attempt,
                        f"release attempt v1.2.3 @ {SHA[:12]}",
                    )
                )
            out = json.dumps([item.to_json() for item in issues])
        elif args[:3] == ["gh", "issue", "create"]:
            out = "https://github.com/forge-ci/soldr/issues/4242\n"
        return subprocess.CompletedProcess(args, code, out, "")

    def dispatched(self) -> list[list[str]]:
        return [c for c in self.calls if c[:3] == ["gh", "workflow", "run"]]


def _healthy_probes(
    *,
    pypi_bytes: int = 1_000_000_000,
    pypi_versions: tuple[str, ...] = ("1.2.2",),
    npm_versions: frozenset[str] = frozenset({"1.2.2"}),
):
    releases = {
        ver: [{"filename": f"soldr-{ver}.whl", "size": pypi_bytes}]
        for ver in pypi_versions
    }
    return REL.PreflightProbes(
        fetch_pypi_project=lambda _project: {"releases": releases},
        fetch_npm_versions=lambda _pkg: npm_versions,
    )


def _main(
    argv: list[str],
    *,
    run: FakeGit,
    probes: release_types.PreflightProbes | None = None,
) -> int:
    """`REL.main` with healthy offline registry probes unless a test names its own."""
    return REL.main(argv, run=run, probes=probes or _healthy_probes())


def _plan_start(sha: str, run: FakeGit, *, now: datetime) -> release_types.Plan:
    """`REL.plan_start` with healthy offline registry probes."""
    return REL.plan_start(sha, run, now=now, probes=_healthy_probes())


def ci_run(
    run_id: int,
    status: str,
    conclusion: str = "",
    sha: str = SHA,
    jobs: tuple[Job, ...] = (),
    created_at: str = "",
) -> GhRun:
    return GhRun(run_id, f"CI full {sha}", status, conclusion, jobs, created_at)


def test_a_fresh_candidate_dispatches_full_ci() -> None:
    git = FakeGit()
    assert _main(["start", "--sha", SHA], run=git) == 0
    (call,) = git.dispatched()
    assert call[3] == "ci.yml" and f"candidate_sha={SHA}" in call


def test_a_running_ci_waits_without_dispatching() -> None:
    git = FakeGit(ci_runs=[ci_run(7, "in_progress")])
    assert _main(["start", "--sha", SHA], run=git) == 0
    assert not git.dispatched()


NOW = datetime(2026, 12, 5, 22, 0, tzinfo=timezone.utc)


def test_a_running_ci_with_a_failed_job_dispatches_a_fresh_ci() -> None:
    # soldr#4624: run 47559565632 sat non-completed after jobs had failed.
    jobs = (
        Job("CI mode"),
        Job("E2E windows", conclusion="failure"),
        Job("Full coverage", "queued", ""),
    )
    git = FakeGit(ci_runs=[ci_run(7, "in_progress", jobs=jobs)])
    plan = _plan_start(SHA, git, now=NOW)
    assert plan.action is REL.PlanAction.DISPATCH_CI


def test_a_run_queued_past_the_age_cap_dispatches_a_fresh_ci() -> None:
    old = (NOW - timedelta(seconds=REL.STALE_RUN_AGE_SECS + 60)).isoformat()
    git = FakeGit(ci_runs=[ci_run(7, "queued", jobs=(Job("CI mode"),), created_at=old)])
    assert _plan_start(SHA, git, now=NOW).action is REL.PlanAction.DISPATCH_CI


def test_a_young_healthy_run_still_waits() -> None:
    young = (NOW - timedelta(hours=1)).isoformat().replace("+00:00", "Z")
    jobs = (Job("CI mode"), Job("Lint", "in_progress", ""))
    git = FakeGit(ci_runs=[ci_run(7, "in_progress", jobs=jobs, created_at=young)])
    plan = _plan_start(SHA, git, now=NOW)
    assert (plan.action, plan.detail) == (REL.PlanAction.WAIT_FOR_CI, "7")


def test_a_dead_run_does_not_hide_a_live_one() -> None:
    dead = ci_run(9, "in_progress", jobs=(Job("Lint", conclusion="failure"),))
    live = ci_run(8, "in_progress", jobs=(Job("Lint", "in_progress", ""),))
    git = FakeGit(ci_runs=[dead, live])
    plan = _plan_start(SHA, git, now=NOW)
    assert (plan.action, plan.detail) == (REL.PlanAction.WAIT_FOR_CI, "8")


def test_a_green_ci_dispatches_the_release_with_its_run_id() -> None:
    git = FakeGit(
        ci_runs=[ci_run(9, "completed", "failure"), ci_run(8, "completed", "success")]
    )
    assert _main(["start", "--sha", SHA], run=git) == 0
    (call,) = git.dispatched()
    assert call[3] == "auto-release.yml"
    assert f"candidate_sha={SHA}" in call and "full_ci_run_id=8" in call


GREEN_REQUIRED = (Job("CI mode"), Job("Full coverage"), Job("Lint"))
JANITOR = "CI Pre / Cache janitor"


@pytest.mark.parametrize(
    ("status", "conclusion", "janitor"),
    [
        ("completed", "cancelled", Job(JANITOR, conclusion="cancelled")),
        ("queued", "", Job(JANITOR, "queued", "")),
    ],
)
def test_a_run_held_only_by_the_cache_janitor_dispatches_the_release(
    status: str, conclusion: str, janitor: Job
) -> None:
    # run 46265845489: Full coverage green, janitor cancelled -> run cancelled.
    jobs = (*GREEN_REQUIRED, janitor)
    git = FakeGit(ci_runs=[ci_run(46265845489, status, conclusion, jobs=jobs)])
    assert _main(["start", "--sha", SHA], run=git) == 0
    (call,) = git.dispatched()
    assert call[3] == "auto-release.yml" and "full_ci_run_id=46265845489" in call


def test_a_cancelled_run_with_a_cancelled_gating_job_is_not_a_proof() -> None:
    jobs = (*GREEN_REQUIRED, Job("Lint", conclusion="cancelled"))
    git = FakeGit(ci_runs=[ci_run(5, "completed", "cancelled", jobs=jobs)])
    assert _main(["start", "--sha", SHA], run=git) == 0
    (call,) = git.dispatched()
    assert call[3] == "ci.yml"


def test_runs_for_another_sha_are_ignored() -> None:
    git = FakeGit(ci_runs=[ci_run(8, "completed", "success", sha=OTHER)])
    _main(["start", "--sha", SHA], run=git)
    (call,) = git.dispatched()
    assert call[3] == "ci.yml"


def test_resume_after_the_tag_exists_at_the_same_sha() -> None:
    git = FakeGit(tag_sha=SHA, ci_runs=[ci_run(8, "completed", "success")])
    assert _main(["start", "--sha", SHA], run=git) == 0
    assert git.dispatched()[0][3] == "auto-release.yml"


@pytest.mark.parametrize(
    "git",
    [
        FakeGit(tag_sha=OTHER),
        FakeGit(ancestor=False),
    ],
)
def test_refusals_dispatch_nothing(git) -> None:
    assert _main(["start", "--sha", SHA], run=git) == 1
    assert not git.dispatched()


def test_a_short_sha_is_refused() -> None:
    git = FakeGit()
    assert _main(["start", "--sha", "abc123"], run=git) == 1
    assert not git.calls


def test_status_reports_tag_and_runs(capsys) -> None:
    git = FakeGit(tag_sha=SHA, ci_runs=[ci_run(8, "completed", "success")])
    assert _main(["status", "--sha", SHA], run=git) == 0
    out = capsys.readouterr().out
    assert "v1.2.3" in out and "full CI run 8: completed success" in out


def test_start_opens_one_attempt_issue_with_the_frozen_directive() -> None:
    git = FakeGit()
    assert _main(["start", "--sha", SHA], run=git) == 0
    (create,) = [c for c in git.calls if c[:3] == ["gh", "issue", "create"]]
    body = create[create.index("--body") + 1]
    assert f"candidate_sha: {SHA}" in body and "tag: v1.2.3" in body
    assert "x86_64-unknown-linux-gnu" in body
    (comment,) = [c for c in git.calls if c[:3] == ["gh", "issue", "comment"]]
    assert comment[3] == "4242" and "dispatched full CI" in comment[-1]


def test_resume_appends_to_the_existing_attempt() -> None:
    git = FakeGit(open_attempt=77, ci_runs=[ci_run(8, "completed", "success")])
    assert _main(["start", "--sha", SHA], run=git) == 0
    assert not [c for c in git.calls if c[:3] == ["gh", "issue", "create"]]
    (comment,) = [c for c in git.calls if c[:3] == ["gh", "issue", "comment"]]
    assert comment[3] == "77" and "auto-release.yml" in comment[-1]


def test_a_refusal_opens_no_attempt() -> None:
    git = FakeGit(tag_sha=OTHER)
    assert _main(["start", "--sha", SHA], run=git) == 1
    assert not [c for c in git.calls if c[:2] == ["gh", "issue"]]


def test_release_front_door_targets_forge_ci_repo_and_avoids_search_lag() -> None:
    """soldr#5397: query forge-ci/soldr directly before falling back to search."""
    assert REL.REPO == "forge-ci/soldr"

    title = REL.attempt_title("1.2.3", SHA)
    calls: list[list[str]] = []

    def runner(argv: Sequence[str]) -> subprocess.CompletedProcess:
        args = list(argv)
        calls.append(args)
        # Simulate GitHub Search indexing lag: `--search` returns nothing, while
        # the direct open-issue list sees the just-opened attempt issue.
        if args[:3] == ["gh", "issue", "list"] and "--search" not in args:
            payload = [
                {"number": 999, "title": "unrelated open issue"},
                {"number": 5361, "title": title},
            ]
            return subprocess.CompletedProcess(args, 0, json.dumps(payload), "")
        if args[:3] == ["gh", "issue", "list"]:
            return subprocess.CompletedProcess(args, 0, "[]", "")
        raise AssertionError(f"unexpected command: {args}")

    issue = REL.find_or_open_attempt("1.2.3", SHA, runner)
    assert issue == 5361
    assert len(calls) == 1
    assert "--repo" in calls[0]
    assert calls[0][calls[0].index("--repo") + 1] == "forge-ci/soldr"
    assert "--search" not in calls[0]
    assert "--limit" in calls[0]


def test_find_or_open_attempt_falls_back_to_search_when_not_in_recent_list() -> None:
    """soldr#5397: an older attempt beyond the direct list limit is still reused."""
    title = REL.attempt_title("1.2.3", SHA)
    calls: list[list[str]] = []

    def runner(argv: Sequence[str]) -> subprocess.CompletedProcess:
        args = list(argv)
        calls.append(args)
        if args[:3] == ["gh", "issue", "list"] and "--search" in args:
            return subprocess.CompletedProcess(
                args, 0, json.dumps([{"number": 5369, "title": title}]), ""
            )
        if args[:3] == ["gh", "issue", "list"]:
            return subprocess.CompletedProcess(args, 0, "[]", "")
        raise AssertionError(f"unexpected command: {args}")

    assert REL.find_or_open_attempt("1.2.3", SHA, runner) == 5369
    assert len(calls) == 2
    for call in calls:
        assert call[call.index("--repo") + 1] == "forge-ci/soldr"


def test_release_scripts_default_github_repo_to_forge_ci_soldr() -> None:
    """soldr#5397: no release helper falls back to the pre-transfer zackees/soldr."""
    scripts = [
        ROOT / "ci" / "release.py",
        ROOT / ".github" / "scripts" / "release_completeness.py",
        ROOT / ".github" / "scripts" / "release_detect.py",
        ROOT / ".github" / "scripts" / "release_promotion_gate.py",
        ROOT / ".github" / "scripts" / "release_publish.py",
        ROOT / ".github" / "scripts" / "verify_github_release_assets.py",
    ]
    for path in scripts:
        text = path.read_text(encoding="utf-8")
        assert '"zackees/soldr"' not in text, f"stale repo default in {path.name}"
        assert '"forge-ci/soldr"' in text, (
            f"missing forge-ci/soldr default in {path.name}"
        )


def test_preflight_refuses_low_pypi_headroom_and_skip_preflight_bypasses(
    capsys: pytest.CaptureFixture[str],
) -> None:
    git = FakeGit()
    tight_probes = _healthy_probes(pypi_bytes=9_850_000_000)
    assert _main(["start", "--sha", SHA], run=git, probes=tight_probes) == 1
    assert not git.dispatched()
    assert "pypi-prune/SKILL.md" in capsys.readouterr().err

    git_skip = FakeGit()
    assert (
        _main(
            ["start", "--sha", SHA, "--skip-preflight"],
            run=git_skip,
            probes=tight_probes,
        )
        == 0
    )
    assert git_skip.dispatched()[0][3] == "ci.yml"


def test_preflight_refuses_pypi_or_npm_version_collision_when_tag_absent(
    capsys: pytest.CaptureFixture[str],
) -> None:
    git_pypi = FakeGit(tag_sha=None)
    assert (
        _main(
            ["start", "--sha", SHA],
            run=git_pypi,
            probes=_healthy_probes(pypi_versions=("1.2.3",)),
        )
        == 1
    )
    assert not git_pypi.dispatched()
    assert "already published on PyPI" in capsys.readouterr().err

    git_npm = FakeGit(tag_sha=None)
    assert (
        _main(
            ["start", "--sha", SHA],
            run=git_npm,
            probes=_healthy_probes(npm_versions=frozenset({"1.2.3"})),
        )
        == 1
    )
    assert not git_npm.dispatched()
    assert "already published on npm" in capsys.readouterr().err

    # When tag exists at the exact same SHA (resuming partial release),
    # existing PyPI/npm versions must NOT block resume.
    git_resume = FakeGit(
        tag_sha=SHA,
        ci_runs=[ci_run(8, "completed", "success")],
    )
    assert (
        _main(
            ["start", "--sha", SHA],
            run=git_resume,
            probes=_healthy_probes(
                pypi_versions=("1.2.3",), npm_versions=frozenset({"1.2.3"})
            ),
        )
        == 0
    )
    assert git_resume.dispatched()[0][3] == "auto-release.yml"


def test_preflight_refuses_red_main_unless_allow_red_main(
    capsys: pytest.CaptureFixture[str],
) -> None:
    red_main = [GhRun(505, "push main", "completed", "failure")]
    git = FakeGit(main_push_runs=red_main)
    assert _main(["start", "--sha", SHA], run=git) == 1
    assert not git.dispatched()
    assert "505" in capsys.readouterr().err

    git_override = FakeGit(main_push_runs=red_main)
    assert _main(["start", "--sha", SHA, "--allow-red-main"], run=git_override) == 0
    assert git_override.dispatched()[0][3] == "ci.yml"


def test_competing_open_attempt_refuses_unless_supersede_closes_it(
    capsys: pytest.CaptureFixture[str],
) -> None:
    competing = [FakeIssue(9001, f"release attempt v1.2.3 @ {OTHER[:12]}")]
    git = FakeGit(competing_attempts=competing)
    assert _main(["start", "--sha", SHA], run=git) == 1
    assert not git.dispatched()
    assert "#9001" in capsys.readouterr().err

    git_sup = FakeGit(competing_attempts=competing)
    assert _main(["start", "--sha", SHA, "--supersede"], run=git_sup) == 0
    closes = [c for c in git_sup.calls if c[:3] == ["gh", "issue", "close"]]
    assert len(closes) == 1 and closes[0][3] == "9001"
    assert git_sup.dispatched()[0][3] == "ci.yml"


def test_ci_run_past_6h_with_active_in_progress_job_is_not_dead() -> None:
    old = (NOW - timedelta(hours=7)).isoformat()
    recent_start = (NOW - timedelta(minutes=20)).isoformat()
    jobs = (
        Job("CI mode", "completed", "success", completed_at=recent_start),
        Job("E2E macOS arm64", "in_progress", "", started_at=recent_start),
    )
    git = FakeGit(ci_runs=[ci_run(77, "in_progress", jobs=jobs, created_at=old)])
    plan = _plan_start(SHA, git, now=NOW)
    assert (plan.action, plan.detail) == (REL.PlanAction.WAIT_FOR_CI, "77")

    # Even if no job is in_progress yet, recent completion activity keeps it alive.
    queued_recent = (
        Job("CI mode", "completed", "success", completed_at=recent_start),
        Job("E2E macOS arm64", "queued", ""),
    )
    git_recent = FakeGit(
        ci_runs=[ci_run(78, "in_progress", jobs=queued_recent, created_at=old)]
    )
    assert _plan_start(SHA, git_recent, now=NOW).action is REL.PlanAction.WAIT_FOR_CI

    # If the single in_progress job itself started > 6h ago, treat it as hung/dead.
    hung_start = (NOW - timedelta(hours=6, minutes=15)).isoformat()
    hung_jobs = (Job("E2E macOS arm64", "in_progress", "", started_at=hung_start),)
    git_hung = FakeGit(
        ci_runs=[ci_run(79, "in_progress", jobs=hung_jobs, created_at=old)]
    )
    assert _plan_start(SHA, git_hung, now=NOW).action is REL.PlanAction.DISPATCH_CI


def test_start_forwards_macos_arm64_runner_and_promote_run_id() -> None:
    git = FakeGit(ci_runs=[ci_run(8, "completed", "success")])
    assert (
        _main(
            [
                "start",
                "--sha",
                SHA,
                "--macos-arm64-runner",
                "macos-15-large",
                "--promote-run-id",
                "555555",
            ],
            run=git,
        )
        == 0
    )
    (call,) = git.dispatched()
    assert call[3] == "auto-release.yml"
    assert "macos_arm64_runner=macos-15-large" in call
    assert "promote_run_id=555555" in call
