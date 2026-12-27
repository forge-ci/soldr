"""Decode the CI Pre contract once. No YAML nodes escape this module."""

from __future__ import annotations

from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import NewType

import yaml


class WorkflowFile(Enum):
    CI = "ci.yml"
    PRE = "ci-pre.yml"
    BUDGET = "cache-budget.yml"


# The CI graph is open-ended. Only these jobs have special roles in CI Pre.
JobId = NewType("JobId", str)
OWNER = JobId("owner-attestation")
MODE = JobId("ci-mode")
LINT = JobId("lint")
PYTHON = JobId("python-tests")
LINUX = JobId("build-linux-x64")
PRE = JobId("ci-pre")
JANITOR = JobId("cache-janitor")
BUDGET = JobId("cache-budget")
QUEUE_JANITOR = JobId("queue-cache-janitor")
PLAN = JobId("plan")
CLEANUP = JobId("closed-pr-cleanup")
SWEEP = JobId("queue-cache-sweep")
PRE_WORKFLOW = "./.github/workflows/ci-pre.yml"


class Field(Enum):
    WITH = "with"
    NEEDS = "needs"
    JOBS = "jobs"
    STEPS = "steps"
    CONDITION = "if"
    PERMISSIONS = "permissions"
    CONCURRENCY = "concurrency"
    ENV = "env"


StepId = NewType("StepId", str)


class AdmissionStep(Enum):
    SCAN = "python-policy"
    VERIFY = "verify"
    DECIDE = "decide"


class Gate(Enum):
    EVERY_PR = "${{ github.event.pull_request.number != null }}"
    CHECK_PYTHON = "${{ inputs.check-pr-python }}"
    RUN_JANITOR = "${{ fromJSON(needs.plan.outputs.plan).run_janitor }}"
    RUN_BUDGET = "${{ fromJSON(needs.plan.outputs.plan).run_budget }}"


class Access(Enum):
    READ = "read"
    WRITE = "write"
    NONE = "none"


class Event(Enum):
    CALL = "workflow_call"
    PUSH = "push"
    PR = "pull_request"
    RUN = "workflow_run"
    DISPATCH = "workflow_dispatch"
    SCHEDULE = "schedule"
    QUEUE = "merge_group"


@dataclass(frozen=True)
class Trigger:
    event: Event
    branches: tuple[str, ...] = ()
    ignored: tuple[str, ...] = ()
    workflows: tuple[str, ...] = ()
    actions: tuple[str, ...] = ()
    ignored_paths: tuple[str, ...] = ()
    ignored_tags: tuple[str, ...] = ()


@dataclass(frozen=True)
class Permissions:
    contents: Access | None = None
    actions: Access | None = None
    pull_requests: Access | None = None
    id_token: Access | None = None


@dataclass(frozen=True)
class Concurrency:
    group: str
    cancel_in_progress: bool


@dataclass(frozen=True)
class WorkflowConcurrency:
    group: str
    cancel_in_progress: bool | str


@dataclass(frozen=True)
class PreInputs:
    run_janitor: bool | Gate
    run_budget: bool | Gate | None = None
    check_owner: bool | None = None
    check_python: Gate | None = None


@dataclass(frozen=True)
class Checkout:
    ref: str
    sparse: tuple[str, ...]
    repository: str
    path: str
    persist_credentials: bool
    cone: bool
    depth: int
    clone_filter: str
    submodules: str | bool


@dataclass(frozen=True)
class ActionInput:
    name: str
    value: bool | int | str


def parse_action_inputs(raw: object) -> tuple[ActionInput, ...]:
    if not isinstance(raw, dict):
        raise ValueError("expected an input mapping")
    fields: list[ActionInput] = []
    for name, value in raw.items():
        if not isinstance(value, (str, int, bool)):
            raise ValueError(f"invalid action input {name}")
        fields.append(ActionInput(_text(name), value))
    return tuple(fields)


@dataclass(frozen=True)
class Step:
    identifier: StepId | None
    inputs: tuple[ActionInput, ...]
    uses: str
    run: str
    checks_python: bool
    checkout: Checkout | None
    directory: str
    continue_on_error: bool
    require_live: str
    pr_ref: str


