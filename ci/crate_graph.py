"""The workspace crate graph and the gate's change set, shared by every lane
that skips or narrows on proof (soldr#3704 wine lane, soldr#3731 tests lane).

One implementation on purpose: a second closure walker would drift from this
one silently, and a lane would then skip work its inputs can reach.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import subprocess
import sys
import tempfile
import tomllib
from collections.abc import Mapping
from collections.abc import Set as AbstractSet
from dataclasses import dataclass
from pathlib import Path
from typing import cast

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "src"))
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

    @classmethod
    def from_env(cls, env: Mapping[str, str] | None = None) -> BaseRefConfig:
        remote = (
            env.get(EnvKey.SOLDR_PUSH_REMOTE.value, "")
            if env is not None
            else _env.get(EnvKey.SOLDR_PUSH_REMOTE, "")
        ).strip() or "origin"
        base = (
            env.get(EnvKey.SOLDR_PUSH_BASE.value, "")
            if env is not None
            else _env.get(EnvKey.SOLDR_PUSH_BASE, "")
        ).strip() or "main"
        raw_base_sha = (
            env.get(EnvKey.BASE_SHA.value, "")
            if env is not None
            else _env.get(EnvKey.BASE_SHA, "")
        ).strip()
        return cls(
            remote=remote,
            base=base,
            base_sha=raw_base_sha or None,
            is_remote_gate=_env.flag(EnvKey.SOLDR_REMOTE_GATE, env),
        )


def _is_full_commit_sha(value: str) -> bool:
    return len(value) == 40 and all(ch in "0123456789abcdefABCDEF" for ch in value)


def candidate_base_refs(
    config: BaseRefConfig, *, detached_head: bool = False
) -> tuple[str, ...]:
    """Pure ordered fallback list of git refs to resolve merge-base against.

    Honors configured `SOLDR_PUSH_REMOTE`/`SOLDR_PUSH_BASE` and `BASE_SHA`
    first, falls back to `origin/main`, and — ONLY when detached inside a
    remote gate unit (`SOLDR_REMOTE_GATE=1`) — falls back to `HEAD~1`.
    """
    candidates: list[str] = []
    base = config.base.strip()
    remote = config.remote.strip()
    if base:
        if _is_full_commit_sha(base) or base.startswith("refs/"):
            candidates.append(base)
        elif "/" in base:
            candidates.append(base)
            if remote and not base.startswith(f"{remote}/"):
                candidates.append(f"{remote}/{base}")
        else:
            if remote:
                candidates.append(f"{remote}/{base}")
            candidates.append(base)
    if config.base_sha:
        candidates.append(config.base_sha)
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


def _git(root: Path, *args: str) -> str:
    """git stdout via a temporary file (PY-003: no pipe capture).

    `safe.directory` lets the bosn container (root) read the host user's
    checkout; `--no-optional-locks` keeps `status` from rewriting the index
    as root.
    """
    argv = ["git", "-c", "safe.directory=*", "--no-optional-locks", *args]
    with tempfile.TemporaryFile() as out, tempfile.TemporaryFile() as err:
        proc = subprocess.run(argv, cwd=root, stdout=out, stderr=err, check=False)
        out.seek(0)
        stdout = out.read().decode("utf-8", errors="replace")
        if proc.returncode != 0:
            err.seek(0)
            stderr = err.read().decode("utf-8", errors="replace")
            raise subprocess.CalledProcessError(
                proc.returncode, argv, output=stdout, stderr=stderr
            )
        return stdout


def _is_detached_head(root: Path) -> bool:
    try:
        _git(root, "symbolic-ref", "--quiet", "HEAD")
    except subprocess.CalledProcessError:
        return True
    except OSError:
        return False
    return False


def _resolve_merge_base(root: Path, candidates: tuple[str, ...]) -> str | None:
    for ref in candidates:
        try:
            base = _git(root, "merge-base", ref, "HEAD").strip()
        except (OSError, subprocess.CalledProcessError):
            continue
        if base:
            return base
    return None


def changed_paths(
    root: Path,
    *,
    config: BaseRefConfig | None = None,
    env: Mapping[str, str] | None = None,
) -> list[str] | None:
    """Paths changed between merge-base(configured base, HEAD) and HEAD, or None
    when that is undeterminable or the tree is dirty (soldr#5479)."""
    cfg = config if config is not None else BaseRefConfig.from_env(env)
    try:
        dirty = _git(root, "status", "--porcelain")
    except (OSError, subprocess.CalledProcessError):
        return None
    if dirty.strip():
        return None
    detached = _is_detached_head(root)
    base = _resolve_merge_base(root, candidate_base_refs(cfg, detached_head=detached))
    if base is None:
        return None
    try:
        out = _git(root, "diff", "--name-only", "--no-renames", base, "HEAD")
    except (OSError, subprocess.CalledProcessError):
        return None
    return [ln for ln in out.splitlines() if ln]
