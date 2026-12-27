"""Typed mount classification and host-ci cache roots for ``forge_env.py``.

soldr#5191. Two bugs shared one cause: a path's role was a plain string, so it
lost what made it safe.

* The repo-cache EROFS lower publishes warm state at
  ``soldr-host-ci/<target>/host-ci``. soldr#5145 put the runner-slot name into
  that path, so every job missed the lower and rebuilt 8-11 GiB of zccache
  state cold into its RAM upper. :class:`SharedLowerRoot` is the only way to
  spell the lower's path, and it has no slot field, so a slot name cannot end
  up in it. :class:`SlotScopedRoot` is a separate type, used only where slots
  really share one writable directory.
* The "skip tmpfs" guard compared the fstype string against
  ``{"tmpfs", "ramfs"}``. An overlay whose upper is a RAM tmpfs reports
  ``overlay`` and got through. :class:`FsKind` names that case, and
  :func:`is_ram_backed` matches every kind exhaustively.

Stdlib only: ``forge_env.py`` runs on the runner's system Python.
"""

# pyright: strict

from __future__ import annotations

import re
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import NoReturn

HOST_CI_DIR = "soldr-host-ci"
HOST_CI_LEAF = "host-ci"


def assert_never(value: NoReturn) -> NoReturn:
    """Exhaustiveness guard (``typing.assert_never`` needs Python 3.11)."""
    raise AssertionError(f"unhandled value: {value!r}")


@dataclass(frozen=True)
class MountEntry:
    """One ``/proc/self/mountinfo`` line, as far as forge_env needs it."""

    mountpoint: Path
    fstype: str
    super_options: tuple[str, ...]

    def option(self, key: str) -> str | None:
        prefix = f"{key}="
        for item in self.super_options:
            if item.startswith(prefix):
                return item[len(prefix) :]
        return None


def _unescape(field: str) -> str:
    return re.sub(r"\\([0-7]{3})", lambda match: chr(int(match[1], 8)), field)


def parse_mountinfo(text: str) -> tuple[MountEntry, ...]:
    entries: list[MountEntry] = []
    for line in text.split("\n"):
        mount, separator, filesystem = line.partition(" - ")
        fields = mount.split()
        tail = filesystem.split()
        if not separator or len(fields) < 5 or not tail:
            continue
        options = tuple(tail[2].split(",")) if len(tail) >= 3 else ()
        entries.append(
            MountEntry(
                mountpoint=Path(_unescape(fields[4])),
                fstype=tail[0],
                super_options=options,
            )
        )
    return tuple(entries)


def read_mountinfo(path: Path) -> tuple[MountEntry, ...]:
    try:
        text = path.read_text(encoding="utf-8", errors="surrogateescape")
    except OSError:
        return ()
    return parse_mountinfo(text)


def covering_mount(path: Path, mounts: tuple[MountEntry, ...]) -> MountEntry | None:
    """The deepest (last on ties) mount whose mountpoint contains ``path``."""
    best: MountEntry | None = None
    best_depth = -1
    for entry in mounts:
        depth = len(entry.mountpoint.parts)
        if depth >= best_depth and path.is_relative_to(entry.mountpoint):
            best, best_depth = entry, depth
    return best


class FsKind(Enum):
    TMPFS = "tmpfs"
    RAMFS = "ramfs"
    OVERLAY_ON_RAM = "overlay-on-ram"
    # The overlay's upperdir is not visible from this mount namespace (a
    # container sees the host path in the options but not the host mount).
    OVERLAY_UNKNOWN_UPPER = "overlay-unknown-upper"
    OVERLAY_ON_DISK = "overlay-on-disk"
    DISK = "disk"
    UNKNOWN = "unknown"


_RAM_FSTYPES = frozenset({"tmpfs", "ramfs"})


# stringly: edge
def _plain_kind(fstype: str) -> FsKind:
    if fstype == "tmpfs":
        return FsKind.TMPFS
    if fstype == "ramfs":
        return FsKind.RAMFS
    return FsKind.DISK


