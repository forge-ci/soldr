"""Run the prooft push lint lane through soldr's single scheduled plan (soldr#4493)."""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import asyncio
import importlib
import json
import shutil
import sys
import tempfile
import time
import tomllib
from collections.abc import Awaitable, Callable, Mapping
from dataclasses import dataclass, field
from enum import Enum
from pathlib import Path
from typing import Protocol, cast

_BOOT_ROOT = Path(__file__).resolve().parents[1]
for _p in (_BOOT_ROOT / "src", _BOOT_ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))

import local_gate  # noqa: E402  # pylint: disable=wrong-import-position
import proof_v3_pilot  # noqa: E402  # pylint: disable=wrong-import-position
import python_test_attestation  # noqa: E402  # pylint: disable=wrong-import-position
import rust_attestation  # noqa: E402  # pylint: disable=wrong-import-position
from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncGitClient,
    AsyncGitError,
    AsyncGitRemoteClient,
    AsyncSoldrClient,
    AsyncSoldrError,
    AsyncSoldrErrorKind,
    AsyncSoldrManifest,
    AsyncSoldrOptions,
    RefSpec,
    RemoteName,
    Revision,
    SoldrLintAttestPlanRequest,
    SoldrLintFmtRequest,
    StdioMode,
)
from push_prooft import (  # noqa: E402  # pylint: disable=wrong-import-position
    GatePathLike,
    PythonAttestationRule,
    load_python_attestation_rule,
)
from push_rust_lint import (  # noqa: E402  # pylint: disable=wrong-import-position
    LintTool,
    run_rust_lint_async,
)

import soldr._env as _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position


class StepStatus(Enum):
    """Per-step outcome in an attestation plan report."""

    PASSED = "passed"
    FAILED = "failed"
    SKIPPED = "skipped"
    MISSING = "missing"
    SCOPE_MISMATCHED = "scope_mismatched"


# stringly: edge
def parse_step_status(raw: object) -> StepStatus | None:
    if not isinstance(raw, str):
        return None
    for member in StepStatus:
        if member.value == raw:
            return member
    return None


@dataclass(frozen=True)
class GateId:
    """Structured attestation gate identifier (`<domain>/<target>/<check>`)."""

    domain: str
    target: str
    check: str

    # stringly: edge
    def wire(self) -> str:
        return f"{self.domain}/{self.target}/{self.check}"

    @classmethod
    def rust(cls, target: str, tool: LintTool) -> GateId:
        return cls(domain="rust", target=target, check=_lint_tool_wire(tool))


# stringly: edge
def _lint_tool_wire(tool: LintTool) -> str:
    return tool.value


GENERAL_LINT_POLICY_GATE = GateId("general", "all", "lint-policy")
RUST_CI_STATIC_GATE = GateId("rust", "all", "ci-static")
RUST_UNCHANGED_GATE = GateId("rust", "all", "unchanged")
PYTHON_RUFF_FORMAT_GATE = GateId("python", "all", "ruff-format")
PYTHON_RUFF_CHECK_GATE = GateId("python", "all", "ruff-check")
PYTHON_PYRIGHTER_GATE = GateId("python", "all", "pyrighter")
PYTHON_BASEDPYRIGHT_GATE = PYTHON_PYRIGHTER_GATE
PYTHON_PY_POLICY_GATE = GateId("python", "all", "py-policy")
PYTHON_LINT_STRINGLY_GATE = GateId("python", "all", "lint-stringly")
PYTHON_TESTS_GATE = GateId("python", "all", "tests")
PYTHON_PYTEST_GATE = GateId("python", "all", "pytest")
PYTHON_PYTEST_UNCHANGED_GATE = GateId("python", "all", "pytest-unchanged")


@dataclass(frozen=True)
class AttestPlanStep:
    gate: str
    status: StepStatus | None
    exit_code: int | None


@dataclass(frozen=True)
class AttestPlanReport:
    schema_version: int
    authorized: bool
    steps: tuple[AttestPlanStep, ...]
    failed_gates: object
    skipped_gates: object
    missing_gates: object
    scope_mismatched_gates: object


@dataclass(frozen=True)
class PlanReportCheck:
    ok: bool
    detail: str

    @property
    def reason(self) -> str:
        return self.detail


class _CommitLike(Protocol):
    @property
    def sha(self) -> str: ...


class _GitLike(Protocol):
    def is_clean(self) -> bool: ...


class _RepoLike(Protocol):
    """The prooft `Repo` members the push lint reads."""

    @property
    def git(self) -> _GitLike: ...

    @property
    def root(self) -> Path: ...

    def commit(self) -> _CommitLike: ...

    def stamp(self, gates: list[str], *, secs: int) -> None: ...


