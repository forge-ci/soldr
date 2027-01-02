#!/usr/bin/env python3
"""Require the selected CI tier on one candidate before a PR may merge."""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import argparse
import hashlib
import json
import re
import sys
import time
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import NamedTuple, NewType, Protocol, TypedDict, cast

STDLIB_PYTHON_FLOOR = (3, 10)
if sys.version_info < STDLIB_PYTHON_FLOOR:  # pragma: no cover - old runner image
    sys.exit(
        f"ci_summary.py needs Python >= "
        f"{'.'.join(map(str, STDLIB_PYTHON_FLOOR))}, got {sys.version.split()[0]}"
    )

# Resolve the adapter and sibling policy modules from the same reviewed checkout
# (explicit sys.path entries also work under `python -I` isolated mode, #5713).
_SCRIPTS_DIR = Path(__file__).resolve().parent
for _path in (Path(__file__).resolve().parents[2] / "src", _SCRIPTS_DIR):
    if str(_path) not in sys.path:
        sys.path.insert(0, str(_path))

import ci_failure_reasons  # noqa: E402  # pylint: disable=wrong-import-position
import ci_full_coverage  # noqa: E402  # pylint: disable=wrong-import-position
import ci_mode  # noqa: E402  # pylint: disable=wrong-import-position
import ci_plan  # noqa: E402  # pylint: disable=wrong-import-position
import ci_summary_diagnostics  # noqa: E402  # pylint: disable=wrong-import-position
from network_client import (  # noqa: E402  # pylint: disable=wrong-import-position
    HttpClient,
    HttpHeaders,
    HttpMethod,
    HttpRequest,
    RetryPolicy,
    parse_json_body,
)

import soldr._env as _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position

SCHEMA = "fleet-ci-summary/v1"
HTTP = HttpClient()

# Shared wall-clock budget for forge-quick runners (soldr#4545, forge-ci/ci.yml#724):
# keep the entire summary job comfortably inside the quick fleet's 120 s watchdog
# with headroom for checkout, step summary emission, and best-effort artifact purge.
SUMMARY_DEADLINE_SECONDS = 90.0
CLEANUP_HEADROOM_SECONDS = 10.0
HTTP_TIMEOUT_SECONDS = 15.0
REPLACEMENT_LOOKUP_TIMEOUT_SECONDS = 5.0
SETTLE_MAX_ATTEMPTS = 8
SETTLE_SLEEP_SECONDS = 10.0
_active_deadline: float | None = None


class ListAttemptJobs(Protocol):
    """`list_run_attempt_jobs`."""

    def __call__(
        self,
        repository: str,
        run_id: str,
        attempt: str,
        token: str,
        /,
        *,
        runtime: SummaryRuntime,
    ) -> list[object]: ...


class ForceCancel(Protocol):
    """`force_cancel_run`."""

    def __call__(
        self, repository: str, run_id: str, token: str, /, *, runtime: SummaryRuntime
    ) -> None: ...


class ConcludeCancelled(Protocol):
    """`conclude_cancelled_attempt`."""

    def __call__(
        self, *, deadline: float | None = None, runtime: SummaryRuntime
    ) -> int: ...


class LookupReplacement(Protocol):
    """`lookup_replacement_run`."""

    def __call__(
        self,
        repository: str,
        run_id: str,
        token: str,
        *,
        event_name: str = "",
        head_sha: str = "",
        deadline: float | None = None,
        runtime: SummaryRuntime,
    ) -> str: ...


def _runtime(runtime: SummaryRuntime | None) -> SummaryRuntime:
    return SummaryRuntime() if runtime is None else runtime


def _remaining_seconds(
    deadline: float | None, *, runtime: SummaryRuntime | None = None
) -> float | None:
    effective = _active_deadline if deadline is None else deadline
    if effective is None:
        return None
    return max(0.0, effective - _runtime(runtime).monotonic())


def _request_timeout(
    deadline: float | None = None,
    *,
    default: float = HTTP_TIMEOUT_SECONDS,
    runtime: SummaryRuntime | None = None,
) -> float:
    remaining = _remaining_seconds(deadline, runtime=runtime)
    if remaining is None:
        return default
    if remaining <= 0.5:
        raise TimeoutError("CI summary shared wall-clock deadline exhausted")
    return min(default, remaining)


_GitHubEvent = ci_mode._GitHubEvent  # pyright: ignore[reportPrivateUsage]
_AuthorPermission = ci_mode._AuthorPermission  # pyright: ignore[reportPrivateUsage]
_WRITER_PERMISSIONS = ci_mode._WRITER_PERMISSIONS  # pyright: ignore[reportPrivateUsage]
_SUPPORTED_EVENTS = frozenset(
    {
        _GitHubEvent.PULL_REQUEST,
        _GitHubEvent.PUSH,
        _GitHubEvent.WORKFLOW_DISPATCH,
        _GitHubEvent.MERGE_GROUP,
        _GitHubEvent.SCHEDULE,
    }
)
parse_github_event = ci_mode.parse_github_event
parse_author_permission = ci_mode.parse_author_permission


class _JobStatus(Enum):
    COMPLETED = "completed"
    OTHER = "other"


class _JobConclusion(Enum):
    SUCCESS = "success"
    SKIPPED = "skipped"
    CANCELLED = "cancelled"
    OTHER = "other"


# stringly: edge
def parse_job_status(raw: object) -> _JobStatus:
    return _JobStatus.COMPLETED if raw == "completed" else _JobStatus.OTHER


# stringly: edge
def parse_job_conclusion(raw: object) -> _JobConclusion:
    if raw == "success":
        return _JobConclusion.SUCCESS
    if raw == "skipped":
        return _JobConclusion.SKIPPED
    if raw == "cancelled":
        return _JobConclusion.CANCELLED
    return _JobConclusion.OTHER


class _JsonMap(dict[str, object]):
    """Internal typed JSON object map at the wire boundary (PY-002)."""


@dataclass(frozen=True)
class JsonDocument:
    """A parsed JSON object whose schema the consumers validate field by field."""

    fields: object

    def as_map(self) -> _JsonMap:
        if isinstance(self.fields, Mapping):
            return _JsonMap(cast(Mapping[str, object], self.fields))
        return _JsonMap()

    def get(self, key: str, default: object = None) -> object:
        if isinstance(self.fields, Mapping):
            return cast(Mapping[str, object], self.fields).get(key, default)
        return default


def _as_json_doc(raw: object) -> JsonDocument:
    if not isinstance(raw, Mapping):
        raise ValueError(f"expected JSON object, got {type(raw).__name__}")
    return JsonDocument(_JsonMap(cast(Mapping[str, object], raw)))


@dataclass(frozen=True)
class SummaryEnv:
    """All environment inputs parsed once at the CLI boundary."""

    needs_raw: str
    mode_input: str
    docs_only: bool
    event_name: str
    event_path: str
    author_permission: str
    expected_sha: str
    selected_sha: str
    trusted: bool
    skip_lint: bool
    attempt_cancelled: bool
    repository: str
    run_id: str
    run_attempt: str
    server_url: str
    github_ref: str
    token: str
    step_summary_path: str

    def secrets(self) -> tuple[str, ...]:
        return (self.token,) if self.token else ()


def read_summary_env() -> SummaryEnv:
    """Parse every summary environment variable once at entry."""
    return SummaryEnv(
        needs_raw=_env.require(EnvKey.CI_NEEDS_JSON),
        mode_input=_env.get(EnvKey.CI_MODE, ""),
        docs_only=_env.flag(EnvKey.DOCS_ONLY),
        event_name=_env.get(EnvKey.GITHUB_EVENT_NAME, ""),
        event_path=_env.get(EnvKey.GITHUB_EVENT_PATH, ""),
        author_permission=_env.get(EnvKey.AUTHOR_PERMISSION, "unknown"),
        expected_sha=_env.get(EnvKey.EXPECTED_SHA, ""),
        selected_sha=_env.get(EnvKey.SELECTED_SHA, ""),
        trusted=_env.flag(EnvKey.CI_TRUSTED),
        skip_lint=_env.flag(EnvKey.CI_SKIP_LINT),
        attempt_cancelled=_env.flag(EnvKey.CI_ATTEMPT_CANCELLED),
        repository=_env.get(EnvKey.GITHUB_REPOSITORY, ""),
        run_id=_env.get(EnvKey.GITHUB_RUN_ID, ""),
        run_attempt=_env.get(EnvKey.GITHUB_RUN_ATTEMPT, ""),
        server_url=_env.get(EnvKey.GITHUB_SERVER_URL, "https://github.com"),
        github_ref=_env.get(EnvKey.GITHUB_REF, ""),
        token=_env.get(EnvKey.GITHUB_TOKEN, ""),
        step_summary_path=_env.get(EnvKey.GITHUB_STEP_SUMMARY, ""),
    )


class ExpectedBuildResult(Enum):
    """Expected conclusion for `build-linux-x64` under the active CI plan."""

    SUCCESS = "success"
    SKIPPED = "skipped"


_HOST_JOB_SERIAL = "build-linux-x64"
_HOST_JOB_MQ = "build-linux-x64-mq"
_PYTHON_JOB = "python-tests"


# stringly: edge
def _parse_ci_mode_output_bool(needs: JsonDocument, key: str, *, default: bool) -> bool:
    selector = needs.get("ci-mode")
    if not isinstance(selector, Mapping):
        return default
    outputs = cast(Mapping[str, object], selector).get("outputs")
    if not isinstance(outputs, Mapping):
        return default
    outputs_map = cast(Mapping[str, object], outputs)
    raw = outputs_map.get(key)
    if isinstance(raw, str):
        cleaned = raw.strip().lower()
        if cleaned == "true":
            return True
        # Python runs from the typed plan. A stale flat false must not hide a skip.
        if cleaned == "false" and key != "skip_python_tests":
            return False
    plan_raw = outputs_map.get("plan")
    if isinstance(plan_raw, str) and plan_raw.strip():
        try:
            plan_obj: object = json.loads(plan_raw)
        except ValueError:
            plan_obj = None
        if isinstance(plan_obj, Mapping):
            plan_val = cast(Mapping[str, object], plan_obj).get(key)
            if isinstance(plan_val, bool):
                return plan_val
    return default


