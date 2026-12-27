#!/usr/bin/env python3
"""Release front door: start, resume and report one exact-SHA release (soldr#3343).

A soldr release is two dispatches on one merged commit (RELEASE.md): full CI
with ``candidate_sha``, then ``auto-release.yml`` with the same SHA and that
CI run's id. Doing them by hand meant copying run ids between pages and, after
a failure, working out which step to repeat. This script owns the sequence and
is idempotent, so **re-running ``start`` is the resume path**. It never bumps a
version and never touches a tag: the workflow mints the tag.

    uv run --no-project python ci/release.py status --sha <40-hex>
    uv run --no-project python ci/release.py start  --sha <40-hex>

``start`` is a state machine, one step per invocation:

1. refuse a SHA that is not a full 40-hex commit reachable from ``origin/main``;
2. refuse when ``v<version>`` (from ``Cargo.toml`` at that SHA) already tags a
   *different* commit -- a conflicting identity is never moved;
3. with a successful ``CI full <sha>`` run: dispatch ``auto-release.yml`` with
   ``candidate_sha`` and ``full_ci_run_id``;
4. with one still running: report it and stop (run ``start`` again later);
5. otherwise: dispatch full CI for the SHA and stop.

``auto-release.yml`` itself skips surfaces that are already complete, so a
second release dispatch for the same SHA only retries what is missing.

Every ``start`` also keeps the attempt's live control record: one open issue
per (version, SHA), titled ``release attempt v<version> @ <sha12>``, whose body
is the frozen directive (SHA, tag, mode, targets, destinations) and whose
comments are the timestamped state transitions.
"""

from __future__ import annotations

import argparse
import importlib.util
import json
import re
import subprocess
import sys
import tomllib
from collections.abc import Callable, Sequence
from dataclasses import dataclass
from datetime import datetime, timezone
from enum import Enum
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
for _p in (ROOT / "src", ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))
# pylint: disable-next=wrong-import-position
from _tools import (  # noqa: E402 -- source-relative bootstrap
    CommitId,
    GhOptions,
    GitClient,
    GitError,
    GitHubError,
    GitHubMutationClient,
    GitHubReadClient,
    GitOptions,
    GitRef,
    GitRemoteClient,
    IssueNumber,
    IssueStateFilter,
    JobRecord,
    OptionalLocks,
    RemoteName,
    RepoRelPath,
    RepoSlug,
    Revision,
    RunId,
    TagName,
    WorkflowEventFilter,
    WorkflowFile,
    WorkflowInput,
    from_completed_process_runner,
)

from soldr._process import run_captured  # noqa: E402 -- source-relative bootstrap

_GATE_SPEC = importlib.util.spec_from_file_location(
    "release_full_ci_gate", ROOT / ".github" / "scripts" / "release_full_ci_gate.py"
)
assert _GATE_SPEC and _GATE_SPEC.loader
GATE = importlib.util.module_from_spec(_GATE_SPEC)
_GATE_SPEC.loader.exec_module(GATE)

REPO = "forge-ci/soldr"
CI_WORKFLOW = "ci.yml"
RELEASE_WORKFLOW = "auto-release.yml"
SHA = re.compile(r"[0-9a-f]{40}")

Runner = Callable[[Sequence[str]], subprocess.CompletedProcess]


class ReleaseError(Exception):
    """A refusal: nothing was dispatched."""


class RunStatus(Enum):
    QUEUED = "queued"
    IN_PROGRESS = "in_progress"
    COMPLETED = "completed"
    OTHER = "other"


class RunConclusion(Enum):
    EMPTY = ""
    SUCCESS = "success"
    CANCELLED = "cancelled"
    FAILURE = "failure"
    TIMED_OUT = "timed_out"
    STARTUP_FAILURE = "startup_failure"
    OTHER = "other"


class PlanAction(Enum):
    DISPATCH_RELEASE = "dispatch-release"
    WAIT_FOR_CI = "wait-for-ci"
    DISPATCH_CI = "dispatch-ci"


def parse_run_status(raw: str) -> RunStatus:
    for member in RunStatus:
        if member is not RunStatus.OTHER and member.value == raw:
            return member
    return RunStatus.OTHER


def parse_run_conclusion(raw: str) -> RunConclusion:
    for member in RunConclusion:
        if member is not RunConclusion.OTHER and member.value == raw:
            return member
    return RunConclusion.OTHER