class LocalGateRunner(Protocol):
    """`local_gate.main_async`: run one lane argv, optionally against a base ref."""

    def __call__(
        self, argv: list[str], /, *, base_ref: str | None = None
    ) -> Awaitable[int]: ...


WhichFn = Callable[[str], str | None]
SoldrClientFactory = Callable[[AsyncSoldrOptions], AsyncSoldrClient]


class SupportsAttestPlan(Protocol):
    """`soldr_supports_attest_plan`: probe the installed soldr for `attest-plan`."""

    def __call__(
        self,
        root: Path,
        /,
        *,
        with_python_tests: bool,
        python_changed: bool,
        which: WhichFn,
        client_factory: SoldrClientFactory,
    ) -> Awaitable[bool]: ...


class CanUseUnchanged(Protocol):
    """`can_use_rust_unchanged` and `can_use_python_tests_unchanged`."""

    def __call__(
        self, repo: Path, base: str, head: str, /, *, check_clean: bool = False
    ) -> Awaitable[bool]: ...


class LintAll(Protocol):
    """`run_lint_async`: the whole lint for one base and head."""

    def __call__(
        self,
        base: str,
        python_changed: bool,
        /,
        *,
        with_python_tests: bool | None,
        rust_unchanged: bool | None,
        deps: PushLintDeps | None,
    ) -> Awaitable[int]: ...


async def run_python_lint(run_gate: LocalGateRunner = local_gate.main_async) -> int:
    """Run the same static checks as the prooft Python gates."""
    return await run_gate(["--lane", "py-static"])


async def run_python_tests(run_gate: LocalGateRunner = local_gate.main_async) -> int:
    return await run_gate(["--lane", "python-tests"])


async def fetch_base_async(remote: str, branch: str) -> str:
    try:
        fetch_out = await AsyncGitRemoteClient(local_gate.ROOT).fetch_ref(
            RemoteName(remote),
            RefSpec(f"refs/heads/{branch}"),
            no_tags=True,
            quiet=False,
            end_of_options=True,
        )
        if fetch_out.returncode:
            raise ValueError((fetch_out.stderr or fetch_out.stdout).strip())
        return (
            await AsyncGitClient(local_gate.ROOT).resolve_commit(Revision("FETCH_HEAD"))
        ).value
    except AsyncGitError as exc:
        raise ValueError(exc.detail) from exc


def fetch_base(remote: str, branch: str) -> str:
    return asyncio.run(fetch_base_async(remote, branch))


def declared_targets(root: Path) -> list[str]:
    manifest = tomllib.loads((root / "Cargo.toml").read_text(encoding="utf-8"))
    workspace = cast(Mapping[str, object], manifest["workspace"])
    metadata = cast(Mapping[str, object], workspace["metadata"])
    soldr_meta = cast(Mapping[str, object], metadata["soldr"])
    targets = soldr_meta["targets"]
    if not isinstance(targets, list):
        raise ValueError(
            "Cargo.toml workspace.metadata.soldr.targets must be a string list"
        )
    target_list = cast(list[object], targets)
    if not all(isinstance(t, str) for t in target_list):
        raise ValueError(
            "Cargo.toml workspace.metadata.soldr.targets must be a string list"
        )
    return [t for t in target_list if isinstance(t, str)]


def required_rust_gates(targets: list[str]) -> set[str]:
    return {
        GateId.rust(target, tool).wire()
        for target in targets
        for tool in (LintTool.CLIPPY, LintTool.DYLINT)
    }


def parse_plan_report(report: object) -> AttestPlanReport | PlanReportCheck:
    """Parse raw JSON into a typed ``AttestPlanReport`` or return a refusal."""
    if not isinstance(report, dict):
        return PlanReportCheck(
            False, "attestation plan report missing schema_version=1"
        )
    report_map = cast(Mapping[str, object], report)
    if report_map.get("schema_version") != 1:
        return PlanReportCheck(
            False, "attestation plan report missing schema_version=1"
        )
    raw_steps = report_map.get("steps")
    if not isinstance(raw_steps, list):
        return PlanReportCheck(False, "attestation plan report missing steps list")
    parsed_steps: list[AttestPlanStep] = []
    for raw_step in cast(list[object], raw_steps):
        if not isinstance(raw_step, dict):
            continue
        step_map = cast(Mapping[str, object], raw_step)
        gate = step_map.get("gate")
        if not isinstance(gate, str):
            continue
        raw_exit = step_map.get("exit_code")
        exit_code = (
            raw_exit
            if isinstance(raw_exit, int) and not isinstance(raw_exit, bool)
            else None
        )
        parsed_steps.append(
            AttestPlanStep(
                gate=gate,
                status=parse_step_status(step_map.get("status")),
                exit_code=exit_code,
            )
        )
    return AttestPlanReport(
        schema_version=1,
        authorized=report_map.get("authorized") is True,
        steps=tuple(parsed_steps),
        failed_gates=report_map.get("failed_gates"),
        skipped_gates=report_map.get("skipped_gates"),
        missing_gates=report_map.get("missing_gates"),
        scope_mismatched_gates=report_map.get("scope_mismatched_gates"),
    )


