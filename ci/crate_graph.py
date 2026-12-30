"""The workspace crate graph and the gate's change set, shared by every lane
that skips or narrows on proof (soldr#3704 wine lane, soldr#3731 tests lane).

One implementation on purpose: a second closure walker would drift from this
one silently, and a lane would then skip work its inputs can reach.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import json
import sys
import tomllib
from collections.abc import Mapping
from collections.abc import Set as AbstractSet
from dataclasses import dataclass
from pathlib import Path
from typing import cast

_ROOT = Path(__file__).resolve().parents[1]
for _p in (_ROOT / "src", _ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))
from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncGitClient,
    AsyncGitError,
    DiffHead,
    HeadState,
    Revision,
    WorktreeState,
)

import soldr._env as _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position


def parse_path_dep_name(name: str, spec: object) -> str | None:
    """Return the package name if a Cargo dependency spec is local/workspace."""
    if not isinstance(spec, dict):
        return None
    spec_dict = cast(dict[object, object], spec)
    if "path" in spec_dict or spec_dict.get("workspace"):
        pkg = spec_dict.get("package")
        return pkg if isinstance(pkg, str) else name
    return None


def parse_crate_path_member(path: str, crates: AbstractSet[str]) -> str | None:
    """Return the workspace crate name if ``path`` lives under ``crates/<crate>/...``."""
    parts = path.split("/")
    if len(parts) < 3 or parts[0] != "crates" or parts[1] not in crates:
        return None
    return parts[1]


def _dep_names_from_table(table: object) -> set[str]:
    if not isinstance(table, dict):
        return set()
    names: set[str] = set()
    for key in ("dependencies", "dev-dependencies", "build-dependencies"):
        raw_deps = cast(dict[object, object], table).get(key)
        if not isinstance(raw_deps, dict):
            continue
        for name, spec in cast(dict[object, object], raw_deps).items():
            if not isinstance(name, str):
                continue
            dep_name = parse_path_dep_name(name, spec)
            if dep_name is not None:
                names.add(dep_name)
    return names


def _path_deps(manifest: object) -> set[str]:
    if not isinstance(manifest, dict):
        return set()
    manifest_dict = cast(dict[object, object], manifest)
    names = _dep_names_from_table(manifest_dict)
    raw_target = manifest_dict.get("target")
    if isinstance(raw_target, dict):
        for entry in cast(dict[object, object], raw_target).values():
            names |= _dep_names_from_table(entry)
    return names


@dataclass(frozen=True)
class Crate:
    name: str
    deps: frozenset[str]


@dataclass(frozen=True)
class BaseRefConfig:
    """Eagerly parsed git base-ref configuration for `changed_paths` (soldr#5479)."""

    remote: str = "origin"
    base: str = "main"
    base_sha: str | None = None
    is_remote_gate: bool = False
    explicit_base: str | None = None
    base_explicit: bool = True

    @classmethod
    def from_env(cls, env: Mapping[str, str] | None = None) -> BaseRefConfig:
        remote = (
            env.get(EnvKey.SOLDR_PUSH_REMOTE.value, "")
            if env is not None
            else _env.get(EnvKey.SOLDR_PUSH_REMOTE, "")
        ).strip() or "origin"
        raw_base = (
            env.get(EnvKey.SOLDR_PUSH_BASE.value, "")
            if env is not None
            else _env.get(EnvKey.SOLDR_PUSH_BASE, "")
        ).strip()
        raw_base_sha = (
            env.get(EnvKey.BASE_SHA.value, "")
            if env is not None
            else _env.get(EnvKey.BASE_SHA, "")
        ).strip()
        return cls(
            remote=remote,
            base=raw_base or "main",
            base_sha=raw_base_sha or None,
            is_remote_gate=_env.flag(EnvKey.SOLDR_REMOTE_GATE, env),
            base_explicit=bool(raw_base),
        )


def _is_full_commit_sha(value: str) -> bool:
    return len(value) == 40 and all(ch in "0123456789abcdefABCDEF" for ch in value)


@dataclass(frozen=True)
class GitHubEventBase:
    """Base commit SHAs parsed from a GitHub Actions event JSON file."""

    merge_group_base_sha: str | None = None
    push_before_sha: str | None = None


def parse_github_event_base(path: Path) -> GitHubEventBase:
    """Parse base SHAs from a GitHub Actions event JSON file at the boundary."""
    try:
        payload: object = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError):
        return GitHubEventBase()
    if not isinstance(payload, dict):
        return GitHubEventBase()
    mapping = cast(dict[str, object], payload)
    mg = mapping.get("merge_group")
    raw_mg = (
        cast(dict[str, object], mg).get("base_sha") if isinstance(mg, dict) else None
    )
    raw_before = mapping.get("before")
    return GitHubEventBase(
        merge_group_base_sha=raw_mg.strip()
        if isinstance(raw_mg, str) and raw_mg.strip()
        else None,
        push_before_sha=raw_before.strip()
        if isinstance(raw_before, str) and raw_before.strip()
        else None,
    )


def resolve_merge_group_base_sha(env: Mapping[str, str] | None = None) -> str | None:
    """Resolve merge-queue base SHA from BASE_SHA or GITHUB_EVENT_PATH (soldr#5554)."""
    env_base = (
        env.get(EnvKey.BASE_SHA.value, "")
        if env is not None
        else _env.get(EnvKey.BASE_SHA, "")
    ).strip()
    if env_base:
        return env_base
    event_path = (
        env.get(EnvKey.GITHUB_EVENT_PATH.value, "")
        if env is not None
        else _env.get(EnvKey.GITHUB_EVENT_PATH, "")
    ).strip()
    return (
        parse_github_event_base(Path(event_path)).merge_group_base_sha
        if event_path
        else None
    )