@dataclass(frozen=True)
class CiRun:
    run_id: int
    status: RunStatus
    conclusion: RunConclusion
    created_at: str = ""


# soldr#4624: a full CI run queued or in progress longer than this is treated
# as dead (e.g. a self-hosted job no runner will ever pick up), so `start`
# dispatches a fresh run instead of waiting on it forever.
STALE_RUN_AGE_SECS = 6 * 60 * 60
_FAILED_JOB_CONCLUSIONS = frozenset(
    {
        RunConclusion.FAILURE,
        RunConclusion.TIMED_OUT,
        RunConclusion.STARTUP_FAILURE,
    }
)


@dataclass(frozen=True)
class Plan:
    """What `start` decided, and the command it ran (if any)."""

    version: str
    action: PlanAction
    detail: str


def default_runner(argv: Sequence[str]) -> subprocess.CompletedProcess:
    return run_captured(list(argv), capture_output=True, text=True, check=False)


def _git_client(run: Runner) -> GitClient:
    return GitClient(
        ROOT,
        GitOptions(locks=OptionalLocks.GIT_DEFAULT),
        transport=from_completed_process_runner(run),
    )


def _git_remote_client(run: Runner) -> GitRemoteClient:
    return GitRemoteClient(
        ROOT,
        GitOptions(locks=OptionalLocks.GIT_DEFAULT),
        transport=from_completed_process_runner(run),
    )


def _gh_read_client(run: Runner) -> GitHubReadClient:
    return GitHubReadClient(
        GhOptions(repo=RepoSlug.parse(REPO)),
        transport=from_completed_process_runner(run),
    )


def _gh_mutation_client(run: Runner) -> GitHubMutationClient:
    return GitHubMutationClient(
        GhOptions(repo=RepoSlug.parse(REPO)),
        transport=from_completed_process_runner(run),
    )


class _GateJobWire(dict[str, str]):
    """Wire-boundary job dict passed to ``release_full_ci_gate.jobs_prove_full_ci``."""


# stringly: edge
def _job_to_gate_wire(job: JobRecord) -> _GateJobWire:
    return _GateJobWire(
        {
            "name": job.name,
            "status": job.status.value,
            "conclusion": job.conclusion.value,
        }
    )


def validate_sha(sha: str, run: Runner) -> None:
    if not SHA.fullmatch(sha):
        raise ReleaseError("candidate SHA must be a full 40-character lowercase commit")
    try:
        is_anc = _git_client(run).is_ancestor(Revision(sha), Revision("origin/main"))
    except GitError as exc:
        raise ReleaseError(str(exc)) from exc
    if not is_anc:
        raise ReleaseError(f"{sha} is not reachable from origin/main (fetch first?)")


def version_at(sha: str, run: Runner) -> str:
    try:
        raw = _git_client(run).show_text(Revision(sha), RepoRelPath("Cargo.toml"))
    except GitError as exc:
        raise ReleaseError(str(exc)) from exc
    if raw is None:
        raise ReleaseError(f"failed to read Cargo.toml at {sha}")
    manifest = tomllib.loads(raw)
    version = manifest.get("workspace", {}).get("package", {}).get("version")
    if not isinstance(version, str):
        raise ReleaseError(
            "Cargo.toml at the candidate has no [workspace.package].version"
        )
    return version


def tagged_sha(tag: str, run: Runner) -> str | None:
    """The commit `tag` points at on origin, or None when it does not exist."""
    try:
        oid = _git_remote_client(run).ls_remote_tag(RemoteName("origin"), TagName(tag))
    except (GitError, ValueError) as exc:
        raise ReleaseError(str(exc)) from exc
    return oid.value if oid is not None else None


# stringly: edge
def _map_run_status(status: object) -> RunStatus:
    return parse_run_status(getattr(status, "value", ""))


# stringly: edge
def _map_run_conclusion(conclusion: object) -> RunConclusion:
    return parse_run_conclusion(getattr(conclusion, "value", ""))


def ci_full_runs(sha: str, run: Runner) -> list[CiRun]:
    """`CI full <sha>` workflow_dispatch runs of ci.yml, newest first."""
    try:
        summaries = _gh_read_client(run).list_workflow_runs(
            WorkflowFile(CI_WORKFLOW),
            event=WorkflowEventFilter.WORKFLOW_DISPATCH,
            limit=50,
        )
    except GitHubError as exc:
        raise ReleaseError(str(exc)) from exc
    return [
        CiRun(
            item.run_id,
            _map_run_status(item.status),
            _map_run_conclusion(item.conclusion),
            item.created_at,
        )
        for item in summaries
        if item.display_title == f"CI full {sha}"
    ]