def validate_plan_report(report: object, required: set[str]) -> PlanReportCheck:
    """Refuse authorization if any required gate failed, skipped, missed, or mismatched scope."""
    parsed = parse_plan_report(report)
    if isinstance(parsed, PlanReportCheck):
        return parsed
    if not parsed.authorized:
        return PlanReportCheck(
            False,
            f"attestation plan refused authorization: "
            f"failed={parsed.failed_gates}, "
            f"skipped={parsed.skipped_gates}, "
            f"missing={parsed.missing_gates}, "
            f"scope_mismatched={parsed.scope_mismatched_gates}",
        )
    passed: set[str] = {
        step.gate
        for step in parsed.steps
        if step.status is StepStatus.PASSED and step.exit_code == 0
    }
    missing = required - passed
    if missing:
        return PlanReportCheck(
            False,
            f"attestation plan report missing passing required gate(s): {sorted(missing)}",
        )
    return PlanReportCheck(True, "ok")


def _soldr_plan_request(
    base: str,
    python_changed: bool,
    report_path: Path,
    *,
    with_guards: bool = True,
    with_python_tests: bool = False,
    remote_only: bool = False,
) -> SoldrLintAttestPlanRequest:
    return SoldrLintAttestPlanRequest(
        report_out=report_path,
        with_guards=with_guards,
        base_ref=base if with_guards else None,
        python_changed=python_changed,
        with_python_tests=with_python_tests,
        remote_only=remote_only,
    )


def build_soldr_plan_command(
    base: str,
    python_changed: bool,
    report_path: Path,
    *,
    with_guards: bool = True,
    with_python_tests: bool = False,
    remote_only: bool = False,
) -> list[str]:
    """Construct the single `soldr lint attest-plan` command for `./push`."""
    req = _soldr_plan_request(
        base,
        python_changed,
        report_path,
        with_guards=with_guards,
        with_python_tests=with_python_tests,
        remote_only=remote_only,
    )
    return list(AsyncSoldrManifest().render(req).argv)


class PlanStepKind(Enum):
    """Step execution kind emitted by `soldr lint attest-plan --explain-plan --format json`."""

    RUST_COMPILE = "rust_compile"
    FORMAT = "format"
    GUARD = "guard"
    PYTHON_LINT = "python_lint"
    PYTHON_TEST = "python_test"


# stringly: edge
def parse_plan_step_kind(raw: object) -> PlanStepKind | None:
    if not isinstance(raw, str):
        return None
    for member in PlanStepKind:
        if member.value == raw:
            return member
    return None


class PlanCapability(Enum):
    """Typed capability markers advertised by `soldr lint attest-plan --explain-plan --format json`."""

    FORMAT_REENTRANCY_SANCTIONED = "format_reentrancy_sanctioned"


# stringly: edge
def parse_plan_capability(raw: object) -> PlanCapability | None:
    if not isinstance(raw, str):
        return None
    for member in PlanCapability:
        if member.value == raw:
            return member
    return None


@dataclass(frozen=True)
class _ProbedPlan:
    required_gates: frozenset[str] | None
    step_programs: tuple[str, ...]
    has_format_step: bool
    capabilities: frozenset[PlanCapability]


def _parse_probed_plan(plan_raw: object) -> _ProbedPlan | None:
    if not isinstance(plan_raw, dict):
        return None
    plan_map = cast(Mapping[str, object], plan_raw)
    required_raw = plan_map.get("required_gates")
    required_gates: frozenset[str] | None = (
        frozenset(
            gate for gate in cast(list[object], required_raw) if isinstance(gate, str)
        )
        if isinstance(required_raw, list)
        else None
    )
    caps_raw = plan_map.get("capabilities")
    capabilities: frozenset[PlanCapability] = (
        frozenset(
            parsed_cap
            for cap in cast(list[object], caps_raw)
            if (parsed_cap := parse_plan_capability(cap)) is not None
        )
        if isinstance(caps_raw, list)
        else frozenset()
    )
    programs: list[str] = []
    has_format_step = False
    steps = plan_map.get("steps")
    if isinstance(steps, list):
        for step in cast(list[object], steps):
            if not isinstance(step, dict):
                continue
            step_map = cast(Mapping[str, object], step)
            step_kind = parse_plan_step_kind(step_map.get("kind"))
            # `rust_compile` steps run internally via soldr's cargo/dylint
            # driver (`argv[0]` is a Cargo subcommand like "clippy" or
            # "dylint", never an OS executable on PATH; soldr#5614).
            if step_kind is PlanStepKind.RUST_COMPILE:
                continue
            if step_kind is PlanStepKind.FORMAT:
                has_format_step = True
            argv = step_map.get("argv")
            if isinstance(argv, list):
                argv_list = cast(list[object], argv)
                if argv_list and isinstance(argv_list[0], str):
                    programs.append(argv_list[0])
    return _ProbedPlan(
        required_gates=required_gates,
        step_programs=tuple(programs),
        has_format_step=has_format_step,
        capabilities=capabilities,
    )


