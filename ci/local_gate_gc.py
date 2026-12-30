#!/usr/bin/env python3
"""Bounded retention for local-gate sandboxes under ~/.cache/soldr-local-gate/ (soldr#4074).

``ci/workspace_test.py --host`` creates a private sandbox per worktree hash
under ``~/.cache/soldr-local-gate/<tag>/`` (and ad-hoc release helpers may
leave sibling directories such as ``release-build-target/`` alongside them).
Each sandbox holds a full cargo ``target/`` and synthetic ``home/`` (9-36 GB),
so without eviction the cache grows without bound.

This module enforces bounded retention automatically whenever a host sandbox is
provisioned, and can also be invoked explicitly via ``--prune`` or directly:

    uv run --no-project --python 3.13 python ci/local_gate_gc.py [--dry-run]

Safety invariants:
- The current sandbox is never deleted.
- Any sandbox modified within the grace period (``SOLDR_LOCAL_GATE_MIN_AGE_SECS``,
  default 3600s) is never deleted.
- Any sandbox with an active advisory lock (``.active.lock``) or live process
  reference in Linux ``/proc/*/cwd``, ``/proc/*/exe``, or ``/proc/*/fd/*`` is
  skipped. Unreadable unrelated PIDs in ``/proc`` never block eviction; an
  unreadable sandbox fails closed for that sandbox only.
- Symlinks at the top level of the cache root are never followed or removed.
"""

from __future__ import annotations

import argparse
import errno
import os
import shutil
import stat
import sys
import time
from collections import Counter
from collections.abc import Mapping
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from types import ModuleType, TracebackType
from typing import NamedTuple

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "src"))
from soldr import _env  # noqa: E402  # pylint: disable=wrong-import-position

fcntl: ModuleType | None
try:
    import fcntl as _fcntl
except ImportError:  # pragma: no cover -- non-POSIX platforms
    fcntl = None
else:
    fcntl = _fcntl

LOCK_FILENAME = ".active.lock"
DEFAULT_KEEP_MAX = 2
DEFAULT_MAX_AGE_HOURS = 24.0
DEFAULT_MIN_AGE_SECS = 3600.0
ENV_KEEP_MAX = "SOLDR_LOCAL_GATE_KEEP_MAX"
ENV_MAX_AGE_HOURS = "SOLDR_LOCAL_GATE_MAX_AGE_HOURS"
ENV_MIN_AGE_SECS = "SOLDR_LOCAL_GATE_MIN_AGE_SECS"
_DELETED_SUFFIX = " (deleted)"


@dataclass(frozen=True)
class RetentionPolicy:
    """Bounded retention settings for ``~/.cache/soldr-local-gate/``."""

    keep_max: int = DEFAULT_KEEP_MAX
    max_age_hours: float = DEFAULT_MAX_AGE_HOURS
    min_age_secs: float = DEFAULT_MIN_AGE_SECS


class PruneReason(Enum):
    OVER_KEEP_MAX = "over_keep_max"
    EXPIRED = "expired"


class SkipReason(Enum):
    LIVE_PROC = "live_proc"
    LOCKED = "locked"
    UNREADABLE = "unreadable"
    ERROR = "error"
    RECENT = "recent"


# stringly: edge
def _skip_reason_wire(reason: SkipReason) -> str:
    return reason.value


@dataclass(frozen=True)
class PrunedSandbox:
    """One sandbox directory removed (or planned for removal in dry-run mode)."""

    path: Path
    reclaimed_bytes: int
    reason: PruneReason


@dataclass(frozen=True)
class SkippedSandbox:
    """One deletion-eligible sandbox skipped by a safety guard or error."""

    path: Path
    reason: SkipReason


@dataclass(frozen=True)
class PruneSummary:
    """Structured outcome of a single retention pass (PY-002)."""

    cache_root: Path
    pruned: tuple[PrunedSandbox, ...]
    skipped: tuple[SkippedSandbox, ...]
    kept: tuple[Path, ...]

    @property
    def reclaimed_bytes(self) -> int:
        return sum(item.reclaimed_bytes for item in self.pruned)


@dataclass(frozen=True)
class _ActivityScan:
    last_activity: float
    unreadable: bool


@dataclass(frozen=True)
class _LockAttempt:
    fd: int | None = None
    skip_reason: SkipReason | None = None