def parse_ci_mode_output_bool(needs: JsonDocument, key: str, *, default: bool) -> bool:
    """Read a boolean `ci-mode` output from flat key or typed `outputs.plan` JSON."""
    return _parse_ci_mode_output_bool(needs, key, default=default)


def _parse_run_build_linux_x64(needs: JsonDocument) -> bool:
    """Read ci-mode's `run_build_linux_x64` output from `needs`; fail closed."""
    return _parse_ci_mode_output_bool(needs, "run_build_linux_x64", default=True)


def _parse_owner_unattested(needs: JsonDocument) -> bool:
    return _parse_ci_mode_output_bool(needs, "owner_unattested", default=False)


def _parse_raw_docs_only(needs: JsonDocument, *, fallback: bool) -> bool:
    return _parse_ci_mode_output_bool(needs, "docs_only", default=fallback)


def _parse_draft_skip(needs: JsonDocument) -> bool:
    return _parse_ci_mode_output_bool(needs, "draft_skip", default=False)


# stringly: edge
def _expected_build_wire(value: ExpectedBuildResult) -> str:
    return value.value


# stringly: edge
def _expected_from_plan(
    plan_expected: ci_plan.ExpectedJobResult,
) -> ExpectedBuildResult:
    if plan_expected is ci_plan.ExpectedJobResult.SKIPPED:
        return ExpectedBuildResult.SKIPPED
    return ExpectedBuildResult.SUCCESS


# stringly: edge
def _unexpected_skipped_job_failures(
    needs: JsonDocument, *, skipped_jobs: frozenset[str]
) -> list[str]:
    failures: list[str] = []
    for job_name in sorted(skipped_jobs):
        entry = needs.get(job_name)
        if not isinstance(entry, Mapping):
            continue
        state = cast(Mapping[str, object], entry).get("result")
        if state not in ("skipped", "success"):
            failures.append(f"{job_name}: {state or 'missing'}")
    return failures


def expected_build_linux_x64(
    *,
    mode: str,
    event_name: str,
    docs_only: bool,
    run_build_linux_x64: bool = True,
) -> ExpectedBuildResult:
    """Return whether `build-linux-x64` is expected to succeed or be skipped."""
    try:
        parsed_mode = ci_plan.parse_ci_mode(mode)
    except ValueError:
        return ExpectedBuildResult.SUCCESS
    parsed_event = ci_plan.parse_ci_event(event_name)
    plan_expected = ci_plan.expected_build_linux_x64_result(
        mode=parsed_mode,
        event=parsed_event,
        effective_docs_only=docs_only,
        run_build_linux_x64=run_build_linux_x64,
    )
    return _expected_from_plan(plan_expected)


class _BannedPrLabel(Enum):
    CI_FULL = "ci-full"


@dataclass(frozen=True)
class _AliasPair:
    """One legacy-label alias mapping pair."""

    legacy: str
    target: str


@dataclass(frozen=True)
class _ResolvedAliases:
    """Typed container of label alias mappings."""

    pairs: tuple[_AliasPair, ...] = ()


@dataclass(frozen=True)
class _PrLabelsMeta:
    """PR label names and optional PR number extracted from an event payload."""

    labels: tuple[str, ...]
    pr_number: int | None


@dataclass(frozen=True)
class _SanitizedPrSelection:
    """PR event copy and label aliases with banned `ci-full` labels removed."""

    event: _JsonMap
    aliases: ci_mode.LabelAliases


# stringly: edge
def _is_banned_label_name(name: str) -> bool:
    return name.strip().casefold() == _BannedPrLabel.CI_FULL.value


def parse_label_name(item: object) -> str:
    """Parse one PR label name from either a string or a GitHub label dict."""
    if isinstance(item, str):
        return item.strip()
    if isinstance(item, Mapping):
        raw = cast(Mapping[str, object], item).get("name")
        if isinstance(raw, str):
            return raw.strip()
    return ""


def _alias_pairs_from_input(
    label_aliases: ci_mode.LabelAliases | Mapping[str, str] | _ResolvedAliases | None,
) -> tuple[_AliasPair, ...]:
    if label_aliases is None:
        return ()
    if isinstance(label_aliases, _ResolvedAliases):
        return label_aliases.pairs
    if isinstance(label_aliases, Mapping):
        return tuple(_AliasPair(legacy=k, target=v) for k, v in label_aliases.items())
    return tuple(
        _AliasPair(legacy=entry.legacy, target=entry.target)
        for entry in label_aliases.entries
    )


def _resolve_banned_alias(name: str, entries: tuple[_AliasPair, ...]) -> bool:
    folded = name.casefold()
    for pair in entries:
        if pair.legacy.casefold() == folded and _is_banned_label_name(pair.target):
            return True
    return False


def banned_pr_label_failures(
    labels: Sequence[object] | None,
    *,
    pr_number: int | None = None,
    label_aliases: ci_mode.LabelAliases
    | Mapping[str, str]
    | _ResolvedAliases
    | None = None,
) -> list[str]:
    """Fail closed on PRs carrying `ci-full` (case-insensitive) or any alias to it (#5827)."""
    if not labels:
        return []
    alias_pairs = _alias_pairs_from_input(label_aliases)
    pr_suffix = f" on PR #{pr_number}" if pr_number is not None else ""
    failures: list[str] = []
    seen: set[str] = set()
    for item in labels:
        name = parse_label_name(item)
        if not name:
            continue
        direct_ban = _is_banned_label_name(name)
        alias_ban = (not direct_ban) and _resolve_banned_alias(name, alias_pairs)
        if not (direct_ban or alias_ban):
            continue
        key = name.casefold()
        if key in seen:
            continue
        seen.add(key)
        label_desc = f"{name!r} (alias for 'ci-full')" if alias_ban else f"{name!r}"
        failures.append(
            f"banned PR label {label_desc}{pr_suffix}: `ci-full` is retired/banned "
            "on pull requests; remove the label and use local proofing (`./push`), "
            "deterministic path-scoped lanes, or `target-replay.yml` / release "
            "`workflow_dispatch`"
        )
    return failures


def parse_pr_labels_meta(event: object) -> _PrLabelsMeta:
    """Parse PR labels and PR number from a GitHub webhook/API payload at the edge."""
    if not isinstance(event, Mapping):
        return _PrLabelsMeta(labels=(), pr_number=None)
    event_map = cast(Mapping[str, object], event)
    raw_num = event_map.get("number")
    pr_number = (
        raw_num if isinstance(raw_num, int) and not isinstance(raw_num, bool) else None
    )
    pr = event_map.get("pull_request")
    if not isinstance(pr, Mapping):
        return _PrLabelsMeta(labels=(), pr_number=pr_number)
    pr_map = cast(Mapping[str, object], pr)
    if pr_number is None:
        nested_num = pr_map.get("number")
        if isinstance(nested_num, int) and not isinstance(nested_num, bool):
            pr_number = nested_num
    raw_labels = pr_map.get("labels")
    parsed_labels: list[str] = []
    if isinstance(raw_labels, list):
        for item in cast(list[object], raw_labels):
            name = parse_label_name(item)
            if name:
                parsed_labels.append(name)
    return _PrLabelsMeta(labels=tuple(parsed_labels), pr_number=pr_number)


def parse_sanitized_pr_selection(
    event: object,
    aliases: ci_mode.LabelAliases | Mapping[str, str] | _ResolvedAliases,
) -> _SanitizedPrSelection:
    """Strip banned `ci-full` labels/aliases before calling `ci_mode.select_mode`."""
    alias_pairs = _alias_pairs_from_input(aliases)
    safe_alias_entries = tuple(
        ci_mode.LabelAlias(pair.legacy, pair.target)
        for pair in alias_pairs
        if not _is_banned_label_name(pair.target)
    )
    safe_aliases = ci_mode.LabelAliases(safe_alias_entries)
    event_copy = (
        _JsonMap(cast(Mapping[str, object], event))
        if isinstance(event, Mapping)
        else _JsonMap()
    )
    pr = event_copy.get("pull_request")
    if isinstance(pr, Mapping):
        pr_copy = _JsonMap(cast(Mapping[str, object], pr))
        raw_labels = pr_copy.get("labels")
        if isinstance(raw_labels, list):
            kept: list[object] = []
            for item in cast(list[object], raw_labels):
                name = parse_label_name(item)
                if name and (
                    _is_banned_label_name(name)
                    or _resolve_banned_alias(name, alias_pairs)
                ):
                    continue
                kept.append(item)
            pr_copy["labels"] = kept
        event_copy["pull_request"] = pr_copy
    return _SanitizedPrSelection(event=event_copy, aliases=safe_aliases)


class PlannedLaneFlagsJson(TypedDict):
    """Typed JSON serialization of `PlannedLaneFlags`."""

    skip_python_job: bool
    run_e2e_bootstrap: bool
    run_linux_gnu_e2e: bool
    run_linux_musl_e2e: bool
    run_windows_msvc_e2e: bool
    run_windows_gnu_e2e: bool
    run_macos_e2e: bool
    run_wheel_cross: bool
    run_pep517_smoke: bool
    run_smoke_gates: bool


@dataclass(frozen=True)
class PlannedLaneFlags:
    """Optional per-family planned-lane booleans from `ci-mode.outputs.plan` (#5827)."""

    skip_python_job: bool = False
    run_e2e_bootstrap: bool = False
    run_linux_gnu_e2e: bool = False
    run_linux_musl_e2e: bool = False
    run_windows_msvc_e2e: bool = False
    run_windows_gnu_e2e: bool = False
    run_macos_e2e: bool = False
    run_wheel_cross: bool = False
    run_pep517_smoke: bool = False
    run_smoke_gates: bool = False

    def any_active(self) -> bool:
        return (
            self.run_e2e_bootstrap
            or self.run_linux_gnu_e2e
            or self.run_linux_musl_e2e
            or self.run_windows_msvc_e2e
            or self.run_windows_gnu_e2e
            or self.run_macos_e2e
            or self.run_wheel_cross
            or self.run_pep517_smoke
            or self.run_smoke_gates
        )

    def to_json_obj(self) -> PlannedLaneFlagsJson:
        payload: PlannedLaneFlagsJson = {
            "skip_python_job": self.skip_python_job,
            "run_e2e_bootstrap": self.run_e2e_bootstrap,
            "run_linux_gnu_e2e": self.run_linux_gnu_e2e,
            "run_linux_musl_e2e": self.run_linux_musl_e2e,
            "run_windows_msvc_e2e": self.run_windows_msvc_e2e,
            "run_windows_gnu_e2e": self.run_windows_gnu_e2e,
            "run_macos_e2e": self.run_macos_e2e,
            "run_wheel_cross": self.run_wheel_cross,
            "run_pep517_smoke": self.run_pep517_smoke,
            "run_smoke_gates": self.run_smoke_gates,
        }
        return payload


