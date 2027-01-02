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

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import argparse
import asyncio
import importlib.util
import json
import re
import subprocess
import sys
import tomllib
import urllib.parse
from collections.abc import Callable, Sequence
from dataclasses import dataclass
from datetime import datetime, timezone
from enum import Enum
from pathlib import Path
from typing import NamedTuple, Protocol, cast

ROOT = Path(__file__).resolve().parent.parent
for _p in (ROOT / ".github" / "scripts", ROOT / "src", ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))
# pylint: disable-next=wrong-import-position
from _tools import (  # noqa: E402 -- source-relative bootstrap
    AsyncCommandTransport,
    AsyncGhOptions,
    AsyncGitClient,
    AsyncGitError,
    AsyncGitHubError,
    AsyncGitHubMutationClient,
    AsyncGitHubReadClient,
    AsyncGitOptions,
    AsyncGitRemoteClient,
    CommitId,
    GitRef,
    IssueNumber,
    IssueStateFilter,
    IssueSummary,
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
    async_transport_from_completed_process_runner,
    default_async_transport,
)
from _tools import (  # noqa: E402 -- source-relative bootstrap
    RunConclusion as ApiRunConclusion,
)
from _tools import (  # noqa: E402 -- source-relative bootstrap
    RunStatus as ApiRunStatus,
)
from network_client import (  # noqa: E402  # pylint: disable=wrong-import-position
    HttpClient,
    parse_json_body,
)

from soldr._process import run_captured  # noqa: E402 -- source-relative bootstrap

HTTP = HttpClient()


class _GateModule(Protocol):
    def jobs_prove_full_ci(self, jobs: Sequence[dict[str, str]]) -> bool: ...


class _HeadroomVerdictLike(Protocol):
    @property
    def current_bytes(self) -> int: ...

    @property
    def project_limit(self) -> int: ...

    @property
    def remaining_bytes(self) -> int: ...

    @property
    def min_headroom_bytes(self) -> int: ...

    @property
    def failures(self) -> tuple[str, ...]: ...

    @property
    def warnings(self) -> tuple[str, ...]: ...


class _PypiPreflightModule(Protocol):
    PROJECT: str

    def fetch_project(self, project: str) -> object: ...
    def published_files(self, document: object) -> list[object]: ...
    def published_versions(self, document: object) -> frozenset[str]: ...
    def check_headroom(
        self,
        published: list[object],
        *,
        project_limit: int = ...,
        min_headroom_bytes: int,
    ) -> _HeadroomVerdictLike: ...


def _load_script_module(path: Path, name: str) -> object:
    spec = importlib.util.spec_from_file_location(name, path)
    assert spec and spec.loader
    module = importlib.util.module_from_spec(spec)
    sys.modules[name] = module
    spec.loader.exec_module(module)
    return module


GATE = cast(
    _GateModule,
    _load_script_module(
        ROOT / ".github" / "scripts" / "release_full_ci_gate.py",
        "release_full_ci_gate",
    ),
)
PYPI_PREFLIGHT = cast(
    _PypiPreflightModule,
    _load_script_module(
        ROOT / ".github" / "scripts" / "pypi_preflight.py",
        "release_pypi_preflight",
    ),
)

REPO = "forge-ci/soldr"
NPM_PACKAGE = "@zackees/soldr"
CI_WORKFLOW = "ci.yml"
RELEASE_WORKFLOW = "auto-release.yml"
SHA = re.compile(r"[0-9a-f]{40}")
MIN_PYPI_HEADROOM_BYTES = 300 * 1000 * 1000

Runner = Callable[[Sequence[str]], subprocess.CompletedProcess[str]]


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


# soldr#4624: a full CI run with zero active progress past this inactivity
# ceiling is treated as dead (e.g. a stuck self-hosted job no runner will ever
# pick up), so `start` dispatches a fresh run instead of waiting forever.
# Actively `in_progress` jobs with zero failures are NOT declared dead purely
# from raw run creation age.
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
    superseded_issues: tuple[int, ...] = ()