class AttestPlanProbeOutcome(Enum):
    """Typed capability-probe result for `soldr lint attest-plan` (soldr#5556)."""

    SUPPORTED = "supported"
    EXECUTION_FAILED = "execution-failed"
    INVALID_JSON = "invalid-json"
    INVALID_SCHEMA = "invalid-schema"
    MISSING_REQUIRED_GATES = "missing-required-gates"
    MISSING_PYRIGHTER = "missing-pyrighter"
    MISSING_PROGRAM = "missing-program"
    MISSING_FORMAT_REENTRANCY_SANCTION = "missing-format-reentrancy-sanction"


class PyTypeChecker(Enum):
    """Typed Python type-checker selection parsed at the repo config edge."""

    PYRIGHTER = "pyrighter"
    BASEDPYRIGHT = "basedpyright"


# stringly: edge
def parse_pyproject_typechecker(root: Path) -> PyTypeChecker | None:
    pyproject_path = root / "pyproject.toml"
    if not pyproject_path.is_file():
        return None
    try:
        data = tomllib.loads(pyproject_path.read_text(encoding="utf-8"))
    except (OSError, tomllib.TOMLDecodeError):
        return None
    tool = data.get("tool")
    if not isinstance(tool, Mapping):
        return None
    tool_map = cast(Mapping[str, object], tool)
    if PyTypeChecker.PYRIGHTER.value in tool_map:
        return PyTypeChecker.PYRIGHTER
    soldr_cfg = tool_map.get("soldr")
    if isinstance(soldr_cfg, Mapping):
        lint_cfg = cast(Mapping[str, object], soldr_cfg).get("lint")
        if isinstance(lint_cfg, Mapping):
            lint_map = cast(Mapping[str, object], lint_cfg)
            if PyTypeChecker.PYRIGHTER.value in lint_map:
                return PyTypeChecker.PYRIGHTER
            if PyTypeChecker.BASEDPYRIGHT.value in lint_map:
                return PyTypeChecker.BASEDPYRIGHT
    if PyTypeChecker.BASEDPYRIGHT.value in tool_map:
        return PyTypeChecker.BASEDPYRIGHT
    return None


# stringly: edge
def parse_repo_typechecker(root: Path) -> PyTypeChecker:
    """Parse which Python type-checker `root` configures (defaults to `pyrighter`)."""
    pref = parse_pyproject_typechecker(root)
    if pref is not None:
        return pref
    attestations = root / "ci-attestations.yml"
    if attestations.is_file():
        if PYTHON_PYRIGHTER_GATE.wire() in attestations.read_text(encoding="utf-8"):
            return PyTypeChecker.PYRIGHTER
    for rel in ("local-gate.toml", "ci.toml"):
        cfg_path = root / rel
        if cfg_path.is_file() and PyTypeChecker.PYRIGHTER.value in cfg_path.read_text(
            encoding="utf-8"
        ):
            return PyTypeChecker.PYRIGHTER
    return PyTypeChecker.PYRIGHTER


def repo_requires_pyrighter(root: Path) -> bool:
    """Return True when `root` configures `pyrighter` (default True fail-closed)."""
    return parse_repo_typechecker(root) is PyTypeChecker.PYRIGHTER


def _check_probed_plan_gates(
    required_gates: frozenset[str],
    *,
    require_python_tests: bool,
    require_pyrighter: bool,
) -> AttestPlanProbeOutcome | None:
    expected_policy_gates = {
        PYTHON_PY_POLICY_GATE.wire(),
        PYTHON_LINT_STRINGLY_GATE.wire(),
    }
    if require_python_tests:
        expected_policy_gates.add(PYTHON_TESTS_GATE.wire())
    expected_rust_marker = {
        RUST_CI_STATIC_GATE.wire(),
        RUST_UNCHANGED_GATE.wire(),
    }
    if not (expected_policy_gates <= required_gates) or not (
        expected_rust_marker & required_gates
    ):
        return AttestPlanProbeOutcome.MISSING_REQUIRED_GATES
    if require_pyrighter and PYTHON_PYRIGHTER_GATE.wire() not in required_gates:
        return AttestPlanProbeOutcome.MISSING_PYRIGHTER
    return None


