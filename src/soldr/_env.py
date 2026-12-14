"""Typed environment access for soldr's Python tooling (soldr#4856, forge-ci/ci.yml#647).

Every read or write of the process environment, and every child environment
handed to ``subprocess``, goes through :class:`soldr._env_keys.EnvKey`. The
key set is generated from ``docs/env.json`` -- the same registry the Rust
``EnvKey`` exports -- so both languages agree on spelling and ownership.

This module is the reviewed adapter: it is the only place the ENV-002 ratchet
allows raw ``os.environ`` access.
"""

from __future__ import annotations

import os
from collections.abc import Iterable, Mapping
from typing import TypeVar, overload

from soldr._env_keys import EnvKey

_T = TypeVar("_T")

__all__ = [
    "EnvKey",
    "EnvMap",
    "child_env",
    "delete",
    "get",
    "install_snapshot",
    "is_set",
    "patch",
    "require",
    "set_value",
    "snapshot",
    "target_archiver",
    "unset",
]


@overload
def get(key: EnvKey) -> str | None: ...


@overload
def get(key: EnvKey, default: str) -> str: ...


@overload
def get(key: EnvKey, default: None) -> str | None: ...


@overload
def get(key: EnvKey, default: _T) -> str | _T: ...


def get(key: EnvKey, default: object = None) -> object:
    """``os.environ.get(key, default)``."""
    return os.environ.get(key.value, default)


def require(key: EnvKey) -> str:
    """``os.environ[key]``: raises ``KeyError`` when unset."""
    return os.environ[key.value]


def is_set(key: EnvKey) -> bool:
    """``key in os.environ``."""
    return key.value in os.environ


def set_value(key: EnvKey, value: str) -> None:
    """``os.environ[key] = value``."""
    os.environ[key.value] = value


def unset(key: EnvKey) -> str | None:
    """``os.environ.pop(key, None)``: returns the removed value, if any."""
    return os.environ.pop(key.value, None)


def delete(key: EnvKey) -> None:
    """``del os.environ[key]``: raises ``KeyError`` when unset."""
    del os.environ[key.value]


class EnvMap(dict[str, str]):
    """A process environment: a mutable name -> value map, not a record.

    Callers build child environments by editing a copy, so this stays a
    ``dict``; the named type marks it as an environment map (PY-002).
    """


def snapshot() -> EnvMap:
    """A mutable copy of the whole process environment (a fresh ``dict``)."""
    return EnvMap(os.environ)


def child_env(
    base: Mapping[str, str] | None = None,
    *,
    values: Mapping[EnvKey, str] | None = None,
    remove: Iterable[EnvKey] = (),
) -> EnvMap:
    """A child-process environment: ``base`` (default: this process's
    environment) with typed ``values`` set and typed ``remove`` keys dropped."""
    env = EnvMap(os.environ if base is None else base)
    for key, value in (values or {}).items():
        env[key.value] = value
    for key in remove:
        env.pop(key.value, None)
    return env


def install_snapshot(environment: EnvMap) -> None:
    """Replace the host test driver's environment with an isolated snapshot."""
    os.environ.clear()
    os.environ.update(environment)


def target_archiver(target: str) -> str | None:
    """Read cc-rs's underscored AR_<target> override for a release target."""
    if (
        not target
        or not target.isascii()
        or any(not (ch.isalnum() or ch in "_.-") for ch in target)
    ):
        return None
    return os.environ.get(f"AR_{target.replace('-', '_')}")


def patch(
    values: Mapping[EnvKey, str] | None = None,
    *,
    remove: Iterable[EnvKey] = (),
    clear: bool = False,
):
    """Patch test inputs temporarily, restoring even mutations made by the test.

    Import mock only for tests. Return its patcher for both with-blocks and
    unittest start/stop cleanup.
    """
    from unittest import mock

    removed = tuple(remove)
    if removed:
        changes = child_env({} if clear else None, values=values, remove=removed)
        return mock.patch.dict(os.environ, changes, clear=True)
    return mock.patch.dict(os.environ, child_env({}, values=values), clear=clear)