def parse_planned_lanes(needs: JsonDocument) -> PlannedLaneFlags:
    """Read optional per-family lane booleans from `outputs.plan` (default False for base.sha compat)."""
    return PlannedLaneFlags(
        skip_python_job=parse_ci_mode_output_bool(
            needs, "skip_python_job", default=False
        ),
        run_e2e_bootstrap=parse_ci_mode_output_bool(
            needs, "run_e2e_bootstrap", default=False
        ),
        run_linux_gnu_e2e=parse_ci_mode_output_bool(
            needs, "run_linux_gnu_e2e", default=False
        ),
        run_linux_musl_e2e=parse_ci_mode_output_bool(
            needs, "run_linux_musl_e2e", default=False
        ),
        run_windows_msvc_e2e=parse_ci_mode_output_bool(
            needs, "run_windows_msvc_e2e", default=False
        ),
        run_windows_gnu_e2e=parse_ci_mode_output_bool(
            needs, "run_windows_gnu_e2e", default=False
        ),
        run_macos_e2e=parse_ci_mode_output_bool(needs, "run_macos_e2e", default=False),
        run_wheel_cross=parse_ci_mode_output_bool(
            needs, "run_wheel_cross", default=False
        ),
        run_pep517_smoke=parse_ci_mode_output_bool(
            needs, "run_pep517_smoke", default=False
        ),
        run_smoke_gates=parse_ci_mode_output_bool(
            needs, "run_smoke_gates", default=False
        ),
    )


@dataclass(frozen=True)
class SelectionInputs:
    """The resolved mode and identity supplied by the workflow."""

    mode_raw: str
    docs_only: bool
    event_name: str
    author_permission: str
    expected_sha: str
    selected_sha: str
    trusted: bool
    skip_lint: bool
    run_build_linux_x64: bool
    owner_unattested: bool = False
    raw_docs_only: bool | None = None
    draft_skip: bool = False
    planned_lanes: PlannedLaneFlags = PlannedLaneFlags()


def _parse_mode(mode: ci_mode.CiMode | str) -> ci_mode.CiMode:
    return ci_mode.parse_ci_mode(mode)


def build_required_job_plan(
    adapter: JsonDocument,
    full: JsonDocument,
    *,
    mode: ci_mode.CiMode | str,
    docs_only: bool,
    skip_lint: bool = False,
    run_build_linux_x64: bool = True,
    event_name: str = "",
    owner_unattested: bool = False,
    raw_docs_only: bool | None = None,
    draft_skip: bool = False,
    planned_lanes: PlannedLaneFlags | None = None,
) -> ci_plan.RequiredJobPlan:
    """Build the ONE unified `RequiredJobPlan` shared by validation and reporting (#5447)."""
    contract = ci_plan.parse_adapter_contract(adapter.fields)
    mode_str = mode.value if isinstance(mode, Enum) else str(mode)
    parsed_mode = ci_plan.parse_ci_mode(mode_str)
    parsed_event = ci_plan.parse_ci_event(event_name)
    full_required: frozenset[str] = frozenset()
    if parsed_mode is ci_plan.CiModeKind.FULL and not ci_plan.is_routine_ci(
        parsed_event
    ):
        prelim = ci_plan.compute_required_job_plan(
            adapter=contract,
            full_required_jobs=frozenset(),
            mode=parsed_mode,
            event=parsed_event,
            docs_only=docs_only,
            skip_lint=skip_lint,
            run_build_linux_x64=run_build_linux_x64,
            owner_unattested=owner_unattested,
            raw_docs_only=raw_docs_only,
        )
        full_required = frozenset(
            ci_full_coverage.required_jobs(
                ci_full_coverage.JsonDocument(full.as_map()),
                skip_lint=prelim.skip_lint,
            )
        )
    lanes = planned_lanes or PlannedLaneFlags()
    return ci_plan.compute_required_job_plan(
        adapter=contract,
        full_required_jobs=full_required,
        mode=parsed_mode,
        event=parsed_event,
        docs_only=docs_only,
        skip_lint=skip_lint,
        run_build_linux_x64=run_build_linux_x64,
        owner_unattested=owner_unattested,
        raw_docs_only=raw_docs_only,
        draft_skip=draft_skip,
        **lanes.to_json_obj(),
    )


def required_jobs(
    adapter: JsonDocument,
    full: JsonDocument,
    mode: ci_mode.CiMode | str,
    docs_only: bool,
    skip_lint: bool = False,
    skip_build_linux_x64: bool = False,
    *,
    event_name: str = "",
) -> set[str]:
    """Return the required job set from the unified `ci_plan.py` obligation planner."""
    plan = build_required_job_plan(
        adapter,
        full,
        mode=mode,
        docs_only=docs_only,
        skip_lint=skip_lint,
        run_build_linux_x64=not skip_build_linux_x64,
        event_name=event_name,
    )
    return set(plan.required_jobs)


def _event_mode_policy_failures(
    parsed_event: _GitHubEvent,
    parsed_permission: _AuthorPermission,
    parsed_mode: ci_mode.CiMode | None,
    *,
    trusted: bool,
    skip_lint: bool = False,
    verified_main: bool = False,
) -> list[str]:
    ci_mode_enum = ci_mode.CiMode
    failures: list[str] = []
    if parsed_event not in _SUPPORTED_EVENTS:
        failures.append("missing or unsupported event")
    if (
        parsed_event is _GitHubEvent.PULL_REQUEST
        and parsed_permission not in _WRITER_PERMISSIONS
        and parsed_mode is not ci_mode_enum.FULL
    ):
        failures.append("external or unresolved author requires full CI")
    if (
        parsed_event is _GitHubEvent.WORKFLOW_DISPATCH
        and parsed_mode is not ci_mode_enum.FULL
    ):
        failures.append("candidate dispatch requires full CI")
    if parsed_event is _GitHubEvent.SCHEDULE and parsed_mode is not ci_mode_enum.FULL:
        failures.append("nightly schedule requires full CI")
    if parsed_event is _GitHubEvent.PUSH and parsed_mode is not ci_mode_enum.TEST:
        # Main pushes retain the TEST policy tier without product builds.
        failures.append("push to main requires the test tier")
    if parsed_event is _GitHubEvent.MERGE_GROUP and parsed_mode not in (
        ci_mode_enum.MINIMAL,
        ci_mode_enum.FULL,
    ):
        failures.append("merge queue requires minimal or full CI")
    trusted_queue = (
        parsed_event is _GitHubEvent.MERGE_GROUP and parsed_mode is ci_mode_enum.MINIMAL
    )
    trusted_pr = (
        parsed_event is _GitHubEvent.PULL_REQUEST
        and parsed_mode in (ci_mode_enum.MINIMAL, ci_mode_enum.TEST)
        and parsed_permission in _WRITER_PERMISSIONS
    )
    main_reuse = (
        parsed_event is _GitHubEvent.PUSH
        and parsed_mode is ci_mode_enum.TEST
        and verified_main
        and skip_lint
        and not trusted
    )
    if (trusted or skip_lint) and not (trusted_pr or trusted_queue or main_reuse):
        failures.append(
            "attested skip is limited to a writer's PR (minimal or test) or merge queue"
        )
    return failures


def evaluate_summary_plan(
    full: JsonDocument,
    needs: JsonDocument,
    plan: ci_plan.RequiredJobPlan,
    *,
    mode: ci_mode.CiMode | str,
    event_name: str,
    author_permission: str,
    expected_sha: str,
    selected_sha: str,
    trusted: bool = False,
    skip_lint: bool | None = None,
) -> list[str]:
    """Evaluate one pre-computed `RequiredJobPlan` against `needs` and policy."""
    ci_mode_enum = ci_mode.CiMode
    try:
        parsed_mode = _parse_mode(mode)
    except ValueError:
        parsed_mode = None
    requested_skip_lint = plan.skip_lint if skip_lint is None else skip_lint
    failures = _event_mode_policy_failures(
        parse_github_event(event_name),
        parse_author_permission(author_permission),
        parsed_mode,
        trusted=trusted,
        skip_lint=requested_skip_lint,
        verified_main=plan.skip_lint
        and parse_ci_mode_output_bool(needs, "run_signed_reused_lint", default=False),
    )
    # An attestation-only Python job can report success without running pytest.
    if (
        plan.event in (ci_plan.CiEventKind.MERGE_GROUP, ci_plan.CiEventKind.PUSH)
        and parse_ci_mode_output_bool(needs, "skip_python_tests", default=False)
        and _PYTHON_JOB in plan.required_jobs
    ):
        failures.append(
            "merge queue requires Python proof before skipping tests (skip_python_tests=true)"
        )
    failures += ci_full_coverage.coverage_failures(
        ci_full_coverage.JsonDocument(
            {
                "schema_version": 1,
                "required_jobs": plan.sorted_required_jobs(),
                "targets": [],
            }
        ),
        ci_full_coverage.JsonDocument(needs.as_map()),
        expected_sha=expected_sha,
        selected_sha=selected_sha,
    )
    if ci_plan.is_routine_ci(plan.event):
        skipped = plan.intentionally_skipped_jobs
        if not plan.draft_skip:
            skipped = skipped.intersection({_HOST_JOB_SERIAL, _HOST_JOB_MQ})
        failures += _unexpected_skipped_job_failures(needs, skipped_jobs=skipped)
    failures += [div.detail for div in plan.divergences]
    if (
        parsed_mode is ci_mode_enum.FULL
        and not plan.draft_skip
        and not ci_plan.is_routine_ci(plan.event)
    ):
        failures += ci_full_coverage.coverage_failures(
            ci_full_coverage.JsonDocument(full.as_map()),
            ci_full_coverage.JsonDocument(needs.as_map()),
            expected_sha=expected_sha,
            selected_sha=selected_sha,
            skip_lint=plan.skip_lint,
        )
    return sorted(set(failures))


