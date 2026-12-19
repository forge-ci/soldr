#!/usr/bin/env python3
"""Single environment probe and cache-domain controller for Forge CI (soldr#4653).

Run ``forge_env.py probe`` once at the start of a job. It inspects the runner
environment, mounts, and event payload once and emits a versioned, normalized
contract to ``GITHUB_ENV`` (and mirrors ``if:``-relevant keys to
``GITHUB_OUTPUT``). Every later step and script reads only those contract
variables instead of re-deriving runner or cache state in workflow YAML.

Contract (``FORGE_ENV_VERSION=1``):
  FORGE_ENV_VERSION        ``1``
  FORGE_CI                 ``1`` on a Forge Dell runner, ``0`` otherwise
  FORGE_LEASED             ``1`` when backed by a Signal lease, ``0`` otherwise
  FORGE_TRUST              ``trusted`` | ``internal`` | ``fork`` | ``hosted``
  FORGE_CACHE_MODE         ``node`` | ``actions`` | ``none``
  FORGE_CACHE_ROOT         Selected cache domain directory (also sets
                           ``SOLDR_CACHE_DIR`` and ``ZCCACHE_CACHE_DIR``)
  FORGE_CACHE_WARM         ``1`` when the node slot's Dylint inventory matches
                           ``.warm``, ``0`` otherwise
  FORGE_COOK               ``on`` iff ``FORGE_CACHE_MODE == "node"``, else ``off``
  FORGE_SEED_ZCCACHE       ``1`` when Tier-2 zccache Actions restore should run,
                           else ``0``
  FORGE_SEED_DYLINT        ``1`` when Dylint Actions restore should run, else ``0``
  FORGE_SEED_FROM_ACTIONS  ``1`` when either ``FORGE_SEED_ZCCACHE`` or
                           ``FORGE_SEED_DYLINT`` is ``1``, else ``0``
  FORGE_SAVE_TO_ACTIONS    ``1`` when Actions cache save should run, else ``0``
  FORGE_REASON             Machine-readable reason for the chosen contract

Usage:
  forge_env.py probe [--target T] [--runner-temp DIR] [--workspace DIR]
  forge_env.py select [--runner-temp DIR]
  forge_env.py attach --layer tier-2|dylint-driver|dylint-trees ...
  forge_env.py stage --layer tier-2|dylint-driver ...
  forge_env.py cleanup-stage [--workspace DIR]
  forge_env.py check-freshness
  forge_env.py scope-version [--workspace DIR]
  forge_env.py release [--runner-temp DIR]
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import shutil
import stat
import sys
import tempfile
import time
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import Literal
from uuid import uuid4

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "src"))
from soldr import _env  # noqa: E402  # pylint: disable=wrong-import-position

sys.path.insert(0, str(Path(__file__).resolve().parent))
# pylint: disable-next=wrong-import-position
from forge_mounts import (  # noqa: E402
    SharedLowerRoot,
    classify_path,
    is_ram_backed,
    mount_sharing,
    read_mountinfo,
    runner_slot_root,
)

STDLIB_PYTHON_FLOOR = (3, 10)
if sys.version_info < STDLIB_PYTHON_FLOOR:  # pragma: no cover - old runner image
    sys.exit(
        f"forge_env.py needs Python >= "
        f"{'.'.join(map(str, STDLIB_PYTHON_FLOOR))}, got {sys.version.split()[0]}"
    )

CONTRACT_VERSION = "1"
DEFAULT_TARGET = "x86_64-unknown-linux-gnu"

CONTRACT_ENV_KEYS: tuple[str, ...] = (
    "FORGE_ENV_VERSION",
    "FORGE_CI",
    "FORGE_LEASED",
    "FORGE_TRUST",
    "FORGE_CACHE_MODE",
    "FORGE_CACHE_ROOT",
    "FORGE_CACHE_WARM",
    "FORGE_COOK",
    "FORGE_SEED_ZCCACHE",
    "FORGE_SEED_DYLINT",
    "FORGE_SEED_FROM_ACTIONS",
    "FORGE_SAVE_TO_ACTIONS",
    "FORGE_REASON",
)

CONTRACT_OUTPUT_KEYS: tuple[str, ...] = (
    "FORGE_ENV_VERSION",
    "FORGE_CI",
    "FORGE_LEASED",
    "FORGE_TRUST",
    "FORGE_CACHE_MODE",
    "FORGE_CACHE_WARM",
    "FORGE_COOK",
    "FORGE_SEED_ZCCACHE",
    "FORGE_SEED_DYLINT",
    "FORGE_SEED_FROM_ACTIONS",
    "FORGE_SAVE_TO_ACTIONS",
    "FORGE_REASON",
)

SLOTS = 4
STALE_SECS = 6 * 3600
LEASE = ".lease"
WARM = ".warm"
STATE_FILE = "forge-node-cache-slot"
FALLBACK_STATE_FILE = "forge-host-ci-fallback"
DYLINT_ATTACHED = "forge-node-cache-dylint-attached"
DYLINT_TREES = ("libraries", "target")
# soldr#4442: workspace-relative staging root so @actions/cache hashes one
# identical path string on both Dell and GitHub-hosted runners.
ACTIONS_CACHE_STAGE_ROOT = ".soldr-actions-cache"

RUNNER_CACHE_DIRS = (
    "SOLDR_CACHE_DIR",
    "ZCCACHE_CACHE_DIR",
    "CARGO_HOME",
    "RUSTUP_HOME",
)

Trust = Literal["trusted", "internal", "fork", "hosted"]
CacheMode = Literal["node", "actions", "none"]
CookMode = Literal["on", "off"]


@dataclass(frozen=True)
class StageMapping:
    stage_rel: str
    cache_rel: str


ACTIONS_CACHE_LAYERS: dict[str, tuple[StageMapping, ...]] = {
    "tier-2": (StageMapping("zccache-daemon-state", "cache/zccache/daemon-state"),),
    "dylint-driver": (
        StageMapping("dylint/drivers", "dylint/drivers"),
        StageMapping("dylint/prepared", "dylint/prepared"),
    ),
}


@dataclass(frozen=True)
class EnvEntry:
    """One ``KEY=VALUE`` line written to ``GITHUB_ENV`` or ``GITHUB_OUTPUT``."""

    key: str
    value: str


@dataclass(frozen=True)
class ForgeContract:
    """Normalized environment contract emitted by ``forge_env.py probe``."""

    version: str
    forge_ci: bool
    leased: bool
    trust: Trust
    cache_mode: CacheMode
    cache_root: str
    cache_warm: bool
    cook: CookMode
    seed_zccache: bool
    seed_dylint: bool
    seed_from_actions: bool
    save_to_actions: bool
    reason: str

    def env_entries(self) -> tuple[EnvEntry, ...]:
        entries: list[EnvEntry] = [
            EnvEntry("FORGE_ENV_VERSION", self.version),
            EnvEntry("FORGE_CI", "1" if self.forge_ci else "0"),
            EnvEntry("FORGE_LEASED", "1" if self.leased else "0"),
            EnvEntry("FORGE_TRUST", self.trust),
            EnvEntry("FORGE_CACHE_MODE", self.cache_mode),
            EnvEntry("FORGE_CACHE_ROOT", self.cache_root),
            EnvEntry("FORGE_CACHE_WARM", "1" if self.cache_warm else "0"),
            EnvEntry("FORGE_COOK", self.cook),
            EnvEntry("FORGE_SEED_ZCCACHE", "1" if self.seed_zccache else "0"),
            EnvEntry("FORGE_SEED_DYLINT", "1" if self.seed_dylint else "0"),
            EnvEntry("FORGE_SEED_FROM_ACTIONS", "1" if self.seed_from_actions else "0"),
            EnvEntry("FORGE_SAVE_TO_ACTIONS", "1" if self.save_to_actions else "0"),
            EnvEntry("FORGE_REASON", self.reason),
        ]
        if self.cache_root:
            root = Path(self.cache_root)
            entries.append(EnvEntry("SOLDR_CACHE_DIR", str(root)))
            entries.append(
                EnvEntry("ZCCACHE_CACHE_DIR", str(root / "cache" / "zccache"))
            )
        return tuple(entries)

    def output_entries(self) -> tuple[EnvEntry, ...]:
        output_set = set(CONTRACT_OUTPUT_KEYS)
        return tuple(entry for entry in self.env_entries() if entry.key in output_set)


@dataclass(frozen=True)
class SlotAcquisition:
    slot: Path | None
    reason: str
    warm: bool = False


@dataclass(frozen=True)
class FreshnessRecord:
    mode: str
    host: str | None
    layer: str
    key: str
    actions_cache_present: bool


def _parse_labels(raw: str) -> tuple[str, ...]:
    text = raw.strip()
    if not text:
        return ()
    if text.startswith("["):
        try:
            parsed = json.loads(text)
            if isinstance(parsed, list):
                return tuple(
                    item.strip()
                    for item in parsed
                    if isinstance(item, str) and item.strip()
                )
        except ValueError:
            pass
    return tuple(token for token in re.split(r"[\s,]+", text) if token)


def _fork_from_event_payload(env: Mapping[str, str]) -> bool:
    event_path = env.get("GITHUB_EVENT_PATH", "").strip()
    if not event_path:
        return False
    try:
        payload = json.loads(Path(event_path).read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return True
    pr = payload.get("pull_request") if isinstance(payload, dict) else None
    head = pr.get("head") if isinstance(pr, dict) else None
    head_repo = head.get("repo") if isinstance(head, dict) else None
    head_full = head_repo.get("full_name") if isinstance(head_repo, dict) else None
    if not isinstance(head_full, str) or not head_full.strip():
        return True
    repo = payload.get("repository") if isinstance(payload, dict) else None
    base_full = env.get("GITHUB_REPOSITORY", "").strip() or (
        repo.get("full_name", "") if isinstance(repo, dict) else ""
    )
    if not isinstance(base_full, str) or not base_full.strip():
        return True
    return head_full.strip().casefold() != base_full.strip().casefold()


def _is_fork_pr(env: Mapping[str, str]) -> bool:
    if env.get("FORGE_NODE_CACHE_TRUST", "").strip().lower() == "fork":
        return True
    if env.get("FORGE_PR_IS_FORK", "").strip() == "1":
        return True
    event_name = env.get("GITHUB_EVENT_NAME", "").strip()
    if event_name == "pull_request_target":
        return True
    return event_name == "pull_request" and _fork_from_event_payload(env)


def _is_forge_ci(env: Mapping[str, str]) -> bool:
    if env.get("RUNNER_ENVIRONMENT", "").strip().lower() == "github-hosted":
        return False
    for key, value in env.items():
        if key.startswith("FORGE_NODE_CACHE") and value.strip():
            return True
    for key in (
        "FORGE_REPO_CACHE",
        "FORGE_REPO_CACHE_SKIPPED",
        "FORGE_FALLBACK_CACHE",
        "FORGE_CARGO_MIRROR_CONFIG",
        "FORGE_LEASE_ID",
        "OBS_RUNNER_STATE",
    ):
        if env.get(key, "").strip():
            return True
    if env.get("RUNNER_NAME", "").strip().lower().startswith("dell-"):
        return True
    labels = {label.lower() for label in _parse_labels(env.get("RUNNER_LABELS", ""))}
    return any(
        label in {"forge-pool", "forge-quick"} or label.startswith(("lease:", "lease-"))
        for label in labels
    )


def _is_leased(env: Mapping[str, str], *, forge_ci: bool) -> bool:
    if not forge_ci:
        return False
    if env.get("FORGE_REPO_CACHE_SKIPPED", "").strip() == "no-lease":
        return False
    if env.get("FORGE_NODE_CACHE_TRUST_FALLBACK", "").strip() == "no-lease-class":
        return False
    if env.get("FORGE_LEASE_ID", "").strip():
        return True
    if env.get("FORGE_REPO_CACHE", "").strip() == "1":
        return True
    labels = _parse_labels(env.get("RUNNER_LABELS", ""))
    return any(label.lower().startswith(("lease:", "lease-")) for label in labels)


def _resolve_trust(env: Mapping[str, str], *, forge_ci: bool, is_fork: bool) -> Trust:
    if is_fork:
        return "fork"
    if not forge_ci:
        return "hosted"
    raw = env.get("FORGE_NODE_CACHE_TRUST", "").strip().lower()
    if raw == "trusted":
        return "trusted"
    if raw == "internal":
        return "internal"
    if raw == "fork":
        return "fork"
    if env.get("FORGE_NODE_CACHE") == "1":
        return (
            "internal" if env.get("GITHUB_EVENT_NAME") == "pull_request" else "trusted"
        )
    return "internal"


def enabled(env: Mapping[str, str]) -> bool:
    return env.get("FORGE_NODE_CACHE") == "1" and bool(env.get("SOLDR_CACHE_DIR"))


def zccache_mount_only(env: Mapping[str, str], trust: Trust) -> bool:
    """soldr#4618: a PR job's writable zccache clone backs the domain alone.

    Requires an explicit ``FORGE_NODE_CACHE_TRUST`` of ``trusted`` or
    ``internal`` so an unset or unknown trust class never fails open.
    """
    raw_trust = env.get("FORGE_NODE_CACHE_TRUST", "").strip().lower()
    if raw_trust not in ("trusted", "internal") or trust not in ("trusted", "internal"):
        return False
    mount = env.get("ZCCACHE_CACHE_DIR")
    if not mount:
        return False
    path = Path(mount)
    return path.is_dir() and os.access(path, os.W_OK | os.X_OK)


def _try_lease(slot: Path, owner: str, now: float) -> bool:
    lease = slot / LEASE
    slot.mkdir(parents=True, exist_ok=True)
    try:
        lease.mkdir()
    except FileExistsError:
        try:
            age = now - lease.stat().st_mtime
        except FileNotFoundError:
            return False
        if age < STALE_SECS:
            return False
        shutil.rmtree(lease, ignore_errors=True)
        try:
            lease.mkdir()
        except FileExistsError:
            return False
    (lease / "owner").write_text(owner + "\n", encoding="utf-8")
    return True


def _link(link: Path, dest: Path) -> None:
    dest.mkdir(parents=True, exist_ok=True)
    if link.is_symlink() or link.is_file():
        link.unlink()
    elif link.exists():
        shutil.rmtree(link)
    link.parent.mkdir(parents=True, exist_ok=True)
    link.symlink_to(dest, target_is_directory=True)


def _retry_read_only_cleanup(
    remove: Callable[[str], object],
    path: str,
    error: BaseException,
) -> None:
    if not isinstance(error, PermissionError) or remove not in (os.unlink, os.rmdir):
        raise error
    entry = Path(path)
    parent = entry.parent
    parent.chmod(parent.stat().st_mode | stat.S_IWUSR)
    if os.name == "nt" and remove is os.unlink and not entry.is_symlink():
        entry.chmod(entry.stat().st_mode | stat.S_IWUSR)
    remove(path)


def _discard_tree(path: Path) -> None:
    try:
        if path.is_symlink():
            path.unlink()
        else:
            # onerror works across Python 3.10+ (including runner system Python).
            # pylint: disable-next=deprecated-argument
            shutil.rmtree(
                path,
                onerror=lambda remove, entry, error: _retry_read_only_cleanup(
                    remove, entry, error[1]
                ),
            )
    except FileNotFoundError:
        pass
    except OSError as exc:
        print(f"::warning::forge_env: could not remove {path}: {exc}")


ZCCACHE_INDEX_FILES = frozenset({"index.entries", "index.bin"})
ZCCACHE_DATA_DIRS = frozenset({"objects", "blobs"})
ZCCACHE_RUNTIME_FILES = frozenset({"lock", "pid"})
ZCCACHE_RUNTIME_SUFFIXES = (".lock", ".sock", ".socket", ".pid")


def _is_zccache_runtime_file(name: str) -> bool:
    return name in ZCCACHE_RUNTIME_FILES or name.endswith(ZCCACHE_RUNTIME_SUFFIXES)


def _zccache_store_populated(path: Path) -> bool:
    """Return True iff ``daemon-state`` holds persisted zccache index/object data."""
    if path.is_symlink() or not path.is_dir():
        return False
    try:
        for root_str, dirs, files in os.walk(path):
            dirs[:] = [name for name in dirs if name != "staging"]
            rel_parts = Path(root_str).relative_to(path).parts
            in_data_tree = any(
                part in ZCCACHE_DATA_DIRS or part.startswith("embedded-")
                for part in rel_parts
            )
            for filename in files:
                if _is_zccache_runtime_file(filename):
                    continue
                if filename in ZCCACHE_INDEX_FILES or in_data_tree:
                    return True
        return False
    except OSError:
        return False


def _dir_is_populated(path: Path) -> bool:
    """Return True iff ``path`` is a real directory containing at least one file."""
    if path.is_symlink() or not path.is_dir():
        return False
    try:
        for _root, _dirs, files in os.walk(path):
            if files:
                return True
        return False
    except OSError:
        return False


def _dylint_pair_populated(root: Path) -> bool:
    """soldr#4661: never persist or reuse a half-written Dylint tree pair."""
    return all(_dir_is_populated(root / name) for name in DYLINT_TREES)