def fetch_npm_versions(
    package: str = NPM_PACKAGE, *, http: HttpClient = HTTP
) -> frozenset[str]:
    """Return every version published on npm for ``package``."""
    encoded = urllib.parse.quote(package, safe="")
    url = f"https://registry.npmjs.org/{encoded}"
    payload = parse_json_body(http.fetch(url).body).value
    if not isinstance(payload, dict):
        raise ValueError(f"npm registry response for {package} is not an object")
    doc = cast(dict[str, object], payload)
    versions = doc.get("versions")
    if not isinstance(versions, dict):
        return frozenset()
    return frozenset(str(k) for k in cast(dict[str, object], versions))


@dataclass(frozen=True)
class PreflightProbes:
    """Injectable external registry probes for `plan_start` preflights."""

    fetch_pypi_project: Callable[[str], object] = PYPI_PREFLIGHT.fetch_project
    fetch_npm_versions: Callable[[str], frozenset[str]] = fetch_npm_versions


DEFAULT_PROBES = PreflightProbes()


def default_runner(argv: Sequence[str]) -> subprocess.CompletedProcess[str]:
    return run_captured(list(argv), capture_output=True, text=True, check=False)


def _transport_for(run: Runner) -> AsyncCommandTransport:
    return (
        default_async_transport
        if run is default_runner
        else async_transport_from_completed_process_runner(run)
    )


def _git_client(run: Runner) -> AsyncGitClient:
    return AsyncGitClient(
        ROOT,
        AsyncGitOptions(locks=OptionalLocks.GIT_DEFAULT),
        transport=_transport_for(run),
    )


def _git_remote_client(run: Runner) -> AsyncGitRemoteClient:
    return AsyncGitRemoteClient(
        ROOT,
        AsyncGitOptions(locks=OptionalLocks.GIT_DEFAULT),
        transport=_transport_for(run),
    )


def _gh_read_client(run: Runner) -> AsyncGitHubReadClient:
    return AsyncGitHubReadClient(
        AsyncGhOptions(repo=RepoSlug.parse(REPO)),
        transport=_transport_for(run),
    )