@dataclass(frozen=True)
class Job:
    key: JobId
    name: str
    uses: str
    condition: str
    runs_on: str
    timeout: int | None
    needs: frozenset[JobId]
    inputs: PreInputs | tuple[ActionInput, ...]
    continue_on_error: bool
    permissions: Permissions
    concurrency: Concurrency | None
    steps: tuple[Step, ...]
    outputs: tuple[str, ...] = ()

    def step(self, identifier: AdmissionStep) -> Step:
        return next(step for step in self.steps if step.identifier == identifier.value)

    @property
    def checkouts(self) -> tuple[Checkout, ...]:
        return tuple(s.checkout for s in self.steps if s.checkout is not None)

    @property
    def commands(self) -> str:
        return " ".join(s.run for s in self.steps)


@dataclass(frozen=True)
class Workflow:
    name: str
    triggers: tuple[Trigger, ...]
    jobs: tuple[Job, ...]
    has_concurrency: bool
    python_default: bool | None
    concurrency: WorkflowConcurrency | None = None

    def job(self, key: JobId) -> Job:
        return next(job for job in self.jobs if job.key == key)

    def trigger(self, event: Event) -> Trigger:
        return next(t for t in self.triggers if t.event is event)


# Wire boundary. Missing optional fields have explicit defaults; malformed
# values are errors, not falsey flags or accidental iterables of mapping keys.
def _text(value: object) -> str:
    if not isinstance(value, str):
        raise ValueError(f"expected string, got {value!r}")
    return value


def _boolean(value: object) -> bool:
    if not isinstance(value, bool):
        raise ValueError(f"expected boolean, got {value!r}")
    return value


def _names(value: object) -> tuple[str, ...]:
    if not isinstance(value, list):
        raise ValueError(f"expected list, got {value!r}")
    return tuple(_text(item) for item in value)


def parse_needs(raw: object) -> frozenset[JobId]:
    names = (raw,) if isinstance(raw, str) else _names(raw)
    return frozenset(JobId(name) for name in names)


def parse_inputs(raw: object) -> PreInputs:
    if not isinstance(raw, dict) or set(raw) - {
        "run-janitor",
        "run-budget",
        "check-owner-attestation",
        "check-pr-python",
    }:
        raise ValueError("invalid CI Pre inputs")
    janitor = raw["run-janitor"]
    budget = raw.get("run-budget")
    return PreInputs(
        run_janitor=janitor if isinstance(janitor, bool) else Gate(janitor),
        run_budget=(
            None
            if budget is None
            else (budget if isinstance(budget, bool) else Gate(budget))
        ),
        check_owner=_boolean(raw["check-owner-attestation"])
        if "check-owner-attestation" in raw
        else None,
        check_python=Gate(raw["check-pr-python"]) if "check-pr-python" in raw else None,
    )


def parse_step(raw: object) -> Step:
    if not isinstance(raw, dict):
        raise ValueError("expected a workflow step")
    uses = _text(raw.get("uses", ""))
    checkout = None
    options = raw.get(Field.WITH.value, {})
    inputs = parse_action_inputs(options)
    if uses.startswith("actions/checkout@"):
        depth = options.get("fetch-depth", 1)
        if type(depth) is not int or depth < 0:
            raise ValueError("expected nonnegative checkout depth")
        submodules = options.get("submodules", False)
        if not isinstance(submodules, (str, bool)):
            raise ValueError("invalid submodule selection")
        checkout = Checkout(
            ref=_text(options.get("ref", "")),
            depth=depth,
            clone_filter=_text(options.get("filter", "")),
            submodules=submodules,
            sparse=tuple(_text(options.get("sparse-checkout", "")).splitlines()),
            repository=_text(options.get("repository", "")),
            path=_text(options.get("path", "")),
            persist_credentials=_boolean(options.get("persist-credentials", True)),
            cone=_boolean(options.get("sparse-checkout-cone-mode", True)),
        )
    env = raw.get(Field.ENV.value, {})
    if not isinstance(env, dict):
        raise ValueError("expected step environment")
    return Step(
        identifier=StepId(_text(raw["id"])) if "id" in raw else None,
        inputs=inputs,
        uses=uses,
        run=_text(raw.get("run", "")),
        checks_python=_text(raw.get(Field.CONDITION.value, ""))
        == Gate.CHECK_PYTHON.value,
        checkout=checkout,
        directory=_text(raw.get("working-directory", "")),
        continue_on_error=_boolean(raw.get("continue-on-error", False)),
        require_live=_text(env.get("REQUIRE_LIVE", "")),
        pr_ref=_text(env.get("PR_REF", "")),
    )