def _dylint_inventory(slot: Path) -> str:
    """Fingerprint the path, type and size of every entry without reading payloads."""
    root = slot / "dylint-trees"
    digest = hashlib.sha256()

    def visit(path: Path) -> None:
        info = path.lstat()
        mode = info.st_mode
        value: str | int = 0
        if stat.S_ISLNK(mode):
            value = os.readlink(path)
        elif stat.S_ISREG(mode):
            value = info.st_size
        record = (path.relative_to(root).as_posix(), stat.S_IFMT(mode), value)
        digest.update(json.dumps(record).encode("utf-8") + b"\n")
        if stat.S_ISDIR(mode):
            for child in sorted(path.iterdir()):
                visit(child)

    for name in DYLINT_TREES:
        tree = root / name
        if tree.is_symlink() or not tree.is_dir():
            raise FileNotFoundError(tree)
        visit(tree)
    return f"dylint-inventory-v1 {digest.hexdigest()}\n"


def _dylint_cache_hit(slot: Path) -> bool:
    if not _dylint_pair_populated(slot / "dylint-trees"):
        return False
    try:
        return (slot / WARM).read_text(encoding="utf-8") == _dylint_inventory(slot)
    except (OSError, UnicodeError):
        return False


def _replace_dylint_tree(source: Path | None, dest: Path) -> None:
    dest.parent.mkdir(parents=True, exist_ok=True)
    suffix = uuid4().hex
    incoming = dest.with_name(f".{dest.name}-{suffix}.incoming")
    previous = dest.with_name(f".{dest.name}-{suffix}.previous")
    keep_previous = False
    try:
        if source is None:
            incoming.mkdir()
        else:
            shutil.copytree(source, incoming, symlinks=True)
        if dest.is_symlink() or dest.exists():
            dest.rename(previous)
            keep_previous = True
        try:
            incoming.rename(dest)
        except (Exception, KeyboardInterrupt):
            if keep_previous:
                previous.rename(dest)
                keep_previous = False
            raise
        keep_previous = False
    finally:
        _discard_tree(incoming)
        if keep_previous:
            print(f"::warning::forge_env: previous Dylint tree retained at {previous}")
        else:
            _discard_tree(previous)


