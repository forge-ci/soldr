"""Tests for `.github/scripts/forge_env.py` (soldr#4653).

Covers the normalized `FORGE_ENV_VERSION=1` contract across every runner and
trust scenario, golden contract key pinning, workflow wiring for `ci.yml`
(`lint`) and `_build-and-test.yml`, and the ported node-cache slot, Dylint
attachment (including soldr#4661 pair-completeness), staging, freshness, and
version-scoping invariants.
"""

from __future__ import annotations

import dataclasses
import importlib.util
import json
import re
import sys
from dataclasses import dataclass
from pathlib import Path
from typing import NoReturn

import pytest

import soldr._env as _env

REPO_ROOT = Path(__file__).resolve().parents[1]
WORKFLOW = REPO_ROOT / ".github" / "workflows" / "_build-and-test.yml"
CI_WORKFLOW = REPO_ROOT / ".github" / "workflows" / "ci.yml"
RELEASE_WORKFLOW = REPO_ROOT / ".github" / "workflows" / "auto-release.yml"
SCRIPT = REPO_ROOT / ".github" / "scripts" / "forge_env.py"
GOLDEN_CONTRACT = REPO_ROOT / "tests" / "fixtures" / "forge_env_contract_v1.json"

HOST_CI = "${{ env.SOLDR_CACHE_DIR }}"

ACTIONS_CACHE_STEPS = (
    "Restore Tier-2 zccache object store (soldr#3039)",
    "Restore Dylint libraries and analysis trees",
    "Restore Dylint driver and prepared-plan marker",
    "Save Dylint driver and prepared-plan marker",
    "Save Dylint libraries and analysis trees (soldr#3047)",
    "Save Tier-2 zccache object store (soldr#3102)",
)
FRESHNESS_LOOKUP_STEPS = (
    "Check Actions cache freshness (dylint-trees, soldr#4442)",
    "Check Actions cache freshness (dylint-driver, soldr#4442)",
)


def _load_script():
    spec = importlib.util.spec_from_file_location("forge_env", SCRIPT)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules["forge_env"] = module
    spec.loader.exec_module(module)
    # soldr#5191: probe() reads the live mount table by default. A test run
    # on a Dell sits in an overlay workspace, which would flip the runner-slot
    # sharing decision; tests that care pass an explicit mountinfo file.
    real_read = module.read_mountinfo
    live = Path("/proc/self/mountinfo")
    module.__dict__["read_mountinfo"] = lambda path: (
        () if path == live else real_read(path)
    )
    return module


def _step_body(workflow: str, step_name: str) -> str:
    start = workflow.index(f"- name: {step_name}")
    nxt = workflow.find("\n      - name: ", start + 1)
    return workflow[start : nxt if nxt != -1 else len(workflow)]


@dataclass(frozen=True)
class KvEntry:
    """One parsed ``KEY=VALUE`` entry."""

    key: str
    value: str


@dataclass(frozen=True)
class EnvSnapshot:
    """Parsed ``KEY=VALUE`` lines from a ``GITHUB_ENV`` or ``GITHUB_OUTPUT`` file."""

    entries: tuple[KvEntry, ...]

    def __getitem__(self, key: str) -> str:
        for entry in reversed(self.entries):
            if entry.key == key:
                return entry.value
        raise KeyError(key)

    def get(self, key: str, default: str | None = None) -> str | None:
        for entry in reversed(self.entries):
            if entry.key == key:
                return entry.value
        return default


def _read_kv(path: Path) -> EnvSnapshot:
    entries: list[KvEntry] = []
    for line in path.read_text(encoding="utf-8").splitlines():
        if not line:
            continue
        key, value = line.split("=", 1)
        entries.append(KvEntry(key=key, value=value))
    return EnvSnapshot(entries=tuple(entries))


def _populate_dylint_workspace(workspace: Path, marker: str = "ok") -> None:
    for tree in ("libraries", "target"):
        out = workspace / "target" / "dylint" / tree / "out"
        out.mkdir(parents=True, exist_ok=True)
        (out / "artifact.o").write_text(marker, encoding="utf-8")


def _assert_contract_domains(env_map: EnvSnapshot) -> None:
    golden = json.loads(GOLDEN_CONTRACT.read_text(encoding="utf-8"))
    for key, allowed in golden["domains"].items():
        assert env_map[key] in allowed, (key, env_map[key])


def _assert_cache_gates(github_env: Path, *, restores: bool, saves: bool) -> None:
    env = _read_kv(github_env)
    workflow = WORKFLOW.read_text(encoding="utf-8")
    assert workflow.count("uses: actions/cache/") == len(ACTIONS_CACHE_STEPS) + len(
        FRESHNESS_LOOKUP_STEPS
    )
    for name in ACTIONS_CACHE_STEPS:
        body = _step_body(workflow, name)
        is_restore = name.startswith("Restore")
        if_line = next(
            line.strip() for line in body.splitlines() if line.strip().startswith("if:")
        )
        if name == "Save Dylint libraries and analysis trees (soldr#3047)":
            # soldr#5798: one-shot content-addressed save on main (both hosted
            # and Dell node runners) gated through dylint_trees_stage so steady-
            # state main pushes upload 0 times and empty/incomplete pairs never save.
            assert "github.ref == 'refs/heads/main'" in if_line, name
            assert "steps.dylint_trees_stage.outputs.staged == 'true'" in if_line, name
            stage_body = _step_body(
                workflow,
                "Stage Dylint libraries and analysis trees for Actions cache save (soldr#5798)",
            )
            stage_if = next(
                line.strip()
                for line in stage_body.splitlines()
                if line.strip().startswith("if:")
            )
            assert "github.ref == 'refs/heads/main'" in stage_if
            assert "steps.dylint_trees.outputs.cache-hit != 'true'" in stage_if
            assert (
                "steps.freshness_dylint_trees.outputs.cache-hit != 'true'" in stage_if
            )
            continue
        if is_restore:
            gate = "FORGE_SEED_ZCCACHE" if "Tier-2" in name else "FORGE_SEED_DYLINT"
        else:
            gate = "FORGE_SAVE_TO_ACTIONS"
        assert f"env.{gate} == '1'" in if_line, name
        assert (env.get(gate) == "1") == (restores if is_restore else saves), name
    for name in FRESHNESS_LOOKUP_STEPS:
        body = _step_body(workflow, name)
        assert "lookup-only: true" in body, name
        assert "env.FORGE_CACHE_MODE == 'node'" in body, name
        assert "github.ref == 'refs/heads/main'" in body, name


# ---------------------------------------------------------------------------
# Golden contract pinning
# ---------------------------------------------------------------------------


def test_golden_contract_keys_are_pinned() -> None:
    mod = _load_script()
    golden = json.loads(GOLDEN_CONTRACT.read_text(encoding="utf-8"))
    assert mod.CONTRACT_VERSION == golden["contract_version"]
    assert list(mod.CONTRACT_ENV_KEYS) == golden["env_keys"]
    assert list(mod.CONTRACT_OUTPUT_KEYS) == golden["output_keys"]


def test_probe_writes_exact_golden_keys_to_env_and_output(tmp_path: Path) -> None:
    mod = _load_script()
    golden = json.loads(GOLDEN_CONTRACT.read_text(encoding="utf-8"))
    github_env = tmp_path / "github-env"
    github_output = tmp_path / "github-output"
    env = {
        "RUNNER_ENVIRONMENT": "github-hosted",
        "RUNNER_NAME": "GitHub Actions 1",
        "GITHUB_EVENT_NAME": "push",
        "GITHUB_ENV": str(github_env),
        "GITHUB_OUTPUT": str(github_output),
    }
    mod.probe(env, "x86_64-unknown-linux-gnu", tmp_path / "rt", tmp_path / "ws")

    env_lines = github_env.read_text(encoding="utf-8").splitlines()
    out_lines = github_output.read_text(encoding="utf-8").splitlines()
    assert [line.split("=", 1)[0] for line in env_lines] == (
        golden["env_keys"] + golden["derived_cache_env_keys"]
    )
    assert [line.split("=", 1)[0] for line in out_lines] == golden["output_keys"]
    _assert_contract_domains(_read_kv(github_env))


# ---------------------------------------------------------------------------
# Probe matrix: leased Dell, PR clone/RO/scratch, fork, legacy JIT, hosted, crash
# ---------------------------------------------------------------------------


