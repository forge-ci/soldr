"""Bounded retention for ./push lint bootstrap cache roots (soldr#5167).

`push_rust_lint.py` gives each git common-dir its own `SOLDR_CACHE_DIR` under
`<cache>/soldr-lint-bootstrap/<16 hex>`. `use_bootstrap_root` holds that root for
one run and removes siblings nobody needs any more.

Safety: every run holds a shared lock on its root (kept beside the roots, so
removal never unlinks a lock file) and pruning takes it exclusively. Checkouts
that predate this module take no lock, so a recently written root, or one whose
daemon holds `root-owner.lock`, is kept too. Without `flock` nothing is removed.

`python ci/lint_bootstrap_retention.py --base <dir>` lists what a run would
remove, without changing anything.
"""

# pyright: strict

from __future__ import annotations

import argparse
import contextlib
import os
import re
import stat
import sys
import time
from collections.abc import Callable, Generator
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from types import ModuleType
from typing import NamedTuple

fcntl: ModuleType | None
try:
    import fcntl as _fcntl
except ImportError:  # Windows: no shared locks, so nothing is pruned.
    fcntl = None
else:
    fcntl = _fcntl

BOOTSTRAP_DIR = "soldr-lint-bootstrap"
OWNER_RECORD = ".lint-bootstrap-owner"
LOCK_DIR = ".locks"
TRASH_DIR = ".pruning"
UNUSED_AGE_SECS = 14 * 24 * 3600.0
# A root written this recently may belong to a run that takes no lock.
RECENT_SECS = 24 * 3600.0
PRUNE_BUDGET_SECS = 30.0

_ROOT_NAME_RE = re.compile(r"[0-9a-f]{16}")
_DAEMON_LOCK_NAME = "root-owner.lock"


class Stale(Enum):
    """Why a bootstrap root may be removed."""

    CLONE_GONE = "owning clone no longer exists"
    UNUSED = "unused beyond the age limit"


@dataclass(frozen=True)
class StaleRoot:
    path: Path
    why: Stale


class _Keep(Exception):
    """The root is in use, too new, or could not be inspected."""


def _warn(message: str) -> None:
    print(f"push_rust_lint: warning: bootstrap retention: {message}", flush=True)


# stringly: edge
def _nofollow() -> int:
    """``O_NOFOLLOW`` where the platform has it; Windows has no such open flag."""
    if sys.platform != "win32":
        return os.O_NOFOLLOW
    return 0


def _open_lock(base: Path, name: str) -> int:
    locks = base / LOCK_DIR
    locks.mkdir(parents=True, exist_ok=True)
    flags = os.O_RDWR | os.O_CREAT | _nofollow()
    return os.open(locks / f"{name}.lock", flags, 0o600)


def _real_directory(path: Path) -> bool:
    try:
        return stat.S_ISDIR(path.lstat().st_mode)
    except OSError:
        return False


def _candidates(base: Path, current: str | None) -> list[Path]:
    return [
        path
        for path in sorted(base.iterdir())
        if _ROOT_NAME_RE.fullmatch(path.name)
        and path.name != current
        and _real_directory(path)
    ]


def _clone_gone(root: Path) -> bool:
    """True only when the root records an owner that provably does not exist."""
    record = root / OWNER_RECORD
    try:
        if not stat.S_ISREG(record.lstat().st_mode):
            return False
        owner = Path(record.read_text(encoding="utf-8").strip())
        if not owner.is_absolute():
            return False
        owner.stat()
    except (FileNotFoundError, NotADirectoryError):
        return record.is_file()
    except (OSError, ValueError):
        return False
    return False


def _daemon_holds(path: str) -> bool:
    if fcntl is None:
        return True
    fd = os.open(path, os.O_RDWR | _nofollow())
    try:
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        return True
    finally:
        os.close(fd)
    return False


def _require_idle(root: Path, newest_allowed: float, deadline: float) -> None:
    """Raise `_Keep` unless nothing under `root` is newer than `newest_allowed`
    and no daemon owns it. Never follows symlinks or crosses a mount."""
    top = root.lstat()
    if top.st_mtime > newest_allowed:
        raise _Keep
    pending = [str(root)]
    while pending:
        with os.scandir(pending.pop()) as entries:
            for entry in entries:
                if time.monotonic() >= deadline:
                    raise _Keep
                info = entry.stat(follow_symlinks=False)
                if info.st_mtime > newest_allowed:
                    raise _Keep
                if stat.S_ISDIR(info.st_mode):
                    if info.st_dev != top.st_dev:
                        raise _Keep
                    pending.append(entry.path)
                elif entry.name == _DAEMON_LOCK_NAME and stat.S_ISREG(info.st_mode):
                    if _daemon_holds(entry.path):
                        raise _Keep


def _judge(root: Path, now: float, deadline: float) -> StaleRoot | None:
    gone = _clone_gone(root)
    age = RECENT_SECS if gone else UNUSED_AGE_SECS
    try:
        _require_idle(root, now - age, deadline)
    except _Keep:
        return None
    return StaleRoot(root, Stale.CLONE_GONE if gone else Stale.UNUSED)