def attach_dylint(runner_temp: Path, workspace: Path, *, reuse: bool = False) -> bool:
    try:
        state = runner_temp / STATE_FILE
        if not state.is_file():
            return False
        slot = Path(state.read_text(encoding="utf-8").strip())
        restored_root = workspace / "target" / "dylint"
        if not reuse:
            # Replacing Dylint trees invalidates any prior seal until release(success=True).
            (slot / WARM).unlink(missing_ok=True)
            # soldr#4661: if either restored tree is missing/empty, drop both
            # rather than persisting an asymmetric libraries+empty-target pair.
            both_populated = all(
                _dir_is_populated(restored_root / tree) for tree in DYLINT_TREES
            )
            for tree in DYLINT_TREES:
                path = restored_root / tree
                dest = slot / "dylint-trees" / tree
                if path.is_symlink():
                    path.unlink()
                restored = path if (both_populated and path.is_dir()) else None
                _replace_dylint_tree(restored, dest)
                _link(path, dest)
        else:
            for tree in DYLINT_TREES:
                path = restored_root / tree
                dest = slot / "dylint-trees" / tree
                _link(path, dest)
        (runner_temp / DYLINT_ATTACHED).touch()
        return True
    # Cache population is optional, including on unexpected failures.
    # pylint: disable-next=broad-exception-caught
    except (Exception, KeyboardInterrupt) as exc:
        print(f"::warning::forge_env: could not attach Dylint trees: {exc}")
        return False


