"""Recheck exact writer receipts for Soldr lint and Python tests only.

The generic queue gate still controls all other jobs. Its surface-changed
decision can describe an inexact group, so independently bind the single
current PR and its receipts to the checked-out queue tree.
"""

# pyright: strict
from __future__ import annotations

import argparse
import ast
import importlib
import re
import sys
from dataclasses import dataclass, replace
from enum import Enum
from pathlib import Path
from typing import Final, NamedTuple, TypedDict, cast

for _root in (
    Path(__file__).resolve().parents[2] / "src",
    Path(__file__).resolve().parent,
):
    if str(_root) not in sys.path:
        sys.path.insert(0, str(_root))  # pyright: ignore[reportSysPathMutation]

import soldr._env as _env  # noqa: E402
from soldr._env import EnvKey  # noqa: E402

_SHA = re.compile(r"[0-9a-f]{40}")
_SCOPE: Final = "forge-ci/soldr"
_QUEUE_BASE: Final = "main"
_FULL_LABEL: Final = "ci-full"
_WRITER_PERMISSIONS: Final = frozenset({"admin", "maintain", "write"})
_ENFORCE_MODE: Final = "enforce"
_LINT_JOB: Final = "ci.yml:lint"
_GUARDS_SURFACE: Final = "soldr-lint-guards"
_GUARDS_DOMAIN: Final = "repo_all"
_LOCAL_GATE_SURFACE: Final = "soldr-local-gate"
_TESTS_SURFACE: Final = "soldr-python-tests"
_TESTS_DOMAIN: Final = "python_tests"
_CHECKS_FUNCTION: Final = "checks"
_LINT_LIST: Final = "lint"


@dataclass(frozen=True)
class Coverage:
    lint: bool = False
    tests: bool = False


class _Repo(TypedDict):
    full_name: str


class _Head(TypedDict):
    repo: _Repo
    sha: str


class _Base(TypedDict):
    sha: str
    repo: _Repo
    ref: str


class _Label(TypedDict):
    name: str


class _Pull(TypedDict):
    head: _Head
    base: _Base
    labels: list[_Label]


def _git(repo: Path, *args: str) -> str:
    # The same pinned dependency used by verify_owner_attestation.py.
    result: str | None = importlib.import_module("ci_lint.attestations")._git(
        repo, *args
    )
    if result is None:
        raise ValueError("unavailable Git object")
    return result.strip()


def _sdist_guard(source: str) -> bool:
    """Match an active guard in checks(), never comments or a dormant function."""
    expected = ast.parse(
        'Check("Verify PyPI sdist packaging", (*script("build_release_sdist.py", "--with", "maturin"), "check"), Lane.GUARDS, launches_soldr=True)',
        mode="eval",
    ).body
    for fn in ast.parse(source).body:
        if not isinstance(fn, ast.FunctionDef) or fn.name != _CHECKS_FUNCTION:
            continue
        for stmt in fn.body:
            if (
                isinstance(stmt, ast.Assign)
                and isinstance(stmt.value, ast.List)
                and any(
                    isinstance(target, ast.Name) and target.id == _LINT_LIST
                    for target in stmt.targets
                )
            ):
                return any(
                    ast.dump(item) == ast.dump(expected) for item in stmt.value.elts
                )
    return False


def parse_same_gate(repo: Path, base: str, head: str) -> bool:
    # Step display names aren't part of the executable local contract.
    gate = importlib.import_module("ci_lint.local_gate")
    old = gate.load_gate_config_at(repo, base)
    new = gate.load_gate_config_at(repo, head)
    if old.findings or new.findings or not old.config or not new.config:
        return False
    return old.config == replace(
        new.config, setup_steps=old.config.setup_steps
    ) and not _git(repo, "diff", "--name-only", base, head, "--", "ci-attestations.yml")