@dataclass(frozen=True)
class _SandboxEntry:
    path: Path
    last_activity: float
    unreadable: bool


@dataclass(frozen=True)
class _SandboxListing:
    current: Path | None
    others: list[_SandboxEntry]


@dataclass(frozen=True)
class _Candidate:
    entry: _SandboxEntry
    reason: PruneReason


@dataclass(frozen=True)
class _EvictionOutcome:
    pruned: PrunedSandbox | None = None
    skipped: SkippedSandbox | None = None


@dataclass(frozen=True)
class _SelectionPlan:
    kept: list[Path]
    candidates: list[_Candidate]
    skipped: list[SkippedSandbox]


class SandboxLock:
    """Shared advisory lock held on ``<sandbox>/.active.lock`` while a run is active."""

    def __init__(self, path: Path, fd: int | None) -> None:
        self.path = path
        self._fd = fd

    def close(self) -> None:
        fd = self._fd
        if fd is None:
            return
        self._fd = None
        try:
            os.close(fd)
        except OSError:
            pass

    def __enter__(self) -> SandboxLock:
        return self

    def __exit__(
        self,
        _exc_type: type[BaseException] | None,
        _exc: BaseException | None,
        _tb: TracebackType | None,
    ) -> None:
        self.close()


def default_cache_root(env: Mapping[str, str] | None = None) -> Path:
    """Resolve ``$XDG_CACHE_HOME/soldr-local-gate`` (default ``~/.cache/soldr-local-gate``)."""
    source = _env.snapshot() if env is None else env
    xdg = source.get("XDG_CACHE_HOME", "").strip()
    cache_home = Path(xdg) if xdg else Path.home() / ".cache"
    return cache_home / "soldr-local-gate"


def _parse_non_negative_int(raw: str | None, default: int) -> int:
    if raw is None or not raw.strip():
        return default
    try:
        value = int(raw.strip())
    except ValueError:
        return default
    return value if value >= 0 else default


def _parse_non_negative_float(raw: str | None, default: float) -> float:
    if raw is None or not raw.strip():
        return default
    try:
        value = float(raw.strip())
    except ValueError:
        return default
    return value if value >= 0.0 else default


def policy_from_env(env: Mapping[str, str] | None = None) -> RetentionPolicy:
    """Build a ``RetentionPolicy`` from environment variables with safe defaults."""
    source = _env.snapshot() if env is None else env
    return RetentionPolicy(
        keep_max=_parse_non_negative_int(source.get(ENV_KEEP_MAX), DEFAULT_KEEP_MAX),
        max_age_hours=_parse_non_negative_float(
            source.get(ENV_MAX_AGE_HOURS), DEFAULT_MAX_AGE_HOURS
        ),
        min_age_secs=_parse_non_negative_float(
            source.get(ENV_MIN_AGE_SECS), DEFAULT_MIN_AGE_SECS
        ),
    )


def acquire_sandbox_lock(sandbox_dir: Path) -> SandboxLock:
    """Acquire a shared advisory lock on ``<sandbox_dir>/.active.lock`` and touch mtimes."""
    sandbox_dir.mkdir(parents=True, exist_ok=True)
    lock_path = sandbox_dir / LOCK_FILENAME
    fd = os.open(lock_path, os.O_CREAT | os.O_RDWR, 0o644)
    try:
        if fcntl is not None:
            fcntl.flock(fd, fcntl.LOCK_SH | fcntl.LOCK_NB)
    except BaseException:
        os.close(fd)
        raise
    for target in (lock_path, sandbox_dir):
        try:
            os.utime(target, None)
        except OSError:
            pass
    return SandboxLock(lock_path, fd)


def _scan_dir_mtime(directory: Path, depth: int) -> _ActivityScan:
    """Return newest mtime and readability scanning ``directory`` up to ``depth``."""
    try:
        latest = directory.lstat().st_mtime
    except OSError:
        return _ActivityScan(0.0, True)
    if depth <= 0:
        return _ActivityScan(latest, False)
    unreadable = False
    try:
        entries = list(os.scandir(directory))
    except OSError:
        return _ActivityScan(latest, True)
    for entry in entries:
        child = _entry_mtime(entry, depth - 1)
        latest = max(latest, child.last_activity)
        unreadable = unreadable or child.unreadable
    return _ActivityScan(latest, unreadable)