def _reuse_dylint(slot: Path, runner_temp: Path, workspace: Path) -> bool:
    warm = _dylint_cache_hit(slot)
    if warm and attach_dylint(runner_temp, workspace, reuse=True):
        return True
    # Only drop .warm when the inventory check failed or attach failed; intact
    # trees remain sealed across cancelled/timed-out jobs (soldr#4741).
    (slot / WARM).unlink(missing_ok=True)
    for tree in DYLINT_TREES:
        path = workspace / "target" / "dylint" / tree
        if path.is_symlink():
            path.unlink()
    return False


def _acquire_node_slot(
    env: Mapping[str, str],
    target: str,
    runner_temp: Path,
    workspace: Path,
    *,
    trust: Trust,
    mountinfo_path: Path = Path("/proc/self/mountinfo"),
) -> SlotAcquisition:
    cache_enabled = enabled(env)
    full_runner_slot = cache_enabled and all(
        env.get(name) for name in RUNNER_CACHE_DIRS
    )
    pr_clone_slot = (not full_runner_slot) and zccache_mount_only(env, trust)
    runner_slot = full_runner_slot or pr_clone_slot
    if not (cache_enabled or runner_slot):
        return SlotAcquisition(None, "no-node-cache")
    mount = Path(env["ZCCACHE_CACHE_DIR"] if runner_slot else env["SOLDR_CACHE_DIR"])
    shared = SharedLowerRoot(mount.resolve(), target)
    root = shared.base
    if root.is_relative_to(runner_temp.resolve()):
        print(f"forge_env: ignoring temporary cache root {root}")
        return SlotAcquisition(None, "temp-cache-root")
    slot: Path | None
    if runner_slot:
        # soldr#5145: slots that share one writable directory share one
        # root-owner.lock that another slot's broker cannot adopt, so such a
        # mount is scoped by the stable physical slot name. soldr#5191: a
        # repo-cache mount is this slot's own overlay over the shared EROFS
        # lower, which serves soldr-host-ci/<target>/host-ci with no slot in
        # it; scoping there missed the lower and rebuilt 8-11 GiB in RAM.
        sharing = mount_sharing(mount.resolve(), read_mountinfo(mountinfo_path))
        slot = runner_slot_root(shared, sharing, _stable_slot_name(env)).base
        print(f"forge_env: runner slot cache mount is {sharing.value}")
        reason = "node-pr-zccache-clone" if pr_clone_slot else "node-runner-slot"
        print(f"forge_env: using runner slot {slot}")
    else:
        owner = f"{env.get('GITHUB_RUN_ID', '?')}/{env.get('GITHUB_JOB', '?')}"
        now = time.time()
        slot = next(
            (
                root / f"slot-{i}"
                for i in range(SLOTS)
                if _try_lease(root / f"slot-{i}", owner, now)
            ),
            None,
        )
        if slot is None:
            print(
                f"forge_env: all {SLOTS} slots under {root} busy -- using actions/cache"
            )
            return SlotAcquisition(None, "slots-busy")
        reason = "node-leased-slot"
        print(f"forge_env: leased {slot}")
    runner_temp.mkdir(parents=True, exist_ok=True)
    (runner_temp / DYLINT_ATTACHED).unlink(missing_ok=True)
    (runner_temp / STATE_FILE).write_text(str(slot), encoding="utf-8")
    warm = _reuse_dylint(slot, runner_temp, workspace)
    return SlotAcquisition(slot=slot, reason=reason, warm=warm)


def _fallback_candidates(env: Mapping[str, str], trust: Trust) -> list[Path]:
    candidates: list[Path] = []
    if trust == "internal":
        pr_scratch = env.get("FORGE_NODE_CACHE_PR_SCRATCH", "").strip()
        if pr_scratch:
            scratch_path = Path(pr_scratch)
            if scratch_path.is_dir() and os.access(scratch_path, os.W_OK | os.X_OK):
                candidates.append(scratch_path)
    if runner_workspace := env.get("RUNNER_WORKSPACE"):
        candidates.append(Path(runner_workspace))
    if workspace := env.get("GITHUB_WORKSPACE"):
        candidates.append(Path(workspace).parent)
    return list(dict.fromkeys(candidates))


def _fallback_domain(
    env: Mapping[str, str],
    target: str,
    runner_temp: Path,
    *,
    trust: Trust,
    mountinfo_path: Path = Path("/proc/self/mountinfo"),
    forge_ci: bool = False,
) -> Path:
    mounts = read_mountinfo(mountinfo_path)
    for base in _fallback_candidates(env, trust):
        domain = base.resolve() / ".soldr-host-ci" / target
        kind = classify_path(domain, mounts) if mounts else None
        fstype = kind.value if kind else None
        # soldr#5191: an overlay whose upper is a RAM tmpfs is RAM too. A
        # Forge Dell's workspace overlay is RAM-first (gh-runner#935) and its
        # upper is invisible from the container, so unknown counts as RAM.
        if kind and is_ram_backed(kind, unknown_overlay_upper_is_ram=forge_ci):
            print(f"forge_env: skipping {domain} on {fstype} (RAM-backed)")
            continue
        if domain.is_symlink() or domain.parent.is_symlink():
            raise ValueError(f"host CI cache root uses a symlink: {domain}")
        try:
            domain.mkdir(parents=True, exist_ok=True)
        except OSError as exc:
            print(f"forge_env: cannot use {domain}: {exc}")
            continue
        runner_temp.mkdir(parents=True, exist_ok=True)
        (runner_temp / FALLBACK_STATE_FILE).write_text(str(domain), encoding="utf-8")
        print(
            f"forge_env: selected {domain} "
            f"(workspace fallback, {fstype or 'filesystem type unavailable'})"
        )
        return domain
    domain = runner_temp / "soldr-host-ci" / target
    if domain.is_symlink():
        raise ValueError(f"host CI cache root is a symlink: {domain}")
    domain.mkdir(parents=True, exist_ok=True)
    print(f"forge_env: selected {domain} (last resort: no usable workspace fallback)")
    return domain


def _prepare_domain_dir(domain: Path) -> None:
    if domain.is_symlink():
        raise ValueError(f"host CI cache root is a symlink: {domain}")
    domain.mkdir(parents=True, exist_ok=True)
    (domain / "cache" / "zccache").mkdir(parents=True, exist_ok=True)


