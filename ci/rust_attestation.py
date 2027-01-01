"""Fail-closed Rust input classification and `rust/all/unchanged` fast-path (soldr#5464).

Stdlib-only so `.github/scripts/verify_owner_attestation.py` (which runs on
`ci-pre.yml`'s bare `forge-quick` runner), `./push`, `ci/push_prooft.py`, and
`ci/push_lint.py` all share one single source of truth.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import fnmatch
import hashlib
import json
import re
import sys
import tomllib
from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import cast

_ROOT = Path(__file__).resolve().parents[1]
for _p in (_ROOT / "src", _ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))
from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncGitClient,
    AsyncGitError,
    DiffRevision,
    RepoRelPath,
    Revision,
    WorktreeState,
)

import soldr._env as _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position

RUST_UNCHANGED_GATE = "rust/all/unchanged"
GENERAL_LINT_POLICY_GATE = "general/all/lint-policy"

# Every Python module embedded into the compiled Rust binary by
# `crates/soldr-cli/src/wheel_bundle.rs` via `include_str!`.
WHEEL_BUNDLE_EMBEDDED_PY: tuple[str, ...] = (
    "src/soldr/_bundle_bins.py",
    "src/soldr/_async_process.py",
    "src/soldr/_soldr_manifest.py",
    "src/soldr/_soldr_client.py",
    "src/soldr/_env.py",
    "src/soldr/_env_keys.py",
)

# Paths that always invalidate Rust compilation or attestation trust even if
# an exclude glob in `local-gate.toml` matches a parent directory.
MANDATORY_RUST_INPUTS: frozenset[str] = frozenset(
    {
        "Cargo.toml",
        "Cargo.lock",
        "rust-toolchain.toml",
        "deny.toml",
        "clippy.toml",
        "ci.toml",
        "local-gate.toml",
        "ci-attestations.yml",
        "ci/local_gate.py",
        "ci/push_rust_lint.py",
        "ci/push_rust_lint_checks.py",
        "ci/push_rust_lint_combined.py",
        "ci/rust_attestation.py",
        "ci/audit-policy-cases.json",
        "contracts/soldr-host-contract.v1.json",
        "contracts/cache-runtime-paths.v1.json",
        *WHEEL_BUNDLE_EMBEDDED_PY,
    }
)

MANDATORY_RUST_PREFIXES: tuple[str, ...] = (
    "crates/",
    "dylints/",
    "_vender/",
    ".cargo/",
    "tests/fixtures/",
)

_TRAILER_RE = re.compile(r"^Ci-Attestation:\s*(\{.*\})\s*$", re.MULTILINE)
_STAMP_HEX = 32
_MAX_ANCESTOR_DEPTH = 16


@dataclass(frozen=True)
class RustLaneRules:
    """Exclude/keep patterns parsed from `local-gate.toml` `[gate.lanes.rust]`."""

    exclude: tuple[str, ...]
    keep: tuple[str, ...]


@dataclass(frozen=True)
class CommitMetadata:
    """Parsed tree, parent SHAs, and commit message for one Git commit."""

    tree: str
    parents: tuple[str, ...]
    message: str


def _matches_glob(path: str, pattern: str) -> bool:
    """Match a repo-relative POSIX path against a `local-gate.toml` glob."""
    normalized = path.removeprefix("./")
    if pattern.endswith("/**"):
        prefix = pattern[: -len("/**")]
        return normalized == prefix or normalized.startswith(prefix + "/")
    if "**/" in pattern:
        suffix = pattern.split("**/", 1)[1]
        if fnmatch.fnmatch(normalized, suffix) or fnmatch.fnmatch(
            Path(normalized).name, suffix
        ):
            return True
    if "/" not in pattern:
        return "/" not in normalized and fnmatch.fnmatch(normalized, pattern)
    return fnmatch.fnmatch(normalized, pattern)


def parse_rust_lane_rules(toml_text: str) -> RustLaneRules:
    """Parse `[gate.lanes.rust]` `exclude` and `keep` from `local-gate.toml`."""
    doc = tomllib.loads(toml_text)
    gate = cast(Mapping[str, object], doc["gate"])
    lanes = cast(Mapping[str, object], gate["lanes"])
    rust = cast(Mapping[str, object], lanes["rust"])
    raw_exclude = rust.get("exclude", [])
    raw_keep = rust.get("keep", [])
    if not isinstance(raw_exclude, list) or not isinstance(raw_keep, list):
        raise ValueError("local-gate.toml [gate.lanes.rust] exclude/keep must be lists")
    exclude = tuple(
        item for item in cast(list[object], raw_exclude) if isinstance(item, str)
    )
    keep = tuple(item for item in cast(list[object], raw_keep) if isinstance(item, str))
    return RustLaneRules(exclude=exclude, keep=keep)


async def load_rust_lane_rules(
    repo: Path, *, rev: str | None = None
) -> RustLaneRules | None:
    """Read `[gate.lanes.rust]` from disk or a Git revision; None on any failure."""
    try:
        if rev is None:
            path = repo / "local-gate.toml"
            if not path.is_file():
                return None
            text = path.read_text(encoding="utf-8")
        else:
            out = await AsyncGitClient.for_attestation(repo).show_text(
                Revision(rev), RepoRelPath("local-gate.toml")
            )
            if out is None:
                return None
            text = out
        return parse_rust_lane_rules(text)
    except (AsyncGitError, OSError, KeyError, ValueError, tomllib.TOMLDecodeError):
        return None


def is_rust_input(path: str, rules: RustLaneRules | None) -> bool:
    """Fail-closed predicate: True if `path` can affect Rust build, lint, or tests."""
    normalized = path.strip().removeprefix("./")
    if not normalized:
        return True
    if normalized in MANDATORY_RUST_INPUTS:
        return True
    if normalized.startswith(MANDATORY_RUST_PREFIXES):
        return True
    if rules is None:
        return True
    if any(_matches_glob(normalized, pat) for pat in rules.keep):
        return True
    if any(_matches_glob(normalized, pat) for pat in rules.exclude):
        return False
    return True


async def _declared_targets(
    repo: Path, *, rev: str | None = None
) -> tuple[str, ...] | None:
    try:
        if rev is None:
            manifest_path = repo / "Cargo.toml"
            if not manifest_path.is_file():
                return None
            text = manifest_path.read_text(encoding="utf-8")
        else:
            shown = await AsyncGitClient.for_attestation(repo).show_text(
                Revision(rev), RepoRelPath("Cargo.toml")
            )
            if shown is None:
                return None
            text = shown
        doc = tomllib.loads(text)
        workspace = cast(Mapping[str, object], doc["workspace"])
        metadata = cast(Mapping[str, object], workspace["metadata"])
        soldr_meta = cast(Mapping[str, object], metadata["soldr"])
        raw_targets = soldr_meta["targets"]
        if not isinstance(raw_targets, list):
            return None
        targets = tuple(
            item for item in cast(list[object], raw_targets) if isinstance(item, str)
        )
        return targets if targets else None
    except (AsyncGitError, OSError, KeyError, ValueError, tomllib.TOMLDecodeError):
        return None


async def _diff_paths(repo: Path, rev_a: str, rev_b: str) -> list[str] | None:
    try:
        return list(
            await AsyncGitClient.for_attestation(repo).diff_paths(
                Revision(rev_a),
                DiffRevision(Revision(rev_b)),
                triple_dot=True,
                nul_terminated=True,
                no_renames=True,
            )
        )
    except (AsyncGitError, ValueError, OSError):
        return None


async def _direct_diff_paths(repo: Path, rev_a: str, rev_b: str) -> list[str] | None:
    try:
        return list(
            await AsyncGitClient.for_attestation(repo).diff_paths(
                Revision(rev_a),
                DiffRevision(Revision(rev_b)),
                nul_terminated=True,
                no_renames=True,
            )
        )
    except (AsyncGitError, ValueError, OSError):
        return None


async def _worktree_is_clean(repo: Path) -> bool:
    try:
        return (
            await AsyncGitClient.for_attestation(repo).worktree_state()
            is WorktreeState.CLEAN
        )
    except (AsyncGitError, OSError):
        return False


async def rust_inputs_changed(
    repo: Path,
    base: str,
    head: str,
    *,
    rules_rev: str | None = None,
    check_clean: bool = False,
) -> bool:
    """Return True when any Rust/build/embedded-Python input changed (fail-closed)."""
    if check_clean and not await _worktree_is_clean(repo):
        return True
    rules = await load_rust_lane_rules(repo, rev=rules_rev)
    if rules is None:
        return True
    paths = await _diff_paths(repo, base, head)
    if paths is None:
        return True
    return any(is_rust_input(path, rules) for path in paths)


async def _read_commit_metadata(repo: Path, rev: str) -> CommitMetadata | None:
    try:
        meta = await AsyncGitClient.for_attestation(repo).commit_metadata(Revision(rev))
    except (AsyncGitError, ValueError, OSError):
        return None
    if len(meta.tree.value) != 40:
        return None
    return CommitMetadata(
        tree=meta.tree.value,
        parents=tuple(p.value for p in meta.parents),
        message=meta.message,
    )


# stringly: edge
def _verify_trailer_json(
    raw_json: str, expected_tree: str, expected_parents: tuple[str, ...]
) -> str | None:
    """Validate one `Ci-Attestation:` JSON object; return its gate path or None."""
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
class CommitGateResult:
    """Verified commit metadata and its SHA-256-valid attestation gate names."""

    meta: CommitMetadata | None
    gates: frozenset[str]


async def valid_commit_gates(repo: Path, rev: str) -> CommitGateResult:
    """Return verified metadata and valid gates for `rev`."""
    meta = await _read_commit_metadata(repo, rev)
    if meta is None:
        return CommitGateResult(meta=None, gates=frozenset())
    gates: set[str] = set()
    for match in _TRAILER_RE.finditer(meta.message):
        gate = _verify_trailer_json(match.group(1), meta.tree, meta.parents)
        if gate is not None:
            gates.add(gate)
    return CommitGateResult(meta=meta, gates=frozenset(gates))


def _required_rust_target_gates(targets: Sequence[str]) -> set[str]:
    return {
        f"rust/{target}/{tool}" for target in targets for tool in ("clippy", "dylint")
    }


async def _diff_has_rust_inputs(
    repo: Path, parent: str, child: str, rules: RustLaneRules
) -> bool:
    paths = await _direct_diff_paths(repo, parent, child)
    if paths is None:
        return True
    return any(is_rust_input(path, rules) for path in paths)


async def _verify_base_recursive(
    repo: Path,
    rev: str,
    required_targets: set[str],
    rules: RustLaneRules,
    remaining_depth: int,
    visited: set[str],
) -> bool:
    if remaining_depth <= 0 or not required_targets:
        return False
    try:
        sha = (
            await AsyncGitClient.for_attestation(repo).resolve_commit(Revision(rev))
        ).value
    except (AsyncGitError, ValueError, OSError):
        return False
    if sha in visited:
        return False
    visited.add(sha)

    result = await valid_commit_gates(repo, sha)
    meta = result.meta
    gates = result.gates
    if meta is None:
        return False
    if required_targets <= gates:
        return True

    # Chained `rust/all/unchanged`: valid only if diff from sole parent has 0 Rust inputs.
    if (
        RUST_UNCHANGED_GATE in gates
        and len(meta.parents) == 1
        and not await _diff_has_rust_inputs(repo, meta.parents[0], sha, rules)
    ):
        return await _verify_base_recursive(
            repo,
            meta.parents[0],
            required_targets,
            rules,
            remaining_depth - 1,
            visited,
        )

    # GitHub merge-queue merge commits carry no trailers themselves; verify
    # either parent whose diff into the merge commit touches 0 Rust inputs.
    if len(meta.parents) == 2:
        for parent in (meta.parents[1], meta.parents[0]):
            if not await _diff_has_rust_inputs(
                repo, parent, sha, rules
            ) and await _verify_base_recursive(
                repo, parent, required_targets, rules, remaining_depth - 1, visited
            ):
                return True

    return False


class BaseTrustKind(Enum):
    """How `merge_base` was proven trustworthy for `rust/all/unchanged` (soldr#5557)."""

    UNVERIFIED = "unverified"
    CRYPTOGRAPHIC_TRAILERS = "cryptographic-trailers"
    PROTECTED_DEFAULT_BRANCH = "protected-default-branch"


@dataclass(frozen=True)
class BaseVerification:
    """Typed outcome of base-commit verification for `rust/all/unchanged`."""

    trust: BaseTrustKind
    base_sha: str | None = None
    ref_name: str | None = None

    @property
    def verified(self) -> bool:
        return self.trust is not BaseTrustKind.UNVERIFIED


def _valid_remote_name(raw: str | None) -> str | None:
    if raw is None:
        return None
    cleaned = raw.strip()
    if not cleaned or "/" in cleaned or any(ch.isspace() for ch in cleaned):
        return None
    return cleaned


async def protected_default_branch_refs(
    repo: Path, *, remote: str | None = None
) -> tuple[str, ...]:
    """Return candidate fetched remote default-branch refs (never local branches).

    Includes `<remote>/HEAD`'s symbolic target (when pointing under
    `refs/remotes/<remote>/`) and `refs/remotes/<remote>/main` for the
    configured remote and `origin`.
    """
    remotes: list[str] = []
    for candidate in (_valid_remote_name(remote), "origin"):
        if candidate is not None and candidate not in remotes:
            remotes.append(candidate)

    git = AsyncGitClient.for_attestation(repo)
    refs: list[str] = []
    for remote_name in remotes:
        prefix = f"refs/remotes/{remote_name}/"
        try:
            sym = await git.symbolic_ref(Revision(f"{prefix}HEAD"))
        except (AsyncGitError, ValueError, OSError):
            sym = None
        if sym is not None:
            resolved = sym.strip()
            if resolved.startswith(prefix) and resolved not in refs:
                refs.append(resolved)
        main_ref = f"{prefix}main"
        if main_ref not in refs:
            refs.append(main_ref)
    return tuple(refs)


async def _protected_default_branch_match(
    repo: Path, sha: str, *, remote: str | None = None
) -> str | None:
    """Return the fetched protected default-branch ref containing `sha`, or None."""
    git = AsyncGitClient.for_attestation(repo)
    for ref_name in await protected_default_branch_refs(repo, remote=remote):
        try:
            if await git.verify_commit_exists(
                Revision(ref_name)
            ) and await git.is_ancestor(Revision(sha), Revision(ref_name)):
                return ref_name
        except (AsyncGitError, ValueError, OSError):
            continue
    return None


async def verify_base_trust(
    repo: Path,
    base: str,
    targets: Sequence[str],
    *,
    rules: RustLaneRules | None,
    remote: str | None = None,
) -> BaseVerification:
    """Fail-closed verification that `base` is trusted for `rust/all/unchanged`.

    Accepts either:
    1. Valid tamper-evident `Ci-Attestation:` trailers on `base` (or its
       verified merge/unchanged lineage) for every declared target, OR
    2. Ancestry of a fetched protected default branch (e.g.
       `refs/remotes/origin/main`), which repository rulesets protect even
       when GitHub Merge Queue squash-merges rewrite tree/parents (soldr#5557).
    """
    if rules is None or not targets:
        return BaseVerification(trust=BaseTrustKind.UNVERIFIED)
    try:
        sha = (
            await AsyncGitClient.for_attestation(repo).resolve_commit(Revision(base))
        ).value
    except (AsyncGitError, ValueError, OSError):
        return BaseVerification(trust=BaseTrustKind.UNVERIFIED)
    required_targets = _required_rust_target_gates(targets)
    if await _verify_base_recursive(
        repo,
        sha,
        required_targets,
        rules,
        _MAX_ANCESTOR_DEPTH,
        set(),
    ):
        return BaseVerification(
            trust=BaseTrustKind.CRYPTOGRAPHIC_TRAILERS, base_sha=sha
        )
    matched_ref = await _protected_default_branch_match(repo, sha, remote=remote)
    if matched_ref is not None:
        return BaseVerification(
            trust=BaseTrustKind.PROTECTED_DEFAULT_BRANCH,
            base_sha=sha,
            ref_name=matched_ref,
        )
    return BaseVerification(trust=BaseTrustKind.UNVERIFIED)


async def base_has_valid_rust_attestation(
    repo: Path,
    base: str,
    targets: Sequence[str],
    *,
    rules: RustLaneRules | None,
    remote: str | None = None,
) -> bool:
    """Fail-closed check that `base` is verified via cryptographic Rust
    attestations or ancestry of a fetched protected default branch."""
    return (
        await verify_base_trust(repo, base, targets, rules=rules, remote=remote)
    ).verified


@dataclass(frozen=True)
class RustAttestEnvConfig:
    """Typed env overrides parsed once at the boundary (soldr#5464)."""

    full_sweep: bool = False
    no_skip: bool = False
    push_remote: str | None = None

    @classmethod
    def from_env(cls, env: Mapping[str, str] | None = None) -> RustAttestEnvConfig:
        raw_remote = (
            _env.get(EnvKey.SOLDR_PUSH_REMOTE, "")
            if env is None
            else env.get(EnvKey.SOLDR_PUSH_REMOTE.value, "")
        )
        return cls(
            full_sweep=_env.flag(EnvKey.SOLDR_PUSH_RUST_LINT_FULL, env),
            no_skip=_env.flag(EnvKey.SOLDR_PUSH_RUST_LINT_NO_SKIP, env),
            push_remote=_valid_remote_name(raw_remote),
        )


def evaluate_rust_unchanged(
    changed_paths: Sequence[str] | None,
    rules: RustLaneRules | None,
    *,
    base_verified: bool,
    env_config: RustAttestEnvConfig,
) -> bool:
    """Pure fail-closed decision for `rust/all/unchanged` on already-parsed inputs."""
    if env_config.no_skip or env_config.full_sweep:
        return False
    if rules is None or changed_paths is None or not base_verified:
        return False
    return not any(is_rust_input(path, rules) for path in changed_paths)


async def can_use_rust_unchanged(
    repo: Path,
    base: str,
    head: str,
    *,
    rules_rev: str | None = None,
    targets: Sequence[str] | None = None,
    check_clean: bool = False,
    env: Mapping[str, str] | None = None,
    env_config: RustAttestEnvConfig | None = None,
) -> bool:
    """True ONLY when 0 Rust/build/`include_str!` inputs changed AND `base` is
    verified (fail-closed on any missing/dirty/unverified state)."""
    cfg = env_config if env_config is not None else RustAttestEnvConfig.from_env(env)
    if cfg.no_skip or cfg.full_sweep:
        return False
    if check_clean and not await _worktree_is_clean(repo):
        return False
    rules = await load_rust_lane_rules(repo, rev=rules_rev)
    if rules is None:
        return False
    resolved_targets = (
        tuple(targets)
        if targets is not None
        else await _declared_targets(repo, rev=rules_rev)
    )
    if not resolved_targets:
        return False
    try:
        merge_base_sha = (
            await AsyncGitClient.for_attestation(repo).merge_base(
                Revision(base), Revision(head)
            )
        ).value
    except (AsyncGitError, ValueError, OSError):
        return False
    paths = await _direct_diff_paths(repo, merge_base_sha, head)
    if paths is None or any(is_rust_input(path, rules) for path in paths):
        return False
    verification = await verify_base_trust(
        repo,
        merge_base_sha,
        resolved_targets,
        rules=rules,
        remote=cfg.push_remote,
    )
    return evaluate_rust_unchanged(
        paths, rules, base_verified=verification.verified, env_config=cfg
    )