def evaluate_attest_plan_probe(
    returncode: int,
    stdout: str,
    *,
    which: Callable[[str], str | None] = shutil.which,
    require_python_tests: bool = False,
    require_pyrighter: bool = True,
) -> AttestPlanProbeOutcome:
    """Pure fail-closed evaluation of `soldr lint attest-plan --explain-plan --format json`."""
    if returncode != 0:
        return AttestPlanProbeOutcome.EXECUTION_FAILED
    try:
        plan_raw: object = json.loads(stdout)
    except json.JSONDecodeError:
        return AttestPlanProbeOutcome.INVALID_JSON
    parsed = _parse_probed_plan(plan_raw)
    if parsed is None or parsed.required_gates is None:
        return AttestPlanProbeOutcome.INVALID_SCHEMA
    gate_error = _check_probed_plan_gates(
        parsed.required_gates,
        require_python_tests=require_python_tests,
        require_pyrighter=require_pyrighter,
    )
    if gate_error is not None:
        return gate_error
    if (
        parsed.has_format_step
        and PlanCapability.FORMAT_REENTRANCY_SANCTIONED not in parsed.capabilities
    ):
        return AttestPlanProbeOutcome.MISSING_FORMAT_REENTRANCY_SANCTION
    if not all(which(prog) is not None for prog in parsed.step_programs):
        return AttestPlanProbeOutcome.MISSING_PROGRAM
    return AttestPlanProbeOutcome.SUPPORTED


# stringly: edge
def _probe_outcome_label(outcome: AttestPlanProbeOutcome) -> str:
    match outcome:
        case AttestPlanProbeOutcome.SUPPORTED:
            return "supported"
        case AttestPlanProbeOutcome.EXECUTION_FAILED:
            return "execution-failed"
        case AttestPlanProbeOutcome.INVALID_JSON:
            return "invalid-json"
        case AttestPlanProbeOutcome.INVALID_SCHEMA:
            return "invalid-schema"
        case AttestPlanProbeOutcome.MISSING_REQUIRED_GATES:
            return "missing-required-gates"
        case AttestPlanProbeOutcome.MISSING_PYRIGHTER:
            return "missing-pyrighter"
        case AttestPlanProbeOutcome.MISSING_PROGRAM:
            return "missing-program"
        case AttestPlanProbeOutcome.MISSING_FORMAT_REENTRANCY_SANCTION:
            return "missing-format-reentrancy-sanction"


def _format_probe_fallback_note(
    outcome: AttestPlanProbeOutcome,
    soldr_bin: str,
    returncode: int,
) -> str:
    if outcome is AttestPlanProbeOutcome.MISSING_PYRIGHTER:
        return (
            f"push_lint: host soldr ({soldr_bin}) lacks {PYTHON_PYRIGHTER_GATE.wire()}; "
            "auto-falling back to legacy ci/local_gate.py fan-out"
        )
    return (
        f"push_lint: attest-plan probe returned {_probe_outcome_label(outcome)} "
        f"for {soldr_bin} (exit={returncode}); "
        "auto-falling back to legacy ci/local_gate.py fan-out"
    )


async def soldr_supports_attest_plan(
    root: Path,
    *,
    with_python_tests: bool = False,
    python_changed: bool = True,
    which: Callable[[str], str | None] = shutil.which,
    client_factory: Callable[[AsyncSoldrOptions], AsyncSoldrClient] = AsyncSoldrClient,
) -> bool:
    """Return True when the installed `soldr` binary supports `soldr lint attest-plan`
    with current policy/Rust/pyrighter gates and every planned command is on PATH
    (soldr#5556, soldr#5798).

    Captures stdout and stderr separately via temp files (PY-003) so stderr notices
    (such as global-binary delegation banners) never corrupt JSON parsing, and
    fails closed on any non-zero exit, JSON error, or missing capability gate.
    """
    soldr_bin = which("soldr") or "soldr"
    probe_req = SoldrLintAttestPlanRequest(
        python_changed=True,
        with_python_tests=with_python_tests,
        explain_plan=True,
        json_format=True,
        deadline_secs=30.0,
    )
    try:
        probe = await client_factory(AsyncSoldrOptions(cwd=root)).lint_attest_plan(
            probe_req, cwd=root, check=False
        )
    except (OSError, AsyncSoldrError):
        print(
            f"push_lint: attest-plan probe failed to run {soldr_bin}; "
            "auto-falling back to legacy ci/local_gate.py fan-out",
            flush=True,
        )
        return False
    require_pyrighter = python_changed and repo_requires_pyrighter(root)
    outcome = evaluate_attest_plan_probe(
        probe.returncode,
        probe.stdout,
        require_python_tests=with_python_tests,
        require_pyrighter=require_pyrighter,
    )
    if outcome is not AttestPlanProbeOutcome.SUPPORTED:
        print(
            _format_probe_fallback_note(outcome, soldr_bin, probe.returncode),
            flush=True,
        )
    return outcome is AttestPlanProbeOutcome.SUPPORTED