def summary_failures(
    adapter: JsonDocument,
    full: JsonDocument,
    needs: JsonDocument,
    *,
    mode: ci_mode.CiMode | str,
    docs_only: bool,
    event_name: str,
    author_permission: str,
    expected_sha: str,
    selected_sha: str,
    trusted: bool = False,
    skip_lint: bool = False,
    run_build_linux_x64: bool = True,
    owner_unattested: bool = False,
    draft_skip: bool = False,
    planned_lanes: PlannedLaneFlags | None = None,
) -> list[str]:
    plan = build_required_job_plan(
        adapter,
        full,
        mode=mode,
        docs_only=docs_only,
        skip_lint=skip_lint,
        run_build_linux_x64=run_build_linux_x64,
        event_name=event_name,
        owner_unattested=owner_unattested,
        draft_skip=draft_skip,
        planned_lanes=planned_lanes,
    )
    return evaluate_summary_plan(
        full,
        needs,
        plan,
        mode=mode,
        event_name=event_name,
        author_permission=author_permission,
        expected_sha=expected_sha,
        selected_sha=selected_sha,
        trusted=trusted,
        skip_lint=skip_lint,
    )


_AUDIT_EXEMPT_PREFIXES = ("CI summary", "Cancel run (", "End-of-queue cache janitor")
_AUDIT_UNORDERED_PREFIXES = ("CI Pre",)
_AUDIT_OK_CONCLUSIONS = frozenset({_JobConclusion.SUCCESS, _JobConclusion.SKIPPED})
_AUDIT_SUPERSEDABLE_CONCLUSIONS = {
    "CI Pre / Cache janitor": _JobConclusion.CANCELLED,
}
_AUDIT_SUPERSEDABLE_NAMES = frozenset(_AUDIT_SUPERSEDABLE_CONCLUSIONS)


_NIGHTLY_PROBE_PREFIX = "reld live fetch ("


def parse_job_name(raw_job: object) -> str:
    """Parse a job display name from a raw GitHub Actions job object at the edge."""
    if not isinstance(raw_job, Mapping):
        return ""
    name = cast(Mapping[str, object], raw_job).get("name")
    return name if isinstance(name, str) else ""


def starved_nightly_probe(job: object, event_name: str) -> bool:
    """Only an explicitly unassigned, unexecuted nightly live-fetch probe is infrastructure."""
    name = parse_job_name(job)
    return (
        parse_github_event(event_name) is _GitHubEvent.SCHEDULE
        and name.startswith(_NIGHTLY_PROBE_PREFIX)
        and ci_summary_diagnostics.is_runner_capacity_cancelled(
            job, require_all_fields=True
        )
    )


_MQ_REF_EVICTION_MARKERS: tuple[str, ...] = (
    "upload-pack: not our ref",
    "merge-queue ref evicted",
)


def is_merge_group_ref_eviction(event_name: str, text: str) -> bool:
    """Return True when a merge_group failure text indicates GitHub evicted the queue ref (#5669)."""
    if parse_github_event(event_name) is not _GitHubEvent.MERGE_GROUP:
        return False
    lowered = text.lower()
    return any(marker in lowered for marker in _MQ_REF_EVICTION_MARKERS)


def merge_group_ref_eviction_jobs(
    event_name: str, reason_pairs: Sequence[ci_summary_diagnostics.ReasonPair]
) -> list[str]:
    """Return job names whose failure explanation indicates a merge_group ref eviction."""
    if parse_github_event(event_name) is not _GitHubEvent.MERGE_GROUP:
        return []
    evicted: list[str] = []
    for pair in reason_pairs:
        if is_merge_group_ref_eviction(event_name, pair.detail):
            evicted.append(pair.job)
    return evicted


def run_attempt_failures(jobs: Sequence[object]) -> list[str]:
    """Fail on any job of this run attempt that did not succeed (obs gate_jobs)."""
    if not jobs:
        return ["run attempt job list is empty"]
    failures: list[str] = []
    for raw_job in jobs:
        if not isinstance(raw_job, Mapping):
            continue
        job = cast(Mapping[str, object], raw_job)
        name = str(job.get("name", ""))
        if name.startswith(_AUDIT_EXEMPT_PREFIXES):
            continue
        if parse_job_status(job.get("status")) is not _JobStatus.COMPLETED:
            if name.startswith(_AUDIT_UNORDERED_PREFIXES):
                continue
            failures.append(f"job {name!r} has not completed ({job.get('status')})")
        else:
            conclusion = parse_job_conclusion(job.get("conclusion"))
            if conclusion not in _AUDIT_OK_CONCLUSIONS and (
                _AUDIT_SUPERSEDABLE_CONCLUSIONS.get(name) is not conclusion
            ):
                failures.append(f"job {name!r} concluded {job.get('conclusion')}")
    return failures


_AUDIT_FAILED = re.compile(
    r"^job '(.+)' concluded (?:failure|timed_out|startup_failure|action_required)$"
)


@dataclass(frozen=True)
class ExplainedAudit:
    """Audit lines enriched with bounded failure explanations."""

    lines: list[str]
    reasons: tuple[ci_summary_diagnostics.ReasonPair, ...]


@dataclass(frozen=True)
class LivePrLookup:
    """Fresh pull-request payload and author permission fetched at summary time."""

    event: JsonDocument | None
    permission: str | None


@dataclass(frozen=True)
class EvaluationResult:
    """Outcome of evaluating the unified plan and settled attempt jobs."""

    plan: ci_plan.RequiredJobPlan | None
    failures: list[str]
    infrastructure_jobs: list[str]
    diagnostics: list[ci_summary_diagnostics.RequiredJobDiagnostic]
    reason_pairs: tuple[ci_summary_diagnostics.ReasonPair, ...]
    first_cause: ci_summary_diagnostics.FailedJobRecord | None
    cancelled_siblings: tuple[str, ...]
    cancellation_note: str
    runner_capacity_cancellations: tuple[
        ci_summary_diagnostics.RunnerCapacityCancellation, ...
    ] = ()
    policy_failures: tuple[str, ...] = ()


def _explain_audit_detailed(
    audit: list[str],
    jobs: Sequence[object],
    *,
    deadline: float | None = None,
    repository: str | None = None,
    token: str | None = None,
    run_id: str = "",
    attempt: str = "",
    server_url: str = "https://github.com",
    write_summary: bool = True,
    runtime: SummaryRuntime | None = None,
) -> ExplainedAudit:
    """Append each failed job's cause (ci_failure_reasons.py) to its audit line."""
    failed = {m.group(1) for line in audit if (m := _AUDIT_FAILED.match(line))}
    if not failed:
        return ExplainedAudit(lines=audit, reasons=())
    rt = _runtime(runtime)
    repo_val = (
        _env.get(EnvKey.GITHUB_REPOSITORY, "") if repository is None else repository
    )
    tok_val = _env.get(EnvKey.GITHUB_TOKEN, "") if token is None else token
    eff_deadline = _active_deadline if deadline is None else deadline
    try:
        explain_fn = ci_failure_reasons.explain
        try:
            explanations = explain_fn(
                jobs,
                repo_val,
                tok_val,
                failed=failed,
                fetch=rt.fetch_log,
                deadline=eff_deadline,
                cleanup_headroom=CLEANUP_HEADROOM_SECONDS,
                run_id=run_id,
                attempt=attempt,
                server_url=server_url,
                clock=rt.monotonic,
            )
        except TypeError:
            explanations = explain_fn(jobs, repo_val, tok_val, failed=failed)
    except Exception as error:  # never let diagnosis change the verdict
        safe_err = ci_summary_diagnostics.sanitize_diagnostic_text(
            str(error), secrets=(tok_val,) if tok_val else ()
        )
        print(f"::warning::CI summary: could not explain failed jobs: {safe_err}")
        return ExplainedAudit(lines=audit, reasons=())
    reason_lookup = {item.job: item.detail for item in explanations}
    pairs = tuple(
        ci_summary_diagnostics.ReasonPair(job=item.job, detail=item.detail)
        for item in explanations
    )
    if write_summary:
        write_step_summary(reason_lookup)
    explained: list[str] = []
    for line in audit:
        m = _AUDIT_FAILED.match(line)
        reason = reason_lookup.get(m.group(1)) if m else None
        explained.append(f"{line} -- {reason}" if reason else line)
    return ExplainedAudit(lines=explained, reasons=pairs)


def explain_audit_failures(
    audit: list[str],
    jobs: Sequence[object],
    *,
    deadline: float | None = None,
    runtime: SummaryRuntime | None = None,
) -> list[str]:
    """Append each failed job's cause to its audit line and write step summary."""
    return _explain_audit_detailed(
        audit, jobs, deadline=deadline, write_summary=True, runtime=runtime
    ).lines


def write_step_summary(reasons: Mapping[str, str]) -> None:
    path = _env.get(EnvKey.GITHUB_STEP_SUMMARY)
    if not path or not reasons:
        return
    rows = "".join(
        f"| {name} | {reason.replace('|', '/')} |\n" for name, reason in reasons.items()
    )
    with open(path, "a", encoding="utf-8") as handle:
        handle.write(f"## Why CI failed\n\n| Job | Cause |\n| --- | --- |\n{rows}\n")


def append_step_summary_markdown(path: str, content: str) -> None:
    if not path or not content:
        return
    with open(path, "a", encoding="utf-8") as handle:
        handle.write(content)


def _github_headers(token: str) -> HttpHeaders:
    return HttpHeaders(
        {
            "Accept": "application/vnd.github+json",
            "Authorization": f"Bearer {token}",
            "X-GitHub-Api-Version": "2022-11-28",
        }
    )


def _read_github(
    url: str, token: str, timeout: float, *, http: HttpClient = HTTP
) -> object:
    request = HttpRequest(url, headers=_github_headers(token))
    response = http.fetch(request, policy=RetryPolicy.within(timeout))
    return parse_json_body(response.body).value