def _entry_mtime(entry: os.DirEntry[str], remaining_depth: int) -> _ActivityScan:
    try:
        st = entry.stat(follow_symlinks=False)
    except FileNotFoundError:
        return _ActivityScan(0.0, False)
    except OSError:
        return _ActivityScan(0.0, True)
    latest = st.st_mtime
    if remaining_depth > 0 and stat.S_ISDIR(st.st_mode):
        sub = _scan_dir_mtime(Path(entry.path), remaining_depth)
        return _ActivityScan(max(latest, sub.last_activity), sub.unreadable)
    return _ActivityScan(latest, False)


def sandbox_last_activity(sandbox_dir: Path) -> _ActivityScan:
    """Return newest mtime and readability across top two levels of ``sandbox_dir``."""
    return _scan_dir_mtime(sandbox_dir, depth=2)


def dir_size_bytes(root: Path) -> int:
    """Return total logical file bytes under ``root`` without following symlinks."""
    total = 0
    stack: list[Path] = [root]
    while stack:
        current = stack.pop()
        try:
            with os.scandir(current) as entries:
                for entry in entries:
                    total += _size_entry(entry, stack)
        except OSError:
            continue
    return total


def _size_entry(entry: os.DirEntry[str], stack: list[Path]) -> int:
    try:
        st = entry.stat(follow_symlinks=False)
    except OSError:
        return 0
    if stat.S_ISDIR(st.st_mode):
        stack.append(Path(entry.path))
        return 0
    return st.st_size


def _sandbox_name_from_target(target: str, prefixes: tuple[str, ...]) -> str | None:
    cleaned = target.removesuffix(_DELETED_SUFFIX)
    for prefix in prefixes:
        if cleaned.startswith(prefix):
            rest = cleaned[len(prefix) :]
            name = rest.split("/", 1)[0]
            if name:
                return name
    return None


def _scan_pid_refs(pid_path: str, prefixes: tuple[str, ...], busy: set[str]) -> None:
    for leaf in ("cwd", "exe"):
        try:
            target = os.readlink(f"{pid_path}/{leaf}")
        except OSError:
            continue
        if (name := _sandbox_name_from_target(target, prefixes)) is not None:
            busy.add(name)
    try:
        with os.scandir(f"{pid_path}/fd") as fds:
            for fd_entry in fds:
                try:
                    target = os.readlink(fd_entry.path)
                except OSError:
                    continue
                if (name := _sandbox_name_from_target(target, prefixes)) is not None:
                    busy.add(name)
    except OSError:
        return


def find_proc_referenced_sandboxes(
    cache_root: Path, *, proc_root: Path = Path("/proc")
) -> set[str]:
    """Return sandbox directory names under ``cache_root`` referenced by live PIDs.

    Unreadable PIDs in ``proc_root`` (e.g. other users' processes or vanished
    PIDs) are skipped so they never block eviction of unrelated idle sandboxes.
    """
    if not proc_root.is_dir():
        return set()
    raw = str(cache_root).rstrip("/") + "/"
    resolved = str(cache_root.resolve()).rstrip("/") + "/"
    prefixes = (raw,) if raw == resolved else (raw, resolved)
    busy: set[str] = set()
    try:
        with os.scandir(proc_root) as entries:
            for entry in entries:
                if entry.name.isdigit():
                    _scan_pid_refs(entry.path, prefixes, busy)
    except OSError:
        return busy
    return busy


def _open_existing_lockfile(lock_path: Path) -> _LockAttempt:
    """Open an existing regular ``.active.lock`` file without following symlinks."""
    try:
        st = lock_path.lstat()
    except FileNotFoundError:
        return _LockAttempt()
    except OSError:
        return _LockAttempt(skip_reason=SkipReason.UNREADABLE)
    if stat.S_ISLNK(st.st_mode) or not stat.S_ISREG(st.st_mode):
        return _LockAttempt(skip_reason=SkipReason.UNREADABLE)
    try:
        return _LockAttempt(fd=os.open(lock_path, os.O_RDONLY))
    except FileNotFoundError:
        return _LockAttempt()
    except OSError:
        return _LockAttempt(skip_reason=SkipReason.UNREADABLE)