def _write_kv_file(path: Path, entries: Sequence[EnvEntry]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("a", encoding="utf-8") as handle:
        for entry in entries:
            safe_value = entry.value.replace("\r", " ").replace("\n", " ")
            handle.write(f"{entry.key}={safe_value}\n")


def _emit_contract(env: Mapping[str, str], contract: ForgeContract) -> None:
    github_env = env.get("GITHUB_ENV", "").strip()
    if github_env:
        _write_kv_file(Path(github_env), contract.env_entries())
    github_output = env.get("GITHUB_OUTPUT", "").strip()
    if github_output:
        _write_kv_file(Path(github_output), contract.output_entries())


def _safe_error_contract(
    target: str, runner_temp: Path, exc: BaseException
) -> ForgeContract:
    cache_mode: CacheMode = "actions"
    cache_root = ""
    try:
        fallback = runner_temp / "soldr-host-ci" / target
        _prepare_domain_dir(fallback)
        cache_root = str(fallback)
    except (OSError, ValueError):
        cache_mode = "none"
    reason = f"probe-error:{type(exc).__name__}"
    print(
        f"::warning::forge_env: probe failed ({exc}); using hosted-safe contract ({reason})"
    )
    seed = cache_mode == "actions"
    return ForgeContract(
        version=CONTRACT_VERSION,
        forge_ci=False,
        leased=False,
        trust="hosted",
        cache_mode=cache_mode,
        cache_root=cache_root,
        cache_warm=False,
        cook="off",
        seed_zccache=seed,
        seed_dylint=seed,
        seed_from_actions=seed,
        save_to_actions=False,
        reason=reason,
    )


@dataclass(frozen=True)
class SeedFlags:
    zccache: bool
    dylint: bool


def _resolve_seed_flags(
    cache_mode: CacheMode, domain: Path, *, dylint_warm: bool
) -> SeedFlags:
    if cache_mode == "node":
        zccache_warm = _zccache_store_populated(
            domain / "cache" / "zccache" / "daemon-state"
        )
        return SeedFlags(zccache=not zccache_warm, dylint=not dylint_warm)
    if cache_mode == "actions":
        return SeedFlags(zccache=True, dylint=True)
    return SeedFlags(zccache=False, dylint=False)


def _probe_impl(
    env: Mapping[str, str],
    target: str,
    runner_temp: Path,
    workspace: Path,
    *,
    mountinfo_path: Path = Path("/proc/self/mountinfo"),
) -> ForgeContract:
    upstream_version = env.get("FORGE_ENV_VERSION", "").strip()
    if upstream_version and upstream_version != CONTRACT_VERSION:
        print(
            f"::warning::forge_env: unknown upstream FORGE_ENV_VERSION="
            f"{upstream_version!r}; normalizing to v{CONTRACT_VERSION}"
        )

    is_fork = _is_fork_pr(env)
    forge_ci = _is_forge_ci(env)
    leased = _is_leased(env, forge_ci=forge_ci)
    trust = _resolve_trust(env, forge_ci=forge_ci, is_fork=is_fork)

    if forge_ci and not leased:
        runner_name = env.get("RUNNER_NAME", "unknown")
        print(
            f"::warning::forge_env: Forge Dell runner {runner_name!r} has no "
            "Signal lease (legacy-jit-no-lease); see forge-ci/soldr#4649"
        )

    cache_disabled = env.get("FORGE_CACHE_DISABLE", "").strip() == "1"
    slot_acq = SlotAcquisition(None, "disabled")
    if not cache_disabled and forge_ci and trust != "fork":
        slot_acq = _acquire_node_slot(
            env,
            target,
            runner_temp,
            workspace,
            trust=trust,
            mountinfo_path=mountinfo_path,
        )

    if cache_disabled:
        domain = _fallback_domain(
            env,
            target,
            runner_temp,
            trust=trust,
            mountinfo_path=mountinfo_path,
            forge_ci=forge_ci,
        )
        _prepare_domain_dir(domain)
        cache_mode: CacheMode = "none"
        cache_warm = False
        base_reason = "cache-disabled"
    elif slot_acq.slot is not None:
        domain = slot_acq.slot / "host-ci"
        _prepare_domain_dir(domain)
        cache_mode = "node"
        cache_warm = slot_acq.warm
        if leased:
            base_reason = f"{slot_acq.reason}-{trust}"
        else:
            base_reason = f"legacy-jit-no-lease:{slot_acq.reason}-{trust}"
        print(f"forge_env: selected {domain} (persistent node cache slot)")
    else:
        domain = _fallback_domain(
            env,
            target,
            runner_temp,
            trust=trust,
            mountinfo_path=mountinfo_path,
            forge_ci=forge_ci,
        )
        _prepare_domain_dir(domain)
        cache_mode = "actions"
        cache_warm = False
        if trust == "fork":
            base_reason = (
                "legacy-jit-no-lease:fork-pr"
                if (forge_ci and not leased)
                else "fork-pr"
            )
        elif not forge_ci:
            base_reason = "hosted-github"
        elif not leased:
            base_reason = f"legacy-jit-no-lease:fallback-{slot_acq.reason}"
        else:
            base_reason = f"fallback-{slot_acq.reason}"

    cook: CookMode = "on" if cache_mode == "node" else "off"
    seed = _resolve_seed_flags(cache_mode, domain, dylint_warm=cache_warm)
    seed_from_actions = seed.zccache or seed.dylint
    is_pr = env.get("GITHUB_EVENT_NAME", "").strip() == "pull_request"
    save_to_actions = (cache_mode == "actions") and (trust != "fork") and (not is_pr)

    return ForgeContract(
        version=CONTRACT_VERSION,
        forge_ci=forge_ci,
        leased=leased,
        trust=trust,
        cache_mode=cache_mode,
        cache_root=str(domain),
        cache_warm=cache_warm,
        cook=cook,
        seed_zccache=seed.zccache,
        seed_dylint=seed.dylint,
        seed_from_actions=seed_from_actions,
        save_to_actions=save_to_actions,
        reason=base_reason,
    )


def probe(
    env: Mapping[str, str],
    target: str,
    runner_temp: Path,
    workspace: Path,
    *,
    mountinfo_path: Path = Path("/proc/self/mountinfo"),
) -> ForgeContract:
    """Probe the runner once, emit the contract, and never fail the job."""
    try:
        contract = _probe_impl(
            env, target, runner_temp, workspace, mountinfo_path=mountinfo_path
        )
    # Any probe error must fall back to the hosted-safe contract rather than
    # breaking the job or guessing ``node`` (soldr#4653).
    # pylint: disable-next=broad-exception-caught
    except Exception as exc:
        contract = _safe_error_contract(target, runner_temp, exc)
    _emit_contract(env, contract)
    return contract


def select(env: Mapping[str, str]) -> Path:
    """Re-export ``SOLDR_CACHE_DIR`` and ``ZCCACHE_CACHE_DIR`` from the contract.

    Used after actions like ``setup-soldr`` that overwrite cache environment
    variables. Reads only ``FORGE_CACHE_ROOT``; never re-derives the decision.
    """
    raw_root = env.get("FORGE_CACHE_ROOT", "").strip()
    if not raw_root:
        raise ValueError("FORGE_CACHE_ROOT is unset; run forge_env.py probe first")
    domain = Path(raw_root)
    _prepare_domain_dir(domain)
    github_env = env.get("GITHUB_ENV", "").strip()
    if github_env:
        _write_kv_file(
            Path(github_env),
            (
                EnvEntry("SOLDR_CACHE_DIR", str(domain)),
                EnvEntry("ZCCACHE_CACHE_DIR", str(domain / "cache" / "zccache")),
            ),
        )
    mode = env.get("FORGE_CACHE_MODE", "unknown")
    print(f"forge_env: selected {domain} (mode={mode})")
    return domain


# soldr#4805 (gh-runner#934): a restored tier-2 generation once carried a
# 6.95 GiB dead `v1.15.26` tree next to the live version. The EXDEV copy
# fallback below put all of it into an 8 GiB per-slot tmpfs and the job hit
# ENOSPC. Version trees other than the live zccache versions (the workspace
# pin and the version the setup-soldr bootstrap embeds) are pruned before
# adopt and before save, and the copy is refused when it would take more than
# this fraction of the destination's free space.
ZCCACHE_VERSION_DIR = re.compile(r"^v\d+\.\d+\.\d+(?:[-+].*)?$")
ZCCACHE_PIN = re.compile(
    r'^zccache\s*=\s*\{[^}\n]*\bversion\s*=\s*"=?([0-9][^"]*)"', re.MULTILINE
)
# The bootstrap soldr that builds the workspace may embed an older zccache
# while a pin bump is pending (soldr#4443); its tree is live too.
BOOTSTRAP_ZCCACHE = re.compile(
    r"^\s*# bootstrap-embeds-zccache: v?(\S+)$", re.MULTILINE
)
BUILD_AND_TEST_WORKFLOW = Path(".github/workflows/_build-and-test.yml")
ZCCACHE_VERSION_ENV = "FORGE_ZCCACHE_VERSIONS"
ADOPT_COPY_MAX_FREE_FRACTION = 0.5
GIB = 1024**3


def _first_match(path: Path, pattern: re.Pattern[str]) -> str | None:
    try:
        match = pattern.search(path.read_text(encoding="utf-8"))
    except OSError:
        return None
    return match.group(1) if match else None


def expected_zccache_versions(
    env: Mapping[str, str], workspace: Path
) -> tuple[str, ...]:
    """The live zccache versions: env override, else Cargo pin + bootstrap's.

    ``FORGE_ZCCACHE_VERSIONS`` is a comma-separated override. Otherwise the
    workspace's exact ``zccache`` pin (what the source-built soldr embeds) and
    the ``# bootstrap-embeds-zccache:`` declaration in ``_build-and-test.yml``
    (what the setup-soldr bootstrap embeds). Empty means unknown: no pruning.
    """
    override = env.get(ZCCACHE_VERSION_ENV, "")
    found = [item.strip().lstrip("v") for item in override.split(",")]
    if not any(found):
        found = [
            _first_match(workspace / "Cargo.toml", ZCCACHE_PIN) or "",
            _first_match(workspace / BUILD_AND_TEST_WORKFLOW, BOOTSTRAP_ZCCACHE) or "",
        ]
    return tuple(dict.fromkeys(item for item in found if item))


def _is_live_version_dir(name: str, versions: Sequence[str]) -> bool:
    for version in versions:
        live = f"v{version}"
        if name == live or name.startswith((f"{live}-", f"{live}+")):
            return True
    return False


def prune_dead_zccache_versions(root: Path, versions: Sequence[str]) -> list[Path]:
    """Remove every ``v<X.Y.Z>`` tree under ``root`` not named in ``versions``.

    Same rule as ``measure_zccache_working_set.py --prune-dead-version-dirs``
    but keyed on the expected version rather than atime, because nothing has
    touched a freshly restored tree yet. Unversioned paths are kept.
    """
    pruned: list[Path] = []
    if root.is_symlink() or not root.is_dir():
        return pruned
    for dirpath, dirnames, _filenames in os.walk(root):
        keep: list[str] = []
        for name in dirnames:
            path = Path(dirpath) / name
            if not ZCCACHE_VERSION_DIR.match(name) or path.is_symlink():
                keep.append(name)
                continue
            if not _is_live_version_dir(name, versions):
                _discard_tree(path)
                pruned.append(path)
        # Never descend into version trees: nested names are store content.
        dirnames[:] = keep
    return pruned


def has_live_zccache_version(root: Path, versions: Sequence[str]) -> bool:
    """True iff ``root`` holds a populated tree of any of ``versions``."""
    if root.is_symlink() or not root.is_dir():
        return False
    for dirpath, dirnames, _filenames in os.walk(root):
        for name in dirnames:
            if _is_live_version_dir(name, versions) and _dir_is_populated(
                Path(dirpath) / name
            ):
                return True
        dirnames[:] = [n for n in dirnames if not ZCCACHE_VERSION_DIR.match(n)]
    return False


def _prune_report(root: Path, versions: Sequence[str], when: str) -> None:
    pruned = prune_dead_zccache_versions(root, versions)
    if pruned:
        names = ", ".join(sorted({path.name for path in pruned}))
        live = ", ".join(f"v{version}" for version in versions)
        print(
            f"forge_env: pruned dead zccache version trees {when} "
            f"(live {live}): {names} (soldr#4805)"
        )


def tree_bytes(path: Path) -> int:
    """Bytes a ``copytree`` of ``path`` writes (regular files, links not shared)."""
    total = 0
    for dirpath, _dirnames, filenames in os.walk(path):
        for name in filenames:
            try:
                info = (Path(dirpath) / name).lstat()
            except OSError:
                continue
            if stat.S_ISREG(info.st_mode):
                total += info.st_size
    return total


def _free_bytes(path: Path) -> int:
    probe_dir = path
    while not probe_dir.exists() and probe_dir != probe_dir.parent:
        probe_dir = probe_dir.parent
    return shutil.disk_usage(probe_dir).free


def _copy_fits(source: Path, dest: Path) -> bool:
    """False (with a loud warning) when the copy would eat over half the free space."""
    size = tree_bytes(source)
    free = _free_bytes(dest.parent)
    if size <= free * ADOPT_COPY_MAX_FREE_FRACTION:
        return True
    print(
        f"::warning::forge_env: tier-2 restore {size / GIB:.2f} GiB > "
        f"{int(ADOPT_COPY_MAX_FREE_FRACTION * 100)}% of free {free / GIB:.2f} GiB "
        f"on {dest.parent}; starting cold (gh-runner#934)"
    )
    return False


def _adopt_directory(source: Path, dest: Path) -> bool:
    """Atomically replace ``dest`` with ``source``, keeping ``dest`` a real dir.

    Returns False, leaving ``dest`` untouched and discarding ``source``, when a
    cross-device copy would not fit (soldr#4805).
    """
    dest.parent.mkdir(parents=True, exist_ok=True)
    suffix = uuid4().hex
    incoming = dest.with_name(f".{dest.name}-{suffix}.incoming")
    previous = dest.with_name(f".{dest.name}-{suffix}.previous")
    keep_previous = False
    try:
        try:
            source.rename(incoming)
        except OSError:
            if not _copy_fits(source, dest):
                _discard_tree(source)
                return False
            shutil.copytree(source, incoming, symlinks=True)
            _discard_tree(source)
        if dest.is_symlink() or dest.exists():
            dest.rename(previous)
            keep_previous = True
        try:
            incoming.rename(dest)
        except (Exception, KeyboardInterrupt):
            if keep_previous:
                previous.rename(dest)
                keep_previous = False
            raise
        keep_previous = False
    finally:
        _discard_tree(incoming)
        if not keep_previous:
            _discard_tree(previous)
    return True


def attach_restored(
    workspace: Path,
    cache_root: Path,
    layer: str,
    *,
    zccache_versions: Sequence[str] = (),
) -> bool:
    """Adopt workspace-relative Actions cache payload into ``FORGE_CACHE_ROOT``.

    For ``tier-2`` with known ``zccache_versions``, dead version trees are
    pruned from the stage first so they are never copied in (soldr#4805).
    """
    if cache_root.is_symlink():
        raise ValueError(f"host CI cache root is a symlink: {cache_root}")
    stage_root = workspace / ACTIONS_CACHE_STAGE_ROOT
    moved = False
    for mapping in ACTIONS_CACHE_LAYERS[layer]:
        src = stage_root / mapping.stage_rel
        dst = cache_root / mapping.cache_rel
        if src.is_dir() and not src.is_symlink():
            if layer == "tier-2" and _zccache_store_populated(dst):
                print(
                    f"forge_env: skipping tier-2 attach; {dst} is already populated (soldr#4741)"
                )
                continue
            if layer == "tier-2" and zccache_versions:
                _prune_report(src, zccache_versions, "before adopt")
            if _adopt_directory(src, dst):
                moved = True
    cleanup_stage(workspace)
    return moved


def _link_or_copy(src: str, dst: str) -> object:
    try:
        os.link(src, dst)
    except OSError:
        return shutil.copy2(src, dst)
    return dst


def stage_save(
    workspace: Path,
    cache_root: Path,
    layer: str,
    *,
    zccache_versions: Sequence[str] = (),
) -> bool:
    """Stage a ``FORGE_CACHE_ROOT`` subtree at its workspace-relative path for save.

    For ``tier-2`` with known ``zccache_versions``, dead version trees are
    pruned from the stage, and nothing is staged when no live tree remains,
    so a generation without the running version is never saved (soldr#4805).
    """
    stage_root = workspace / ACTIONS_CACHE_STAGE_ROOT
    staged = False
    for mapping in ACTIONS_CACHE_LAYERS[layer]:
        src = cache_root / mapping.cache_rel
        dst = stage_root / mapping.stage_rel
        if not src.is_dir():
            continue
        _discard_tree(dst)
        dst.parent.mkdir(parents=True, exist_ok=True)
        # soldr#5191: the stage is read once by actions/cache, so hardlink
        # instead of holding a second full copy (5.7 GiB) in the RAM workspace.
        shutil.copytree(src, dst, symlinks=True, copy_function=_link_or_copy)
        if layer == "tier-2" and zccache_versions:
            _prune_report(dst, zccache_versions, "before save")
            if not has_live_zccache_version(dst, zccache_versions):
                live = ", ".join(f"v{version}" for version in zccache_versions)
                print(
                    f"::warning::forge_env: no live zccache ({live}) tree in "
                    f"{src}; not saving tier-2 (soldr#4805)"
                )
                _discard_tree(dst)
                continue
        staged = True
    return staged


def cleanup_stage(workspace: Path) -> None:
    """Remove the temporary workspace-relative Actions cache staging directory."""
    stage_root = workspace / ACTIONS_CACHE_STAGE_ROOT
    if stage_root.exists() or stage_root.is_symlink():
        _discard_tree(stage_root)


def check_freshness(env: Mapping[str, str]) -> list[FreshnessRecord]:
    """Report missing exact main Actions cache entries on trusted Dell runs (soldr#4442)."""
    records: list[FreshnessRecord] = []
    for layer in ("dylint-trees", "dylint-driver"):
        prefix = f"FRESHNESS_{layer.upper().replace('-', '_')}"
        key = env.get(f"{prefix}_KEY", "")
        hit = env.get(f"{prefix}_HIT", "") == "true"
        record = FreshnessRecord(
            mode="freshness-check",
            host=env.get("RUNNER_NAME"),
            layer=layer,
            key=key,
            actions_cache_present=hit,
        )
        records.append(record)
        print(
            json.dumps(
                {
                    "mode": record.mode,
                    "host": record.host,
                    "layer": record.layer,
                    "key": record.key,
                    "actions_cache_present": record.actions_cache_present,
                }
            )
        )
        if not hit:
            print(
                f"::warning::actions cache fallback missing on main for {layer} "
                f"(key={key}); a hosted main run is needed to refresh it (soldr#4442)"
            )
    return records


def release(
    runner_temp: Path,
    *,
    success: bool = False,
    env: Mapping[str, str] | None = None,
) -> None:
    fallback = runner_temp / FALLBACK_STATE_FILE
    if fallback.is_file():
        domain = Path(fallback.read_text(encoding="utf-8").strip())
        if domain.is_absolute() and domain.parent.name == ".soldr-host-ci":
            _discard_tree(domain)
        if not domain.exists():
            fallback.unlink()
    state = runner_temp / STATE_FILE
    if not state.is_file():
        return
    slot = Path(state.read_text(encoding="utf-8").strip())
    attached = runner_temp / DYLINT_ATTACHED
    try:
        if success and attached.is_file():
            if not _dylint_pair_populated(slot / "dylint-trees"):
                print(
                    "::warning::forge_env: skipping .warm seal because Dylint "
                    "libraries/target pair is incomplete (soldr#4661)"
                )
            else:
                try:
                    inventory = _dylint_inventory(slot)
                except OSError as exc:
                    print(f"::warning::forge_env: could not seal Dylint trees: {exc}")
                else:
                    pending = slot / f".warm-{uuid4().hex}.incoming"
                    try:
                        pending.write_text(inventory, encoding="utf-8")
                        pending.replace(slot / WARM)
                    finally:
                        pending.unlink(missing_ok=True)
        elif not success and (slot / WARM).is_file() and not _dylint_cache_hit(slot):
            # Preserve .warm when Dylint trees remained intact across a
            # cancelled/timed-out job, but drop it if the run mutated/cleared them.
            (slot / WARM).unlink(missing_ok=True)
    finally:
        shutil.rmtree(slot / LEASE, ignore_errors=True)
        attached.unlink(missing_ok=True)
        state.unlink()
    cache_root = (env or {}).get("FORGE_CACHE_ROOT", str(slot / "host-ci"))
    print(f"forge_env: finished {slot} (root={cache_root})")


_JIT_SUFFIX_RE = re.compile(r"-jit-[0-9a-f]+$", re.IGNORECASE)


def _stable_slot_name(env: Mapping[str, str]) -> str:
    """Return a stable runner slot identifier without ephemeral JIT suffixes (#5010)."""
    raw = env.get("FORGE_SLOT_NAME", "").strip() or env.get("RUNNER_NAME", "").strip()
    stable = _JIT_SUFFIX_RE.sub("", raw)
    return re.sub(r"[^A-Za-z0-9._-]", "_", stable) or "local"


def scope_version(env: Mapping[str, str], workspace: Path) -> None:
    """Point ``SOLDR_CACHE_DIR`` at a per-soldr-version+runner-slot subroot (#4649)."""
    if not env.get("SOLDR_CACHE_DIR"):
        print("forge_env: no SOLDR_CACHE_DIR; unchanged")
        return
    version = json.loads((workspace / "package.json").read_text(encoding="utf-8"))[
        "version"
    ]
    root = Path(env["SOLDR_CACHE_DIR"])
    if root.name.startswith("soldr-v"):
        print(f"forge_env: already version-scoped at {root}")
        return
    # soldr#5010: key by the physical slot name (prefer FORGE_SLOT_NAME and
    # strip ephemeral `-jit-<hex>` suffixes) so concurrent slots stay isolated
    # while consecutive runs on the same slot reuse syslibs and cache keys.
    slot = _stable_slot_name(env)
    scoped = root / f"soldr-v{version}-{slot}"
    scoped.mkdir(parents=True, exist_ok=True)
    entries = [EnvEntry("SOLDR_CACHE_DIR", str(scoped))]
    # soldr#4850: the rustup home sits above the per-version subroot, so every
    # soldr version and runner slot on the node reuses one set of installed
    # toolchains (installs are serialized by the home lock). A caller's own
    # SOLDR_RUSTUP_HOME is left alone.
    if not env.get("SOLDR_RUSTUP_HOME"):
        entries.append(EnvEntry("SOLDR_RUSTUP_HOME", str(root / "rustup")))
    output = env.get("GITHUB_ENV")
    if output:
        _write_kv_file(Path(output), tuple(entries))
    print(f"forge_env: SOLDR_CACHE_DIR scoped to {scoped}")


def _resolve_cache_root(args: argparse.Namespace, env: Mapping[str, str]) -> Path:
    if args.soldr_cache_dir is not None:
        return args.soldr_cache_dir
    for key in ("FORGE_CACHE_ROOT", "SOLDR_CACHE_DIR"):
        raw = env.get(key, "").strip()
        if raw:
            return Path(raw)
    raise ValueError(
        "cache root unavailable: set FORGE_CACHE_ROOT or --soldr-cache-dir"
    )


def _resolve_runner_temp(
    args: argparse.Namespace, env: Mapping[str, str], *, allow_default: bool = False
) -> Path:
    if args.runner_temp is not None:
        return args.runner_temp
    raw = env.get("RUNNER_TEMP", "").strip()
    if raw:
        return Path(raw)
    if allow_default:
        return Path(tempfile.gettempdir()) / "forge-env-temp"
    raise ValueError("--runner-temp or RUNNER_TEMP is required")


def _run_attach(
    parser: argparse.ArgumentParser,
    args: argparse.Namespace,
    env: Mapping[str, str],
    workspace: Path,
) -> None:
    if not args.layer:
        parser.error("attach needs --layer")
    if args.layer == "dylint-trees":
        mode = env.get("FORGE_CACHE_MODE", "").strip()
        if mode and mode != "node":
            return
        attach_dylint(_resolve_runner_temp(args, env), workspace)
    else:
        attach_restored(
            workspace,
            _resolve_cache_root(args, env),
            args.layer,
            zccache_versions=expected_zccache_versions(env, workspace),
        )


def _run_stage(
    parser: argparse.ArgumentParser,
    args: argparse.Namespace,
    env: Mapping[str, str],
    workspace: Path,
) -> None:
    if args.cleanup:
        cleanup_stage(workspace)
        return
    if args.layer not in ACTIONS_CACHE_LAYERS:
        parser.error("stage needs --layer tier-2|dylint-driver (or --cleanup)")
    staged = stage_save(
        workspace,
        _resolve_cache_root(args, env),
        args.layer,
        zccache_versions=expected_zccache_versions(env, workspace),
    )
    github_output = env.get("GITHUB_OUTPUT", "").strip()
    if github_output:
        _write_kv_file(
            Path(github_output),
            (EnvEntry("staged", "true" if staged else "false"),),
        )


def _build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "action",
        choices=(
            "probe",
            "select",
            "attach",
            "stage",
            "cleanup-stage",
            "check-freshness",
            "scope-version",
            "release",
        ),
    )
    parser.add_argument("--target", default=DEFAULT_TARGET)
    parser.add_argument("--layer", choices=(*ACTIONS_CACHE_LAYERS, "dylint-trees"))
    parser.add_argument(
        "--cleanup",
        action="store_true",
        help="Remove the workspace staging directory (with `stage`)",
    )
    parser.add_argument("--soldr-cache-dir", type=Path)
    parser.add_argument("--runner-temp", type=Path)
    parser.add_argument("--workspace", type=Path)
    return parser


