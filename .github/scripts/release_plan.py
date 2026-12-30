#!/usr/bin/env python3
"""Two-stage typed release planner and gate evaluator (soldr#5396, #5403, #5404).

Replaces multi-clause YAML `if:` expressions and target-exclusion chains in
`.github/workflows/auto-release.yml` with stdlib-only, unit-tested decisions:

1. `plan` — runs inside `prepare` and emits flat booleans, the macOS ARM64
   smoke runner override (`#5403`), Windows Authenticode signing eligibility
   (skipping Azure OIDC signing on non-`main` refs to avoid AADSTS7002131,
   `#5396`, `#5666`), and an enriched `build_matrix` JSON with per-target booleans.
2. `gate --stage <stage>` — runs inside thin `forge-quick` gate jobs using
   `NEEDS_JSON` + `PLAN_JSON` and emits single-decision `allow_<job>` outputs
   so every downstream release job reads one flat boolean.

Usage:
    python3 .github/scripts/release_plan.py plan ...
    python3 .github/scripts/release_plan.py gate --stage pre-publish
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import argparse
import dataclasses
import json
import sys
from collections.abc import Mapping, MutableMapping, Sequence
from dataclasses import asdict, dataclass
from enum import Enum
from pathlib import Path
from typing import NamedTuple, NoReturn, TypeAlias, TypedDict, cast

JsonScalar: TypeAlias = None | bool | int | float | str
JsonValue: TypeAlias = JsonScalar | list["JsonValue"] | dict[str, "JsonValue"]

STDLIB_PYTHON_FLOOR = (3, 10)
if sys.version_info < STDLIB_PYTHON_FLOOR:  # pragma: no cover - old runner image
    sys.exit(
        f"release_plan.py needs Python >= "
        f"{'.'.join(map(str, STDLIB_PYTHON_FLOOR))}, got {sys.version.split()[0]}"
    )

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "src"))
import soldr._env as _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position

DEFAULT_MACOS_ARM64_RUNNER = "macos-15"
HOSTED_RELEASE_BUILD_JOBS = 2


class RunnerFleet(Enum):
    """Execution fleet for release build concurrency policy (soldr#5465)."""

    FORGE_DELL = "forge-dell"
    HOSTED = "hosted"


class ConcurrencyPolicy(Enum):
    """Compile parallelism policy for release matrix build legs."""

    UNCAPPED = "uncapped"
    HOSTED_CAP = "hosted-cap"


def _assert_never(value: NoReturn) -> NoReturn:
    raise AssertionError(f"unexpected value: {value!r}")


class JobResult(Enum):
    SUCCESS = "success"
    FAILURE = "failure"
    CANCELLED = "cancelled"
    SKIPPED = "skipped"
    MISSING = "missing"


class GateStage(Enum):
    PRE_SMOKE = "pre-smoke"
    PRE_PUBLISH = "pre-publish"
    AFTER_GITHUB = "after-github"
    AFTER_VERIFY = "after-verify"
    AFTER_PYPI = "after-pypi"
    POST_PUBLISH = "post-publish"


class DispatchEvent(Enum):
    WORKFLOW_DISPATCH = "workflow_dispatch"
    OTHER = "other"


class PlanCommand(Enum):
    PLAN = "plan"
    GATE = "gate"
    BUILD_ENV = "build-env"
    REQUIRE_SMOKE = "require-smoke"


class ReleaseJob(Enum):
    """Canonical job identifiers in `.github/workflows/auto-release.yml` (verified by `auto_release_workflow_spec.py`)."""

    ROUTE = "route"
    PREPARE = "prepare"
    FULL_CI_GATE = "full_ci_gate"
    BUILD = "build"
    BUILD_SDIST = "build_sdist"
    SMOKE_MACOS_X64 = "smoke_macos_x64"
    SMOKE_MACOS_ARM64 = "smoke_macos_arm64"
    SMOKE_WINDOWS = "smoke_windows"
    E2E_MACOS_X64_BUILD = "e2e_macos_x64_build"
    E2E_MACOS_X64_REPLAY = "e2e_macos_x64_replay"
    RELEASE_EXECUTION_CONTRACT = "release_execution_contract"
    PRE_SMOKE_GATE = "pre_smoke_gate"
    PRE_PUBLISH_GATE = "pre_publish_gate"
    POST_GITHUB_GATE = "post_github_gate"
    POST_VERIFY_GATE = "post_verify_gate"
    POST_PYPI_GATE = "post_pypi_gate"
    POST_PUBLISH_GATE = "post_publish_gate"
    PUBLISH = "publish"
    VERIFY_GITHUB_RELEASE = "verify_github_release"
    PUBLISH_PYPI = "publish-pypi"
    SMOKE_PUBLISHED_DYLINT = "smoke-published-dylint"
    PUBLISH_NPM = "publish-npm"
    RELEASE_COMPLETENESS = "release-completeness"
    DEV_GATE = "dev_gate"
    DEV_BUILD = "dev_build"
    DEV_PUBLISH = "dev_publish"
    WORKFLOW = "workflow"
    NONE = "none"


SYNTHETIC_RELEASE_JOBS: frozenset[ReleaseJob] = frozenset(
    {ReleaseJob.WORKFLOW, ReleaseJob.NONE}
)


# stringly: edge
def release_job_wire(job: ReleaseJob) -> str:
    return job.value


# stringly: edge
def workflow_release_job_ids() -> frozenset[str]:
    """Return the canonical set of YAML job IDs in `auto-release.yml`."""
    return frozenset(
        job.value for job in ReleaseJob if job not in SYNTHETIC_RELEASE_JOBS
    )


class ExpectedStatus(Enum):
    """Expected upstream status for a release gate or smoke requirement."""

    SUCCESS = "success"
    SUCCESS_OR_SKIPPED_WITH_PROMOTE = "success (or skipped with promote_run_id)"
    PRE_PUBLISH_OK_TRUE = "pre_publish_ok=true"
    NOT_CANCELLED = "not cancelled"
    RELEASE_ENABLED = "should_release=true"
    NOT_DRY_RUN = "dry_run=false"
    NOT_NPM_RECOVERY = "normal release (not npm recovery)"
    SURFACE_ENABLED = "surface publish enabled"
    PUBLISH_STAGE_RAN = "at least one publish stage ran (success or failure)"
    GITHUB_READY = "verify_github_release=success (or immutable + force_pypi_publish)"
    PYPI_READY = "publish-pypi=success (or skipped when should_publish_pypi=false)"


class SmokeRequirementOutcome(Enum):
    """Typed diagnosis for the `Require published Dylint smoke` check (#5459)."""

    SMOKE_PASSED = "smoke-passed"
    UPSTREAM_PUBLISH_FAILED = "upstream-publish-failed"
    SMOKE_SKIPPED = "smoke-skipped"
    SMOKE_FAILED = "smoke-failed"
    SMOKE_CANCELLED = "smoke-cancelled"


class VerificationExecution(Enum):
    """Whether `smoke-published-dylint` artifact verification actually ran."""

    RAN_AND_PASSED = "ran-and-passed"
    RAN_AND_FAILED = "ran-and-failed"
    DID_NOT_COMPLETE_CANCELLED = "did-not-complete-cancelled"
    DID_NOT_RUN = "did-not-run"


# stringly: edge
def _job_wire(job: ReleaseJob) -> str:
    return job.value


# stringly: edge
def _job_result_wire(result: JobResult) -> str:
    return result.value


# stringly: edge
def _expected_status_wire(status: ExpectedStatus) -> str:
    return status.value


# stringly: edge
def _smoke_outcome_wire(outcome: SmokeRequirementOutcome) -> str:
    return outcome.value


# stringly: edge
def _verification_exec_wire(execution: VerificationExecution) -> str:
    return execution.value


# stringly: edge
def _gate_stage_wire(stage: GateStage) -> str:
    return stage.value


# stringly: edge
def parse_plan_command(raw: str) -> PlanCommand:
    cleaned = raw.strip().lower()
    for member in PlanCommand:
        if member.value == cleaned:
            return member
    raise ValueError(f"unknown release_plan command: {raw!r}")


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
def parse_gate_stage(raw: str) -> GateStage:
    cleaned = raw.strip().lower()
    for member in GateStage:
        if member.value == cleaned:
            return member
    raise ValueError(f"unknown release gate stage: {raw!r}")


# stringly: edge
def parse_dispatch_event(raw: str) -> DispatchEvent:
    return (
        DispatchEvent.WORKFLOW_DISPATCH
        if raw.strip().lower() == DispatchEvent.WORKFLOW_DISPATCH.value
        else DispatchEvent.OTHER
    )


# stringly: edge
def parse_bool(raw: object) -> bool:
    if isinstance(raw, bool):
        return raw
    if isinstance(raw, str):
        return raw.strip().lower() == "true"
    return False


# stringly: edge
def bool_wire(value: bool) -> str:
    return "true" if value else "false"


@dataclass(frozen=True)
class OutputEntry:
    key: str
    value: str


def _is_frozen_dataclass_instance(obj: object) -> bool:
    if not dataclasses.is_dataclass(obj) or isinstance(obj, type):
        return False
    params = getattr(type(obj), "__dataclass_params__", None)
    return bool(getattr(params, "frozen", False))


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
        assert dataclasses.is_dataclass(value) and not isinstance(value, type)
        out: dict[str, JsonValue] = {}
        for field in dataclasses.fields(value):
            out[field.name] = to_plan_json_value(getattr(value, field.name))
        return out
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
class PreSmokeGatePlan:
    """Typed gate output for `auto-release.yml:pre_smoke_gate` (soldr#5607)."""

    allow_smoke: bool


@dataclass(frozen=True)
class PrePublishGatePlan:
    """Typed gate output for `auto-release.yml:pre_publish_gate` (soldr#5607)."""

    pre_publish_ok: bool
    allow_publish_github: bool
    allow_publish_pypi_base: bool
    allow_publish_npm_base: bool


@dataclass(frozen=True)
class PostGithubGatePlan:
    """Typed gate output for `auto-release.yml:post_github_gate` (soldr#5607)."""

    allow_verify_github: bool


@dataclass(frozen=True)
class PostVerifyGatePlan:
    """Typed gate output for `auto-release.yml:post_verify_gate` (soldr#5607)."""

    allow_publish_pypi: bool


@dataclass(frozen=True)
class PostPypiGatePlan:
    """Typed gate output for `auto-release.yml:post_pypi_gate` (soldr#5607)."""

    allow_smoke_dylint: bool
    allow_publish_npm: bool


@dataclass(frozen=True)
class PostPublishGatePlan:
    """Typed gate output for `auto-release.yml:post_publish_gate` (soldr#5607)."""

    allow_completeness: bool


GatePlan: TypeAlias = (
    PreSmokeGatePlan
    | PrePublishGatePlan
    | PostGithubGatePlan
    | PostVerifyGatePlan
    | PostPypiGatePlan
    | PostPublishGatePlan
)


@dataclass(frozen=True)
class RunContext:
    """GitHub Actions workflow run coordinates for diagnostic links."""

    server_url: str = ""
    repository: str = ""
    run_id: str = ""
    run_attempt: str = ""

    def run_url(self) -> str:
        base = self.server_url.strip().rstrip("/")
        repo = self.repository.strip().strip("/")
        rid = self.run_id.strip()
        if not (base and repo and rid):
            return ""
        url = f"{base}/{repo}/actions/runs/{rid}"
        attempt = self.run_attempt.strip()
        if attempt:
            return f"{url}/attempts/{attempt}"
        return url


EMPTY_RUN_CONTEXT = RunContext()


@dataclass(frozen=True)
class _BlockerDetail:
    """Typed explanation of the first blocking requirement in a release gate."""

    job: ReleaseJob
    expected_status: ExpectedStatus
    actual_status: JobResult
    explanation: str
    remediation: str


def parse_run_context(env: Mapping[str, str]) -> RunContext:
    return RunContext(
        server_url=env.get(EnvKey.GITHUB_SERVER_URL.value, "").strip(),
        repository=env.get(EnvKey.GITHUB_REPOSITORY.value, "").strip(),
        run_id=env.get(EnvKey.GITHUB_RUN_ID.value, "").strip(),
        run_attempt=env.get(EnvKey.GITHUB_RUN_ATTEMPT.value, "").strip(),
    )


def _format_run_link(run_url: str) -> str:
    return (
        run_url
        if run_url
        else "(workflow run URL unavailable — inspect GitHub Actions run jobs)"
    )


@dataclass(frozen=True)
class PublishStageDiagnosis:
    """Actionable diagnosis for `Require published Dylint smoke` (#5459)."""

    outcome: SmokeRequirementOutcome
    passed: bool
    blocking_job: ReleaseJob
    expected_status: ExpectedStatus
    actual_status: JobResult
    verification_execution: VerificationExecution
    verification_ran: bool
    summary: str
    remediation: str
    run_url: str

    def render(self) -> str:
        header = (
            "Published Dylint smoke check PASSED"
            if self.passed
            else (
                "Published Dylint smoke check FAILED "
                f"[{_smoke_outcome_wire(self.outcome)}]"
            )
        )
        ran_word = "yes" if self.verification_ran else "no"
        return "\n".join(
            (
                header,
                f"  Summary: {self.summary}",
                f"  Blocking job: {_job_wire(self.blocking_job)}",
                f"  Expected status: {_expected_status_wire(self.expected_status)}",
                f"  Actual status: {_job_result_wire(self.actual_status)}",
                (
                    f"  Artifact verification ran: {ran_word} "
                    f"({_verification_exec_wire(self.verification_execution)})"
                ),
                f"  Run link: {_format_run_link(self.run_url)}",
                f"  Next action: {self.remediation}",
            )
        )

    def render_annotation(self) -> str:
        ran_word = "yes" if self.verification_ran else "no"
        return (
            f"Require published Dylint smoke failed "
            f"[{_smoke_outcome_wire(self.outcome)}]: "
            f"blocking_job={_job_wire(self.blocking_job)} "
            f"(expected={_expected_status_wire(self.expected_status)}, "
            f"actual={_job_result_wire(self.actual_status)}); "
            f"artifact_verification_ran={ran_word}; "
            f"run={_format_run_link(self.run_url)}; "
            f"next={self.remediation}"
        )

    def render_markdown(self) -> str:
        title = (
            "### Published Dylint Smoke Gate: PASSED"
            if self.passed
            else (
                "### Published Dylint Smoke Gate: FAILED "
                f"(`{_smoke_outcome_wire(self.outcome)}`)"
            )
        )
        ran_word = "yes" if self.verification_ran else "no"
        return "\n".join(
            (
                title,
                "",
                f"- **Summary:** {self.summary}",
                f"- **Blocking job:** `{_job_wire(self.blocking_job)}`",
                f"- **Expected status:** `{_expected_status_wire(self.expected_status)}`",
                f"- **Actual status:** `{_job_result_wire(self.actual_status)}`",
                (
                    f"- **Artifact verification ran:** `{ran_word}` "
                    f"(`{_verification_exec_wire(self.verification_execution)}`)"
                ),
                f"- **Run link:** {_format_run_link(self.run_url)}",
                f"- **Next action:** {self.remediation}",
                "",
            )
        )


@dataclass(frozen=True)
class GateFlagDiagnostic:
    """Explanation for one boolean gate output emitted by `release_plan.py gate`."""

    flag: str
    allowed: bool
    blocking_job: ReleaseJob
    expected_status: ExpectedStatus
    actual_status: JobResult
    verification_execution: VerificationExecution | None
    verification_ran: bool | None
    explanation: str
    remediation: str
    run_url: str

    def render(self) -> str:
        decision = "allowed" if self.allowed else "denied"
        lines = [
            f"  {self.flag}={bool_wire(self.allowed)} ({decision}): {self.explanation}",
            f"    Blocking job: {_job_wire(self.blocking_job)}",
            f"    Expected status: {_expected_status_wire(self.expected_status)}",
            f"    Actual status: {_job_result_wire(self.actual_status)}",
        ]
        if (
            self.verification_ran is not None
            and self.verification_execution is not None
        ):
            ran_word = "yes" if self.verification_ran else "no"
            lines.append(
                f"    Artifact verification ran: {ran_word} "
                f"({_verification_exec_wire(self.verification_execution)})"
            )
        lines.append(f"    Run link: {_format_run_link(self.run_url)}")
        lines.append(f"    Next action: {self.remediation}")
        return "\n".join(lines)


@dataclass(frozen=True)
class GateEvaluation:
    """Typed outputs plus actionable per-flag diagnostics for a release gate."""

    stage: GateStage
    plan: GatePlan
    outputs: tuple[OutputEntry, ...]
    diagnostics: tuple[GateFlagDiagnostic, ...]
    smoke_diagnosis: PublishStageDiagnosis | None = None

    def to_plan_json(self) -> str:
        return serialize_typed_plan(self.plan)

    def denied_diagnostics(self) -> tuple[GateFlagDiagnostic, ...]:
        return tuple(d for d in self.diagnostics if not d.allowed)

    def render_report(self) -> str:
        sections: list[str] = []
        denied = self.denied_diagnostics()
        if denied:
            sections.append(
                f"release_plan gate ({_gate_stage_wire(self.stage)}) denials:"
            )
            sections.extend(diag.render() for diag in denied)
        if self.smoke_diagnosis is not None:
            sections.append(self.smoke_diagnosis.render())
        return "\n".join(sections)


@dataclass(frozen=True)
class BuildConcurrencyInput:
    """Eagerly parsed runner-fleet input for release compile parallelism (soldr#5465)."""

    forge_ci: bool


@dataclass(frozen=True)
class BuildConcurrencyDecision:
    """Typed release compile parallelism decision for a matrix build leg."""

    fleet: RunnerFleet
    policy: ConcurrencyPolicy
    cargo_build_jobs: int | None
    soldr_jobs: int | None

    def github_env_entries(self) -> tuple[OutputEntry, ...]:
        """Lines to append to ``GITHUB_ENV`` (omit job caps when uncapped)."""
        entries: list[OutputEntry] = [
            OutputEntry("RELEASE_BUILD_CONCURRENCY_POLICY", _policy_wire(self.policy))
        ]
        if self.cargo_build_jobs is not None:
            entries.append(
                OutputEntry(EnvKey.CARGO_BUILD_JOBS.value, str(self.cargo_build_jobs))
            )
        if self.soldr_jobs is not None:
            entries.append(OutputEntry(EnvKey.SOLDR_JOBS.value, str(self.soldr_jobs)))
        return tuple(entries)

    def output_entries(self) -> tuple[OutputEntry, ...]:
        return (
            OutputEntry("fleet", _fleet_wire(self.fleet)),
            OutputEntry("policy", _policy_wire(self.policy)),
            OutputEntry(
                "uncapped", bool_wire(self.policy is ConcurrencyPolicy.UNCAPPED)
            ),
            OutputEntry(
                "cargo_build_jobs",
                "" if self.cargo_build_jobs is None else str(self.cargo_build_jobs),
            ),
            OutputEntry(
                "soldr_jobs",
                "" if self.soldr_jobs is None else str(self.soldr_jobs),
            ),
        )


# stringly: edge
def _fleet_wire(fleet: RunnerFleet) -> str:
    return fleet.value


# stringly: edge
def _policy_wire(policy: ConcurrencyPolicy) -> str:
    return policy.value


def compute_build_concurrency(
    inp: BuildConcurrencyInput,
) -> BuildConcurrencyDecision:
    """Uncap 16-vCPU Forge Dell release runners; cap 4-vCPU hosted fallback."""
    if inp.forge_ci:
        return BuildConcurrencyDecision(
            fleet=RunnerFleet.FORGE_DELL,
            policy=ConcurrencyPolicy.UNCAPPED,
            cargo_build_jobs=None,
            soldr_jobs=None,
        )
    return BuildConcurrencyDecision(
        fleet=RunnerFleet.HOSTED,
        policy=ConcurrencyPolicy.HOSTED_CAP,
        cargo_build_jobs=HOSTED_RELEASE_BUILD_JOBS,
        soldr_jobs=HOSTED_RELEASE_BUILD_JOBS,
    )


def apply_build_concurrency(
    env: MutableMapping[str, str], decision: BuildConcurrencyDecision
) -> None:
    """Apply a ``BuildConcurrencyDecision`` to a mutable child environment."""
    if decision.cargo_build_jobs is None:
        env.pop(EnvKey.CARGO_BUILD_JOBS.value, None)
    else:
        env[EnvKey.CARGO_BUILD_JOBS.value] = str(decision.cargo_build_jobs)
    if decision.soldr_jobs is None:
        env.pop(EnvKey.SOLDR_JOBS.value, None)
    else:
        env[EnvKey.SOLDR_JOBS.value] = str(decision.soldr_jobs)


@dataclass(frozen=True)
class ReleasePlanInput:
    dry_run: bool
    should_release: bool
    should_publish_github_release: bool
    should_publish_pypi: bool
    should_publish_npm: bool
    github_release_immutable: bool
    promote_run_id: str
    npm_release_ref: str
    ref: str
    macos_arm64_runner: str
    run_advisory_macos_replay: bool = False
    commit_sha: str = ""
    event: DispatchEvent = DispatchEvent.WORKFLOW_DISPATCH


@dataclass(frozen=True)
class ReleasePlan:
    dry_run: bool
    should_release: bool
    should_publish_github_release: bool
    should_publish_pypi: bool
    should_publish_npm: bool
    github_release_immutable: bool
    promote_run_id: str
    is_npm_recovery: bool
    should_sign_windows: bool
    allow_unsigned_windows_smoke: bool
    windows_smoke_flags: str
    macos_arm64_runner: str
    run_full_ci_gate: bool
    run_build: bool
    run_build_sdist: bool
    run_smoke: bool
    run_execution_contract: bool
    run_advisory_macos_replay: bool = False
    run_pypi_preflight: bool = False
    run_promotion_gate: bool = False
    npm_release_ref: str = ""
    npm_checkout_ref: str = ""
    use_explicit_npm_release_ref: bool = False

    def to_plan_json(self) -> str:
        return serialize_typed_plan(self)

    def to_json(self) -> str:
        return self.to_plan_json()

    def output_entries(self, enriched_matrix_json: str) -> tuple[OutputEntry, ...]:
        return (
            OutputEntry("plan", self.to_plan_json()),
            OutputEntry("build_matrix", enriched_matrix_json),
        )


# stringly: edge
def _is_main_ref(ref: str) -> bool:
    return ref == "refs/heads/main"


def compute_plan(inp: ReleasePlanInput) -> ReleasePlan:
    """Compute flat release execution flags from candidate detection + inputs."""
    promote = inp.promote_run_id.strip()
    npm_ref = inp.npm_release_ref.strip()
    is_npm_recovery = bool(npm_ref)
    use_explicit_npm_ref = (
        inp.event is DispatchEvent.WORKFLOW_DISPATCH and is_npm_recovery
    )
    commit_sha = inp.commit_sha.strip()
    ref = inp.ref.strip()
    # Azure Artifact Signing OIDC federated identity trusts refs/heads/main
    # only; any non-main ref (feature-branch dispatches, PR refs, tags) fails
    # with AADSTS7002131 regardless of dry_run (#5396, #5666).
    should_sign_windows = _is_main_ref(ref)
    allow_unsigned = not should_sign_windows
    runner = inp.macos_arm64_runner.strip() or DEFAULT_MACOS_ARM64_RUNNER

    if is_npm_recovery:
        return ReleasePlan(
            dry_run=False,
            should_release=False,
            should_publish_github_release=False,
            should_publish_pypi=False,
            should_publish_npm=False,
            github_release_immutable=False,
            promote_run_id="",
            is_npm_recovery=True,
            should_sign_windows=False,
            allow_unsigned_windows_smoke=False,
            windows_smoke_flags="",
            macos_arm64_runner=runner,
            run_full_ci_gate=True,
            run_build=False,
            run_build_sdist=False,
            run_smoke=False,
            run_execution_contract=False,
            run_pypi_preflight=False,
            run_promotion_gate=False,
            npm_release_ref=npm_ref,
            npm_checkout_ref=f"refs/tags/{npm_ref}",
            use_explicit_npm_release_ref=use_explicit_npm_ref,
        )

    run_build = inp.should_release and not bool(promote)
    run_execution_contract = (
        inp.dry_run
        or inp.should_publish_github_release
        or inp.should_publish_pypi
        or inp.should_publish_npm
    )
    return ReleasePlan(
        dry_run=inp.dry_run,
        should_release=inp.should_release,
        should_publish_github_release=inp.should_publish_github_release,
        should_publish_pypi=inp.should_publish_pypi,
        should_publish_npm=inp.should_publish_npm,
        github_release_immutable=inp.github_release_immutable,
        promote_run_id=promote,
        is_npm_recovery=False,
        should_sign_windows=should_sign_windows,
        allow_unsigned_windows_smoke=allow_unsigned,
        windows_smoke_flags="--allow-unsigned" if allow_unsigned else "",
        macos_arm64_runner=runner,
        run_full_ci_gate=inp.should_release,
        run_build=run_build,
        run_build_sdist=run_build,
        run_smoke=inp.should_release,
        run_execution_contract=run_execution_contract,
        run_advisory_macos_replay=inp.should_release and inp.run_advisory_macos_replay,
        run_pypi_preflight=inp.should_publish_pypi and not inp.dry_run,
        run_promotion_gate=bool(promote),
        npm_release_ref="",
        npm_checkout_ref=commit_sha,
        use_explicit_npm_release_ref=False,
    )


@dataclass(frozen=True)
class TargetTraits:
    is_musl: bool
    is_linux_gnu: bool
    is_windows: bool
    is_darwin: bool
    is_native_arm64_musl: bool
    is_host_x64_gnu: bool


# stringly: edge
def parse_target_traits(target: str) -> TargetTraits:
    return TargetTraits(
        is_musl="musl" in target,
        is_linux_gnu="unknown-linux-gnu" in target,
        is_windows="pc-windows-msvc" in target,
        is_darwin="apple-darwin" in target,
        is_native_arm64_musl=target == "aarch64-unknown-linux-musl",
        is_host_x64_gnu=target == "x86_64-unknown-linux-gnu",
    )


@dataclass(frozen=True)
class RawMatrixRow:
    name: str
    runner: str
    target: str
    setup_target: str
    binary: str


@dataclass(frozen=True)
class EnrichedMatrixRow:
    name: str
    runner: str
    target: str
    setup_target: str
    binary: str
    is_musl: bool
    is_linux_gnu: bool
    is_windows: bool
    is_darwin: bool
    is_native_arm64_musl: bool
    sign_windows: bool
    check_glibc: bool
    stage_debug_symbols: bool
    verify_host_binary: bool
    smoke_host_wheel: bool
    release_lto: str
    release_codegen_units: str


def parse_raw_matrix_json(raw: str) -> tuple[RawMatrixRow, ...]:
    parsed: object = json.loads(raw) if raw.strip() else []
    if not isinstance(parsed, list):
        raise ValueError("build_matrix_json must be a JSON array")
    rows: list[RawMatrixRow] = []
    for item in cast(list[object], parsed):
        if not isinstance(item, dict):
            continue
        row = cast(dict[str, object], item)
        rows.append(
            RawMatrixRow(
                name=str(row.get("name", "")),
                runner=str(row.get("runner", "")),
                target=str(row.get("target", "")),
                setup_target=str(row.get("setup_target", "")),
                binary=str(row.get("binary", "")),
            )
        )
    return tuple(rows)


def enrich_build_matrix(
    raw_matrix: Sequence[RawMatrixRow], *, should_sign_windows: bool
) -> tuple[EnrichedMatrixRow, ...]:
    """Attach typed per-target booleans so build steps drop negative target chains."""
    enriched: list[EnrichedMatrixRow] = []
    for row in raw_matrix:
        traits = parse_target_traits(row.target)
        enriched.append(
            EnrichedMatrixRow(
                name=row.name,
                runner=row.runner,
                target=row.target,
                setup_target=row.setup_target,
                binary=row.binary,
                is_musl=traits.is_musl,
                is_linux_gnu=traits.is_linux_gnu,
                is_windows=traits.is_windows,
                is_darwin=traits.is_darwin,
                is_native_arm64_musl=traits.is_native_arm64_musl,
                sign_windows=traits.is_windows and should_sign_windows,
                check_glibc=traits.is_linux_gnu,
                stage_debug_symbols=not traits.is_windows,
                verify_host_binary=traits.is_host_x64_gnu,
                smoke_host_wheel=traits.is_host_x64_gnu,
                release_lto="false" if traits.is_windows else "thin",
                release_codegen_units="16" if traits.is_windows else "1",
            )
        )
    return tuple(enriched)


@dataclass(frozen=True)
class NeedEntry:
    job_id: str
    result: JobResult
    outputs: tuple[OutputEntry, ...] = ()


# stringly: edge
def _find_entry_output_bool(outputs: tuple[OutputEntry, ...], key: str) -> bool:
    plan_raw = ""
    for out in outputs:
        if out.key == key:
            return parse_bool(out.value)
        if out.key == "plan":
            plan_raw = out.value
    if not plan_raw:
        return False
    try:
        parsed: object = json.loads(plan_raw)
    except ValueError:
        return False
    if isinstance(parsed, dict):
        return parse_bool(cast(dict[str, object], parsed).get(key))
    return False


@dataclass(frozen=True)
class ParsedNeeds:
    entries: tuple[NeedEntry, ...] = ()

    def result(self, job_id: str) -> JobResult:
        for entry in self.entries:
            if entry.job_id == job_id:
                return entry.result
        return JobResult.MISSING

    def output_bool(self, job_id: str, key: str) -> bool:
        for entry in self.entries:
            if entry.job_id == job_id:
                return _find_entry_output_bool(entry.outputs, key)
        return False

    def any_cancelled(self) -> bool:
        return any(entry.result is JobResult.CANCELLED for entry in self.entries)


@dataclass(frozen=True)
class GateInputs:
    """Normalized inputs for `release_plan.py gate`."""

    plan: ReleasePlan
    needs: ParsedNeeds
    event: DispatchEvent
    force_pypi_publish: bool
    cancelled: bool

    def result(self, job_id: str) -> JobResult:
        return self.needs.result(job_id)

    def output_bool(self, job_id: str, key: str) -> bool:
        return self.needs.output_bool(job_id, key)

    def any_cancelled(self) -> bool:
        return self.cancelled or self.needs.any_cancelled()


class _RawReleasePlanPayload(TypedDict, total=False):
    dry_run: bool | str
    should_release: bool | str
    should_publish_github_release: bool | str
    should_publish_pypi: bool | str
    should_publish_npm: bool | str
    github_release_immutable: bool | str
    promote_run_id: str | None
    is_npm_recovery: bool | str
    should_sign_windows: bool | str
    allow_unsigned_windows_smoke: bool | str
    macos_arm64_runner: str | None
    run_pypi_preflight: bool | str
    run_promotion_gate: bool | str
    npm_release_ref: str | None
    npm_checkout_ref: str | None
    use_explicit_npm_release_ref: bool | str


def _plan_from_json(raw: str) -> ReleasePlan:
    data: object = json.loads(raw) if raw.strip() else {}
    if not isinstance(data, dict):
        data = {}
    obj = cast(_RawReleasePlanPayload, data)
    return ReleasePlan(
        dry_run=parse_bool(obj.get("dry_run", False)),
        should_release=parse_bool(obj.get("should_release", False)),
        should_publish_github_release=parse_bool(
            obj.get("should_publish_github_release", False)
        ),
        should_publish_pypi=parse_bool(obj.get("should_publish_pypi", False)),
        should_publish_npm=parse_bool(obj.get("should_publish_npm", False)),
        github_release_immutable=parse_bool(obj.get("github_release_immutable", False)),
        promote_run_id=str(obj.get("promote_run_id") or "").strip(),
        is_npm_recovery=parse_bool(obj.get("is_npm_recovery", False)),
        should_sign_windows=parse_bool(obj.get("should_sign_windows", False)),
        allow_unsigned_windows_smoke=parse_bool(
            obj.get("allow_unsigned_windows_smoke", False)
        ),
        windows_smoke_flags=(
            "--allow-unsigned"
            if parse_bool(obj.get("allow_unsigned_windows_smoke", False))
            else ""
        ),
        macos_arm64_runner=(
            str(obj.get("macos_arm64_runner") or "").strip()
            or DEFAULT_MACOS_ARM64_RUNNER
        ),
        run_full_ci_gate=False,
        run_build=False,
        run_build_sdist=False,
        run_smoke=False,
        run_execution_contract=False,
        run_pypi_preflight=parse_bool(obj.get("run_pypi_preflight", False)),
        run_promotion_gate=parse_bool(obj.get("run_promotion_gate", False)),
        npm_release_ref=str(obj.get("npm_release_ref") or "").strip(),
        npm_checkout_ref=str(obj.get("npm_checkout_ref") or "").strip(),
        use_explicit_npm_release_ref=parse_bool(
            obj.get("use_explicit_npm_release_ref", False)
        ),
    )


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


def _build_artifact_ready(result: JobResult, promote_run_id: str) -> bool:
    return result is JobResult.SUCCESS or (
        result is JobResult.SKIPPED and bool(promote_run_id)
    )


def _has_need(needs: ParsedNeeds, job: ReleaseJob) -> bool:
    wire = _job_wire(job)
    return any(entry.job_id == wire for entry in needs.entries)


def _need_result(inp: GateInputs, job: ReleaseJob) -> JobResult:
    return inp.result(_job_wire(job))


def _need_output_bool(inp: GateInputs, job: ReleaseJob, key: str) -> bool:
    return inp.output_bool(_job_wire(job), key)


def _upstream_failure_remediation(job: ReleaseJob) -> str:
    match job:
        case ReleaseJob.PUBLISH_PYPI:
            return (
                "Inspect the failed 'publish-pypi' job logs (size preflight, "
                "PyPI OIDC upload, or wheel visibility poll), resolve the PyPI "
                "publish error, and re-dispatch the release so "
                "'smoke-published-dylint' can verify the published wheel."
            )
        case ReleaseJob.VERIFY_GITHUB_RELEASE:
            return (
                "Inspect the failed 'verify_github_release' job logs for missing "
                "or mismatched GitHub Release assets, repair the release assets, "
                "and re-dispatch the release."
            )
        case ReleaseJob.PUBLISH:
            return (
                "Inspect the failed 'publish' job logs for GitHub Release "
                "creation or asset upload errors, fix the failure, and "
                "re-dispatch the release."
            )
        case ReleaseJob.PRE_PUBLISH_GATE | ReleaseJob.PREPARE:
            return (
                f"Inspect the '{_job_wire(job)}' job logs and upstream build/smoke "
                "lanes to see which pre-publish requirement failed before "
                "publication."
            )
        case _:
            return (
                f"Inspect the '{_job_wire(job)}' job logs in the workflow run, "
                "resolve the upstream failure, and re-dispatch the release."
            )


def _smoke_diag(
    *,
    outcome: SmokeRequirementOutcome,
    passed: bool,
    blocking_job: ReleaseJob,
    expected_status: ExpectedStatus,
    actual_status: JobResult,
    verification_execution: VerificationExecution,
    verification_ran: bool,
    summary: str,
    remediation: str,
    run_url: str,
) -> PublishStageDiagnosis:
    return PublishStageDiagnosis(
        outcome=outcome,
        passed=passed,
        blocking_job=blocking_job,
        expected_status=expected_status,
        actual_status=actual_status,
        verification_execution=verification_execution,
        verification_ran=verification_ran,
        summary=summary,
        remediation=remediation,
        run_url=run_url,
    )


def _find_upstream_smoke_blocker(
    inp: GateInputs, smoke_res: JobResult, run_url: str
) -> PublishStageDiagnosis | None:
    for job in (
        ReleaseJob.PREPARE,
        ReleaseJob.PRE_PUBLISH_GATE,
        ReleaseJob.PUBLISH,
        ReleaseJob.VERIFY_GITHUB_RELEASE,
        ReleaseJob.PUBLISH_PYPI,
    ):
        res = _need_result(inp, job)
        if res in (JobResult.FAILURE, JobResult.CANCELLED):
            return _smoke_diag(
                outcome=SmokeRequirementOutcome.UPSTREAM_PUBLISH_FAILED,
                passed=False,
                blocking_job=job,
                expected_status=ExpectedStatus.SUCCESS,
                actual_status=res,
                verification_execution=VerificationExecution.DID_NOT_RUN,
                verification_ran=False,
                summary=(
                    f"Upstream publish stage '{_job_wire(job)}' ended with "
                    f"'{_job_result_wire(res)}' (expected: success), preventing "
                    f"'smoke-published-dylint' from running (smoke status: "
                    f"{_job_result_wire(smoke_res)}). Artifact verification did "
                    "not run."
                ),
                remediation=_upstream_failure_remediation(job),
                run_url=run_url,
            )

    if _has_need(inp.needs, ReleaseJob.PRE_PUBLISH_GATE) and not inp.output_bool(
        _job_wire(ReleaseJob.PRE_PUBLISH_GATE), "pre_publish_ok"
    ):
        return _smoke_diag(
            outcome=SmokeRequirementOutcome.UPSTREAM_PUBLISH_FAILED,
            passed=False,
            blocking_job=ReleaseJob.PRE_PUBLISH_GATE,
            expected_status=ExpectedStatus.PRE_PUBLISH_OK_TRUE,
            actual_status=_need_result(inp, ReleaseJob.PRE_PUBLISH_GATE),
            verification_execution=VerificationExecution.DID_NOT_RUN,
            verification_ran=False,
            summary=(
                "Pre-publish gate denied publication (pre_publish_ok=false), "
                "preventing 'smoke-published-dylint' from running. Artifact "
                "verification did not run."
            ),
            remediation=_upstream_failure_remediation(ReleaseJob.PRE_PUBLISH_GATE),
            run_url=run_url,
        )

    plan = inp.plan
    skipped_stage_checks = (
        (
            plan.should_publish_github_release
            and _need_result(inp, ReleaseJob.PUBLISH) is JobResult.SKIPPED,
            ReleaseJob.PUBLISH,
            "Upstream publish stage 'publish' was skipped even though GitHub Release publication was planned, preventing 'smoke-published-dylint' from running. Artifact verification did not run.",
            "Inspect 'pre_publish_gate' outputs (allow_publish_github) and the 'publish' job condition in .github/workflows/auto-release.yml.",
        ),
        (
            _need_result(inp, ReleaseJob.PUBLISH) is JobResult.SUCCESS
            and _need_result(inp, ReleaseJob.VERIFY_GITHUB_RELEASE)
            is JobResult.SKIPPED,
            ReleaseJob.VERIFY_GITHUB_RELEASE,
            "Upstream stage 'verify_github_release' was skipped after 'publish' succeeded, preventing PyPI publication and 'smoke-published-dylint' from running. Artifact verification did not run.",
            "Inspect 'post_github_gate' outputs (allow_verify_github) and 'verify_github_release' in .github/workflows/auto-release.yml.",
        ),
        (
            plan.should_publish_pypi
            and _need_result(inp, ReleaseJob.PUBLISH_PYPI) is JobResult.SKIPPED,
            ReleaseJob.PUBLISH_PYPI,
            "Upstream publish stage 'publish-pypi' was skipped even though PyPI publication was planned, preventing 'smoke-published-dylint' from running. Artifact verification did not run.",
            "Inspect 'post_verify_gate' outputs (allow_publish_pypi) and 'verify_github_release' (or pass force_pypi_publish=true for an immutable GitHub Release recovery) so PyPI publishes and 'smoke-published-dylint' can run.",
        ),
    )
    for matched, job, summary, remediation in skipped_stage_checks:
        if matched:
            return _smoke_diag(
                outcome=SmokeRequirementOutcome.UPSTREAM_PUBLISH_FAILED,
                passed=False,
                blocking_job=job,
                expected_status=ExpectedStatus.SUCCESS,
                actual_status=JobResult.SKIPPED,
                verification_execution=VerificationExecution.DID_NOT_RUN,
                verification_ran=False,
                summary=summary,
                remediation=remediation,
                run_url=run_url,
            )
    return None


def diagnose_published_dylint_smoke(
    inp: GateInputs, *, run_context: RunContext = EMPTY_RUN_CONTEXT
) -> PublishStageDiagnosis:
    """Distinguish upstream publish failure, skipped smoke, failed smoke, and pass (#5459)."""
    run_url = run_context.run_url()
    smoke_res = _need_result(inp, ReleaseJob.SMOKE_PUBLISHED_DYLINT)

    if smoke_res is JobResult.SUCCESS:
        return _smoke_diag(
            outcome=SmokeRequirementOutcome.SMOKE_PASSED,
            passed=True,
            blocking_job=ReleaseJob.NONE,
            expected_status=ExpectedStatus.SUCCESS,
            actual_status=JobResult.SUCCESS,
            verification_execution=VerificationExecution.RAN_AND_PASSED,
            verification_ran=True,
            summary="Published Dylint smoke passed: 'smoke-published-dylint' ran and verified the published PyPI artifact.",
            remediation="Proceed to verify every public release surface in 'release-completeness'.",
            run_url=run_url,
        )
    if smoke_res is JobResult.FAILURE:
        return _smoke_diag(
            outcome=SmokeRequirementOutcome.SMOKE_FAILED,
            passed=False,
            blocking_job=ReleaseJob.SMOKE_PUBLISHED_DYLINT,
            expected_status=ExpectedStatus.SUCCESS,
            actual_status=JobResult.FAILURE,
            verification_execution=VerificationExecution.RAN_AND_FAILED,
            verification_ran=True,
            summary="Published Dylint artifact verification ran and failed in 'smoke-published-dylint' (expected: success, actual: failure).",
            remediation="Inspect the 'smoke-published-dylint' job log and uploaded artifact 'smoke-published-dylint-windows-x64-log', fix the published Dylint/nightly regression, and re-run the release.",
            run_url=run_url,
        )
    if smoke_res is JobResult.CANCELLED:
        return _smoke_diag(
            outcome=SmokeRequirementOutcome.SMOKE_CANCELLED,
            passed=False,
            blocking_job=ReleaseJob.SMOKE_PUBLISHED_DYLINT,
            expected_status=ExpectedStatus.SUCCESS,
            actual_status=JobResult.CANCELLED,
            verification_execution=VerificationExecution.DID_NOT_COMPLETE_CANCELLED,
            verification_ran=False,
            summary="Published Dylint smoke job 'smoke-published-dylint' was cancelled before artifact verification could complete.",
            remediation="Check why the workflow or 'smoke-published-dylint' was cancelled and re-run verification before treating the release as complete.",
            run_url=run_url,
        )

    upstream = _find_upstream_smoke_blocker(inp, smoke_res, run_url)
    if upstream is not None:
        return upstream

    return _smoke_diag(
        outcome=SmokeRequirementOutcome.SMOKE_SKIPPED,
        passed=False,
        blocking_job=ReleaseJob.SMOKE_PUBLISHED_DYLINT,
        expected_status=ExpectedStatus.SUCCESS,
        actual_status=smoke_res,
        verification_execution=VerificationExecution.DID_NOT_RUN,
        verification_ran=False,
        summary=(
            f"Published Dylint smoke 'smoke-published-dylint' did not run "
            f"(expected: success, actual: {_job_result_wire(smoke_res)}) even "
            "though upstream publication did not fail. Artifact verification "
            "did not run."
        ),
        remediation=(
            "Inspect 'post_pypi_gate' outputs (allow_smoke_dylint) and the "
            "'smoke-published-dylint' job condition in "
            ".github/workflows/auto-release.yml to determine why smoke was "
            "skipped, then re-run verification before treating the release as "
            "complete."
        ),
        run_url=run_url,
    )


def _allowed_flag_diag(
    flag: str,
    explanation: str,
    run_url: str,
    *,
    verification_ran: bool | None = None,
    verification_execution: VerificationExecution | None = None,
) -> GateFlagDiagnostic:
    return GateFlagDiagnostic(
        flag=flag,
        allowed=True,
        blocking_job=ReleaseJob.NONE,
        expected_status=ExpectedStatus.SUCCESS,
        actual_status=JobResult.SUCCESS,
        verification_execution=verification_execution,
        verification_ran=verification_ran,
        explanation=explanation,
        remediation="None required; gate allowed execution.",
        run_url=run_url,
    )


def _denied_flag_diag(
    flag: str,
    blocker: _BlockerDetail,
    run_url: str,
    *,
    verification_ran: bool | None = None,
    verification_execution: VerificationExecution | None = None,
) -> GateFlagDiagnostic:
    return GateFlagDiagnostic(
        flag=flag,
        allowed=False,
        blocking_job=blocker.job,
        expected_status=blocker.expected_status,
        actual_status=blocker.actual_status,
        verification_execution=verification_execution,
        verification_ran=verification_ran,
        explanation=blocker.explanation,
        remediation=blocker.remediation,
        run_url=run_url,
    )


def _first_pre_publish_blocker(inp: GateInputs) -> _BlockerDetail:
    plan = inp.plan
    if inp.any_cancelled():
        return _BlockerDetail(
            ReleaseJob.WORKFLOW,
            ExpectedStatus.NOT_CANCELLED,
            JobResult.CANCELLED,
            "Workflow or an upstream job was cancelled.",
            "Re-dispatch the release after confirming why the run was cancelled.",
        )
    if plan.is_npm_recovery:
        return _BlockerDetail(
            ReleaseJob.PREPARE,
            ExpectedStatus.NOT_NPM_RECOVERY,
            _need_result(inp, ReleaseJob.PREPARE),
            "Run is in npm-only recovery mode (npm_release_ref set).",
            "Use a normal release dispatch without npm_release_ref to publish all surfaces.",
        )
    if not plan.should_release:
        return _BlockerDetail(
            ReleaseJob.PREPARE,
            ExpectedStatus.RELEASE_ENABLED,
            _need_result(inp, ReleaseJob.PREPARE),
            "Release candidate detection set should_release=false.",
            "Inspect 'prepare' logs for why no release was scheduled.",
        )
    for job in (ReleaseJob.PREPARE, ReleaseJob.FULL_CI_GATE):
        res = _need_result(inp, job)
        if res is not JobResult.SUCCESS:
            return _BlockerDetail(
                job,
                ExpectedStatus.SUCCESS,
                res,
                f"Required upstream job '{_job_wire(job)}' ended with '{_job_result_wire(res)}'.",
                f"Inspect '{_job_wire(job)}' logs, fix the failure, and re-run.",
            )
    for job in (ReleaseJob.BUILD, ReleaseJob.BUILD_SDIST):
        res = _need_result(inp, job)
        if not _build_artifact_ready(res, plan.promote_run_id):
            expected = (
                ExpectedStatus.SUCCESS_OR_SKIPPED_WITH_PROMOTE
                if plan.promote_run_id
                else ExpectedStatus.SUCCESS
            )
            return _BlockerDetail(
                job,
                expected,
                res,
                f"Artifact build job '{_job_wire(job)}' ended with '{_job_result_wire(res)}'.",
                f"Inspect '{_job_wire(job)}' logs, fix the build failure, and re-run.",
            )
    for job in (
        ReleaseJob.SMOKE_MACOS_X64,
        ReleaseJob.SMOKE_MACOS_ARM64,
        ReleaseJob.SMOKE_WINDOWS,
        ReleaseJob.RELEASE_EXECUTION_CONTRACT,
    ):
        res = _need_result(inp, job)
        if res is not JobResult.SUCCESS:
            return _BlockerDetail(
                job,
                ExpectedStatus.SUCCESS,
                res,
                f"Pre-publish verification job '{_job_wire(job)}' ended with '{_job_result_wire(res)}'.",
                f"Inspect '{_job_wire(job)}' logs, resolve the verification failure, and re-run.",
            )
    return _BlockerDetail(
        ReleaseJob.NONE,
        ExpectedStatus.SUCCESS,
        JobResult.SUCCESS,
        "All pre-publish requirements satisfied.",
        "None required.",
    )


def _after_pypi_blocker(
    flag: str,
    inp: GateInputs,
    *,
    pre_publish_ok: bool,
    pypi_ready: bool,
    github_ok_for_npm: bool,
    for_smoke: bool,
) -> _BlockerDetail:
    plan = inp.plan
    prep_res = _need_result(inp, ReleaseJob.PREPARE)
    if inp.any_cancelled():
        return _BlockerDetail(
            ReleaseJob.WORKFLOW,
            ExpectedStatus.NOT_CANCELLED,
            JobResult.CANCELLED,
            "Workflow or an upstream job was cancelled.",
            "Inspect the cancelled run and re-dispatch when ready.",
        )
    if plan.dry_run:
        return _BlockerDetail(
            ReleaseJob.PREPARE,
            ExpectedStatus.NOT_DRY_RUN,
            prep_res,
            "Dry-run mode disables post-publish verification and publication.",
            "Dispatch a non-dry-run release to publish and smoke-test live artifacts.",
        )
    if for_smoke and not plan.should_release:
        return _BlockerDetail(
            ReleaseJob.PREPARE,
            ExpectedStatus.RELEASE_ENABLED,
            prep_res,
            "should_release=false; published Dylint smoke does not run.",
            "Inspect 'prepare' logs if a release was expected.",
        )
    if not pre_publish_ok and not plan.is_npm_recovery:
        return _BlockerDetail(
            ReleaseJob.PRE_PUBLISH_GATE,
            ExpectedStatus.PRE_PUBLISH_OK_TRUE,
            _need_result(inp, ReleaseJob.PRE_PUBLISH_GATE),
            "pre_publish_gate reported pre_publish_ok=false.",
            _upstream_failure_remediation(ReleaseJob.PRE_PUBLISH_GATE),
        )
    if not for_smoke and not plan.is_npm_recovery and not plan.should_publish_npm:
        return _BlockerDetail(
            ReleaseJob.PREPARE,
            ExpectedStatus.SURFACE_ENABLED,
            prep_res,
            "should_publish_npm=false (npm version already published or disabled).",
            "No npm publish needed unless recovering via npm_release_ref.",
        )
    if not pypi_ready:
        pypi_res = _need_result(inp, ReleaseJob.PUBLISH_PYPI)
        return _BlockerDetail(
            ReleaseJob.PUBLISH_PYPI,
            ExpectedStatus.PYPI_READY,
            pypi_res,
            f"Upstream PyPI stage 'publish-pypi' ended with '{_job_result_wire(pypi_res)}', blocking '{flag}'.",
            _upstream_failure_remediation(ReleaseJob.PUBLISH_PYPI),
        )
    if not for_smoke and not github_ok_for_npm:
        verify_res = _need_result(inp, ReleaseJob.VERIFY_GITHUB_RELEASE)
        return _BlockerDetail(
            ReleaseJob.VERIFY_GITHUB_RELEASE,
            ExpectedStatus.SUCCESS,
            verify_res,
            f"'verify_github_release' ended with '{_job_result_wire(verify_res)}' and release is not marked immutable.",
            _upstream_failure_remediation(ReleaseJob.VERIFY_GITHUB_RELEASE),
        )
    return _BlockerDetail(
        ReleaseJob.PREPARE,
        ExpectedStatus.SUCCESS,
        prep_res,
        f"Gate denied '{flag}' due to unmet release preconditions.",
        "Inspect upstream gate outputs and job logs in the workflow run.",
    )


def _eval_pre_smoke(inp: GateInputs, run_url: str) -> GateEvaluation:
    plan = inp.plan
    allow_smoke = (
        not inp.any_cancelled()
        and not plan.is_npm_recovery
        and plan.should_release
        and _need_result(inp, ReleaseJob.PREPARE) is JobResult.SUCCESS
        and _need_result(inp, ReleaseJob.FULL_CI_GATE) is JobResult.SUCCESS
        and _build_artifact_ready(
            _need_result(inp, ReleaseJob.BUILD), plan.promote_run_id
        )
        and _build_artifact_ready(
            _need_result(inp, ReleaseJob.BUILD_SDIST), plan.promote_run_id
        )
    )
    diag = (
        _allowed_flag_diag(
            "allow_smoke", "All pre-smoke prerequisites passed.", run_url
        )
        if allow_smoke
        else _denied_flag_diag(
            "allow_smoke",
            _first_pre_publish_blocker(inp),
            run_url,
            verification_ran=False,
            verification_execution=VerificationExecution.DID_NOT_RUN,
        )
    )
    return GateEvaluation(
        stage=GateStage.PRE_SMOKE,
        plan=PreSmokeGatePlan(allow_smoke=allow_smoke),
        outputs=(OutputEntry("allow_smoke", bool_wire(allow_smoke)),),
        diagnostics=(diag,),
    )


def _eval_pre_publish(inp: GateInputs, run_url: str) -> GateEvaluation:
    plan = inp.plan
    cancelled = inp.any_cancelled()
    build_ok = _build_artifact_ready(
        _need_result(inp, ReleaseJob.BUILD), plan.promote_run_id
    )
    sdist_ok = _build_artifact_ready(
        _need_result(inp, ReleaseJob.BUILD_SDIST), plan.promote_run_id
    )
    smokes_ok = (
        _need_result(inp, ReleaseJob.SMOKE_MACOS_X64) is JobResult.SUCCESS
        and _need_result(inp, ReleaseJob.SMOKE_MACOS_ARM64) is JobResult.SUCCESS
        and _need_result(inp, ReleaseJob.SMOKE_WINDOWS) is JobResult.SUCCESS
    )
    pre_publish_ok = (
        not cancelled
        and not plan.is_npm_recovery
        and plan.should_release
        and _need_result(inp, ReleaseJob.PREPARE) is JobResult.SUCCESS
        and _need_result(inp, ReleaseJob.FULL_CI_GATE) is JobResult.SUCCESS
        and build_ok
        and sdist_ok
        and smokes_ok
        and _need_result(inp, ReleaseJob.RELEASE_EXECUTION_CONTRACT)
        is JobResult.SUCCESS
    )
    allow_publish_github = (
        pre_publish_ok and not plan.dry_run and plan.should_publish_github_release
    )
    allow_publish_pypi_base = (
        pre_publish_ok and not plan.dry_run and plan.should_publish_pypi
    )
    npm_recovery_ready = (
        plan.is_npm_recovery
        and _need_result(inp, ReleaseJob.PREPARE) is JobResult.SUCCESS
        and _need_result(inp, ReleaseJob.FULL_CI_GATE) is JobResult.SUCCESS
    )
    allow_publish_npm_base = not cancelled and (
        npm_recovery_ready
        or (pre_publish_ok and not plan.dry_run and plan.should_publish_npm)
    )
    outputs = (
        OutputEntry("pre_publish_ok", bool_wire(pre_publish_ok)),
        OutputEntry("allow_publish_github", bool_wire(allow_publish_github)),
        OutputEntry("allow_publish_pypi_base", bool_wire(allow_publish_pypi_base)),
        OutputEntry("allow_publish_npm_base", bool_wire(allow_publish_npm_base)),
    )
    blocker = _first_pre_publish_blocker(inp)
    prep_res = _need_result(inp, ReleaseJob.PREPARE)
    dry_blocker = _BlockerDetail(
        ReleaseJob.PREPARE,
        ExpectedStatus.NOT_DRY_RUN,
        prep_res,
        "Dry-run mode disables publication.",
        "Run without dry_run=true to publish.",
    )
    diags: list[GateFlagDiagnostic] = []
    for flag_name, allowed_flag in (
        ("pre_publish_ok", pre_publish_ok),
        ("allow_publish_github", allow_publish_github),
        ("allow_publish_pypi_base", allow_publish_pypi_base),
        ("allow_publish_npm_base", allow_publish_npm_base),
    ):
        if allowed_flag:
            diags.append(
                _allowed_flag_diag(flag_name, "Pre-publish requirements met.", run_url)
            )
        elif not pre_publish_ok:
            diags.append(_denied_flag_diag(flag_name, blocker, run_url))
        elif plan.dry_run:
            diags.append(_denied_flag_diag(flag_name, dry_blocker, run_url))
        else:
            surface_blocker = _BlockerDetail(
                ReleaseJob.PREPARE,
                ExpectedStatus.SURFACE_ENABLED,
                prep_res,
                f"Release plan did not enable '{flag_name}'.",
                "No publication needed for this already-published or disabled surface.",
            )
            diags.append(_denied_flag_diag(flag_name, surface_blocker, run_url))
    return GateEvaluation(
        stage=GateStage.PRE_PUBLISH,
        plan=PrePublishGatePlan(
            pre_publish_ok=pre_publish_ok,
            allow_publish_github=allow_publish_github,
            allow_publish_pypi_base=allow_publish_pypi_base,
            allow_publish_npm_base=allow_publish_npm_base,
        ),
        outputs=outputs,
        diagnostics=tuple(diags),
    )


def _eval_after_github(inp: GateInputs, run_url: str) -> GateEvaluation:
    # soldr#5396 (run 51879679274): verify_github_release runs ONLY when
    # publish actually succeeded — never when publish was skipped.
    cancelled = inp.any_cancelled()
    allow_verify_github = (
        not cancelled
        and not inp.plan.dry_run
        and _need_result(inp, ReleaseJob.PUBLISH) is JobResult.SUCCESS
    )
    if allow_verify_github:
        diag = _allowed_flag_diag(
            "allow_verify_github",
            "GitHub Release published; asset verification allowed.",
            run_url,
        )
    else:
        if cancelled:
            blocker = _BlockerDetail(
                ReleaseJob.WORKFLOW,
                ExpectedStatus.NOT_CANCELLED,
                JobResult.CANCELLED,
                "Workflow was cancelled before GitHub Release verification.",
                "Inspect cancellation cause and re-dispatch.",
            )
        elif inp.plan.dry_run:
            blocker = _BlockerDetail(
                ReleaseJob.PREPARE,
                ExpectedStatus.NOT_DRY_RUN,
                _need_result(inp, ReleaseJob.PREPARE),
                "Dry-run mode skips GitHub Release asset verification.",
                "Dispatch a non-dry-run release to publish and verify GitHub assets.",
            )
        else:
            pub_res = _need_result(inp, ReleaseJob.PUBLISH)
            blocker = _BlockerDetail(
                ReleaseJob.PUBLISH,
                ExpectedStatus.SUCCESS,
                pub_res,
                f"'publish' ended with '{_job_result_wire(pub_res)}'; 'verify_github_release' will not run.",
                _upstream_failure_remediation(ReleaseJob.PUBLISH),
            )
        diag = _denied_flag_diag(
            "allow_verify_github",
            blocker,
            run_url,
            verification_ran=False,
            verification_execution=VerificationExecution.DID_NOT_RUN,
        )
    return GateEvaluation(
        stage=GateStage.AFTER_GITHUB,
        plan=PostGithubGatePlan(allow_verify_github=allow_verify_github),
        outputs=(OutputEntry("allow_verify_github", bool_wire(allow_verify_github)),),
        diagnostics=(diag,),
    )


def _after_verify_blocker(inp: GateInputs, *, pre_publish_ok: bool) -> _BlockerDetail:
    plan = inp.plan
    if inp.any_cancelled():
        return _BlockerDetail(
            ReleaseJob.WORKFLOW,
            ExpectedStatus.NOT_CANCELLED,
            JobResult.CANCELLED,
            "Workflow was cancelled before PyPI publication.",
            "Re-dispatch after confirming cancellation reason.",
        )
    if plan.dry_run:
        return _BlockerDetail(
            ReleaseJob.PREPARE,
            ExpectedStatus.NOT_DRY_RUN,
            _need_result(inp, ReleaseJob.PREPARE),
            "Dry-run mode disables PyPI publication.",
            "Dispatch a non-dry-run release to publish to PyPI.",
        )
    if not pre_publish_ok:
        return _BlockerDetail(
            ReleaseJob.PRE_PUBLISH_GATE,
            ExpectedStatus.PRE_PUBLISH_OK_TRUE,
            _need_result(inp, ReleaseJob.PRE_PUBLISH_GATE),
            "pre_publish_gate reported pre_publish_ok=false.",
            _upstream_failure_remediation(ReleaseJob.PRE_PUBLISH_GATE),
        )
    if not plan.should_publish_pypi:
        return _BlockerDetail(
            ReleaseJob.PREPARE,
            ExpectedStatus.SURFACE_ENABLED,
            _need_result(inp, ReleaseJob.PREPARE),
            "should_publish_pypi=false (already published or disabled).",
            "No PyPI upload required for this release.",
        )
    verify_res = _need_result(inp, ReleaseJob.VERIFY_GITHUB_RELEASE)
    remediation = (
        "Pass force_pypi_publish=true on workflow_dispatch if recovering PyPI for an already-immutable GitHub Release; otherwise inspect 'verify_github_release' logs."
        if plan.github_release_immutable
        else _upstream_failure_remediation(ReleaseJob.VERIFY_GITHUB_RELEASE)
    )
    return _BlockerDetail(
        ReleaseJob.VERIFY_GITHUB_RELEASE,
        ExpectedStatus.GITHUB_READY,
        verify_res,
        f"'verify_github_release' ended with '{_job_result_wire(verify_res)}' and forced immutable recovery was not enabled.",
        remediation,
    )


def _eval_after_verify(inp: GateInputs, run_url: str) -> GateEvaluation:
    plan = inp.plan
    pre_publish_ok = _need_output_bool(
        inp, ReleaseJob.PRE_PUBLISH_GATE, "pre_publish_ok"
    )
    forced_immutable_recovery = (
        plan.github_release_immutable
        and inp.event is DispatchEvent.WORKFLOW_DISPATCH
        and inp.force_pypi_publish
    )
    github_ready = (
        _need_result(inp, ReleaseJob.VERIFY_GITHUB_RELEASE) is JobResult.SUCCESS
        or forced_immutable_recovery
    )
    allow_publish_pypi = (
        not inp.any_cancelled()
        and not plan.dry_run
        and pre_publish_ok
        and plan.should_publish_pypi
        and github_ready
    )
    diag = (
        _allowed_flag_diag(
            "allow_publish_pypi",
            "GitHub Release verified; PyPI publication allowed.",
            run_url,
        )
        if allow_publish_pypi
        else _denied_flag_diag(
            "allow_publish_pypi",
            _after_verify_blocker(inp, pre_publish_ok=pre_publish_ok),
            run_url,
        )
    )
    return GateEvaluation(
        stage=GateStage.AFTER_VERIFY,
        plan=PostVerifyGatePlan(allow_publish_pypi=allow_publish_pypi),
        outputs=(OutputEntry("allow_publish_pypi", bool_wire(allow_publish_pypi)),),
        diagnostics=(diag,),
    )


def _eval_after_pypi(inp: GateInputs, run_url: str) -> GateEvaluation:
    plan = inp.plan
    cancelled = inp.any_cancelled()
    pre_publish_ok = _need_output_bool(
        inp, ReleaseJob.PRE_PUBLISH_GATE, "pre_publish_ok"
    )
    pypi_res = _need_result(inp, ReleaseJob.PUBLISH_PYPI)
    # soldr#5396 (run 51879679274): never poll PyPI for an unpublished
    # version when publish-pypi was skipped because upstream failed.
    pypi_ready = pypi_res is JobResult.SUCCESS or (
        pypi_res is JobResult.SKIPPED
        and not plan.should_publish_pypi
        and pre_publish_ok
    )
    allow_smoke_dylint = (
        not cancelled and not plan.dry_run and plan.should_release and pypi_ready
    )
    npm_recovery_ok = (
        plan.is_npm_recovery
        and _need_result(inp, ReleaseJob.PREPARE) is JobResult.SUCCESS
        and _need_result(inp, ReleaseJob.FULL_CI_GATE) is JobResult.SUCCESS
    )
    # soldr#5396: enforce pre_publish_ok (ALL 3 smokes + sdist + build +
    # execution contract) before normal npm publication to prevent
    # split-brain npm publishes when Windows/Intel smoke fails.
    github_ok_for_npm = (
        _need_result(inp, ReleaseJob.VERIFY_GITHUB_RELEASE) is JobResult.SUCCESS
        or plan.github_release_immutable
    )
    npm_normal_ok = (
        pre_publish_ok
        and not plan.dry_run
        and plan.should_publish_npm
        and github_ok_for_npm
        and pypi_ready
    )
    allow_publish_npm = not cancelled and (npm_recovery_ok or npm_normal_ok)
    smoke_diag = (
        _allowed_flag_diag(
            "allow_smoke_dylint",
            "PyPI wheels are ready; published Dylint smoke allowed.",
            run_url,
        )
        if allow_smoke_dylint
        else _denied_flag_diag(
            "allow_smoke_dylint",
            _after_pypi_blocker(
                "allow_smoke_dylint",
                inp,
                pre_publish_ok=pre_publish_ok,
                pypi_ready=pypi_ready,
                github_ok_for_npm=github_ok_for_npm,
                for_smoke=True,
            ),
            run_url,
            verification_ran=False,
            verification_execution=VerificationExecution.DID_NOT_RUN,
        )
    )
    npm_diag = (
        _allowed_flag_diag(
            "allow_publish_npm",
            "GitHub Release and PyPI prerequisites met; npm publication allowed.",
            run_url,
        )
        if allow_publish_npm
        else _denied_flag_diag(
            "allow_publish_npm",
            _after_pypi_blocker(
                "allow_publish_npm",
                inp,
                pre_publish_ok=pre_publish_ok,
                pypi_ready=pypi_ready,
                github_ok_for_npm=github_ok_for_npm,
                for_smoke=False,
            ),
            run_url,
        )
    )
    return GateEvaluation(
        stage=GateStage.AFTER_PYPI,
        plan=PostPypiGatePlan(
            allow_smoke_dylint=allow_smoke_dylint,
            allow_publish_npm=allow_publish_npm,
        ),
        outputs=(
            OutputEntry("allow_smoke_dylint", bool_wire(allow_smoke_dylint)),
            OutputEntry("allow_publish_npm", bool_wire(allow_publish_npm)),
        ),
        diagnostics=(smoke_diag, npm_diag),
    )


def _post_publish_blocker(inp: GateInputs, *, pre_publish_ok: bool) -> _BlockerDetail:
    plan = inp.plan
    if inp.any_cancelled():
        return _BlockerDetail(
            ReleaseJob.WORKFLOW,
            ExpectedStatus.NOT_CANCELLED,
            JobResult.CANCELLED,
            "Workflow was cancelled before release completeness verification.",
            "Inspect cancellation cause and re-dispatch if any surface published.",
        )
    if plan.dry_run:
        return _BlockerDetail(
            ReleaseJob.PREPARE,
            ExpectedStatus.NOT_DRY_RUN,
            _need_result(inp, ReleaseJob.PREPARE),
            "Dry-run mode skips live surface completeness verification.",
            "Dispatch a non-dry-run release to verify live surfaces.",
        )
    if not plan.should_release:
        return _BlockerDetail(
            ReleaseJob.PREPARE,
            ExpectedStatus.RELEASE_ENABLED,
            _need_result(inp, ReleaseJob.PREPARE),
            "should_release=false; release-completeness does not run.",
            "Inspect 'prepare' logs if a release was expected.",
        )
    if not pre_publish_ok:
        return _BlockerDetail(
            ReleaseJob.PRE_PUBLISH_GATE,
            ExpectedStatus.PRE_PUBLISH_OK_TRUE,
            _need_result(inp, ReleaseJob.PRE_PUBLISH_GATE),
            "pre_publish_gate reported pre_publish_ok=false; no publish stage ran.",
            _upstream_failure_remediation(ReleaseJob.PRE_PUBLISH_GATE),
        )
    return _BlockerDetail(
        ReleaseJob.PUBLISH,
        ExpectedStatus.PUBLISH_STAGE_RAN,
        _need_result(inp, ReleaseJob.PUBLISH),
        "No publish or post-publish verification job ran.",
        "Inspect upstream publish gate outputs to see why every publish job was skipped.",
    )


def _eval_post_publish(
    inp: GateInputs, run_context: RunContext, run_url: str
) -> GateEvaluation:
    plan = inp.plan
    pre_publish_ok = _need_output_bool(
        inp, ReleaseJob.PRE_PUBLISH_GATE, "pre_publish_ok"
    )
    any_publish_ran = any(
        _need_result(inp, job) in (JobResult.SUCCESS, JobResult.FAILURE)
        for job in (
            ReleaseJob.PUBLISH,
            ReleaseJob.VERIFY_GITHUB_RELEASE,
            ReleaseJob.PUBLISH_PYPI,
            ReleaseJob.SMOKE_PUBLISHED_DYLINT,
            ReleaseJob.PUBLISH_NPM,
        )
    )
    allow_completeness = (
        not inp.any_cancelled()
        and not plan.dry_run
        and plan.should_release
        and pre_publish_ok
        and any_publish_ran
    )
    smoke_diagnosis = (
        diagnose_published_dylint_smoke(inp, run_context=run_context)
        if allow_completeness
        else None
    )
    diag = (
        _allowed_flag_diag(
            "allow_completeness",
            "At least one publish stage ran; completeness gate allowed.",
            run_url,
            verification_ran=(
                smoke_diagnosis.verification_ran
                if smoke_diagnosis is not None
                else None
            ),
            verification_execution=(
                smoke_diagnosis.verification_execution
                if smoke_diagnosis is not None
                else None
            ),
        )
        if allow_completeness
        else _denied_flag_diag(
            "allow_completeness",
            _post_publish_blocker(inp, pre_publish_ok=pre_publish_ok),
            run_url,
            verification_ran=False,
            verification_execution=VerificationExecution.DID_NOT_RUN,
        )
    )
    return GateEvaluation(
        stage=GateStage.POST_PUBLISH,
        plan=PostPublishGatePlan(allow_completeness=allow_completeness),
        outputs=(OutputEntry("allow_completeness", bool_wire(allow_completeness)),),
        diagnostics=(diag,),
        smoke_diagnosis=smoke_diagnosis,
    )


def evaluate_gate_with_diagnostics(
    stage: GateStage,
    inp: GateInputs,
    *,
    run_context: RunContext = EMPTY_RUN_CONTEXT,
) -> GateEvaluation:
    """Evaluate a release gate stage and return flat booleans plus rich diagnostics."""
    run_url = run_context.run_url()
    match stage:
        case GateStage.PRE_SMOKE:
            return _eval_pre_smoke(inp, run_url)
        case GateStage.PRE_PUBLISH:
            return _eval_pre_publish(inp, run_url)
        case GateStage.AFTER_GITHUB:
            return _eval_after_github(inp, run_url)
        case GateStage.AFTER_VERIFY:
            return _eval_after_verify(inp, run_url)
        case GateStage.AFTER_PYPI:
            return _eval_after_pypi(inp, run_url)
        case GateStage.POST_PUBLISH:
            return _eval_post_publish(inp, run_context, run_url)
        case _:
            _assert_never(stage)


def evaluate_gate(stage: GateStage, inp: GateInputs) -> tuple[OutputEntry, ...]:
    """Evaluate a release gate stage and return flat boolean outputs."""
    return evaluate_gate_with_diagnostics(stage, inp).outputs


def _write_outputs(path: Path, entries: tuple[OutputEntry, ...]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("a", encoding="utf-8") as handle:
        for entry in entries:
            handle.write(f"{entry.key}={entry.value}\n")


class _PlanArgs(NamedTuple):
    dry_run: str
    should_release: str
    should_publish_github_release: str
    should_publish_pypi: str
    should_publish_npm: str
    github_release_immutable: str
    promote_run_id: str
    npm_release_ref: str
    ref: str
    commit_sha: str
    event_name: str
    macos_arm64_runner: str
    run_advisory_macos_replay: str
    build_matrix_json: str
    github_output: str


class _GateArgs(NamedTuple):
    stage: str
    github_output: str


class _BuildEnvArgs(NamedTuple):
    forge_ci: str
    github_env: str
    github_output: str


class _RequireSmokeArgs(NamedTuple):
    pass


def _parse_plan_args(raw: argparse.Namespace) -> _PlanArgs:
    if (
        not isinstance(raw.dry_run, str)
        or not isinstance(raw.should_release, str)
        or not isinstance(raw.should_publish_github_release, str)
        or not isinstance(raw.should_publish_pypi, str)
        or not isinstance(raw.should_publish_npm, str)
        or not isinstance(raw.github_release_immutable, str)
        or not isinstance(raw.promote_run_id, str)
        or not isinstance(raw.npm_release_ref, str)
        or not isinstance(raw.ref, str)
        or not isinstance(raw.commit_sha, str)
        or not isinstance(raw.event_name, str)
        or not isinstance(raw.macos_arm64_runner, str)
        or not isinstance(raw.run_advisory_macos_replay, str)
        or not isinstance(raw.build_matrix_json, str)
        or not isinstance(raw.github_output, str)
    ):
        raise ValueError("Invalid parsed plan arguments")
    return _PlanArgs(
        dry_run=raw.dry_run,
        should_release=raw.should_release,
        should_publish_github_release=raw.should_publish_github_release,
        should_publish_pypi=raw.should_publish_pypi,
        should_publish_npm=raw.should_publish_npm,
        github_release_immutable=raw.github_release_immutable,
        promote_run_id=raw.promote_run_id,
        npm_release_ref=raw.npm_release_ref,
        ref=raw.ref,
        commit_sha=raw.commit_sha,
        event_name=raw.event_name,
        macos_arm64_runner=raw.macos_arm64_runner,
        run_advisory_macos_replay=raw.run_advisory_macos_replay,
        build_matrix_json=raw.build_matrix_json,
        github_output=raw.github_output,
    )


def _parse_gate_args(raw: argparse.Namespace) -> _GateArgs:
    if not isinstance(raw.stage, str) or not isinstance(raw.github_output, str):
        raise ValueError("Invalid parsed gate arguments")
    return _GateArgs(stage=raw.stage, github_output=raw.github_output)


def _parse_build_env_args(raw: argparse.Namespace) -> _BuildEnvArgs:
    if (
        not isinstance(raw.forge_ci, str)
        or not isinstance(raw.github_env, str)
        or not isinstance(raw.github_output, str)
    ):
        raise ValueError("Invalid parsed build-env arguments")
    return _BuildEnvArgs(
        forge_ci=raw.forge_ci,
        github_env=raw.github_env,
        github_output=raw.github_output,
    )


def _parse_cli_args(
    parser: argparse.ArgumentParser, argv: list[str] | None
) -> _PlanArgs | _GateArgs | _BuildEnvArgs | _RequireSmokeArgs:
    raw = parser.parse_args(argv)
    match parse_plan_command(raw.command):
        case PlanCommand.PLAN:
            return _parse_plan_args(raw)
        case PlanCommand.GATE:
            return _parse_gate_args(raw)
        case PlanCommand.BUILD_ENV:
            return _parse_build_env_args(raw)
        case PlanCommand.REQUIRE_SMOKE:
            return _RequireSmokeArgs()


def _run_plan(args: _PlanArgs, env: Mapping[str, str]) -> int:
    raw_matrix_str = (
        args.build_matrix_json or env.get("BUILD_MATRIX_JSON", "[]")
    ).strip()
    matrix_rows = parse_raw_matrix_json(raw_matrix_str)

    raw_event = (
        args.event_name.strip() or env.get(EnvKey.GITHUB_EVENT_NAME.value, "").strip()
    )
    plan = compute_plan(
        ReleasePlanInput(
            dry_run=parse_bool(args.dry_run),
            should_release=parse_bool(args.should_release),
            should_publish_github_release=parse_bool(
                args.should_publish_github_release
            ),
            should_publish_pypi=parse_bool(args.should_publish_pypi),
            should_publish_npm=parse_bool(args.should_publish_npm),
            github_release_immutable=parse_bool(args.github_release_immutable),
            promote_run_id=args.promote_run_id,
            npm_release_ref=args.npm_release_ref,
            ref=args.ref or env.get(EnvKey.GITHUB_REF.value, ""),
            macos_arm64_runner=args.macos_arm64_runner,
            run_advisory_macos_replay=parse_bool(args.run_advisory_macos_replay),
            commit_sha=args.commit_sha,
            event=parse_dispatch_event(raw_event),
        )
    )
    enriched = enrich_build_matrix(
        matrix_rows, should_sign_windows=plan.should_sign_windows
    )
    enriched_json = json.dumps([asdict(row) for row in enriched], separators=(",", ":"))
    entries = plan.output_entries(enriched_json)
    out = args.github_output.strip() or env.get(EnvKey.GITHUB_OUTPUT.value, "").strip()
    if out:
        _write_outputs(Path(out), entries)
    print(
        f"release_plan: should_release={bool_wire(plan.should_release)} "
        f"should_sign_windows={bool_wire(plan.should_sign_windows)} "
        f"macos_arm64_runner={plan.macos_arm64_runner} "
        f"is_npm_recovery={bool_wire(plan.is_npm_recovery)}"
    )
    return 0


def _append_step_summary(env: Mapping[str, str], markdown: str) -> None:
    summary_path = env.get(EnvKey.GITHUB_STEP_SUMMARY.value, "").strip()
    if not summary_path or not markdown.strip():
        return
    path = Path(summary_path)
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("a", encoding="utf-8") as handle:
        handle.write(markdown.rstrip("\n") + "\n")


def _gate_inputs_from_env(env: Mapping[str, str]) -> GateInputs:
    needs_raw = env.get("NEEDS_JSON", "{}")
    plan_raw = env.get("PLAN_JSON", "{}")
    return GateInputs(
        plan=_plan_from_json(plan_raw),
        needs=parse_needs_json(needs_raw),
        event=parse_dispatch_event(env.get(EnvKey.GITHUB_EVENT_NAME.value, "")),
        force_pypi_publish=parse_bool(env.get("FORCE_PYPI_PUBLISH", "false")),
        cancelled=parse_bool(env.get("WORKFLOW_CANCELLED", "false")),
    )


def _run_gate(args: _GateArgs, env: Mapping[str, str]) -> int:
    stage = parse_gate_stage(args.stage)
    gate_inputs = _gate_inputs_from_env(env)
    run_context = parse_run_context(env)
    evaluation = evaluate_gate_with_diagnostics(
        stage, gate_inputs, run_context=run_context
    )
    out = args.github_output.strip() or env.get(EnvKey.GITHUB_OUTPUT.value, "").strip()
    if out:
        write_typed_plan(evaluation.plan, Path(out))
    summary = ", ".join(f"{e.key}={e.value}" for e in evaluation.outputs)
    print(
        f"release_plan gate ({args.stage}): plan={evaluation.to_plan_json()} ({summary})"
    )
    report = evaluation.render_report()
    if report:
        print(report)
        _append_step_summary(env, f"```\n{report}\n```")
    return 0


def _run_require_smoke(env: Mapping[str, str]) -> int:
    gate_inputs = _gate_inputs_from_env(env)
    run_context = parse_run_context(env)
    diag = diagnose_published_dylint_smoke(gate_inputs, run_context=run_context)
    rendered = diag.render()
    _append_step_summary(env, diag.render_markdown())
    if diag.passed:
        print(rendered)
        return 0
    if _env.flag(EnvKey.GITHUB_ACTIONS, env):
        print(f"::error::{diag.render_annotation()}")
    print(rendered, file=sys.stderr)
    return 1


def _run_build_env(args: _BuildEnvArgs, env: Mapping[str, str]) -> int:
    forge_ci_raw = args.forge_ci.strip()
    forge_ci = (
        _env.flag_value(forge_ci_raw)
        if forge_ci_raw
        else _env.flag(EnvKey.FORGE_CI, env)
    )
    decision = compute_build_concurrency(BuildConcurrencyInput(forge_ci=forge_ci))
    gh_env = args.github_env.strip() or env.get(EnvKey.GITHUB_ENV.value, "").strip()
    if gh_env:
        _write_outputs(Path(gh_env), decision.github_env_entries())
    gh_out = (
        args.github_output.strip() or env.get(EnvKey.GITHUB_OUTPUT.value, "").strip()
    )
    if gh_out:
        _write_outputs(Path(gh_out), decision.output_entries())
    print(
        f"release_plan build-env: fleet={_fleet_wire(decision.fleet)} "
        f"policy={_policy_wire(decision.policy)} "
        f"cargo_build_jobs={decision.cargo_build_jobs} "
        f"soldr_jobs={decision.soldr_jobs}"
    )
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)

    p_plan = sub.add_parser("plan", help="emit typed release plan and enriched matrix")
    p_plan.add_argument("--dry-run", default="false")
    p_plan.add_argument("--should-release", default="false")
    p_plan.add_argument("--should-publish-github-release", default="false")
    p_plan.add_argument("--should-publish-pypi", default="false")
    p_plan.add_argument("--should-publish-npm", default="false")
    p_plan.add_argument("--github-release-immutable", default="false")
    p_plan.add_argument("--promote-run-id", default="")
    p_plan.add_argument("--npm-release-ref", default="")
    p_plan.add_argument("--ref", default="")
    p_plan.add_argument("--commit-sha", default="")
    p_plan.add_argument("--event-name", default="")
    p_plan.add_argument("--macos-arm64-runner", default=DEFAULT_MACOS_ARM64_RUNNER)
    p_plan.add_argument("--run-advisory-macos-replay", default="false")
    p_plan.add_argument("--build-matrix-json", default="")
    p_plan.add_argument("--github-output", default="")

    p_gate = sub.add_parser(
        "gate", help="evaluate a release stage gate from NEEDS_JSON"
    )
    p_gate.add_argument(
        "--stage",
        required=True,
        choices=(
            "pre-smoke",
            "pre-publish",
            "after-github",
            "after-verify",
            "after-pypi",
            "post-publish",
        ),
    )
    p_gate.add_argument("--github-output", default="")

    p_build_env = sub.add_parser(
        "build-env",
        help="configure CARGO_BUILD_JOBS / SOLDR_JOBS for Forge Dell vs hosted release legs",
    )
    p_build_env.add_argument("--forge-ci", default="")
    p_build_env.add_argument("--github-env", default="")
    p_build_env.add_argument("--github-output", default="")

    sub.add_parser(
        "require-smoke",
        help="verify published Dylint smoke succeeded or report the blocking publish stage",
    )

    args = _parse_cli_args(parser, argv)
    env = _env.snapshot()
    match args:
        case _PlanArgs():
            return _run_plan(args, env)
        case _GateArgs():
            return _run_gate(args, env)
        case _BuildEnvArgs():
            return _run_build_env(args, env)
        case _RequireSmokeArgs():
            return _run_require_smoke(env)
        case _:
            _assert_never(args)


if __name__ == "__main__":
    raise SystemExit(main())
