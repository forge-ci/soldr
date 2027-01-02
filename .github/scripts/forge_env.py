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
  forge_env.py probe [--target T] [--runner-temp DIR] [--workspace DIR] [--skip-dylint]
  forge_env.py select [--runner-temp DIR]
  forge_env.py attach --layer tier-2|dylint-driver|dylint-trees ...
  forge_env.py stage --layer tier-2|dylint-driver|dylint-trees ...
  forge_env.py cleanup-stage [--workspace DIR]
  forge_env.py check-freshness
  forge_env.py scope-version [--workspace DIR]
  forge_env.py release [--runner-temp DIR]
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import argparse
import errno
import hashlib
import json
import os
import re
import shutil
import stat
import sys
import tempfile
import time
import urllib.parse
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import NewType, NoReturn, cast
from uuid import uuid4

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "src"))
import soldr._env as _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position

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
from network_client import (  # noqa: E402  # pylint: disable=wrong-import-position
    HttpClient,
    HttpMethod,
    HttpRequest,
    NetworkFailure,
    RetryPolicy,
    lan_client,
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
DYLINT_LIBRARIES_TREE = "libraries"
DYLINT_TARGET_TREE = "target"
DYLINT_TREES = (DYLINT_LIBRARIES_TREE, DYLINT_TARGET_TREE)
# soldr#4442: workspace-relative staging root so @actions/cache hashes one
# identical path string on both Dell and GitHub-hosted runners.
ACTIONS_CACHE_STAGE_ROOT = ".soldr-actions-cache"

RUNNER_CACHE_DIRS: tuple[EnvKey, ...] = (
    EnvKey.SOLDR_CACHE_DIR,
    EnvKey.ZCCACHE_CACHE_DIR,
    EnvKey.CARGO_HOME,
    EnvKey.RUSTUP_HOME,
)

MountRoot = NewType("MountRoot", Path)
NodeSlotDir = NewType("NodeSlotDir", Path)
CacheDomainDir = NewType("CacheDomainDir", Path)
RunnerTempDir = NewType("RunnerTempDir", Path)
WorkspaceDir = NewType("WorkspaceDir", Path)


def _assert_never(value: NoReturn) -> NoReturn:
    raise AssertionError(f"unexpected value: {value!r}")


class Trust(Enum):
    TRUSTED = "trusted"
    INTERNAL = "internal"
    FORK = "fork"
    HOSTED = "hosted"


class CacheMode(Enum):
    NODE = "node"
    ACTIONS = "actions"
    NONE = "none"


class CookMode(Enum):
    ON = "on"
    OFF = "off"


class CacheLayer(Enum):
    TIER_2 = "tier-2"
    DYLINT_DRIVER = "dylint-driver"
    DYLINT_TREES = "dylint-trees"


class DylintPairState(Enum):
    """Completeness of a node slot's Dylint libraries/target pair (soldr#4661, #5798)."""

    COMPLETE = "complete"
    EMPTY = "empty"
    INCOMPLETE = "incomplete"


class ForgeAction(Enum):
    PROBE = "probe"
    SELECT = "select"
    HOST_BUDGET = "host-budget"
    ATTACH = "attach"
    STAGE = "stage"
    CLEANUP_STAGE = "cleanup-stage"
    CHECK_FRESHNESS = "check-freshness"
    SCOPE_VERSION = "scope-version"
    RELEASE = "release"


class LeaseOperation(Enum):
    STALE_LEASE_CLEANUP = "stale-lease-cleanup"
    LEASE_ACQUIRE = "lease-acquire"
    RELEASE_LEASE_CLEANUP = "release-lease-cleanup"


class LeaseCleanupStatus(Enum):
    REMOVED = "removed"
    ALREADY_ABSENT = "already-absent"
    FAILED = "failed"


class LeaseAttemptStatus(Enum):
    ACQUIRED = "acquired"
    BUSY = "busy"
    CLEANUP_FAILED = "cleanup-failed"


class SlotAcquisitionOutcome(Enum):
    ACQUIRED = "acquired"
    DISABLED = "disabled"
    NO_NODE_CACHE = "no-node-cache"
    TEMP_CACHE_ROOT = "temp-cache-root"
    SLOTS_BUSY = "slots-busy"
    SLOTS_CLEANUP_FAILED = "slots-cleanup-failed"
    SLOTS_MIXED_CONTENTION_AND_CLEANUP_FAILED = "slots-busy-and-lease-cleanup-failed"


class ReleaseStatus(Enum):
    NO_ACTIVE_SLOT = "no-active-slot"
    FINISHED = "finished"
    CLEANUP_FAILED = "cleanup-failed"


class JobStatus(Enum):
    SUCCESS = "success"
    OTHER = "other"


class GitHubEvent(Enum):
    PUSH = "push"
    PULL_REQUEST = "pull_request"
    PULL_REQUEST_TARGET = "pull_request_target"
    WORKFLOW_DISPATCH = "workflow_dispatch"
    MERGE_GROUP = "merge_group"
    SCHEDULE = "schedule"
    OTHER = "other"


# stringly: edge
def parse_github_event(raw: str) -> GitHubEvent:
    cleaned = raw.strip().lower()
    for member in GitHubEvent:
        if member is not GitHubEvent.OTHER and member.value == cleaned:
            return member
    return GitHubEvent.OTHER


# stringly: edge
def parse_job_status(raw: str) -> JobStatus:
    return JobStatus.SUCCESS if raw.strip().lower() == "success" else JobStatus.OTHER


# stringly: edge
def _lease_op_wire(operation: LeaseOperation) -> str:
    return operation.value


# stringly: edge
def _lease_cleanup_wire(status: LeaseCleanupStatus) -> str:
    return status.value


# stringly: edge
def _trust_wire(trust: Trust) -> str:
    return trust.value


# stringly: edge
def _cache_mode_wire(mode: CacheMode) -> str:
    return mode.value


# stringly: edge
def _cook_mode_wire(cook: CookMode) -> str:
    return cook.value


# stringly: edge
def _layer_wire(layer: CacheLayer) -> str:
    return layer.value


# stringly: edge
def _action_wire(action: ForgeAction) -> str:
    return action.value


def parse_trust(raw: str) -> Trust | None:
    cleaned = raw.strip().lower()
    for member in Trust:
        if _trust_wire(member) == cleaned:
            return member
    return None


def parse_cache_mode(raw: str) -> CacheMode | None:
    cleaned = raw.strip().lower()
    for member in CacheMode:
        if _cache_mode_wire(member) == cleaned:
            return member
    return None


def parse_cache_layer(raw: str | CacheLayer) -> CacheLayer:
    if isinstance(raw, CacheLayer):
        return raw
    for member in CacheLayer:
        if _layer_wire(member) == raw:
            return member
    raise ValueError(f"unknown cache layer: {raw!r}")


def parse_action(raw: str) -> ForgeAction:
    for member in ForgeAction:
        if _action_wire(member) == raw:
            return member
    raise ValueError(f"unknown forge_env action: {raw!r}")


@dataclass(frozen=True)
class StageMapping:
    stage_rel: str
    cache_rel: str


ACTIONS_CACHE_LAYERS: dict[CacheLayer, tuple[StageMapping, ...]] = {
    CacheLayer.TIER_2: (
        StageMapping("zccache-daemon-state", "cache/zccache/daemon-state"),
    ),
    CacheLayer.DYLINT_DRIVER: (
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
    detail: str

    @property
    def reason(self) -> str:
        return self.detail

    def env_entries(self) -> tuple[EnvEntry, ...]:
        entries: list[EnvEntry] = [
            EnvEntry("FORGE_ENV_VERSION", self.version),
            EnvEntry(EnvKey.FORGE_CI.value, "1" if self.forge_ci else "0"),
            EnvEntry("FORGE_LEASED", "1" if self.leased else "0"),
            EnvEntry("FORGE_TRUST", _trust_wire(self.trust)),
            EnvEntry("FORGE_CACHE_MODE", _cache_mode_wire(self.cache_mode)),
            EnvEntry("FORGE_CACHE_ROOT", self.cache_root),
            EnvEntry("FORGE_CACHE_WARM", "1" if self.cache_warm else "0"),
            EnvEntry("FORGE_COOK", _cook_mode_wire(self.cook)),
            EnvEntry("FORGE_SEED_ZCCACHE", "1" if self.seed_zccache else "0"),
            EnvEntry("FORGE_SEED_DYLINT", "1" if self.seed_dylint else "0"),
            EnvEntry("FORGE_SEED_FROM_ACTIONS", "1" if self.seed_from_actions else "0"),
            EnvEntry("FORGE_SAVE_TO_ACTIONS", "1" if self.save_to_actions else "0"),
            EnvEntry("FORGE_REASON", self.reason),
        ]
        if self.cache_root:
            root = Path(self.cache_root)
            entries.append(EnvEntry(EnvKey.SOLDR_CACHE_DIR.value, str(root)))
            entries.append(
                EnvEntry(
                    EnvKey.ZCCACHE_CACHE_DIR.value, str(root / "cache" / "zccache")
                )
            )
        return tuple(entries)

    def output_entries(self) -> tuple[EnvEntry, ...]:
        output_set = set(CONTRACT_OUTPUT_KEYS)
        return tuple(entry for entry in self.env_entries() if entry.key in output_set)


@dataclass(frozen=True)
class LeaseCleanupResult:
    """Typed outcome of attempting to remove a slot ``.lease`` directory."""

    status: LeaseCleanupStatus
    operation: LeaseOperation
    slot: NodeSlotDir
    lease_path: Path
    error_type: str | None = None
    errno_code: int | None = None
    error_message: str | None = None
    remediation: str | None = None


@dataclass(frozen=True)
class LeaseAttempt:
    """Typed result of attempting to acquire one persistent node cache slot."""

    status: LeaseAttemptStatus
    slot: NodeSlotDir
    operation: LeaseOperation
    owner: str | None = None
    age_seconds: float | None = None
    cleanup: LeaseCleanupResult | None = None
    error_type: str | None = None
    errno_code: int | None = None
    error_message: str | None = None
    remediation: str | None = None


@dataclass(frozen=True)
class SlotAcquisition:
    slot: NodeSlotDir | None
    detail: str
    warm: bool = False
    outcome: SlotAcquisitionOutcome = SlotAcquisitionOutcome.ACQUIRED
    attempts: tuple[LeaseAttempt, ...] = ()

    @property
    def reason(self) -> str:
        return self.detail


@dataclass(frozen=True)
class ReleaseResult:
    """Typed outcome of ``forge_env.py release``."""

    status: ReleaseStatus
    slot: NodeSlotDir | None
    cache_root: str | None
    lease_cleanup: LeaseCleanupResult | None


class FreshnessMode(Enum):
    """Structured JSON log schema tag for freshness checks."""

    FRESHNESS_CHECK = "freshness-check"


# stringly: edge
def _freshness_mode_wire(mode: FreshnessMode) -> str:
    return mode.value


@dataclass(frozen=True)
class FreshnessRecord:
    mode: FreshnessMode
    host: str | None
    layer: CacheLayer
    key: str
    actions_cache_present: bool


class ForgeEnvKey(Enum):
    """Forge/runner environment variables owned by workflow scripts (not in Rust env_keys.rs)."""

    FORGE_CACHE_DISABLE = "FORGE_CACHE_DISABLE"
    FORGE_CACHE_MODE = "FORGE_CACHE_MODE"
    FORGE_CACHE_ROOT = "FORGE_CACHE_ROOT"
    FORGE_ENV_VERSION = "FORGE_ENV_VERSION"
    FORGE_FALLBACK_CACHE = "FORGE_FALLBACK_CACHE"
    FORGE_JOB_STATUS = "FORGE_JOB_STATUS"
    FORGE_LEASE_ID = "FORGE_LEASE_ID"
    FORGE_NODE_CACHE_JOB_STATUS = "FORGE_NODE_CACHE_JOB_STATUS"
    FORGE_NODE_CACHE_PR_SCRATCH = "FORGE_NODE_CACHE_PR_SCRATCH"
    FORGE_NODE_CACHE_TRUST_FALLBACK = "FORGE_NODE_CACHE_TRUST_FALLBACK"
    FORGE_REPO_CACHE = "FORGE_REPO_CACHE"
    FORGE_REPO_CACHE_SKIPPED = "FORGE_REPO_CACHE_SKIPPED"
    FORGE_SLOT_NAME = "FORGE_SLOT_NAME"
    FORGE_TRUST = "FORGE_TRUST"
    GITHUB_JOB = "GITHUB_JOB"
    OBS_RUNNER_STATE = "OBS_RUNNER_STATE"
    RUNNER_ENVIRONMENT = "RUNNER_ENVIRONMENT"
    RUNNER_LABELS = "RUNNER_LABELS"
    RUNNER_NAME = "RUNNER_NAME"


# stringly: edge
def _env_key(
    env: Mapping[str, str], key: EnvKey | ForgeEnvKey, default: str = ""
) -> str:
    return env.get(key.value, default)


# stringly: edge
def _env_key_opt(env: Mapping[str, str], key: EnvKey | ForgeEnvKey) -> str | None:
    return env.get(key.value)


def _json_get(value: object, key: str) -> object:
    if not isinstance(value, dict):
        return None
    return cast(dict[str, object], value).get(key)


def _parse_labels(raw: str) -> tuple[str, ...]:
    text = raw.strip()
    if not text:
        return ()
    if text.startswith("["):
        try:
            parsed: object = json.loads(text)
            if isinstance(parsed, list):
                items = cast(list[object], parsed)
                return tuple(
                    item.strip()
                    for item in items
                    if isinstance(item, str) and item.strip()
                )
        except ValueError:
            pass
    return tuple(token for token in re.split(r"[\s,]+", text) if token)


def _fork_from_event_payload(env: Mapping[str, str]) -> bool:
    event_path = _env_key(env, EnvKey.GITHUB_EVENT_PATH).strip()
    if not event_path:
        return False
    try:
        payload: object = json.loads(Path(event_path).read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return True
    pr = _json_get(payload, "pull_request")
    head = _json_get(pr, "head")
    head_repo = _json_get(head, "repo")
    head_full = _json_get(head_repo, "full_name")
    if not isinstance(head_full, str) or not head_full.strip():
        return True
    repo = _json_get(payload, "repository")
    base_full = _env_key(env, EnvKey.GITHUB_REPOSITORY).strip() or (
        _json_get(repo, "full_name") or ""
    )
    if not isinstance(base_full, str) or not base_full.strip():
        return True
    return head_full.strip().casefold() != base_full.strip().casefold()


# stringly: edge
def _is_fork_pr(env: Mapping[str, str]) -> bool:
    if parse_trust(_env_key(env, EnvKey.FORGE_NODE_CACHE_TRUST)) is Trust.FORK:
        return True
    if _env_key(env, EnvKey.FORGE_PR_IS_FORK).strip() == "1":
        return True
    event_name = _env_key(env, EnvKey.GITHUB_EVENT_NAME).strip()
    if event_name == "pull_request_target":
        return True
    return event_name == "pull_request" and _fork_from_event_payload(env)


# stringly: edge
def _is_forge_ci(env: Mapping[str, str]) -> bool:
    if _env_key(env, ForgeEnvKey.RUNNER_ENVIRONMENT).strip().lower() == "github-hosted":
        return False
    for key, value in env.items():
        if key.startswith("FORGE_NODE_CACHE") and value.strip():
            return True
    for env_key in (
        ForgeEnvKey.FORGE_REPO_CACHE,
        ForgeEnvKey.FORGE_REPO_CACHE_SKIPPED,
        ForgeEnvKey.FORGE_FALLBACK_CACHE,
        EnvKey.FORGE_CARGO_MIRROR_CONFIG,
        ForgeEnvKey.FORGE_LEASE_ID,
        ForgeEnvKey.OBS_RUNNER_STATE,
    ):
        if _env_key(env, env_key).strip():
            return True
    if _env_key(env, ForgeEnvKey.RUNNER_NAME).strip().lower().startswith("dell-"):
        return True
    labels = {
        label.lower()
        for label in _parse_labels(_env_key(env, ForgeEnvKey.RUNNER_LABELS))
    }
    return any(
        label in {"forge-pool", "forge-quick"} or label.startswith(("lease:", "lease-"))
        for label in labels
    )


# stringly: edge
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


# stringly: edge
def _resolve_trust(env: Mapping[str, str], *, forge_ci: bool, is_fork: bool) -> Trust:
    if is_fork:
        return Trust.FORK
    if not forge_ci:
        return Trust.HOSTED
    parsed = parse_trust(_env_key(env, EnvKey.FORGE_NODE_CACHE_TRUST))
    if parsed in (Trust.TRUSTED, Trust.INTERNAL, Trust.FORK):
        return parsed
    if _env_key(env, EnvKey.FORGE_NODE_CACHE) == "1":
        return (
            Trust.INTERNAL
            if _env_key(env, EnvKey.GITHUB_EVENT_NAME) == "pull_request"
            else Trust.TRUSTED
        )
    return Trust.INTERNAL


# stringly: edge
def enabled(env: Mapping[str, str]) -> bool:
    return _env_key(env, EnvKey.FORGE_NODE_CACHE) == "1" and bool(
        _env_key(env, EnvKey.SOLDR_CACHE_DIR)
    )


def zccache_mount_only(env: Mapping[str, str], trust: Trust) -> bool:
    """soldr#4618: a PR job's writable zccache clone backs the domain alone.

    Requires an explicit ``FORGE_NODE_CACHE_TRUST`` of ``trusted`` or
    ``internal`` so an unset or unknown trust class never fails open.
    """
    raw_trust = parse_trust(_env_key(env, EnvKey.FORGE_NODE_CACHE_TRUST))
    if raw_trust not in (Trust.TRUSTED, Trust.INTERNAL) or trust not in (
        Trust.TRUSTED,
        Trust.INTERNAL,
    ):
        return False
    mount = _env_key(env, EnvKey.ZCCACHE_CACHE_DIR)
    if not mount:
        return False
    path = MountRoot(Path(mount))
    return path.is_dir() and os.access(path, os.W_OK | os.X_OK)


_CREDENTIAL_REDACT_RE = re.compile(
    r"(?i)\b(bearer|basic|token)\s+[A-Za-z0-9._~+/=-]+"
    r"|\b(?:ghp|ghs|gho|ghu|github_pat)_[A-Za-z0-9_]+"
    r"|(https?://)[^/\s@]+@"
)


def _sanitize_error_text(raw: str) -> str:
    cleaned = " ".join(raw.replace("\r", " ").replace("\n", " ").split())
    return _CREDENTIAL_REDACT_RE.sub(
        lambda m: f"{m.group(2)}<redacted>@" if m.group(2) else "<redacted>",
        cleaned,
    )


def _format_os_error(
    error_type: str | None,
    errno_code: int | None,
    error_message: str | None,
) -> str:
    label = error_type or "OSError"
    if errno_code is not None:
        sym = errno.errorcode.get(errno_code)
        code_str = f"errno={errno_code}/{sym}" if sym else f"errno={errno_code}"
        label = f"{label} ({code_str})"
    if error_message:
        return f"{label}: {error_message}"
    return label


def _read_lease_owner(lease: Path) -> str | None:
    try:
        owner = (lease / "owner").read_text(encoding="utf-8").strip()
    except OSError:
        return None
    return _sanitize_error_text(owner) if owner else None


def _lease_restore_remediation(
    slot: NodeSlotDir,
    lease: Path,
    exc: OSError,
    *,
    owner: str | None = None,
) -> str:
    owner_hint = f" (recorded owner: {owner})" if owner else ""
    fs_hint = (
        "Remount the runner cache volume read-write or drain this host, "
        if exc.errno == errno.EROFS
        else "Fix ownership/permissions on the slot directory on the runner host, "
    )
    return (
        f"Verify no active job owns slot {slot.name}{owner_hint} "
        f"(check '{lease / 'owner'}'). {fs_hint}"
        f"then remove '{lease}' safely before returning {slot} to service."
    )


def _remove_lease_dir(
    slot: NodeSlotDir,
    *,
    operation: LeaseOperation,
    ops: FileOps,
) -> LeaseCleanupResult:
    """Remove ``slot / .lease`` cleanly, distinguishing absent from OS error."""
    lease = slot / LEASE
    try:
        if lease.is_symlink() or lease.is_file():
            lease.unlink()
        else:
            ops.rmtree(lease)
    except FileNotFoundError:
        return LeaseCleanupResult(
            status=LeaseCleanupStatus.ALREADY_ABSENT,
            operation=operation,
            slot=slot,
            lease_path=lease,
        )
    except OSError as exc:
        owner = _read_lease_owner(lease)
        return LeaseCleanupResult(
            status=LeaseCleanupStatus.FAILED,
            operation=operation,
            slot=slot,
            lease_path=lease,
            error_type=type(exc).__name__,
            errno_code=exc.errno,
            error_message=_sanitize_error_text(str(exc)),
            remediation=_lease_restore_remediation(slot, lease, exc, owner=owner),
        )
    return LeaseCleanupResult(
        status=LeaseCleanupStatus.REMOVED,
        operation=operation,
        slot=slot,
        lease_path=lease,
    )


def _lease_acquire_failure(
    slot: NodeSlotDir,
    lease: Path,
    exc: OSError,
) -> LeaseAttempt:
    owner = _read_lease_owner(lease)
    return LeaseAttempt(
        status=LeaseAttemptStatus.CLEANUP_FAILED,
        slot=slot,
        operation=LeaseOperation.LEASE_ACQUIRE,
        owner=owner,
        error_type=type(exc).__name__,
        errno_code=exc.errno,
        error_message=_sanitize_error_text(str(exc)),
        remediation=_lease_restore_remediation(slot, lease, exc, owner=owner),
    )


def _retry_absent_lease(slot: NodeSlotDir, lease: Path) -> LeaseAttempt | None:
    """Retry acquiring ``lease`` once after it vanished concurrently."""
    try:
        lease.mkdir()
    except FileExistsError:
        return LeaseAttempt(
            status=LeaseAttemptStatus.BUSY,
            slot=slot,
            operation=LeaseOperation.LEASE_ACQUIRE,
            owner=_read_lease_owner(lease),
        )
    except OSError as exc:
        return _lease_acquire_failure(slot, lease, exc)
    return None


def _handle_existing_lease(
    slot: NodeSlotDir, lease: Path, now: float, ops: FileOps
) -> LeaseAttempt | None:
    """Resolve an existing ``.lease``; return ``None`` iff the slot was claimed."""
    try:
        age = now - lease.stat().st_mtime
    except FileNotFoundError:
        return _retry_absent_lease(slot, lease)
    except OSError as exc:
        return _lease_acquire_failure(slot, lease, exc)
    if age < STALE_SECS:
        return LeaseAttempt(
            status=LeaseAttemptStatus.BUSY,
            slot=slot,
            operation=LeaseOperation.LEASE_ACQUIRE,
            owner=_read_lease_owner(lease),
            age_seconds=age,
        )
    cleanup = _remove_lease_dir(
        slot,
        operation=LeaseOperation.STALE_LEASE_CLEANUP,
        ops=ops,
    )
    if cleanup.status is LeaseCleanupStatus.FAILED:
        return LeaseAttempt(
            status=LeaseAttemptStatus.CLEANUP_FAILED,
            slot=slot,
            operation=LeaseOperation.STALE_LEASE_CLEANUP,
            owner=_read_lease_owner(lease),
            age_seconds=age,
            cleanup=cleanup,
            error_type=cleanup.error_type,
            errno_code=cleanup.errno_code,
            error_message=cleanup.error_message,
            remediation=cleanup.remediation,
        )
    try:
        lease.mkdir()
    except FileExistsError:
        return LeaseAttempt(
            status=LeaseAttemptStatus.BUSY,
            slot=slot,
            operation=LeaseOperation.LEASE_ACQUIRE,
            owner=_read_lease_owner(lease),
            cleanup=cleanup,
        )
    except OSError as exc:
        return _lease_acquire_failure(slot, lease, exc)
    return None


def _try_lease(slot: NodeSlotDir, owner: str, now: float, ops: FileOps) -> LeaseAttempt:
    lease = slot / LEASE
    try:
        slot.mkdir(parents=True, exist_ok=True)
    except OSError as exc:
        return _lease_acquire_failure(slot, lease, exc)
    try:
        lease.mkdir()
    except FileExistsError:
        blocked = _handle_existing_lease(slot, lease, now, ops)
        if blocked is not None:
            return blocked
    except OSError as exc:
        return _lease_acquire_failure(slot, lease, exc)
    try:
        (lease / "owner").write_text(owner + "\n", encoding="utf-8")
    except OSError as exc:
        return _lease_acquire_failure(slot, lease, exc)
    return LeaseAttempt(
        status=LeaseAttemptStatus.ACQUIRED,
        slot=slot,
        operation=LeaseOperation.LEASE_ACQUIRE,
        owner=owner,
    )


def _append_step_summary(env: Mapping[str, str] | None, lines: Sequence[str]) -> None:
    if not env:
        return
    summary_raw = _env_key(env, EnvKey.GITHUB_STEP_SUMMARY).strip()
    if not summary_raw:
        return
    summary_path = Path(summary_raw)
    try:
        summary_path.parent.mkdir(parents=True, exist_ok=True)
        with summary_path.open("a", encoding="utf-8") as handle:
            handle.write("\n".join(lines) + "\n")
    except OSError as exc:
        print(
            f"::warning title=forge-env::could not write GITHUB_STEP_SUMMARY: "
            f"{_sanitize_error_text(str(exc))}"
        )


def _emit_lease_attempt_failure(attempt: LeaseAttempt) -> None:
    op = _lease_op_wire(attempt.operation)
    err = _format_os_error(
        attempt.error_type, attempt.errno_code, attempt.error_message
    )
    remediation = attempt.remediation or ""
    print(
        f"::warning title=forge-env::{op} failed for slot {attempt.slot} "
        f"({attempt.slot / LEASE}): {err}. Remediation: {remediation}"
    )


def _emit_slot_acquisition_summary(
    root: Path,
    outcome: SlotAcquisitionOutcome,
    busy_attempts: Sequence[LeaseAttempt],
    failed_attempts: Sequence[LeaseAttempt],
    env: Mapping[str, str],
) -> None:
    if not failed_attempts:
        return
    lines = [
        "### Forge Node Cache Slot Diagnostics",
        "",
        f"- **Cache root**: `{root}`",
        f"- **Outcome**: `{outcome.value}`",
        f"- **Active busy slots**: {len(busy_attempts)}",
        f"- **Stranded / cleanup-failed slots**: {len(failed_attempts)}",
        "",
        "| Slot | Operation | Error | Safe Restoration |",
        "| --- | --- | --- | --- |",
    ]
    for item in failed_attempts:
        op = _lease_op_wire(item.operation)
        err = _format_os_error(item.error_type, item.errno_code, item.error_message)
        rem = item.remediation or ""
        lines.append(f"| `{item.slot}` | `{op}` | {err} | {rem} |")
    lines.append("")
    _append_step_summary(env, lines)


def _emit_release_cleanup_failure(
    cleanup: LeaseCleanupResult,
    environment: Mapping[str, str] | None,
    *,
    cache_root: str,
) -> None:
    op = _lease_op_wire(cleanup.operation)
    err = _format_os_error(
        cleanup.error_type, cleanup.errno_code, cleanup.error_message
    )
    remediation = cleanup.remediation or ""
    print(
        f"::warning title=forge-env::{op} failed for slot {cleanup.slot} "
        f"(root={cache_root}, lease={cleanup.lease_path}): {err}. "
        f"Slot lease remains stranded and unusable. Remediation: {remediation}"
    )
    _append_step_summary(
        environment,
        [
            "### Forge Node Cache Lease Cleanup Failed",
            "",
            f"- **Operation**: `{op}`",
            f"- **Slot**: `{cleanup.slot}`",
            f"- **Lease path**: `{cleanup.lease_path}`",
            f"- **Cache root**: `{cache_root}`",
            f"- **Status**: `{_lease_cleanup_wire(cleanup.status)}` (not finished)",
            f"- **Error**: {err}",
            f"- **Safe restoration**: {remediation}",
            "",
        ],
    )


def _link(link: Path, dest: Path, ops: FileOps) -> None:
    dest.mkdir(parents=True, exist_ok=True)
    if link.is_symlink() or link.is_file():
        link.unlink()
    elif link.exists():
        ops.rmtree(link)
    link.parent.mkdir(parents=True, exist_ok=True)
    link.symlink_to(dest, target_is_directory=True)


# stringly: edge
def _is_windows_os() -> bool:
    return os.name == "nt"


# stringly: edge
def _is_staging_dir(name: str) -> bool:
    return name == "staging"


# stringly: edge
def _is_cache_disabled(env: Mapping[str, str]) -> bool:
    return env.get("FORGE_CACHE_DISABLE", "").strip() == "1"


# stringly: edge
def _is_main_ref(ref: str) -> bool:
    return ref == "refs/heads/main"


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
    if _is_windows_os() and remove is os.unlink and not entry.is_symlink():
        entry.chmod(entry.stat().st_mode | stat.S_IWUSR)
    remove(path)


def _onerror_cleanup(
    remove: Callable[[str], object],
    entry: str,
    exc_info: object,
) -> None:
    if isinstance(exc_info, tuple):
        items = cast(tuple[object, ...], exc_info)
        if len(items) >= 2 and isinstance(items[1], BaseException):
            _retry_read_only_cleanup(remove, entry, items[1])
            return
    if isinstance(exc_info, BaseException):
        _retry_read_only_cleanup(remove, entry, exc_info)


def _discard_tree(path: Path, ops: FileOps) -> None:
    try:
        if path.is_symlink():
            path.unlink()
        else:
            # onerror works across Python 3.10+ (including runner system Python).
            ops.rmtree(path, onerror=_onerror_cleanup)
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
            dirs[:] = [name for name in dirs if not _is_staging_dir(name)]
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


def _dylint_slot_pair_state(slot: NodeSlotDir) -> DylintPairState:
    """Classify the slot's Dylint libraries/target pair (soldr#4661, soldr#5798).

    ``COMPLETE`` when ``dylint-trees/target`` is populated AND lint libraries
    are populated either in ``dylint-trees/libraries`` (``soldr ci-test``) or
    in the slot's shared library store ``host-ci/dylint/libraries``
    (``soldr lint`` / ``dylint_library_store``, soldr#4030).
    ``EMPTY`` when neither ``dylint-trees/libraries`` nor ``dylint-trees/target``
    holds any files (Dylint did not run in this job).
    ``INCOMPLETE`` when only half of the pair is populated (soldr#4661).
    """
    trees_root = slot / "dylint-trees"
    target_ok = _dir_is_populated(trees_root / DYLINT_TARGET_TREE)
    libs_in_trees = _dir_is_populated(trees_root / DYLINT_LIBRARIES_TREE)
    libs_in_store = _dir_is_populated(slot / "host-ci" / "dylint" / "libraries")
    if target_ok and (libs_in_trees or libs_in_store):
        return DylintPairState.COMPLETE
    if not target_ok and not libs_in_trees:
        return DylintPairState.EMPTY
    return DylintPairState.INCOMPLETE


def _dylint_inventory(slot: NodeSlotDir) -> str:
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


def _dylint_cache_hit(slot: NodeSlotDir) -> bool:
    if _dylint_slot_pair_state(slot) is not DylintPairState.COMPLETE:
        return False
    try:
        return (slot / WARM).read_text(encoding="utf-8") == _dylint_inventory(slot)
    except (OSError, UnicodeError):
        return False


def _replace_dylint_tree(source: Path | None, dest: Path, ops: FileOps) -> None:
    dest.parent.mkdir(parents=True, exist_ok=True)
    suffix = uuid4().hex
    incoming = dest.with_name(f".{dest.name}-{suffix}.incoming")
    previous = dest.with_name(f".{dest.name}-{suffix}.previous")
    keep_previous = False
    try:
        if source is None:
            incoming.mkdir()
        else:
            ops.copytree(source, incoming, symlinks=True)
        if dest.is_symlink() or dest.exists():
            ops.rename(dest, previous)
            keep_previous = True
        try:
            ops.rename(incoming, dest)
        except (Exception, KeyboardInterrupt):
            if keep_previous:
                ops.rename(previous, dest)
                keep_previous = False
            raise
        keep_previous = False
    finally:
        _discard_tree(incoming, ops)
        if keep_previous:
            print(f"::warning::forge_env: previous Dylint tree retained at {previous}")
        else:
            _discard_tree(previous, ops)


def attach_dylint(
    runner_temp: Path,
    workspace: Path,
    *,
    reuse: bool = False,
    file_ops: FileOps | None = None,
) -> bool:
    return _attach_dylint_typed(
        RunnerTempDir(runner_temp),
        WorkspaceDir(workspace),
        reuse=reuse,
        ops=_file_ops(file_ops),
    )


def _attach_dylint_typed(
    runner_temp: RunnerTempDir,
    workspace: WorkspaceDir,
    *,
    ops: FileOps,
    reuse: bool = False,
) -> bool:
    try:
        state = runner_temp / STATE_FILE
        if not state.is_file():
            return False
        slot = NodeSlotDir(Path(state.read_text(encoding="utf-8").strip()))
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
                _replace_dylint_tree(restored, dest, ops)
                _link(path, dest, ops)
        else:
            for tree in DYLINT_TREES:
                path = restored_root / tree
                dest = slot / "dylint-trees" / tree
                _link(path, dest, ops)
        (runner_temp / DYLINT_ATTACHED).touch()
        return True
    except KeyboardInterrupt:
        raise
    # Cache population is optional, including on unexpected failures.
    # pylint: disable-next=broad-exception-caught
    except Exception as exc:
        print(f"::warning::forge_env: could not attach Dylint trees: {exc}")
        return False


def _reuse_dylint(
    slot: NodeSlotDir,
    runner_temp: RunnerTempDir,
    workspace: WorkspaceDir,
    ops: FileOps,
) -> bool:
    warm = _dylint_cache_hit(slot)
    if warm and _attach_dylint_typed(runner_temp, workspace, reuse=True, ops=ops):
        return True
    # Only drop .warm when the inventory check failed or attach failed; intact
    # trees remain sealed across cancelled/timed-out jobs (soldr#4741).
    (slot / WARM).unlink(missing_ok=True)
    for tree in DYLINT_TREES:
        path = workspace / "target" / "dylint" / tree
        if path.is_symlink():
            path.unlink()
    return False


def _acquire_leased_slot(
    root: Path, env: Mapping[str, str], ops: FileOps
) -> SlotAcquisition:
    """Acquire one of ``SLOTS`` leased cache directories under ``root``."""
    owner = (
        f"{_env_key(env, EnvKey.GITHUB_RUN_ID, '?')}/"
        f"{_env_key(env, ForgeEnvKey.GITHUB_JOB, '?')}"
    )
    now = time.time()
    recorded: list[LeaseAttempt] = []
    slot: NodeSlotDir | None = None
    for i in range(SLOTS):
        candidate = NodeSlotDir(root / f"slot-{i}")
        attempt = _try_lease(candidate, owner, now, ops)
        recorded.append(attempt)
        if attempt.status is LeaseAttemptStatus.ACQUIRED:
            slot = candidate
            break
    attempts = tuple(recorded)
    failed_attempts = tuple(
        item for item in attempts if item.status is LeaseAttemptStatus.CLEANUP_FAILED
    )
    busy_attempts = tuple(
        item for item in attempts if item.status is LeaseAttemptStatus.BUSY
    )
    for failed in failed_attempts:
        _emit_lease_attempt_failure(failed)
    if slot is not None:
        if failed_attempts:
            _emit_slot_acquisition_summary(
                root,
                SlotAcquisitionOutcome.ACQUIRED,
                busy_attempts,
                failed_attempts,
                env,
            )
        print(f"forge_env: leased {slot}")
        return SlotAcquisition(
            slot=slot,
            detail="node-leased-slot",
            outcome=SlotAcquisitionOutcome.ACQUIRED,
            attempts=attempts,
        )
    if failed_attempts and busy_attempts:
        outcome = SlotAcquisitionOutcome.SLOTS_MIXED_CONTENTION_AND_CLEANUP_FAILED
        print(
            f"::warning title=forge-env::no slot acquired under {root}: "
            f"{len(busy_attempts)} actively busy, {len(failed_attempts)} "
            f"stranded by lease cleanup failure -- falling back to actions/cache"
        )
        _emit_slot_acquisition_summary(
            root, outcome, busy_attempts, failed_attempts, env
        )
        return SlotAcquisition(
            None,
            "slots-busy-and-lease-cleanup-failed",
            outcome=outcome,
            attempts=attempts,
        )
    if failed_attempts:
        outcome = SlotAcquisitionOutcome.SLOTS_CLEANUP_FAILED
        print(
            f"::warning title=forge-env::no slot acquired under {root}: "
            f"all {len(failed_attempts)} slot(s) stranded by lease cleanup "
            f"failure (not active contention) -- falling back to actions/cache"
        )
        _emit_slot_acquisition_summary(
            root, outcome, busy_attempts, failed_attempts, env
        )
        return SlotAcquisition(
            None,
            "slots-lease-cleanup-failed",
            outcome=outcome,
            attempts=attempts,
        )
    print(f"forge_env: all {SLOTS} slots under {root} busy -- using actions/cache")
    return SlotAcquisition(
        None,
        "slots-busy",
        outcome=SlotAcquisitionOutcome.SLOTS_BUSY,
        attempts=attempts,
    )


def _acquire_node_slot(
    env: Mapping[str, str],
    target: str,
    runner_temp: RunnerTempDir,
    workspace: WorkspaceDir,
    *,
    trust: Trust,
    mountinfo_path: Path = Path("/proc/self/mountinfo"),
    skip_dylint: bool = False,
    file_ops: FileOps | None = None,
) -> SlotAcquisition:
    ops = _file_ops(file_ops)
    cache_enabled = enabled(env)
    full_runner_slot = cache_enabled and all(
        _env_key(env, key) for key in RUNNER_CACHE_DIRS
    )
    pr_clone_slot = (not full_runner_slot) and zccache_mount_only(env, trust)
    runner_slot = full_runner_slot or pr_clone_slot
    if not (cache_enabled or runner_slot):
        return SlotAcquisition(
            None,
            "no-node-cache",
            outcome=SlotAcquisitionOutcome.NO_NODE_CACHE,
        )
    mount_raw = _env_key(
        env, EnvKey.ZCCACHE_CACHE_DIR if runner_slot else EnvKey.SOLDR_CACHE_DIR
    )
    mount = MountRoot(Path(mount_raw))
    shared = SharedLowerRoot(mount.resolve(), target)
    root = shared.base
    if root.is_relative_to(runner_temp.resolve()):
        print(f"forge_env: ignoring temporary cache root {root}")
        return SlotAcquisition(
            None,
            "temp-cache-root",
            outcome=SlotAcquisitionOutcome.TEMP_CACHE_ROOT,
        )
    attempts: tuple[LeaseAttempt, ...] = ()
    if runner_slot:
        # soldr#5145: slots that share one writable directory share one
        # root-owner.lock that another slot's broker cannot adopt, so such a
        # mount is scoped by the stable physical slot name. soldr#5191: a
        # repo-cache mount is this slot's own overlay over the shared EROFS
        # lower, which serves soldr-host-ci/<target>/host-ci with no slot in
        # it; scoping there missed the lower and rebuilt 8-11 GiB in RAM.
        sharing = mount_sharing(mount.resolve(), read_mountinfo(mountinfo_path))
        slot = NodeSlotDir(
            runner_slot_root(shared, sharing, _stable_slot_name(env)).base
        )
        print(f"forge_env: runner slot cache mount is {sharing.value}")
        reason = "node-pr-zccache-clone" if pr_clone_slot else "node-runner-slot"
        print(f"forge_env: using runner slot {slot}")
    else:
        leased = _acquire_leased_slot(root, env, ops)
        if leased.slot is None:
            return leased
        slot = leased.slot
        reason = leased.reason
        attempts = leased.attempts
    runner_temp.mkdir(parents=True, exist_ok=True)
    (runner_temp / DYLINT_ATTACHED).unlink(missing_ok=True)
    (runner_temp / STATE_FILE).write_text(str(slot), encoding="utf-8")
    # soldr#5798: when this job skips Dylint entirely (e.g. skip_attested_lint=true),
    # inspect slot warmth read-only without attaching symlinks or touching .warm.
    warm = (
        _dylint_cache_hit(slot)
        if skip_dylint
        else _reuse_dylint(slot, runner_temp, workspace, ops)
    )
    return SlotAcquisition(
        slot=slot,
        detail=reason,
        warm=warm,
        outcome=SlotAcquisitionOutcome.ACQUIRED,
        attempts=attempts,
    )


class WorkspaceTier(Enum):
    """Backing of the job's ``_work`` tree, as gh-runner's placer exports it."""

    RAM = "ram"
    DISK = "disk"


def _workspace_tier(env: Mapping[str, str]) -> WorkspaceTier | None:
    """gh-runner#1682: absent or unknown is ``None``, leaving the guess in place."""
    wire = _env_key(env, EnvKey.FORGE_WORKSPACE_TIER).strip()
    return next((tier for tier in WorkspaceTier if tier.value == wire), None)


def _workspace_candidates(env: Mapping[str, str]) -> list[Path]:
    """Fallback candidates on the ``_work`` volume, which the tier describes."""
    candidates: list[Path] = []
    if runner_workspace := _env_key(env, EnvKey.RUNNER_WORKSPACE):
        candidates.append(Path(runner_workspace))
    if workspace := _env_key(env, EnvKey.GITHUB_WORKSPACE):
        candidates.append(Path(workspace).parent)
    return candidates


def _fallback_candidates(env: Mapping[str, str], trust: Trust) -> list[Path]:
    candidates: list[Path] = []
    if trust is Trust.INTERNAL:
        pr_scratch = env.get("FORGE_NODE_CACHE_PR_SCRATCH", "").strip()
        if pr_scratch:
            scratch_path = Path(pr_scratch)
            if scratch_path.is_dir() and os.access(scratch_path, os.W_OK | os.X_OK):
                candidates.append(scratch_path)
    candidates.extend(_workspace_candidates(env))
    return list(dict.fromkeys(candidates))


def _fallback_domain(
    env: Mapping[str, str],
    target: str,
    runner_temp: RunnerTempDir,
    *,
    trust: Trust,
    mountinfo_path: Path = Path("/proc/self/mountinfo"),
    forge_ci: bool = False,
) -> CacheDomainDir:
    mounts = read_mountinfo(mountinfo_path)
    tier = _workspace_tier(env)
    workspace_bases = _workspace_candidates(env)
    for base in _fallback_candidates(env, trust):
        domain = CacheDomainDir(base.resolve() / ".soldr-host-ci" / target)
        kind = classify_path(domain, mounts) if mounts else None
        fstype = kind.value if kind else None
        # soldr#5191: an overlay whose upper is a RAM tmpfs is RAM too. A
        # Forge Dell's workspace overlay is RAM-first (gh-runner#935) and its
        # upper is invisible from the container, so unknown counts as RAM unless
        # the dispatcher says the workspace landed on disk (gh-runner#1682).
        unseen_is_ram = forge_ci
        if tier is not None and base in workspace_bases:
            unseen_is_ram = tier is WorkspaceTier.RAM
        if kind and is_ram_backed(kind, unknown_overlay_upper_is_ram=unseen_is_ram):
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
    domain = CacheDomainDir(runner_temp / "soldr-host-ci" / target)
    if domain.is_symlink():
        raise ValueError(f"host CI cache root is a symlink: {domain}")
    domain.mkdir(parents=True, exist_ok=True)
    print(f"forge_env: selected {domain} (last resort: no usable workspace fallback)")
    return domain


def _prepare_domain_dir(domain: CacheDomainDir) -> None:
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
    github_env = _env_key(env, EnvKey.GITHUB_ENV).strip()
    if github_env:
        _write_kv_file(Path(github_env), contract.env_entries())
    github_output = _env_key(env, EnvKey.GITHUB_OUTPUT).strip()
    if github_output:
        _write_kv_file(Path(github_output), contract.output_entries())


def _safe_error_contract(
    target: str, runner_temp: RunnerTempDir, exc: BaseException
) -> ForgeContract:
    cache_mode = CacheMode.ACTIONS
    cache_root = ""
    try:
        fallback = CacheDomainDir(runner_temp / "soldr-host-ci" / target)
        _prepare_domain_dir(fallback)
        cache_root = str(fallback)
    except (OSError, ValueError):
        cache_mode = CacheMode.NONE
    reason = f"probe-error:{type(exc).__name__}"
    print(
        f"::warning::forge_env: probe failed ({exc}); using hosted-safe contract ({reason})"
    )
    seed = cache_mode is CacheMode.ACTIONS
    return ForgeContract(
        version=CONTRACT_VERSION,
        forge_ci=False,
        leased=False,
        trust=Trust.HOSTED,
        cache_mode=cache_mode,
        cache_root=cache_root,
        cache_warm=False,
        cook=CookMode.OFF,
        seed_zccache=seed,
        seed_dylint=seed,
        seed_from_actions=seed,
        save_to_actions=False,
        detail=reason,
    )


@dataclass(frozen=True)
class SeedFlags:
    zccache: bool
    dylint: bool


def _resolve_seed_flags(
    cache_mode: CacheMode,
    domain: CacheDomainDir,
    *,
    dylint_warm: bool,
    skip_dylint: bool = False,
) -> SeedFlags:
    match cache_mode:
        case CacheMode.NODE:
            zccache_warm = _zccache_store_populated(
                domain / "cache" / "zccache" / "daemon-state"
            )
            return SeedFlags(
                zccache=not zccache_warm,
                dylint=(not skip_dylint) and (not dylint_warm),
            )
        case CacheMode.ACTIONS:
            return SeedFlags(zccache=True, dylint=not skip_dylint)
        case CacheMode.NONE:
            return SeedFlags(zccache=False, dylint=False)
        case _:
            _assert_never(cache_mode)


def _probe_impl(
    env: Mapping[str, str],
    target: str,
    runner_temp: RunnerTempDir,
    workspace: WorkspaceDir,
    *,
    mountinfo_path: Path = Path("/proc/self/mountinfo"),
    skip_dylint: bool = False,
    ops: FileOps,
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
        runner_name = _env_key(env, ForgeEnvKey.RUNNER_NAME, "unknown")
        print(
            f"::warning::forge_env: Forge Dell runner {runner_name!r} has no "
            "Signal lease (legacy-jit-no-lease); see forge-ci/soldr#4649"
        )

    cache_disabled = _is_cache_disabled(env)
    slot_acq = SlotAcquisition(
        None,
        "disabled",
        outcome=SlotAcquisitionOutcome.DISABLED,
    )
    if not cache_disabled and forge_ci and trust is not Trust.FORK:
        slot_acq = ops.acquire_node_slot(
            env,
            target,
            runner_temp,
            workspace,
            trust=trust,
            mountinfo_path=mountinfo_path,
            skip_dylint=skip_dylint,
            file_ops=ops,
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
        cache_mode = CacheMode.NONE
        cache_warm = False
        base_reason = "cache-disabled"
    elif slot_acq.slot is not None:
        domain = CacheDomainDir(slot_acq.slot / "host-ci")
        _prepare_domain_dir(domain)
        cache_mode = CacheMode.NODE
        cache_warm = slot_acq.warm
        trust_wire = _trust_wire(trust)
        if leased:
            base_reason = f"{slot_acq.reason}-{trust_wire}"
        else:
            base_reason = f"legacy-jit-no-lease:{slot_acq.reason}-{trust_wire}"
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
        cache_mode = CacheMode.ACTIONS
        cache_warm = False
        if trust is Trust.FORK:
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

    cook = CookMode.ON if cache_mode is CacheMode.NODE else CookMode.OFF
    seed = _resolve_seed_flags(
        cache_mode, domain, dylint_warm=cache_warm, skip_dylint=skip_dylint
    )
    seed_from_actions = seed.zccache or seed.dylint
    event = parse_github_event(_env_key(env, EnvKey.GITHUB_EVENT_NAME))
    # Skip Actions cache save on pull_request, merge_group, and workflow_dispatch
    # (CI full <sha> must not upload duplicate Tier-2 / Dylint archives over WAN).
    save_to_actions = (
        (cache_mode is CacheMode.ACTIONS)
        and (trust is not Trust.FORK)
        and (
            event
            not in (
                GitHubEvent.PULL_REQUEST,
                GitHubEvent.PULL_REQUEST_TARGET,
                GitHubEvent.MERGE_GROUP,
                GitHubEvent.WORKFLOW_DISPATCH,
            )
        )
    )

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
        detail=base_reason,
    )


MIRROR_PROBE_TIMEOUT_SECONDS = 2.0
# The mirror is plain HTTP on the runner's network.
MIRROR_HTTP = lan_client()
_MIRROR_URL_RE = re.compile(r"(?:sparse\+)?(https?://[^\s\"'#,}]+)")


def _extract_mirror_url(config_path: Path) -> str | None:
    """Return the first HTTP(S) registry URL in a Cargo mirror TOML file."""
    text = config_path.read_text(encoding="utf-8")
    match = _MIRROR_URL_RE.search(text)
    return match.group(1) if match else None


# stringly: edge
def _probe_mirror_url(
    url: str,
    *,
    timeout: float = MIRROR_PROBE_TIMEOUT_SECONDS,
    http: HttpClient = MIRROR_HTTP,
) -> bool:
    """One fast HTTP HEAD health check for a local Cargo mirror (soldr#5403).

    Returns True for any HTTP response < 500 (including 404/405, which proves
    the mirror daemon is reachable and answering HTTP); returns False on TCP
    refusal, timeout, transport error, or 5xx.
    """
    if not urllib.parse.urlparse(url).hostname:
        return False
    policy = RetryPolicy.once(
        "a mirror that is slow to answer is not worth using", timeout_secs=timeout
    )
    try:
        http.fetch(HttpRequest(url, method=HttpMethod.HEAD), policy=policy)
    except NetworkFailure as failure:
        return failure.http_status is not None and failure.http_status < 500
    return True


def check_cargo_mirror_health(
    env: Mapping[str, str], *, timeout: float = MIRROR_PROBE_TIMEOUT_SECONDS
) -> bool:
    """Clear `FORGE_CARGO_MIRROR_CONFIG` in GITHUB_ENV if its mirror is down (#5403).

    Returns True when no mirror is configured or the mirror is healthy; returns
    False when the mirror was unreachable and cleared.
    """
    raw_cfg = _env_key(env, EnvKey.FORGE_CARGO_MIRROR_CONFIG).strip()
    if not raw_cfg:
        return True
    cfg_path = Path(raw_cfg)
    reason = ""
    healthy = False
    try:
        if not cfg_path.is_file():
            reason = f"config file not found: {cfg_path}"
        else:
            url = _extract_mirror_url(cfg_path)
            if url is None:
                # Config exists without an HTTP URL (e.g. local vendored dir).
                return True
            healthy = _probe_mirror_url(url, timeout=timeout)
            if not healthy:
                reason = f"mirror {url} did not respond within {timeout:.1f}s"
    except OSError as exc:
        reason = f"could not read {cfg_path}: {exc}"
    if healthy:
        return True
    print(
        f"::warning::forge_env: FORGE_CARGO_MIRROR_CONFIG unhealthy ({reason}); "
        "clearing FORGE_CARGO_MIRROR_CONFIG so Cargo falls back to upstream "
        "crates.io (soldr#5403)"
    )
    github_env = _env_key(env, EnvKey.GITHUB_ENV).strip()
    if github_env:
        _write_kv_file(
            Path(github_env), (EnvEntry(EnvKey.FORGE_CARGO_MIRROR_CONFIG.value, ""),)
        )
    return False


def probe(
    env: Mapping[str, str],
    target: str,
    runner_temp: Path,
    workspace: Path,
    *,
    mountinfo_path: Path = Path("/proc/self/mountinfo"),
    skip_dylint: bool = False,
    file_ops: FileOps | None = None,
) -> ForgeContract:
    """Probe the runner once, emit the contract, and never fail the job."""
    rt = RunnerTempDir(runner_temp)
    ws = WorkspaceDir(workspace)
    try:
        contract = _probe_impl(
            env,
            target,
            rt,
            ws,
            mountinfo_path=mountinfo_path,
            skip_dylint=skip_dylint,
            ops=_file_ops(file_ops),
        )
    # Any probe error must fall back to the hosted-safe contract rather than
    # breaking the job or guessing ``node`` (soldr#4653).
    # pylint: disable-next=broad-exception-caught
    except Exception as exc:
        contract = _safe_error_contract(target, rt, exc)
    _emit_contract(env, contract)
    check_cargo_mirror_health(env)
    return contract


def emit_host_budget(env: Mapping[str, str], target: str) -> tuple[EnvEntry, ...]:
    """Emit typed Linux host-CI memory budget and cache-save flags (soldr#5404).

    Replaces duplicated target ternaries and drifted main-save conditions in
    `.github/workflows/_build-and-test.yml`.
    """
    is_linux_x64 = target == DEFAULT_TARGET
    cache_mode = parse_cache_mode(env.get("FORGE_CACHE_MODE", ""))
    is_node = cache_mode is CacheMode.NODE
    is_main_ref = _is_main_ref(_env_key(env, EnvKey.GITHUB_REF).strip())
    is_push_event = (
        parse_github_event(_env_key(env, EnvKey.GITHUB_EVENT_NAME)) is GitHubEvent.PUSH
    )
    save_actions = _env.flag_value(env.get("FORGE_SAVE_TO_ACTIONS", ""))
    snapshot_remote = bool(env.get("FORGE_SNAPSHOT_REMOTE", "").strip())
    entries = (
        EnvEntry("SOLDR_MEMORY_BUDGET_MIB", "16384" if is_linux_x64 else ""),
        EnvEntry(
            "SOLDR_ADAPTIVE_MEMORY_RESERVE_BYTES",
            "4294967296" if is_linux_x64 else "",
        ),
        EnvEntry(
            "SOLDR_ADAPTIVE_MEMORY_PER_SLOT_BYTES",
            "2147483648" if is_linux_x64 else "",
        ),
        # soldr#5686 (SPD-4): unthrottle 16-vCPU Dell runners from 4 -> 16
        # Nextest threads ((16384 - 2048) / 512 = 28, clamped to min(cpus, 16))
        # while 4-vCPU hosted runners still clamp to 4 threads.
        EnvEntry("SOLDR_CI_TEST_MEMORY_RESERVE_MIB", "2048" if is_linux_x64 else ""),
        EnvEntry("SOLDR_CI_TEST_PER_TEST_MEMORY_MIB", "512" if is_linux_x64 else ""),
        EnvEntry("SOLDR_CACHE_LIFECYCLE", "job" if is_node else "command"),
        # soldr#5398: align workflow shutdown timeout with daemon
        # SHUTDOWN_COMPILE_DRAIN = 60s.
        EnvEntry("SOLDR_CACHE_SHUTDOWN_TIMEOUT_SECS", "60"),
        EnvEntry(
            "SAVE_ACTIONS_MAIN",
            "1" if (save_actions and is_main_ref and is_push_event) else "0",
        ),
        EnvEntry(
            "CAPTURE_SNAPSHOT_MAIN",
            "1" if (is_node and snapshot_remote and is_main_ref) else "0",
        ),
    )
    github_env = _env_key(env, EnvKey.GITHUB_ENV).strip()
    if github_env:
        _write_kv_file(Path(github_env), entries)
    return entries


def select(env: Mapping[str, str]) -> CacheDomainDir:
    """Re-export ``SOLDR_CACHE_DIR`` and ``ZCCACHE_CACHE_DIR`` from the contract.

    Used after actions like ``setup-soldr`` that overwrite cache environment
    variables. Reads only ``FORGE_CACHE_ROOT``; never re-derives the decision.
    """
    raw_root = env.get("FORGE_CACHE_ROOT", "").strip()
    if not raw_root:
        raise ValueError("FORGE_CACHE_ROOT is unset; run forge_env.py probe first")
    domain = CacheDomainDir(Path(raw_root))
    _prepare_domain_dir(domain)
    github_env = _env_key(env, EnvKey.GITHUB_ENV).strip()
    if github_env:
        _write_kv_file(
            Path(github_env),
            (
                EnvEntry(EnvKey.SOLDR_CACHE_DIR.value, str(domain)),
                EnvEntry(
                    EnvKey.ZCCACHE_CACHE_DIR.value, str(domain / "cache" / "zccache")
                ),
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


def prune_dead_zccache_versions(
    root: Path, versions: Sequence[str], *, file_ops: FileOps | None = None
) -> list[Path]:
    """Remove every ``v<X.Y.Z>`` tree under ``root`` not named in ``versions``.

    Same rule as ``measure_zccache_working_set.py --prune-dead-version-dirs``
    but keyed on the expected version rather than atime, because nothing has
    touched a freshly restored tree yet. Unversioned paths are kept.
    """
    ops = _file_ops(file_ops)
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
                _discard_tree(path, ops)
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


def _prune_report(root: Path, versions: Sequence[str], when: str, ops: FileOps) -> None:
    pruned = prune_dead_zccache_versions(root, versions, file_ops=ops)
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


def _copy_fits(source: Path, dest: Path, free_bytes: Callable[[Path], int]) -> bool:
    """False (with a loud warning) when the copy would eat over half the free space."""
    size = tree_bytes(source)
    free = free_bytes(dest.parent)
    if size <= free * ADOPT_COPY_MAX_FREE_FRACTION:
        return True
    print(
        f"::warning::forge_env: tier-2 restore {size / GIB:.2f} GiB > "
        f"{int(ADOPT_COPY_MAX_FREE_FRACTION * 100)}% of free {free / GIB:.2f} GiB "
        f"on {dest.parent}; starting cold (gh-runner#934)"
    )
    return False


@dataclass(frozen=True)
class FileOps:
    """The filesystem and lease calls the runner-cache code makes.

    Each field defaults to the real function. Tests pass a copy with one field
    replaced by a typed fake (``dataclasses.replace``), so no test patches a
    module attribute or a class method by name.
    """

    acquire_node_slot: Callable[..., SlotAcquisition] = _acquire_node_slot
    copy_fits: Callable[[Path, Path, Callable[[Path], int]], bool] = _copy_fits
    free_bytes: Callable[[Path], int] = _free_bytes
    copytree: Callable[..., object] = shutil.copytree
    rmtree: Callable[..., None] = shutil.rmtree
    rename: Callable[[Path, Path], Path] = Path.rename


def _file_ops(file_ops: FileOps | None) -> FileOps:
    return FileOps() if file_ops is None else file_ops


def _adopt_directory(source: Path, dest: Path, ops: FileOps) -> bool:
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
            ops.rename(source, incoming)
        except OSError:
            if not ops.copy_fits(source, dest, ops.free_bytes):
                _discard_tree(source, ops)
                return False
            ops.copytree(source, incoming, symlinks=True)
            _discard_tree(source, ops)
        if dest.is_symlink() or dest.exists():
            ops.rename(dest, previous)
            keep_previous = True
        try:
            ops.rename(incoming, dest)
        except (Exception, KeyboardInterrupt):
            if keep_previous:
                ops.rename(previous, dest)
                keep_previous = False
            raise
        keep_previous = False
    finally:
        _discard_tree(incoming, ops)
        if not keep_previous:
            _discard_tree(previous, ops)
    return True


def attach_restored(
    workspace: Path,
    cache_root: Path,
    layer: str | CacheLayer,
    *,
    zccache_versions: Sequence[str] = (),
    file_ops: FileOps | None = None,
) -> bool:
    """Adopt workspace-relative Actions cache payload into ``FORGE_CACHE_ROOT``.

    For ``tier-2`` with known ``zccache_versions``, dead version trees are
    pruned from the stage first so they are never copied in (soldr#4805).
    """
    ops = _file_ops(file_ops)
    resolved_layer = parse_cache_layer(layer)
    domain = CacheDomainDir(cache_root)
    ws = WorkspaceDir(workspace)
    if domain.is_symlink():
        raise ValueError(f"host CI cache root is a symlink: {domain}")
    stage_root = ws / ACTIONS_CACHE_STAGE_ROOT
    moved = False
    for mapping in ACTIONS_CACHE_LAYERS[resolved_layer]:
        src = stage_root / mapping.stage_rel
        dst = domain / mapping.cache_rel
        if src.is_dir() and not src.is_symlink():
            if resolved_layer is CacheLayer.TIER_2 and _zccache_store_populated(dst):
                print(
                    f"forge_env: skipping tier-2 attach; {dst} is already populated (soldr#4741)"
                )
                continue
            if resolved_layer is CacheLayer.TIER_2 and zccache_versions:
                _prune_report(src, zccache_versions, "before adopt", ops)
            if _adopt_directory(src, dst, ops):
                moved = True
    cleanup_stage(ws, file_ops=ops)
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
    layer: str | CacheLayer,
    *,
    zccache_versions: Sequence[str] = (),
    file_ops: FileOps | None = None,
) -> bool:
    """Stage a ``FORGE_CACHE_ROOT`` subtree at its workspace-relative path for save.

    For ``tier-2`` with known ``zccache_versions``, dead version trees are
    pruned from the stage, and nothing is staged when no live tree remains,
    so a generation without the running version is never saved (soldr#4805).
    """
    ops = _file_ops(file_ops)
    resolved_layer = parse_cache_layer(layer)
    domain = CacheDomainDir(cache_root)
    ws = WorkspaceDir(workspace)
    stage_root = ws / ACTIONS_CACHE_STAGE_ROOT
    staged = False
    for mapping in ACTIONS_CACHE_LAYERS[resolved_layer]:
        src = domain / mapping.cache_rel
        dst = stage_root / mapping.stage_rel
        if not src.is_dir():
            continue
        _discard_tree(dst, ops)
        dst.parent.mkdir(parents=True, exist_ok=True)
        # soldr#5191: the stage is read once by actions/cache, so hardlink
        # instead of holding a second full copy (5.7 GiB) in the RAM workspace.
        ops.copytree(src, dst, symlinks=True, copy_function=_link_or_copy)
        if resolved_layer is CacheLayer.TIER_2 and zccache_versions:
            _prune_report(dst, zccache_versions, "before save", ops)
            if not has_live_zccache_version(dst, zccache_versions):
                live = ", ".join(f"v{version}" for version in zccache_versions)
                print(
                    f"::warning::forge_env: no live zccache ({live}) tree in "
                    f"{src}; not saving tier-2 (soldr#4805)"
                )
                _discard_tree(dst, ops)
                continue
        staged = True
    return staged


@dataclass(frozen=True)
class _ResolvedDylintTree:
    name: str
    workspace_path: Path
    resolved_path: Path
    is_symlink: bool


@dataclass(frozen=True)
class _StagedDylintTree:
    workspace_path: Path
    temp_path: Path


def stage_save_dylint_trees(
    workspace: Path, *, file_ops: FileOps | None = None
) -> bool:
    """Verify and materialize ``target/dylint/{libraries,target}`` for one-shot save.

    soldr#5798: ensures both trees are populated (never saving empty or half-
    written #4661 trees) and materializes node-slot symlinks into real
    directories in place so ``actions/cache/save`` archives actual payloads
    instead of dangling host-slot symlinks while leaving the node slot intact.
    """
    ops = _file_ops(file_ops)
    dylint_root = workspace / "target" / "dylint"
    resolved_sources: list[_ResolvedDylintTree] = []
    for tree in DYLINT_TREES:
        path = dylint_root / tree
        is_symlink = path.is_symlink()
        resolved = path.resolve() if is_symlink else path
        if not _dir_is_populated(resolved):
            print(
                f"forge_env: skipping dylint-trees stage ({tree} tree is not populated)"
            )
            return False
        resolved_sources.append(
            _ResolvedDylintTree(
                name=tree,
                workspace_path=path,
                resolved_path=resolved,
                is_symlink=is_symlink,
            )
        )

    symlinks = [entry for entry in resolved_sources if entry.is_symlink]
    if not symlinks:
        return True

    for entry in symlinks:
        if not ops.copy_fits(entry.resolved_path, entry.workspace_path, ops.free_bytes):
            return False

    staged_temps: list[_StagedDylintTree] = []
    try:
        for entry in symlinks:
            tmp = entry.workspace_path.with_name(f".{entry.name}-{uuid4().hex}.stage")
            ops.copytree(
                entry.resolved_path, tmp, symlinks=True, copy_function=_link_or_copy
            )
            staged_temps.append(
                _StagedDylintTree(workspace_path=entry.workspace_path, temp_path=tmp)
            )
        for staged in staged_temps:
            staged.workspace_path.unlink()
            ops.rename(staged.temp_path, staged.workspace_path)
        return True
    except OSError as exc:
        print(
            f"::warning::forge_env: could not materialize dylint-trees for save: {exc}"
        )
        for staged in staged_temps:
            _discard_tree(staged.temp_path, ops)
        return False


def _stage_dylint_trees_for_cli(
    workspace: WorkspaceDir, env: Mapping[str, str], ops: FileOps
) -> bool:
    trust = parse_trust(_env_key(env, ForgeEnvKey.FORGE_TRUST))
    if trust is Trust.FORK:
        return False
    mode = parse_cache_mode(_env_key(env, ForgeEnvKey.FORGE_CACHE_MODE))
    if mode is CacheMode.NONE:
        return False
    ref = _env_key(env, EnvKey.GITHUB_REF).strip()
    if ref and not _is_main_ref(ref):
        return False
    return stage_save_dylint_trees(workspace, file_ops=ops)


def cleanup_stage(workspace: Path, *, file_ops: FileOps | None = None) -> None:
    """Remove the temporary workspace-relative Actions cache staging directory."""
    stage_root = workspace / ACTIONS_CACHE_STAGE_ROOT
    if stage_root.exists() or stage_root.is_symlink():
        _discard_tree(stage_root, _file_ops(file_ops))


def check_freshness(env: Mapping[str, str]) -> list[FreshnessRecord]:
    """Report missing exact main Actions cache entries on trusted Dell runs (soldr#4442)."""
    records: list[FreshnessRecord] = []
    for layer in (CacheLayer.DYLINT_TREES, CacheLayer.DYLINT_DRIVER):
        layer_name = _layer_wire(layer)
        prefix = f"FRESHNESS_{layer_name.upper().replace('-', '_')}"
        key = env.get(f"{prefix}_KEY", "")
        hit = _env.flag_value(env.get(f"{prefix}_HIT", ""))
        record = FreshnessRecord(
            mode=FreshnessMode.FRESHNESS_CHECK,
            host=_env_key_opt(env, ForgeEnvKey.RUNNER_NAME),
            layer=layer,
            key=key,
            actions_cache_present=hit,
        )
        records.append(record)
        print(
            json.dumps(
                {
                    "mode": _freshness_mode_wire(record.mode),
                    "host": record.host,
                    "layer": layer_name,
                    "key": record.key,
                    "actions_cache_present": record.actions_cache_present,
                }
            )
        )
        if not hit:
            print(
                f"::warning::actions cache fallback missing on main for {layer_name} "
                f"(key={key}); a hosted main run is needed to refresh it (soldr#4442)"
            )
    return records


def _update_dylint_warm_seal(
    slot: NodeSlotDir, attached: Path, *, success: bool
) -> None:
    if success and attached.is_file():
        state = _dylint_slot_pair_state(slot)
        match state:
            case DylintPairState.EMPTY:
                print(
                    "forge_env: Dylint trees were not populated in this job; "
                    "skipping .warm seal"
                )
                return
            case DylintPairState.INCOMPLETE:
                print(
                    "::warning::forge_env: skipping .warm seal because Dylint "
                    "libraries/target pair is incomplete (soldr#4661)"
                )
                return
            case DylintPairState.COMPLETE:
                pass
            case _:
                _assert_never(state)
        try:
            inventory = _dylint_inventory(slot)
        except OSError as exc:
            print(f"::warning::forge_env: could not seal Dylint trees: {exc}")
            return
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


def release(
    runner_temp: Path,
    *,
    success: bool = False,
    env: Mapping[str, str] | None = None,
    file_ops: FileOps | None = None,
) -> ReleaseResult:
    ops = _file_ops(file_ops)
    rt = RunnerTempDir(runner_temp)
    fallback = rt / FALLBACK_STATE_FILE
    if fallback.is_file():
        domain = CacheDomainDir(Path(fallback.read_text(encoding="utf-8").strip()))
        if domain.is_absolute() and domain.parent.name == ".soldr-host-ci":
            _discard_tree(domain, ops)
        if not domain.exists():
            fallback.unlink()
    state = rt / STATE_FILE
    if not state.is_file():
        return ReleaseResult(
            status=ReleaseStatus.NO_ACTIVE_SLOT,
            slot=None,
            cache_root=None,
            lease_cleanup=None,
        )
    slot = NodeSlotDir(Path(state.read_text(encoding="utf-8").strip()))
    attached = rt / DYLINT_ATTACHED
    lease_cleanup: LeaseCleanupResult | None = None
    try:
        _update_dylint_warm_seal(slot, attached, success=success)
    finally:
        lease_cleanup = _remove_lease_dir(
            slot,
            operation=LeaseOperation.RELEASE_LEASE_CLEANUP,
            ops=ops,
        )
        attached.unlink(missing_ok=True)
        state.unlink(missing_ok=True)
    cache_root = (env or {}).get("FORGE_CACHE_ROOT", str(slot / "host-ci"))
    if lease_cleanup.status is LeaseCleanupStatus.FAILED:
        _emit_release_cleanup_failure(lease_cleanup, env, cache_root=cache_root)
        return ReleaseResult(
            status=ReleaseStatus.CLEANUP_FAILED,
            slot=slot,
            cache_root=cache_root,
            lease_cleanup=lease_cleanup,
        )
    print(f"forge_env: finished {slot} (root={cache_root})")
    return ReleaseResult(
        status=ReleaseStatus.FINISHED,
        slot=slot,
        cache_root=cache_root,
        lease_cleanup=lease_cleanup,
    )


_JIT_SUFFIX_RE = re.compile(r"-jit-[0-9a-f]+$", re.IGNORECASE)


def _stable_slot_name(env: Mapping[str, str]) -> str:
    """Return a stable runner slot identifier without ephemeral JIT suffixes (#5010)."""
    raw = (
        _env_key(env, ForgeEnvKey.FORGE_SLOT_NAME).strip()
        or _env_key(env, ForgeEnvKey.RUNNER_NAME).strip()
    )
    stable = _JIT_SUFFIX_RE.sub("", raw)
    return re.sub(r"[^A-Za-z0-9._-]", "_", stable) or "local"


def scope_version(env: Mapping[str, str], workspace: Path) -> None:
    """Point ``SOLDR_CACHE_DIR`` at a per-soldr-version+runner-slot subroot (#4649)."""
    soldr_cache = _env_key(env, EnvKey.SOLDR_CACHE_DIR)
    if not soldr_cache:
        print("forge_env: no SOLDR_CACHE_DIR; unchanged")
        return
    pkg_raw: object = json.loads(
        (workspace / "package.json").read_text(encoding="utf-8")
    )
    version = _json_get(pkg_raw, "version")
    if not isinstance(version, str):
        raise ValueError("package.json missing string version")
    root = Path(soldr_cache)
    if root.name.startswith("soldr-v"):
        print(f"forge_env: already version-scoped at {root}")
        return
    # soldr#5010: key by the physical slot name (prefer FORGE_SLOT_NAME and
    # strip ephemeral `-jit-<hex>` suffixes) so concurrent slots stay isolated
    # while consecutive runs on the same slot reuse syslibs and cache keys.
    slot = _stable_slot_name(env)
    scoped = root / f"soldr-v{version}-{slot}"
    scoped.mkdir(parents=True, exist_ok=True)
    entries = [EnvEntry(EnvKey.SOLDR_CACHE_DIR.value, str(scoped))]
    # soldr#4850: the rustup home sits above the per-version subroot, so every
    # soldr version and runner slot on the node reuses one set of installed
    # toolchains (installs are serialized by the home lock). A caller's own
    # SOLDR_RUSTUP_HOME is left alone.
    if not _env_key(env, EnvKey.SOLDR_RUSTUP_HOME):
        entries.append(EnvEntry(EnvKey.SOLDR_RUSTUP_HOME.value, str(root / "rustup")))
    output = _env_key(env, EnvKey.GITHUB_ENV)
    if output:
        _write_kv_file(Path(output), tuple(entries))
    print(f"forge_env: SOLDR_CACHE_DIR scoped to {scoped}")


def _resolve_cache_root(
    soldr_cache_dir: Path | None, env: Mapping[str, str]
) -> CacheDomainDir:
    if soldr_cache_dir is not None:
        return CacheDomainDir(soldr_cache_dir)
    for key in ("FORGE_CACHE_ROOT", EnvKey.SOLDR_CACHE_DIR.value):
        raw = env.get(key, "").strip()
        if raw:
            return CacheDomainDir(Path(raw))
    raise ValueError(
        "cache root unavailable: set FORGE_CACHE_ROOT or --soldr-cache-dir"
    )


def _resolve_runner_temp(
    runner_temp_arg: Path | None,
    env: Mapping[str, str],
    *,
    allow_default: bool = False,
) -> RunnerTempDir:
    if runner_temp_arg is not None:
        return RunnerTempDir(runner_temp_arg)
    raw = _env_key(env, EnvKey.RUNNER_TEMP).strip()
    if raw:
        return RunnerTempDir(Path(raw))
    if allow_default:
        return RunnerTempDir(Path(tempfile.gettempdir()) / "forge-env-temp")
    raise ValueError("--runner-temp or RUNNER_TEMP is required")


@dataclass(frozen=True)
class _CliArgs:
    action: ForgeAction
    target: str
    layer: CacheLayer | None
    cleanup: bool
    skip_dylint: bool
    soldr_cache_dir: Path | None
    runner_temp: Path | None
    workspace: Path | None


def _run_attach(
    parser: argparse.ArgumentParser,
    args: _CliArgs,
    env: Mapping[str, str],
    workspace: WorkspaceDir,
    ops: FileOps,
) -> None:
    if args.layer is None:
        parser.error("attach needs --layer")
    match args.layer:
        case CacheLayer.DYLINT_TREES:
            mode = parse_cache_mode(env.get("FORGE_CACHE_MODE", ""))
            if mode is not None and mode is not CacheMode.NODE:
                return
            _attach_dylint_typed(
                _resolve_runner_temp(args.runner_temp, env), workspace, ops=ops
            )
        case CacheLayer.TIER_2 | CacheLayer.DYLINT_DRIVER:
            attach_restored(
                workspace,
                _resolve_cache_root(args.soldr_cache_dir, env),
                args.layer,
                zccache_versions=expected_zccache_versions(env, workspace),
                file_ops=ops,
            )
        case _:
            _assert_never(args.layer)


def _run_stage(
    parser: argparse.ArgumentParser,
    args: _CliArgs,
    env: Mapping[str, str],
    workspace: WorkspaceDir,
    ops: FileOps,
) -> None:
    if args.cleanup:
        cleanup_stage(workspace, file_ops=ops)
        return
    if args.layer is CacheLayer.DYLINT_TREES:
        staged = _stage_dylint_trees_for_cli(workspace, env, ops)
    elif args.layer is None or args.layer not in ACTIONS_CACHE_LAYERS:
        parser.error(
            "stage needs --layer tier-2|dylint-driver|dylint-trees (or --cleanup)"
        )
    else:
        staged = stage_save(
            workspace,
            _resolve_cache_root(args.soldr_cache_dir, env),
            args.layer,
            zccache_versions=expected_zccache_versions(env, workspace),
            file_ops=ops,
        )
    github_output = _env_key(env, EnvKey.GITHUB_OUTPUT).strip()
    if github_output:
        _write_kv_file(
            Path(github_output),
            (EnvEntry("staged", "true" if staged else "false"),),
        )


def _build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "action",
        choices=tuple(_action_wire(action) for action in ForgeAction),
    )
    parser.add_argument("--target", default=DEFAULT_TARGET)
    parser.add_argument(
        "--layer",
        choices=tuple(_layer_wire(layer) for layer in CacheLayer),
    )
    parser.add_argument(
        "--cleanup",
        action="store_true",
        help="Remove the workspace staging directory (with `stage`)",
    )
    parser.add_argument(
        "--skip-dylint",
        action="store_true",
        help="This job will not run Dylint; do not seed or attach Dylint trees (with `probe`)",
    )
    parser.add_argument("--soldr-cache-dir", type=Path)
    parser.add_argument("--runner-temp", type=Path)
    parser.add_argument("--workspace", type=Path)
    return parser


def parse_cli_args(parser: argparse.ArgumentParser, argv: list[str]) -> _CliArgs:
    ns = parser.parse_args(argv)
    action_raw = cast(str, ns.action)
    target = cast(str, ns.target)
    layer_raw = cast(str | None, ns.layer)
    cleanup = cast(bool, ns.cleanup)
    skip_dylint = cast(bool, ns.skip_dylint)
    soldr_cache_dir = cast(Path | None, ns.soldr_cache_dir)
    runner_temp = cast(Path | None, ns.runner_temp)
    workspace = cast(Path | None, ns.workspace)
    return _CliArgs(
        action=parse_action(action_raw),
        target=target,
        layer=parse_cache_layer(layer_raw) if layer_raw is not None else None,
        cleanup=cleanup,
        skip_dylint=skip_dylint,
        soldr_cache_dir=soldr_cache_dir,
        runner_temp=runner_temp,
        workspace=workspace,
    )


def _run_release(args: _CliArgs, env: Mapping[str, str], ops: FileOps) -> int:
    job_status = parse_job_status(
        env.get("FORGE_JOB_STATUS") or env.get("FORGE_NODE_CACHE_JOB_STATUS", "")
    )
    release_result = release(
        _resolve_runner_temp(args.runner_temp, env),
        success=(job_status is JobStatus.SUCCESS),
        env=_env.child_env(env),
        file_ops=ops,
    )
    return 1 if release_result.status is ReleaseStatus.CLEANUP_FAILED else 0


def main(argv: list[str], *, file_ops: FileOps | None = None) -> int:
    parser = _build_parser()
    args = parse_cli_args(parser, argv)
    env = _env.snapshot()
    ops = _file_ops(file_ops)
    # Default `--workspace` to `Path.cwd()` (not `GITHUB_WORKSPACE`): jobs like
    # `cook-size-gate.yml` check out soldr into a subdirectory and invoke
    # `scope-version` with `working-directory: soldr`.
    workspace = WorkspaceDir(args.workspace or Path.cwd())
    match args.action:
        case ForgeAction.PROBE:
            probe(
                env,
                args.target,
                _resolve_runner_temp(args.runner_temp, env, allow_default=True),
                workspace,
                skip_dylint=args.skip_dylint,
                file_ops=ops,
            )
        case ForgeAction.SELECT:
            select(env)
        case ForgeAction.HOST_BUDGET:
            emit_host_budget(env, args.target)
        case ForgeAction.CHECK_FRESHNESS:
            check_freshness(env)
        case ForgeAction.SCOPE_VERSION:
            scope_version(env, workspace)
        case ForgeAction.RELEASE:
            return _run_release(args, env, ops)
        case ForgeAction.CLEANUP_STAGE:
            cleanup_stage(workspace, file_ops=ops)
        case ForgeAction.ATTACH:
            _run_attach(parser, args, env, workspace, ops)
        case ForgeAction.STAGE:
            _run_stage(parser, args, env, workspace, ops)
        case _:
            _assert_never(args.action)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