def _dispatch_lifecycle(
    args: argparse.Namespace, env: Mapping[str, str], workspace: Path
) -> bool:
    if args.action == "probe":
        probe(
            env,
            args.target,
            _resolve_runner_temp(args, env, allow_default=True),
            workspace,
        )
        return True
    if args.action == "select":
        select(env)
        return True
    if args.action == "check-freshness":
        check_freshness(env)
        return True
    if args.action == "scope-version":
        scope_version(env, workspace)
        return True
    if args.action == "release":
        job_status = env.get("FORGE_JOB_STATUS") or env.get(
            "FORGE_NODE_CACHE_JOB_STATUS", ""
        )
        release(
            _resolve_runner_temp(args, env),
            success=(job_status == "success"),
            env=_env.child_env(env),
        )
        return True
    return False


def main(argv: list[str]) -> int:
    parser = _build_parser()
    args = parser.parse_args(argv)
    env = _env.snapshot()
    # Default `--workspace` to `Path.cwd()` (not `GITHUB_WORKSPACE`): jobs like
    # `cook-size-gate.yml` check out soldr into a subdirectory and invoke
    # `scope-version` with `working-directory: soldr`.
    workspace = args.workspace or Path.cwd()
    if _dispatch_lifecycle(args, env, workspace):
        return 0
    if args.action == "cleanup-stage":
        cleanup_stage(workspace)
    elif args.action == "attach":
        _run_attach(parser, args, env, workspace)
    elif args.action == "stage":
        _run_stage(parser, args, env, workspace)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
