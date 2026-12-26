#!/usr/bin/env python3
"""Two-stage typed release planner and gate evaluator (soldr#5396, #5403, #5404).

Replaces multi-clause YAML `if:` expressions and target-exclusion chains in
`.github/workflows/auto-release.yml` with stdlib-only, unit-tested decisions:

1. `plan` — runs inside `prepare` and emits flat booleans, the macOS ARM64
   smoke runner override (`#5403`), Windows Authenticode signing eligibility
   (skipping Azure OIDC signing on non-`main` dry-runs to avoid AADSTS7002131,
   `#5396`), and an enriched `build_matrix` JSON with per-target booleans.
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
import json
import sys
from collections.abc import Mapping, MutableMapping, Sequence
from dataclasses import asdict, dataclass
from enum import Enum
from pathlib import Path
from typing import NoReturn, cast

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

    def to_json(self) -> str:
        payload = {
            "dry_run": self.dry_run,
            "should_release": self.should_release,
            "should_publish_github_release": self.should_publish_github_release,
            "should_publish_pypi": self.should_publish_pypi,
            "should_publish_npm": self.should_publish_npm,
            "github_release_immutable": self.github_release_immutable,
            "promote_run_id": self.promote_run_id,
            "is_npm_recovery": self.is_npm_recovery,
            "should_sign_windows": self.should_sign_windows,
            "allow_unsigned_windows_smoke": self.allow_unsigned_windows_smoke,
            "macos_arm64_runner": self.macos_arm64_runner,
        }
        return json.dumps(payload, separators=(",", ":"))

    def output_entries(self, enriched_matrix_json: str) -> tuple[OutputEntry, ...]:
        return (
            OutputEntry("should_sign_windows", bool_wire(self.should_sign_windows)),
            OutputEntry(
                "allow_unsigned_windows_smoke",
                bool_wire(self.allow_unsigned_windows_smoke),
            ),
            OutputEntry("windows_smoke_flags", self.windows_smoke_flags),
            OutputEntry("macos_arm64_runner", self.macos_arm64_runner),
            OutputEntry("is_npm_recovery", bool_wire(self.is_npm_recovery)),
            OutputEntry("run_full_ci_gate", bool_wire(self.run_full_ci_gate)),
            OutputEntry("run_build", bool_wire(self.run_build)),
            OutputEntry("run_build_sdist", bool_wire(self.run_build_sdist)),
            OutputEntry("run_smoke", bool_wire(self.run_smoke)),
            OutputEntry(
                "run_execution_contract", bool_wire(self.run_execution_contract)
            ),
            OutputEntry(
                "run_advisory_macos_replay",
                bool_wire(self.run_advisory_macos_replay),
            ),
            OutputEntry("build_matrix", enriched_matrix_json),
            OutputEntry("plan_json", self.to_json()),
        )


def compute_plan(inp: ReleasePlanInput) -> ReleasePlan:
    """Compute flat release execution flags from candidate detection + inputs."""
    promote = inp.promote_run_id.strip()
    is_npm_recovery = bool(inp.npm_release_ref.strip())
    ref = inp.ref.strip()
    # Azure Artifact Signing OIDC trusts refs/heads/main and refs/tags/* only.
    # Dry runs on feature branches skip signing and pass --allow-unsigned to
    # Windows smoke so non-main dry runs do not fail with AADSTS7002131 (#5396).
    trusted_oidc_ref = ref == "refs/heads/main" or ref.startswith("refs/tags/")
    should_sign_windows = (not inp.dry_run) or trusted_oidc_ref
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
                for out in entry.outputs:
                    if out.key == key:
                        return parse_bool(out.value)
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


def _plan_from_json(raw: str) -> ReleasePlan:
    data: object = json.loads(raw) if raw.strip() else {}
    if not isinstance(data, dict):
        data = {}
    obj = cast(dict[str, object], data)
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


def evaluate_gate(stage: GateStage, inp: GateInputs) -> tuple[OutputEntry, ...]:
    """Evaluate a release gate stage and return flat boolean outputs."""
    plan = inp.plan
    cancelled = inp.any_cancelled()

    match stage:
        case GateStage.PRE_SMOKE:
            allow_smoke = (
                not cancelled
                and not plan.is_npm_recovery
                and plan.should_release
                and inp.result("prepare") is JobResult.SUCCESS
                and inp.result("full_ci_gate") is JobResult.SUCCESS
                and _build_artifact_ready(inp.result("build"), plan.promote_run_id)
            )
            return (OutputEntry("allow_smoke", bool_wire(allow_smoke)),)

        case GateStage.PRE_PUBLISH:
            build_ok = _build_artifact_ready(inp.result("build"), plan.promote_run_id)
            sdist_ok = _build_artifact_ready(
                inp.result("build_sdist"), plan.promote_run_id
            )
            smokes_ok = (
                inp.result("smoke_macos_x64") is JobResult.SUCCESS
                and inp.result("smoke_macos_arm64") is JobResult.SUCCESS
                and inp.result("smoke_windows") is JobResult.SUCCESS
            )
            pre_publish_ok = (
                not cancelled
                and not plan.is_npm_recovery
                and plan.should_release
                and inp.result("prepare") is JobResult.SUCCESS
                and inp.result("full_ci_gate") is JobResult.SUCCESS
                and build_ok
                and sdist_ok
                and smokes_ok
                and inp.result("release_execution_contract") is JobResult.SUCCESS
            )
            allow_publish_github = (
                pre_publish_ok
                and not plan.dry_run
                and plan.should_publish_github_release
            )
            allow_publish_pypi_base = (
                pre_publish_ok and not plan.dry_run and plan.should_publish_pypi
            )
            npm_recovery_ready = (
                plan.is_npm_recovery
                and inp.result("prepare") is JobResult.SUCCESS
                and inp.result("full_ci_gate") is JobResult.SUCCESS
            )
            allow_publish_npm_base = not cancelled and (
                npm_recovery_ready
                or (pre_publish_ok and not plan.dry_run and plan.should_publish_npm)
            )
            return (
                OutputEntry("pre_publish_ok", bool_wire(pre_publish_ok)),
                OutputEntry("allow_publish_github", bool_wire(allow_publish_github)),
                OutputEntry(
                    "allow_publish_pypi_base", bool_wire(allow_publish_pypi_base)
                ),
                OutputEntry(
                    "allow_publish_npm_base", bool_wire(allow_publish_npm_base)
                ),
            )

        case GateStage.AFTER_GITHUB:
            # soldr#5396 (run 51879679274): verify_github_release runs ONLY when
            # publish actually succeeded — never when publish was skipped.
            allow_verify_github = (
                not cancelled
                and not plan.dry_run
                and inp.result("publish") is JobResult.SUCCESS
            )
            return (OutputEntry("allow_verify_github", bool_wire(allow_verify_github)),)

        case GateStage.AFTER_VERIFY:
            pre_publish_ok = inp.output_bool("pre_publish_gate", "pre_publish_ok")
            forced_immutable_recovery = (
                plan.github_release_immutable
                and inp.event is DispatchEvent.WORKFLOW_DISPATCH
                and inp.force_pypi_publish
            )
            github_ready = (
                inp.result("verify_github_release") is JobResult.SUCCESS
                or forced_immutable_recovery
            )
            allow_publish_pypi = (
                not cancelled
                and not plan.dry_run
                and pre_publish_ok
                and plan.should_publish_pypi
                and github_ready
            )
            return (OutputEntry("allow_publish_pypi", bool_wire(allow_publish_pypi)),)

        case GateStage.AFTER_PYPI:
            pre_publish_ok = inp.output_bool("pre_publish_gate", "pre_publish_ok")
            pypi_res = inp.result("publish-pypi")
            # soldr#5396 (run 51879679274): never poll PyPI for an unpublished
            # version when publish-pypi was skipped because upstream failed.
            pypi_ready = pypi_res is JobResult.SUCCESS or (
                pypi_res is JobResult.SKIPPED
                and not plan.should_publish_pypi
                and pre_publish_ok
            )
            allow_smoke_dylint = (
                not cancelled
                and not plan.dry_run
                and plan.should_release
                and pypi_ready
            )
            npm_recovery_ok = (
                plan.is_npm_recovery
                and inp.result("prepare") is JobResult.SUCCESS
                and inp.result("full_ci_gate") is JobResult.SUCCESS
            )
            # soldr#5396: enforce pre_publish_ok (ALL 3 smokes + sdist + build +
            # execution contract) before normal npm publication to prevent
            # split-brain npm publishes when Windows/Intel smoke fails.
            github_ok_for_npm = (
                inp.result("verify_github_release") is JobResult.SUCCESS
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
            return (
                OutputEntry("allow_smoke_dylint", bool_wire(allow_smoke_dylint)),
                OutputEntry("allow_publish_npm", bool_wire(allow_publish_npm)),
            )

        case GateStage.POST_PUBLISH:
            pre_publish_ok = inp.output_bool("pre_publish_gate", "pre_publish_ok")
            any_publish_ran = any(
                inp.result(job) in (JobResult.SUCCESS, JobResult.FAILURE)
                for job in (
                    "publish",
                    "verify_github_release",
                    "publish-pypi",
                    "smoke-published-dylint",
                    "publish-npm",
                )
            )
            allow_completeness = (
                not cancelled
                and not plan.dry_run
                and plan.should_release
                and pre_publish_ok
                and any_publish_ran
            )
            return (OutputEntry("allow_completeness", bool_wire(allow_completeness)),)

        case _:
            _assert_never(stage)


def _write_outputs(path: Path, entries: tuple[OutputEntry, ...]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("a", encoding="utf-8") as handle:
        for entry in entries:
            handle.write(f"{entry.key}={entry.value}\n")


def _run_plan(args: argparse.Namespace, env: Mapping[str, str]) -> int:
    raw_matrix_str = (
        args.build_matrix_json or env.get("BUILD_MATRIX_JSON", "[]")
    ).strip()
    matrix_rows = parse_raw_matrix_json(raw_matrix_str)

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


def _run_gate(args: argparse.Namespace, env: Mapping[str, str]) -> int:
    stage = parse_gate_stage(args.stage)
    needs_raw = env.get("NEEDS_JSON", "{}")
    plan_raw = env.get("PLAN_JSON", "{}")
    parsed_needs = parse_needs_json(needs_raw)
    gate_inputs = GateInputs(
        plan=_plan_from_json(plan_raw),
        needs=parsed_needs,
        event=parse_dispatch_event(env.get(EnvKey.GITHUB_EVENT_NAME.value, "")),
        force_pypi_publish=parse_bool(env.get("FORCE_PYPI_PUBLISH", "false")),
        cancelled=parse_bool(env.get("WORKFLOW_CANCELLED", "false")),
    )
    entries = evaluate_gate(stage, gate_inputs)
    out = args.github_output.strip() or env.get(EnvKey.GITHUB_OUTPUT.value, "").strip()
    if out:
        _write_outputs(Path(out), entries)
    summary = ", ".join(f"{e.key}={e.value}" for e in entries)
    print(f"release_plan gate ({args.stage}): {summary}")
    return 0


def _run_build_env(args: argparse.Namespace, env: Mapping[str, str]) -> int:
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

    args = parser.parse_args(argv)
    env = _env.snapshot()
    command = parse_plan_command(args.command)
    match command:
        case PlanCommand.PLAN:
            return _run_plan(args, env)
        case PlanCommand.GATE:
            return _run_gate(args, env)
        case PlanCommand.BUILD_ENV:
            return _run_build_env(args, env)
        case _:
            _assert_never(command)


if __name__ == "__main__":
    raise SystemExit(main())