async def _run_legacy_fanout(
    base: str,
    python_changed: bool,
    run_py_tests: bool,
    deps: PushLintDeps,
    *,
    rust_unchanged: bool = False,
) -> int:
    policy_status = await deps.run_local_gate(["--lane", "guards"], base_ref=base)
    if policy_status:
        return policy_status
    py_status = await deps.run_python_lint(deps.run_local_gate) if python_changed else 0
    if py_status:
        return py_status
    if rust_unchanged:
        print(
            "Rust lint skipped (rust/all/unchanged): "
            "0 Rust/build/include_str! inputs changed vs verified base",
            flush=True,
        )
    else:
        rust_status = await deps.run_rust_lint()
        if rust_status:
            return rust_status
    if run_py_tests:
        return await deps.run_python_tests(deps.run_local_gate)
    print(
        "Python tests skipped (python/all/pytest-unchanged): "
        "0 Python/workflow/test inputs changed vs verified base",
        flush=True,
    )
    return 0


def _required_plan_gates(
    repo_root: Path,
    *,
    use_rust_unchanged: bool,
    python_changed: bool,
    run_py_tests: bool,
) -> set[str]:
    if use_rust_unchanged:
        required: set[str] = {
            RUST_UNCHANGED_GATE.wire(),
            GENERAL_LINT_POLICY_GATE.wire(),
        }
    else:
        targets = declared_targets(repo_root)
        required = required_rust_gates(targets) | {GENERAL_LINT_POLICY_GATE.wire()}
    if python_changed:
        required.update(
            {
                PYTHON_RUFF_FORMAT_GATE.wire(),
                PYTHON_RUFF_CHECK_GATE.wire(),
                PYTHON_PYRIGHTER_GATE.wire(),
                PYTHON_PY_POLICY_GATE.wire(),
                PYTHON_LINT_STRINGLY_GATE.wire(),
            }
        )
    if run_py_tests:
        required.add(PYTHON_TESTS_GATE.wire())
    return required


async def run_lint_async(
    base: str,
    python_changed: bool,
    *,
    root: Path | None = None,
    with_python_tests: bool | None = None,
    remote_only: bool | None = None,
    rust_unchanged: bool | None = None,
    deps: PushLintDeps | None = None,
) -> int:
    active = PushLintDeps() if deps is None else deps
    repo_root = root if root is not None else Path.cwd()
    run_py_tests = (
        with_python_tests
        if with_python_tests is not None
        else (
            _env.flag(EnvKey.SOLDR_PUSH_PYTHON_TESTS)
            or not await active.can_use_python_tests_unchanged(
                repo_root, base, "HEAD", check_clean=False
            )
        )
    )
    use_remote_only = (
        remote_only if remote_only is not None else _env.flag(EnvKey.SOLDR_REMOTE_ONLY)
    )
    use_rust_unchanged = (
        rust_unchanged
        if rust_unchanged is not None
        else await active.can_use_rust_unchanged(repo_root, base, "HEAD")
    )
    if _env.flag(EnvKey.SOLDR_PUSH_LEGACY_FANOUT):
        return await _run_legacy_fanout(
            base,
            python_changed,
            run_py_tests,
            active,
            rust_unchanged=use_rust_unchanged,
        )

    require_plan = use_remote_only or _env.flag(EnvKey.SOLDR_PUSH_REQUIRE_ATTEST_PLAN)
    if not require_plan and not await active.supports_attest_plan(
        repo_root,
        with_python_tests=run_py_tests,
        python_changed=python_changed,
        which=active.which,
        client_factory=active.soldr_client,
    ):
        return await _run_legacy_fanout(
            base,
            python_changed,
            run_py_tests,
            active,
            rust_unchanged=use_rust_unchanged,
        )

    required = _required_plan_gates(
        repo_root,
        use_rust_unchanged=use_rust_unchanged,
        python_changed=python_changed,
        run_py_tests=run_py_tests,
    )

    with tempfile.TemporaryDirectory(prefix="soldr-attest-plan-") as tmp:
        report_path = Path(tmp) / "attest-plan-report.json"
        plan_req = _soldr_plan_request(
            base,
            python_changed,
            report_path,
            with_guards=True,
            with_python_tests=run_py_tests,
            remote_only=use_remote_only and not use_rust_unchanged,
        )
        status = (
            await active.soldr_client(
                AsyncSoldrOptions(cwd=repo_root)
            ).lint_attest_plan(
                plan_req,
                cwd=repo_root,
                stdio_mode=StdioMode.INHERIT,
                check=False,
            )
        ).returncode
        if status:
            return status
        if not report_path.is_file():
            print(
                "push_lint: soldr lint attest-plan did not write its report",
                file=sys.stderr,
            )
            return 1
        report: object = json.loads(report_path.read_text(encoding="utf-8"))
        check = validate_plan_report(report, required)
        if not check.ok:
            print(f"push_lint: {check.reason}", file=sys.stderr)
            return 1
    if not python_changed:
        print("Python lint skipped: no Python inputs changed", flush=True)
    if not run_py_tests:
        print(
            "Python tests skipped (python/all/pytest-unchanged): "
            "0 Python/workflow/test inputs changed vs verified base",
            flush=True,
        )
    return 0