def _retire(base: Path, root: Path, now: float, deadline: float) -> None:
    """Move a stale root into the trash while holding its lock exclusively."""
    if fcntl is None:
        return
    fd = _open_lock(base, root.name)
    try:
        try:
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            return
        verdict = _judge(root, now, deadline)
        if verdict is None:
            return
        trash = base / TRASH_DIR
        trash.mkdir(exist_ok=True)
        if not _real_directory(trash):
            raise OSError(f"{trash} is not a directory")
        root.rename(trash / f"{root.name}-{os.getpid()}-{time.monotonic_ns()}")
        print(
            f"push_rust_lint: removing lint bootstrap root {root} "
            f"({verdict.why.value})",
            flush=True,
        )
    finally:
        os.close(fd)


DeleteTree = Callable[[str, int, float], bool]


def _delete_tree(path: str, device: int, deadline: float) -> bool:
    """Delete bottom-up until `deadline`; False when work remains."""
    with os.scandir(path) as entries:
        for entry in entries:
            if time.monotonic() >= deadline:
                return False
            info = entry.stat(follow_symlinks=False)
            if not stat.S_ISDIR(info.st_mode):
                os.unlink(entry.path)
            elif info.st_dev != device:
                raise OSError(f"refusing to delete across a mount: {entry.path}")
            elif not _delete_tree(entry.path, device, deadline):
                return False
    os.rmdir(path)
    return True


def _empty_trash(base: Path, deadline: float, delete_tree: DeleteTree) -> None:
    trash = base / TRASH_DIR
    if not _real_directory(trash):
        return
    for path in sorted(trash.iterdir()):
        if time.monotonic() >= deadline:
            return
        try:
            info = path.lstat()
            if stat.S_ISDIR(info.st_mode):
                delete_tree(str(path), info.st_dev, deadline)
            else:
                path.unlink()
        except FileNotFoundError:
            continue  # a concurrent run is deleting the same entry
        except OSError as exc:
            _warn(f"could not delete {path}: {exc}")


def prune(
    base: Path,
    current: str,
    *,
    now: float,
    budget_secs: float = PRUNE_BUDGET_SECS,
    delete_tree: DeleteTree = _delete_tree,
) -> None:
    """Remove stale siblings of `current`, spending at most about `budget_secs`.
    Unfinished deletions resume on the next run. Never raises `OSError`."""
    if fcntl is None:
        return
    deadline = time.monotonic() + budget_secs
    try:
        _empty_trash(base, deadline, delete_tree)
        for root in _candidates(base, current):
            if time.monotonic() >= deadline:
                return
            try:
                _retire(base, root, now, deadline)
            except OSError as exc:
                _warn(f"skipped {root}: {exc}")
        _empty_trash(base, deadline, delete_tree)
    except OSError as exc:
        _warn(str(exc))


def _record_use(root: Path, common_dir: Path) -> None:
    record = root / OWNER_RECORD
    try:
        root.mkdir(parents=True, exist_ok=True)
        flags = os.O_WRONLY | os.O_CREAT | os.O_TRUNC | _nofollow()
        with open(os.open(record, flags, 0o600), "w", encoding="utf-8") as out:
            out.write(f"{common_dir}\n")
    except OSError as exc:
        _warn(f"could not record the owner of {root}: {exc}")


@contextlib.contextmanager
def use_bootstrap_root(root: Path, common_dir: Path | None) -> Generator[None]:
    """Hold `root` for the duration of a lint run and prune stale siblings.

    A root outside `soldr-lint-bootstrap/<16 hex>` is left unmanaged.
    """
    base = root.parent
    if (
        common_dir is None
        or base.name != BOOTSTRAP_DIR
        or not _ROOT_NAME_RE.fullmatch(root.name)
    ):
        yield
        return
    fd: int | None = None
    try:
        if fcntl is not None:
            try:
                fd = _open_lock(base, root.name)
                fcntl.flock(fd, fcntl.LOCK_SH)
            except OSError as exc:
                _warn(f"could not lock {root}: {exc}")
        _record_use(root, common_dir)
        prune(base, root.name, now=time.time())
        try:
            yield
        finally:
            _record_use(root, common_dir)
    finally:
        if fd is not None:
            os.close(fd)


def dry_run(base: Path, *, now: float) -> list[StaleRoot]:
    """What a run would remove. Read-only; ignores run locks."""
    if fcntl is None or not base.is_dir():
        return []
    deadline = time.monotonic() + PRUNE_BUDGET_SECS
    found: list[StaleRoot] = []
    for root in _candidates(base, None):
        try:
            verdict = _judge(root, now, deadline)
        except OSError as exc:
            _warn(f"skipped {root}: {exc}")
            continue
        if verdict is not None:
            found.append(verdict)
    return found


class _CliArgs(NamedTuple):
    base: Path


def parse_cli_args(parser: argparse.ArgumentParser, argv: list[str] | None) -> _CliArgs:
    raw = parser.parse_args(argv)
    return _CliArgs(base=raw.base)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="List removable lint bootstrap roots.")
    parser.add_argument("--base", type=Path, required=True)
    base = Path(parse_cli_args(parser, argv).base)
    found = dry_run(base, now=time.time())
    for item in found:
        print(f"would remove {item.path} ({item.why.value})")
    print(f"{len(found)} removable root(s) under {base}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
