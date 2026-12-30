"""Tests for the raw environment-access ratchet (ENV-002, forge-ci/ci.yml#647).

Real throwaway git repos, as in `test_swallowed_stdio_ratchet.py`: the
behaviour under test is what the merge base held.
"""

from __future__ import annotations

import asyncio
import os
from pathlib import Path

import pytest
from conftest import commit_all, git, load_script_module

SCRIPT = (
    Path(__file__).resolve().parents[1]
    / ".github"
    / "scripts"
    / "env_access_ratchet.py"
)

RAW_RUST = (
    'fn f() -> Option<std::ffi::OsString> { std::env::var_os("SOLDR_CACHE_ENABLED") }\n'
)
TYPED_RUST = (
    "fn f() -> Option<std::ffi::OsString> { EnvKey::SoldrCacheEnabled.get_os() }\n"
)


@pytest.fixture(scope="module")
def mod():
    return load_script_module(SCRIPT, "env_access_ratchet")


def _write(repo: Path, rel: str, content: str) -> None:
    path = repo / rel
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content, encoding="utf-8")


def _evaluate(mod, repo: Path):
    cwd = Path.cwd()
    os.chdir(repo)
    try:
        result = asyncio.run(mod.evaluate("main"))
        return result.growth, result.checked
    finally:
        os.chdir(cwd)


def _branch(repo: Path, base: dict[str, str], head: dict[str, str]) -> None:
    for rel, content in base.items():
        _write(repo, rel, content)
    commit_all(repo, "base")
    git(repo, "checkout", "-q", "-b", "topic")
    for rel, content in head.items():
        _write(repo, rel, content)
    commit_all(repo, "topic")


def test_rust_counts_process_and_child_env_but_not_typed_or_comments(mod):
    source = (
        '// std::env::var("X") in a comment\n'
        'let s = "env::var(";\n'
        'std::env::var("A"); env::set_var("B", "1"); env::remove_var("C");\n'
        'cmd.env("D", "1").env_remove("E").envs(map).env_clear();\n'
        'cmd.env_key(EnvKey::Ci, "1").env_remove_key(EnvKey::Ci);\n'
        "EnvKey::Ci.get_os();\n"
    )
    assert mod.rust_count(source) == 7


def test_python_counts_os_environ_getenv_imports_and_env_kwarg(mod):
    source = (
        "import os, subprocess\n"
        "from os import getenv as ge\n"
        "a = os.environ['X']\n"
        "b = os.getenv('Y')\n"
        "c = ge('Z')\n"
        "subprocess.run(['x'], env={'A': '1'})\n"
        "# os.environ in a comment\n"
        "s = 'os.getenv'\n"
    )
    assert mod.python_count(source) == 4


def test_python_env_kwarg_built_by_the_adapter_is_typed(mod):
    source = (
        "def run(cmd):\n"
        "    env = _env.child_env(values={EnvKey.CI: '1'})\n"
        "    subprocess.run(cmd, env=env)\n"
        "    subprocess.run(cmd, env=_env.snapshot())\n"
        "    subprocess.run(cmd, env=_env.child_env(remove=[EnvKey.CI]))\n"
    )
    assert mod.python_count(source) == 0


def test_python_env_kwarg_still_counts_untyped_or_mutated_maps(mod):
    source = (
        "def mutated(cmd):\n"
        "    env = _env.snapshot()\n"
        "    env['RAW'] = '1'\n"
        "    subprocess.run(cmd, env=env)\n"
        "def updated(cmd):\n"
        "    env = _env.snapshot()\n"
        "    env.update(RAW='1')\n"
        "    subprocess.run(cmd, env=env)\n"
        "def rebound(cmd, flag):\n"
        "    env = _env.snapshot()\n"
        "    if flag:\n"
        "        env = {'RAW': '1'}\n"
        "    subprocess.run(cmd, env=env)\n"
        "def parameter(cmd, env):\n"
        "    subprocess.run(cmd, env=env)\n"
        "def literal(cmd):\n"
        "    subprocess.run(cmd, env={'RAW': '1'})\n"
        "def other_module(cmd):\n"
        "    subprocess.run(cmd, env=helpers.child_env())\n"
    )
    assert mod.python_count(source) == 6


def test_adapters_are_exempt(mod):
    assert mod.count("crates/soldr-core/src/core/env.rs", RAW_RUST) == 0
    assert mod.count("crates/x/src/lib.rs", RAW_RUST) == 1


def test_new_raw_access_fails(mod, repo):
    _branch(repo, {"src/lib.rs": TYPED_RUST}, {"src/lib.rs": TYPED_RUST + RAW_RUST})
    growth, checked = _evaluate(mod, repo)
    assert checked == 1
    assert [(g.path, g.before, g.after) for g in growth] == [("src/lib.rs", 0, 1)]


def test_new_file_with_raw_access_fails(mod, repo):
    _branch(repo, {"src/lib.rs": TYPED_RUST}, {"src/new.rs": RAW_RUST})
    growth, _ = _evaluate(mod, repo)
    assert [(g.path, g.before, g.after) for g in growth] == [("src/new.rs", 0, 1)]


def test_migrating_to_typed_access_passes(mod, repo):
    _branch(repo, {"src/lib.rs": RAW_RUST}, {"src/lib.rs": TYPED_RUST})
    growth, _ = _evaluate(mod, repo)
    assert growth == []


def test_preexisting_debt_in_touched_file_passes(mod, repo):
    _branch(repo, {"src/lib.rs": RAW_RUST}, {"src/lib.rs": RAW_RUST + "fn g() {}\n"})
    growth, _ = _evaluate(mod, repo)
    assert growth == []


def test_rename_carries_its_baseline(mod, repo):
    body = RAW_RUST + "".join(f"fn g{i}() {{}}\n" for i in range(40))
    _write(repo, "src/old.rs", body)
    commit_all(repo, "base")
    git(repo, "checkout", "-q", "-b", "topic")
    git(repo, "mv", "src/old.rs", "src/new.rs")
    commit_all(repo, "rename")
    growth, checked = _evaluate(mod, repo)
    assert checked == 1
    assert growth == []


def test_only_exact_fixture_sources_are_separate(mod):
    for path in mod.FIXTURE_SHA256:
        source = (Path(__file__).resolve().parents[1] / path).read_text(
            encoding="utf-8"
        )
        raw = mod.rust_count(source)
        assert raw > 0
        assert mod.count(path, source) == 0
        assert mod.count(path, source.replace("\n", "\r\n")) == 0
        assert mod.count("other.rs", source) == raw
        assert mod.count(path, source + "// edited") == raw
        assert mod.count(path, source + RAW_RUST) == raw + 1


def test_zero_gate_catches_raw_access_without_a_merge_base(mod, repo, monkeypatch):
    _write(repo, "src/lib.rs", RAW_RUST)
    commit_all(repo, "existing raw access")
    monkeypatch.chdir(repo)
    assert mod.main([]) == 1
    _write(repo, "src/lib.rs", TYPED_RUST)
    assert mod.main([]) == 0