def _coverage(repo: Path, base: str, head: str, *, queue: bool) -> Coverage:
    trust = importlib.import_module("ci_lint.gate_trust")
    v3 = importlib.import_module("ci_lint.proof_v3")
    policy = trust._resolve_base_trust(repo, base)
    if not policy or not policy.definition or not policy.definition.proof_policy:
        return Coverage()
    skips: tuple[str, ...] = policy.trust.skip
    if policy.trust.mode != _ENFORCE_MODE or _LINT_JOB not in skips:
        return Coverage()
    if queue and trust.audit_sampled(head, policy.trust.audit_rate):
        return Coverage()
    if not parse_same_gate(repo, base, head):
        return Coverage()
    proofs = v3.verify_proof_on_commit(
        repo,
        head,
        policy.definition.proof_policy,
        expected_scope=_SCOPE,
        allow_stamp=True,
    )
    if proofs.malformed or proofs.errors:
        return Coverage()
    valid = [s for s in proofs.statuses if s.state is v3.ProofState.VALID]
    lint = any(
        s.surface == _LOCAL_GATE_SURFACE
        and {"repo_all", "rust_workspace", "python_static"}.issubset(s.domains)
        for s in valid
    )
    test_surface = policy.definition.proof_policy.surface(_TESTS_SURFACE)
    # A verified writer with unchanged Rust emits separate guard and pytest
    # proofs (#5911). Packaging runs in GUARDS. This grants no lint credit
    # and leaves the queue and protected-main proof requirements unchanged.
    guards = policy.definition.proof_policy.surface(_GUARDS_SURFACE)
    packaging = lint or (
        not queue
        and guards is not None
        and "general/all/lint-policy" in cast(tuple[str, ...], guards.proves_gates)
        and any(
            s.surface == _GUARDS_SURFACE
            and _GUARDS_DOMAIN in cast(tuple[str, ...], s.domains)
            for s in valid
        )
    )
    tests = (
        packaging
        and bool(
            test_surface
            and "ci.yml:python-tests" in cast(tuple[str, ...], test_surface.proves_jobs)
            and "python/all/pytest" in cast(tuple[str, ...], test_surface.proves_gates)
        )
        and any(
            s.surface == _TESTS_SURFACE
            and _TESTS_DOMAIN in cast(tuple[str, ...], s.domains)
            for s in valid
        )
    )
    if tests:
        tests = bool(
            _git(repo, "ls-tree", head, "--", ".github/scripts/build_release_sdist.py")
        ) and _sdist_guard(_git(repo, "show", f"{head}:ci/local_gate.py"))
    return Coverage(lint, tests)


class _Event(TypedDict):
    pull_request: _Pull


def _queue_writer(repo: Path, base: str, head: str) -> str | None:
    queue = importlib.import_module("ci_lint.merge_queue_trust")
    cli = importlib.import_module("ci_lint.local_gate_cli")
    mode = importlib.import_module("ci_mode")
    event = queue.merge_group_event(cli._event_payload(), _SCOPE)
    if not event or (event.repo_slug, event.base_sha, event.head_sha) != (
        _SCOPE,
        base,
        head,
    ):
        return None
    ref = queue.parse_queue_ref(event.head_ref)
    if not ref or ref.base != _QUEUE_BASE or ref.base_sha != base:
        return None
    if _git(repo, "merge-base", base, "refs/remotes/origin/main") != base:
        return None
    token = _env.require(EnvKey.GITHUB_TOKEN)
    current = mode.lookup_current_pull_request(
        {"number": ref.pr, "pull_request": {"base": {"repo": {"full_name": _SCOPE}}}},
        _SCOPE,
        token,
    )
    if not current:
        return None
    pull = cast(_Event, current)["pull_request"]
    pr_head = pull["head"]["sha"]
    if (
        pull["base"]["ref"] != ref.base
        or pull["head"]["repo"]["full_name"] != _SCOPE
        or not _SHA.fullmatch(pr_head)
        or any(label["name"] == _FULL_LABEL for label in pull["labels"])
        or mode.lookup_author_permission(current, _SCOPE, token)
        not in _WRITER_PERMISSIONS
    ):
        return None
    parents = _git(repo, "show", "-s", "--format=%P", head).split()
    if parents not in ([base], [base, pr_head]):
        return None
    if _git(repo, "rev-parse", f"{head}^{{tree}}") != _git(
        repo, "rev-parse", f"{pr_head}^{{tree}}"
    ):
        return None
    return pr_head


class _ProofEvent(Enum):
    PUSH = "push"
    MERGE_GROUP = "merge_group"
    PULL_REQUEST = "pull_request"
    OTHER = "other"


def _parse_proof_event(raw: object) -> _ProofEvent:
    # Trust checks require exact event names, including for queue run receipts.
    if isinstance(raw, str):
        try:
            return _ProofEvent(raw)
        except ValueError:
            return _ProofEvent.OTHER
    return _ProofEvent.OTHER


