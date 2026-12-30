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
from pathlib import Path
from typing import Final, TypedDict, cast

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
    tests = lint and any(
        s.surface == _TESTS_SURFACE
        and _TESTS_DOMAIN in cast(tuple[str, ...], s.domains)
        for s in valid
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


# stringly: edge (pinned GATE-008 decision and GitHub event)
def verify_jobs(
    repo: Path, base: str, head: str, *, trust_reason: str | None = None
) -> Coverage:
    """PR callers must already have verified a same-repository writer."""
    if (
        _env.get(EnvKey.GITHUB_REPOSITORY) != _SCOPE
        or not _SHA.fullmatch(base)
        or not _SHA.fullmatch(head)
    ):
        return Coverage()
    queue = trust_reason is not None
    event = _env.get(EnvKey.GITHUB_EVENT_NAME)
    if queue and (
        event != "merge_group" or trust_reason not in {"trusted", "surface-changed"}
    ):
        return Coverage()
    if not queue and event != "pull_request":
        return Coverage()
    try:
        if _git(repo, "rev-parse", "HEAD") != head:
            return Coverage()
        writer = _queue_writer(repo, base, head) if queue else head
        return _coverage(repo, base, writer, queue=queue) if writer else Coverage()
    except (
        ImportError,
        OSError,
        KeyError,
        ValueError,
        TypeError,
        SyntaxError,
        RuntimeError,
    ) as exc:
        print(
            f"::warning::Job proof unavailable ({type(exc).__name__}), retaining hosted checks"
        )
        return Coverage()


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--trust-reason", default="")
    args = parser.parse_args()
    result = verify_jobs(
        Path.cwd(),
        _env.require(EnvKey.BASE_SHA),
        _env.require(EnvKey.HEAD_SHA),
        trust_reason=args.trust_reason,
    )
    with Path(_env.require(EnvKey.GITHUB_OUTPUT)).open("a", encoding="utf-8") as out:
        print(f"verified={str(result.lint).lower()}", file=out)
        print(f"tests_verified={str(result.tests).lower()}", file=out)


if __name__ == "__main__":
    main()