def list_run_attempt_jobs(
    repository: str,
    run_id: str,
    attempt: str,
    token: str,
    *,
    http: HttpClient = HTTP,
    runtime: SummaryRuntime | None = None,
) -> list[object]:
    """Every job of one run attempt, following pagination."""
    jobs: list[object] = []
    page = 1
    while True:
        timeout = _request_timeout(runtime=runtime)
        url = (
            f"https://api.github.com/repos/{repository}/actions/runs/{run_id}"
            f"/attempts/{attempt}/jobs?per_page=100&page={page}"
        )
        raw_body = _read_github(url, token, timeout, http=http)
        body = (
            _JsonMap(cast(Mapping[str, object], raw_body))
            if isinstance(raw_body, Mapping)
            else _JsonMap()
        )
        raw_jobs = body.get("jobs")
        batch = cast(list[object], raw_jobs) if isinstance(raw_jobs, list) else []
        raw_total = body.get("total_count", 0)
        total_count = (
            raw_total
            if isinstance(raw_total, int) and not isinstance(raw_total, bool)
            else 0
        )
        jobs += batch
        if not batch or (len(batch) < 100 and len(jobs) >= total_count):
            return jobs
        page += 1


def lookup_replacement_run(
    repository: str,
    run_id: str,
    token: str,
    *,
    event_name: str = "",
    head_sha: str = "",
    deadline: float | None = None,
    runtime: SummaryRuntime | None = None,
) -> str:
    """Best-effort lookup of a newer replacement workflow run for true supersession."""
    if not repository or not run_id or not token:
        return ""
    try:
        current_id = int(run_id)
    except ValueError:
        return ""
    remaining = _remaining_seconds(deadline, runtime=runtime)
    timeout = REPLACEMENT_LOOKUP_TIMEOUT_SECONDS
    if remaining is not None:
        budget = remaining - CLEANUP_HEADROOM_SECONDS
        if budget <= 0.5:
            return ""
        timeout = min(REPLACEMENT_LOOKUP_TIMEOUT_SECONDS, budget)
    try:
        url = f"https://api.github.com/repos/{repository}/actions/runs?per_page=10"
        loaded = _read_github(url, token, timeout)
    except (OSError, ValueError):
        return ""
    if not isinstance(loaded, Mapping):
        return ""
    raw_runs = cast(Mapping[str, object], loaded).get("workflow_runs")
    if not isinstance(raw_runs, list):
        return ""
    return ci_summary_diagnostics.pick_replacement_url(
        cast(list[object], raw_runs),
        current_id=current_id,
        event_name=event_name,
        head_sha=head_sha,
    )


def settled_run_attempt_jobs(
    repository: str,
    run_id: str,
    attempt: str,
    token: str,
    *,
    deadline: float | None = None,
    runtime: SummaryRuntime | None = None,
) -> list[object]:
    """Refresh stale job states before auditing; CI Pre is never waited on."""
    global _active_deadline
    rt = _runtime(runtime)
    prev_deadline = _active_deadline
    if deadline is not None:
        _active_deadline = deadline
    try:
        for number in range(1, SETTLE_MAX_ATTEMPTS + 1):
            jobs = rt.list_attempt_jobs(repository, run_id, attempt, token, runtime=rt)
            pending = [
                str(cast(Mapping[str, object], job).get("name", ""))
                for job in jobs
                if isinstance(job, Mapping)
                and parse_job_status(cast(Mapping[str, object], job).get("status"))
                is not _JobStatus.COMPLETED
                and not str(cast(Mapping[str, object], job).get("name", "")).startswith(
                    _AUDIT_EXEMPT_PREFIXES + _AUDIT_UNORDERED_PREFIXES
                )
            ]
            print(
                f"Run attempt jobs: attempt {number}/{SETTLE_MAX_ATTEMPTS}; "
                f"unfinished jobs: {pending}",
                flush=True,
            )
            if (jobs and not pending) or number == SETTLE_MAX_ATTEMPTS:
                return jobs
            remaining = _remaining_seconds(deadline, runtime=rt)
            if remaining is not None:
                sleep_budget = remaining - CLEANUP_HEADROOM_SECONDS
                if sleep_budget <= 0.0:
                    print(
                        "Run attempt jobs: shared deadline headroom reached; "
                        "stopping retries and failing closed on current snapshot",
                        flush=True,
                    )
                    return jobs
                rt.sleep(min(SETTLE_SLEEP_SECONDS, sleep_budget))
            else:
                rt.sleep(SETTLE_SLEEP_SECONDS)
        raise AssertionError("unreachable job listing attempt")
    finally:
        _active_deadline = prev_deadline


def current_selection_failures(
    event: object,
    *,
    mode: ci_mode.CiMode | str,
    selected_sha: str,
    permission: str,
    aliases: ci_mode.LabelAliases | Mapping[str, str] | _ResolvedAliases,
    draft_skip: bool = False,
) -> list[str]:
    """A rerun may exceed today's requested tier, but cannot undercut it."""
    if event is None or not isinstance(event, Mapping):
        return ["current PR metadata is unavailable"]
    raw_event = cast(object, event)
    pr_meta = parse_pr_labels_meta(raw_event)
    ban_failures = banned_pr_label_failures(
        pr_meta.labels, pr_number=pr_meta.pr_number, label_aliases=aliases
    )
    sanitized = parse_sanitized_pr_selection(raw_event, aliases)
    try:
        selection = ci_mode.select_mode(
            "pull_request",
            sanitized.event,
            "",
            author_permission=permission,
            label_aliases=sanitized.aliases,
        )
    except (ValueError, TypeError, KeyError):
        return [*ban_failures, "current PR selection is invalid"]
    current_mode, current_sha = selection.mode, selection.checkout_sha
    ci_mode_enum = ci_mode.CiMode
    try:
        parsed_mode = _parse_mode(mode)
    except ValueError:
        parsed_mode = None
    failures: list[str] = list(ban_failures)
    if selected_sha.lower() != current_sha:
        failures.append("selected candidate is not the current PR head")
    if draft_skip:
        live_draft_state = ci_plan.extract_pr_draft_and_labels(
            cast(Mapping[str, object], event)
        )
        if not ci_plan.is_draft_skip_eligible(
            is_draft_pr=live_draft_state.is_draft,
            pr_labels=live_draft_state.labels,
            resolve_label=sanitized.aliases.resolve,
        ):
            failures.append(
                "current PR is ready for review or opted into draft CI; "
                "cached draft-skip run cannot satisfy it"
            )
    ranks = {
        ci_mode_enum.MINIMAL: 0,
        ci_mode_enum.TEST: 1,
        ci_mode_enum.FULL: 2,
    }
    parsed_rank = ranks[parsed_mode] if parsed_mode is not None else -1
    if parsed_rank < ranks[current_mode]:
        cached_label = parsed_mode.value if parsed_mode is not None else str(mode)
        failures.append(
            f"current PR requires {current_mode.value} CI; cached mode is {cached_label}"
        )
    return failures


def force_cancel_run(
    repository: str,
    run_id: str,
    token: str,
    *,
    http: HttpClient = HTTP,
    runtime: SummaryRuntime | None = None,
) -> None:
    """Ask GitHub to cancel this run, including its `always()` jobs."""
    request = HttpRequest(
        f"https://api.github.com/repos/{repository}/actions/runs/{run_id}/force-cancel",
        method=HttpMethod.POST,
        headers=_github_headers(token),
    )
    http.fetch(request, policy=RetryPolicy.within(_request_timeout(runtime=runtime)))


CANCEL_GRACE_SECONDS = 30


def conclude_cancelled_attempt(
    *, deadline: float | None = None, runtime: SummaryRuntime | None = None
) -> int:
    """Turn this job into `cancelled` for a cancelled (e.g. superseded) attempt."""
    print("::warning::CI summary: run attempt was cancelled; concluding cancelled")
    rt = _runtime(runtime)
    token = _env.get(EnvKey.GITHUB_TOKEN, "")
    try:
        rt.force_cancel(
            _env.get(EnvKey.GITHUB_REPOSITORY, ""),
            _env.get(EnvKey.GITHUB_RUN_ID, ""),
            token,
            runtime=rt,
        )
        remaining = _remaining_seconds(deadline, runtime=rt)
        grace = (
            min(
                rt.cancel_grace_seconds,
                max(0.0, remaining - CLEANUP_HEADROOM_SECONDS),
            )
            if remaining is not None
            else rt.cancel_grace_seconds
        )
        if grace > 0.0:
            rt.sleep(grace)
    except (OSError, ValueError) as error:
        safe = ci_summary_diagnostics.sanitize_diagnostic_text(
            str(error), secrets=(token,) if token else ()
        )
        print(f"::error::CI summary failed: cannot cancel the attempt: {safe}")
        return 1
    print("::error::CI summary failed: the cancelled attempt was not cancelled")
    return 1


@dataclass(frozen=True)
class SummaryRuntime:
    """Clock, sleeps and GitHub calls the summary reaches through a name.

    The defaults are the real ones, read when a `SummaryRuntime()` is built;
    tests pass `replace(...)` copies with typed fakes.
    """

    monotonic: Callable[[], float] = time.monotonic
    sleep: Callable[[float], None] = time.sleep
    list_attempt_jobs: ListAttemptJobs = list_run_attempt_jobs
    force_cancel: ForceCancel = force_cancel_run
    conclude_cancelled: ConcludeCancelled = conclude_cancelled_attempt
    lookup_replacement: LookupReplacement = lookup_replacement_run
    lookup_pull_request: Callable[..., object] = ci_mode.lookup_current_pull_request
    lookup_permission: Callable[..., str | None] = ci_mode.lookup_author_permission
    fetch_log: Callable[..., str] = ci_failure_reasons.fetch_log
    cancel_grace_seconds: float = float(CANCEL_GRACE_SECONDS)


def _build_candidate_identity(
    env: SummaryEnv, event_doc: JsonDocument | None
) -> ci_summary_diagnostics.CandidateIdentity:
    return ci_summary_diagnostics.build_candidate_identity(
        event_name=env.event_name,
        expected_sha=env.expected_sha,
        selected_sha=env.selected_sha,
        github_ref=env.github_ref,
        event_fields=event_doc.fields if event_doc is not None else None,
    )