_MAIN: Final = "refs/heads/main"
_QUEUE_WORKFLOW: Final = ".github/workflows/ci.yml"
_CLOSED: Final = "closed"
_SUCCESS: Final = "success"
_LANES: Final = frozenset({"rust", "py-static"})
_COMPONENTS: Final = frozenset(
    {"python/all/pyrighter", "python/all/ruff-check", "python/all/ruff-format"}
)
_MARKERS: Final = frozenset(
    {"rust/all/unchanged", "python/all/unchanged", "python/all/static"}
)


def _api(path: str, token: str) -> object:
    external = importlib.import_module("owner_external_attestation")
    status, payload = external.github_api_fetch(
        f"https://api.github.com/repos/{_SCOPE}/{path}", token
    )
    if status != 200:
        raise ValueError("GitHub provenance unavailable")
    return payload


class _Push(TypedDict):
    ref: str
    repository: _Repo
    before: str
    after: str
    forced: bool
    deleted: bool
    created: bool


class _Merged(_Pull):
    number: int
    state: str
    merged_at: str
    merge_commit_sha: str


class _Run(TypedDict):
    event: str
    path: str
    conclusion: str
    head_branch: str
    head_sha: str
    repository: _Repo


class _Runs(TypedDict):
    workflow_runs: list[_Run]


def _merged_writer(repo: Path, base: str, head: str) -> str | None:
    """Require the actual merged PR and a successful single-PR queue run at this SHA."""
    event = cast(
        _Push, importlib.import_module("ci_lint.local_gate_cli")._event_payload()
    )
    if (
        _env.get(EnvKey.GITHUB_REF) != _MAIN
        or _env.get(EnvKey.GITHUB_SHA) != head
        or event["ref"] != _MAIN
        or event["repository"]["full_name"] != _SCOPE
        or event["before"] != base
        or event["after"] != head
        or event["forced"] is not False
        or event["deleted"] is not False
        or event["created"] is not False
        or _git(repo, "merge-base", head, "refs/remotes/origin/main") != head
    ):
        return None
    token = _env.require(EnvKey.GITHUB_TOKEN)
    pulls = cast(list[_Merged], _api(f"commits/{head}/pulls?per_page=2", token))
    if len(pulls) != 1:
        return None
    pull = pulls[0]
    writer = pull["head"]["sha"]
    if (
        pull["state"] != _CLOSED
        or not pull["merged_at"]
        or pull["merge_commit_sha"] != head
        or pull["base"]["ref"] != _QUEUE_BASE
        or pull["base"]["repo"]["full_name"] != _SCOPE
        or pull["base"]["sha"] != base
        or pull["head"]["repo"]["full_name"] != _SCOPE
        or not _SHA.fullmatch(writer)
        or any(label["name"] == _FULL_LABEL for label in pull["labels"])
        or _git(repo, "show", "-s", "--format=%P", head).split() != [base, writer]
        or _git(repo, "rev-parse", f"{head}^{{tree}}")
        != _git(repo, "rev-parse", f"{writer}^{{tree}}")
    ):
        return None
    mode = importlib.import_module("ci_mode")
    if (
        mode.lookup_author_permission({"pull_request": pull}, _SCOPE, token)
        not in _WRITER_PERMISSIONS
    ):
        return None
    # Query public run metadata without granting the selector access to
    # Actions caches. A rate limit or missing record retains hosted lint.
    runs = cast(
        _Runs,
        _api(
            f"actions/workflows/ci.yml/runs?event=merge_group&head_sha={head}&status=success&per_page=2",
            "",
        ),
    )
    branch = f"gh-readonly-queue/main/pr-{pull['number']}-{base}"
    if not any(
        run["repository"]["full_name"] == _SCOPE
        and run["path"] == _QUEUE_WORKFLOW
        and _parse_proof_event(run["event"]) is _ProofEvent.MERGE_GROUP
        and run["head_branch"] == branch
        and run["head_sha"] == head
        and run["conclusion"] == _SUCCESS
        for run in runs["workflow_runs"]
    ):
        return None
    return writer