def ci_run_proves(ci: CiRun, run: Runner) -> bool:
    """Same acceptance as auto-release's release_full_ci_gate.py: a green run,
    or one held back only by non-gating jobs (the ci-pre Cache janitor)."""
    if ci.status is RunStatus.COMPLETED and ci.conclusion is RunConclusion.SUCCESS:
        return True
    if ci.conclusion not in (RunConclusion.EMPTY, RunConclusion.CANCELLED):
        return False
    try:
        jobs = _gh_read_client(run).view_run_jobs(RunId(ci.run_id))
    except GitHubError as exc:
        raise ReleaseError(str(exc)) from exc
    return GATE.jobs_prove_full_ci([_job_to_gate_wire(job) for job in jobs])


def _job_conclusions(ci: CiRun, run: Runner) -> list[RunConclusion]:
    try:
        jobs = _gh_read_client(run).view_run_jobs(RunId(ci.run_id))
    except GitHubError as exc:
        raise ReleaseError(str(exc)) from exc
    return [_map_run_conclusion(job.conclusion) for job in jobs]


def _run_age_secs(ci: CiRun, now: datetime) -> float | None:
    if not ci.created_at:
        return None
    try:
        created = datetime.fromisoformat(ci.created_at.replace("Z", "+00:00"))
    except ValueError:
        return None
    if created.tzinfo is None:
        created = created.replace(tzinfo=timezone.utc)
    return (now - created).total_seconds()


def ci_run_is_dead(ci: CiRun, run: Runner, now: datetime) -> bool:
    """A non-completed run that can never prove the SHA (soldr#4624).

    Either a job has already failed, or the run has been queued/in progress
    past STALE_RUN_AGE_SECS (a stuck self-hosted job keeps it non-completed
    even after force-cancel).
    """
    age = _run_age_secs(ci, now)
    if age is not None and age > STALE_RUN_AGE_SECS:
        return True
    return any(c in _FAILED_JOB_CONCLUSIONS for c in _job_conclusions(ci, run))


def plan_start(sha: str, run: Runner, now: datetime | None = None) -> Plan:
    validate_sha(sha, run)
    version = version_at(sha, run)
    tag = f"v{version}"
    existing = tagged_sha(tag, run)
    if existing is not None and existing != sha:
        raise ReleaseError(
            f"{tag} already tags {existing}, not {sha}; a released version is never "
            "moved -- bump the version for a new candidate"
        )
    runs = ci_full_runs(sha, run)
    passed = next((r for r in runs if ci_run_proves(r, run)), None)
    if passed is not None:
        return Plan(version, PlanAction.DISPATCH_RELEASE, str(passed.run_id))
    current = now or datetime.now(timezone.utc)
    running = next(
        (
            r
            for r in runs
            if r.status is not RunStatus.COMPLETED
            and not ci_run_is_dead(r, run, current)
        ),
        None,
    )
    if running is not None:
        return Plan(version, PlanAction.WAIT_FOR_CI, str(running.run_id))
    return Plan(version, PlanAction.DISPATCH_CI, "")


def execute(plan: Plan, sha: str, run: Runner) -> str:
    gh_mut = _gh_mutation_client(run)
    try:
        if plan.action is PlanAction.DISPATCH_RELEASE:
            gh_mut.dispatch_workflow(
                WorkflowFile(RELEASE_WORKFLOW),
                GitRef("main"),
                inputs=(
                    WorkflowInput("candidate_sha", CommitId(sha).value),
                    WorkflowInput("full_ci_run_id", plan.detail),
                ),
            )
            return f"dispatched {RELEASE_WORKFLOW} for v{plan.version} with full CI run {plan.detail}"
        if plan.action is PlanAction.WAIT_FOR_CI:
            return (
                f"full CI run {plan.detail} for {sha} is still running; "
                "run `start` again once it succeeds"
            )
        gh_mut.dispatch_workflow(
            WorkflowFile(CI_WORKFLOW),
            GitRef("main"),
            inputs=(WorkflowInput("candidate_sha", CommitId(sha).value),),
        )
    except (GitHubError, ValueError) as exc:
        raise ReleaseError(str(exc)) from exc
    return f"dispatched full CI for v{plan.version} at {sha}; run `start` again once it succeeds"