def _enrich_required_job_failures(
    session: SummarySession,
    *,
    failures: list[str],
    plan: ci_plan.RequiredJobPlan,
    attempt_jobs: Sequence[object],
) -> ci_summary_diagnostics.EnrichedRequiredFailures:
    return ci_summary_diagnostics.enrich_required_job_failures(
        failures=failures,
        required_job_ids=plan.sorted_required_jobs(),
        mode_label=ci_plan.ci_mode_wire(plan.mode),
        skip_lint=plan.skip_lint,
        needs=session.needs.fields,
        attempt_jobs=attempt_jobs,
        run_ctx=session.run_ctx,
        candidate=session.candidate,
        secrets=session.summary_env.secrets(),
    )


@dataclass(frozen=True)
class SummarySession:
    """Loaded contract documents, environment, and run context for one CLI invocation."""

    adapter: JsonDocument
    full: JsonDocument
    adapter_raw: bytes
    full_raw: bytes
    summary_env: SummaryEnv
    needs: JsonDocument
    run_ctx: ci_summary_diagnostics.RunContext
    candidate: ci_summary_diagnostics.CandidateIdentity
    report_path: Path | None = None


_ModeWire = NewType("_ModeWire", str)


class _SummaryReportJson(TypedDict):
    """Typed JSON payload emitted to `ci-summary.json`."""

    schema: str
    mode: _ModeWire
    draft_skip: bool
    docs_only: bool
    event_name: str
    author_permission: str
    expected_sha: str
    selected_sha: str
    trusted: bool
    skip_lint: bool
    run_build_linux_x64: bool
    planned_lanes: PlannedLaneFlagsJson
    candidate_kind: ci_summary_diagnostics.CandidateKindWire
    candidate_label: str
    run_url: str
    expected_build_linux_x64: str
    selector_author_permission: str
    current_pr_head: str | None
    current_pr_labels: list[str] | None
    adapter_sha256: str
    manifest_sha256: str
    required_jobs: list[str]
    outcomes: _JsonMap
    failures: list[str]
    diagnostics: list[object]
    runner_capacity_cancellations: list[
        ci_summary_diagnostics.RunnerCapacityCancellationJson
    ]
    first_cause: ci_summary_diagnostics.FirstCauseJson | None
    cancelled_siblings: list[str]
    infrastructure_jobs: list[str]
    success: bool


def _write_summary_report(
    session: SummarySession,
    *,
    inputs: SelectionInputs,
    selector_permission: str,
    current_event: JsonDocument | None,
    result: EvaluationResult,
) -> None:
    if session.report_path is None:
        return
    plan = result.plan
    build_expected = (
        _expected_from_plan(plan.expected_build_linux_x64)
        if plan is not None
        else ExpectedBuildResult.SUCCESS
    )
    jobs: list[str] = plan.sorted_required_jobs() if plan is not None else []
    pr_snap = ci_summary_diagnostics.extract_pr_head_and_labels(
        current_event.fields if current_event is not None else None
    )
    outcomes = _JsonMap()
    for job in jobs:
        entry = session.needs.get(job)
        outcomes[job] = (
            cast(Mapping[str, object], entry).get("result", "missing")
            if isinstance(entry, Mapping)
            else "missing"
        )
    report: _SummaryReportJson = {
        "schema": SCHEMA,
        "mode": _ModeWire(inputs.mode_raw),
        "draft_skip": inputs.draft_skip,
        "docs_only": inputs.docs_only,
        "event_name": inputs.event_name,
        "author_permission": inputs.author_permission,
        "expected_sha": inputs.expected_sha,
        "selected_sha": inputs.selected_sha,
        "trusted": inputs.trusted,
        "skip_lint": inputs.skip_lint,
        "run_build_linux_x64": inputs.run_build_linux_x64,
        "planned_lanes": inputs.planned_lanes.to_json_obj(),
        "candidate_kind": ci_summary_diagnostics.CandidateKindWire(
            ci_summary_diagnostics.candidate_kind_wire(session.candidate.kind)
        ),
        "candidate_label": session.candidate.label(),
        "run_url": session.run_ctx.attempt_url(),
        "expected_build_linux_x64": _expected_build_wire(build_expected),
        "selector_author_permission": selector_permission,
        "current_pr_head": pr_snap.head_sha,
        "current_pr_labels": pr_snap.labels,
        "adapter_sha256": hashlib.sha256(session.adapter_raw).hexdigest(),
        "manifest_sha256": hashlib.sha256(session.full_raw).hexdigest(),
        "required_jobs": jobs,
        "outcomes": outcomes,
        "failures": result.failures,
        "diagnostics": [d.to_json_obj() for d in result.diagnostics],
        "runner_capacity_cancellations": [
            cap.to_json_obj() for cap in result.runner_capacity_cancellations
        ],
        "first_cause": ci_summary_diagnostics.format_first_cause_json(
            result.first_cause
        ),
        "cancelled_siblings": list(result.cancelled_siblings),
        "infrastructure_jobs": result.infrastructure_jobs,
        "success": not result.failures and not result.infrastructure_jobs,
    }
    session.report_path.write_text(
        json.dumps(report, indent=2) + "\n", encoding="utf-8"
    )


def _try_build_plan_for_cancelled(
    session: SummarySession,
) -> ci_plan.RequiredJobPlan | None:
    if not session.summary_env.mode_input:
        return None
    try:
        return build_required_job_plan(
            session.adapter,
            session.full,
            mode=session.summary_env.mode_input,
            docs_only=session.summary_env.docs_only,
            skip_lint=session.summary_env.skip_lint,
            run_build_linux_x64=_parse_run_build_linux_x64(session.needs),
            event_name=session.summary_env.event_name,
            owner_unattested=_parse_owner_unattested(session.needs),
            draft_skip=_parse_draft_skip(session.needs),
            planned_lanes=parse_planned_lanes(session.needs),
        )
    except (ValueError, TypeError, KeyError):
        return None


def _emit_cancelled_primary_failure(
    session: SummarySession,
    *,
    analysis: ci_summary_diagnostics.CancellationAnalysis,
    attempt_jobs: Sequence[object],
    list_error: str,
    deadline: float | None,
    runtime: SummaryRuntime | None = None,
) -> int:
    senv = session.summary_env
    secrets = senv.secrets()
    primary_lines = ci_summary_diagnostics.format_primary_audit_lines(analysis)
    if not attempt_jobs and not list_error:
        primary_lines.append("run attempt job list is empty")
    if list_error:
        primary_lines.append(list_error)
    explained_result = _explain_audit_detailed(
        primary_lines,
        attempt_jobs,
        deadline=deadline,
        repository=senv.repository,
        token=senv.token,
        run_id=senv.run_id,
        attempt=senv.run_attempt,
        server_url=senv.server_url,
        write_summary=False,
        runtime=runtime,
    )
    note = ci_summary_diagnostics.cancellation_context_note(analysis)
    final_failures = [
        ci_summary_diagnostics.sanitize_diagnostic_text(line, secrets=secrets)
        for line in explained_result.lines
    ]
    if note:
        final_failures.append(
            ci_summary_diagnostics.sanitize_diagnostic_text(note, secrets=secrets)
        )
    inputs = SelectionInputs(
        mode_raw=senv.mode_input,
        docs_only=senv.docs_only,
        event_name=senv.event_name,
        author_permission=senv.author_permission,
        expected_sha=senv.expected_sha,
        selected_sha=senv.selected_sha,
        trusted=senv.trusted,
        skip_lint=senv.skip_lint,
        run_build_linux_x64=_parse_run_build_linux_x64(session.needs),
        owner_unattested=_parse_owner_unattested(session.needs),
        draft_skip=_parse_draft_skip(session.needs),
    )
    result = EvaluationResult(
        plan=_try_build_plan_for_cancelled(session),
        failures=final_failures,
        infrastructure_jobs=[],
        diagnostics=[],
        reason_pairs=explained_result.reasons,
        first_cause=analysis.first_cause,
        cancelled_siblings=analysis.cancelled_siblings,
        cancellation_note=note
        or "Run was cancelled after a primary job failure; original cause retained.",
    )
    _write_summary_report(
        session,
        inputs=inputs,
        selector_permission=senv.author_permission,
        current_event=None,
        result=result,
    )
    md = ci_summary_diagnostics.render_step_summary_markdown(
        candidate=session.candidate,
        run_ctx=session.run_ctx,
        required_diagnostics=[],
        failure_reasons=result.reason_pairs,
        divergences=[],
        cancellation_note=result.cancellation_note,
        secrets=secrets,
    )
    append_step_summary_markdown(senv.step_summary_path, md)
    for failure in final_failures:
        print(f"::error::CI summary failed: {failure}")
    return 1