def _signable(repo: Path, base: str, writer: str) -> bool:
    """Require every non-marker lane check signed by ci/push_prooft.py on main."""
    attest = importlib.import_module("ci_lint.attestations")
    loaded = attest.load_definition(repo, rev=base, lanes=None)
    if loaded.findings or not loaded.definition:
        return False
    definition = loaded.definition
    required = {g.path for g in definition.gates if g.lane in _LANES} - _MARKERS
    # python/all/static is the aggregate of these three concrete gates.
    lint_gates = _COMPONENTS | {"general/all/lint-policy", "rust/all/ci-static"}
    policy = definition.proof_policy
    surface = policy.surface(_LOCAL_GATE_SURFACE) if policy else None
    if (
        not surface
        or _LINT_JOB not in surface.proves_jobs
        or not lint_gates <= set(surface.proves_gates)
        or not lint_gates <= required
    ):
        return False
    receipts = attest.verify_commit(
        repo,
        writer,
        replace(definition, proof_policy=None),
        max_age_hours={age.lane: age.max_age_hours for age in definition.lane_max_ages},
    )
    return not receipts.malformed and required <= {
        s.gate for s in receipts.statuses if s.state == attest.VALID
    }


# stringly: edge (pinned GATE-008 decision and GitHub event)
class _TrustReason(Enum):
    TRUSTED = "trusted"
    SURFACE_CHANGED = "surface-changed"
    POST_MERGE = "not-pull-request"
    UNVERIFIED = ""


def _parse_trust_reason(reason: str) -> _TrustReason:
    try:
        return _TrustReason(reason)
    except ValueError:
        # An unknown reason must never select the already-verified PR path.
        return _TrustReason.UNVERIFIED


def verify_jobs(
    repo: Path,
    base: str,
    head: str,
    *,
    trust_reason: _TrustReason | str | None = None,
    protected_main: bool = False,
) -> Coverage:
    """PR callers must already have verified a same-repository writer."""
    if (
        _env.get(EnvKey.GITHUB_REPOSITORY) != _SCOPE
        or not _SHA.fullmatch(base)
        or not _SHA.fullmatch(head)
    ):
        return Coverage()
    if isinstance(trust_reason, str):
        trust_reason = _parse_trust_reason(trust_reason)
    queue = trust_reason is not None
    event = _parse_proof_event(_env.get(EnvKey.GITHUB_EVENT_NAME))
    push = event is _ProofEvent.PUSH
    if push and (not protected_main or trust_reason is not _TrustReason.POST_MERGE):
        return Coverage()
    if (
        not push
        and queue
        and (
            event is not _ProofEvent.MERGE_GROUP
            or trust_reason not in {_TrustReason.TRUSTED, _TrustReason.SURFACE_CHANGED}
        )
    ):
        return Coverage()
    if not queue and event is not _ProofEvent.PULL_REQUEST:
        return Coverage()
    try:
        if _git(repo, "rev-parse", "HEAD") != head:
            return Coverage()
        if push:
            writer = _merged_writer(repo, base, head)
            if not writer or not _signable(repo, base, writer):
                return Coverage()
            # Reuse the queue's deterministic audit draw on the writer receipt.
            return _coverage(repo, base, writer, queue=True)
        writer = _queue_writer(repo, base, head) if queue else head
        return _coverage(repo, base, writer, queue=queue) if writer else Coverage()
    except (
        ImportError,
        OSError,
        KeyError,
        AttributeError,
        IndexError,
        ValueError,
        TypeError,
        SyntaxError,
        RuntimeError,
    ) as exc:
        print(
            f"::warning::Job proof unavailable ({type(exc).__name__}), retaining hosted checks"
        )
        return Coverage()


class _CliArgs(NamedTuple):
    trust_reason: _TrustReason
    protected_main: bool


def _parse_cli_args(parser: argparse.ArgumentParser) -> _CliArgs:
    raw = parser.parse_args()
    if not isinstance(raw.trust_reason, str) or not isinstance(raw.protected_main, str):
        raise ValueError("Invalid parsed command-line arguments")
    return _CliArgs(
        trust_reason=_parse_trust_reason(raw.trust_reason),
        protected_main=_env.flag_value(raw.protected_main),
    )


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--trust-reason", default="")
    parser.add_argument("--protected-main", choices=("true", "false"), default="false")
    args = _parse_cli_args(parser)
    result = verify_jobs(
        Path.cwd(),
        _env.require(EnvKey.BASE_SHA),
        _env.require(EnvKey.HEAD_SHA),
        trust_reason=args.trust_reason,
        protected_main=args.protected_main,
    )
    with Path(_env.require(EnvKey.GITHUB_OUTPUT)).open("a", encoding="utf-8") as out:
        print(f"verified={str(result.lint).lower()}", file=out)
        print(f"tests_verified={str(result.tests).lower()}", file=out)


if __name__ == "__main__":
    main()