def test_trusted_push_on_leased_dell_cold_and_warm(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    mod = _load_script()
    node = tmp_path / "node"
    for name in ("soldr", "zccache", "cargo", "rustup"):
        (node / name).mkdir(parents=True)
    github_env = tmp_path / "github-env"
    github_output = tmp_path / "github-output"
    env = {
        "RUNNER_ENVIRONMENT": "self-hosted",
        "RUNNER_NAME": "dell-e640-dyn-forge-ci-3",
        "RUNNER_LABELS": '["self-hosted","lease-0123456789abcdef01234567"]',
        "FORGE_REPO_CACHE": "1",
        "FORGE_NODE_CACHE": "1",
        "FORGE_NODE_CACHE_TRUST": "trusted",
        "SOLDR_CACHE_DIR": str(node / "soldr"),
        "ZCCACHE_CACHE_DIR": str(node / "zccache"),
        "CARGO_HOME": str(node / "cargo"),
        "RUSTUP_HOME": str(node / "rustup"),
        "GITHUB_EVENT_NAME": "push",
        "GITHUB_ENV": str(github_env),
        "GITHUB_OUTPUT": str(github_output),
    }
    rt, ws = tmp_path / "rt", tmp_path / "ws"
    mod.probe(env, "x86_64-unknown-linux-gnu", rt, ws)
    out = capsys.readouterr().out
    assert "::warning::" not in out

    expected_root = (
        node
        / "zccache"
        / "soldr-host-ci"
        / "x86_64-unknown-linux-gnu"
        / "dell-e640-dyn-forge-ci-3"
        / "host-ci"
    ).resolve()
    assert github_env.read_text(encoding="utf-8").splitlines() == [
        "FORGE_ENV_VERSION=1",
        "FORGE_CI=1",
        "FORGE_LEASED=1",
        "FORGE_TRUST=trusted",
        "FORGE_CACHE_MODE=node",
        f"FORGE_CACHE_ROOT={expected_root}",
        "FORGE_CACHE_WARM=0",
        "FORGE_COOK=on",
        "FORGE_SEED_ZCCACHE=1",
        "FORGE_SEED_DYLINT=1",
        "FORGE_SEED_FROM_ACTIONS=1",
        "FORGE_SAVE_TO_ACTIONS=0",
        "FORGE_REASON=node-runner-slot-trusted",
        f"SOLDR_CACHE_DIR={expected_root}",
        f"ZCCACHE_CACHE_DIR={expected_root / 'cache' / 'zccache'}",
    ]
    _assert_cache_gates(github_env, restores=True, saves=False)

    # Populate both Dylint trees and Tier-2 zccache store, then release with success
    # -> next run is warm for both layers.
    _populate_dylint_workspace(ws)
    assert mod.attach_dylint(rt, ws) is True
    zccache_store = (
        expected_root / "cache" / "zccache" / "daemon-state" / "embedded-v1" / "v1"
    )
    zccache_store.mkdir(parents=True)
    (zccache_store / "index.entries").write_bytes(b"warm")
    mod.release(rt, success=True)

    github_env.write_text("", encoding="utf-8")
    github_output.write_text("", encoding="utf-8")
    mod.probe(env, "x86_64-unknown-linux-gnu", tmp_path / "rt2", tmp_path / "ws2")
    warm_env = _read_kv(github_env)
    assert warm_env["FORGE_CACHE_MODE"] == "node"
    assert warm_env["FORGE_CACHE_WARM"] == "1"
    assert warm_env["FORGE_COOK"] == "on"
    assert warm_env["FORGE_SEED_ZCCACHE"] == "0"
    assert warm_env["FORGE_SEED_DYLINT"] == "0"
    assert warm_env["FORGE_SEED_FROM_ACTIONS"] == "0"
    assert warm_env["FORGE_SAVE_TO_ACTIONS"] == "0"
    _assert_cache_gates(github_env, restores=False, saves=False)


def test_same_repo_pr_with_writable_zccache_clone_uses_node_mode(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    """soldr#4618: internal PR with private writable zccache clone."""
    mod = _load_script()
    clone = tmp_path / "zccache-clone"
    clone.mkdir()
    github_env = tmp_path / "github-env"
    event = tmp_path / "event.json"
    event.write_text(
        json.dumps(
            {
                "repository": {"full_name": "forge-ci/soldr"},
                "pull_request": {"head": {"repo": {"full_name": "forge-ci/soldr"}}},
            }
        ),
        encoding="utf-8",
    )
    env = {
        "RUNNER_ENVIRONMENT": "self-hosted",
        "RUNNER_NAME": "dell-e640-dyn-forge-ci-4",
        "RUNNER_LABELS": "self-hosted,lease:abc123",
        "FORGE_NODE_CACHE_TRUST": "internal",
        "FORGE_NODE_CACHE_RO_SOLDR": str(tmp_path / "ro-soldr"),
        "FORGE_NODE_CACHE_RO_CARGO": str(tmp_path / "ro-cargo"),
        "FORGE_NODE_CACHE_RO_RUSTUP": str(tmp_path / "ro-rustup"),
        "FORGE_NODE_CACHE_DISABLED_REASON": "readonly:soldr,readonly:cargo,readonly:rustup",
        "ZCCACHE_CACHE_DIR": str(clone),
        "GITHUB_EVENT_NAME": "pull_request",
        "GITHUB_REPOSITORY": "forge-ci/soldr",
        "GITHUB_EVENT_PATH": str(event),
        "GITHUB_ENV": str(github_env),
    }
    rt, ws = tmp_path / "rt", tmp_path / "ws"
    mod.probe(env, "x86_64-unknown-linux-gnu", rt, ws)
    assert "::warning::" not in capsys.readouterr().out

    got = _read_kv(github_env)
    expected_root = (
        clone.resolve()
        / "soldr-host-ci"
        / "x86_64-unknown-linux-gnu"
        / "dell-e640-dyn-forge-ci-4"
        / "host-ci"
    )
    assert got["FORGE_CI"] == "1"
    assert got["FORGE_LEASED"] == "1"
    assert got["FORGE_TRUST"] == "internal"
    assert got["FORGE_CACHE_MODE"] == "node"
    assert got["FORGE_CACHE_ROOT"] == str(expected_root)
    assert got["FORGE_COOK"] == "on"
    assert got["FORGE_SEED_FROM_ACTIONS"] == "1"
    assert got["FORGE_SAVE_TO_ACTIONS"] == "0"
    assert got["SOLDR_CACHE_DIR"] == str(expected_root)
    assert got["ZCCACHE_CACHE_DIR"] == str(expected_root / "cache" / "zccache")
    mod.release(rt, success=True)


def test_same_repo_pr_read_only_and_pr_scratch_use_actions_mode(
    tmp_path: Path,
) -> None:
    mod = _load_script()
    scratch = tmp_path / "pr-scratch"
    scratch.mkdir()
    github_env = tmp_path / "github-env"
    env = {
        "RUNNER_ENVIRONMENT": "self-hosted",
        "RUNNER_NAME": "dell-e640-dyn-forge-ci-5",
        "FORGE_REPO_CACHE": "1",
        "FORGE_NODE_CACHE_TRUST": "internal",
        "FORGE_NODE_CACHE_PR_SCRATCH": str(scratch),
        "FORGE_NODE_CACHE_RO_SOLDR": str(tmp_path / "ro-soldr"),
        "GITHUB_EVENT_NAME": "pull_request",
        "GITHUB_ENV": str(github_env),
    }
    rt, ws = tmp_path / "rt", tmp_path / "ws"
    mod.probe(env, "x86_64-unknown-linux-gnu", rt, ws)
    got = _read_kv(github_env)
    expected_root = scratch.resolve() / ".soldr-host-ci" / "x86_64-unknown-linux-gnu"
    assert got["FORGE_CI"] == "1"
    assert got["FORGE_LEASED"] == "1"
    assert got["FORGE_TRUST"] == "internal"
    assert got["FORGE_CACHE_MODE"] == "actions"
    assert got["FORGE_CACHE_ROOT"] == str(expected_root)
    assert got["FORGE_COOK"] == "off"
    assert got["FORGE_SEED_FROM_ACTIONS"] == "1"
    assert got["FORGE_SAVE_TO_ACTIONS"] == "0"
    # Release removes the fallback domain on scratch.
    mod.release(rt)
    assert not expected_root.exists()


@pytest.mark.parametrize(
    "shape",
    [
        "zccache-missing",
        "zccache-not-a-dir",
        "no-trust-class",
        "unknown-trust-class",
        "untrusted-class",
    ],
)
def test_pr_without_usable_zccache_clone_falls_back_to_actions(
    tmp_path: Path, shape: str
) -> None:
    mod = _load_script()
    clone = tmp_path / "zccache-clone"
    clone.mkdir()
    github_env = tmp_path / "github-env"
    env: dict[str, str] = {
        "RUNNER_ENVIRONMENT": "self-hosted",
        "RUNNER_NAME": "dell-e640-dyn-forge-ci-6",
        "FORGE_REPO_CACHE": "1",
        "FORGE_NODE_CACHE_TRUST": "internal",
        "ZCCACHE_CACHE_DIR": str(clone),
        "GITHUB_EVENT_NAME": "pull_request",
        "GITHUB_ENV": str(github_env),
        "RUNNER_WORKSPACE": str(tmp_path / "rws"),
    }
    if shape == "zccache-missing":
        del env["ZCCACHE_CACHE_DIR"]
    elif shape == "zccache-not-a-dir":
        env["ZCCACHE_CACHE_DIR"] = str(tmp_path / "absent")
    elif shape == "no-trust-class":
        del env["FORGE_NODE_CACHE_TRUST"]
    elif shape == "unknown-trust-class":
        env["FORGE_NODE_CACHE_TRUST"] = "untrusted"
    else:
        env["FORGE_NODE_CACHE_TRUST"] = "fork"

    mod.probe(env, "x", tmp_path / "rt", tmp_path / "ws")
    got = _read_kv(github_env)
    assert got["FORGE_CACHE_MODE"] == "actions"
    assert got["FORGE_COOK"] == "off"
    assert got["FORGE_SEED_FROM_ACTIONS"] == "1"
    assert got["FORGE_SAVE_TO_ACTIONS"] == "0"
    assert not (clone / "soldr-host-ci").exists()


def test_fork_pr_never_uses_node_cache_or_saves(tmp_path: Path) -> None:
    mod = _load_script()
    event = tmp_path / "event.json"
    event.write_text(
        json.dumps(
            {
                "repository": {"full_name": "forge-ci/soldr"},
                "pull_request": {"head": {"repo": {"full_name": "outsider/soldr"}}},
            }
        ),
        encoding="utf-8",
    )
    github_env = tmp_path / "github-env"
    env = {
        "RUNNER_ENVIRONMENT": "github-hosted",
        "RUNNER_NAME": "GitHub Actions 4",
        "GITHUB_EVENT_NAME": "pull_request",
        "GITHUB_REPOSITORY": "forge-ci/soldr",
        "GITHUB_EVENT_PATH": str(event),
        "GITHUB_ENV": str(github_env),
        "RUNNER_WORKSPACE": str(tmp_path / "rws"),
    }
    mod.probe(env, "x86_64-unknown-linux-gnu", tmp_path / "rt", tmp_path / "ws")
    got = _read_kv(github_env)
    assert got["FORGE_CI"] == "0"
    assert got["FORGE_LEASED"] == "0"
    assert got["FORGE_TRUST"] == "fork"
    assert got["FORGE_CACHE_MODE"] == "actions"
    assert got["FORGE_COOK"] == "off"
    assert got["FORGE_SEED_FROM_ACTIONS"] == "1"
    assert got["FORGE_SAVE_TO_ACTIONS"] == "0"
    assert got["FORGE_REASON"] == "fork-pr"


@pytest.mark.parametrize(
    "fork_signal",
    ["dell-fork-flag", "pull-request-target", "corrupt-event-json", "missing-base"],
)
def test_fork_signals_fail_closed_even_on_dell_with_node_cache(
    tmp_path: Path, fork_signal: str
) -> None:
    mod = _load_script()
    node = tmp_path / "node"
    for name in ("soldr", "zccache", "cargo", "rustup"):
        (node / name).mkdir(parents=True)
    github_env = tmp_path / "github-env"
    env = {
        "RUNNER_ENVIRONMENT": "self-hosted",
        "RUNNER_NAME": "dell-e640-7",
        "FORGE_REPO_CACHE": "1",
        "FORGE_NODE_CACHE": "1",
        "SOLDR_CACHE_DIR": str(node / "soldr"),
        "ZCCACHE_CACHE_DIR": str(node / "zccache"),
        "CARGO_HOME": str(node / "cargo"),
        "RUSTUP_HOME": str(node / "rustup"),
        "RUNNER_WORKSPACE": str(tmp_path / "rws"),
        "GITHUB_ENV": str(github_env),
    }
    if fork_signal == "dell-fork-flag":
        env["FORGE_PR_IS_FORK"] = "1"
    elif fork_signal == "pull-request-target":
        env["GITHUB_EVENT_NAME"] = "pull_request_target"
    elif fork_signal == "corrupt-event-json":
        bad = tmp_path / "bad.json"
        bad.write_text("{not-json", encoding="utf-8")
        env["GITHUB_EVENT_NAME"] = "pull_request"
        env["GITHUB_EVENT_PATH"] = str(bad)
    else:
        missing_base = tmp_path / "missing-base.json"
        missing_base.write_text(
            json.dumps({"pull_request": {"head": {"repo": {"full_name": "a/b"}}}}),
            encoding="utf-8",
        )
        env["GITHUB_EVENT_NAME"] = "pull_request"
        env["GITHUB_EVENT_PATH"] = str(missing_base)

    mod.probe(env, "x86_64-unknown-linux-gnu", tmp_path / "rt", tmp_path / "ws")
    got = _read_kv(github_env)
    assert got["FORGE_TRUST"] == "fork"
    assert got["FORGE_CACHE_MODE"] == "actions"
    assert got["FORGE_COOK"] == "off"
    assert got["FORGE_SAVE_TO_ACTIONS"] == "0"


def test_cache_disable_sets_mode_none(tmp_path: Path) -> None:
    mod = _load_script()
    github_env = tmp_path / "github-env"
    env = {
        "RUNNER_ENVIRONMENT": "github-hosted",
        "FORGE_CACHE_DISABLE": "1",
        "GITHUB_EVENT_NAME": "push",
        "GITHUB_ENV": str(github_env),
    }
    contract = mod.probe(env, "x", tmp_path / "rt", tmp_path / "ws")
    assert contract.cache_mode is mod.CacheMode.NONE
    assert contract.cook is mod.CookMode.OFF
    assert contract.seed_from_actions is False
    assert contract.save_to_actions is False
    assert contract.reason == "cache-disabled"
    _assert_contract_domains(_read_kv(github_env))


def test_legacy_jit_dell_without_lease_warns_loudly(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    mod = _load_script()
    node = tmp_path / "node"
    for name in ("soldr", "zccache", "cargo", "rustup"):
        (node / name).mkdir(parents=True)
    github_env = tmp_path / "github-env"
    env = {
        "RUNNER_ENVIRONMENT": "self-hosted",
        "RUNNER_NAME": "dell-jw22zc3-dyn-forge-ci-10",
        "FORGE_NODE_CACHE": "1",
        "FORGE_NODE_CACHE_TRUST": "trusted",
        "FORGE_REPO_CACHE_SKIPPED": "no-lease",
        "SOLDR_CACHE_DIR": str(node / "soldr"),
        "ZCCACHE_CACHE_DIR": str(node / "zccache"),
        "CARGO_HOME": str(node / "cargo"),
        "RUSTUP_HOME": str(node / "rustup"),
        "GITHUB_EVENT_NAME": "push",
        "GITHUB_ENV": str(github_env),
    }
    mod.probe(env, "x86_64-unknown-linux-gnu", tmp_path / "rt", tmp_path / "ws")
    stdout = capsys.readouterr().out
    assert "::warning::" in stdout
    assert "legacy-jit-no-lease" in stdout

    got = _read_kv(github_env)
    assert got["FORGE_CI"] == "1"
    assert got["FORGE_LEASED"] == "0"
    assert got["FORGE_TRUST"] == "trusted"
    assert got["FORGE_CACHE_MODE"] == "node"
    assert got["FORGE_COOK"] == "on"
    assert "legacy-jit-no-lease" in got["FORGE_REASON"]


def test_hosted_main_push_uses_actions_cache_with_cook_off(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    mod = _load_script()
    github_env = tmp_path / "github-env"
    env = {
        "RUNNER_ENVIRONMENT": "github-hosted",
        "RUNNER_NAME": "GitHub Actions 99",
        "RUNNER_WORKSPACE": str(tmp_path / "rws"),
        "GITHUB_EVENT_NAME": "push",
        "GITHUB_ENV": str(github_env),
    }
    mod.probe(env, "x86_64-unknown-linux-gnu", tmp_path / "rt", tmp_path / "ws")
    assert "::warning::" not in capsys.readouterr().out
    expected_root = (
        tmp_path / "rws" / ".soldr-host-ci" / "x86_64-unknown-linux-gnu"
    ).resolve()
    assert github_env.read_text(encoding="utf-8").splitlines() == [
        "FORGE_ENV_VERSION=1",
        "FORGE_CI=0",
        "FORGE_LEASED=0",
        "FORGE_TRUST=hosted",
        "FORGE_CACHE_MODE=actions",
        f"FORGE_CACHE_ROOT={expected_root}",
        "FORGE_CACHE_WARM=0",
        "FORGE_COOK=off",
        "FORGE_SEED_ZCCACHE=1",
        "FORGE_SEED_DYLINT=1",
        "FORGE_SEED_FROM_ACTIONS=1",
        "FORGE_SAVE_TO_ACTIONS=1",
        "FORGE_REASON=hosted-github",
        f"SOLDR_CACHE_DIR={expected_root}",
        f"ZCCACHE_CACHE_DIR={expected_root / 'cache' / 'zccache'}",
    ]
    _assert_cache_gates(github_env, restores=True, saves=True)


def test_probe_crash_falls_back_to_hosted_safe_contract(
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
) -> None:
    mod = _load_script()
    github_env = tmp_path / "github-env"

    def explode(*_args: object, **_kwargs: object) -> NoReturn:
        raise RuntimeError("boom during probe")

    env = {
        "RUNNER_ENVIRONMENT": "self-hosted",
        "RUNNER_NAME": "dell-e640-1",
        "FORGE_NODE_CACHE": "1",
        "SOLDR_CACHE_DIR": str(tmp_path / "node"),
        "GITHUB_ENV": str(github_env),
    }
    contract = mod.probe(
        env,
        "x86_64-unknown-linux-gnu",
        tmp_path / "rt",
        tmp_path / "ws",
        file_ops=dataclasses.replace(mod.FileOps(), acquire_node_slot=explode),
    )
    stdout = capsys.readouterr().out
    assert "::warning::" in stdout
    assert "boom during probe" in stdout
    assert contract.forge_ci is False
    assert contract.leased is False
    assert contract.trust is mod.Trust.HOSTED
    assert contract.cache_mode is mod.CacheMode.ACTIONS
    assert contract.cook is mod.CookMode.OFF
    assert contract.save_to_actions is False
    assert contract.reason == "probe-error:RuntimeError"

    got = _read_kv(github_env)
    assert got["FORGE_CI"] == "0"
    assert got["FORGE_CACHE_MODE"] == "actions"
    assert got["FORGE_COOK"] == "off"
    assert got["FORGE_REASON"] == "probe-error:RuntimeError"
    _assert_contract_domains(got)


def test_probe_symlinked_fallback_root_degrades_to_none_without_crashing(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    mod = _load_script()
    rt = tmp_path / "rt"
    real_dir = tmp_path / "real"
    real_dir.mkdir()
    fallback_parent = rt / "soldr-host-ci"
    fallback_parent.mkdir(parents=True)
    (fallback_parent / "x").symlink_to(real_dir, target_is_directory=True)
    github_env = tmp_path / "github-env"
    env = {
        "RUNNER_ENVIRONMENT": "github-hosted",
        "GITHUB_ENV": str(github_env),
    }
    contract = mod.probe(env, "x", rt, tmp_path / "ws")
    assert "::warning::" in capsys.readouterr().out
    assert contract.cache_mode is mod.CacheMode.NONE
    assert contract.cache_root == ""
    assert contract.seed_from_actions is False
    assert contract.save_to_actions is False
    assert contract.reason == "probe-error:ValueError"
    _assert_contract_domains(_read_kv(github_env))


def test_unknown_upstream_forge_env_version_emits_warning(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    mod = _load_script()
    github_env = tmp_path / "github-env"
    env = {
        "FORGE_ENV_VERSION": "99",
        "RUNNER_ENVIRONMENT": "github-hosted",
        "GITHUB_ENV": str(github_env),
    }
    mod.probe(env, "x", tmp_path / "rt", tmp_path / "ws")
    stdout = capsys.readouterr().out
    assert "::warning::" in stdout
    assert "FORGE_ENV_VERSION='99'" in stdout
    assert _read_kv(github_env)["FORGE_ENV_VERSION"] == "1"


# ---------------------------------------------------------------------------
# Ported node-cache slot, mountinfo, Dylint (#4661), staging, freshness, scope
# ---------------------------------------------------------------------------


def test_legacy_shared_soldr_root_leases_slots_and_falls_back_when_busy(
    tmp_path: Path,
) -> None:
    mod = _load_script()
    shared_node = tmp_path / "node"
    shared_node.mkdir()
    for i in range(mod.SLOTS):
        gh_env = tmp_path / f"env-{i}"
        env = {
            "FORGE_NODE_CACHE": "1",
            "SOLDR_CACHE_DIR": str(shared_node),
            "GITHUB_ENV": str(gh_env),
        }
        contract = mod.probe(env, "x", tmp_path / f"rt{i}", tmp_path / f"ws{i}")
        assert contract.cache_mode is mod.CacheMode.NODE
        assert Path(contract.cache_root).parent.name == f"slot-{i}"

    # All 4 slots busy -> falls back to actions/cache workspace domain.
    late_env_file = tmp_path / "late-env"
    late_env = {
        "FORGE_NODE_CACHE": "1",
        "SOLDR_CACHE_DIR": str(shared_node),
        "RUNNER_WORKSPACE": str(tmp_path / "runner-workspace"),
        "GITHUB_ENV": str(late_env_file),
    }
    late = mod.probe(late_env, "x", tmp_path / "late", tmp_path / "wsl")
    assert late.cache_mode is mod.CacheMode.ACTIONS
    assert late.cook is mod.CookMode.OFF
    assert "slots-busy" in late.reason
    root = tmp_path / "runner-workspace" / ".soldr-host-ci" / "x"
    assert Path(late.cache_root) == root
    _assert_cache_gates(late_env_file, restores=True, saves=True)

    (root / "cache-object").touch()
    mod.release(tmp_path / "late")
    assert not root.exists()
    assert not (tmp_path / "late" / mod.FALLBACK_STATE_FILE).exists()

    # Releasing slot-0 makes it available again.
    mod.release(tmp_path / "rt0")
    reused_env_file = tmp_path / "reused-env"
    reused = mod.probe(
        {
            "FORGE_NODE_CACHE": "1",
            "SOLDR_CACHE_DIR": str(shared_node),
            "GITHUB_ENV": str(reused_env_file),
        },
        "x",
        tmp_path / "rt-reused",
        tmp_path / "ws-reused",
    )
    assert reused.cache_mode is mod.CacheMode.NODE
    assert Path(reused.cache_root).parent.name == "slot-0"


@pytest.mark.skipif(sys.platform != "linux", reason="Linux mountinfo paths")
def test_workspace_fallback_uses_deepest_mount_and_skips_tmpfs(
    tmp_path: Path,
) -> None:
    mod = _load_script()
    runner_workspace = tmp_path / "runner work"
    workspace_parent = tmp_path / "workspace"
    runner_temp = tmp_path / "temp"
    github_env = tmp_path / "github-env"
    mountinfo = tmp_path / "mountinfo"
    mounts = [
        "1 0 0:1 / / rw - overlay overlay rw",
        rf"2 1 0:2 / {tmp_path}/runner\040work rw - tmpfs tmpfs rw",
    ]
    mountinfo.write_text("\n".join(mounts), encoding="utf-8")
    env = {
        "RUNNER_ENVIRONMENT": "github-hosted",
        "RUNNER_WORKSPACE": str(runner_workspace),
        "GITHUB_WORKSPACE": str(workspace_parent / "repo"),
        "GITHUB_ENV": str(github_env),
    }
    contract = mod.probe(
        env, "x", runner_temp, tmp_path / "ws", mountinfo_path=mountinfo
    )
    root = workspace_parent / ".soldr-host-ci" / "x"
    assert Path(contract.cache_root) == root
    mod.release(runner_temp)
    assert not root.exists()

    mounts.append(f"3 1 0:3 / {workspace_parent} rw - tmpfs tmpfs rw")
    mountinfo.write_text("\n".join(mounts), encoding="utf-8")
    github_env.write_text("", encoding="utf-8")
    contract2 = mod.probe(
        env, "x", runner_temp, tmp_path / "ws", mountinfo_path=mountinfo
    )
    assert Path(contract2.cache_root) == runner_temp / "soldr-host-ci" / "x"


def test_select_reexports_cache_root_after_setup_soldr(tmp_path: Path) -> None:
    mod = _load_script()
    rt, ws = tmp_path / "runner-temp", tmp_path / "workspace"
    node = tmp_path / "node"
    for name in ("soldr", "zccache", "cargo", "rustup"):
        (node / name).mkdir(parents=True)
    github_env = tmp_path / "github-env"
    env = {
        "FORGE_NODE_CACHE": "1",
        "SOLDR_CACHE_DIR": str(node / "soldr"),
        "ZCCACHE_CACHE_DIR": str(node / "zccache"),
        "CARGO_HOME": str(node / "cargo"),
        "RUSTUP_HOME": str(node / "rustup"),
        "GITHUB_ENV": str(github_env),
    }
    contract = mod.probe(env, "x", rt, ws)
    root = Path(contract.cache_root)
    assert (
        root
        == (node / "zccache" / "soldr-host-ci" / "x" / "local" / "host-ci").resolve()
    )
    assert root.is_dir() and not root.is_symlink()

    # Simulate setup-soldr overwriting SOLDR_CACHE_DIR / ZCCACHE_CACHE_DIR.
    post_setup_env = {
        "FORGE_CACHE_ROOT": str(root),
        "FORGE_CACHE_MODE": "node",
        "SOLDR_CACHE_DIR": str(rt / "setup-soldr-soldr"),
        "ZCCACHE_CACHE_DIR": str(rt / "setup-soldr-soldr/cache/zccache"),
        "GITHUB_ENV": str(github_env),
    }
    github_env.write_text("", encoding="utf-8")
    selected = mod.select(post_setup_env)
    assert selected == root
    assert github_env.read_text(encoding="utf-8").splitlines() == [
        f"SOLDR_CACHE_DIR={root}",
        f"ZCCACHE_CACHE_DIR={root / 'cache' / 'zccache'}",
    ]


def test_runner_temp_cannot_claim_a_persistent_slot(tmp_path: Path) -> None:
    mod = _load_script()
    rt = tmp_path / "runner-temp"
    github_env = tmp_path / "github-env"
    env = {
        "FORGE_NODE_CACHE": "1",
        "SOLDR_CACHE_DIR": str(rt / "setup-soldr-soldr"),
        "ZCCACHE_CACHE_DIR": str(rt / "setup-soldr-soldr/cache/zccache"),
        "CARGO_HOME": str(tmp_path / "cargo"),
        "RUSTUP_HOME": str(tmp_path / "rustup"),
        "GITHUB_ENV": str(github_env),
    }
    contract = mod.probe(env, "x", rt, tmp_path / "ws")
    assert contract.cache_mode is mod.CacheMode.ACTIONS
    assert not (rt / mod.STATE_FILE).exists()


@dataclass(frozen=True)
class RestoredDylint:
    runner_temp: Path
    workspace: Path
    source: Path
    destination: Path


@pytest.fixture
def restored_dylint(tmp_path: Path) -> RestoredDylint:
    runner_temp = tmp_path / "rt"
    runner_temp.mkdir()
    slot = tmp_path / "slot"
    (runner_temp / "forge-node-cache-slot").write_text(str(slot), encoding="utf-8")
    workspace = tmp_path / "ws"
    restored = workspace / "target" / "dylint" / "libraries"
    dest = slot / "dylint-trees" / "libraries"
    for tree in ("libraries", "target"):
        for base, content in (
            (workspace / "target" / "dylint" / tree, "new"),
            (slot / "dylint-trees" / tree, "old"),
        ):
            (base / "out").mkdir(parents=True)
            (base / "out" / "artifact.o").write_text(content, encoding="utf-8")
    (dest / "stale").touch()
    return RestoredDylint(runner_temp, workspace, restored, dest)


@pytest.mark.parametrize("read_only_dir", [False, True], ids=["file", "directory"])
def test_attach_replaces_read_only_slot_tree(
    restored_dylint: RestoredDylint, read_only_dir: bool
) -> None:
    restored, dest = restored_dylint.source, restored_dylint.destination
    (dest / "out" / "artifact.o").chmod(0o444)
    if read_only_dir:
        (dest / "out").chmod(0o555)
        dest.chmod(0o555)

    _load_script().attach_dylint(restored_dylint.runner_temp, restored_dylint.workspace)

    assert restored.is_symlink() and restored.resolve() == dest
    assert (restored / "out" / "artifact.o").read_text(encoding="utf-8") == "new"
    assert not (dest / "stale").exists()
    assert {path.name for path in dest.parent.iterdir()} == {"libraries", "target"}


@pytest.mark.parametrize("existing_slot", [True, False], ids=["warm", "cold"])
def test_attach_interrupted_copy_leaves_slot_intact(
    restored_dylint: RestoredDylint,
    existing_slot: bool,
    capsys: pytest.CaptureFixture[str],
) -> None:
    restored, dest = restored_dylint.source, restored_dylint.destination
    mod = _load_script()
    if not existing_slot:
        mod.shutil.rmtree(dest)

    def interrupted_copy(src: Path, staging: Path, **_kwargs: object) -> None:
        assert src == restored
        staging.mkdir(exist_ok=True)
        (staging / "partial").touch()
        raise InterruptedError("interrupted restore")

    assert (
        mod.main(
            [
                "attach",
                "--layer",
                "dylint-trees",
                "--runner-temp",
                str(restored_dylint.runner_temp),
                "--workspace",
                str(restored_dylint.workspace),
            ],
            file_ops=dataclasses.replace(mod.FileOps(), copytree=interrupted_copy),
        )
        == 0
    )

    assert "::warning::" in capsys.readouterr().out
    assert not restored.is_symlink()
    assert (restored / "out" / "artifact.o").read_text(encoding="utf-8") == "new"
    assert not any(path.name.startswith(".") for path in dest.parent.iterdir())
    if existing_slot:
        assert (dest / "out" / "artifact.o").read_text(encoding="utf-8") == "old"
        assert not (dest / "partial").exists()
    else:
        assert not dest.exists()


def test_attach_failed_promotion_restores_old_slot_tree(
    restored_dylint: RestoredDylint,
    capsys: pytest.CaptureFixture[str],
) -> None:
    restored, dest = restored_dylint.source, restored_dylint.destination
    mod = _load_script()
    rename = Path.rename

    def fail_promotion(path: Path, target: Path) -> Path:
        if path.name.endswith(".incoming"):
            assert not dest.exists()
            raise PermissionError("could not promote staged tree")
        return rename(path, target)

    mod.attach_dylint(
        restored_dylint.runner_temp,
        restored_dylint.workspace,
        file_ops=dataclasses.replace(mod.FileOps(), rename=fail_promotion),
    )

    assert "::warning::" in capsys.readouterr().out
    assert (dest / "out" / "artifact.o").read_text(encoding="utf-8") == "old"
    assert (dest / "stale").is_file()
    assert not restored.is_symlink()
    mod.release(restored_dylint.runner_temp, success=True)
    assert not (dest.parent.parent / mod.WARM).exists()


def test_incomplete_dylint_pair_is_dropped_and_never_sealed(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    """soldr#4661: libraries populated with empty target must never seal or attach."""
    mod = _load_script()
    github_env = tmp_path / "github-env"
    node = tmp_path / "node"
    node.mkdir()
    env = {
        "FORGE_NODE_CACHE": "1",
        "SOLDR_CACHE_DIR": str(node),
        "GITHUB_ENV": str(github_env),
    }
    rt, ws = tmp_path / "rt", tmp_path / "ws"
    contract = mod.probe(env, "x", rt, ws)
    slot = Path(contract.cache_root).parent

    # Only libraries is populated; target has an empty nested toolchain dir.
    libs = ws / "target" / "dylint" / "libraries" / "nightly"
    libs.mkdir(parents=True)
    (libs / "liblint.so").write_bytes(b"elf")
    (ws / "target" / "dylint" / "target" / "nightly-2026-08-15-x86_64").mkdir(
        parents=True
    )

    assert mod.attach_dylint(rt, ws) is True
    # Both slot dirs are dropped to empty instead of keeping an asymmetric pair.
    assert list((slot / "dylint-trees" / "libraries").iterdir()) == []
    assert list((slot / "dylint-trees" / "target").iterdir()) == []

    # Even if libraries gets populated during the build while target only has
    # an empty nested directory, release(success=True) refuses to write .warm.
    (slot / "dylint-trees" / "libraries" / "stale.so").write_bytes(b"elf")
    (slot / "dylint-trees" / "target" / "empty-subdir").mkdir()
    mod.release(rt, success=True)
    assert "::warning::" in capsys.readouterr().out
    assert not (slot / mod.WARM).exists()


def test_release_failure_never_seals_populated_dylint_pair(tmp_path: Path) -> None:
    mod = _load_script()
    node = tmp_path / "node"
    node.mkdir()
    rt, ws = tmp_path / "rt", tmp_path / "ws"
    contract = mod.probe(
        {
            "FORGE_NODE_CACHE": "1",
            "SOLDR_CACHE_DIR": str(node),
            "GITHUB_ENV": str(tmp_path / "github-env"),
        },
        "x",
        rt,
        ws,
    )
    slot = Path(contract.cache_root).parent
    _populate_dylint_workspace(ws)
    assert mod.attach_dylint(rt, ws) is True
    mod.release(rt, success=False)
    assert not (slot / mod.WARM).exists()


def test_partial_dylint_tree_mutation_is_a_cold_miss(tmp_path: Path) -> None:
    mod = _load_script()
    github_env = tmp_path / "github-env"
    node = tmp_path / "node"
    node.mkdir()
    env = {
        "FORGE_NODE_CACHE": "1",
        "SOLDR_CACHE_DIR": str(node),
        "GITHUB_ENV": str(github_env),
    }
    rt, ws = tmp_path / "rt", tmp_path / "ws"
    contract = mod.probe(env, "x", rt, ws)
    slot = Path(contract.cache_root).parent
    _populate_dylint_workspace(ws)
    mod.attach_dylint(rt, ws)
    deps = slot / "dylint-trees" / "target" / "debug" / "deps"
    deps.mkdir(parents=True)
    dependency = deps / "libonce_cell.rmeta"
    dependency.write_bytes(b"metadata")
    sibling = deps / "libproc_macro2.rlib"
    sibling.write_bytes(b"library")
    mod.release(rt, success=True)
    assert (slot / mod.WARM).is_file()
    dependency.unlink()

    github_env.write_text("", encoding="utf-8")
    next_ws = tmp_path / "next-ws"
    next_contract = mod.probe(env, "x", rt, next_ws)
    assert next_contract.cache_warm is False
    assert next_contract.seed_from_actions is True
    assert not (slot / mod.WARM).exists()
    assert not (next_ws / "target" / "dylint" / "target").is_symlink()

    # If Actions also misses, the compiler must see an empty tree.
    mod.attach_dylint(rt, next_ws)
    assert not sibling.exists()
    assert (next_ws / "target" / "dylint" / "target").is_dir()


def test_relative_actions_cache_stage_and_attach_roundtrip(tmp_path: Path) -> None:
    mod = _load_script()
    ws = tmp_path / "workspace"
    cache_dir = tmp_path / "soldr-cache"
    ws.mkdir()
    cache_dir.mkdir()

    tier2_stage = ws / mod.ACTIONS_CACHE_STAGE_ROOT / "zccache-daemon-state" / "v1"
    tier2_stage.mkdir(parents=True)
    (tier2_stage / "obj.zst").write_text("cached-bytes", encoding="utf-8")

    assert mod.attach_restored(ws, cache_dir, "tier-2") is True
    assert not (ws / mod.ACTIONS_CACHE_STAGE_ROOT).exists()
    assert not cache_dir.is_symlink()
    assert (
        cache_dir / "cache" / "zccache" / "daemon-state" / "v1" / "obj.zst"
    ).read_text(encoding="utf-8") == "cached-bytes"

    assert mod.stage_save(ws, cache_dir, "tier-2") is True
    assert (
        ws / mod.ACTIONS_CACHE_STAGE_ROOT / "zccache-daemon-state" / "v1" / "obj.zst"
    ).read_text(encoding="utf-8") == "cached-bytes"
    assert mod.main(["stage", "--cleanup", "--workspace", str(ws)]) == 0
    assert not (ws / mod.ACTIONS_CACHE_STAGE_ROOT).exists()

    # Dylint driver layer roundtrip (drivers + prepared).
    for rel, content in (("drivers/bin", "drv"), ("prepared/v1", "ok")):
        p = ws / mod.ACTIONS_CACHE_STAGE_ROOT / "dylint" / rel
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text(content, encoding="utf-8")
    assert mod.attach_restored(ws, cache_dir, "dylint-driver") is True
    assert (cache_dir / "dylint" / "drivers" / "bin").read_text("utf-8") == "drv"
    assert (cache_dir / "dylint" / "prepared" / "v1").read_text("utf-8") == "ok"
    assert mod.stage_save(ws, cache_dir, "dylint-driver") is True
    assert (ws / mod.ACTIONS_CACHE_STAGE_ROOT / "dylint" / "drivers" / "bin").read_text(
        "utf-8"
    ) == "drv"
    mod.cleanup_stage(ws)
    assert not (ws / mod.ACTIONS_CACHE_STAGE_ROOT).exists()

    link_cache = tmp_path / "linked-cache"
    link_cache.symlink_to(cache_dir, target_is_directory=True)
    with pytest.raises(ValueError, match="symlink"):
        mod.attach_restored(ws, link_cache, "tier-2")


def test_cancelled_job_with_populated_zccache_store_does_not_reseed_zccache(
    tmp_path: Path,
) -> None:
    """soldr#4741: Tier-2 zccache warmth is independent of Dylint .warm."""
    mod = _load_script()
    node = tmp_path / "node"
    for name in ("soldr", "zccache", "cargo", "rustup"):
        (node / name).mkdir(parents=True)
    github_env = tmp_path / "github-env"
    env = {
        "RUNNER_ENVIRONMENT": "self-hosted",
        "RUNNER_NAME": "dell-jw22zc3-dyn-forge-ci-1",
        "RUNNER_LABELS": '["self-hosted","lease-0123456789abcdef"]',
        "FORGE_REPO_CACHE": "1",
        "FORGE_NODE_CACHE": "1",
        "FORGE_NODE_CACHE_TRUST": "trusted",
        "SOLDR_CACHE_DIR": str(node / "soldr"),
        "ZCCACHE_CACHE_DIR": str(node / "zccache"),
        "CARGO_HOME": str(node / "cargo"),
        "RUSTUP_HOME": str(node / "rustup"),
        "GITHUB_EVENT_NAME": "push",
        "GITHUB_ENV": str(github_env),
    }
    rt1, ws1 = tmp_path / "rt1", tmp_path / "ws1"
    contract1 = mod.probe(env, "x86_64-unknown-linux-gnu", rt1, ws1)
    assert contract1.cache_mode is mod.CacheMode.NODE
    assert contract1.seed_zccache is True
    assert contract1.seed_dylint is True

    # Simulate zccache populating daemon-state during the job, then job cancelled
    # without Dylint .warm ever being sealed.
    store = Path(contract1.cache_root) / "cache" / "zccache" / "daemon-state"
    (store / "embedded-v1" / "v1.15.29").mkdir(parents=True)
    (store / "embedded-v1" / "v1.15.29" / "index.entries").write_bytes(b"warm-index")
    mod.release(rt1, success=False)

    github_env.write_text("", encoding="utf-8")
    rt2, ws2 = tmp_path / "rt2", tmp_path / "ws2"
    contract2 = mod.probe(env, "x86_64-unknown-linux-gnu", rt2, ws2)
    got = _read_kv(github_env)
    assert contract2.cache_mode is mod.CacheMode.NODE
    assert contract2.seed_zccache is False
    assert contract2.seed_dylint is True
    assert contract2.seed_from_actions is True
    assert got["FORGE_SEED_ZCCACHE"] == "0"
    assert got["FORGE_SEED_DYLINT"] == "1"
    assert got["FORGE_SEED_FROM_ACTIONS"] == "1"


def test_cancelled_job_preserves_valid_dylint_warm_seal(tmp_path: Path) -> None:
    """soldr#4741: a cancelled/timed-out job preserves .warm if Dylint trees are intact."""
    mod = _load_script()
    node = tmp_path / "node"
    for name in ("soldr", "zccache", "cargo", "rustup"):
        (node / name).mkdir(parents=True)
    github_env = tmp_path / "github-env"
    env = {
        "RUNNER_ENVIRONMENT": "self-hosted",
        "RUNNER_NAME": "dell-jw22zc3-dyn-forge-ci-2",
        "RUNNER_LABELS": '["self-hosted","lease-0123456789abcdef"]',
        "FORGE_REPO_CACHE": "1",
        "FORGE_NODE_CACHE": "1",
        "FORGE_NODE_CACHE_TRUST": "trusted",
        "SOLDR_CACHE_DIR": str(node / "soldr"),
        "ZCCACHE_CACHE_DIR": str(node / "zccache"),
        "CARGO_HOME": str(node / "cargo"),
        "RUSTUP_HOME": str(node / "rustup"),
        "GITHUB_EVENT_NAME": "push",
        "GITHUB_ENV": str(github_env),
    }
    rt1, ws1 = tmp_path / "rt1", tmp_path / "ws1"
    contract1 = mod.probe(env, "x86_64-unknown-linux-gnu", rt1, ws1)
    _populate_dylint_workspace(ws1)
    assert mod.attach_dylint(rt1, ws1) is True
    store = (
        Path(contract1.cache_root) / "cache" / "zccache" / "daemon-state" / "objects"
    )
    store.mkdir(parents=True)
    (store / "blob.bin").write_bytes(b"ok")
    mod.release(rt1, success=True)

    # Job 2 starts warm, then times out / cancels without invalidating Dylint trees.
    rt2, ws2 = tmp_path / "rt2", tmp_path / "ws2"
    github_env.write_text("", encoding="utf-8")
    contract2 = mod.probe(env, "x86_64-unknown-linux-gnu", rt2, ws2)
    assert contract2.cache_warm is True
    assert contract2.seed_dylint is False
    assert contract2.seed_zccache is False
    assert contract2.seed_from_actions is False
    mod.release(rt2, success=False)

    # Job 3 must still see a warm slot instead of cascading into a cold-cache storm.
    rt3, ws3 = tmp_path / "rt3", tmp_path / "ws3"
    github_env.write_text("", encoding="utf-8")
    contract3 = mod.probe(env, "x86_64-unknown-linux-gnu", rt3, ws3)
    got3 = _read_kv(github_env)
    assert contract3.cache_warm is True
    assert contract3.seed_dylint is False
    assert contract3.seed_zccache is False
    assert contract3.seed_from_actions is False
    assert got3["FORGE_CACHE_WARM"] == "1"
    assert got3["FORGE_SEED_DYLINT"] == "0"
    assert got3["FORGE_SEED_ZCCACHE"] == "0"
    assert got3["FORGE_SEED_FROM_ACTIONS"] == "0"


def test_attach_tier2_refuses_to_overwrite_populated_node_cache_store(
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
) -> None:
    """soldr#4741: attach --layer tier-2 must never wipe a populated daemon-state."""
    mod = _load_script()
    ws = tmp_path / "workspace"
    cache_root = tmp_path / "node-slot" / "host-ci"
    existing_store = (
        cache_root / "cache" / "zccache" / "daemon-state" / "embedded-v1" / "v1"
    )
    existing_store.mkdir(parents=True)
    existing_index = existing_store / "index.entries"
    existing_index.write_text("warm-node-store", encoding="utf-8")

    staged = (
        ws
        / mod.ACTIONS_CACHE_STAGE_ROOT
        / "zccache-daemon-state"
        / "embedded-v1"
        / "v1"
    )
    staged.mkdir(parents=True)
    (staged / "index.entries").write_text("stale-actions-fallback", encoding="utf-8")

    def forbid_copytree(*_args: object, **_kwargs: object) -> None:
        raise AssertionError(
            "shutil.copytree must not overwrite populated daemon-state"
        )

    ops = dataclasses.replace(mod.FileOps(), copytree=forbid_copytree)
    assert mod.attach_restored(ws, cache_root, "tier-2", file_ops=ops) is False
    out = capsys.readouterr().out
    assert "skipping" in out.lower()
    assert existing_index.read_text(encoding="utf-8") == "warm-node-store"
    assert not (ws / mod.ACTIONS_CACHE_STAGE_ROOT).exists()


def test_zccache_store_populated_ignores_empty_and_runtime_files(
    tmp_path: Path,
) -> None:
    """soldr#4741: empty dirs, staging, and locks/sockets are not a warm store."""
    mod = _load_script()
    store = tmp_path / "daemon-state"
    assert mod._zccache_store_populated(store) is False

    (store / "embedded-v1" / "staging").mkdir(parents=True)
    (store / "embedded-v1" / "staging" / "index.entries").write_bytes(b"tmp")
    (store / "embedded-v1" / "daemon.sock").write_bytes(b"")
    (store / "embedded-v1" / ".active.lock").write_bytes(b"")
    assert mod._zccache_store_populated(store) is False

    (store / "embedded-v1" / "index.bin").write_bytes(b"populated")
    assert mod._zccache_store_populated(store) is True


def test_dell_main_freshness_probe_reports_missing_exact_entries(
    capsys: pytest.CaptureFixture[str],
) -> None:
    mod = _load_script()
    records = mod.check_freshness(
        {
            "RUNNER_NAME": "dell-e640-1",
            "FRESHNESS_DYLINT_TREES_KEY": "dylint-foundation-v2-linux-abc",
            "FRESHNESS_DYLINT_TREES_HIT": "false",
            "FRESHNESS_DYLINT_DRIVER_KEY": "dylint-driver-v1-linux-nightly",
            "FRESHNESS_DYLINT_DRIVER_HIT": "true",
        }
    )
    captured = capsys.readouterr().out
    assert records[0].layer is mod.CacheLayer.DYLINT_TREES
    assert records[0].actions_cache_present is False
    assert records[1].layer is mod.CacheLayer.DYLINT_DRIVER
    assert records[1].actions_cache_present is True
    assert (
        "::warning::actions cache fallback missing on main for dylint-trees" in captured
    )
    assert "missing on main for dylint-driver" not in captured


def test_scope_version_separates_soldr_generations_on_a_node_cache(
    tmp_path: Path,
) -> None:
    module = _load_script()
    (tmp_path / "package.json").write_text('{"version": "9.8.7"}', encoding="utf-8")
    github_env = tmp_path / "github_env"
    root = tmp_path / "forge-cache" / "soldr"
    env = {
        "FORGE_NODE_CACHE": "1",
        "SOLDR_CACHE_DIR": str(root),
        "GITHUB_ENV": str(github_env),
        "RUNNER_NAME": "dell-x-dyn forge/9",
    }
    module.scope_version(env, tmp_path)
    scoped = root / "soldr-v9.8.7-dell-x-dyn_forge_9"
    assert scoped.is_dir()
    # soldr#4850: one rustup home above the per-version subroot.
    exported = f"SOLDR_CACHE_DIR={scoped}\nSOLDR_RUSTUP_HOME={root / 'rustup'}\n"
    assert github_env.read_text(encoding="utf-8") == exported

    module.scope_version({**env, "SOLDR_CACHE_DIR": str(scoped)}, tmp_path)
    module.scope_version({"GITHUB_ENV": str(github_env)}, tmp_path)
    assert github_env.read_text(encoding="utf-8") == exported
    github_env.write_text("", encoding="utf-8")
    module.scope_version(
        {k: v for k, v in env.items() if k != "FORGE_NODE_CACHE"}, tmp_path
    )
    assert github_env.read_text(encoding="utf-8") == exported
    # A caller's own rustup home is not overridden.
    github_env.write_text("", encoding="utf-8")
    module.scope_version({**env, "SOLDR_RUSTUP_HOME": "/fleet/rustup"}, tmp_path)
    assert github_env.read_text(encoding="utf-8") == f"SOLDR_CACHE_DIR={scoped}\n"


def test_main_scope_version_uses_cwd_not_parent_github_workspace(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """cook-size-gate.yml runs `scope-version` with working-directory: soldr."""
    mod = _load_script()
    parent_ws = tmp_path / "gh-workspace"
    soldr_dir = parent_ws / "soldr"
    soldr_dir.mkdir(parents=True)
    (soldr_dir / "package.json").write_text('{"version": "0.9.66"}', encoding="utf-8")
    github_env = tmp_path / "github_env"
    root = tmp_path / "forge-cache" / "soldr"
    monkeypatch.chdir(soldr_dir)
    monkeypatch.delenv("FORGE_SLOT_NAME", raising=False)
    monkeypatch.delenv("SOLDR_RUSTUP_HOME", raising=False)
    monkeypatch.setenv("GITHUB_WORKSPACE", str(parent_ws))
    monkeypatch.setenv("SOLDR_CACHE_DIR", str(root))
    monkeypatch.setenv("GITHUB_ENV", str(github_env))
    monkeypatch.setenv("RUNNER_NAME", "dell-cook-1")
    assert mod.main(["scope-version", "--runner-temp", str(tmp_path / "rt")]) == 0
    scoped = root / "soldr-v0.9.66-dell-cook-1"
    assert scoped.is_dir()
    assert github_env.read_text(encoding="utf-8") == (
        f"SOLDR_CACHE_DIR={scoped}\nSOLDR_RUSTUP_HOME={root / 'rustup'}\n"
    )


def test_scope_version_stabilizes_jit_slot_names_without_colliding_slots(
    tmp_path: Path,
) -> None:
    """soldr#5010: strip ephemeral -jit-<hex> suffixes while keeping slots distinct."""
    module = _load_script()
    (tmp_path / "package.json").write_text('{"version": "0.9.68"}', encoding="utf-8")
    root = tmp_path / "forge-cache" / "soldr"

    def _run_scope(extra_env: dict[str, str]) -> Path:
        gh_env = (
            tmp_path
            / f"github_env_{extra_env.get('RUNNER_NAME', 'none')}_{extra_env.get('FORGE_SLOT_NAME', '')}"
        )
        gh_env.write_text("", encoding="utf-8")
        env = {
            "SOLDR_CACHE_DIR": str(root),
            "GITHUB_ENV": str(gh_env),
            **extra_env,
        }
        module.scope_version(env, tmp_path)
        parsed = dict(
            line.split("=", 1)
            for line in gh_env.read_text(encoding="utf-8").splitlines()
            if "=" in line
        )
        return Path(parsed["SOLDR_CACHE_DIR"])

    # Two consecutive jobs on the same physical slot with different ephemeral
    # JIT suffixes must resolve to the exact same cache directory.
    run1 = _run_scope(
        {"RUNNER_NAME": "dell-jw22zc3-dyn-forge-ci-4-jit-9455fdd9b480c0fe"}
    )
    run2 = _run_scope(
        {"RUNNER_NAME": "dell-jw22zc3-dyn-forge-ci-4-jit-deadbeef01234567"}
    )
    assert run1 == root / "soldr-v0.9.68-dell-jw22zc3-dyn-forge-ci-4"
    assert run1 == run2
    assert run1.is_dir()

    # Concurrent physical slots on the same host must stay isolated from each other.
    slot_s3 = _run_scope(
        {"RUNNER_NAME": "dell-jw22zc3-dyn-forge-ci-s3-jit-aaaaaaaa11111111"}
    )
    slot_s4 = _run_scope(
        {"RUNNER_NAME": "dell-jw22zc3-dyn-forge-ci-s4-jit-aaaaaaaa11111111"}
    )
    assert slot_s3 == root / "soldr-v0.9.68-dell-jw22zc3-dyn-forge-ci-s3"
    assert slot_s4 == root / "soldr-v0.9.68-dell-jw22zc3-dyn-forge-ci-s4"
    assert slot_s3 != slot_s4

    # Explicit FORGE_SLOT_NAME takes precedence over RUNNER_NAME; whitespace
    # falls back cleanly to RUNNER_NAME.
    explicit = _run_scope(
        {
            "FORGE_SLOT_NAME": "dell-jw22zc3-s4",
            "RUNNER_NAME": "dell-jw22zc3-dyn-forge-ci-4-jit-9455fdd9b480c0fe",
        }
    )
    assert explicit == root / "soldr-v0.9.68-dell-jw22zc3-s4"
    blank_slot = _run_scope(
        {
            "FORGE_SLOT_NAME": "   ",
            "RUNNER_NAME": "dell-jw22zc3-dyn-forge-ci-4-jit-9455fdd9b480c0fe",
        }
    )
    assert blank_slot == run1


# ---------------------------------------------------------------------------
# Workflow contract guards (Lint + Linux test lane)
# ---------------------------------------------------------------------------


def test_build_and_test_workflow_reads_only_forge_env_contract() -> None:
    workflow = WORKFLOW.read_text(encoding="utf-8")
    assert "node_cache_domain.py" not in workflow
    assert "node_cache_probe.py" not in workflow
    assert "FORGE_NODE_CACHE_HELD" not in workflow
    assert "FORGE_NODE_CACHE_WARM" not in workflow

    tier2_restore = _step_body(workflow, ACTIONS_CACHE_STEPS[0])
    tier2_save = _step_body(workflow, ACTIONS_CACHE_STEPS[5])
    assert "path: .soldr-actions-cache/zccache-daemon-state" in tier2_restore
    assert "path: .soldr-actions-cache/zccache-daemon-state" in tier2_save
    assert HOST_CI not in tier2_restore and HOST_CI not in tier2_save

    driver_restore = _step_body(workflow, ACTIONS_CACHE_STEPS[2])
    driver_save = _step_body(workflow, ACTIONS_CACHE_STEPS[3])
    for body in (driver_restore, driver_save):
        assert ".soldr-actions-cache/dylint/drivers" in body
        assert ".soldr-actions-cache/dylint/prepared" in body
        assert HOST_CI not in body

    trees = _step_body(workflow, ACTIONS_CACHE_STEPS[1])
    assert "target/dylint/libraries" in trees and "target/dylint/target" in trees

    probe_step = _step_body(workflow, "Probe forge environment")
    domain = _step_body(workflow, "Select canonical host CI cache domain")
    attach = _step_body(workflow, "Attach restored Dylint trees to the node cache slot")
    release_step = _step_body(workflow, "Release forge environment (soldr#4653)")
    trim_step = _step_body(
        workflow,
        "Measure, prune and trim the Tier-2 zccache store (soldr#3120, soldr#3252)",
    )

    assert "forge_env.py probe" in probe_step
    assert "forge_env.py select" in domain
    assert workflow.index(probe_step) < workflow.index("Setup pinned soldr toolchain")
    assert workflow.index("Setup pinned soldr toolchain") < workflow.index(domain)
    assert (
        "if: env.FORGE_CACHE_MODE == 'node' && env.FORGE_SEED_DYLINT == '1'" in attach
    )
    assert "if: env.FORGE_SEED_ZCCACHE == '1'" in _step_body(
        workflow, "Attach restored Tier-2 zccache object store (soldr#4442)"
    )
    assert "if: env.FORGE_SEED_DYLINT == '1'" in _step_body(
        workflow,
        "Attach restored Dylint driver and prepared-plan marker (soldr#4442)",
    )
    assert "forge_env.py attach --layer dylint-trees" in attach
    assert workflow.index(ACTIONS_CACHE_STEPS[2]) < workflow.index(attach)
    assert workflow.index(attach) < workflow.index("Snapshot Dylint library")
    assert "if: always()" in release_step
    assert "forge_env.py release" in release_step
    assert "FORGE_JOB_STATUS: ${{ job.status }}" in release_step
    assert workflow.index(trim_step) < workflow.index(release_step)
    assert "FORGE_SAVE_TO_ACTIONS" not in trim_step
    assert "--trim" in trim_step


def test_lint_job_uses_forge_env_probe_and_cook_contract() -> None:
    ci_text = CI_WORKFLOW.read_text(encoding="utf-8")
    lint_job = ci_text.split("  lint:\n", 1)[1].split("  signed-lint:\n", 1)[0]
    assert "node_cache_domain.py" not in lint_job
    assert "FORGE_NODE_CACHE_HELD" not in lint_job
    assert "forge_env.py probe" in lint_job
    assert "forge_env.py select" in lint_job
    assert "forge_env.py release" in lint_job
    assert "cache: ${{ env.FORGE_COOK == 'on' }}" in lint_job
    # soldr#5122: Lint never compiles --release, so setup-soldr must keep
    # prebuild-deps disabled (no dead --release soldr-cook) while retaining
    # cache: FORGE_COOK == 'on' for the warm node zccache.
    assert "prebuild-deps: none" in lint_job
    assert "soldr-cook" not in lint_job
    assert lint_job.index("forge_env.py probe") < lint_job.index("zackees/setup-soldr@")
    assert lint_job.index("zackees/setup-soldr@") < lint_job.index(
        "forge_env.py select"
    )


def test_auto_release_build_jobs_use_forge_env_caching_contract() -> None:
    release_text = RELEASE_WORKFLOW.read_text(encoding="utf-8")
    sections = {
        "build": release_text.split("  build:\n", 1)[1].split("  build_sdist:\n", 1)[0],
        "build_sdist": release_text.split("  build_sdist:\n", 1)[1].split(
            "  smoke_macos_x64:\n", 1
        )[0],
        "dev_build": release_text.split("  dev_build:\n", 1)[1].split(
            "  dev_publish:\n", 1
        )[0],
    }
    for name, body in sections.items():
        assert "forge_env.py probe" in body, f"{name} missing forge_env.py probe"
        assert "forge_env.py select" in body, f"{name} missing forge_env.py select"
        assert "forge_env.py release" in body, f"{name} missing forge_env.py release"
        assert "cache: ${{ env.FORGE_COOK == 'on' }}" in body, (
            f"{name} must enable forge-ci node caching via FORGE_COOK"
        )
        assert body.index("forge_env.py probe") < body.index("zackees/setup-soldr@")
        assert body.index("zackees/setup-soldr@") < body.index("forge_env.py select")
        assert body.index("forge_env.py select") < body.index("forge_env.py release")
    dev_build = sections["dev_build"]
    assert "matrix.shared_cache && env.FORGE_SEED_ZCCACHE == '1'" in dev_build
    assert "forge_env.py attach --layer tier-2" in dev_build


def test_all_workflows_free_of_retired_cache_and_route_scripts() -> None:
    """soldr#5561: no workflow may reference deleted node_cache_domain.py,
    fleet_route.py, or retired FORGE_NODE_CACHE_HELD/WARM variables, and every
    non-comment .github/scripts/*.py or ci/*.py path referenced must exist."""
    script_ref_re = re.compile(
        r"(?<![A-Za-z0-9_/-])((?:\.github/scripts|ci)/[A-Za-z0-9_./-]+\.py)\b"
    )
    retired_tokens = (
        "node_cache_domain.py",
        "node_cache_probe.py",
        "fleet_route.py",
        "FORGE_NODE_CACHE_HELD",
        "FORGE_NODE_CACHE_WARM",
    )
    missing: list[str] = []
    retired_hits: list[str] = []
    for wf in sorted((REPO_ROOT / ".github" / "workflows").glob("*.yml")):
        text = wf.read_text(encoding="utf-8")
        for token in retired_tokens:
            if token in text:
                retired_hits.append(f"{wf.name}: contains retired token {token!r}")
        for lineno, line in enumerate(text.splitlines(), 1):
            if line.lstrip().startswith("#"):
                continue
            code = line.split(" #", 1)[0]
            for match in script_ref_re.finditer(code):
                rel_path = match.group(1)
                if not (REPO_ROOT / rel_path).is_file():
                    missing.append(f"{wf.name}:{lineno}: {rel_path}")
    assert not retired_hits, "\n".join(retired_hits)
    assert not missing, "Missing workflow-referenced script(s):\n" + "\n".join(missing)


def _zccache_store(root: Path, versions: dict[str, int]) -> None:
    """Lay out ``embedded-v1/<version>/artifacts/obj`` trees of the given sizes."""
    for version, size in versions.items():
        obj = root / "embedded-v1" / version / "artifacts" / "obj"
        obj.parent.mkdir(parents=True, exist_ok=True)
        obj.write_bytes(b"x" * size)


def test_expected_zccache_versions_read_env_then_cargo_and_bootstrap(
    tmp_path: Path,
) -> None:
    mod = _load_script()
    assert mod.expected_zccache_versions({}, REPO_ROOT)
    (tmp_path / "Cargo.toml").write_text(
        '[workspace.dependencies]\nzccache = { path = "x", version = "=1.15.29", '
        "default-features = false }\n",
        encoding="utf-8",
    )
    assert mod.expected_zccache_versions({}, tmp_path) == ("1.15.29",)
    workflow = tmp_path / mod.BUILD_AND_TEST_WORKFLOW
    workflow.parent.mkdir(parents=True)
    workflow.write_text("      # bootstrap-embeds-zccache: 1.15.28\n", encoding="utf-8")
    assert mod.expected_zccache_versions({}, tmp_path) == ("1.15.29", "1.15.28")
    env = {"FORGE_ZCCACHE_VERSIONS": "v1.15.30, 1.15.31"}
    assert mod.expected_zccache_versions(env, tmp_path) == ("1.15.30", "1.15.31")
    assert mod.expected_zccache_versions({}, tmp_path / "missing") == ()


def test_tier2_attach_prunes_dead_zccache_versions_before_adopt(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    """soldr#4805: a dead v1.15.26 tree is never adopted next to the live one."""
    mod = _load_script()
    ws = tmp_path / "workspace"
    cache_dir = tmp_path / "soldr-cache"
    stage = ws / mod.ACTIONS_CACHE_STAGE_ROOT / "zccache-daemon-state"
    _zccache_store(stage, {"v1.15.26": 300, "v1.15.28": 100})
    (stage / "embedded-v1" / "index.json").write_text("{}", encoding="utf-8")

    assert mod.attach_restored(ws, cache_dir, "tier-2", zccache_versions=("1.15.28",))
    store = cache_dir / "cache" / "zccache" / "daemon-state" / "embedded-v1"
    assert sorted(p.name for p in store.iterdir()) == ["index.json", "v1.15.28"]
    assert "v1.15.26" in capsys.readouterr().out


def test_tier2_attach_skips_copy_over_half_free_space(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    """soldr#4805: the EXDEV copy fallback starts cold rather than filling tmpfs."""
    mod = _load_script()
    ws = tmp_path / "workspace"
    cache_dir = tmp_path / "soldr-cache"
    stage = ws / mod.ACTIONS_CACHE_STAGE_ROOT / "zccache-daemon-state"
    _zccache_store(stage, {"v1.15.28": 1000})
    existing = cache_dir / "cache" / "zccache" / "daemon-state" / "keep"
    existing.parent.mkdir(parents=True)
    existing.write_text("old", encoding="utf-8")

    def exdev(source: Path, target: Path) -> Path:
        raise OSError(18, "Invalid cross-device link")

    ops = dataclasses.replace(
        mod.FileOps(), rename=exdev, free_bytes=lambda _path: 1500
    )
    assert (
        mod.attach_restored(
            ws, cache_dir, "tier-2", zccache_versions=("1.15.28",), file_ops=ops
        )
        is False
    )
    out = capsys.readouterr().out
    assert "::warning::forge_env: tier-2 restore" in out
    assert "starting cold (gh-runner#934)" in out
    assert existing.read_text(encoding="utf-8") == "old"
    assert not (ws / mod.ACTIONS_CACHE_STAGE_ROOT).exists()


def test_tier2_attach_copies_when_it_fits(tmp_path: Path) -> None:
    mod = _load_script()
    ws = tmp_path / "workspace"
    cache_dir = tmp_path / "soldr-cache"
    stage = ws / mod.ACTIONS_CACHE_STAGE_ROOT / "zccache-daemon-state"
    _zccache_store(stage, {"v1.15.28": 1000})
    real_rename = Path.rename

    def exdev_from_stage(source: Path, target: Path) -> Path:
        if mod.ACTIONS_CACHE_STAGE_ROOT in source.parts:
            raise OSError(18, "Invalid cross-device link")
        return real_rename(source, target)

    ops = dataclasses.replace(
        mod.FileOps(), rename=exdev_from_stage, free_bytes=lambda _path: 2000
    )
    assert mod.attach_restored(
        ws, cache_dir, "tier-2", zccache_versions=("1.15.28",), file_ops=ops
    )
    adopted = cache_dir / "cache" / "zccache" / "daemon-state" / "embedded-v1"
    assert (adopted / "v1.15.28" / "artifacts" / "obj").stat().st_size == 1000


def test_tier2_stage_save_prunes_dead_versions_and_refuses_dead_only(
    tmp_path: Path,
) -> None:
    """soldr#4805: never save dead versions, nor a key with no live tree."""
    mod = _load_script()
    ws = tmp_path / "workspace"
    cache_dir = tmp_path / "soldr-cache"
    store = cache_dir / "cache" / "zccache" / "daemon-state"
    _zccache_store(store, {"v1.15.26": 300, "v1.15.28": 100})
    staged = ws / mod.ACTIONS_CACHE_STAGE_ROOT / "zccache-daemon-state"

    assert mod.stage_save(ws, cache_dir, "tier-2", zccache_versions=("1.15.28",))
    assert sorted(p.name for p in (staged / "embedded-v1").iterdir()) == ["v1.15.28"]
    # The live store itself is untouched; only the staged copy is pruned.
    assert (store / "embedded-v1" / "v1.15.26").is_dir()

    assert not mod.stage_save(ws, cache_dir, "tier-2", zccache_versions=("1.15.29",))
    assert not staged.exists()


def test_stage_cli_reports_staged_output(tmp_path: Path) -> None:
    mod = _load_script()
    ws = tmp_path / "workspace"
    cache_dir = tmp_path / "soldr-cache"
    _zccache_store(cache_dir / "cache" / "zccache" / "daemon-state", {"v1.15.26": 10})
    output = tmp_path / "github-output"
    argv = ["stage", "--layer", "tier-2", "--workspace", str(ws)]
    argv += ["--soldr-cache-dir", str(cache_dir)]
    env = {"GITHUB_OUTPUT": str(output), "FORGE_ZCCACHE_VERSIONS": "1.15.28"}
    with pytest.MonkeyPatch.context() as patch:
        for key, value in env.items():
            patch.setenv(key, value)
        assert mod.main(argv) == 0
    assert output.read_text(encoding="utf-8").strip() == "staged=false"


def test_tier2_save_is_gated_on_staged_output() -> None:
    workflow = WORKFLOW.read_text(encoding="utf-8")
    stage = _step_body(
        workflow, "Stage Tier-2 zccache store for Actions cache save (soldr#4442)"
    )
    assert "id: zccache_unit_stage" in stage
    save = _step_body(workflow, "Save Tier-2 zccache object store (soldr#3102)")
    assert "steps.zccache_unit_stage.outputs.staged == 'true'" in save


def test_prune_keeps_every_live_version_and_unversioned_paths(tmp_path: Path) -> None:
    """Bootstrap (pending pin bump) and workspace versions are both live."""
    mod = _load_script()
    _zccache_store(tmp_path, {"v1.15.26": 1, "v1.15.28": 1, "v1.15.29-abab": 1})
    (tmp_path / "embedded-v1" / "v1").mkdir()
    pruned = mod.prune_dead_zccache_versions(tmp_path, ("1.15.29", "1.15.28"))
    assert [path.name for path in pruned] == ["v1.15.26"]
    assert sorted(p.name for p in (tmp_path / "embedded-v1").iterdir()) == [
        "v1",
        "v1.15.28",
        "v1.15.29-abab",
    ]
    assert mod.has_live_zccache_version(tmp_path, ("1.15.28",))
    assert not mod.has_live_zccache_version(tmp_path, ("1.15.30",))


def _runner_slot_root(
    mod, tmp_path: Path, node: Path, runner_name: str, tag: str
) -> Path:
    github_env = tmp_path / f"github-env-{tag}"
    env = {
        "RUNNER_ENVIRONMENT": "self-hosted",
        "RUNNER_NAME": runner_name,
        "RUNNER_LABELS": '["self-hosted","lease-0123456789abcdef01234567"]',
        "FORGE_NODE_CACHE": "1",
        "FORGE_NODE_CACHE_TRUST": "trusted",
        "SOLDR_CACHE_DIR": str(node / "soldr"),
        "ZCCACHE_CACHE_DIR": str(node / "zccache"),
        "CARGO_HOME": str(node / "cargo"),
        "RUSTUP_HOME": str(node / "rustup"),
        "GITHUB_EVENT_NAME": "push",
        "GITHUB_ENV": str(github_env),
    }
    mod.probe(
        env, "x86_64-unknown-linux-gnu", tmp_path / f"rt-{tag}", tmp_path / f"ws-{tag}"
    )
    got = _read_kv(github_env)
    assert got["SOLDR_CACHE_DIR"] == got["FORGE_CACHE_ROOT"]
    return Path(got["SOLDR_CACHE_DIR"])


def test_runner_slots_on_one_node_get_distinct_soldr_roots(tmp_path: Path) -> None:
    """soldr#5145: each runner slot has its own broker, so it needs its own root.

    Concurrent slots on one Dell host shared one ``SOLDR_CACHE_DIR`` and so one
    ``root-owner.lock``; a second slot's soldr generation then found a live
    owner its own broker could not adopt and exited 1 (NotRunning).
    """
    mod = _load_script()
    node = tmp_path / "node"
    for name in ("soldr", "zccache", "cargo", "rustup"):
        (node / name).mkdir(parents=True)
    s4 = _runner_slot_root(mod, tmp_path, node, "dell-e640-dyn-forge-ci-s4", "a")
    s5 = _runner_slot_root(mod, tmp_path, node, "dell-e640-dyn-forge-ci-s5", "b")
    assert s4 != s5
    assert not s4.is_relative_to(s5) and not s5.is_relative_to(s4)
    # Consecutive JIT runners on one physical slot reuse that slot's root.
    s4_again = _runner_slot_root(
        mod, tmp_path, node, "dell-e640-dyn-forge-ci-s4-jit-0a1b2c", "c"
    )
    assert s4_again == s4


def _mounts_module():
    return sys.modules["forge_mounts"]


def _repo_cache_probe(
    mod, tmp_path: Path, node: Path, runner_name: str, tag: str, mountinfo: Path
) -> Path:
    github_env = tmp_path / f"github-env-{tag}"
    env = {
        "RUNNER_ENVIRONMENT": "self-hosted",
        "RUNNER_NAME": runner_name,
        "RUNNER_LABELS": '["self-hosted","lease-0123456789abcdef01234567"]',
        "FORGE_NODE_CACHE": "1",
        "FORGE_NODE_CACHE_TRUST": "trusted",
        "FORGE_REPO_CACHE": "1",
        "SOLDR_CACHE_DIR": str(node / "soldr"),
        "ZCCACHE_CACHE_DIR": str(node / "zccache"),
        "CARGO_HOME": str(node / "cargo"),
        "RUSTUP_HOME": str(node / "rustup"),
        "GITHUB_EVENT_NAME": "push",
        "GITHUB_ENV": str(github_env),
    }
    mod.probe(
        env,
        "x86_64-unknown-linux-gnu",
        tmp_path / f"rt-{tag}",
        tmp_path / f"ws-{tag}",
        mountinfo_path=mountinfo,
    )
    return Path(_read_kv(github_env)["SOLDR_CACHE_DIR"])


@pytest.mark.skipif(sys.platform != "linux", reason="Linux mountinfo paths")
def test_repo_cache_overlay_resolves_the_unscoped_shared_lower(tmp_path: Path) -> None:
    """soldr#5191: a repo-cache overlay must use the lower's unscoped path.

    The repo-cache EROFS lower serves ``soldr-host-ci/<target>/host-ci``.
    #5145 inserted the runner-slot name, so every job missed the 9.5 GiB lower
    and rebuilt zccache state cold into its RAM upper.
    """
    mod = _load_script()
    node = tmp_path / "node"
    for name in ("soldr", "zccache", "cargo", "rustup"):
        (node / name).mkdir(parents=True)
    lower_domain = (
        node.resolve() / "zccache" / "soldr-host-ci" / "x86_64-unknown-linux-gnu"
    ) / "host-ci"
    lower_domain.mkdir(parents=True)
    (lower_domain / "warm-from-lower").write_text("1", encoding="utf-8")
    mountinfo = tmp_path / "mountinfo"
    mountinfo.write_text(
        "\n".join(
            [
                "1 0 0:1 / / rw - overlay overlay rw,lowerdir=/l,upperdir=/u,workdir=/w",
                f"2 1 0:2 / {(node / 'zccache').resolve()} rw - overlay forge-repo "
                "rw,lowerdir=/var/lib/forge-build/erofs/gen-1,"
                "upperdir=/run/forge-repo-cache/s1/upper,workdir=/run/forge-repo-cache/s1/work",
            ]
        ),
        encoding="utf-8",
    )
    s1 = _repo_cache_probe(
        mod, tmp_path, node, "dell-fsx3mn2-dyn-forge-ci-1", "a", mountinfo
    )
    s2 = _repo_cache_probe(
        mod, tmp_path, node, "dell-fsx3mn2-dyn-forge-ci-2", "b", mountinfo
    )
    assert s1 == s2 == lower_domain
    assert (s1 / "warm-from-lower").is_file()


@pytest.mark.skipif(sys.platform != "linux", reason="Linux mountinfo paths")
def test_shared_writable_cache_mount_keeps_per_slot_roots(tmp_path: Path) -> None:
    """soldr#5145 stays fixed: a plain bind mount shared by slots is slot-scoped."""
    mod = _load_script()
    node = tmp_path / "node"
    for name in ("soldr", "zccache", "cargo", "rustup"):
        (node / name).mkdir(parents=True)
    mountinfo = tmp_path / "mountinfo"
    mountinfo.write_text(
        "\n".join(
            [
                "1 0 0:1 / / rw - overlay overlay rw,lowerdir=/l,upperdir=/u,workdir=/w",
                f"2 1 0:2 /tenant/zccache {(node / 'zccache').resolve()} rw - xfs /dev/nvme0n1 rw",
            ]
        ),
        encoding="utf-8",
    )
    s4 = _repo_cache_probe(
        mod, tmp_path, node, "dell-e640-dyn-forge-ci-s4", "a", mountinfo
    )
    s5 = _repo_cache_probe(
        mod, tmp_path, node, "dell-e640-dyn-forge-ci-s5", "b", mountinfo
    )
    assert s4 != s5
    assert s4.parent.name == "dell-e640-dyn-forge-ci-s4"
    assert s4.name == "host-ci"


def test_shared_lower_root_has_no_slot_component(tmp_path: Path) -> None:
    _load_script()
    fm = _mounts_module()
    shared = fm.SharedLowerRoot(tmp_path, "x86_64-unknown-linux-gnu")
    assert shared.domain.relative_to(tmp_path).parts == (
        "soldr-host-ci",
        "x86_64-unknown-linux-gnu",
        "host-ci",
    )
    scoped = fm.runner_slot_root(shared, fm.MountSharing.SHARED_WRITABLE, "s1")
    assert scoped.domain == shared.base / "s1" / "host-ci"
    assert fm.runner_slot_root(shared, fm.MountSharing.PRIVATE_OVERLAY, "s1") is shared
    for bad in ("", "a/b", ".."):
        with pytest.raises(ValueError):
            fm.SharedLowerRoot(tmp_path, bad)
    with pytest.raises(ValueError):
        fm.SlotScopedRoot(shared, "host-ci")


def test_fs_classification_names_overlay_on_tmpfs() -> None:
    _load_script()
    fm = _mounts_module()
    mounts = fm.parse_mountinfo(
        "\n".join(
            [
                "1 0 0:1 / / rw - ext4 /dev/sda1 rw",
                "2 1 0:2 / /pool rw - tmpfs forge-ws-upper rw,size=24g",
                "3 1 0:3 / /disk rw - xfs /dev/nvme0n1 rw",
                "4 1 0:4 / /work rw - overlay overlay rw,lowerdir=/l,upperdir=/pool/s2/upper,workdir=/pool/s2/work",
                "5 1 0:5 / /work2 rw - overlay overlay rw,lowerdir=/l,upperdir=/disk/s2/upper,workdir=/disk/s2/work",
                "6 1 0:6 / /work3 rw - overlay overlay rw,lowerdir=/l",
            ]
        )
    )
    kind = fm.FsKind
    assert fm.classify_path(Path("/pool/x"), mounts) is kind.TMPFS
    assert (
        fm.classify_path(Path("/work/r/.soldr-host-ci"), mounts) is kind.OVERLAY_ON_RAM
    )
    assert fm.classify_path(Path("/work2/r"), mounts) is kind.OVERLAY_ON_DISK
    assert fm.classify_path(Path("/work3/r"), mounts) is kind.OVERLAY_UNKNOWN_UPPER
    assert fm.classify_path(Path("/home"), mounts) is kind.DISK
    for each in kind:
        fm.is_ram_backed(each, unknown_overlay_upper_is_ram=False)
    assert fm.is_ram_backed(kind.OVERLAY_ON_RAM, unknown_overlay_upper_is_ram=False)
    assert fm.is_ram_backed(
        kind.OVERLAY_UNKNOWN_UPPER, unknown_overlay_upper_is_ram=True
    )
    assert not fm.is_ram_backed(kind.OVERLAY_ON_DISK, unknown_overlay_upper_is_ram=True)


@pytest.mark.skipif(sys.platform != "linux", reason="Linux mountinfo paths")
def test_dell_fallback_skips_workspace_overlay_with_ram_upper(tmp_path: Path) -> None:
    """soldr#5191: ``overlay`` over a RAM upper escaped the tmpfs skip."""
    mod = _load_script()
    scratch = tmp_path / "scratch"
    scratch.mkdir()
    runner_workspace = tmp_path / "work"
    runner_temp = tmp_path / "work" / "_temp"
    github_env = tmp_path / "github-env"
    mountinfo = tmp_path / "mountinfo"
    mountinfo.write_text(
        "\n".join(
            [
                "1 0 0:1 / / rw - overlay overlay rw,lowerdir=/l,upperdir=/u,workdir=/w",
                f"2 1 0:2 / {runner_workspace} rw - overlay forge-ws "
                "rw,lowerdir=/l,upperdir=/var/lib/forge-ws/pool/s2/upper,workdir=/w",
            ]
        ),
        encoding="utf-8",
    )
    env = {
        "RUNNER_ENVIRONMENT": "self-hosted",
        "RUNNER_NAME": "dell-jw22zc3-dyn-forge-ci-2",
        "RUNNER_LABELS": '["self-hosted","lease-0123456789abcdef01234567"]',
        "RUNNER_WORKSPACE": str(runner_workspace),
        "GITHUB_EVENT_NAME": "push",
        "GITHUB_ENV": str(github_env),
    }
    contract = mod.probe(
        env, "x", runner_temp, tmp_path / "ws", mountinfo_path=mountinfo
    )
    # The upper's mount is not visible (container view): on a Dell that counts as RAM.
    assert Path(contract.cache_root) == runner_temp / "soldr-host-ci" / "x"


def test_stage_save_hardlinks_instead_of_copying(tmp_path: Path) -> None:
    mod = _load_script()
    workspace = tmp_path / "ws"
    cache_root = tmp_path / "root"
    obj = cache_root / "cache" / "zccache" / "daemon-state" / "objects" / "a"
    obj.parent.mkdir(parents=True)
    obj.write_bytes(b"x" * 64)
    assert mod.stage_save(workspace, cache_root, "tier-2")
    staged = (
        workspace / ".soldr-actions-cache" / "zccache-daemon-state" / "objects" / "a"
    )
    assert staged.read_bytes() == b"x" * 64
    assert staged.stat().st_ino == obj.stat().st_ino
    mod.cleanup_stage(workspace)
    assert obj.read_bytes() == b"x" * 64


def test_host_ci_roots_follow_the_soldr_host_contract() -> None:
    """contracts/soldr-host-contract.v1.json `rules.host_ci` is what gh-runner's
    repo-cache lower serves (soldr#5191): the typed roots must spell exactly
    those templates, and the mount sharing must pick the declared root."""
    _load_script()
    mounts = _mounts_module()
    contract = json.loads(
        (REPO_ROOT / "contracts" / "soldr-host-contract.v1.json").read_text(
            encoding="utf-8"
        )
    )
    rules = contract["rules"]["host_ci"]
    mount = Path("/opt/forge-cache/zccache")
    target = "x86_64-unknown-linux-gnu"
    slot = "dell-fsx3mn2-dyn-forge-ci-6"

    def expand(template: str) -> Path:
        return Path(
            template.replace("{mount}", str(mount))
            .replace("{target}", target)
            .replace("{slot}", slot)
        )

    shared = mounts.SharedLowerRoot(mount, target)
    assert shared.domain == expand(rules["shared_lower_root"])
    assert mounts.SlotScopedRoot(shared, slot).domain == expand(
        rules["slot_scoped_root"]
    )
    by_name = {
        "shared_lower_root": mounts.SharedLowerRoot,
        "slot_scoped_root": mounts.SlotScopedRoot,
    }
    private = mounts.runner_slot_root(shared, mounts.MountSharing.PRIVATE_OVERLAY, slot)
    writable = mounts.runner_slot_root(
        shared, mounts.MountSharing.SHARED_WRITABLE, slot
    )
    assert isinstance(private, by_name[rules["private_overlay_uses"]])
    assert isinstance(writable, by_name[rules["shared_writable_uses"]])


def test_probe_clears_unresponsive_cargo_mirror_within_timeout(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    """soldr#5403: an unreachable local Cargo mirror clears FORGE_CARGO_MIRROR_CONFIG
    fast instead of stalling Cargo for 26 minutes."""
    import socket
    import time

    mod = _load_script()
    # Bind and immediately close an ephemeral TCP socket to get a guaranteed refused port.
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind(("127.0.0.1", 0))
        closed_port = sock.getsockname()[1]

    mirror_cfg = tmp_path / "cargo-mirror.toml"
    mirror_cfg.write_text(
        f'[source.forge-mirror]\nregistry = "sparse+http://127.0.0.1:{closed_port}/index/"\n',
        encoding="utf-8",
    )
    github_env = tmp_path / "github-env"
    env = {
        "RUNNER_ENVIRONMENT": "self-hosted",
        "RUNNER_NAME": "dell-e640-mirror-test",
        "FORGE_CARGO_MIRROR_CONFIG": str(mirror_cfg),
        "GITHUB_EVENT_NAME": "push",
        "GITHUB_ENV": str(github_env),
        "RUNNER_WORKSPACE": str(tmp_path / "rws"),
    }
    started = time.monotonic()
    mod.probe(env, "x86_64-unknown-linux-gnu", tmp_path / "rt", tmp_path / "ws")
    elapsed = time.monotonic() - started
    assert elapsed <= 3.0, f"mirror health probe took {elapsed:.2f}s (> 3.0s)"
    out = capsys.readouterr().out
    assert "::warning::forge_env: FORGE_CARGO_MIRROR_CONFIG unhealthy" in out
    assert _read_kv(github_env)["FORGE_CARGO_MIRROR_CONFIG"] == ""


def test_probe_preserves_healthy_cargo_mirror(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    """soldr#5403: a responding local HTTP mirror leaves FORGE_CARGO_MIRROR_CONFIG intact."""
    import http.server
    import threading

    mod = _load_script()

    class _OkHandler(http.server.BaseHTTPRequestHandler):
        def do_HEAD(self) -> None:
            self.send_response(200)
            self.end_headers()

        def log_message(self, format: str, *args: object) -> None:
            return

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), _OkHandler)
    port = server.server_address[1]
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        mirror_cfg = tmp_path / "cargo-mirror.toml"
        mirror_cfg.write_text(
            f'[source.forge-mirror]\nregistry = "sparse+http://127.0.0.1:{port}/index/"\n',
            encoding="utf-8",
        )
        github_env = tmp_path / "github-env"
        env = {
            "RUNNER_ENVIRONMENT": "self-hosted",
            "RUNNER_NAME": "dell-e640-mirror-ok",
            "FORGE_CARGO_MIRROR_CONFIG": str(mirror_cfg),
            "GITHUB_EVENT_NAME": "push",
            "GITHUB_ENV": str(github_env),
            "RUNNER_WORKSPACE": str(tmp_path / "rws"),
        }
        mod.probe(env, "x86_64-unknown-linux-gnu", tmp_path / "rt", tmp_path / "ws")
        out = capsys.readouterr().out
        assert "FORGE_CARGO_MIRROR_CONFIG unhealthy" not in out
        assert _read_kv(github_env).get("FORGE_CARGO_MIRROR_CONFIG") is None
    finally:
        server.shutdown()
        server.server_close()


def test_host_budget_emits_linux_budgets_and_main_save_flags(tmp_path: Path) -> None:
    mod = _load_script()
    gh_env = tmp_path / "github-env"
    entries = mod.emit_host_budget(
        {
            "FORGE_CACHE_MODE": "actions",
            "FORGE_SAVE_TO_ACTIONS": "1",
            "GITHUB_REF": "refs/heads/main",
            "GITHUB_EVENT_NAME": "push",
            "GITHUB_ENV": str(gh_env),
        },
        "x86_64-unknown-linux-gnu",
    )
    kv = {e.key: e.value for e in entries}
    assert kv["SOLDR_MEMORY_BUDGET_MIB"] == "16384"
    # soldr#5686 (SPD-4): Linux x64 host budget unthrottles 16-vCPU Dells to
    # 16 threads ((16384 - 2048) // 512 == 28 >= 16) while 4-vCPU hosted
    # runners still naturally clamp to 4 via logical_cpus.
    assert kv["SOLDR_CI_TEST_MEMORY_RESERVE_MIB"] == "2048"
    assert kv["SOLDR_CI_TEST_PER_TEST_MEMORY_MIB"] == "512"
    budget_capacity = (
        int(kv["SOLDR_MEMORY_BUDGET_MIB"]) - int(kv["SOLDR_CI_TEST_MEMORY_RESERVE_MIB"])
    ) // int(kv["SOLDR_CI_TEST_PER_TEST_MEMORY_MIB"])
    assert budget_capacity >= 16
    assert kv["SOLDR_CACHE_LIFECYCLE"] == "command"
    assert kv["SOLDR_CACHE_SHUTDOWN_TIMEOUT_SECS"] == "60"
    assert kv["SAVE_ACTIONS_MAIN"] == "1"
    assert kv["CAPTURE_SNAPSHOT_MAIN"] == "0"

    # P0-5: workflow_dispatch (`CI full <sha>`) must NOT upload duplicate
    # Tier-2 / Dylint archives over WAN even on refs/heads/main.
    dispatch_kv = {
        e.key: e.value
        for e in mod.emit_host_budget(
            {
                "FORGE_CACHE_MODE": "actions",
                "FORGE_SAVE_TO_ACTIONS": "1",
                "GITHUB_REF": "refs/heads/main",
                "GITHUB_EVENT_NAME": "workflow_dispatch",
            },
            "x86_64-unknown-linux-gnu",
        )
    }
    assert dispatch_kv["SAVE_ACTIONS_MAIN"] == "0"

    dispatch_contract = mod.probe(
        {
            "RUNNER_ENVIRONMENT": "github-hosted",
            "RUNNER_NAME": "GitHub Actions 99",
            "RUNNER_WORKSPACE": str(tmp_path / "rws-dispatch"),
            "GITHUB_EVENT_NAME": "workflow_dispatch",
        },
        "x86_64-unknown-linux-gnu",
        tmp_path / "rt-dispatch",
        tmp_path / "ws-dispatch",
    )
    assert dispatch_contract.save_to_actions is False

    pr_kv = {
        e.key: e.value
        for e in mod.emit_host_budget(
            {
                "FORGE_CACHE_MODE": "node",
                "FORGE_SAVE_TO_ACTIONS": "0",
                "FORGE_SNAPSHOT_REMOTE": "s3://snap",
                "GITHUB_REF": "refs/heads/main",
                "GITHUB_EVENT_NAME": "push",
            },
            "aarch64-unknown-linux-gnu",
        )
    }
    assert pr_kv["SOLDR_MEMORY_BUDGET_MIB"] == ""
    assert pr_kv["SOLDR_CI_TEST_MEMORY_RESERVE_MIB"] == ""
    assert pr_kv["SOLDR_CI_TEST_PER_TEST_MEMORY_MIB"] == ""
    assert pr_kv["SOLDR_CACHE_LIFECYCLE"] == "job"
    assert pr_kv["SAVE_ACTIONS_MAIN"] == "0"
    assert pr_kv["CAPTURE_SNAPSHOT_MAIN"] == "1"


# ---------------------------------------------------------------------------
# Lease cleanup, stranded slot vs active contention diagnostics (soldr#5454)
# ---------------------------------------------------------------------------


def test_release_denied_deletion_reports_cleanup_failure_not_finished(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
) -> None:
    """soldr#5454: denied lease removal never reports 'finished'."""
    import errno

    mod = _load_script()
    shared_node = tmp_path / "node"
    shared_node.mkdir()
    rt, ws = tmp_path / "rt", tmp_path / "ws"
    summary_file = tmp_path / "step-summary.md"
    github_env = tmp_path / "github-env"
    env = {
        "FORGE_NODE_CACHE": "1",
        "SOLDR_CACHE_DIR": str(shared_node),
        "GITHUB_RUN_ID": "9001",
        "GITHUB_JOB": "build-linux-x64",
        "GITHUB_ENV": str(github_env),
        "GITHUB_STEP_SUMMARY": str(summary_file),
    }
    contract = mod.probe(env, "x86_64-unknown-linux-gnu", rt, ws)
    assert contract.cache_mode is mod.CacheMode.NODE
    slot = Path(contract.cache_root).parent
    lease = slot / mod.LEASE
    assert lease.is_dir()
    capsys.readouterr()

    real_rmtree = mod.shutil.rmtree

    def deny_lease(path: Path, **kwargs: object) -> None:
        if Path(path) == lease:
            raise PermissionError(errno.EACCES, "Permission denied", str(path))
        real_rmtree(path, **kwargs)

    ops = dataclasses.replace(mod.FileOps(), rmtree=deny_lease)
    result = mod.release(rt, success=True, env=_env.child_env(env), file_ops=ops)
    out = capsys.readouterr().out

    assert result.status is mod.ReleaseStatus.CLEANUP_FAILED
    assert result.lease_cleanup is not None
    assert result.lease_cleanup.status is mod.LeaseCleanupStatus.FAILED
    assert result.lease_cleanup.operation is mod.LeaseOperation.RELEASE_LEASE_CLEANUP
    assert result.lease_cleanup.slot == slot
    assert result.lease_cleanup.lease_path == lease
    assert result.lease_cleanup.error_type == "PermissionError"
    assert result.lease_cleanup.errno_code == errno.EACCES
    assert result.lease_cleanup.remediation is not None
    assert str(lease) in result.lease_cleanup.remediation

    assert f"forge_env: finished {slot}" not in out
    assert "::warning title=forge-env::release-lease-cleanup failed" in out
    assert str(slot) in out
    assert "PermissionError" in out
    assert "EACCES" in out
    assert "Remediation:" in out

    summary_text = summary_file.read_text(encoding="utf-8")
    assert "Forge Node Cache Lease Cleanup Failed" in summary_text
    assert "release-lease-cleanup" in summary_text
    assert str(slot) in summary_text
    assert "PermissionError" in summary_text

    # CLI release exits 1 when lease cleanup fails so continue-on-error steps
    # surface a warning instead of a clean green checkmark.
    (rt / mod.STATE_FILE).write_text(str(slot), encoding="utf-8")
    monkeypatch.setenv("GITHUB_STEP_SUMMARY", str(summary_file))
    assert mod.main(["release", "--runner-temp", str(rt)], file_ops=ops) == 1


def test_release_ignores_already_absent_lease_path_cleanly(
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
) -> None:
    """soldr#5454: an already-absent lease path finishes cleanly with no warning."""
    mod = _load_script()
    shared_node = tmp_path / "node"
    shared_node.mkdir()
    rt, ws = tmp_path / "rt", tmp_path / "ws"
    env = {
        "FORGE_NODE_CACHE": "1",
        "SOLDR_CACHE_DIR": str(shared_node),
        "GITHUB_ENV": str(tmp_path / "github-env"),
    }
    contract = mod.probe(env, "x86_64-unknown-linux-gnu", rt, ws)
    slot = Path(contract.cache_root).parent
    mod.shutil.rmtree(slot / mod.LEASE)
    capsys.readouterr()

    result = mod.release(rt, success=True, env=_env.child_env(env))
    out = capsys.readouterr().out

    assert result.status is mod.ReleaseStatus.FINISHED
    assert result.lease_cleanup is not None
    assert result.lease_cleanup.status is mod.LeaseCleanupStatus.ALREADY_ABSENT
    assert result.lease_cleanup.operation is mod.LeaseOperation.RELEASE_LEASE_CLEANUP
    assert f"forge_env: finished {slot}" in out
    assert "::warning" not in out


def test_stale_lease_already_absent_during_acquire_succeeds_cleanly(
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
) -> None:
    """soldr#5454: FileNotFoundError during stale-lease cleanup is benign."""
    import os

    mod = _load_script()
    shared_node = tmp_path / "node"
    slot0 = (
        shared_node.resolve() / "soldr-host-ci" / "x86_64-unknown-linux-gnu" / "slot-0"
    )
    lease0 = slot0 / mod.LEASE
    lease0.mkdir(parents=True)
    stale_ts = mod.time.time() - (mod.STALE_SECS + 120)
    os.utime(lease0, (stale_ts, stale_ts))

    real_rmtree = mod.shutil.rmtree

    def vanish_mid_cleanup(path: Path, **kwargs: object) -> None:
        if Path(path) == lease0:
            real_rmtree(path)
            raise FileNotFoundError(str(path))
        real_rmtree(path, **kwargs)

    env = {
        "FORGE_NODE_CACHE": "1",
        "SOLDR_CACHE_DIR": str(shared_node),
        "GITHUB_ENV": str(tmp_path / "github-env"),
    }
    contract = mod.probe(
        env,
        "x86_64-unknown-linux-gnu",
        tmp_path / "rt",
        tmp_path / "ws",
        file_ops=dataclasses.replace(mod.FileOps(), rmtree=vanish_mid_cleanup),
    )
    out = capsys.readouterr().out

    assert contract.cache_mode is mod.CacheMode.NODE
    assert Path(contract.cache_root).parent == slot0
    assert "stale-lease-cleanup failed" not in out


def test_stranded_stale_leases_distinguished_from_active_slot_contention(
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
) -> None:
    """soldr#5454: distinguish denied stale-lease cleanup from busy slots."""
    import errno
    import os

    mod = _load_script()
    shared_node = tmp_path / "node"
    base = shared_node.resolve() / "soldr-host-ci" / "x86_64-unknown-linux-gnu"
    stale_ts = mod.time.time() - (mod.STALE_SECS + 600)

    # Case 1: all 4 slots stranded by denied stale-lease deletion (NOT busy).
    for i in range(mod.SLOTS):
        lease = base / f"slot-{i}" / mod.LEASE
        lease.mkdir(parents=True)
        (lease / "owner").write_text(f"old-run-{i}/job\n", encoding="utf-8")
        os.utime(lease, (stale_ts, stale_ts))

    real_rmtree = mod.shutil.rmtree

    def deny_all_leases(path: Path, **kwargs: object) -> None:
        if Path(path).name == mod.LEASE:
            raise PermissionError(errno.EACCES, "Permission denied", str(path))
        real_rmtree(path, **kwargs)

    ops = dataclasses.replace(mod.FileOps(), rmtree=deny_all_leases)
    summary_all = tmp_path / "summary-all.md"
    env_all = {
        "FORGE_NODE_CACHE": "1",
        "SOLDR_CACHE_DIR": str(shared_node),
        "RUNNER_WORKSPACE": str(tmp_path / "rws"),
        "GITHUB_ENV": str(tmp_path / "env-all"),
        "GITHUB_STEP_SUMMARY": str(summary_all),
    }
    acq_all = mod._acquire_node_slot(
        env_all,
        "x86_64-unknown-linux-gnu",
        mod.RunnerTempDir(tmp_path / "rt-all"),
        mod.WorkspaceDir(tmp_path / "ws-all"),
        trust=mod.Trust.TRUSTED,
        file_ops=ops,
    )
    out_all = capsys.readouterr().out
    assert acq_all.slot is None
    assert acq_all.outcome is mod.SlotAcquisitionOutcome.SLOTS_CLEANUP_FAILED
    assert acq_all.reason == "slots-lease-cleanup-failed"
    assert len(acq_all.attempts) == mod.SLOTS
    assert all(
        a.status is mod.LeaseAttemptStatus.CLEANUP_FAILED for a in acq_all.attempts
    )
    assert all(
        a.operation is mod.LeaseOperation.STALE_LEASE_CLEANUP for a in acq_all.attempts
    )
    assert "stale-lease-cleanup failed" in out_all
    assert "not active contention" in out_all
    assert "EACCES" in out_all
    assert "slots-cleanup-failed" in summary_all.read_text(encoding="utf-8")

    # Probe falls back to actions/cache without failing the job, preserving
    # distinct FORGE_REASON instead of falsely saying slots-busy.
    contract_all = mod.probe(
        env_all,
        "x86_64-unknown-linux-gnu",
        tmp_path / "rt-p1",
        tmp_path / "ws-p1",
        file_ops=ops,
    )
    assert contract_all.cache_mode is mod.CacheMode.ACTIONS
    assert "slots-lease-cleanup-failed" in contract_all.reason
    assert "slots-busy" not in contract_all.reason
    capsys.readouterr()

    # Case 2: mixed — slot-0 and slot-1 legitimately busy (fresh leases),
    # slot-2 and slot-3 stranded by denied stale-lease cleanup.
    fresh_ts = mod.time.time()
    for i in (0, 1):
        lease = base / f"slot-{i}" / mod.LEASE
        os.utime(lease, (fresh_ts, fresh_ts))

    summary_mixed = tmp_path / "summary-mixed.md"
    env_mixed = {**env_all, "GITHUB_STEP_SUMMARY": str(summary_mixed)}
    acq_mixed = mod._acquire_node_slot(
        env_mixed,
        "x86_64-unknown-linux-gnu",
        mod.RunnerTempDir(tmp_path / "rt-mixed"),
        mod.WorkspaceDir(tmp_path / "ws-mixed"),
        trust=mod.Trust.TRUSTED,
        file_ops=ops,
    )
    out_mixed = capsys.readouterr().out
    assert acq_mixed.slot is None
    assert (
        acq_mixed.outcome
        is mod.SlotAcquisitionOutcome.SLOTS_MIXED_CONTENTION_AND_CLEANUP_FAILED
    )
    assert acq_mixed.reason == "slots-busy-and-lease-cleanup-failed"
    busy = [a for a in acq_mixed.attempts if a.status is mod.LeaseAttemptStatus.BUSY]
    failed = [
        a
        for a in acq_mixed.attempts
        if a.status is mod.LeaseAttemptStatus.CLEANUP_FAILED
    ]
    assert len(busy) == 2
    assert len(failed) == 2
    assert "2 actively busy, 2 stranded by lease cleanup failure" in out_mixed
    mixed_md = summary_mixed.read_text(encoding="utf-8")
    assert "Active busy slots**: 2" in mixed_md
    assert "Stranded / cleanup-failed slots**: 2" in mixed_md

    # Case 3: all 4 slots legitimately busy -> SLOTS_BUSY with zero cleanup warnings.
    for i in (2, 3):
        lease = base / f"slot-{i}" / mod.LEASE
        os.utime(lease, (fresh_ts, fresh_ts))
    acq_busy = mod._acquire_node_slot(
        env_all,
        "x86_64-unknown-linux-gnu",
        mod.RunnerTempDir(tmp_path / "rt-busy"),
        mod.WorkspaceDir(tmp_path / "ws-busy"),
        trust=mod.Trust.TRUSTED,
        file_ops=ops,
    )
    out_busy = capsys.readouterr().out
    assert acq_busy.slot is None
    assert acq_busy.outcome is mod.SlotAcquisitionOutcome.SLOTS_BUSY
    assert acq_busy.reason == "slots-busy"
    assert all(a.status is mod.LeaseAttemptStatus.BUSY for a in acq_busy.attempts)
    assert "::warning" not in out_busy


def test_stranded_slot_warns_while_acquiring_later_healthy_slot(
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
) -> None:
    """soldr#5454: if slot-0 is stranded, emit warning for slot-0 and acquire slot-1."""
    import errno
    import os

    mod = _load_script()
    shared_node = tmp_path / "node"
    base = shared_node.resolve() / "soldr-host-ci" / "x86_64-unknown-linux-gnu"
    lease0 = base / "slot-0" / mod.LEASE
    lease0.mkdir(parents=True)
    stale_ts = mod.time.time() - (mod.STALE_SECS + 60)
    os.utime(lease0, (stale_ts, stale_ts))

    real_rmtree = mod.shutil.rmtree

    def deny_slot0(path: Path, **kwargs: object) -> None:
        if Path(path) == lease0:
            raise OSError(errno.EROFS, "Read-only file system", str(path))
        real_rmtree(path, **kwargs)

    env = {
        "FORGE_NODE_CACHE": "1",
        "SOLDR_CACHE_DIR": str(shared_node),
        "GITHUB_ENV": str(tmp_path / "gh-env"),
    }
    contract = mod.probe(
        env,
        "x86_64-unknown-linux-gnu",
        tmp_path / "rt",
        tmp_path / "ws",
        file_ops=dataclasses.replace(mod.FileOps(), rmtree=deny_slot0),
    )
    out = capsys.readouterr().out
    assert contract.cache_mode is mod.CacheMode.NODE
    assert Path(contract.cache_root).parent.name == "slot-1"
    assert "::warning title=forge-env::stale-lease-cleanup failed" in out
    assert "EROFS" in out
    assert "Remount the runner cache volume read-write" in out


@pytest.mark.skipif(sys.platform != "linux", reason="Linux mountinfo paths")
@pytest.mark.parametrize(
    ("tier", "upper_is_tmpfs", "in_workspace"),
    [
        ("disk", False, True),
        ("ram", False, False),
        (None, False, False),
        ("ssd", False, False),
        # A tmpfs this namespace can see stays RAM whatever the tier says.
        ("disk", True, False),
    ],
)
def test_workspace_tier_decides_an_overlay_whose_upper_is_unseen(
    tmp_path: Path, tier: str | None, upper_is_tmpfs: bool, in_workspace: bool
) -> None:
    """gh-runner#1682: ``FORGE_WORKSPACE_TIER`` names the workspace's backing."""
    mod = _load_script()
    runner_workspace = tmp_path / "work"
    runner_temp = tmp_path / "work" / "_temp"
    mountinfo = tmp_path / "mountinfo"
    lines = [
        "1 0 0:1 / / rw - overlay overlay rw,lowerdir=/l,upperdir=/u,workdir=/w",
        f"2 1 0:2 / {runner_workspace} rw - overlay forge-ws "
        "rw,lowerdir=/l,upperdir=/var/lib/forge-ws/pool/s2/upper,workdir=/w",
    ]
    if upper_is_tmpfs:
        lines.append("3 1 0:3 / /var/lib/forge-ws rw - tmpfs forge-ws-upper rw")
    mountinfo.write_text("\n".join(lines), encoding="utf-8")
    env = {
        "RUNNER_ENVIRONMENT": "self-hosted",
        "RUNNER_NAME": "dell-jw22zc3-dyn-forge-ci-2",
        "RUNNER_LABELS": '["self-hosted","lease-0123456789abcdef01234567"]',
        "RUNNER_WORKSPACE": str(runner_workspace),
        "GITHUB_EVENT_NAME": "push",
        "GITHUB_ENV": str(tmp_path / "github-env"),
    }
    if tier is not None:
        env["FORGE_WORKSPACE_TIER"] = tier
    contract = mod.probe(
        env, "x", runner_temp, tmp_path / "ws", mountinfo_path=mountinfo
    )
    expected = runner_workspace / ".soldr-host-ci" / "x"
    if not in_workspace:
        expected = runner_temp / "soldr-host-ci" / "x"
    assert Path(contract.cache_root) == expected


# ---------------------------------------------------------------------------
# soldr#5798 Item #14: .warm seal Dylint pair states & one-shot main save
# ---------------------------------------------------------------------------


def test_probe_skip_dylint_disables_seeding_and_preserves_slot_warm_seal(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
) -> None:
    """soldr#5798: `--skip-dylint` skips seeding/attaching and keeps `.warm` intact."""
    mod = _load_script()
    node = tmp_path / "node"
    for name in ("soldr", "zccache", "cargo", "rustup"):
        (node / name).mkdir(parents=True)

    # 1) Cold slot + CLI `probe --skip-dylint`: FORGE_SEED_DYLINT=0, no attach,
    # and release(success=True) emits zero warnings.
    gh_env_cold = tmp_path / "env-cold"
    rt_cold, ws_cold = tmp_path / "rt-cold", tmp_path / "ws-cold"
    ws_cold.mkdir()
    base_env = {
        "RUNNER_ENVIRONMENT": "self-hosted",
        "RUNNER_NAME": "dell-e640-dyn-forge-ci-11",
        "RUNNER_LABELS": '["self-hosted","lease-0123456789abcdef01234567"]',
        "FORGE_REPO_CACHE": "1",
        "FORGE_NODE_CACHE": "1",
        "FORGE_NODE_CACHE_TRUST": "trusted",
        "SOLDR_CACHE_DIR": str(node / "soldr"),
        "ZCCACHE_CACHE_DIR": str(node / "zccache"),
        "CARGO_HOME": str(node / "cargo"),
        "RUSTUP_HOME": str(node / "rustup"),
        "GITHUB_EVENT_NAME": "merge_group",
        "GITHUB_ENV": str(gh_env_cold),
    }
    with pytest.MonkeyPatch.context() as patch:
        for key, value in base_env.items():
            patch.setenv(key, value)
        assert (
            mod.main(
                [
                    "probe",
                    "--target",
                    "x86_64-unknown-linux-gnu",
                    "--runner-temp",
                    str(rt_cold),
                    "--workspace",
                    str(ws_cold),
                    "--skip-dylint",
                ]
            )
            == 0
        )
    cold_kv = _read_kv(gh_env_cold)
    assert cold_kv["FORGE_CACHE_MODE"] == "node"
    assert cold_kv["FORGE_CACHE_WARM"] == "0"
    assert cold_kv["FORGE_SEED_DYLINT"] == "0"
    assert not (rt_cold / mod.DYLINT_ATTACHED).exists()
    assert not (ws_cold / "target" / "dylint" / "libraries").exists()
    capsys.readouterr()
    mod.release(rt_cold, success=True)
    assert "::warning::" not in capsys.readouterr().out

    # 2) Populate & seal the slot normally, then run a second job with skip_dylint=True:
    # slot stays warm, workspace is not symlinked, and release preserves `.warm`.
    gh_env_seed = tmp_path / "env-seed"
    rt_seed, ws_seed = tmp_path / "rt-seed", tmp_path / "ws-seed"
    seed_contract = mod.probe(
        {**base_env, "GITHUB_ENV": str(gh_env_seed)},
        "x86_64-unknown-linux-gnu",
        rt_seed,
        ws_seed,
    )
    slot = Path(seed_contract.cache_root).parent
    _populate_dylint_workspace(ws_seed)
    assert mod.attach_dylint(rt_seed, ws_seed) is True
    mod.release(rt_seed, success=True)
    assert (slot / mod.WARM).is_file()
    warm_before = (slot / mod.WARM).read_text(encoding="utf-8")

    gh_env_warm = tmp_path / "env-warm"
    rt_warm, ws_warm = tmp_path / "rt-warm", tmp_path / "ws-warm"
    ws_warm.mkdir()
    warm_contract = mod.probe(
        {**base_env, "GITHUB_ENV": str(gh_env_warm)},
        "x86_64-unknown-linux-gnu",
        rt_warm,
        ws_warm,
        skip_dylint=True,
    )
    assert warm_contract.cache_warm is True
    assert warm_contract.seed_dylint is False
    assert not (rt_warm / mod.DYLINT_ATTACHED).exists()
    assert not (ws_warm / "target" / "dylint" / "libraries").exists()
    capsys.readouterr()
    mod.release(rt_warm, success=True)
    assert "::warning::" not in capsys.readouterr().out
    assert (slot / mod.WARM).read_text(encoding="utf-8") == warm_before


def test_release_empty_dylint_trees_skips_warm_seal_without_warning(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    """soldr#5798: empty Dylint trees (job never ran Dylint) skip `.warm` quietly."""
    mod = _load_script()
    node = tmp_path / "node"
    node.mkdir()
    rt, ws = tmp_path / "rt", tmp_path / "ws"
    contract = mod.probe(
        {
            "FORGE_NODE_CACHE": "1",
            "SOLDR_CACHE_DIR": str(node),
            "GITHUB_ENV": str(tmp_path / "github-env"),
        },
        "x",
        rt,
        ws,
    )
    slot = Path(contract.cache_root).parent
    assert mod.attach_dylint(rt, ws) is True
    capsys.readouterr()

    mod.release(rt, success=True)
    out = capsys.readouterr().out
    assert "::warning::" not in out
    assert "skipping .warm seal" in out
    assert not (slot / mod.WARM).exists()


def test_release_seals_warm_when_libraries_live_in_shared_store(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    """soldr#5798: `dylint_library_store` (#4030) stores libs under host-ci/dylint/libraries."""
    mod = _load_script()
    node = tmp_path / "node"
    for name in ("soldr", "zccache", "cargo", "rustup"):
        (node / name).mkdir(parents=True)
    env = {
        "RUNNER_ENVIRONMENT": "self-hosted",
        "RUNNER_NAME": "dell-e640-dyn-forge-ci-12",
        "RUNNER_LABELS": '["self-hosted","lease-0123456789abcdef01234567"]',
        "FORGE_REPO_CACHE": "1",
        "FORGE_NODE_CACHE": "1",
        "FORGE_NODE_CACHE_TRUST": "trusted",
        "SOLDR_CACHE_DIR": str(node / "soldr"),
        "ZCCACHE_CACHE_DIR": str(node / "zccache"),
        "CARGO_HOME": str(node / "cargo"),
        "RUSTUP_HOME": str(node / "rustup"),
        "GITHUB_EVENT_NAME": "push",
        "GITHUB_ENV": str(tmp_path / "github-env"),
    }

    # Case 1: target populated, dylint-trees/libraries empty, shared store empty
    # -> genuinely incomplete pair (#4661) MUST still warn and refuse .warm.
    rt1, ws1 = tmp_path / "rt1", tmp_path / "ws1"
    c1 = mod.probe(env, "x86_64-unknown-linux-gnu", rt1, ws1)
    slot = Path(c1.cache_root).parent
    assert mod.attach_dylint(rt1, ws1) is True
    target_out = slot / "dylint-trees" / "target" / "debug"
    target_out.mkdir(parents=True, exist_ok=True)
    (target_out / "dep.rmeta").write_bytes(b"meta")
    capsys.readouterr()
    mod.release(rt1, success=True)
    out1 = capsys.readouterr().out
    assert "::warning::" in out1
    assert "soldr#4661" in out1
    assert not (slot / mod.WARM).exists()

    # Case 2: target populated AND host-ci/dylint/libraries populated (soldr#4030
    # shared store used by `ci.yml` Lint) -> seals `.warm` cleanly and next probe
    # gets a warm hit (`FORGE_CACHE_WARM=1`, `FORGE_SEED_DYLINT=0`).
    rt2, ws2 = tmp_path / "rt2", tmp_path / "ws2"
    mod.probe(env, "x86_64-unknown-linux-gnu", rt2, ws2)
    assert mod.attach_dylint(rt2, ws2) is True
    target_out2 = slot / "dylint-trees" / "target" / "debug"
    target_out2.mkdir(parents=True, exist_ok=True)
    (target_out2 / "dep.rmeta").write_bytes(b"meta")
    shared_libs = (
        slot / "host-ci" / "dylint" / "libraries" / "nightly-2026-11-13-x86_64-deadbeef"
    )
    shared_libs.mkdir(parents=True, exist_ok=True)
    (shared_libs / "libsoldr_dylints.so").write_bytes(b"elf")
    capsys.readouterr()
    mod.release(rt2, success=True)
    assert "::warning::" not in capsys.readouterr().out
    assert (slot / mod.WARM).is_file()

    rt3, ws3 = tmp_path / "rt3", tmp_path / "ws3"
    c3 = mod.probe(env, "x86_64-unknown-linux-gnu", rt3, ws3)
    assert c3.cache_warm is True
    assert c3.seed_dylint is False


def test_stage_dylint_trees_materializes_symlinks_and_guards_empty_or_non_main(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
) -> None:
    """soldr#5798: `stage --layer dylint-trees` materializes node symlinks on main
    and refuses empty/incomplete/fork/non-main trees."""
    mod = _load_script()

    # 1) Node slot symlinks on refs/heads/main -> materialized as real dirs while
    # keeping slot/dylint-trees intact.
    slot = tmp_path / "slot"
    ws_node = tmp_path / "ws-node"
    for tree, payload in (("libraries", "lib-bytes"), ("target", "target-bytes")):
        dst = slot / "dylint-trees" / tree / "sub"
        dst.mkdir(parents=True)
        (dst / "item.bin").write_text(payload, encoding="utf-8")
        link = ws_node / "target" / "dylint" / tree
        link.parent.mkdir(parents=True, exist_ok=True)
        link.symlink_to(slot / "dylint-trees" / tree, target_is_directory=True)

    out_node = tmp_path / "out-node"
    with pytest.MonkeyPatch.context() as patch:
        patch.setenv("GITHUB_OUTPUT", str(out_node))
        patch.setenv("GITHUB_REF", "refs/heads/main")
        patch.setenv("FORGE_CACHE_MODE", "node")
        patch.setenv("FORGE_TRUST", "trusted")
        assert (
            mod.main(["stage", "--layer", "dylint-trees", "--workspace", str(ws_node)])
            == 0
        )
    assert out_node.read_text(encoding="utf-8").strip() == "staged=true"
    for tree, payload in (("libraries", "lib-bytes"), ("target", "target-bytes")):
        materialized = ws_node / "target" / "dylint" / tree
        assert materialized.is_dir() and not materialized.is_symlink()
        assert (materialized / "sub" / "item.bin").read_text(
            encoding="utf-8"
        ) == payload
        # Original node slot tree remains untouched for .warm seal.
        assert (slot / "dylint-trees" / tree / "sub" / "item.bin").read_text(
            encoding="utf-8"
        ) == payload

    # 2) Hosted real directories on refs/heads/main -> staged=true in place.
    ws_hosted = tmp_path / "ws-hosted"
    _populate_dylint_workspace(ws_hosted, "hosted-ok")
    out_hosted = tmp_path / "out-hosted"
    with pytest.MonkeyPatch.context() as patch:
        patch.setenv("GITHUB_OUTPUT", str(out_hosted))
        patch.setenv("GITHUB_REF", "refs/heads/main")
        patch.setenv("FORGE_CACHE_MODE", "actions")
        patch.setenv("FORGE_TRUST", "hosted")
        assert (
            mod.main(
                ["stage", "--layer", "dylint-trees", "--workspace", str(ws_hosted)]
            )
            == 0
        )
    assert out_hosted.read_text(encoding="utf-8").strip() == "staged=true"

    # 3) Empty / absent / half-populated trees -> staged=false (never poison cache).
    ws_empty = tmp_path / "ws-empty"
    ws_empty.mkdir()
    out_empty = tmp_path / "out-empty"
    with pytest.MonkeyPatch.context() as patch:
        patch.setenv("GITHUB_OUTPUT", str(out_empty))
        patch.setenv("GITHUB_REF", "refs/heads/main")
        patch.setenv("FORGE_CACHE_MODE", "node")
        patch.setenv("FORGE_TRUST", "trusted")
        assert (
            mod.main(["stage", "--layer", "dylint-trees", "--workspace", str(ws_empty)])
            == 0
        )
    assert out_empty.read_text(encoding="utf-8").strip() == "staged=false"

    ws_half = tmp_path / "ws-half"
    (ws_half / "target" / "dylint" / "libraries").mkdir(parents=True)
    (ws_half / "target" / "dylint" / "libraries" / "lib.so").write_bytes(b"elf")
    (ws_half / "target" / "dylint" / "target").mkdir(parents=True)
    assert mod.stage_save_dylint_trees(ws_half) is False

    # 4) Non-main ref, fork trust, or cache-mode none -> staged=false.
    for label, ref, mode, trust in (
        ("pr-ref", "refs/pull/5805/merge", "node", "internal"),
        ("fork", "refs/heads/main", "actions", "fork"),
        ("disabled", "refs/heads/main", "none", "trusted"),
    ):
        out_guard = tmp_path / f"out-{label}"
        with pytest.MonkeyPatch.context() as patch:
            patch.setenv("GITHUB_OUTPUT", str(out_guard))
            patch.setenv("GITHUB_REF", ref)
            patch.setenv("FORGE_CACHE_MODE", mode)
            patch.setenv("FORGE_TRUST", trust)
            assert (
                mod.main(
                    ["stage", "--layer", "dylint-trees", "--workspace", str(ws_hosted)]
                )
                == 0
            )
        assert out_guard.read_text(encoding="utf-8").strip() == "staged=false", label

    # 5) Low free space refuses materialization cleanly and leaves symlinks intact.
    ws_tight = tmp_path / "ws-tight"
    for tree in ("libraries", "target"):
        link = ws_tight / "target" / "dylint" / tree
        link.parent.mkdir(parents=True, exist_ok=True)
        link.symlink_to(slot / "dylint-trees" / tree, target_is_directory=True)
    tight_ops = dataclasses.replace(
        mod.FileOps(), copy_fits=lambda _src, _dst, _free: False
    )
    capsys.readouterr()
    assert mod.stage_save_dylint_trees(ws_tight, file_ops=tight_ops) is False
    for tree in ("libraries", "target"):
        assert (ws_tight / "target" / "dylint" / tree).is_symlink()
