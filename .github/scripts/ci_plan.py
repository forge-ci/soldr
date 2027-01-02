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
import json
import sys
from collections.abc import Awaitable, Callable, Mapping, Sequence
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import Protocol, TypeAlias, cast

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
from ci_plan_model import (  # noqa: E402  # pylint: disable=wrong-import-position
    E2E_PLATFORM_POLICY_JOBS,
    LINUX_GNU_E2E_JOBS,
    LINUX_MUSL_E2E_JOBS,
    MACOS_E2E_JOBS,
    PEP517_SMOKE_JOBS,
    SMOKE_GATE_JOBS,
    WHEEL_CROSS_JOBS,
    WINDOWS_GNU_E2E_JOBS,
    WINDOWS_MSVC_E2E_JOBS,
    AttestationVerdict,
    CiEventKind,
    CiModeKind,
    DecisionReason,
    DecisionReasons,
    ExpectedJobResult,
    GateReason,
    GateTarget,
    JobResult,
    OutputEntry,
    PlanDivergenceKind,
    PrEventAction,
    RequiredJobPlan,
    RustLintScope,
    TargetScopeLike,
    TargetScopePlan,
    bool_wire,
    ci_mode_wire,
    compute_effective_docs_only,
    compute_required_job_plan,
    expected_build_linux_x64_result,
    is_path_scoped_event,
    is_routine_ci,
    normalize_target_scope,
    parse_adapter_contract,
    parse_attestation_verdict,
    parse_bool,
    parse_ci_event,
    parse_ci_mode,
    parse_expected_result,
    parse_gate_target,
    parse_job_result,
    parse_pr_action,
    parse_rust_lint_scope,
    rust_lint_scope_wire,
    serialize_typed_plan,
    write_typed_plan,
)

import soldr._env as _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position

__all__ = [
    "E2E_PLATFORM_POLICY_JOBS",
    "LINUX_GNU_E2E_JOBS",
    "LINUX_MUSL_E2E_JOBS",
    "MACOS_E2E_JOBS",
    "PEP517_SMOKE_JOBS",
    "SMOKE_GATE_JOBS",
    "WHEEL_CROSS_JOBS",
    "WINDOWS_GNU_E2E_JOBS",
    "WINDOWS_MSVC_E2E_JOBS",
    "PlanDivergenceKind",
    "RequiredJobPlan",
    "ci_mode_wire",
    "compute_required_job_plan",
    "expected_build_linux_x64_result",
    "is_routine_ci",
    "parse_adapter_contract",
    "rust_lint_scope_wire",
]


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

    is_path_scoped = is_path_scoped_event(inp.event)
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
    effective_docs_only = (not draft_skip) and compute_effective_docs_only(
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