def cancelled_attempt_result(
    needs: JsonDocument,
    *,
    deadline: float | None = None,
    session: SummarySession | None = None,
    runtime: SummaryRuntime | None = None,
) -> int | None:
    """Handle cancelled attempts with settlement, first-cause retention, and reporting (#5448)."""
    rt = _runtime(runtime)
    eff_env = session.summary_env if session is not None else read_summary_env()
    selector = needs.get("ci-mode", {})
    cancelled_selector = (
        isinstance(selector, Mapping)
        and parse_job_conclusion(cast(Mapping[str, object], selector).get("result"))
        is _JobConclusion.CANCELLED
        and cast(Mapping[str, object], selector).get("outputs") == {}
        and not eff_env.mode_input
    )
    if not cancelled_selector and not eff_env.attempt_cancelled:
        return None

    eff_session = session or SummarySession(
        adapter=JsonDocument({}),
        full=JsonDocument({}),
        adapter_raw=b"",
        full_raw=b"",
        summary_env=eff_env,
        needs=needs,
        run_ctx=ci_summary_diagnostics.RunContext(
            repository=eff_env.repository,
            run_id=eff_env.run_id,
            run_attempt=eff_env.run_attempt,
            server_url=eff_env.server_url,
        ),
        candidate=_build_candidate_identity(eff_env, None),
        report_path=None,
    )
    secrets = eff_env.secrets()

    attempt_jobs: list[object] = []
    list_error = ""
    try:
        attempt_jobs = settled_run_attempt_jobs(
            eff_env.repository,
            eff_env.run_id,
            eff_env.run_attempt,
            eff_env.token,
            deadline=deadline,
            runtime=rt,
        )
    except (OSError, ValueError) as error:
        list_error = ci_summary_diagnostics.sanitize_diagnostic_text(
            f"cannot list run attempt jobs: {error}", secrets=secrets
        )

    analysis = ci_summary_diagnostics.analyze_cancellation(
        needs=needs.fields,
        attempt_jobs=attempt_jobs,
        run_ctx=eff_session.run_ctx,
        exempt_prefixes=_AUDIT_EXEMPT_PREFIXES,
        unordered_prefixes=_AUDIT_UNORDERED_PREFIXES,
        supersedable_jobs=_AUDIT_SUPERSEDABLE_NAMES,
    )
    if analysis.has_primary_failure or list_error or not attempt_jobs:
        return _emit_cancelled_primary_failure(
            eff_session,
            analysis=analysis,
            attempt_jobs=attempt_jobs,
            list_error=list_error,
            deadline=deadline,
            runtime=rt,
        )

    replacement_url = rt.lookup_replacement(
        eff_env.repository,
        eff_env.run_id,
        eff_env.token,
        event_name=eff_env.event_name,
        head_sha=eff_env.expected_sha,
        deadline=deadline,
        runtime=rt,
    )
    attempt_url = eff_session.run_ctx.attempt_url()
    details: list[str] = [
        f"candidate={eff_session.candidate.label()} "
        f"({ci_summary_diagnostics.candidate_kind_wire(eff_session.candidate.kind)})",
        "no required job failed (superseded or manually cancelled)",
    ]
    if attempt_url:
        details.append(f"attempt={attempt_url}")
    if replacement_url:
        details.append(f"replacement={replacement_url}")
    print(f"::notice::CI summary cancellation: {'; '.join(details)}")
    return rt.conclude_cancelled(deadline=deadline, runtime=rt)


def _load_event_doc(event_path: str) -> JsonDocument | None:
    if not event_path:
        return None
    try:
        loaded: object = json.loads(Path(event_path).read_text(encoding="utf-8"))
        return (
            JsonDocument(cast(Mapping[str, object], loaded))
            if isinstance(loaded, Mapping)
            else None
        )
    except (OSError, ValueError):
        return None


def _lookup_live_pr_state(
    event_doc: JsonDocument | None,
    env: SummaryEnv,
    *,
    deadline: float,
    runtime: SummaryRuntime | None = None,
) -> LivePrLookup:
    if event_doc is None:
        return LivePrLookup(event=None, permission=None)
    rt = _runtime(runtime)
    try:
        timeout = _request_timeout(deadline, default=20.0, runtime=rt)
        lookup_pr = rt.lookup_pull_request
        event_dict = event_doc.as_map()
        try:
            current_event = lookup_pr(
                event_dict, env.repository, env.token, timeout=timeout
            )
        except TypeError:
            current_event = lookup_pr(event_dict, env.repository, env.token)
        if not isinstance(current_event, Mapping):
            return LivePrLookup(event=None, permission=None)
        current_map = cast(Mapping[str, object], current_event)
        timeout = _request_timeout(deadline, default=20.0, runtime=rt)
        lookup_perm = rt.lookup_permission
        current_dict = dict(current_map)
        try:
            permission = lookup_perm(
                current_dict, env.repository, env.token, timeout=timeout
            )
        except TypeError:
            permission = lookup_perm(current_dict, env.repository, env.token)
        return LivePrLookup(event=JsonDocument(current_map), permission=permission)
    except (OSError, ValueError):
        return LivePrLookup(event=None, permission=None)


def _adapter_label_aliases(adapter: JsonDocument) -> _ResolvedAliases:
    raw_aliases = adapter.get("label_aliases", {})
    try:
        parsed = ci_mode.label_aliases_from_adapter(
            {
                "schema_version": adapter.get("schema_version"),
                "label_aliases": raw_aliases,
            }
        )
        return _ResolvedAliases(
            pairs=tuple(
                _AliasPair(legacy=entry.legacy, target=entry.target)
                for entry in parsed.entries
            )
        )
    except ValueError:
        if isinstance(raw_aliases, Mapping):
            raw_map = cast(Mapping[str, object], raw_aliases)
            return _ResolvedAliases(
                pairs=tuple(
                    _AliasPair(legacy=k, target=v)
                    for k, v in raw_map.items()
                    if isinstance(v, str)
                )
            )
        raise


def _collect_pr_banned_failures(
    *,
    adapter: JsonDocument,
    event_name: str,
    trigger_event: JsonDocument | None,
    current_event: JsonDocument | None,
) -> list[str]:
    if parse_github_event(event_name) is not _GitHubEvent.PULL_REQUEST:
        return []
    aliases = _adapter_label_aliases(adapter)
    failures: list[str] = []
    for event_doc in (trigger_event, current_event):
        if event_doc is None:
            continue
        meta = parse_pr_labels_meta(event_doc.fields)
        for msg in banned_pr_label_failures(
            meta.labels, pr_number=meta.pr_number, label_aliases=aliases
        ):
            if msg not in failures:
                failures.append(msg)
    return failures


def _evaluate_live_summary(
    session: SummarySession,
    *,
    inputs: SelectionInputs,
    trigger_event: JsonDocument | None,
    current_event: JsonDocument | None,
    deadline: float,
    runtime: SummaryRuntime | None = None,
) -> EvaluationResult:
    current_failures: list[str] = []
    trigger_ban_failures: list[str] = []
    if parse_github_event(inputs.event_name) is _GitHubEvent.PULL_REQUEST:
        aliases = _adapter_label_aliases(session.adapter)
        if trigger_event is not None:
            trig_meta = parse_pr_labels_meta(trigger_event.fields)
            trigger_ban_failures = banned_pr_label_failures(
                trig_meta.labels, pr_number=trig_meta.pr_number, label_aliases=aliases
            )
        current_failures = current_selection_failures(
            current_event.fields if current_event is not None else None,
            mode=inputs.mode_raw,
            selected_sha=inputs.selected_sha,
            permission=inputs.author_permission,
            aliases=aliases,
            draft_skip=inputs.draft_skip,
        )
    plan = build_required_job_plan(
        session.adapter,
        session.full,
        mode=inputs.mode_raw,
        docs_only=inputs.docs_only,
        skip_lint=inputs.skip_lint,
        run_build_linux_x64=inputs.run_build_linux_x64,
        event_name=inputs.event_name,
        owner_unattested=inputs.owner_unattested,
        raw_docs_only=inputs.raw_docs_only,
        draft_skip=inputs.draft_skip,
        planned_lanes=inputs.planned_lanes,
    )
    failures = evaluate_summary_plan(
        session.full,
        session.needs,
        plan,
        mode=inputs.mode_raw,
        event_name=inputs.event_name,
        author_permission=inputs.author_permission,
        expected_sha=inputs.expected_sha,
        selected_sha=inputs.selected_sha,
        trusted=inputs.trusted,
        skip_lint=inputs.skip_lint,
    )
    policy_failures: list[str] = []
    for msg in (*trigger_ban_failures, *current_failures):
        if msg not in failures:
            failures.append(msg)
        if msg.startswith("banned PR label ") and msg not in policy_failures:
            policy_failures.append(msg)
    return _audit_and_enrich(
        session,
        plan=plan,
        inputs=inputs,
        failures=failures,
        policy_failures=tuple(policy_failures),
        deadline=deadline,
        runtime=runtime,
    )


def _audit_and_enrich(
    session: SummarySession,
    *,
    plan: ci_plan.RequiredJobPlan,
    inputs: SelectionInputs,
    failures: list[str],
    policy_failures: tuple[str, ...],
    deadline: float,
    runtime: SummaryRuntime | None = None,
) -> EvaluationResult:
    rt = _runtime(runtime)
    senv = session.summary_env
    secrets = senv.secrets()
    try:
        attempt_jobs = settled_run_attempt_jobs(
            senv.repository,
            senv.run_id,
            senv.run_attempt,
            senv.token,
            deadline=deadline,
            runtime=rt,
        )
    except (OSError, ValueError) as error:
        enriched = _enrich_required_job_failures(
            session, failures=failures, plan=plan, attempt_jobs=[]
        )
        safe_err = ci_summary_diagnostics.sanitize_diagnostic_text(
            str(error), secrets=secrets
        )
        return EvaluationResult(
            plan=plan,
            failures=[*enriched.lines, f"cannot list run attempt jobs: {safe_err}"],
            infrastructure_jobs=[],
            diagnostics=enriched.diagnostics,
            reason_pairs=(),
            first_cause=None,
            cancelled_siblings=(),
            cancellation_note="",
            policy_failures=policy_failures,
        )

    infrastructure_jobs = [
        str(cast(Mapping[str, object], job)["name"])
        for job in attempt_jobs
        if isinstance(job, Mapping)
        and starved_nightly_probe(cast(object, job), inputs.event_name)
    ]
    adjusted_jobs: list[object] = [
        (
            {**cast(Mapping[str, object], job), "conclusion": "skipped"}
            if isinstance(job, Mapping)
            and starved_nightly_probe(cast(object, job), inputs.event_name)
            else job
        )
        for job in attempt_jobs
    ]
    analysis = ci_summary_diagnostics.analyze_cancellation(
        needs=session.needs.fields,
        attempt_jobs=adjusted_jobs,
        run_ctx=session.run_ctx,
        exempt_prefixes=_AUDIT_EXEMPT_PREFIXES,
        unordered_prefixes=_AUDIT_UNORDERED_PREFIXES,
        supersedable_jobs=_AUDIT_SUPERSEDABLE_NAMES,
    )
    first_cause = analysis.first_cause if analysis.has_primary_failure else None
    cancelled_siblings: tuple[str, ...] = ()
    cancellation_note = ""
    runner_capacity_cancellations: tuple[
        ci_summary_diagnostics.RunnerCapacityCancellation, ...
    ] = ()
    if analysis.has_primary_failure and analysis.cancelled_siblings:
        cancelled_siblings = analysis.cancelled_siblings
        cancellation_note = ci_summary_diagnostics.cancellation_context_note(analysis)
        audit = ci_summary_diagnostics.format_primary_audit_lines(analysis)
        failures = [f for f in failures if ": cancelled (" not in f]
    else:
        audit = run_attempt_failures(adjusted_jobs)
        if not analysis.has_primary_failure:
            runner_capacity_cancellations = (
                ci_summary_diagnostics.collect_runner_capacity_cancellations(
                    adjusted_jobs,
                    run_ctx=session.run_ctx,
                    exempt_prefixes=_AUDIT_EXEMPT_PREFIXES,
                    supersedable_jobs=_AUDIT_SUPERSEDABLE_NAMES,
                    secrets=secrets,
                )
            )

    explained = _explain_audit_detailed(
        audit,
        attempt_jobs,
        deadline=deadline,
        repository=senv.repository,
        token=senv.token,
        run_id=senv.run_id,
        attempt=senv.run_attempt,
        server_url=senv.server_url,
        write_summary=False,
        runtime=rt,
    )
    enriched = _enrich_required_job_failures(
        session, failures=failures, plan=plan, attempt_jobs=attempt_jobs
    )
    final_failures = list(enriched.lines) + [
        ci_summary_diagnostics.sanitize_diagnostic_text(line, secrets=secrets)
        for line in explained.lines
    ]
    if cancellation_note:
        final_failures.append(
            ci_summary_diagnostics.sanitize_diagnostic_text(
                cancellation_note, secrets=secrets
            )
        )
    return EvaluationResult(
        plan=plan,
        failures=final_failures,
        infrastructure_jobs=infrastructure_jobs,
        diagnostics=enriched.diagnostics,
        reason_pairs=explained.reasons,
        first_cause=first_cause,
        cancelled_siblings=cancelled_siblings,
        cancellation_note=cancellation_note,
        runner_capacity_cancellations=runner_capacity_cancellations,
        policy_failures=policy_failures,
    )


