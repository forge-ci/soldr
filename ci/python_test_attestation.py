"""Fail-closed Python-test input classification and unchanged fast-path (soldr#5634).

Stdlib-only so `.github/scripts/verify_owner_attestation.py` (which runs on
`ci-mode`'s bare `forge-quick` runner), `./push`, `ci/push_prooft.py`,
`ci/push_lint.py`, and `ci/proof_v3_pilot.py` all share one single source of
truth for when `python-tests` (`ci/local_gate.py --lane python-tests`) must
execute vs when the fail-closed `python/all/pytest-unchanged` receipt is valid.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import hashlib
import json
import os
import re
import sys
from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from enum import Enum
from pathlib import Path, PurePosixPath
from typing import cast

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "src"))
import soldr._env as _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._process import (  # noqa: E402  # pylint: disable=wrong-import-position
    run_captured,
)

# GATE-019 forbids `TEST_WORDS` (`test`, `tests`, `unit`, ...) in legacy
# `ci-attestations.yml` `gates:` check segments; `pytest` / `pytest-unchanged`
# uniquely identify the Python pytest suite while staying GATE-019 compliant.
PYTHON_PYTEST_GATE = "python/all/pytest"
PYTHON_PYTEST_UNCHANGED_GATE = "python/all/pytest-unchanged"

# Exact mirror of `ci_lint.proof_v3.MANDATORY_PYTHON_INPUTS` plus fixed owner
# trust surfaces (`ci-attestations.yml`, `local-gate.toml`).
MANDATORY_PYTHON_TEST_FILES: frozenset[str] = frozenset(
    {
        "pyproject.toml",
        "uv.lock",
        "poetry.lock",
        ".python-version",
        "ruff.toml",
        ".ruff.toml",
        "pyrightconfig.json",
        "ci/py-lint-baseline.json",
        "ci/python-stringly-baseline.json",
        "ci-attestations.yml",
        "local-gate.toml",
    }
)

# Evidence-based glob set matching `domains.python_tests.inputs` in
# `ci-attestations.yml`. Any file outside this set and non-`.py`/`.pyi`
# (for example pure Rust implementation files under `crates/*/src/**` or
# ungoverned docs under `docs/`) cannot affect `pytest tests/ .github/scripts/`.
PYTHON_TESTS_INPUT_GLOBS: tuple[str, ...] = (
    "tests/**",
    ".github/**",
    "ci/**",
    "contracts/**",
    "scripts/**",
    ".claude/**",
    "push",
    "lint",
    "test",
    "ci.toml",
    "local-gate.toml",
    "ci-attestations.yml",
    "Cargo.toml",
    "Cargo.lock",
    "rust-toolchain.toml",
    "package.json",
    "docs/env.json",
    "docs/API.md",
    "docs/CI_MODES.md",
    "docs/DEBUG_SIDECARS.md",
    "docs/CONSTITUTION.md",
    "docs/ARCHITECTURE.md",
    "docs/QUALITY_POLICIES.md",
    "docs/RELEASE_GOVERNANCE_CHECKLIST.md",
    "docs/RELEASE_VERIFICATION.md",
    "docs/README.md",
    "docs/SETUP_SOLDR_PUBLIC_ACTION.md",
    "docs/knowledge/**",
    "docs/skills/**",
    "AGENTS.md",
    "CLAUDE.md",
    "dylints/**",
    "crates/**/Cargo.toml",
    "crates/**/tests/**",
    "crates/**/*.proto",
    "crates/soldr-fetch/src/fetch/forge-pins.json",
    "crates/soldr-fetch/src/fetch/known_tools.rs",
    "crates/soldr-fetch/src/fetch/toolchain_origin.rs",
    "crates/soldr-core/src/core/env_keys.rs",
    "crates/soldr-core/src/core/env_flag.rs",
    "crates/soldr-core/src/core/env_family.rs",
    "crates/soldr-core/src/core/env.rs",
    "crates/soldr-core/src/core/wire_proto.rs",
    "crates/soldr-cache/src/cache_lib/save.rs",
    "crates/soldr-cli-remote/src/wire.rs",
    "crates/soldr-agent/src/status.rs",
    "crates/soldr-cli/src/ci_test/audit_policy.rs",
    "crates/soldr-cli/src/ci_test/dylint_library_marker.rs",
    "crates/soldr-daemon/src/memory_estimate.rs",
    "crates/soldr-platform/**",
)

_TRAILER_RE = re.compile(r"^Ci-Attestation:\s*(\{.*\})\s*$", re.MULTILINE)
_STAMP_HEX = 32
_MAX_ANCESTOR_DEPTH = 16


def _glob_to_regex(pattern: str) -> re.Pattern[str]:
    """Byte-for-byte mirror of `ci_lint.globs.glob_to_regex`."""
    out: list[str] = []
    i = 0
    n = len(pattern)
    while i < n:
        ch = pattern[i]
        if ch == "*":
            if i + 1 < n and pattern[i + 1] == "*":
                if i + 2 < n and pattern[i + 2] == "/":
                    out.append("(?:.*/)?")
                    i += 3
                else:
                    out.append(".*")
                    i += 2
                continue
            out.append("[^/]*")
            i += 1
            continue
        if ch == "?":
            out.append("[^/]")
        else:
            out.append(re.escape(ch))
        i += 1
    return re.compile("^" + "".join(out) + "$")


@dataclass(frozen=True)
class _CompiledGlob:
    pattern: str
    regex: re.Pattern[str]


_COMPILED_GLOBS: tuple[_CompiledGlob, ...] = tuple(
    _CompiledGlob(pattern=pat, regex=_glob_to_regex(pat))
    for pat in PYTHON_TESTS_INPUT_GLOBS
)


def is_python_test_input(path: str) -> bool:
    """Fail-closed predicate: True if `path` can affect `python-tests`."""
    normalized = path.strip().replace("\\", "/").removeprefix("./")
    if not normalized:
        return True
    posix = PurePosixPath(normalized)
    if (
        posix.suffix in (".py", ".pyi")
        or normalized in MANDATORY_PYTHON_TEST_FILES
        or posix.name in MANDATORY_PYTHON_TEST_FILES
    ):
        return True
    return any(
        normalized == item.pattern or item.regex.match(normalized) is not None
        for item in _COMPILED_GLOBS
    )


def _git_stdout(repo: Path, *args: str) -> str | None:
    try:
        proc = run_captured(
            ["git", "-c", "safe.directory=*", "--no-optional-locks", *args],
            cwd=repo,
            capture_stdout=True,
            capture_stderr=True,
            text=True,
            check=False,
            timeout=30,
        )
    except OSError:
        return None
    return proc.stdout if proc.returncode == 0 else None


def _git_succeeds(repo: Path, *args: str) -> bool:
    try:
        proc = run_captured(
            ["git", "-c", "safe.directory=*", "--no-optional-locks", *args],
            cwd=repo,
            capture_stdout=True,
            capture_stderr=True,
            text=True,
            check=False,
            timeout=30,
        )
    except OSError:
        return False
    return proc.returncode == 0


def _direct_diff_paths(repo: Path, rev_a: str, rev_b: str) -> list[str] | None:
    out = _git_stdout(
        repo, "diff", "--name-only", "-z", "--no-renames", rev_a, rev_b, "--"
    )
    if out is None:
        return None
    return [path for path in out.split("\0") if path]


def _worktree_is_clean(repo: Path) -> bool:
    status = _git_stdout(repo, "status", "--porcelain")
    return status is not None and not status.strip()


@dataclass(frozen=True)
class _CommitMetadata:
    tree: str
    parents: tuple[str, ...]
    message: str


def _read_commit_metadata(repo: Path, rev: str) -> _CommitMetadata | None:
    raw = _git_stdout(repo, "show", "-s", "--format=%T%n%P%n%B", rev)
    if raw is None:
        return None
    lines = raw.split("\n", 2)
    if len(lines) < 2:
        return None
    tree = lines[0].strip()
    parents = tuple(p for p in lines[1].strip().split() if p)
    message = lines[2] if len(lines) > 2 else ""
    if len(tree) != 40:
        return None
    return _CommitMetadata(tree=tree, parents=parents, message=message)


# stringly: edge
def _verify_trailer_json(
    raw_json: str, expected_tree: str, expected_parents: tuple[str, ...]
) -> str | None:
    try:
        parsed: object = json.loads(raw_json)
    except json.JSONDecodeError:
        return None
    if not isinstance(parsed, dict):
        return None
    obj = cast(dict[str, object], parsed)
    gate = obj.get("gate")
    tree = obj.get("tree")
    parents = obj.get("parents")
    stamp = obj.get("stamp")
    version = obj.get("v")
    if (
        type(version) is not int
        or version not in (1, 2, 3)
        or not isinstance(gate, str)
        or not isinstance(tree, str)
        or not isinstance(stamp, str)
        or len(stamp) != _STAMP_HEX
        or not isinstance(parents, list)
    ):
        return None
    parent_list = cast(list[object], parents)
    if not all(isinstance(p, str) for p in parent_list):
        return None
    parent_tuple = tuple(p for p in parent_list if isinstance(p, str))
    if tree != expected_tree or parent_tuple != expected_parents:
        return None
    body = {k: v for k, v in obj.items() if k != "stamp"}
    canonical = json.dumps(body, sort_keys=True, separators=(",", ":"))
    payload = f"{tree}\n{','.join(parent_tuple)}\n{canonical}".encode()
    expected_stamp = hashlib.sha256(payload).hexdigest()[:_STAMP_HEX]
    if stamp != expected_stamp:
        return None
    return gate


@dataclass(frozen=True)
class _CommitGates:
    meta: _CommitMetadata | None
    gates: frozenset[str]


def _valid_commit_gates(repo: Path, rev: str) -> _CommitGates:
    meta = _read_commit_metadata(repo, rev)
    if meta is None:
        return _CommitGates(meta=None, gates=frozenset())
    gates: set[str] = set()
    for match in _TRAILER_RE.finditer(meta.message):
        gate = _verify_trailer_json(match.group(1), meta.tree, meta.parents)
        if gate is not None:
            gates.add(gate)
    return _CommitGates(meta=meta, gates=frozenset(gates))


def _diff_has_python_test_inputs(repo: Path, parent: str, child: str) -> bool:
    paths = _direct_diff_paths(repo, parent, child)
    if paths is None:
        return True
    return any(is_python_test_input(path) for path in paths)


def _verify_base_recursive(
    repo: Path,
    rev: str,
    remaining_depth: int,
    visited: set[str],
) -> bool:
    if remaining_depth <= 0:
        return False
    sha = _git_stdout(repo, "rev-parse", "--verify", f"{rev}^{{commit}}")
    if sha is None:
        return False
    sha = sha.strip()
    if sha in visited:
        return False
    visited.add(sha)

    result = _valid_commit_gates(repo, sha)
    meta = result.meta
    gates = result.gates
    if meta is None:
        return False
    if PYTHON_PYTEST_GATE in gates:
        return True
    if (
        PYTHON_PYTEST_UNCHANGED_GATE in gates
        and len(meta.parents) == 1
        and not _diff_has_python_test_inputs(repo, meta.parents[0], sha)
    ):
        return _verify_base_recursive(
            repo, meta.parents[0], remaining_depth - 1, visited
        )
    if len(meta.parents) == 2:
        for parent in (meta.parents[1], meta.parents[0]):
            if not _diff_has_python_test_inputs(
                repo, parent, sha
            ) and _verify_base_recursive(repo, parent, remaining_depth - 1, visited):
                return True
    return False


class PythonTestsBaseTrustKind(Enum):
    """How `merge_base` was proven trustworthy for `python/all/pytest-unchanged`."""

    UNVERIFIED = "unverified"
    CRYPTOGRAPHIC_TRAILERS = "cryptographic-trailers"
    PROTECTED_DEFAULT_BRANCH = "protected-default-branch"


@dataclass(frozen=True)
class PythonTestsBaseVerification:
    """Typed outcome of base verification for `python/all/pytest-unchanged`."""

    trust: PythonTestsBaseTrustKind
    base_sha: str | None = None
    ref_name: str | None = None

    @property
    def verified(self) -> bool:
        return self.trust is not PythonTestsBaseTrustKind.UNVERIFIED


def _valid_remote_name(raw: str | None) -> str | None:
    if raw is None:
        return None
    cleaned = raw.strip()
    if not cleaned or "/" in cleaned or any(ch.isspace() for ch in cleaned):
        return None
    return cleaned


def _protected_default_branch_match(
    repo: Path, sha: str, *, remote: str | None = None
) -> str | None:
    remotes: list[str] = []
    for candidate in (_valid_remote_name(remote), "origin"):
        if candidate is not None and candidate not in remotes:
            remotes.append(candidate)
    refs: list[str] = []
    for remote_name in remotes:
        prefix = f"refs/remotes/{remote_name}/"
        sym = _git_stdout(repo, "symbolic-ref", "--quiet", f"{prefix}HEAD")
        if sym is not None:
            resolved = sym.strip()
            if resolved.startswith(prefix) and resolved not in refs:
                refs.append(resolved)
        main_ref = f"{prefix}main"
        if main_ref not in refs:
            refs.append(main_ref)
    for ref_name in refs:
        if _git_succeeds(
            repo, "rev-parse", "--verify", "--quiet", f"{ref_name}^{{commit}}"
        ) and _git_succeeds(repo, "merge-base", "--is-ancestor", sha, ref_name):
            return ref_name
    return None


def verify_base_trust(
    repo: Path,
    base: str,
    *,
    remote: str | None = None,
) -> PythonTestsBaseVerification:
    """Fail-closed check that `base` is trusted for `python/all/pytest-unchanged`."""
    raw_sha = _git_stdout(repo, "rev-parse", "--verify", f"{base}^{{commit}}")
    if raw_sha is None or not raw_sha.strip():
        return PythonTestsBaseVerification(trust=PythonTestsBaseTrustKind.UNVERIFIED)
    sha = raw_sha.strip()
    if _verify_base_recursive(repo, sha, _MAX_ANCESTOR_DEPTH, set()):
        return PythonTestsBaseVerification(
            trust=PythonTestsBaseTrustKind.CRYPTOGRAPHIC_TRAILERS,
            base_sha=sha,
        )
    matched_ref = _protected_default_branch_match(repo, sha, remote=remote)
    if matched_ref is not None:
        return PythonTestsBaseVerification(
            trust=PythonTestsBaseTrustKind.PROTECTED_DEFAULT_BRANCH,
            base_sha=sha,
            ref_name=matched_ref,
        )
    return PythonTestsBaseVerification(trust=PythonTestsBaseTrustKind.UNVERIFIED)


@dataclass(frozen=True)
class PythonTestsEnvConfig:
    """Typed env overrides parsed once at the boundary."""

    force_run: bool = False
    push_remote: str | None = None

    @classmethod
    def from_env(cls, env: Mapping[str, str] | None = None) -> PythonTestsEnvConfig:
        raw_remote = (
            _env.get(EnvKey.SOLDR_PUSH_REMOTE, "")
            if env is None
            else env.get(EnvKey.SOLDR_PUSH_REMOTE.value, "")
        )
        return cls(
            force_run=_env.flag(EnvKey.SOLDR_PUSH_PYTHON_TESTS, env),
            push_remote=_valid_remote_name(raw_remote),
        )


def evaluate_python_tests_unchanged(
    changed_paths: Sequence[str] | None,
    *,
    base_verified: bool,
    env_config: PythonTestsEnvConfig,
) -> bool:
    """Pure fail-closed decision for `python/all/pytest-unchanged`."""
    if env_config.force_run or changed_paths is None or not base_verified:
        return False
    return not any(is_python_test_input(path) for path in changed_paths)


def can_use_python_tests_unchanged(
    repo: Path,
    base: str,
    head: str,
    *,
    check_clean: bool = False,
    env: Mapping[str, str] | None = None,
    env_config: PythonTestsEnvConfig | None = None,
) -> bool:
    """True ONLY when 0 Python/workflow/test inputs changed AND `base` is verified."""
    cfg = env_config if env_config is not None else PythonTestsEnvConfig.from_env(env)
    if cfg.force_run:
        return False
    if check_clean and not _worktree_is_clean(repo):
        return False
    merge_base = _git_stdout(repo, "merge-base", base, head)
    if merge_base is None or not merge_base.strip():
        return False
    merge_base_sha = merge_base.strip()
    paths = _direct_diff_paths(repo, merge_base_sha, head)
    if paths is None or any(is_python_test_input(path) for path in paths):
        return False
    verification = verify_base_trust(repo, merge_base_sha, remote=cfg.push_remote)
    return evaluate_python_tests_unchanged(
        paths, base_verified=verification.verified, env_config=cfg
    )


def pytest_max_processes(cpu_count: int | None = None) -> int:
    """Bounded worker count for `pytest -n auto --maxprocesses` (soldr#5634)."""
    cores = cpu_count if cpu_count is not None else (os.cpu_count() or 2)
    return max(2, min(cores, 16))
