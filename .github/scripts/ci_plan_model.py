"""Planner vocabulary and required-job plan split out of `ci_plan.py`.

Enums, parsers, typed-plan serialization, and the job plan that `ci_plan.py`
scheduling and `ci_summary.py` validation share. Stdlib-only: trusted-base
sparse checkouts run it under the runner's own `python3`.
"""

from __future__ import annotations

import dataclasses
import json
import re
from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import Protocol, TypeAlias, cast

JsonScalar: TypeAlias = None | bool | int | float | str


JsonValue: TypeAlias = JsonScalar | list["JsonValue"] | dict[str, "JsonValue"]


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


# stringly: edge
def divergence_kind_wire(value: PlanDivergenceKind) -> str:
    return value.value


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


def is_path_scoped_event(event: CiEventKind) -> bool:
    return event in (CiEventKind.PULL_REQUEST, CiEventKind.MERGE_GROUP)


def compute_effective_docs_only(
    *,
    mode: CiModeKind,
    event: CiEventKind,
    docs_only: bool,
    owner_unattested: bool,
    has_stage3_e2e: bool = False,
) -> bool:
    return (
        is_path_scoped_event(event)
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
    effective_docs_only = (not effective_draft_skip) and compute_effective_docs_only(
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
