#!/usr/bin/env python3
"""Typed decision planner for `cache-budget.yml` and `ci-pre.yml` (soldr#5391, #5404).

Evaluates GitHub event metadata once in stdlib-only Python and emits flat
boolean outputs so workflow jobs consume single-decision `if:` gates with
zero duplicated fork/event expressions and zero `cache-janitor` races:

- Merge-queue pushes (`gh-readonly-queue/**`) never enter the janitor group.
- Open PRs and `ci.yml` runs never enter the `cache-janitor` concurrency group
  (`ci.yml` passes `run-janitor: false`; `cache-budget.yml` owns sweeps).
- `workflow_dispatch` on `cache-budget.yml` runs `queue-cache-sweep` as the
  sole `cache-janitor` holder while still running `ci-pre` with
  `run-janitor: false` for the budget verdict — never racing two sweeps.

Usage:
    python3 .github/scripts/cache_budget_plan.py --surface cache-budget
    python3 .github/scripts/cache_budget_plan.py --surface ci-pre
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import argparse
import dataclasses
import json
import re
import sys
from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import NamedTuple, NoReturn, Protocol, TypeAlias, cast

JsonScalar: TypeAlias = None | bool | int | float | str
JsonValue: TypeAlias = JsonScalar | list["JsonValue"] | dict[str, "JsonValue"]

STDLIB_PYTHON_FLOOR = (3, 10)
if sys.version_info < STDLIB_PYTHON_FLOOR:  # pragma: no cover - old runner image
    sys.exit(
        f"cache_budget_plan.py needs Python >= "
        f"{'.'.join(map(str, STDLIB_PYTHON_FLOOR))}, got {sys.version.split()[0]}"
    )

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "src"))
import soldr._env as _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position


def _assert_never(value: NoReturn) -> NoReturn:
    raise AssertionError(f"unexpected value: {value!r}")


class Surface(Enum):
    CACHE_BUDGET = "cache-budget"
    CI_PRE = "ci-pre"


class EventKind(Enum):
    PULL_REQUEST = "pull_request"
    PULL_REQUEST_TARGET = "pull_request_target"
    PUSH = "push"
    MERGE_GROUP = "merge_group"
    WORKFLOW_RUN = "workflow_run"
    SCHEDULE = "schedule"
    WORKFLOW_DISPATCH = "workflow_dispatch"
    OTHER = "other"


class PullRequestAction(Enum):
    CLOSED = "closed"
    OTHER = "other"


class WorkflowRunConclusion(Enum):
    SUCCESS = "success"
    FAILURE = "failure"
    CANCELLED = "cancelled"
    TIMED_OUT = "timed_out"
    SKIPPED = "skipped"
    OTHER = "other"


# stringly: edge
def parse_surface(raw: str) -> Surface:
    cleaned = raw.strip().lower()
    for member in Surface:
        if member.value == cleaned:
            return member
    raise ValueError(f"unknown cache budget surface: {raw!r}")


# stringly: edge
def parse_event_kind(raw: str) -> EventKind:
    cleaned = raw.strip().lower()
    for member in EventKind:
        if member is not EventKind.OTHER and member.value == cleaned:
            return member
    return EventKind.OTHER


# stringly: edge
def parse_pr_action(raw: str) -> PullRequestAction:
    return (
        PullRequestAction.CLOSED
        if raw.strip().lower() == PullRequestAction.CLOSED.value
        else PullRequestAction.OTHER
    )


# stringly: edge
def parse_workflow_run_conclusion(raw: str) -> WorkflowRunConclusion:
    cleaned = raw.strip().lower()
    for member in WorkflowRunConclusion:
        if member is not WorkflowRunConclusion.OTHER and member.value == cleaned:
            return member
    return WorkflowRunConclusion.OTHER


# stringly: edge
def _bool_wire(value: bool) -> str:
    return "true" if value else "false"


# stringly: edge
def _parse_bool(raw: str, *, default: bool = False) -> bool:
    cleaned = raw.strip().lower()
    if not cleaned:
        return default
    return cleaned == "true"


def _json_get(obj: object, key: str) -> object:
    if not isinstance(obj, dict):
        return None
    return cast(dict[str, object], obj).get(key)


DEFAULT_BRANCH = "main"
_PR_MERGE_REF_RE = re.compile(r"^refs/pull/[1-9][0-9]*/merge$")


@dataclass(frozen=True)
class EventContext:
    """Normalized event inputs parsed from the GitHub webhook payload + env."""

    event_kind: EventKind
    ref: str
    pr_action: PullRequestAction
    workflow_run_event: EventKind
    is_fork_pr: bool
    workflow_run_conclusion: WorkflowRunConclusion = WorkflowRunConclusion.OTHER
    pr_number: int | None = None
    default_branch: str = DEFAULT_BRANCH


@dataclass(frozen=True)
class OutputEntry:
    key: str
    value: str


class _FrozenFlag(Protocol):
    frozen: bool


class _HasDataclassParams(Protocol):
    # The stdlib sets this on every dataclass; the type checker does not model it.
    __dataclass_params__: _FrozenFlag


def _is_frozen_dataclass_instance(obj: object) -> bool:
    if not dataclasses.is_dataclass(obj) or isinstance(obj, type):
        return False
    try:
        params = cast(_HasDataclassParams, type(obj)).__dataclass_params__
    except AttributeError:
        return False
    return bool(params.frozen)


def to_plan_json_value(value: object) -> JsonValue:
    """Recursively convert a frozen `@dataclass` plan into a JSON-safe value.

    Matches `ci_lint.workflow_dsl.to_plan_json_value` byte-for-byte while
    staying stdlib-only for zero-install `forge-quick` containers.
    """
    if value is None or isinstance(value, (bool, int, float, str)):
        return value
    if isinstance(value, Enum):
        return to_plan_json_value(value.value)
    if isinstance(value, (list, tuple)):
        seq = cast(Sequence[object], value)
        return [to_plan_json_value(item) for item in seq]
    if _is_frozen_dataclass_instance(value):
        # The instance's own attributes, in declaration order. Each value is
        # converted here, so a nested non-frozen dataclass is still rejected.
        return {key: to_plan_json_value(item) for key, item in vars(value).items()}
    raise TypeError(
        f"unsupported typed-plan value of type {type(value).__name__!r}; "
        "use frozen @dataclass, Enum, bool, int, float, str, None, list, or tuple"
    )


def serialize_typed_plan(plan: object) -> str:
    """Serialize a frozen `@dataclass` plan into compact single-line JSON."""
    if not _is_frozen_dataclass_instance(plan):
        raise TypeError(
            f"typed plan must be a @dataclass(frozen=True) instance, "
            f"got {type(plan).__name__!r}"
        )
    payload = to_plan_json_value(plan)
    encoded = json.dumps(payload, separators=(",", ":"), ensure_ascii=True)
    if "\n" in encoded or "\r" in encoded:  # pragma: no cover
        raise ValueError("serialized typed plan must be single-line JSON")
    return encoded


def write_typed_plan(
    plan: object, output_path: Path | str | None, *, key: str = "plan"
) -> str:
    """Serialize a frozen `@dataclass` plan and append `<key>=<json>` to `GITHUB_OUTPUT`."""
    encoded = serialize_typed_plan(plan)
    if output_path is not None:
        path = Path(output_path)
        path.parent.mkdir(parents=True, exist_ok=True)
        with path.open("a", encoding="utf-8") as handle:
            handle.write(f"{key}={encoded}\n")
    return encoded


@dataclass(frozen=True)
class CacheBudgetPlan:
    """Typed job decisions for `.github/workflows/cache-budget.yml`."""

    run_ci_pre: bool
    run_janitor: bool
    run_budget: bool
    run_queue_sweep: bool
    summary: str
    run_closed_pr_cleanup: bool = False
    closed_pr_ref: str = ""
    default_branch: str = DEFAULT_BRANCH

    def janitor_holders(self) -> int:
        return int(self.run_ci_pre and self.run_janitor) + int(self.run_queue_sweep)

    def to_plan_json(self) -> str:
        return serialize_typed_plan(self)

    def output_entries(self) -> tuple[OutputEntry, ...]:
        return (OutputEntry("plan", self.to_plan_json()),)


@dataclass(frozen=True)
class CiPrePlan:
    """Typed job decisions for `.github/workflows/ci-pre.yml`."""

    run_owner_attestation: bool
    run_cache_janitor: bool
    run_cache_budget: bool
    require_live_budget: bool
    summary: str

    def output_entries(self) -> tuple[OutputEntry, ...]:
        return (
            OutputEntry(
                "run_owner_attestation", _bool_wire(self.run_owner_attestation)
            ),
            OutputEntry("run_cache_janitor", _bool_wire(self.run_cache_janitor)),
            OutputEntry("run_cache_budget", _bool_wire(self.run_cache_budget)),
            OutputEntry("require_live_budget", _bool_wire(self.require_live_budget)),
            OutputEntry("reason", self.summary),
        )


def _resolve_closed_pr_ref(ctx: EventContext) -> str:
    if ctx.pr_number is not None and ctx.pr_number > 0:
        return f"refs/pull/{ctx.pr_number}/merge"
    cleaned_ref = ctx.ref.strip()
    if _PR_MERGE_REF_RE.fullmatch(cleaned_ref):
        return cleaned_ref
    return ""


def _resolve_default_branch(ctx: EventContext) -> str:
    return ctx.default_branch.strip() or DEFAULT_BRANCH


def _decide_workflow_run(ctx: EventContext) -> CacheBudgetPlan:
    default_branch = _resolve_default_branch(ctx)
    if ctx.workflow_run_conclusion is WorkflowRunConclusion.CANCELLED:
        return CacheBudgetPlan(
            run_ci_pre=False,
            run_janitor=False,
            run_budget=False,
            run_queue_sweep=False,
            summary="workflow-run-cancelled",
            default_branch=default_branch,
        )
    if ctx.workflow_run_event is EventKind.MERGE_GROUP:
        return CacheBudgetPlan(
            run_ci_pre=False,
            run_janitor=False,
            run_budget=False,
            run_queue_sweep=True,
            summary="workflow-run-merge-group",
            default_branch=default_branch,
        )
    return CacheBudgetPlan(
        run_ci_pre=True,
        run_janitor=True,
        run_budget=False,
        run_queue_sweep=False,
        summary="workflow-run-post-ci",
        default_branch=default_branch,
    )


def decide_cache_budget(ctx: EventContext) -> CacheBudgetPlan:
    """Decide which `cache-budget.yml` jobs run with at most one janitor holder."""
    default_branch = _resolve_default_branch(ctx)
    match ctx.event_kind:
        case EventKind.PULL_REQUEST:
            # GEN-043g (soldr#5798): route closed-pr-cleanup decisions and refs
            # through CacheBudgetPlan so downstream jobs carry zero raw
            # github.event.* / github.event_name bypasses.
            if ctx.pr_action is PullRequestAction.CLOSED:
                pr_ref = _resolve_closed_pr_ref(ctx)
                return CacheBudgetPlan(
                    run_ci_pre=False,
                    run_janitor=False,
                    run_budget=False,
                    run_queue_sweep=False,
                    summary="pull-request-closed",
                    run_closed_pr_cleanup=bool(pr_ref),
                    closed_pr_ref=pr_ref,
                    default_branch=default_branch,
                )
            return CacheBudgetPlan(
                run_ci_pre=False,
                run_janitor=False,
                run_budget=False,
                run_queue_sweep=False,
                summary="pull-request-non-closed",
                run_closed_pr_cleanup=False,
                closed_pr_ref="",
                default_branch=default_branch,
            )
        case EventKind.PUSH:
            # soldr#5628: cache-budget.yml no longer triggers on `push`
            # (eliminating feature-branch push churn). Open PRs run ci.yml ->
            # ci-pre, closed PRs run pull_request[closed], main runs ci.yml +
            # post-CI workflow_run, and merge-queue runs sweep via workflow_run.
            # Fail closed on any push event as defense-in-depth.
            return CacheBudgetPlan(
                run_ci_pre=False,
                run_janitor=False,
                run_budget=False,
                run_queue_sweep=False,
                summary="push-disabled",
                default_branch=default_branch,
            )
        case EventKind.WORKFLOW_RUN:
            return _decide_workflow_run(ctx)
        case EventKind.SCHEDULE:
            return CacheBudgetPlan(
                run_ci_pre=True,
                run_janitor=True,
                run_budget=True,
                run_queue_sweep=False,
                summary="schedule",
                default_branch=default_branch,
            )
        case EventKind.WORKFLOW_DISPATCH:
            # soldr#5391: exercise queue-cache-sweep without racing ci-pre's
            # cache-janitor on the shared `cache-janitor` concurrency group.
            return CacheBudgetPlan(
                run_ci_pre=True,
                run_janitor=False,
                run_budget=True,
                run_queue_sweep=True,
                summary="workflow-dispatch",
                default_branch=default_branch,
            )
        case EventKind.MERGE_GROUP | EventKind.PULL_REQUEST_TARGET | EventKind.OTHER:
            return CacheBudgetPlan(
                run_ci_pre=False,
                run_janitor=False,
                run_budget=False,
                run_queue_sweep=False,
                summary="unsupported-event",
                default_branch=default_branch,
            )
        case _:
            _assert_never(ctx.event_kind)


def decide_ci_pre(
    ctx: EventContext,
    *,
    check_owner_attestation: bool = False,
    run_janitor_input: bool = True,
) -> CiPrePlan:
    """Decide which `ci-pre.yml` jobs run for a caller invocation."""
    if check_owner_attestation:
        return CiPrePlan(
            run_owner_attestation=True,
            run_cache_janitor=False,
            run_cache_budget=False,
            require_live_budget=False,
            summary="owner-attestation-only",
        )
    run_janitor = (
        run_janitor_input
        and ctx.event_kind
        not in (
            EventKind.PULL_REQUEST,
            EventKind.PULL_REQUEST_TARGET,
            EventKind.MERGE_GROUP,
        )
        and not ctx.is_fork_pr
    )
    run_budget = ctx.event_kind is not EventKind.WORKFLOW_RUN
    require_live = run_budget and not ctx.is_fork_pr
    return CiPrePlan(
        run_owner_attestation=False,
        run_cache_janitor=run_janitor,
        run_cache_budget=run_budget,
        require_live_budget=require_live,
        summary="janitor-and-budget"
        if (run_janitor and run_budget)
        else ("janitor-only" if run_janitor else "budget-only"),
    )


def _fork_from_payload(payload: object, repository: str) -> bool:
    pr = _json_get(payload, "pull_request")
    head = _json_get(pr, "head")
    head_repo = _json_get(head, "repo")
    head_full = _json_get(head_repo, "full_name")
    if not isinstance(head_full, str) or not head_full.strip():
        return True
    repo = _json_get(payload, "repository")
    base_full = repository.strip() or _json_get(repo, "full_name")
    if not isinstance(base_full, str) or not base_full.strip():
        return True
    return head_full.strip().casefold() != base_full.strip().casefold()


def _pr_number_from_payload(payload: object) -> int | None:
    pr = _json_get(payload, "pull_request")
    raw_num = _json_get(pr, "number")
    if type(raw_num) is int and raw_num > 0:
        return raw_num
    return None


def _default_branch_from_payload(payload: object) -> str:
    repo = _json_get(payload, "repository")
    raw_branch = _json_get(repo, "default_branch")
    if isinstance(raw_branch, str) and raw_branch.strip():
        return raw_branch.strip()
    return DEFAULT_BRANCH


def event_context_from_env(env: Mapping[str, str]) -> EventContext:
    """Build an `EventContext` from GitHub Actions environment variables."""
    event_kind = parse_event_kind(env.get(EnvKey.GITHUB_EVENT_NAME.value, ""))
    ref = env.get(EnvKey.GITHUB_REF.value, "").strip()
    repository = env.get(EnvKey.GITHUB_REPOSITORY.value, "").strip()
    payload: object = {}
    event_path = env.get(EnvKey.GITHUB_EVENT_PATH.value, "").strip()
    if event_path:
        try:
            payload = json.loads(Path(event_path).read_text(encoding="utf-8"))
        except (OSError, ValueError):
            payload = {}
    raw_action = _json_get(payload, "action")
    pr_action = (
        parse_pr_action(raw_action)
        if isinstance(raw_action, str)
        else PullRequestAction.OTHER
    )
    wf_run = _json_get(payload, "workflow_run")
    raw_wf_event = _json_get(wf_run, "event")
    wf_event = (
        parse_event_kind(raw_wf_event)
        if isinstance(raw_wf_event, str)
        else EventKind.OTHER
    )
    raw_wf_conclusion = _json_get(wf_run, "conclusion")
    wf_conclusion = (
        parse_workflow_run_conclusion(raw_wf_conclusion)
        if isinstance(raw_wf_conclusion, str)
        else WorkflowRunConclusion.OTHER
    )
    if event_kind is EventKind.PULL_REQUEST_TARGET:
        is_fork = True
    elif event_kind is EventKind.PULL_REQUEST:
        is_fork = _fork_from_payload(payload, repository)
    else:
        is_fork = False
    return EventContext(
        event_kind=event_kind,
        ref=ref,
        pr_action=pr_action,
        workflow_run_event=wf_event,
        is_fork_pr=is_fork,
        workflow_run_conclusion=wf_conclusion,
        pr_number=_pr_number_from_payload(payload),
        default_branch=_default_branch_from_payload(payload),
    )


def _write_outputs(path: Path, entries: tuple[OutputEntry, ...]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("a", encoding="utf-8") as handle:
        for entry in entries:
            handle.write(f"{entry.key}={entry.value}\n")


class _CliArgs(NamedTuple):
    surface: str
    check_owner_attestation: str
    run_janitor: str
    github_output: str


def _parse_cli_args(
    parser: argparse.ArgumentParser, argv: list[str] | None
) -> _CliArgs:
    raw = parser.parse_args(argv)
    if (
        not isinstance(raw.surface, str)
        or not isinstance(raw.check_owner_attestation, str)
        or not isinstance(raw.run_janitor, str)
        or not isinstance(raw.github_output, str)
    ):
        raise ValueError("Invalid parsed command-line arguments")
    return _CliArgs(
        surface=raw.surface,
        check_owner_attestation=raw.check_owner_attestation,
        run_janitor=raw.run_janitor,
        github_output=raw.github_output,
    )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--surface",
        default="cache-budget",
        choices=("cache-budget", "ci-pre"),
        help="which workflow's decision table to evaluate",
    )
    parser.add_argument(
        "--check-owner-attestation",
        default="false",
        help="ci-pre only: whether owner-attestation mode was requested",
    )
    parser.add_argument(
        "--run-janitor",
        default="true",
        help="ci-pre only: whether the caller opted into running cache-janitor",
    )
    parser.add_argument(
        "--github-output",
        default="",
        help="path to GITHUB_OUTPUT (defaults to env GITHUB_OUTPUT)",
    )
    args = _parse_cli_args(parser, argv)

    env = _env.snapshot()
    ctx = event_context_from_env(env)
    output_path = (
        args.github_output.strip() or env.get(EnvKey.GITHUB_OUTPUT.value, "").strip()
    )
    surface = parse_surface(args.surface)
    match surface:
        case Surface.CACHE_BUDGET:
            plan = decide_cache_budget(ctx)
            encoded = write_typed_plan(plan, Path(output_path) if output_path else None)
            print(f"cache_budget_plan ({args.surface}): plan={encoded}")
        case Surface.CI_PRE:
            entries = decide_ci_pre(
                ctx,
                check_owner_attestation=_parse_bool(args.check_owner_attestation),
                run_janitor_input=_parse_bool(args.run_janitor, default=True),
            ).output_entries()
            if output_path:
                _write_outputs(Path(output_path), entries)
            summary = ", ".join(f"{e.key}={e.value}" for e in entries)
            print(f"cache_budget_plan ({args.surface}): {summary}")
        case _:
            _assert_never(surface)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
