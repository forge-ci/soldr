#!/usr/bin/env python3
"""Typed CI job-decision planner for `.github/workflows/ci.yml` (soldr#5404).

Runs inside `ci-mode` after `ci_mode.py` and the optional local-gate verifier,
reusing `ci_path_policy.py` against the already-checked-out history so `ci-mode`
emits one JSON plan for downstream jobs:

- `skip_lint` records proof reuse for summary validation. The hosted lint job
  and its runner selector both consume only `run_lint`.
- `owner_unattested` — `true` iff `owner-attestation.outputs.verified == 'false'`.
- `effective_docs_only` — `true` iff `docs_only` applies (PR, not full mode,
  not owner_unattested).
- `run_lint_docs` / `run_lint` — provably mutually exclusive on every non-closed
  run (fixes the `ci.yml` drift where a docs-only push could match both).
- `run_lint_full_steps` — replaces the 6x repeated `push || owner_unattested`
  expression inside `lint`.
- `docs_only` — raw `ci_path_policy.py` verdict (replaces the standalone
  `path-selection` job on `merge_group` and downstream `ci.yml` gates).
- `run_build_linux_x64` + `run_build_linux_x64_serial` +
  `run_build_linux_x64_mq` + `expected_lint_result` (`'success'` or `'never'`)
  — every merge group runs the direct Linux x64 test job. Serial and
  cross-platform builds are reserved for scheduled and release dispatch runs.
- `skip_attested_lint` — `true` iff `pull_request` or `merge_group` with
  `mode != full` and lint was already proven by `owner-attestation`/local-gate
  (`skip_lint`) or hosted `Lint` (`owner_unattested`), allowing `soldr ci-test`
  to omit duplicate Rust lint stages (soldr#5441).
- `run_signed_lint`, `run_full_e2e`, `run_test_tier` — single-decision booleans
  for downstream CI lanes.

Usage:
    python3 .ci-selector/.github/scripts/ci_plan.py \
      --mode "$MODE" \
      --owner-verified "$OWNER_VERIFIED" \
      --gate-skip-lint "$GATE_SKIP_LINT" \
      --repo-private "$REPO_PRIVATE"
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import argparse
import asyncio
import dataclasses
import json
import re
import sys
from collections.abc import Awaitable, Callable, Mapping, Sequence
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import Protocol, TypeAlias, cast

JsonScalar: TypeAlias = None | bool | int | float | str
JsonValue: TypeAlias = JsonScalar | list["JsonValue"] | dict[str, "JsonValue"]

STDLIB_PYTHON_FLOOR = (3, 10)
if sys.version_info < STDLIB_PYTHON_FLOOR:  # pragma: no cover - old runner image
    sys.exit(
        f"ci_plan.py needs Python >= "
        f"{'.'.join(map(str, STDLIB_PYTHON_FLOOR))}, got {sys.version.split()[0]}"
    )

SCRIPT_DIR = Path(__file__).resolve().parent
sys.path.insert(0, str(SCRIPT_DIR.parents[1] / "src"))
sys.path.insert(0, str(SCRIPT_DIR))

import ci_path_policy  # noqa: E402  # pylint: disable=wrong-import-position
from ci_path_policy import (  # noqa: E402  # pylint: disable=wrong-import-position
    PathSelection,
    changed_paths_for_event,
    changed_paths_for_push,
    is_non_rust_compile_path,
    is_target_independent_crate_path,
    parse_merge_group_head_sha,
    parse_pull_request_base_sha,
    parse_pull_request_head_sha,
    parse_push_after_sha,
    resolve_diff_base_sha,
)
from ci_path_policy import (  # noqa: E402  # pylint: disable=wrong-import-position
    select as select_paths,
)

import soldr._env as _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position


class CiModeKind(Enum):
    MINIMAL = "minimal"
    TEST = "test"
    FULL = "full"


class CiEventKind(Enum):
    PULL_REQUEST = "pull_request"
    PUSH = "push"
    MERGE_GROUP = "merge_group"
    SCHEDULE = "schedule"
    WORKFLOW_DISPATCH = "workflow_dispatch"
    OTHER = "other"


class AttestationVerdict(Enum):
    VERIFIED = "true"
    UNATTESTED = "false"
    NONE = ""


class GateReason(Enum):
    NOT_APPLICABLE = ""
    TRUSTED = "trusted"
    SURFACE_CHANGED = "surface-changed"
    POST_MERGE = "not-pull-request"
    AUDIT = "audit-sample"
    UNREADABLE = "queue-unreadable"
    OTHER = "other"


class DecisionReason(Enum):
    EXACT_PROOF = "verified-writer-proof"
    GATE = "trusted-local-gate"
    DEFER_TO_QUEUE = "deferred-to-merge-queue"
    PYTHON_PROOF = "verified-pytest-and-sdist"
    NEED_PROOF = "missing-or-invalid-proof"
    FULL = "full-validation"
    POLICY = "event-policy"
    DOCS = "docs-only"
    INACTIVE = "closed-or-draft"
    RUNTIME = "queue-requires-runtime-tests"


@dataclass(frozen=True)
class DecisionReasons:
    gate: GateReason
    lint: DecisionReason
    python: DecisionReason
    linux_queue: DecisionReason


class PrEventAction(Enum):
    CLOSED = "closed"
    LABELED = "labeled"
    READY_FOR_REVIEW = "ready_for_review"
    OTHER = "other"


class JobResult(Enum):
    SUCCESS = "success"
    FAILURE = "failure"
    CANCELLED = "cancelled"
    SKIPPED = "skipped"
    MISSING = "missing"


class ExpectedJobResult(Enum):
    SUCCESS = "success"
    SKIPPED = "skipped"
    NEVER = "never"


class GateTarget(Enum):
    BUILD_LINUX_X64 = "build-linux-x64"


class RustLintScope(Enum):
    """Authoritative Rust lint scope computed once in `ci-mode` (GEN-043g)."""

    SKIP_NO_RUST = "skip_no_rust"
    HOST_ONLY = "host_only"
    FULL_CROSS = "full_cross"


# stringly: edge
def parse_rust_lint_scope(raw: str) -> RustLintScope:
    cleaned = raw.strip().lower()
    for member in RustLintScope:
        if member.value == cleaned:
            return member
    return RustLintScope.FULL_CROSS


# stringly: edge
def rust_lint_scope_wire(value: RustLintScope) -> str:
    return value.value


def classify_rust_lint_scope(
    changed_paths: Sequence[str] | None,
    *,
    mode: CiModeKind,
    event: CiEventKind,
) -> RustLintScope:
    """Classify Rust lint scope from changed paths; fail closed to `FULL_CROSS`."""
    if mode is CiModeKind.FULL or event not in (
        CiEventKind.PULL_REQUEST,
        CiEventKind.MERGE_GROUP,
        CiEventKind.PUSH,
    ):
        return RustLintScope.FULL_CROSS
    if not changed_paths:
        return RustLintScope.FULL_CROSS
    any_rust_compile = False
    requires_full_cross = False
    for raw_path in changed_paths:
        if not raw_path.strip():
            return RustLintScope.FULL_CROSS
        if is_non_rust_compile_path(raw_path):
            continue
        any_rust_compile = True
        if not is_target_independent_crate_path(raw_path):
            requires_full_cross = True
    if not any_rust_compile:
        return RustLintScope.SKIP_NO_RUST
    return RustLintScope.FULL_CROSS if requires_full_cross else RustLintScope.HOST_ONLY


def resolve_expected_head_sha(
    *,
    event: CiEventKind,
    event_text: str,
    candidate_sha: str,
    github_sha: str,
) -> str:
    """Resolve the expected candidate head SHA once across all CI events."""
    if cleaned := candidate_sha.strip():
        return cleaned
    if event is CiEventKind.PULL_REQUEST:
        if pr_head := parse_pull_request_head_sha(event_text):
            return pr_head
    elif event is CiEventKind.MERGE_GROUP:
        if mg_head := parse_merge_group_head_sha(event_text):
            return mg_head
    elif event is CiEventKind.PUSH:
        if push_after := parse_push_after_sha(event_text):
            return push_after
    return github_sha.strip()


def resolve_trusted_script_ref(
    *,
    event: CiEventKind,
    event_text: str,
    github_sha: str,
) -> str:
    """Resolve the reviewed base/trusted ref for policy script checkouts."""
    if event is CiEventKind.PULL_REQUEST:
        if pr_base := parse_pull_request_base_sha(event_text):
            return pr_base
    return github_sha.strip()


# stringly: edge
def parse_ci_mode(raw: str) -> CiModeKind:
    cleaned = raw.strip().lower()
    for member in CiModeKind:
        if member.value == cleaned:
            return member
    raise ValueError(f"unknown CI mode: {raw!r}")


# stringly: edge
def parse_ci_event(raw: str) -> CiEventKind:
    cleaned = raw.strip().lower()
    for member in CiEventKind:
        if member is not CiEventKind.OTHER and member.value == cleaned:
            return member
    return CiEventKind.OTHER


# stringly: edge
def parse_attestation_verdict(raw: str) -> AttestationVerdict:
    cleaned = raw.strip().lower()
    if cleaned == AttestationVerdict.VERIFIED.value:
        return AttestationVerdict.VERIFIED
    if cleaned == AttestationVerdict.UNATTESTED.value:
        return AttestationVerdict.UNATTESTED
    return AttestationVerdict.NONE


# stringly: edge
def parse_pr_action(raw: str) -> PrEventAction:
    cleaned = raw.strip().lower()
    if cleaned == PrEventAction.CLOSED.value:
        return PrEventAction.CLOSED
    if cleaned == PrEventAction.LABELED.value:
        return PrEventAction.LABELED
    if cleaned == PrEventAction.READY_FOR_REVIEW.value:
        return PrEventAction.READY_FOR_REVIEW
    return PrEventAction.OTHER


# stringly: edge
def parse_job_result(raw: object) -> JobResult:
    if not isinstance(raw, str):
        return JobResult.MISSING
    cleaned = raw.strip().lower()
    for member in JobResult:
        if member.value == cleaned:
            return member
    return JobResult.MISSING


# stringly: edge
def parse_expected_result(raw: str) -> ExpectedJobResult:
    cleaned = raw.strip().lower()
    if cleaned == ExpectedJobResult.SKIPPED.value:
        return ExpectedJobResult.SKIPPED
    if cleaned == ExpectedJobResult.SUCCESS.value:
        return ExpectedJobResult.SUCCESS
    return ExpectedJobResult.NEVER


# stringly: edge
def ci_mode_wire(value: CiModeKind) -> str:
    return value.value


# stringly: edge
def ci_event_wire(value: CiEventKind) -> str:
    return value.value


# stringly: edge
def job_result_wire(value: JobResult) -> str:
    return value.value


# stringly: edge
def divergence_kind_wire(value: PlanDivergenceKind) -> str:
    return value.value


# stringly: edge
def parse_gate_target(raw: str) -> GateTarget:
    cleaned = raw.strip().lower()
    for member in GateTarget:
        if member.value == cleaned:
            return member
    raise ValueError(f"unknown ci_plan gate target: {raw!r}")


# stringly: edge
def parse_bool(raw: str) -> bool:
    return raw.strip().lower() == "true"


# stringly: edge
def bool_wire(value: bool) -> str:
    return "true" if value else "false"


# stringly: edge
def expected_result_wire(value: ExpectedJobResult) -> str:
    return value.value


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


class TargetScopeLike(Protocol):
    """Structural contract matching `ci_path_policy.TargetScope` (soldr#5821/#5822)."""

    @property
    def linux_gnu(self) -> bool: ...
    @property
    def linux_musl(self) -> bool: ...
    @property
    def windows_msvc(self) -> bool: ...
    @property
    def windows_gnu(self) -> bool: ...
    @property
    def macos(self) -> bool: ...
    @property
    def packaging_wheels(self) -> bool: ...
    @property
    def pep517(self) -> bool: ...
    @property
    def smoke_gates(self) -> bool: ...
    @property
    def cross_shared(self) -> bool: ...
    @property
    def selector_domains(self) -> tuple[str, ...]: ...


@dataclass(frozen=True)
class TargetScopePlan:
    """Normalized target-family scope consumed from `ci_path_policy` (soldr#5821)."""

    linux_gnu: bool = False
    linux_musl: bool = False
    windows_msvc: bool = False
    windows_gnu: bool = False
    macos: bool = False
    packaging_wheels: bool = False
    pep517: bool = False
    smoke_gates: bool = False
    cross_shared: bool = False
    selector_domains: tuple[str, ...] = ()


def normalize_target_scope(raw: TargetScopeLike | None) -> TargetScopePlan:
    """Normalize `None`, `TargetScopePlan`, or `ci_path_policy.TargetScope` safely."""
    if raw is None:
        return TargetScopePlan()
    if isinstance(raw, TargetScopePlan):
        return raw
    # `ci_path_policy` always builds selector_domains as a tuple of str
    # (`_serialize_domains`), so the typed field needs no runtime shape check.
    domains = tuple(item.strip() for item in raw.selector_domains if item.strip())
    return TargetScopePlan(
        linux_gnu=bool(raw.linux_gnu),
        linux_musl=bool(raw.linux_musl),
        windows_msvc=bool(raw.windows_msvc),
        windows_gnu=bool(raw.windows_gnu),
        macos=bool(raw.macos),
        packaging_wheels=bool(raw.packaging_wheels),
        pep517=bool(raw.pep517),
        smoke_gates=bool(raw.smoke_gates),
        cross_shared=bool(raw.cross_shared),
        selector_domains=domains,
    )


@dataclass(frozen=True)
class CiPlanInput:
    mode: CiModeKind
    event: CiEventKind
    pr_action: PrEventAction
    ref: str
    repo_private: bool
    owner_verdict: AttestationVerdict
    gate_skip_lint: bool
    docs_only: bool
    main_verified: bool = False
    tests_verified: bool = False
    gate_reason: GateReason = GateReason.NOT_APPLICABLE
    lint_pool_eligible: bool = False
    lint_lease_eligible: bool = False
    rust_changed: bool = True
    ui_changed: bool = True
    cache_invalidation_expected: bool = False
    pr_label: str = ""
    is_external_pr: bool = False
    is_draft_pr: bool = False
    pr_labels: tuple[str, ...] = ()
    diff_base_sha: str = ""
    expected_head_sha: str = ""
    trusted_script_ref: str = ""
    rust_lint_scope: RustLintScope | None = None
    target_scope: TargetScopeLike | None = None


@dataclass(frozen=True)
class CiPlan:
    reasons: DecisionReasons
    draft_skip: bool
    docs_only: bool
    skip_lint: bool
    skip_python_tests: bool
    skip_sdist: bool
    skip_python_job: bool
    owner_unattested: bool
    effective_docs_only: bool
    rust_changed: bool
    ui_changed: bool
    cache_invalidation_expected: bool
    run_lint: bool
    run_lint_docs: bool
    run_lint_full_steps: bool
    allow_lint_pool: bool
    run_lint_lease: bool
    run_pr_attest: bool
    run_build_linux_x64: bool
    run_build_linux_x64_serial: bool
    run_build_linux_x64_mq: bool
    expected_lint_result: ExpectedJobResult
    skip_attested_lint: bool
    headless_ci_test: bool
    run_signed_lint: bool
    run_signed_reused_lint: bool
    run_full_e2e: bool
    run_test_tier: bool
    run_e2e_bootstrap: bool
    run_linux_gnu_e2e: bool
    run_linux_musl_e2e: bool
    run_windows_msvc_e2e: bool
    run_windows_gnu_e2e: bool
    run_macos_e2e: bool
    run_wheel_cross: bool
    run_pep517_smoke: bool
    run_smoke_gates: bool
    selector_domains: str
    run_macos_recovery_replay: bool
    run_queue_cache_janitor: bool
    diff_base_sha: str
    signed_main_lint: bool
    rust_lint_scope: RustLintScope
    is_pull_request: bool
    expected_head_sha: str
    trusted_script_ref: str

    def to_plan_json(self) -> str:
        return serialize_typed_plan(self)

    def output_entries(self) -> tuple[OutputEntry, ...]:
        return (OutputEntry("plan", self.to_plan_json()),)


HOST_JOB_SERIAL = "build-linux-x64"
HOST_JOB_MQ = "build-linux-x64-mq"
LINT_JOB = "lint"
POLICY_PREREQUISITE_JOBS: frozenset[str] = frozenset(
    {"ci-mode", "path-selection", "full-coverage"}
)
LINUX_GNU_E2E_JOBS: frozenset[str] = frozenset(
    {"e2e-linux-x64-gnu-build", "e2e-linux-arm64-build", "e2e-linux-arm64"}
)
LINUX_MUSL_E2E_JOBS: frozenset[str] = frozenset(
    {
        "e2e-linux-x64-musl-build",
        "e2e-linux-x64-musl",
        "e2e-linux-arm64-musl-build",
        "e2e-linux-arm64-musl",
    }
)
WINDOWS_MSVC_E2E_JOBS: frozenset[str] = frozenset(
    {
        "e2e-windows-x64-build",
        "e2e-windows-x64",
        "e2e-windows-arm64-build",
        "e2e-windows-arm64",
    }
)
WINDOWS_GNU_E2E_JOBS: frozenset[str] = frozenset(
    {"e2e-windows-x64-gnu-build", "e2e-windows-x64-gnu"}
)
MACOS_E2E_JOBS: frozenset[str] = frozenset(
    {
        "e2e-macos-x64-build",
        "e2e-macos-x64",
        "e2e-macos-arm64-build",
        "e2e-macos-arm64",
    }
)
WHEEL_CROSS_JOBS: frozenset[str] = frozenset(
    {"wheel-cross-policy", "wheel-cross-verify"}
)
PEP517_SMOKE_JOBS: frozenset[str] = frozenset({"pep517-daemon-smoke"})
SMOKE_GATE_JOBS: frozenset[str] = frozenset({"setup-soldr-action"})
E2E_PLATFORM_POLICY_JOBS: frozenset[str] = frozenset(
    {"e2e-cross-bootstrap-soldr", "windows-e2e-policy"}
)
_VALID_JOB_ID_RE = re.compile(r"[A-Za-z_][A-Za-z0-9_-]*")


class PlanDivergenceKind(Enum):
    """Detected disagreement between planner outputs and the summary contract."""

    DOCS_SHORTCUT_ON_NON_MINIMAL = "docs_shortcut_on_non_minimal"
    UNATTESTED_DOCS_SHORTCUT = "unattested_docs_shortcut"
    BUILD_SKIPPED_ON_REQUIRED_TIER = "build_skipped_on_required_tier"
    LINT_SKIP_IN_FULL_MODE = "lint_skip_in_full_mode"
    DRAFT_SKIP_ON_NON_PR = "draft_skip_on_non_pr"


@dataclass(frozen=True)
class PlanDivergence:
    """One actionable planner-vs-contract disagreement."""

    code: PlanDivergenceKind
    detail: str


@dataclass(frozen=True)
class AdapterContract:
    """Validated tier-job declarations parsed once from `ci/summary-contract.json`."""

    always_jobs: frozenset[str]
    minimal_jobs: frozenset[str]
    docs_jobs: frozenset[str]
    test_jobs: frozenset[str]


@dataclass(frozen=True)
class RequiredJobPlan:
    """Single source of truth for required jobs, intentional skips, and plan checks.

    Shared by scheduling (`ci_plan.py`), validation (`ci_summary.py`), and
    reported outcomes so evaluation and reporting can never drift apart (#5447).
    """

    mode: CiModeKind
    event: CiEventKind
    effective_docs_only: bool
    raw_docs_only: bool
    skip_lint: bool
    owner_unattested: bool
    run_build_linux_x64: bool
    expected_build_linux_x64: ExpectedJobResult
    expected_lint_result: ExpectedJobResult
    host_build_job: str
    required_jobs: frozenset[str]
    always_jobs: frozenset[str]
    intentionally_skipped_jobs: frozenset[str]
    divergences: tuple[PlanDivergence, ...]
    draft_skip: bool = False

    def sorted_required_jobs(self) -> list[str]:
        return sorted(self.required_jobs)


def _validate_job_id_list(
    raw: object, *, field_name: str, allow_empty: bool = False
) -> frozenset[str]:
    if not isinstance(raw, list):
        raise ValueError(f"{field_name} must be a list of unique job names")
    items = cast(list[object], raw)
    if (not allow_empty and not items) or any(
        not isinstance(job, str) or _VALID_JOB_ID_RE.fullmatch(job) is None
        for job in items
    ):
        raise ValueError(f"{field_name} must be a list of valid job names")
    names = [cast(str, job) for job in items]
    if len(set(names)) != len(names):
        raise ValueError(f"{field_name} must contain unique job names")
    return frozenset(names)


def parse_adapter_contract(raw: object) -> AdapterContract:
    """Parse and validate `summary-contract.json` once at the boundary."""
    if not isinstance(raw, Mapping):
        raise ValueError("portable coverage contract must be a JSON object")
    raw_map = cast(Mapping[str, object], raw)
    schema_version = raw_map.get("schema_version")
    if (
        not isinstance(schema_version, int)
        or isinstance(schema_version, bool)
        or schema_version != 1
    ):
        raise ValueError("portable coverage contract requires schema_version 1")
    raw_always = raw_map.get("always_jobs")
    always_jobs: frozenset[str] = (
        frozenset()
        if raw_always is None
        else _validate_job_id_list(
            raw_always, field_name="always_jobs", allow_empty=True
        )
    )
    minimal_jobs = _validate_job_id_list(
        raw_map.get("minimal_jobs"), field_name="minimal_jobs"
    )
    docs_jobs = _validate_job_id_list(raw_map.get("docs_jobs"), field_name="docs_jobs")
    test_jobs = _validate_job_id_list(raw_map.get("test_jobs"), field_name="test_jobs")
    for group in (always_jobs, minimal_jobs, docs_jobs, test_jobs):
        if group & POLICY_PREREQUISITE_JOBS:
            raise ValueError("tier jobs cannot name policy prerequisites")
    if not (test_jobs - minimal_jobs):
        raise ValueError("test tier must add jobs beyond minimal")
    return AdapterContract(
        always_jobs=always_jobs,
        minimal_jobs=minimal_jobs,
        docs_jobs=docs_jobs,
        test_jobs=test_jobs,
    )


def planned_target_jobs(
    *,
    run_e2e_bootstrap: bool = False,
    run_linux_gnu_e2e: bool = False,
    run_linux_musl_e2e: bool = False,
    run_windows_msvc_e2e: bool = False,
    run_windows_gnu_e2e: bool = False,
    run_macos_e2e: bool = False,
    run_wheel_cross: bool = False,
    run_pep517_smoke: bool = False,
    run_smoke_gates: bool = False,
) -> frozenset[str]:
    """Return all Stage-3 job IDs required by active target-family / wheel / smoke flags."""
    jobs: set[str] = set()
    if run_linux_gnu_e2e:
        jobs |= LINUX_GNU_E2E_JOBS | E2E_PLATFORM_POLICY_JOBS
    if run_linux_musl_e2e:
        jobs |= LINUX_MUSL_E2E_JOBS | E2E_PLATFORM_POLICY_JOBS
    if run_windows_msvc_e2e:
        jobs |= WINDOWS_MSVC_E2E_JOBS | E2E_PLATFORM_POLICY_JOBS
    if run_windows_gnu_e2e:
        jobs |= WINDOWS_GNU_E2E_JOBS | E2E_PLATFORM_POLICY_JOBS
    if run_macos_e2e:
        jobs |= MACOS_E2E_JOBS | E2E_PLATFORM_POLICY_JOBS
    if run_wheel_cross:
        jobs |= WHEEL_CROSS_JOBS | {"e2e-cross-bootstrap-soldr"}
    if run_pep517_smoke:
        jobs |= PEP517_SMOKE_JOBS
    if run_smoke_gates:
        jobs |= SMOKE_GATE_JOBS
    if run_e2e_bootstrap:
        jobs.add("e2e-cross-bootstrap-soldr")
    return frozenset(jobs)


def _is_path_scoped_event(event: CiEventKind) -> bool:
    return event in (CiEventKind.PULL_REQUEST, CiEventKind.MERGE_GROUP)


def _compute_effective_docs_only(
    *,
    mode: CiModeKind,
    event: CiEventKind,
    docs_only: bool,
    owner_unattested: bool,
    has_stage3_e2e: bool = False,
) -> bool:
    return (
        _is_path_scoped_event(event)
        and docs_only
        and (not owner_unattested)
        and (not has_stage3_e2e)
        and (mode is CiModeKind.MINIMAL)
    )


def is_routine_ci(event: CiEventKind) -> bool:
    """Tier and path flags cannot opt ordinary CI into the release matrix."""
    return event in (
        CiEventKind.PULL_REQUEST,
        CiEventKind.MERGE_GROUP,
        CiEventKind.PUSH,
    )


def _uses_direct_host_job(
    mode: CiModeKind,
    event: CiEventKind,
    *,
    skip_lint: bool,
    has_stage3_e2e: bool = False,
) -> bool:
    """Every queue candidate runs the Linux host independently of lint."""
    return event is CiEventKind.MERGE_GROUP


def expected_build_linux_x64_result(
    *,
    mode: CiModeKind,
    event: CiEventKind,
    effective_docs_only: bool,
    run_build_linux_x64: bool,
    draft_skip: bool = False,
    has_stage3_e2e: bool = False,
) -> ExpectedJobResult:
    """Queue and release coverage cannot be waived by a planner output or draft flag."""
    if event in (CiEventKind.PULL_REQUEST, CiEventKind.PUSH):
        return ExpectedJobResult.SKIPPED
    return ExpectedJobResult.SUCCESS


def _collect_intentionally_skipped(
    *,
    adapter: AdapterContract,
    effective_docs_only: bool,
    effective_skip_lint: bool,
    expected_build: ExpectedJobResult,
    uses_mq_host: bool,
    required: set[str],
    effective_draft_skip: bool = False,
) -> frozenset[str]:
    if effective_draft_skip:
        skipped_all = (
            set(adapter.always_jobs)
            | set(adapter.minimal_jobs)
            | set(adapter.docs_jobs)
            | {LINT_JOB, HOST_JOB_SERIAL, HOST_JOB_MQ}
        )
        return frozenset(skipped_all - required)
    skipped: set[str] = set()
    if effective_docs_only or effective_skip_lint:
        skipped.add(LINT_JOB)
    else:
        skipped |= adapter.docs_jobs
    if effective_skip_lint:
        skipped.add("python-tests")
        skipped |= adapter.docs_jobs
    if expected_build is ExpectedJobResult.SKIPPED:
        skipped |= {HOST_JOB_SERIAL, HOST_JOB_MQ}
    elif uses_mq_host:
        skipped.add(HOST_JOB_SERIAL)
    else:
        skipped.add(HOST_JOB_MQ)
    return frozenset(skipped - required)


def _collect_plan_divergences(
    *,
    mode: CiModeKind,
    event: CiEventKind,
    docs_only: bool,
    effective_docs_only: bool,
    owner_unattested: bool,
    run_build_linux_x64: bool,
    expected_build: ExpectedJobResult,
    skip_lint: bool,
    host_build_job: str,
    required: set[str],
    draft_skip: bool = False,
    effective_draft_skip: bool = False,
) -> tuple[PlanDivergence, ...]:
    divergences: list[PlanDivergence] = []
    expected_jobs_str = ", ".join(sorted(required))
    mode_label = ci_mode_wire(mode)
    event_label = ci_event_wire(event)
    if draft_skip and not effective_draft_skip:
        divergences.append(
            PlanDivergence(
                code=PlanDivergenceKind.DRAFT_SKIP_ON_NON_PR,
                detail=(
                    f"planner/contract divergence: planner set draft_skip=true on "
                    f"{event_label} ({mode_label} tier), but draft skipping is "
                    f"limited to pull_request events; expected required jobs: "
                    f"[{expected_jobs_str}]"
                ),
            )
        )
    if docs_only and not effective_docs_only:
        code = (
            PlanDivergenceKind.UNATTESTED_DOCS_SHORTCUT
            if owner_unattested
            else PlanDivergenceKind.DOCS_SHORTCUT_ON_NON_MINIMAL
        )
        reason_text = (
            f"on unattested {event_label} ({mode_label} tier), where "
            "effective_docs_only must be false"
            if owner_unattested
            else f"on {event_label} ({mode_label} tier), but the docs shortcut "
            "only applies to minimal PR/merge_group runs"
        )
        divergences.append(
            PlanDivergence(
                code=code,
                detail=(
                    f"planner/contract divergence: planner claimed docs_only=true "
                    f"{reason_text}; expected required jobs: [{expected_jobs_str}]"
                ),
            )
        )
    if (not run_build_linux_x64) and expected_build is ExpectedJobResult.SUCCESS:
        divergences.append(
            PlanDivergence(
                code=PlanDivergenceKind.BUILD_SKIPPED_ON_REQUIRED_TIER,
                detail=(
                    f"planner/contract divergence: planner set run_build_linux_x64=false "
                    f"on {event_label} ({mode_label} tier, docs_only={bool_wire(docs_only)}), "
                    f"but contract requires {host_build_job}; expected required jobs: "
                    f"[{expected_jobs_str}]"
                ),
            )
        )
    if skip_lint and mode is CiModeKind.FULL:
        divergences.append(
            PlanDivergence(
                code=PlanDivergenceKind.LINT_SKIP_IN_FULL_MODE,
                detail=(
                    f"planner/contract divergence: planner set skip_lint=true on "
                    f"{event_label} (full tier), but full CI always requires hosted "
                    f"lint; expected required jobs: [{expected_jobs_str}]"
                ),
            )
        )
    return tuple(divergences)


def compute_required_job_plan(
    *,
    adapter: AdapterContract,
    full_required_jobs: frozenset[str],
    mode: CiModeKind,
    event: CiEventKind,
    docs_only: bool,
    skip_lint: bool = False,
    skip_python_job: bool = False,
    run_build_linux_x64: bool = True,
    owner_unattested: bool = False,
    raw_docs_only: bool | None = None,
    draft_skip: bool = False,
    run_e2e_bootstrap: bool = False,
    run_linux_gnu_e2e: bool = False,
    run_linux_musl_e2e: bool = False,
    run_windows_msvc_e2e: bool = False,
    run_windows_gnu_e2e: bool = False,
    run_macos_e2e: bool = False,
    run_wheel_cross: bool = False,
    run_pep517_smoke: bool = False,
    run_smoke_gates: bool = False,
) -> RequiredJobPlan:
    """Compute the canonical required-job obligation set and check planner agreement.

    Both `ci_summary.py` validation and report generation consume this single
    `RequiredJobPlan` so outcomes and requirements can never diverge (#5447).
    """
    effective_draft_skip = draft_skip and (event is CiEventKind.PULL_REQUEST)
    routine = is_routine_ci(event)
    extra_target_jobs: frozenset[str] = (
        frozenset()
        if effective_draft_skip or routine
        else planned_target_jobs(
            run_e2e_bootstrap=run_e2e_bootstrap,
            run_linux_gnu_e2e=run_linux_gnu_e2e,
            run_linux_musl_e2e=run_linux_musl_e2e,
            run_windows_msvc_e2e=run_windows_msvc_e2e,
            run_windows_gnu_e2e=run_windows_gnu_e2e,
            run_macos_e2e=run_macos_e2e,
            run_wheel_cross=run_wheel_cross,
            run_pep517_smoke=run_pep517_smoke,
            run_smoke_gates=run_smoke_gates,
        )
    )
    has_stage3_e2e = (
        not routine
        and not effective_draft_skip
        and (bool(extra_target_jobs) or (mode is not CiModeKind.MINIMAL))
    )
    effective_docs_only = (not effective_draft_skip) and _compute_effective_docs_only(
        mode=mode,
        event=event,
        docs_only=docs_only,
        owner_unattested=owner_unattested,
        has_stage3_e2e=has_stage3_e2e,
    )
    effective_skip_lint = (
        (not effective_draft_skip) and skip_lint and (mode is not CiModeKind.FULL)
    )
    expected_build = expected_build_linux_x64_result(
        mode=mode,
        event=event,
        effective_docs_only=effective_docs_only,
        run_build_linux_x64=run_build_linux_x64,
        draft_skip=effective_draft_skip,
        has_stage3_e2e=has_stage3_e2e,
    )
    uses_mq_host = _uses_direct_host_job(
        mode, event, skip_lint=effective_skip_lint, has_stage3_e2e=has_stage3_e2e
    )
    host_build_job = HOST_JOB_MQ if uses_mq_host else HOST_JOB_SERIAL

    lint_and_build: set[str] = set(
        (adapter.minimal_jobs - {LINT_JOB}) | adapter.docs_jobs
        if effective_skip_lint
        else adapter.minimal_jobs
    )
    if effective_draft_skip:
        required: set[str] = {"ci-mode"}
    else:
        required = {"ci-mode"} | set(adapter.always_jobs)
        if effective_docs_only:
            required |= adapter.docs_jobs
        else:
            required |= lint_and_build
        if effective_skip_lint:
            required -= adapter.docs_jobs

        if uses_mq_host:
            required.discard(HOST_JOB_SERIAL)
            required.update({HOST_JOB_MQ, "python-tests"})
        elif routine:
            required -= {HOST_JOB_SERIAL, HOST_JOB_MQ}
        else:
            required |= extra_target_jobs
            if mode in (CiModeKind.TEST, CiModeKind.FULL):
                required |= adapter.test_jobs
            if mode is CiModeKind.FULL:
                required |= full_required_jobs | {"full-coverage"}

    if (
        effective_skip_lint
        and skip_python_job
        and event
        in (CiEventKind.PULL_REQUEST, CiEventKind.MERGE_GROUP, CiEventKind.PUSH)
    ):
        required.discard("python-tests")
    if effective_skip_lint and event is CiEventKind.PUSH:
        required.add("signed-reused-lint")
    run_build_serial = (expected_build is ExpectedJobResult.SUCCESS) and (
        not uses_mq_host
    )
    expected_lint_result = (
        ExpectedJobResult.NEVER
        if not run_build_serial
        else (
            ExpectedJobResult.SKIPPED
            if effective_skip_lint
            else ExpectedJobResult.SUCCESS
        )
    )
    intentionally_skipped = _collect_intentionally_skipped(
        adapter=adapter,
        effective_docs_only=effective_docs_only,
        effective_skip_lint=effective_skip_lint,
        expected_build=expected_build,
        uses_mq_host=uses_mq_host,
        required=required,
        effective_draft_skip=effective_draft_skip,
    )
    divergences = _collect_plan_divergences(
        mode=mode,
        event=event,
        docs_only=docs_only,
        effective_docs_only=effective_docs_only,
        owner_unattested=owner_unattested,
        run_build_linux_x64=run_build_linux_x64,
        expected_build=expected_build,
        skip_lint=skip_lint,
        host_build_job=host_build_job,
        required=required,
        draft_skip=draft_skip,
        effective_draft_skip=effective_draft_skip,
    )

    return RequiredJobPlan(
        mode=mode,
        event=event,
        effective_docs_only=effective_docs_only,
        raw_docs_only=docs_only if raw_docs_only is None else raw_docs_only,
        skip_lint=effective_skip_lint,
        owner_unattested=owner_unattested,
        run_build_linux_x64=(expected_build is ExpectedJobResult.SUCCESS),
        expected_build_linux_x64=expected_build,
        expected_lint_result=expected_lint_result,
        host_build_job=host_build_job,
        required_jobs=frozenset(required),
        always_jobs=adapter.always_jobs,
        intentionally_skipped_jobs=intentionally_skipped,
        divergences=divergences,
        draft_skip=effective_draft_skip,
    )


# stringly: edge
def _is_main_ref(ref: str) -> bool:
    return ref == "refs/heads/main"


def _queue_lint_proven(inp: CiPlanInput) -> bool:
    """Only a minimal merge group can reuse either form of queue proof.

    A PR uses a separate owner receipt for every non-full mode. The queue
    restriction must never narrow the PR decision.
    """
    return (
        inp.event is CiEventKind.MERGE_GROUP
        and inp.mode is CiModeKind.MINIMAL
        and (inp.gate_skip_lint or inp.owner_verdict is AttestationVerdict.VERIFIED)
    )


def _decision_reasons(
    inp: CiPlanInput, *, inactive: bool, skip_lint: bool, skip_python: bool, docs: bool
) -> DecisionReasons:
    if inactive:
        lint = python = DecisionReason.INACTIVE
    elif inp.mode is CiModeKind.FULL:
        lint = python = DecisionReason.FULL
    elif inp.event is CiEventKind.PUSH and skip_lint:
        lint = DecisionReason.EXACT_PROOF
        python = (
            DecisionReason.PYTHON_PROOF if skip_python else DecisionReason.NEED_PROOF
        )
    elif inp.event not in (CiEventKind.PULL_REQUEST, CiEventKind.MERGE_GROUP):
        lint = python = DecisionReason.POLICY
    else:
        lint = DecisionReason.DOCS if docs else DecisionReason.NEED_PROOF
        if skip_lint:
            lint = (
                DecisionReason.EXACT_PROOF
                if inp.owner_verdict is AttestationVerdict.VERIFIED
                else DecisionReason.GATE
            )
        if skip_python and inp.event is CiEventKind.PULL_REQUEST:
            python = DecisionReason.DEFER_TO_QUEUE
        else:
            python = (
                DecisionReason.PYTHON_PROOF
                if skip_python
                else DecisionReason.NEED_PROOF
            )
    return DecisionReasons(
        gate=inp.gate_reason,
        lint=lint,
        python=python,
        linux_queue=DecisionReason.RUNTIME
        if inp.event is CiEventKind.MERGE_GROUP
        else DecisionReason.POLICY,
    )


def compute_ci_plan(inp: CiPlanInput) -> CiPlan:
    """Compute mutually-exclusive, flat CI lane decisions."""
    is_closed = (
        inp.event is CiEventKind.PULL_REQUEST and inp.pr_action is PrEventAction.CLOSED
    )
    active_labels: tuple[str, ...] = (
        (*inp.pr_labels, inp.pr_label)
        if inp.pr_action is PrEventAction.LABELED and inp.pr_label
        else inp.pr_labels
    )
    # soldr#5798 Item #11, #5819: Draft PRs skip heavy build/test/lint lanes
    # unless they carry an explicit opt-in label (`ci-test`, `ci-run-draft`;
    # `ci-full` is retired/banned on PRs). Flipping a Draft PR to Ready
    # (`ready_for_review`) always runs CI.
    draft_skip = (
        (not is_closed)
        and (inp.event is CiEventKind.PULL_REQUEST)
        and (inp.pr_action is not PrEventAction.READY_FOR_REVIEW)
        and is_draft_skip_eligible(is_draft_pr=inp.is_draft_pr, pr_labels=active_labels)
    )
    owner_unattested = inp.owner_verdict is AttestationVerdict.UNATTESTED
    # forge-ci/ci.yml#799. Event eligibility precedes mode, labels and path
    # classification. A FULL fork PR must never acquire a product build.
    product_validation = inp.event in (
        CiEventKind.SCHEDULE,
        CiEventKind.WORKFLOW_DISPATCH,
    )
    run_full_e2e = product_validation and inp.mode is CiModeKind.FULL
    run_test_tier = product_validation and inp.mode is not CiModeKind.MINIMAL
    run_linux_gnu_e2e = run_full_e2e
    run_linux_musl_e2e = run_full_e2e
    run_windows_msvc_e2e = run_full_e2e
    run_windows_gnu_e2e = run_full_e2e
    run_macos_e2e = run_full_e2e
    run_wheel_cross = run_full_e2e
    run_pep517_smoke = run_full_e2e
    run_smoke_gates = run_full_e2e
    run_e2e_bootstrap = run_test_tier
    has_stage3_e2e = run_test_tier
    selector_domains = ""

    pr_attested_skip = (
        inp.event is CiEventKind.PULL_REQUEST
        and inp.owner_verdict is AttestationVerdict.VERIFIED
    )
    trusted_writer_pr_attested = (
        (not is_closed) and (not inp.is_external_pr) and pr_attested_skip
    )
    queue_attested_skip = _queue_lint_proven(inp)
    main_attested_skip = (
        inp.event is CiEventKind.PUSH
        and inp.mode is CiModeKind.TEST
        and _is_main_ref(inp.ref)
        and not inp.repo_private
        and inp.main_verified
        and inp.gate_reason is GateReason.POST_MERGE
    )
    # Attested non-full writer PRs (minimal, target-scoped, and ci-test) and
    # attested minimal merge_group runs skip hosted `lint-pool` + `lint`
    # completely once CI mode verifies the receipt. `build-linux-x64` depends
    # only on `[ci-mode]` (never `lint`) so Stage-3 target / test lanes run
    # cleanly with plain implicit `success()` and zero `!cancelled()` bridges
    # or GEN-043e transitive-skip hazards.
    skip_lint = (
        (not is_closed)
        and (not draft_skip)
        and (inp.mode is not CiModeKind.FULL)
        and (not inp.is_external_pr)
        and (pr_attested_skip or queue_attested_skip or main_attested_skip)
    )
    # Admission verifies lint only. The queue independently requires test and
    # packaging receipts against the merge tree or executes the Python job.
    skip_python_job = skip_lint and (trusted_writer_pr_attested or inp.tests_verified)
    skip_python_tests = draft_skip or skip_python_job

    is_path_scoped = _is_path_scoped_event(inp.event)
    effective_rust_changed = (not is_path_scoped) or inp.rust_changed
    effective_ui_changed = (not is_path_scoped) or inp.ui_changed
    # soldr#5748: downgrade warm zccache hit-rate/wall/context checks to explicit
    # WARN only when a PR, merge_group, or push diff actually touched lockfiles,
    # Cargo.toml, rust-toolchain.toml, forge-pins.json, or .cargo/config*.
    effective_cache_invalidation_expected = (
        (not is_closed)
        and (not draft_skip)
        and inp.event
        in (CiEventKind.PULL_REQUEST, CiEventKind.MERGE_GROUP, CiEventKind.PUSH)
        and inp.cache_invalidation_expected
    )

    # Documentation-only shortcut applies only to minimal, non-unattested
    # PR / merge_group runs with zero active Stage-3 E2E / wheel / smoke lanes.
    effective_docs_only = (not draft_skip) and _compute_effective_docs_only(
        mode=inp.mode,
        event=inp.event,
        docs_only=inp.docs_only,
        owner_unattested=owner_unattested,
        has_stage3_e2e=has_stage3_e2e,
    )

    needs_lint = not (is_closed or draft_skip or skip_lint)
    run_lint_docs = needs_lint and effective_docs_only
    run_lint = needs_lint and not effective_docs_only
    run_build_linux_x64_serial = product_validation and not effective_docs_only
    run_build_linux_x64_mq = inp.event is CiEventKind.MERGE_GROUP
    run_build_linux_x64 = run_build_linux_x64_serial or run_build_linux_x64_mq
    run_lint_full_steps = run_lint
    # A classless pool may serve trusted jobs without a lease. Neither a
    # missing policy decision nor an external PR can request a Dell runner.
    allow_lint_pool = (
        run_lint_full_steps and not inp.is_external_pr and inp.lint_pool_eligible
    )
    run_lint_lease = allow_lint_pool and inp.lint_lease_eligible
    run_pr_attest = (
        (not is_closed)
        and (not draft_skip)
        and (inp.event is CiEventKind.PULL_REQUEST)
        and inp.is_external_pr
        and (inp.owner_verdict is not AttestationVerdict.VERIFIED)
    )
    expected_lint_result = (
        ExpectedJobResult.NEVER
        if not run_build_linux_x64_serial
        else (ExpectedJobResult.SKIPPED if skip_lint else ExpectedJobResult.SUCCESS)
    )
    # soldr#5441, #5692, #5821: omit duplicate Rust lint stages inside Linux x64
    # ci-test on non-full runs where full Rust lint was already proven:
    # - Trusted writer PR (minimal, target-scoped, or ci-test) with verified
    #   owner attestation (`trusted_writer_pr_attested`), attested merge_group
    #   (`skip_lint`), or hosted full `Lint` (`owner_unattested`).
    # - A main push either verifies all signable checks against its merged
    #   writer and queue run or requires hosted lint before signing.
    # Protected workflow edits require a separate host Lint check. CI summary
    # requires its success, so do not repeat it in the queue test job.
    skip_attested_lint = (
        (not is_closed)
        and (not draft_skip)
        and (inp.mode is not CiModeKind.FULL)
        and (
            (
                inp.event in (CiEventKind.PULL_REQUEST, CiEventKind.MERGE_GROUP)
                and (skip_lint or trusted_writer_pr_attested or owner_unattested)
            )
            or (inp.event is CiEventKind.PUSH and skip_lint)
            or (
                inp.event in (CiEventKind.PUSH, CiEventKind.MERGE_GROUP)
                and run_lint
                and run_lint_full_steps
            )
        )
    )
    # soldr#5475: exclude `soldr-ui` and disable `soldr-cli`'s default `ui`
    # feature on non-full PR / merge_group Linux CI runs when no UI crate or
    # UI wiring path changed. Full mode (schedule, dispatch, external PRs), main
    # pushes, and UI-touching PRs always compile and test the UI stack.
    headless_ci_test = (
        (not is_closed)
        and (not draft_skip)
        and (inp.mode is not CiModeKind.FULL)
        and is_path_scoped
        and (not effective_ui_changed)
    )
    run_signed_lint = (
        (not is_closed)
        and (not draft_skip)
        and (inp.event is CiEventKind.PUSH)
        and _is_main_ref(inp.ref)
        and (not inp.repo_private)
    )
    # A replay label must not start a native build on a PR.
    run_macos_recovery_replay = False
    is_pull_request = inp.event is CiEventKind.PULL_REQUEST
    signed_main_lint = (
        (not is_closed) and (not draft_skip) and (inp.event is CiEventKind.PUSH)
    )
    run_queue_cache_janitor = inp.event is CiEventKind.PUSH
    if inp.event is CiEventKind.MERGE_GROUP:
        rust_lint_scope = RustLintScope.HOST_ONLY
    elif run_lint or inp.mode is CiModeKind.FULL:
        rust_lint_scope = RustLintScope.FULL_CROSS
    elif inp.rust_lint_scope is not None:
        rust_lint_scope = inp.rust_lint_scope
    elif is_path_scoped and (not effective_rust_changed):
        rust_lint_scope = RustLintScope.SKIP_NO_RUST
    else:
        rust_lint_scope = RustLintScope.FULL_CROSS

    return CiPlan(
        reasons=_decision_reasons(
            inp,
            inactive=is_closed or draft_skip,
            skip_lint=skip_lint,
            skip_python=skip_python_job,
            docs=run_lint_docs,
        ),
        draft_skip=draft_skip,
        docs_only=inp.docs_only,
        skip_lint=skip_lint,
        skip_python_tests=skip_python_tests,
        # Older base planners have no packaging proof. A missing field must
        # keep the hosted check and its job alive throughout the rollout.
        skip_sdist=skip_python_job,
        skip_python_job=draft_skip or skip_python_job,
        owner_unattested=owner_unattested,
        effective_docs_only=effective_docs_only,
        rust_changed=effective_rust_changed,
        ui_changed=effective_ui_changed,
        cache_invalidation_expected=effective_cache_invalidation_expected,
        run_lint=run_lint,
        run_lint_docs=run_lint_docs,
        run_lint_full_steps=run_lint_full_steps,
        allow_lint_pool=allow_lint_pool,
        run_lint_lease=run_lint_lease,
        run_pr_attest=run_pr_attest,
        run_build_linux_x64=run_build_linux_x64,
        run_build_linux_x64_serial=run_build_linux_x64_serial,
        run_build_linux_x64_mq=run_build_linux_x64_mq,
        expected_lint_result=expected_lint_result,
        skip_attested_lint=skip_attested_lint,
        headless_ci_test=headless_ci_test,
        run_signed_lint=run_signed_lint and not skip_lint,
        run_signed_reused_lint=run_signed_lint and skip_lint,
        run_full_e2e=run_full_e2e,
        run_test_tier=run_test_tier,
        run_e2e_bootstrap=run_e2e_bootstrap,
        run_linux_gnu_e2e=run_linux_gnu_e2e,
        run_linux_musl_e2e=run_linux_musl_e2e,
        run_windows_msvc_e2e=run_windows_msvc_e2e,
        run_windows_gnu_e2e=run_windows_gnu_e2e,
        run_macos_e2e=run_macos_e2e,
        run_wheel_cross=run_wheel_cross,
        run_pep517_smoke=run_pep517_smoke,
        run_smoke_gates=run_smoke_gates,
        selector_domains=selector_domains,
        run_macos_recovery_replay=run_macos_recovery_replay,
        run_queue_cache_janitor=run_queue_cache_janitor,
        diff_base_sha=inp.diff_base_sha,
        signed_main_lint=signed_main_lint,
        rust_lint_scope=rust_lint_scope,
        is_pull_request=is_pull_request,
        expected_head_sha=inp.expected_head_sha,
        trusted_script_ref=inp.trusted_script_ref,
    )


class PrLabel(Enum):
    MACOS_REPLAY = "macos-replay"
    CI_FULL = "ci-full"
    CI_TEST = "ci-test"
    CI_RUN_DRAFT = "ci-run-draft"
    OTHER = ""

    @classmethod
    def from_raw(cls, raw: str) -> PrLabel:
        try:
            return cls(raw.strip())
        except ValueError:
            return cls.OTHER


DRAFT_CI_OPT_IN_LABELS: frozenset[PrLabel] = frozenset(
    {PrLabel.CI_TEST, PrLabel.CI_RUN_DRAFT}
)


def parse_pr_labels(raw_labels: Sequence[str]) -> frozenset[PrLabel]:
    parsed: set[PrLabel] = set()
    for raw in raw_labels:
        member = PrLabel.from_raw(raw)
        if member is not PrLabel.OTHER:
            parsed.add(member)
    return frozenset(parsed)


def has_draft_ci_opt_in(labels: Sequence[str]) -> bool:
    return bool(parse_pr_labels(labels) & DRAFT_CI_OPT_IN_LABELS)


@dataclass(frozen=True)
class PrDraftState:
    """Typed draft flag and label names extracted from a `pull_request` payload."""

    is_draft: bool = False
    labels: tuple[str, ...] = ()


# stringly: edge
def extract_pr_draft_and_labels(event: object) -> PrDraftState:
    """Extract draft flag and label names from a GitHub `pull_request` payload."""
    if not isinstance(event, Mapping):
        return PrDraftState()
    pr = cast(Mapping[str, object], event).get("pull_request")
    if not isinstance(pr, Mapping):
        return PrDraftState()
    pr_map = cast(Mapping[str, object], pr)
    is_draft = pr_map.get("draft") is True
    raw_labels = pr_map.get("labels")
    labels: list[str] = []
    if isinstance(raw_labels, list):
        for item in cast(list[object], raw_labels):
            if isinstance(item, Mapping):
                name = cast(Mapping[str, object], item).get("name")
                if isinstance(name, str) and name.strip():
                    labels.append(name.strip())
    return PrDraftState(is_draft=is_draft, labels=tuple(labels))


def is_draft_skip_eligible(
    *,
    is_draft_pr: bool,
    pr_labels: Sequence[str],
    resolve_label: Callable[[str], str] | None = None,
) -> bool:
    """Return True when a Draft PR carries no opt-in label (`ci-test`, `ci-run-draft`)."""
    if not is_draft_pr:
        return False
    resolved = (
        tuple(resolve_label(label) for label in pr_labels)
        if resolve_label is not None
        else tuple(pr_labels)
    )
    return not has_draft_ci_opt_in(resolved)


@dataclass(frozen=True)
class NeedEntry:
    job_id: str
    result: JobResult
    outputs: tuple[OutputEntry, ...] = ()


# stringly: edge
def _plan_json_field_str(plan_raw: str, key: str) -> str:
    if not plan_raw:
        return ""
    try:
        parsed: object = json.loads(plan_raw)
    except ValueError:
        return ""
    if not isinstance(parsed, dict):
        return ""
    val = cast(dict[str, object], parsed).get(key)
    if isinstance(val, bool):
        return bool_wire(val)
    return "" if val is None else str(val)


# stringly: edge
def _find_entry_output(outputs: tuple[OutputEntry, ...], key: str) -> str:
    plan_raw = ""
    for out in outputs:
        if out.key == key:
            return out.value
        if out.key == "plan":
            plan_raw = out.value
    return _plan_json_field_str(plan_raw, key)


@dataclass(frozen=True)
class ParsedNeeds:
    entries: tuple[NeedEntry, ...] = ()

    def result(self, job_id: str) -> JobResult:
        for entry in self.entries:
            if entry.job_id == job_id:
                return entry.result
        return JobResult.MISSING

    def output_str(self, job_id: str, key: str) -> str:
        for entry in self.entries:
            if entry.job_id == job_id:
                return _find_entry_output(entry.outputs, key)
        return ""

    def output_bool(self, job_id: str, key: str) -> bool:
        return parse_bool(self.output_str(job_id, key))

    def any_cancelled(self) -> bool:
        return any(entry.result is JobResult.CANCELLED for entry in self.entries)


def parse_needs_json(raw: str) -> ParsedNeeds:
    parsed: object = json.loads(raw) if raw.strip() else {}
    if not isinstance(parsed, dict):
        return ParsedNeeds()
    entries: list[NeedEntry] = []
    for job_id, raw_entry in cast(dict[str, object], parsed).items():
        if not isinstance(raw_entry, dict):
            entries.append(NeedEntry(job_id=job_id, result=JobResult.MISSING))
            continue
        entry = cast(dict[str, object], raw_entry)
        result = parse_job_result(entry.get("result"))
        raw_out = entry.get("outputs")
        out_entries: list[OutputEntry] = []
        if isinstance(raw_out, dict):
            for k, v in cast(dict[str, object], raw_out).items():
                out_entries.append(
                    OutputEntry(key=str(k), value="" if v is None else str(v))
                )
        entries.append(
            NeedEntry(job_id=job_id, result=result, outputs=tuple(out_entries))
        )
    return ParsedNeeds(entries=tuple(entries))


def evaluate_build_linux_gate(
    needs: ParsedNeeds, *, cancelled: bool = False
) -> tuple[OutputEntry, ...]:
    """Decide whether `build-linux-x64` runs after `ci-mode`, `path-selection`, `lint`."""
    expected_lint = parse_expected_result(
        needs.output_str("ci-mode", "expected_lint_result")
    )
    if expected_lint is ExpectedJobResult.NEVER:
        return (OutputEntry("allow_build_linux_x64", bool_wire(False)),)
    expected_job_result = (
        JobResult.SKIPPED
        if expected_lint is ExpectedJobResult.SKIPPED
        else JobResult.SUCCESS
    )
    allow = (
        not cancelled
        and not needs.any_cancelled()
        and needs.result("ci-mode") is JobResult.SUCCESS
        and needs.result("path-selection") is JobResult.SUCCESS
        and needs.output_bool("ci-mode", "run_build_linux_x64")
        and needs.result("lint") is expected_job_result
    )
    return (OutputEntry("allow_build_linux_x64", bool_wire(allow)),)


@dataclass(frozen=True)
class EventMeta:
    pr_action: PrEventAction
    pr_label: str
    is_draft_pr: bool = False
    pr_labels: tuple[str, ...] = ()


def _event_action_and_label(event_text: str) -> EventMeta:
    if not event_text:
        return EventMeta(PrEventAction.OTHER, "")
    try:
        parsed: object = json.loads(event_text)
    except ValueError:
        return EventMeta(PrEventAction.OTHER, "")
    if not isinstance(parsed, dict):
        return EventMeta(PrEventAction.OTHER, "")
    event_obj = cast(dict[str, object], parsed)
    raw_action = event_obj.get("action")
    action = (
        parse_pr_action(raw_action)
        if isinstance(raw_action, str)
        else PrEventAction.OTHER
    )
    raw_label_obj = event_obj.get("label")
    label_name = ""
    if isinstance(raw_label_obj, dict):
        raw_name = cast(dict[str, object], raw_label_obj).get("name")
        if isinstance(raw_name, str):
            label_name = raw_name.strip()
    draft_state = extract_pr_draft_and_labels(event_obj)
    return EventMeta(
        action,
        label_name,
        is_draft_pr=draft_state.is_draft,
        pr_labels=draft_state.labels,
    )


PathsForEvent: TypeAlias = Callable[[str, str], Awaitable[list[str] | None]]


class PathsForPush(Protocol):
    """Signature of `ci_path_policy.changed_paths_for_push`."""

    async def __call__(
        self, event_text: str, *, diff_base_sha: str = ""
    ) -> list[str] | None: ...


SelectPaths: TypeAlias = Callable[[str, list[str] | None], PathSelection]
ClassifyTargetScope: TypeAlias = Callable[[list[str]], TargetScopeLike]


@dataclass(frozen=True)
class CiPlanDeps:
    """External lookups `main` consults. Tests pass typed fakes instead of patching names."""

    event_paths: PathsForEvent = changed_paths_for_event
    push_paths: PathsForPush = changed_paths_for_push
    select: SelectPaths = select_paths
    # `None` models an absent classifier (no target-scope narrowing).
    classify_scope: ClassifyTargetScope | None = ci_path_policy.classify_target_scope


DEFAULT_CI_PLAN_DEPS = CiPlanDeps()


def _detect_path_selection(
    event_name: str, changed_paths: list[str] | None, deps: CiPlanDeps
) -> PathSelection:
    if parse_ci_event(event_name) not in (
        CiEventKind.PULL_REQUEST,
        CiEventKind.MERGE_GROUP,
        CiEventKind.PUSH,
    ):
        return PathSelection(
            docs_only=False,
            rust_changed=True,
            ui_changed=True,
            cache_invalidation_expected=False,
        )
    return deps.select(event_name, changed_paths)


def _detect_target_scope(
    event_name: str, changed_paths: list[str] | None, deps: CiPlanDeps
) -> TargetScopePlan:
    if parse_ci_event(event_name) is not CiEventKind.PULL_REQUEST or not changed_paths:
        return TargetScopePlan()
    classifier = deps.classify_scope
    if classifier is None:
        return TargetScopePlan()
    return normalize_target_scope(classifier(changed_paths))


def _write_outputs(path: Path, entries: tuple[OutputEntry, ...]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("a", encoding="utf-8") as handle:
        for entry in entries:
            handle.write(f"{entry.key}={entry.value}\n")


def _resolve_env(env: Mapping[str, str], key: EnvKey) -> str:
    return env.get(key.value, "").strip()


@dataclass(frozen=True)
class _ResolvedCiPlanPaths:
    diff_base_sha: str
    changed: list[str] | None


async def _resolve_ci_plan_paths(
    event_name: str,
    event_text: str,
    event_kind: CiEventKind,
    explicit_diff_base_sha: str,
    need_paths: bool,
    deps: CiPlanDeps,
) -> _ResolvedCiPlanPaths:
    diff_base_sha = explicit_diff_base_sha or await resolve_diff_base_sha(
        event_name, event_text
    )
    changed: list[str] | None = None
    if need_paths:
        if event_kind in (CiEventKind.PULL_REQUEST, CiEventKind.MERGE_GROUP):
            changed = await deps.event_paths(event_name, event_text)
        elif event_kind is CiEventKind.PUSH:
            changed = await deps.push_paths(event_text, diff_base_sha=diff_base_sha)
    return _ResolvedCiPlanPaths(diff_base_sha=diff_base_sha, changed=changed)


@dataclass(frozen=True)
class GateInvocation:
    target: GateTarget
    needs: ParsedNeeds
    cancelled: bool
    output: Path | None


@dataclass(frozen=True)
class PlanInvocation:
    inputs: CiPlanInput
    output: Path | None


def parse_cli(
    argv: list[str] | None, deps: CiPlanDeps = DEFAULT_CI_PLAN_DEPS
) -> GateInvocation | PlanInvocation:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--gate", default="", choices=("", "build-linux-x64"))
    parser.add_argument("--mode", default="")
    parser.add_argument("--owner-verified", default="")
    parser.add_argument("--main-verified", default="false")
    parser.add_argument("--tests-verified", default="false")
    parser.add_argument("--gate-reason", default="")
    parser.add_argument("--lint-pool-eligible", default="false")
    parser.add_argument("--lint-lease-eligible", default="false")
    parser.add_argument("--gate-skip-lint", default="false")
    parser.add_argument("--repo-private", default="false")
    parser.add_argument("--docs-only", default="")
    parser.add_argument("--rust-changed", default="")
    parser.add_argument("--ui-changed", default="")
    parser.add_argument("--cache-invalidation-expected", default="")
    parser.add_argument("--draft", default="")
    parser.add_argument("--event-name", default="")
    parser.add_argument("--event-path", default="")
    parser.add_argument("--ref", default="")
    parser.add_argument("--github-output", default="")
    parser.add_argument("--diff-base-sha", default="")
    parser.add_argument("--candidate-sha", default="")
    parser.add_argument("--github-sha", default="")
    parser.add_argument("--rust-lint-scope", default="")
    args = parser.parse_args(argv)

    env = _env.snapshot()
    out = args.github_output.strip() or _resolve_env(env, EnvKey.GITHUB_OUTPUT)

    output = Path(out) if out else None
    if args.gate.strip():
        return GateInvocation(
            parse_gate_target(args.gate),
            parse_needs_json(env.get("NEEDS_JSON", "{}")),
            parse_bool(env.get("WORKFLOW_CANCELLED", "false")),
            output,
        )

    if not args.mode.strip():
        parser.error("--mode is required unless --gate is specified")

    event_name = args.event_name.strip() or _resolve_env(env, EnvKey.GITHUB_EVENT_NAME)
    event_path = args.event_path.strip() or _resolve_env(env, EnvKey.GITHUB_EVENT_PATH)
    ref = args.ref.strip() or _resolve_env(env, EnvKey.GITHUB_REF)
    github_sha = args.github_sha.strip() or _resolve_env(env, EnvKey.GITHUB_SHA)
    candidate_sha = args.candidate_sha.strip() or env.get("CANDIDATE_SHA", "").strip()
    event_text = (
        Path(event_path).read_text(encoding="utf-8")
        if event_path and Path(event_path).is_file()
        else ""
    )

    mode = parse_ci_mode(args.mode)
    event_kind = parse_ci_event(event_name)
    need_selection = (
        not args.docs_only.strip()
        or not args.rust_changed.strip()
        or not args.ui_changed.strip()
        or not args.cache_invalidation_expected.strip()
    )
    need_paths = (
        need_selection
        or not args.rust_lint_scope.strip()
        or event_kind is CiEventKind.PULL_REQUEST
    )
    resolved_paths = asyncio.run(
        _resolve_ci_plan_paths(
            event_name,
            event_text,
            event_kind,
            args.diff_base_sha.strip(),
            need_paths,
            deps,
        )
    )
    diff_base_sha = resolved_paths.diff_base_sha
    changed = resolved_paths.changed
    detected: PathSelection | None = None
    if need_selection:
        detected = _detect_path_selection(event_name, changed, deps)
    target_scope = _detect_target_scope(event_name, changed, deps)
    meta = _event_action_and_label(event_text)
    docs_only = (
        parse_bool(args.docs_only)
        if args.docs_only.strip()
        else (detected.docs_only if detected is not None else False)
    )
    rust_changed = (
        parse_bool(args.rust_changed)
        if args.rust_changed.strip()
        else (detected.rust_changed if detected is not None else True)
    )
    ui_changed = (
        parse_bool(args.ui_changed)
        if args.ui_changed.strip()
        else (detected.ui_changed if detected is not None else True)
    )
    lint_scope = (
        parse_rust_lint_scope(args.rust_lint_scope)
        if args.rust_lint_scope.strip()
        else classify_rust_lint_scope(changed, mode=mode, event=event_kind)
    )
    cache_invalidation_expected = (
        parse_bool(args.cache_invalidation_expected)
        if args.cache_invalidation_expected.strip()
        else (detected.cache_invalidation_expected if detected is not None else False)
    )
    is_fork = _env.flag(EnvKey.FORGE_PR_IS_FORK, env)
    author_perm = _resolve_env(env, EnvKey.AUTHOR_PERMISSION).lower()
    is_external_pr = event_kind is CiEventKind.PULL_REQUEST and (
        is_fork
        or (bool(author_perm) and author_perm not in {"admin", "maintain", "write"})
    )
    is_draft_pr = parse_bool(args.draft) if args.draft.strip() else meta.is_draft_pr
    expected_head_sha = resolve_expected_head_sha(
        event=event_kind,
        event_text=event_text,
        candidate_sha=candidate_sha,
        github_sha=github_sha,
    )
    trusted_script_ref = resolve_trusted_script_ref(
        event=event_kind,
        event_text=event_text,
        github_sha=github_sha,
    )
    return PlanInvocation(
        CiPlanInput(
            mode=mode,
            event=event_kind,
            pr_action=meta.pr_action,
            pr_label=meta.pr_label,
            ref=ref,
            repo_private=parse_bool(args.repo_private),
            owner_verdict=parse_attestation_verdict(args.owner_verified),
            gate_skip_lint=parse_bool(args.gate_skip_lint),
            tests_verified=parse_bool(args.tests_verified),
            main_verified=parse_bool(args.main_verified),
            gate_reason=next(
                (reason for reason in GateReason if reason.value == args.gate_reason),
                GateReason.OTHER,
            ),
            lint_pool_eligible=parse_bool(args.lint_pool_eligible),
            lint_lease_eligible=parse_bool(args.lint_lease_eligible),
            docs_only=docs_only,
            rust_changed=rust_changed,
            ui_changed=ui_changed,
            cache_invalidation_expected=cache_invalidation_expected,
            is_external_pr=is_external_pr,
            is_draft_pr=is_draft_pr,
            pr_labels=meta.pr_labels,
            diff_base_sha=diff_base_sha,
            expected_head_sha=expected_head_sha,
            trusted_script_ref=trusted_script_ref,
            rust_lint_scope=lint_scope,
            target_scope=target_scope,
        ),
        output,
    )


def main(argv: list[str] | None = None, deps: CiPlanDeps = DEFAULT_CI_PLAN_DEPS) -> int:
    request = parse_cli(argv, deps)
    if isinstance(request, GateInvocation):
        if request.target is GateTarget.BUILD_LINUX_X64:
            entries = evaluate_build_linux_gate(
                request.needs, cancelled=request.cancelled
            )
        else:  # pragma: no cover - exhaustive
            raise AssertionError(f"unhandled gate target: {request.target!r}")
        if request.output is not None:
            _write_outputs(request.output, entries)
        summary = ", ".join(f"{e.key}={e.value}" for e in entries)
        print(f"ci_plan gate ({request.target.value}): {summary}")
        return 0

    plan = compute_ci_plan(request.inputs)
    encoded = write_typed_plan(plan, request.output)
    print(f"ci_plan: plan={encoded}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