# stringly: edge
def classify_entry(entry: MountEntry, mounts: tuple[MountEntry, ...]) -> FsKind:
    if entry.fstype != "overlay":
        return _plain_kind(entry.fstype)
    upper = entry.option("upperdir")
    if upper is None:
        return FsKind.OVERLAY_UNKNOWN_UPPER
    host = covering_mount(Path(upper), mounts)
    # Matching only "/" (or an overlay root) means the upper's own mount is
    # not in this namespace: the usual case inside a runner container.
    if host is None or host is entry or host.fstype == "overlay":
        return FsKind.OVERLAY_UNKNOWN_UPPER
    if host.fstype in _RAM_FSTYPES:
        return FsKind.OVERLAY_ON_RAM
    return FsKind.OVERLAY_ON_DISK


def classify_path(path: Path, mounts: tuple[MountEntry, ...]) -> FsKind:
    entry = covering_mount(path, mounts)
    if entry is None:
        return FsKind.UNKNOWN
    return classify_entry(entry, mounts)


def is_ram_backed(kind: FsKind, *, unknown_overlay_upper_is_ram: bool) -> bool:
    """Whether bytes written under ``kind`` are held in RAM.

    ``unknown_overlay_upper_is_ram`` is the caller's policy for an overlay
    whose upper it cannot see. On a Forge Dell the job workspace overlay is
    RAM-first (gh-runner#935), so the caller passes ``True`` there.
    """
    match kind:
        case FsKind.TMPFS | FsKind.RAMFS | FsKind.OVERLAY_ON_RAM:
            return True
        case FsKind.OVERLAY_UNKNOWN_UPPER:
            return unknown_overlay_upper_is_ram
        case FsKind.OVERLAY_ON_DISK | FsKind.DISK | FsKind.UNKNOWN:
            return False
        case _:
            assert_never(kind)


class MountSharing(Enum):
    """Who else writes the directory a runner slot's cache mount exposes."""

    # A writable overlay: this slot's own copy-on-write upper over the shared
    # read-only repo-cache lower. Writes are private, reads see the lower.
    PRIVATE_OVERLAY = "private-overlay"
    # A plain directory (bind mount, legacy per-tenant dir, PR clone) that
    # other slots on the node may write concurrently (soldr#5145).
    SHARED_WRITABLE = "shared-writable"


# stringly: edge
def mount_sharing(path: Path, mounts: tuple[MountEntry, ...]) -> MountSharing:
    entry = covering_mount(path, mounts)
    if (
        entry is not None
        and entry.fstype == "overlay"
        and entry.option("upperdir") is not None
        and entry.mountpoint != Path("/")
    ):
        return MountSharing.PRIVATE_OVERLAY
    return MountSharing.SHARED_WRITABLE


@dataclass(frozen=True)
class SharedLowerRoot:
    """``<mount>/soldr-host-ci/<target>``: the path the repo-cache lower serves.

    gh-runner's repo-cache seals the job's ``ZCCACHE_CACHE_DIR`` into an EROFS
    generation, and the next job's overlay serves it back as the lower. The
    domain must therefore be byte-identical across slots. This type has no
    slot field, so no code path can put a slot name between target and leaf.
    """

    mount: Path
    target: str

    def __post_init__(self) -> None:
        if not self.target or "/" in self.target or self.target in {".", ".."}:
            raise ValueError(f"invalid target: {self.target!r}")

    @property
    def base(self) -> Path:
        return self.mount / HOST_CI_DIR / self.target

    @property
    def domain(self) -> Path:
        return self.base / HOST_CI_LEAF


@dataclass(frozen=True)
class SlotScopedRoot:
    """``<mount>/soldr-host-ci/<target>/<slot>``: one runner slot's private root.

    Only for a mount that slots share writably, where one ``root-owner.lock``
    per slot is required (soldr#5145). Such a mount has no read-only lower to
    miss.
    """

    shared: SharedLowerRoot
    slot: str

    def __post_init__(self) -> None:
        if not self.slot or "/" in self.slot or self.slot in {".", "..", HOST_CI_LEAF}:
            raise ValueError(f"invalid runner slot name: {self.slot!r}")

    @property
    def base(self) -> Path:
        return self.shared.base / self.slot

    @property
    def domain(self) -> Path:
        return self.base / HOST_CI_LEAF


HostCiRoot = SharedLowerRoot | SlotScopedRoot


def runner_slot_root(
    shared: SharedLowerRoot, sharing: MountSharing, slot: str
) -> HostCiRoot:
    match sharing:
        case MountSharing.PRIVATE_OVERLAY:
            return shared
        case MountSharing.SHARED_WRITABLE:
            return SlotScopedRoot(shared, slot)
        case _:
            assert_never(sharing)
