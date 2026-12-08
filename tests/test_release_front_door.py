"""soldr#3343: ci/release.py starts and resumes one exact-SHA release."""

from __future__ import annotations

import json
import subprocess
from collections.abc import Sequence
from dataclasses import dataclass, field
from datetime import datetime, timedelta, timezone
from pathlib import Path

import pytest
from conftest import load_script_module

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

    def to_json(self) -> dict:
        return {"name": self.name, "status": self.status, "conclusion": self.conclusion}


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


@dataclass
class FakeGit:
    """Answers git/gh calls from a scripted repository state."""

    ancestor: bool = True
    tag_sha: str | None = None
    ci_runs: list[GhRun] = field(default_factory=list)
    open_attempt: int | None = None
    calls: list[list[str]] = field(default_factory=list)

    def __call__(self, argv: Sequence[str]) -> subprocess.CompletedProcess:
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
            out = json.dumps([row.to_json() for row in self.ci_runs])
        elif args[:3] == ["gh", "run", "view"]:
            row = next(r for r in self.ci_runs if r.run_id == int(args[3]))
            out = json.dumps({"jobs": [job.to_json() for job in row.jobs]})
        elif args[:3] == ["gh", "issue", "list"]:
            title = f"release attempt v1.2.3 @ {SHA[:12]}"
            rows = [{"number": self.open_attempt, "title": title}]
            out = json.dumps(rows if self.open_attempt else [])
        elif args[:3] == ["gh", "issue", "create"]:
            out = "https://github.com/zackees/soldr/issues/4242\n"
        return subprocess.CompletedProcess(args, code, out, "")

    def dispatched(self) -> list[list[str]]:
        return [c for c in self.calls if c[:3] == ["gh", "workflow", "run"]]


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
    assert REL.main(["start", "--sha", SHA], run=git) == 0
    (call,) = git.dispatched()
    assert call[3] == "ci.yml" and f"candidate_sha={SHA}" in call


def test_a_running_ci_waits_without_dispatching() -> None:
    git = FakeGit(ci_runs=[ci_run(7, "in_progress")])
    assert REL.main(["start", "--sha", SHA], run=git) == 0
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
    plan = REL.plan_start(SHA, git, now=NOW)
    assert plan.action == "dispatch-ci"


def test_a_run_queued_past_the_age_cap_dispatches_a_fresh_ci() -> None:
    old = (NOW - timedelta(seconds=REL.STALE_RUN_AGE_SECS + 60)).isoformat()
    git = FakeGit(ci_runs=[ci_run(7, "queued", jobs=(Job("CI mode"),), created_at=old)])
    assert REL.plan_start(SHA, git, now=NOW).action == "dispatch-ci"


def test_a_young_healthy_run_still_waits() -> None:
    young = (NOW - timedelta(hours=1)).isoformat().replace("+00:00", "Z")
    jobs = (Job("CI mode"), Job("Lint", "in_progress", ""))
    git = FakeGit(ci_runs=[ci_run(7, "in_progress", jobs=jobs, created_at=young)])
    plan = REL.plan_start(SHA, git, now=NOW)
    assert (plan.action, plan.detail) == ("wait-for-ci", "7")


def test_a_dead_run_does_not_hide_a_live_one() -> None:
    dead = ci_run(9, "in_progress", jobs=(Job("Lint", conclusion="failure"),))
    live = ci_run(8, "in_progress", jobs=(Job("Lint", "in_progress", ""),))
    git = FakeGit(ci_runs=[dead, live])
    plan = REL.plan_start(SHA, git, now=NOW)
    assert (plan.action, plan.detail) == ("wait-for-ci", "8")


def test_a_green_ci_dispatches_the_release_with_its_run_id() -> None:
    git = FakeGit(
        ci_runs=[ci_run(9, "completed", "failure"), ci_run(8, "completed", "success")]
    )
    assert REL.main(["start", "--sha", SHA], run=git) == 0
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
    assert REL.main(["start", "--sha", SHA], run=git) == 0
    (call,) = git.dispatched()
    assert call[3] == "auto-release.yml" and "full_ci_run_id=46265845489" in call


def test_a_cancelled_run_with_a_cancelled_gating_job_is_not_a_proof() -> None:
    jobs = (*GREEN_REQUIRED, Job("Lint", conclusion="cancelled"))
    git = FakeGit(ci_runs=[ci_run(5, "completed", "cancelled", jobs=jobs)])
    assert REL.main(["start", "--sha", SHA], run=git) == 0
    (call,) = git.dispatched()
    assert call[3] == "ci.yml"


def test_runs_for_another_sha_are_ignored() -> None:
    git = FakeGit(ci_runs=[ci_run(8, "completed", "success", sha=OTHER)])
    REL.main(["start", "--sha", SHA], run=git)
    (call,) = git.dispatched()
    assert call[3] == "ci.yml"


def test_resume_after_the_tag_exists_at_the_same_sha() -> None:
    git = FakeGit(tag_sha=SHA, ci_runs=[ci_run(8, "completed", "success")])
    assert REL.main(["start", "--sha", SHA], run=git) == 0
    assert git.dispatched()[0][3] == "auto-release.yml"


@pytest.mark.parametrize(
    "git",
    [
        FakeGit(tag_sha=OTHER),
        FakeGit(ancestor=False),
    ],
)
def test_refusals_dispatch_nothing(git) -> None:
    assert REL.main(["start", "--sha", SHA], run=git) == 1
    assert not git.dispatched()


def test_a_short_sha_is_refused() -> None:
    git = FakeGit()
    assert REL.main(["start", "--sha", "abc123"], run=git) == 1
    assert not git.calls


def test_status_reports_tag_and_runs(capsys) -> None:
    git = FakeGit(tag_sha=SHA, ci_runs=[ci_run(8, "completed", "success")])
    assert REL.main(["status", "--sha", SHA], run=git) == 0
    out = capsys.readouterr().out
    assert "v1.2.3" in out and "full CI run 8: completed success" in out


def test_start_opens_one_attempt_issue_with_the_frozen_directive() -> None:
    git = FakeGit()
    assert REL.main(["start", "--sha", SHA], run=git) == 0
    (create,) = [c for c in git.calls if c[:3] == ["gh", "issue", "create"]]
    body = create[create.index("--body") + 1]
    assert f"candidate_sha: {SHA}" in body and "tag: v1.2.3" in body
    assert "x86_64-unknown-linux-gnu" in body
    (comment,) = [c for c in git.calls if c[:3] == ["gh", "issue", "comment"]]
    assert comment[3] == "4242" and "dispatched full CI" in comment[-1]


def test_resume_appends_to_the_existing_attempt() -> None:
    git = FakeGit(open_attempt=77, ci_runs=[ci_run(8, "completed", "success")])
    assert REL.main(["start", "--sha", SHA], run=git) == 0
    assert not [c for c in git.calls if c[:3] == ["gh", "issue", "create"]]
    (comment,) = [c for c in git.calls if c[:3] == ["gh", "issue", "comment"]]
    assert comment[3] == "77" and "auto-release.yml" in comment[-1]


def test_a_refusal_opens_no_attempt() -> None:
    git = FakeGit(tag_sha=OTHER)
    assert REL.main(["start", "--sha", SHA], run=git) == 1
    assert not [c for c in git.calls if c[:2] == ["gh", "issue"]]