_JobResultWire = NewType("_JobResultWire", str)


class _CiModeNeedEntry(TypedDict, total=False):
    """Wire shape of the `needs.ci-mode` entry at the summary boundary."""

    result: _JobResultWire | None


def parse_ci_mode_upstream_failure(needs: JsonDocument, mode_input: str) -> str | None:
    """Return a clear diagnostic when `ci-mode` failed before emitting `outputs.plan`."""
    if mode_input.strip():
        return None
    selector = needs.get("ci-mode")
    if not isinstance(selector, Mapping):
        return None
    raw_result = cast(_CiModeNeedEntry, selector).get("result")
    if not isinstance(raw_result, str) or not raw_result.strip():
        return None
    if parse_job_conclusion(raw_result) is _JobConclusion.SUCCESS:
        return None
    return (
        f"upstream job 'ci-mode' concluded '{raw_result}' before emitting "
        "outputs.plan (inspect the CI mode job logs)"
    )


def _fallback_pr_banned_failures(
    session: SummarySession,
    *,
    event_name: str,
    trigger_event: JsonDocument | None,
    current_event: JsonDocument | None,
) -> list[str]:
    try:
        return _collect_pr_banned_failures(
            adapter=session.adapter,
            event_name=event_name,
            trigger_event=trigger_event,
            current_event=current_event,
        )
    except (ValueError, TypeError, KeyError):
        return []


class _CliArgs(NamedTuple):
    adapter: Path
    full_contract: Path
    report: Path


def parse_cli_args(
    parser: argparse.ArgumentParser, argv: Sequence[str] | None = None
) -> _CliArgs:
    raw = parser.parse_args(None if argv is None else list(argv))
    return _CliArgs(
        adapter=raw.adapter,
        full_contract=raw.full_contract,
        report=raw.report,
    )


def main(
    argv: Sequence[str] | None = None, *, runtime: SummaryRuntime | None = None
) -> int:
    global _active_deadline
    rt = _runtime(runtime)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--adapter", type=Path, required=True)
    parser.add_argument("--full-contract", type=Path, required=True)
    parser.add_argument("--report", type=Path, required=True)
    args = parse_cli_args(parser, argv)
    prev_deadline = _active_deadline
    deadline = rt.monotonic() + SUMMARY_DEADLINE_SECONDS
    _active_deadline = deadline
    try:
        adapter_raw = args.adapter.read_bytes()
        full_raw = args.full_contract.read_bytes()
        env = read_summary_env()
        needs = _as_json_doc(json.loads(env.needs_raw))
        event_doc = _load_event_doc(env.event_path)
        session = SummarySession(
            adapter=_as_json_doc(json.loads(adapter_raw)),
            full=_as_json_doc(json.loads(full_raw)),
            adapter_raw=adapter_raw,
            full_raw=full_raw,
            summary_env=env,
            needs=needs,
            run_ctx=ci_summary_diagnostics.RunContext(
                repository=env.repository,
                run_id=env.run_id,
                run_attempt=env.run_attempt,
                server_url=env.server_url,
            ),
            candidate=_build_candidate_identity(env, event_doc),
            report_path=args.report,
        )
        cancelled = cancelled_attempt_result(
            needs, deadline=deadline, session=session, runtime=rt
        )
        if cancelled is not None:
            return cancelled

        selector_permission = env.author_permission
        current_event: JsonDocument | None = None
        effective_permission = selector_permission
        if parse_github_event(env.event_name) is _GitHubEvent.PULL_REQUEST:
            live_pr = _lookup_live_pr_state(
                event_doc, env, deadline=deadline, runtime=rt
            )
            current_event = live_pr.event
            effective_permission = live_pr.permission or "unknown"

        inputs = SelectionInputs(
            mode_raw=env.mode_input,
            docs_only=env.docs_only,
            event_name=env.event_name,
            author_permission=effective_permission,
            expected_sha=env.expected_sha,
            selected_sha=env.selected_sha,
            trusted=env.trusted,
            skip_lint=env.skip_lint,
            run_build_linux_x64=_parse_run_build_linux_x64(needs),
            owner_unattested=_parse_owner_unattested(needs),
            raw_docs_only=_parse_raw_docs_only(needs, fallback=env.docs_only),
            draft_skip=_parse_draft_skip(needs),
            planned_lanes=parse_planned_lanes(needs),
        )
        upstream_ci_mode_failure = parse_ci_mode_upstream_failure(needs, env.mode_input)
        if upstream_ci_mode_failure is not None:
            fallback_bans = _fallback_pr_banned_failures(
                session,
                event_name=env.event_name,
                trigger_event=event_doc,
                current_event=current_event,
            )
            result = EvaluationResult(
                plan=None,
                failures=[*fallback_bans, upstream_ci_mode_failure],
                infrastructure_jobs=[],
                diagnostics=[],
                reason_pairs=(),
                first_cause=None,
                cancelled_siblings=(),
                cancellation_note="",
                policy_failures=tuple(fallback_bans),
            )
        else:
            try:
                result = _evaluate_live_summary(
                    session,
                    inputs=inputs,
                    trigger_event=event_doc,
                    current_event=current_event,
                    deadline=deadline,
                    runtime=rt,
                )
            except (ValueError, TypeError, KeyError) as error:
                safe_err = ci_summary_diagnostics.sanitize_diagnostic_text(
                    str(error), secrets=env.secrets()
                )
                fallback_bans = _fallback_pr_banned_failures(
                    session,
                    event_name=env.event_name,
                    trigger_event=event_doc,
                    current_event=current_event,
                )
                result = EvaluationResult(
                    plan=None,
                    failures=[
                        *fallback_bans,
                        f"invalid CI contract or selection: {safe_err}",
                    ],
                    infrastructure_jobs=[],
                    diagnostics=[],
                    reason_pairs=(),
                    first_cause=None,
                    cancelled_siblings=(),
                    cancellation_note="",
                    policy_failures=tuple(fallback_bans),
                )

        _write_summary_report(
            session,
            inputs=inputs,
            selector_permission=selector_permission,
            current_event=current_event,
            result=result,
        )
        divergences = (
            [div.detail for div in result.plan.divergences]
            if result.plan is not None
            else []
        )
        md = ci_summary_diagnostics.render_step_summary_markdown(
            candidate=session.candidate,
            run_ctx=session.run_ctx,
            required_diagnostics=result.diagnostics,
            failure_reasons=result.reason_pairs,
            divergences=divergences,
            cancellation_note=result.cancellation_note,
            runner_capacity_cancellations=result.runner_capacity_cancellations,
            policy_failures=result.policy_failures,
            secrets=env.secrets(),
        )
        append_step_summary_markdown(env.step_summary_path, md)
        if inputs.draft_skip and not result.failures and not result.infrastructure_jobs:
            draft_md = (
                "## Draft PR — heavy CI skipped\n\n"
                "Heavy CI build/test lanes (`Linux x64`, `Python tests`, `Lint`, "
                "cross-builds) were skipped because this PR is a Draft without an "
                "opt-in label (`ci-run-draft` or `ci-test`).\n\n"
                "- Mark the PR **Ready for review** (`ready_for_review`) to run full required CI.\n"
                "- Or add label `ci-run-draft` or `ci-test` to opt in while in Draft.\n\n"
            )
            append_step_summary_markdown(env.step_summary_path, draft_md)
            print(
                "::notice::Draft PR — heavy CI lanes skipped (soldr#5798). "
                "Mark Ready for review or add `ci-run-draft`/`ci-test` to run CI."
            )
        for failure in result.failures:
            print(f"::error::CI summary failed: {failure}")
        mq_evicted = merge_group_ref_eviction_jobs(env.event_name, result.reason_pairs)
        if mq_evicted:
            jobs_csv = ", ".join(mq_evicted)
            print(
                "::notice::Merge-queue ref eviction detected "
                f"(`upload-pack: not our ref`) in job(s): {jobs_csv}. "
                "GitHub evicted this temporary merge-group ref when the queue "
                "rebuilt; this is queue churn, not a code regression (soldr#5669)."
            )
        if result.infrastructure_jobs and not result.failures:
            jobs_csv = ", ".join(result.infrastructure_jobs)
            print(
                f"::warning::Nightly infrastructure incomplete: probe job(s) ({jobs_csv}) "
                "had no runner and executed no steps; coverage is unvalidated. "
                "Rerun failed jobs when runner capacity recovers."
            )
            return rt.conclude_cancelled(runtime=rt)
        return int(bool(result.failures))
    finally:
        _active_deadline = prev_deadline


if __name__ == "__main__":
    raise SystemExit(main())