def _gh_mutation_client(run: Runner) -> AsyncGitHubMutationClient:
    return AsyncGitHubMutationClient(
        AsyncGhOptions(repo=RepoSlug.parse(REPO)),
        transport=_transport_for(run),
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


async def validate_sha_async(sha: str, run: Runner) -> None:
    if not SHA.fullmatch(sha):
        raise ReleaseError("candidate SHA must be a full 40-character lowercase commit")
    try:
        is_anc = await _git_client(run).is_ancestor(
            Revision(sha), Revision("origin/main")
        )
    except AsyncGitError as exc:
        raise ReleaseError(str(exc)) from exc
    if not is_anc:
        raise ReleaseError(f"{sha} is not reachable from origin/main (fetch first?)")


def validate_sha(sha: str, run: Runner) -> None:
    asyncio.run(validate_sha_async(sha, run))


async def version_at_async(sha: str, run: Runner) -> str:
    try:
        raw = await _git_client(run).show_text(Revision(sha), RepoRelPath("Cargo.toml"))
    except AsyncGitError as exc:
        raise ReleaseError(str(exc)) from exc
    if raw is None:
        raise ReleaseError(f"failed to read Cargo.toml at {sha}")
    manifest = cast(dict[str, object], tomllib.loads(raw))
    workspace = manifest.get("workspace")
    package = (
        cast(dict[str, object], workspace).get("package")
        if isinstance(workspace, dict)
        else None
    )
    version = (
        cast(dict[str, object], package).get("version")
        if isinstance(package, dict)
        else None
    )
    if not isinstance(version, str):
        raise ReleaseError(
            "Cargo.toml at the candidate has no [workspace.package].version"
        )
    return version


def version_at(sha: str, run: Runner) -> str:
    return asyncio.run(version_at_async(sha, run))


async def tagged_sha_async(tag: str, run: Runner) -> str | None:
    """The commit `tag` points at on origin, or None when it does not exist."""
    try:
        oid = await _git_remote_client(run).ls_remote_tag(
            RemoteName("origin"), TagName(tag)
        )
    except (AsyncGitError, ValueError) as exc:
        raise ReleaseError(str(exc)) from exc
    return oid.value if oid is not None else None


def tagged_sha(tag: str, run: Runner) -> str | None:
    return asyncio.run(tagged_sha_async(tag, run))


# stringly: edge
def _map_run_status(status: ApiRunStatus) -> RunStatus:
    return parse_run_status(status.value)


# stringly: edge
def _map_run_conclusion(conclusion: ApiRunConclusion) -> RunConclusion:
    return parse_run_conclusion(conclusion.value)


async def ci_full_runs_async(sha: str, run: Runner) -> list[CiRun]:
    """`CI full <sha>` workflow_dispatch runs of ci.yml, newest first."""
    try:
        summaries = await _gh_read_client(run).list_workflow_runs(
            WorkflowFile(CI_WORKFLOW),
            event=WorkflowEventFilter.WORKFLOW_DISPATCH,
            limit=50,
        )
    except AsyncGitHubError as exc:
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


def ci_full_runs(sha: str, run: Runner) -> list[CiRun]:
    return asyncio.run(ci_full_runs_async(sha, run))


async def ci_run_proves_async(ci: CiRun, run: Runner) -> bool:
    """Same acceptance as auto-release's release_full_ci_gate.py: a green run,
    or one held back only by non-gating jobs (the ci-pre Cache janitor)."""
    if ci.status is RunStatus.COMPLETED and ci.conclusion is RunConclusion.SUCCESS:
        return True
    if ci.conclusion not in (RunConclusion.EMPTY, RunConclusion.CANCELLED):
        return False
    try:
        jobs = await _gh_read_client(run).view_run_jobs(RunId(ci.run_id))
    except AsyncGitHubError as exc:
        raise ReleaseError(str(exc)) from exc
    return GATE.jobs_prove_full_ci([_job_to_gate_wire(job) for job in jobs])


def ci_run_proves(ci: CiRun, run: Runner) -> bool:
    return asyncio.run(ci_run_proves_async(ci, run))


def _parse_iso_utc(raw: str | None) -> datetime | None:
    if not raw:
        return None
    try:
        parsed = datetime.fromisoformat(raw.replace("Z", "+00:00"))
    except ValueError:
        return None
    if parsed.tzinfo is None:
        return parsed.replace(tzinfo=timezone.utc)
    return parsed


async def _run_jobs_async(ci: CiRun, run: Runner) -> tuple[JobRecord, ...]:
    try:
        return await _gh_read_client(run).view_run_jobs(RunId(ci.run_id))
    except AsyncGitHubError as exc:
        raise ReleaseError(str(exc)) from exc


async def ci_run_is_dead_async(ci: CiRun, run: Runner, now: datetime) -> bool:
    """A non-completed run that can never prove the SHA (soldr#4624).

    Declared dead when:
    - any job has already failed (`failure`, `timed_out`, `startup_failure`), OR
    - no job is actively `in_progress` (within `STALE_RUN_AGE_SECS` of its
      start) and the latest observed activity (`completed_at`, `started_at`, or
      `created_at`) is older than `STALE_RUN_AGE_SECS`.

    A `CI full` run older than 6h whose jobs are actively `in_progress` with
    zero failures is NOT falsely declared dead.
    """
    jobs = await _run_jobs_async(ci, run)
    if any(
        _map_run_conclusion(job.conclusion) in _FAILED_JOB_CONCLUSIONS for job in jobs
    ):
        return True

    active_in_progress = False
    latest_activity = _parse_iso_utc(ci.created_at)
    for job in jobs:
        job_started = _parse_iso_utc(job.started_at)
        job_completed = _parse_iso_utc(job.completed_at)
        for stamp in (job_started, job_completed):
            if stamp is not None and (
                latest_activity is None or stamp > latest_activity
            ):
                latest_activity = stamp
        if _map_run_status(job.status) is RunStatus.IN_PROGRESS:
            if (
                job_started is None
                or (now - job_started).total_seconds() <= STALE_RUN_AGE_SECS
            ):
                active_in_progress = True

    if active_in_progress:
        return False
    if latest_activity is not None:
        return (now - latest_activity).total_seconds() > STALE_RUN_AGE_SECS
    return False


def ci_run_is_dead(ci: CiRun, run: Runner, now: datetime) -> bool:
    return asyncio.run(ci_run_is_dead_async(ci, run, now))


async def check_main_ci_green_async(run: Runner) -> None:
    """Refuse when the latest completed push run of `ci.yml` on `main` is red."""
    try:
        push_runs = await _gh_read_client(run).list_workflow_runs(
            WorkflowFile(CI_WORKFLOW),
            event=WorkflowEventFilter.PUSH,
            limit=10,
        )
    except AsyncGitHubError as exc:
        raise ReleaseError(f"cannot check main CI health: {exc}") from exc
    for item in push_runs:
        if _map_run_status(item.status) is not RunStatus.COMPLETED:
            continue
        conclusion = _map_run_conclusion(item.conclusion)
        if conclusion is RunConclusion.SUCCESS:
            return
        raise ReleaseError(
            f"latest completed main push CI run {item.run_id} concluded "
            f"{conclusion.value!r}; fix main first (Stop-the-Line) or pass "
            "--allow-red-main"
        )


def check_main_ci_green(run: Runner) -> None:
    asyncio.run(check_main_ci_green_async(run))


def check_registry_preflights(
    version: str,
    *,
    tag_absent: bool,
    probes: PreflightProbes,
) -> None:
    """Verify PyPI storage headroom (>= 300 MB) and PyPI/npm version collision."""
    try:
        pypi_doc = probes.fetch_pypi_project(PYPI_PREFLIGHT.PROJECT)
        published = PYPI_PREFLIGHT.published_files(pypi_doc)
    except (OSError, ValueError, KeyError, json.JSONDecodeError) as exc:
        raise ReleaseError(
            f"cannot verify PyPI storage headroom ({exc}); pass --skip-preflight to bypass"
        ) from exc

    headroom = PYPI_PREFLIGHT.check_headroom(
        published,
        min_headroom_bytes=MIN_PYPI_HEADROOM_BYTES,
    )
    if headroom.failures:
        raise ReleaseError("; ".join(headroom.failures))

    if not tag_absent:
        return

    pypi_versions = PYPI_PREFLIGHT.published_versions(pypi_doc)
    if version in pypi_versions:
        raise ReleaseError(
            f"version {version} is already published on PyPI while tag v{version} "
            "is absent; bump the version for a new release"
        )

    try:
        npm_versions = probes.fetch_npm_versions(NPM_PACKAGE)
    except (OSError, ValueError, KeyError, json.JSONDecodeError) as exc:
        raise ReleaseError(
            f"cannot check npm version collision for {NPM_PACKAGE} ({exc}); "
            "pass --skip-preflight to bypass"
        ) from exc
    if version in npm_versions:
        raise ReleaseError(
            f"version {version} is already published on npm ({NPM_PACKAGE}) while "
            f"tag v{version} is absent; bump the version for a new release"
        )


async def find_competing_attempts_async(
    version: str, sha: str, run: Runner
) -> tuple[IssueSummary, ...]:
    """Open `release attempt v<version> @ <other_sha>` issues for another SHA."""
    prefix = f"release attempt v{version} @ "
    own_title = attempt_title(version, sha)
    gh_read = _gh_read_client(run)
    seen: dict[int, IssueSummary] = {}
    try:
        for item in await gh_read.list_issues(state=IssueStateFilter.OPEN, limit=100):
            if item.title.startswith(prefix) and item.title != own_title:
                seen[item.number] = item
        for item in await gh_read.list_issues(
            state=IssueStateFilter.OPEN,
            limit=None,
            search=f'"{prefix.strip()}" in:title',
        ):
            if item.title.startswith(prefix) and item.title != own_title:
                seen[item.number] = item
    except AsyncGitHubError as exc:
        raise ReleaseError(str(exc)) from exc
    return tuple(seen[num] for num in sorted(seen))


def find_competing_attempts(
    version: str, sha: str, run: Runner
) -> tuple[IssueSummary, ...]:
    return asyncio.run(find_competing_attempts_async(version, sha, run))


async def close_superseded_attempts_async(
    issue_numbers: Sequence[int], version: str, sha: str, run: Runner
) -> None:
    """Close superseded open `release attempt` issues for `version`."""
    if not issue_numbers:
        return
    gh_mut = _gh_mutation_client(run)
    comment = f"Superseded by release attempt `v{version} @ {sha[:12]}` (`{sha}`)."
    try:
        for number in issue_numbers:
            await gh_mut.close_issue(IssueNumber(number), comment=comment)
    except (AsyncGitHubError, ValueError) as exc:
        raise ReleaseError(str(exc)) from exc


def close_superseded_attempts(
    issue_numbers: Sequence[int], version: str, sha: str, run: Runner
) -> None:
    asyncio.run(close_superseded_attempts_async(issue_numbers, version, sha, run))


async def _preflight_competing_issues_async(
    version: str,
    sha: str,
    run: Runner,
    *,
    tag_absent: bool,
    allow_red_main: bool,
    supersede: bool,
    probes: PreflightProbes | None,
) -> tuple[int, ...]:
    if not allow_red_main:
        await check_main_ci_green_async(run)
    check_registry_preflights(
        version,
        tag_absent=tag_absent,
        probes=probes or DEFAULT_PROBES,
    )
    competing = await find_competing_attempts_async(version, sha, run)
    if not competing:
        return ()
    if not supersede:
        listed = ", ".join(f"#{item.number} ({item.title})" for item in competing)
        raise ReleaseError(
            f"competing open release attempt issue(s) exist for v{version}: "
            f"{listed}; close them or pass --supersede"
        )
    return tuple(item.number for item in competing)


async def _find_proving_or_running_ci_async(
    sha: str,
    version: str,
    run: Runner,
    now: datetime,
    superseded_issues: tuple[int, ...],
) -> Plan:
    runs = await ci_full_runs_async(sha, run)
    for candidate_run in runs:
        if await ci_run_proves_async(candidate_run, run):
            return Plan(
                version,
                PlanAction.DISPATCH_RELEASE,
                str(candidate_run.run_id),
                superseded_issues=superseded_issues,
            )
    for candidate_run in runs:
        if candidate_run.status is not RunStatus.COMPLETED and not (
            await ci_run_is_dead_async(candidate_run, run, now)
        ):
            return Plan(
                version,
                PlanAction.WAIT_FOR_CI,
                str(candidate_run.run_id),
                superseded_issues=superseded_issues,
            )
    return Plan(
        version,
        PlanAction.DISPATCH_CI,
        "",
        superseded_issues=superseded_issues,
    )


async def plan_start_async(
    sha: str,
    run: Runner,
    now: datetime | None = None,
    *,
    allow_red_main: bool = False,
    skip_preflight: bool = False,
    supersede: bool = False,
    probes: PreflightProbes | None = None,
) -> Plan:
    await validate_sha_async(sha, run)
    version = await version_at_async(sha, run)
    tag = f"v{version}"
    existing = await tagged_sha_async(tag, run)
    if existing is not None and existing != sha:
        raise ReleaseError(
            f"{tag} already tags {existing}, not {sha}; a released version is never "
            "moved -- bump the version for a new candidate"
        )
    superseded_issues = (
        ()
        if skip_preflight
        else await _preflight_competing_issues_async(
            version,
            sha,
            run,
            tag_absent=(existing is None),
            allow_red_main=allow_red_main,
            supersede=supersede,
            probes=probes,
        )
    )
    return await _find_proving_or_running_ci_async(
        sha,
        version,
        run,
        now or datetime.now(timezone.utc),
        superseded_issues,
    )


def plan_start(
    sha: str,
    run: Runner,
    now: datetime | None = None,
    *,
    allow_red_main: bool = False,
    skip_preflight: bool = False,
    supersede: bool = False,
    probes: PreflightProbes | None = None,
) -> Plan:
    return asyncio.run(
        plan_start_async(
            sha,
            run,
            now=now,
            allow_red_main=allow_red_main,
            skip_preflight=skip_preflight,
            supersede=supersede,
            probes=probes,
        )
    )


async def execute_async(
    plan: Plan,
    sha: str,
    run: Runner,
    *,
    macos_arm64_runner: str = "",
    promote_run_id: str = "",
) -> str:
    gh_mut = _gh_mutation_client(run)
    try:
        if plan.action is PlanAction.DISPATCH_RELEASE:
            dispatch_inputs: list[WorkflowInput] = [
                WorkflowInput("candidate_sha", CommitId(sha).value),
                WorkflowInput("full_ci_run_id", plan.detail),
            ]
            if macos_arm64_runner.strip():
                dispatch_inputs.append(
                    WorkflowInput("macos_arm64_runner", macos_arm64_runner.strip())
                )
            if promote_run_id.strip():
                dispatch_inputs.append(
                    WorkflowInput("promote_run_id", promote_run_id.strip())
                )
            await gh_mut.dispatch_workflow(
                WorkflowFile(RELEASE_WORKFLOW),
                GitRef("main"),
                inputs=tuple(dispatch_inputs),
            )
            return (
                f"dispatched {RELEASE_WORKFLOW} for v{plan.version} "
                f"with full CI run {plan.detail}"
            )
        if plan.action is PlanAction.WAIT_FOR_CI:
            return (
                f"full CI run {plan.detail} for {sha} is still running; "
                "run `start` again once it succeeds"
            )
        await gh_mut.dispatch_workflow(
            WorkflowFile(CI_WORKFLOW),
            GitRef("main"),
            inputs=(WorkflowInput("candidate_sha", CommitId(sha).value),),
        )
    except (AsyncGitHubError, ValueError) as exc:
        raise ReleaseError(str(exc)) from exc
    return f"dispatched full CI for v{plan.version} at {sha}; run `start` again once it succeeds"


def execute(
    plan: Plan,
    sha: str,
    run: Runner,
    *,
    macos_arm64_runner: str = "",
    promote_run_id: str = "",
) -> str:
    return asyncio.run(
        execute_async(
            plan,
            sha,
            run,
            macos_arm64_runner=macos_arm64_runner,
            promote_run_id=promote_run_id,
        )
    )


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


async def find_or_open_attempt_async(version: str, sha: str, run: Runner) -> int:
    """The open attempt issue for (version, SHA), opened when there is none."""
    title = attempt_title(version, sha)
    gh_read = _gh_read_client(run)
    # soldr#5397: query recent open issues directly before falling back to
    # GitHub Search (`--search`), whose indexing lag can miss a freshly opened
    # attempt and otherwise create duplicates.
    try:
        for item in await gh_read.list_issues(state=IssueStateFilter.OPEN, limit=100):
            if item.title == title:
                return item.number
        for item in await gh_read.list_issues(
            state=IssueStateFilter.OPEN, limit=None, search=f'"{title}" in:title'
        ):
            if item.title == title:
                return item.number
        created = await _gh_mutation_client(run).create_issue(
            title=title,
            body=attempt_directive(version, sha, release_targets()),
        )
    except AsyncGitHubError as exc:
        raise ReleaseError(str(exc)) from exc
    return created.value


def find_or_open_attempt(version: str, sha: str, run: Runner) -> int:
    return asyncio.run(find_or_open_attempt_async(version, sha, run))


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
    contract = cast(
        dict[str, object],
        json.loads(
            (ROOT / "ci" / "canonical-targets.json").read_text(encoding="utf-8")
        ),
    )
    raw_targets = contract.get("targets")
    if not isinstance(raw_targets, list):
        return []
    targets: list[str] = []
    for raw_entry in cast(list[object], raw_targets):
        if not isinstance(raw_entry, dict):
            continue
        entry = cast(dict[str, object], raw_entry)
        release_block = entry.get("release")
        status_val = (
            cast(dict[str, object], release_block).get("status")
            if isinstance(release_block, dict)
            else None
        )
        triple = entry.get("triple")
        if (
            isinstance(triple, str)
            and parse_release_target_status(status_val) is ReleaseTargetStatus.INCLUDED
        ):
            targets.append(triple)
    return targets


async def record_transition_async(issue: int, message: str, run: Runner) -> None:
    stamp = datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    try:
        await _gh_mutation_client(run).comment_issue(
            IssueNumber(issue), f"`{stamp}` {message}"
        )
    except (AsyncGitHubError, ValueError) as exc:
        raise ReleaseError(str(exc)) from exc


def record_transition(issue: int, message: str, run: Runner) -> None:
    asyncio.run(record_transition_async(issue, message, run))


# stringly: edge
def _format_ci_run(ci: CiRun) -> str:
    return f"full CI run {ci.run_id}: {ci.status.value} {ci.conclusion.value}".rstrip()


async def status_async(sha: str, run: Runner) -> str:
    await validate_sha_async(sha, run)
    version = await version_at_async(sha, run)
    tag = f"v{version}"
    existing = await tagged_sha_async(tag, run)
    runs = await ci_full_runs_async(sha, run)
    lines = [f"candidate {sha} -> {tag}"]
    lines.append(f"tag: {'absent' if existing is None else existing}")
    if not runs:
        lines.append("full CI: none dispatched")
    for ci in runs:
        lines.append(_format_ci_run(ci))
    return "\n".join(lines)


def status(sha: str, run: Runner) -> str:
    return asyncio.run(status_async(sha, run))


class _ReleaseCliCommand(Enum):
    STATUS = "status"
    START = "start"


# stringly: edge
def _parse_cli_command(raw: str) -> _ReleaseCliCommand:
    for member in _ReleaseCliCommand:
        if member.value == raw:
            return member
    raise ValueError(f"unknown release command: {raw!r}")


class _CliArgs(NamedTuple):
    command: _ReleaseCliCommand
    sha: str
    allow_red_main: bool
    skip_preflight: bool
    supersede: bool
    macos_arm64_runner: str
    promote_run_id: str


def parse_cli_args(parser: argparse.ArgumentParser, argv: list[str] | None) -> _CliArgs:
    raw = parser.parse_args(argv)
    return _CliArgs(
        command=_parse_cli_command(raw.command),
        sha=raw.sha,
        allow_red_main=raw.allow_red_main,
        skip_preflight=raw.skip_preflight,
        supersede=raw.supersede,
        macos_arm64_runner=raw.macos_arm64_runner,
        promote_run_id=raw.promote_run_id,
    )


async def _main_async(
    argv: list[str] | None = None,
    run: Runner = default_runner,
    *,
    probes: PreflightProbes | None = None,
) -> int:
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument("command", choices=["status", "start"])
    parser.add_argument("--sha", required=True)
    parser.add_argument(
        "--allow-red-main",
        action="store_true",
        help="Allow dispatching even if the latest completed main push CI run is red",
    )
    parser.add_argument(
        "--skip-preflight",
        action="store_true",
        help="Bypass fast preflight checks (main CI, PyPI headroom, registry collisions, competing attempts)",
    )
    parser.add_argument(
        "--supersede",
        action="store_true",
        help="Close competing open `release attempt v<version> @ <other_sha>` issues for this version",
    )
    parser.add_argument(
        "--macos-arm64-runner",
        default="",
        help="Override auto-release.yml macos_arm64_runner input (e.g. macos-15-large)",
    )
    parser.add_argument(
        "--promote-run-id",
        default="",
        help="Pass promote_run_id=<id> to auto-release.yml to promote verified artifacts without rebuilding",
    )
    args = parse_cli_args(parser, argv)
    command = args.command
    sha = args.sha
    allow_red_main = args.allow_red_main
    skip_preflight = args.skip_preflight
    supersede = args.supersede
    macos_arm64_runner = args.macos_arm64_runner
    promote_run_id = args.promote_run_id
    try:
        if command is _ReleaseCliCommand.STATUS:
            print(await status_async(sha, run))
        else:
            plan = await plan_start_async(
                sha,
                run,
                allow_red_main=allow_red_main,
                skip_preflight=skip_preflight,
                supersede=supersede,
                probes=probes,
            )
            if plan.superseded_issues:
                await close_superseded_attempts_async(
                    plan.superseded_issues, plan.version, sha, run
                )
            issue = await find_or_open_attempt_async(plan.version, sha, run)
            message = await execute_async(
                plan,
                sha,
                run,
                macos_arm64_runner=macos_arm64_runner,
                promote_run_id=promote_run_id,
            )
            await record_transition_async(issue, message, run)
            print(f"{message} (attempt #{issue})")
    except ReleaseError as error:
        print(f"release: refused: {error}", file=sys.stderr)
        return 1
    return 0


def main(
    argv: list[str] | None = None,
    run: Runner = default_runner,
    *,
    probes: PreflightProbes | None = None,
) -> int:
    return asyncio.run(_main_async(argv, run=run, probes=probes))


if __name__ == "__main__":
    sys.exit(main())