def _try_acquire_exclusive_lock(sandbox_dir: Path) -> _LockAttempt:
    """Acquire an exclusive non-blocking lock on ``.active.lock`` if present.

    ``skip_reason`` is non-None when the lock is held by another process
    (``SkipReason.LOCKED``) or unreadable (``SkipReason.UNREADABLE``).
    """
    if fcntl is None:
        return _LockAttempt()
    opened = _open_existing_lockfile(sandbox_dir / LOCK_FILENAME)
    if opened.fd is None:
        return opened
    try:
        fcntl.flock(opened.fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        os.close(opened.fd)
        return _LockAttempt(skip_reason=SkipReason.LOCKED)
    except OSError as exc:
        os.close(opened.fd)
        if exc.errno in (errno.EAGAIN, errno.EWOULDBLOCK):
            return _LockAttempt(skip_reason=SkipReason.LOCKED)
        return _LockAttempt(skip_reason=SkipReason.UNREADABLE)
    return opened


def _list_sandboxes(cache_root: Path, current_sandbox: Path | None) -> _SandboxListing:
    """Return matched current sandbox and sorted other child dirs in ``cache_root``."""
    current_resolved = (
        current_sandbox.resolve() if current_sandbox is not None else None
    )
    matched_current: Path | None = None
    others: list[_SandboxEntry] = []
    try:
        entries = list(os.scandir(cache_root))
    except OSError:
        return _SandboxListing(None, [])
    for entry in entries:
        if entry.is_symlink() or not entry.is_dir(follow_symlinks=False):
            continue
        path = Path(entry.path)
        if current_resolved is not None and (
            path == current_sandbox or path.resolve() == current_resolved
        ):
            matched_current = path
            continue
        activity = sandbox_last_activity(path)
        others.append(_SandboxEntry(path, activity.last_activity, activity.unreadable))
    others.sort(key=lambda item: (item.last_activity, item.path.name), reverse=True)
    return _SandboxListing(matched_current, others)


def _remove_sandbox_tree(path: Path, lock_fd: int | None) -> bool:
    """Remove ``path`` while holding ``lock_fd``; close ``lock_fd`` and retry once on NFS."""
    fd = lock_fd
    try:
        shutil.rmtree(path)
        return True
    except OSError:
        if fd is not None:
            os.close(fd)
            fd = None
            try:
                shutil.rmtree(path)
                return True
            except OSError:
                return False
        return False
    finally:
        if fd is not None:
            os.close(fd)


def _evict_candidate(
    candidate: _Candidate, *, busy_by_proc: set[str], dry_run: bool
) -> _EvictionOutcome:
    path = candidate.entry.path
    if path.name in busy_by_proc:
        return _EvictionOutcome(skipped=SkippedSandbox(path, SkipReason.LIVE_PROC))
    lock = _try_acquire_exclusive_lock(path)
    if lock.skip_reason is not None:
        return _EvictionOutcome(skipped=SkippedSandbox(path, lock.skip_reason))
    size = dir_size_bytes(path)
    if dry_run:
        if lock.fd is not None:
            os.close(lock.fd)
        return _EvictionOutcome(pruned=PrunedSandbox(path, size, candidate.reason))
    if not _remove_sandbox_tree(path, lock.fd):
        return _EvictionOutcome(skipped=SkippedSandbox(path, SkipReason.ERROR))
    return _EvictionOutcome(pruned=PrunedSandbox(path, size, candidate.reason))


def _select_candidates(
    others: list[_SandboxEntry],
    *,
    other_keep: int,
    policy: RetentionPolicy,
    now: float,
) -> _SelectionPlan:
    max_age_secs = policy.max_age_hours * 3600.0
    kept: list[Path] = []
    candidates: list[_Candidate] = []
    skipped: list[SkippedSandbox] = []
    for idx, entry in enumerate(others):
        age_secs = now - entry.last_activity
        expired = age_secs > max_age_secs
        over_cap = idx >= other_keep
        if not expired and not over_cap:
            kept.append(entry.path)
            continue
        if age_secs < policy.min_age_secs:
            skipped.append(SkippedSandbox(entry.path, SkipReason.RECENT))
            continue
        if entry.unreadable:
            skipped.append(SkippedSandbox(entry.path, SkipReason.UNREADABLE))
            continue
        reason = PruneReason.EXPIRED if expired else PruneReason.OVER_KEEP_MAX
        candidates.append(_Candidate(entry, reason))
    return _SelectionPlan(kept, candidates, skipped)


def prune_local_gate_cache(
    cache_root: Path,
    *,
    current_sandbox: Path | None = None,
    policy: RetentionPolicy | None = None,
    now: float | None = None,
    proc_root: Path = Path("/proc"),
    dry_run: bool = False,
) -> PruneSummary:
    """Enforce bounded retention on ``cache_root`` (``~/.cache/soldr-local-gate/``)."""
    active_policy = policy if policy is not None else RetentionPolicy()
    if not cache_root.is_dir():
        return PruneSummary(cache_root, (), (), ())
    timestamp = time.time() if now is None else now
    listing = _list_sandboxes(cache_root, current_sandbox)
    other_keep = (
        max(0, active_policy.keep_max - 1)
        if current_sandbox is not None
        else active_policy.keep_max
    )
    plan = _select_candidates(
        listing.others, other_keep=other_keep, policy=active_policy, now=timestamp
    )
    if listing.current is not None:
        plan.kept.insert(0, listing.current)
    busy_by_proc = (
        find_proc_referenced_sandboxes(cache_root, proc_root=proc_root)
        if plan.candidates
        else set()
    )
    pruned: list[PrunedSandbox] = []
    for candidate in plan.candidates:
        outcome = _evict_candidate(
            candidate, busy_by_proc=busy_by_proc, dry_run=dry_run
        )
        if outcome.pruned is not None:
            pruned.append(outcome.pruned)
        if outcome.skipped is not None:
            plan.skipped.append(outcome.skipped)
    return PruneSummary(
        cache_root=cache_root,
        pruned=tuple(pruned),
        skipped=tuple(plan.skipped),
        kept=tuple(plan.kept),
    )


def format_bytes(num_bytes: int) -> str:
    """Format a byte count concisely (e.g. ``14.2 GiB``, ``512 B``)."""
    value = float(max(0, num_bytes))
    for unit in ("B", "KiB", "MiB", "GiB", "TiB"):
        if value < 1024.0 or unit == "TiB":
            return f"{int(value)} B" if unit == "B" else f"{value:.1f} {unit}"
        value /= 1024.0
    return f"{num_bytes} B"


def format_prune_summary(
    summary: PruneSummary, *, dry_run: bool = False, always: bool = False
) -> str | None:
    """Return a concise one-line summary when sandboxes were pruned or skipped."""
    if not summary.pruned and not summary.skipped:
        if not always:
            return None
        return (
            f"local-gate gc: nothing to prune in {summary.cache_root} "
            f"(kept {len(summary.kept)})"
        )
    verb = "would prune" if dry_run else "pruned"
    parts = [
        f"{verb} {len(summary.pruned)} sandbox(es) "
        f"({format_bytes(summary.reclaimed_bytes)} reclaimed)"
    ]
    if summary.skipped:
        counts = Counter(_skip_reason_wire(item.reason) for item in summary.skipped)
        detail = ", ".join(f"{reason}: {counts[reason]}" for reason in sorted(counts))
        parts.append(f"skipped {len(summary.skipped)} ({detail})")
    return "local-gate gc: " + ", ".join(parts)


class _CliArgs(NamedTuple):
    cache_root: Path | None
    dry_run: bool


def parse_cli_args(parser: argparse.ArgumentParser, argv: list[str] | None) -> _CliArgs:
    raw = parser.parse_args(argv)
    return _CliArgs(cache_root=raw.cache_root, dry_run=raw.dry_run)


def main(argv: list[str] | None = None) -> int:
    description = (__doc__ or "").splitlines()[0] if __doc__ else ""
    parser = argparse.ArgumentParser(description=description)
    parser.add_argument(
        "--cache-root",
        type=Path,
        default=None,
        help="local-gate cache directory (default: ~/.cache/soldr-local-gate)",
    )
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="report what would be pruned without deleting anything",
    )
    args = parse_cli_args(parser, argv)
    cache_root = args.cache_root or default_cache_root(_env.snapshot())
    summary = prune_local_gate_cache(
        cache_root,
        policy=policy_from_env(_env.snapshot()),
        dry_run=args.dry_run,
    )
    line = format_prune_summary(summary, dry_run=args.dry_run, always=True)
    if line is not None:
        print(line, flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