def run_lint(
    base: str,
    python_changed: bool,
    *,
    root: Path | None = None,
    with_python_tests: bool | None = None,
    remote_only: bool | None = None,
    rust_unchanged: bool | None = None,
    deps: PushLintDeps | None = None,
) -> int:
    return asyncio.run(
        run_lint_async(
            base,
            python_changed,
            root=root,
            with_python_tests=with_python_tests,
            remote_only=remote_only,
            rust_unchanged=rust_unchanged,
            deps=deps,
        )
    )


async def check_rustfmt() -> int:
    """Run the format check that `rust/all/ci-static` covers (soldr#5261).

    Checked here, and not only in the plan, because the installed soldr may
    predate that step. A missing soldr fails closed.
    """
    try:
        return (
            await AsyncSoldrClient(AsyncSoldrOptions(cwd=Path.cwd())).execute(
                SoldrLintFmtRequest(),
                cwd=Path.cwd(),
                stdio_mode=StdioMode.INHERIT,
                check=False,
            )
        ).returncode
    except AsyncSoldrError as exc:
        if exc.kind is AsyncSoldrErrorKind.UNAVAILABLE:
            print(
                "push lint: soldr is not on PATH, so rustfmt cannot run; "
                "nothing is attested",
                file=sys.stderr,
            )
            return 127
        raise
    except FileNotFoundError:
        print(
            "push lint: soldr is not on PATH, so rustfmt cannot run; "
            "nothing is attested",
            file=sys.stderr,
        )
        return 127


class DefaultBase(Protocol):
    """`prooft.runner.default_base`: the base branch to lint against."""

    def __call__(self, repo: _RepoLike, remote: str, /) -> str: ...


@dataclass(frozen=True)
class ProoftModules:
    """The `prooft` repo entry points and the Python attestation rule."""

    open_repo: Callable[[str], _RepoLike]
    default_base: DefaultBase
    python_rule: PythonAttestationRule


def _load_prooft_modules() -> ProoftModules:
    """Load `prooft` at run time. Its members are read once, here, into typed fields."""
    prooft = importlib.import_module("prooft")
    runner = importlib.import_module("prooft.runner")
    return ProoftModules(
        open_repo=prooft.open,
        default_base=runner.default_base,
        python_rule=load_python_attestation_rule(),
    )


@dataclass(frozen=True)
class PushLintDeps:
    """Every call the push lint makes to another tool or module.

    Each default is the real function, read when a `PushLintDeps` is built (each
    entry point builds one per call). A test passes a `PushLintDeps` with only the
    fields it replaces, so no test patches a module attribute.
    """

    run_local_gate: LocalGateRunner = field(
        default_factory=lambda: local_gate.main_async
    )
    run_python_lint: Callable[[LocalGateRunner], Awaitable[int]] = field(
        default_factory=lambda: run_python_lint
    )
    run_python_tests: Callable[[LocalGateRunner], Awaitable[int]] = field(
        default_factory=lambda: run_python_tests
    )
    run_rust_lint: Callable[[], Awaitable[int]] = field(
        default_factory=lambda: run_rust_lint_async
    )
    supports_attest_plan: SupportsAttestPlan = field(
        default_factory=lambda: soldr_supports_attest_plan
    )
    can_use_rust_unchanged: CanUseUnchanged = field(
        default_factory=lambda: rust_attestation.can_use_rust_unchanged
    )
    can_use_python_tests_unchanged: CanUseUnchanged = field(
        default_factory=lambda: python_test_attestation.can_use_python_tests_unchanged
    )
    which: WhichFn = field(default_factory=lambda: shutil.which)
    soldr_client: SoldrClientFactory = field(default_factory=lambda: AsyncSoldrClient)
    fetch_base: Callable[[str, str], Awaitable[str]] = field(
        default_factory=lambda: fetch_base_async
    )
    check_rustfmt: Callable[[], Awaitable[int]] = field(
        default_factory=lambda: check_rustfmt
    )
    lint_all: LintAll = field(default_factory=lambda: run_lint_async)
    load_prooft: Callable[[], ProoftModules] = field(
        default_factory=lambda: _load_prooft_modules
    )


