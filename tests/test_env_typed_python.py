"""Typed Python environment access (soldr#4856, forge-ci/ci.yml#647).

``soldr._env`` is the one reviewed adapter for ``os.environ``; its keys come
from ``soldr._env_keys``, generated from ``docs/env.json`` -- the Rust
registry's export -- so the two languages cannot drift.
"""

from __future__ import annotations

import json
import re
import sys
from pathlib import Path
from typing import Any

import pytest

from soldr import _env
from soldr._env import EnvKey
from soldr._process import run_captured

REPO = Path(__file__).resolve().parents[1]


def test_generated_module_matches_the_registry():
    result = run_captured(
        [sys.executable, str(REPO / "ci" / "gen_env_keys_py.py"), "--check"],
        capture_stderr=True,
        text=True,
        check=False,
    )
    assert result.returncode == 0, result.stderr


def test_python_keys_are_exactly_the_rust_registry():
    rust = set(
        re.findall(
            r'^\s*[A-Z][A-Za-z0-9]* = "([^"]+)":',
            (REPO / "crates/soldr-core/src/core/env_keys.rs").read_text(
                encoding="utf-8"
            ),
            re.M,
        )
    )
    exported = {
        key["name"] for key in json.loads((REPO / "docs/env.json").read_text())["keys"]
    }
    # Typed as Any: 500+ literal members make a checker's union explode.
    members: list[Any] = list(EnvKey)
    python = {member.value for member in members}
    assert exported == rust
    # Leading `__` (name-mangled) and non-identifier names (e.g. Windows
    # `ProgramFiles(x86)`) cannot be class attributes; exactly those keys are
    # Rust-only, and every other key is in Python.
    rust_only = {
        name
        for name in rust
        if name.startswith("__") or not name.replace("-", "_").isidentifier()
    }
    assert python == rust - rust_only
    assert all(member.name == member.value.replace("-", "_") for member in members)


KEY = EnvKey.SOLDR_TEST_NO_NETWORK


@pytest.fixture(autouse=True)
def _isolated_key(monkeypatch):
    monkeypatch.delenv(KEY.value, raising=False)


def test_reads_match_os_environ(monkeypatch):
    assert _env.get(KEY) is None
    assert _env.get(KEY, "fallback") == "fallback"
    assert not _env.is_set(KEY)
    with pytest.raises(KeyError):
        _env.require(KEY)
    monkeypatch.setenv(KEY.value, "1")
    assert _env.get(KEY) == _env.snapshot()[KEY.value] == "1"
    assert _env.is_set(KEY)
    assert _env.require(KEY) == "1"


def test_get_accepts_any_default_like_os_environ(monkeypatch):
    # os.environ.get returns a non-str default untouched (e.g. a Path).
    fallback = Path("/nonexistent/default")
    assert _env.get(KEY, fallback) is fallback
    monkeypatch.setenv(KEY.value, "set")
    assert _env.get(KEY, fallback) == "set"


def test_writes_match_os_environ(monkeypatch):
    monkeypatch.setenv(KEY.value, "seed")
    monkeypatch.delenv(KEY.value)
    _env.set_value(KEY, "on")
    assert _env.snapshot()[KEY.value] == "on"
    assert _env.unset(KEY) == "on"
    assert _env.unset(KEY) is None
    assert KEY.value not in _env.snapshot()
    _env.set_value(KEY, "again")
    _env.delete(KEY)
    with pytest.raises(KeyError):
        _env.delete(KEY)


def test_snapshot_is_a_detached_copy(monkeypatch):
    monkeypatch.setenv(KEY.value, "before")
    snap = _env.snapshot()
    monkeypatch.setenv(KEY.value, "after")
    assert snap[KEY.value] == "before"


def test_child_env_sets_and_removes_typed_keys(monkeypatch):
    monkeypatch.setenv(EnvKey.SOLDR_CACHE_DIR.value, "/parent")
    env = _env.child_env(values={KEY: "1"}, remove=[EnvKey.SOLDR_CACHE_DIR])
    assert env[KEY.value] == "1"
    assert EnvKey.SOLDR_CACHE_DIR.value not in env
    assert _env.get(EnvKey.SOLDR_CACHE_DIR) == "/parent"
    base = _env.child_env({"ONLY": "x"}, values={KEY: "2"})
    assert base == {"ONLY": "x", KEY.value: "2"}


def test_action_inputs_keep_wire_spelling():
    env = _env.child_env({}, values={EnvKey.INPUT_COMPRESSION_LEVEL: "0"})
    assert env == {"INPUT_COMPRESSION-LEVEL": "0"}


def test_target_archiver_uses_underscored_target(monkeypatch):
    monkeypatch.setenv("AR_x86_64_unknown_linux_gnu", "/managed/ar")
    assert _env.target_archiver("x86_64-unknown-linux-gnu") == "/managed/ar"
    assert _env.target_archiver("bad=target") is None


def test_patch_restores_unset_empty_and_mutated_values(monkeypatch):
    monkeypatch.setenv(KEY.value, "")
    with pytest.raises(RuntimeError), _env.patch(remove=[KEY]):
        assert _env.get(KEY) is None
        with _env.patch({KEY: "temporary"}, clear=True):
            assert _env.snapshot() == {KEY.value: "temporary"}
        assert not _env.is_set(KEY)
        _env.set_value(KEY, "changed")
        raise RuntimeError("test cleanup")
    assert _env.get(KEY) == ""


def test_flag_and_foreign_flag_match_rust_env_flag_matrix(monkeypatch):
    # Matches crates/soldr-core/src/core/env_flag.rs tests verbatim.
    for value in ("1", "true", "TRUE", "Yes", "on", " 1 ", "ON"):
        assert _env.flag_value(value), value
        assert _env.foreign_flag_value(value), value
        monkeypatch.setenv(KEY.value, value)
        assert _env.flag(KEY), value
        assert _env.foreign_flag(KEY), value
        assert _env.flag(KEY, {KEY.value: value}), value

    for value in ("0", "false", "FALSE", "no", "off", "OFF", "", "  "):
        assert not _env.flag_value(value), value
        assert not _env.foreign_flag_value(value), value
        monkeypatch.setenv(KEY.value, value)
        assert not _env.flag(KEY), value
        assert not _env.foreign_flag(KEY), value

    for value in ("maybe", "enabled", "serde", "2"):
        assert not _env.flag_value(value), value
        assert _env.foreign_flag_value(value), value
        monkeypatch.setenv(KEY.value, value)
        assert not _env.flag(KEY), value
        assert _env.foreign_flag(KEY), value

    assert not _env.is_off_value("")
    assert not _env.is_off_value("   ")
    for value in ("0", "false", "no", "off", "OFF", " off "):
        assert _env.is_off_value(value), value

    monkeypatch.delenv(KEY.value, raising=False)
    assert not _env.flag(KEY)
    assert not _env.foreign_flag(KEY)


def test_env_map_typed_accessors():
    env = _env.EnvMap()
    assert env.get_key(KEY) is None
    assert env.get_key(KEY, "default") == "default"
    assert not env.flag(KEY)
    env.set_key(KEY, "yes")
    assert env.get_key(KEY) == "yes"
    assert env.flag(KEY) is True
    raw = env.as_process_env()
    assert isinstance(raw, dict)
    assert raw is not env
    assert raw == {KEY.value: "yes"}