def parse_job(key: JobId, raw: object) -> Job:
    if not isinstance(raw, dict):
        raise ValueError(f"invalid job: {key}")
    uses = _text(raw.get("uses", ""))
    timeout = raw.get("timeout-minutes")
    if timeout is not None and type(timeout) is not int:
        raise ValueError(f"invalid timeout: {key}")
    group = None
    if Field.CONCURRENCY.value in raw:
        lock = raw[Field.CONCURRENCY.value]
        if not isinstance(lock, dict):
            raise ValueError(f"invalid concurrency: {key}")
        group = Concurrency(_text(lock["group"]), _boolean(lock["cancel-in-progress"]))
    permissions = raw.get(Field.PERMISSIONS.value, {})
    if not isinstance(permissions, dict):
        raise ValueError(f"invalid permissions: {key}")
    steps = raw.get(Field.STEPS.value, [])
    if not isinstance(steps, list):
        raise ValueError(f"invalid steps: {key}")
    raw_outputs = raw.get("outputs", {})
    if not isinstance(raw_outputs, dict):
        raise ValueError(f"invalid outputs: {key}")
    return Job(
        key=key,
        name=_text(raw.get("name", "")),
        uses=uses,
        condition=_text(raw.get(Field.CONDITION.value, "")),
        runs_on=_text(raw.get("runs-on", "")),
        timeout=timeout,
        needs=parse_needs(raw.get(Field.NEEDS.value, [])),
        inputs=parse_inputs(raw[Field.WITH.value])
        if uses == PRE_WORKFLOW
        else parse_action_inputs(raw.get(Field.WITH.value, {})),
        continue_on_error=_boolean(raw.get("continue-on-error", False)),
        permissions=Permissions(
            **{_text(k).replace("-", "_"): Access(v) for k, v in permissions.items()}
        ),
        concurrency=group,
        steps=tuple(parse_step(step) for step in steps),
        outputs=tuple(_text(k) for k in raw_outputs),
    )


def _parse_workflow_concurrency(lock: object, path: Path) -> WorkflowConcurrency | None:
    if lock is None:
        return None
    if not isinstance(lock, dict):
        raise ValueError(f"invalid workflow concurrency: {path}")
    cancel = lock["cancel-in-progress"]
    if not isinstance(cancel, (bool, str)):
        raise ValueError(f"invalid workflow cancel-in-progress: {path}")
    return WorkflowConcurrency(_text(lock["group"]), cancel)


def load_workflow(source: WorkflowFile) -> Workflow:
    path = Path(__file__).resolve().parents[1] / ".github/workflows" / source.value
    raw: object = yaml.safe_load(path.read_text(encoding="utf-8"))
    if not isinstance(raw, dict) or not isinstance(raw.get(Field.JOBS.value), dict):
        raise ValueError(f"invalid workflow: {path}")
    # PyYAML interprets the unquoted GitHub Actions key `on` as True.
    events = raw.get("on", raw.get(True))
    if not isinstance(events, dict):
        raise ValueError(f"invalid workflow triggers: {path}")
    default = None
    triggers = []
    for name, options in events.items():
        event = Event(name)
        if event is Event.CALL:
            declared = options["inputs"]["check-pr-python"]
            if declared["type"] != "boolean":
                raise ValueError("check-pr-python must be boolean")
            default = _boolean(declared["default"])
        details = options if isinstance(options, dict) else {}
        if event in {Event.PUSH, Event.PR, Event.RUN, Event.QUEUE}:
            if not isinstance(options, dict) or set(details) - {
                "branches",
                "branches-ignore",
                "workflows",
                "types",
                "paths-ignore",
                "tags-ignore",
            }:
                raise ValueError(f"unexpected trigger filter on {event}")
        triggers.append(
            Trigger(
                event,
                branches=_names(details.get("branches", [])),
                ignored=_names(details.get("branches-ignore", [])),
                workflows=_names(details.get("workflows", [])),
                actions=_names(details.get("types", [])),
                ignored_paths=_names(details.get("paths-ignore", [])),
                ignored_tags=_names(details.get("tags-ignore", [])),
            )
        )
    top_concurrency = _parse_workflow_concurrency(
        raw.get(Field.CONCURRENCY.value), path
    )
    return Workflow(
        name=_text(raw["name"]),
        triggers=tuple(triggers),
        jobs=tuple(
            parse_job(JobId(_text(key)), job)
            for key, job in raw[Field.JOBS.value].items()
        ),
        has_concurrency=top_concurrency is not None,
        python_default=default,
        concurrency=top_concurrency,
    )