async def resolve_push_before_sha(
    root: Path, env: Mapping[str, str] | None = None
) -> str | None:
    """Resolve `before` SHA from GitHub push event payload if a valid ancestor."""
    event_path = (
        env.get(EnvKey.GITHUB_EVENT_PATH.value, "")
        if env is not None
        else _env.get(EnvKey.GITHUB_EVENT_PATH, "")
    ).strip()
    before = (
        parse_github_event_base(Path(event_path)).push_before_sha
        if event_path
        else None
    )
    if before is None or not _is_full_commit_sha(before) or set(before) == {"0"}:
        return None
    try:
        git = AsyncGitClient(root)
        resolved = await git.rev_parse(Revision(before))
        return (
            resolved
            if (await git.merge_base(Revision(resolved), Revision("HEAD"))).value
            == resolved
            else None
        )
    except (AsyncGitError, ValueError, OSError):
        return None


def _append_ref_variants(candidates: list[str], ref: str, remote: str) -> None:
    cleaned = ref.strip()
    if not cleaned:
        return
    if _is_full_commit_sha(cleaned) or cleaned.startswith("refs/"):
        candidates.append(cleaned)
    elif "/" in cleaned:
        candidates.append(cleaned)
        if remote and not cleaned.startswith(f"{remote}/"):
            candidates.append(f"{remote}/{cleaned}")
    else:
        if remote:
            candidates.append(f"{remote}/{cleaned}")
        candidates.append(cleaned)


def candidate_base_refs(
    config: BaseRefConfig, *, detached_head: bool = False
) -> tuple[str, ...]:
    """Pure ordered fallback list of git refs to resolve merge-base against.

    Honors explicit `--base-ref`, explicit `SOLDR_PUSH_REMOTE`/`SOLDR_PUSH_BASE`,
    and `BASE_SHA` BEFORE falling back to default `origin/main` (soldr#5798),
    and — ONLY when detached inside a remote gate unit (`SOLDR_REMOTE_GATE=1`)
    — falls back to `HEAD~1`.
    """
    candidates: list[str] = []
    base = config.base.strip()
    remote = config.remote.strip()
    if config.explicit_base:
        _append_ref_variants(candidates, config.explicit_base, remote)
    if config.base_explicit and base:
        _append_ref_variants(candidates, base, remote)
    if config.base_sha:
        candidates.append(config.base_sha)
    if not config.base_explicit and base:
        _append_ref_variants(candidates, base, remote)
    candidates.append("origin/main")
    if config.is_remote_gate and detached_head:
        candidates.append("HEAD~1")
    return tuple(dict.fromkeys(candidates))


def workspace_crates(root: Path) -> list[Crate]:
    """Each crates/<dir> package and the names it depends on (normal, dev and
    build deps, every target table)."""
    crates: list[Crate] = []
    for manifest in sorted((root / "crates").glob("*/Cargo.toml")):
        data = tomllib.loads(manifest.read_text(encoding="utf-8"))
        pkg = data.get("package")
        name = (
            cast(Mapping[str, object], pkg).get("name")
            if isinstance(pkg, dict)
            else None
        )
        if not isinstance(name, str) or name != manifest.parent.name:
            raise ValueError(f"{manifest}: package name {name!r} != directory")
        crates.append(Crate(name, frozenset(_path_deps(data))))
    return crates


def dependency_closure(root: Path, seeds: tuple[str, ...]) -> set[str]:
    """The seeds and every workspace crate they depend on, transitively."""
    crates = {c.name: c.deps for c in workspace_crates(root)}
    closure: set[str] = set()
    todo = list(seeds)
    while todo:
        name = todo.pop()
        if name in closure:
            continue
        closure.add(name)
        todo += [d for d in crates.get(name, ()) if d in crates]
    return closure


def reverse_dependency_closure(root: Path, seeds: tuple[str, ...]) -> set[str]:
    """The seeds and every workspace crate whose dependency closure holds one."""
    names = [c.name for c in workspace_crates(root)]
    return {n for n in names if dependency_closure(root, (n,)) & set(seeds)}


async def _is_detached_head(root: Path) -> bool:
    try:
        return (
            await AsyncGitClient.for_attestation(root).head_state()
            is HeadState.DETACHED
        )
    except (AsyncGitError, OSError):
        return False


async def _resolve_merge_base(root: Path, candidates: tuple[str, ...]) -> str | None:
    git = AsyncGitClient.for_attestation(root)
    for ref in candidates:
        try:
            base = (await git.merge_base(Revision(ref), Revision("HEAD"))).value
        except (AsyncGitError, ValueError, OSError):
            continue
        if base:
            return base
    return None


async def changed_paths(
    root: Path,
    *,
    config: BaseRefConfig | None = None,
    env: Mapping[str, str] | None = None,
) -> list[str] | None:
    """Paths changed between merge-base(configured base, HEAD) and HEAD, or None
    when that is undeterminable or the tree is dirty (soldr#5479)."""
    cfg = config if config is not None else BaseRefConfig.from_env(env)
    git = AsyncGitClient.for_attestation(root)
    try:
        if await git.worktree_state() is not WorktreeState.CLEAN:
            return None
    except (AsyncGitError, OSError):
        return None
    detached = await _is_detached_head(root)
    base = await _resolve_merge_base(
        root, candidate_base_refs(cfg, detached_head=detached)
    )
    if base is None:
        return None
    try:
        return list(
            await git.diff_paths(
                Revision(base), DiffHead(), nul_terminated=False, no_renames=True
            )
        )
    except (AsyncGitError, ValueError, OSError):
        return None