async def maybe_emit_v3_proof_async(
    repo_root: Path,
    head_sha: str,
    *,
    rust_unchanged: bool,
    python_changed: bool,
    python_tests_unchanged: bool = True,
    secs: int,
) -> proof_v3_pilot.DualEmitResult | None:
    """Emit compact single-line `Ci-Proof:` v3 trailer(s) in dual-compat mode (soldr#5579).

    Only amends when `ci-attestations.yml` declares v3 `domains:`/`surfaces:`
    and `head_sha` matches `repo_root`'s actual Git HEAD commit.
    """
    if not await proof_v3_pilot.policy_has_v3_surfaces(repo_root):
        return None
    try:
        actual_head = await AsyncGitClient.for_attestation(repo_root).rev_parse(
            Revision("HEAD")
        )
    except (AsyncGitError, OSError):
        return None
    if actual_head != head_sha:
        return None
    surfaces = proof_v3_pilot.select_surfaces_for_push(
        rust_unchanged=rust_unchanged,
        python_changed=python_changed,
        python_tests_unchanged=python_tests_unchanged,
    )
    return await proof_v3_pilot.emit_commit_proofs(
        repo_root,
        surfaces=surfaces,
        secs=secs,
        head=head_sha,
        amend=True,
    )


def maybe_emit_v3_proof(
    repo_root: Path,
    head_sha: str,
    *,
    rust_unchanged: bool,
    python_changed: bool,
    python_tests_unchanged: bool = True,
    secs: int,
) -> proof_v3_pilot.DualEmitResult | None:
    return asyncio.run(
        maybe_emit_v3_proof_async(
            repo_root,
            head_sha,
            rust_unchanged=rust_unchanged,
            python_changed=python_changed,
            python_tests_unchanged=python_tests_unchanged,
            secs=secs,
        )
    )


async def _main_async(deps: PushLintDeps | None = None) -> int:
    active = PushLintDeps() if deps is None else deps
    modules = active.load_prooft()
    repo = modules.open_repo(".")
    if not repo.git.is_clean():
        raise ValueError("commit the working tree before running the push lint lane")
    head = repo.commit()
    remote = _env.get(EnvKey.SOLDR_PUSH_REMOTE, "origin")
    branch = _env.get(EnvKey.SOLDR_PUSH_BASE) or modules.default_base(repo, remote)
    base = await active.fetch_base(remote, branch)
    rule = modules.python_rule
    changed = rule.python_changed(Path.cwd(), base, head.sha)
    rust_unchanged = await active.can_use_rust_unchanged(
        Path.cwd(), base, head.sha, check_clean=True
    )
    python_tests_unchanged = await active.can_use_python_tests_unchanged(
        Path.cwd(), base, head.sha, check_clean=True
    )
    start = time.monotonic()
    # Even an unchanged Rust tree needs the current workflow policy scan.
    status = await active.check_rustfmt()
    if status:
        return status
    status = await active.lint_all(
        base,
        changed,
        with_python_tests=not python_tests_unchanged,
        rust_unchanged=rust_unchanged,
        deps=active,
    )
    if status:
        return status
    if repo.commit().sha != head.sha or not repo.git.is_clean():
        raise ValueError("lint changed the commit or worktree")
    gates: tuple[GatePathLike, ...] = (
        rule.PYTHON_LINT_PYRIGHTER if changed else (rule.PYTHON_UNCHANGED,)
    )
    pytest_gate = (
        PYTHON_PYTEST_UNCHANGED_GATE.wire()
        if python_tests_unchanged
        else PYTHON_PYTEST_GATE.wire()
    )
    to_stamp = [gate.path for gate in gates] + [pytest_gate]
    if rust_unchanged:
        to_stamp = [
            GENERAL_LINT_POLICY_GATE.wire(),
            RUST_UNCHANGED_GATE.wire(),
            *to_stamp,
        ]
    elapsed = int(time.monotonic() - start)
    repo.stamp(to_stamp, secs=elapsed)
    await maybe_emit_v3_proof_async(
        repo.root,
        repo.commit().sha,
        rust_unchanged=rust_unchanged,
        python_changed=changed,
        python_tests_unchanged=python_tests_unchanged,
        secs=elapsed,
    )
    return 0


def main(deps: PushLintDeps | None = None) -> int:
    return asyncio.run(_main_async(deps))


if __name__ == "__main__":
    raise SystemExit(main())