def attempt_title(version: str, sha: str) -> str:
    return f"release attempt v{version} @ {sha[:12]}"


def attempt_directive(version: str, sha: str, targets: list[str]) -> str:
    """The attempt issue's body: the live control record (soldr#3343).

    It is written once, when the attempt starts, and never edited: the
    scope (SHA, tag, mode, targets, destinations) is frozen for the life of
    the attempt. State transitions are appended as comments.
    """
    target_lines = "\n".join(f"  - {triple}" for triple in targets)
    return (
        f"Release attempt for `v{version}` on exact SHA `{sha}`, driven by "
        "`ci/release.py` (soldr#3343). Do not edit the directive; the script "
        "appends state transitions as comments.\n\n"
        "```yaml\n"
        f"candidate_sha: {sha}\n"
        f"tag: v{version}\n"
        "mode: full\n"
        "destinations: [github-release, pypi, npm]\n"
        "crates_io: skipped while every workspace crate is publish = false\n"
        "targets:\n"
        f"{target_lines}\n"
        "```\n"
    )


def find_or_open_attempt(version: str, sha: str, run: Runner) -> int:
    """The open attempt issue for (version, SHA), opened when there is none."""
    title = attempt_title(version, sha)
    gh_read = _gh_read_client(run)
    # soldr#5397: query recent open issues directly before falling back to
    # GitHub Search (`--search`), whose indexing lag can miss a freshly opened
    # attempt and otherwise create duplicates.
    try:
        for item in gh_read.list_issues(state=IssueStateFilter.OPEN, limit=100):
            if item.title == title:
                return item.number
        for item in gh_read.list_issues(
            state=IssueStateFilter.OPEN, limit=None, search=f'"{title}" in:title'
        ):
            if item.title == title:
                return item.number
        created = _gh_mutation_client(run).create_issue(
            title=title,
            body=attempt_directive(version, sha, release_targets()),
        )
    except GitHubError as exc:
        raise ReleaseError(str(exc)) from exc
    return created.value


class ReleaseTargetStatus(Enum):
    INCLUDED = "included"
    DOCUMENTED_EXCLUSION = "documented-exclusion"
    OTHER = "other"


def parse_release_target_status(raw: object) -> ReleaseTargetStatus:
    if isinstance(raw, str):
        for member in ReleaseTargetStatus:
            if member is not ReleaseTargetStatus.OTHER and member.value == raw:
                return member
    return ReleaseTargetStatus.OTHER


def release_targets() -> list[str]:
    """The canonical release targets (ci/canonical-targets.json)."""
    contract = json.loads(
        (ROOT / "ci" / "canonical-targets.json").read_text(encoding="utf-8")
    )
    return [
        entry["triple"]
        for entry in contract["targets"]
        if parse_release_target_status(entry["release"]["status"])
        is ReleaseTargetStatus.INCLUDED
    ]


def record_transition(issue: int, message: str, run: Runner) -> None:
    stamp = datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    try:
        _gh_mutation_client(run).comment_issue(
            IssueNumber(issue), f"`{stamp}` {message}"
        )
    except (GitHubError, ValueError) as exc:
        raise ReleaseError(str(exc)) from exc


# stringly: edge
def _format_ci_run(ci: CiRun) -> str:
    return f"full CI run {ci.run_id}: {ci.status.value} {ci.conclusion.value}".rstrip()


def status(sha: str, run: Runner) -> str:
    validate_sha(sha, run)
    version = version_at(sha, run)
    tag = f"v{version}"
    existing = tagged_sha(tag, run)
    runs = ci_full_runs(sha, run)
    lines = [f"candidate {sha} -> {tag}"]
    lines.append(f"tag: {'absent' if existing is None else existing}")
    if not runs:
        lines.append("full CI: none dispatched")
    for ci in runs:
        lines.append(_format_ci_run(ci))
    return "\n".join(lines)


def main(argv: list[str] | None = None, run: Runner = default_runner) -> int:
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument("command", choices=["status", "start"])
    parser.add_argument("--sha", required=True)
    args = parser.parse_args(argv)
    try:
        if args.command == "status":
            print(status(args.sha, run))
        else:
            plan = plan_start(args.sha, run)
            issue = find_or_open_attempt(plan.version, args.sha, run)
            message = execute(plan, args.sha, run)
            record_transition(issue, message, run)
            print(f"{message} (attempt #{issue})")
    except ReleaseError as error:
        print(f"release: refused: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
