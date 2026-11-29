"""forge-ci/gh-runner#405: Dell jobs use the node-local cache mount.

On a forge Dell the job container gets a persistent per-tenant cache and
``FORGE_NODE_CACHE=1``. The actions/cache restore/save steps (4-7 min per job)
depend on whether the job holds a slot and whether the slot is warm.
"""

import importlib.util
import sys
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[1]
WORKFLOW = REPO_ROOT / ".github" / "workflows" / "_build-and-test.yml"
SCRIPT = REPO_ROOT / ".github" / "scripts" / "node_cache_domain.py"
RESTORE_GATE = "FORGE_NODE_CACHE_WARM"
SAVE_GATE = "FORGE_NODE_CACHE_HELD"
HOST_CI = "${{ runner.temp }}/soldr-host-ci/${{ inputs.target }}"

ACTIONS_CACHE_STEPS = (
    "Restore Tier-2 zccache object store (soldr#3039)",
    "Restore Dylint libraries and analysis trees",
    "Restore Dylint driver and prepared-plan marker",
    "Save Dylint driver and prepared-plan marker",
    "Save Dylint libraries and analysis trees (soldr#3047)",
    "Save Tier-2 zccache object store (soldr#3102)",
)


def _step_body(workflow: str, step_name: str) -> str:
    start = workflow.index(f"- name: {step_name}")
    nxt = workflow.find("\n      - name: ", start + 1)
    return workflow[start : nxt if nxt != -1 else len(workflow)]


def _load_script():
    spec = importlib.util.spec_from_file_location("node_cache_domain", SCRIPT)
    module = importlib.util.module_from_spec(spec)
    sys.modules["node_cache_domain"] = module
    spec.loader.exec_module(module)
    return module


def _assert_cache_gates(github_env: Path, *, restores: bool, saves: bool) -> None:
    env = dict(
        line.split("=", 1)
        for line in github_env.read_text(encoding="utf-8").splitlines()
    )
    workflow = WORKFLOW.read_text(encoding="utf-8")
    assert workflow.count("uses: actions/cache/") == len(ACTIONS_CACHE_STEPS)
    for name in ACTIONS_CACHE_STEPS:
        body = _step_body(workflow, name)
        is_restore = name.startswith("Restore")
        gate = RESTORE_GATE if is_restore else SAVE_GATE
        if_line = next(
            line.strip() for line in body.splitlines() if line.strip().startswith("if:")
        )
        assert f"env.{gate} != '1'" in if_line, name
        assert (env.get(gate) != "1") == (restores if is_restore else saves), name


def test_hosted_paths_and_keys_are_unchanged() -> None:
    workflow = WORKFLOW.read_text(encoding="utf-8")
    assert f"path: {HOST_CI}/cache/zccache/daemon-state" in _step_body(
        workflow, ACTIONS_CACHE_STEPS[0]
    )
    trees = _step_body(workflow, ACTIONS_CACHE_STEPS[1])
    assert "target/dylint/libraries" in trees and "target/dylint/target" in trees
    domain = _step_body(workflow, "Select canonical host CI cache domain")
    assert f'host_ci="{HOST_CI}"' in domain
    # Soldr refuses a symlinked cache root, so a node slot is exported resolved.
    assert (
        'if [ -L "$host_ci" ]; then host_ci="$(cd "$host_ci" && pwd -P)"; fi' in domain
    )
    assert 'echo "SOLDR_CACHE_DIR=${host_ci}" >> "$GITHUB_ENV"' in domain
    # The node mount is wired in before the domain is exported, so the
    # hook's SOLDR_CACHE_DIR is still visible to the script.
    assert domain.index("node_cache_domain.py acquire") < domain.index(
        'echo "SOLDR_CACHE_DIR='
    )


def test_the_node_slot_is_always_released() -> None:
    workflow = WORKFLOW.read_text(encoding="utf-8")
    body = _step_body(workflow, "Release forge node cache slot (gh-runner#405)")
    assert "if: always()" in body
    assert "node_cache_domain.py release" in body
    assert "FORGE_NODE_CACHE_JOB_STATUS: ${{ job.status }}" in body
    assert workflow.index("Measure, prune and trim the Tier-2") < workflow.index(
        "Release forge node cache slot"
    )


def test_hosted_runner_is_a_noop(tmp_path: Path) -> None:
    mod = _load_script()
    assert mod.acquire({}, "t", tmp_path / "rt", tmp_path / "ws") is None
    assert not (tmp_path / "rt").exists()
    assert not (tmp_path / "ws").exists()


def test_node_cache_links_domain_and_dylint_trees(tmp_path: Path) -> None:
    mod = _load_script()
    env = {"FORGE_NODE_CACHE": "1", "SOLDR_CACHE_DIR": str(tmp_path / "node")}
    rt, ws = tmp_path / "rt", tmp_path / "ws"
    slot = mod.acquire(env, "x86", rt, ws)
    assert slot == tmp_path / "node" / "soldr-host-ci" / "x86" / "slot-0"
    domain = rt / "soldr-host-ci" / "x86"
    assert domain.is_symlink() and domain.resolve() == (slot / "host-ci").resolve()
    mod.attach_dylint(rt, ws)
    for tree in ("libraries", "target"):
        link = ws / "target" / "dylint" / tree
        assert link.resolve() == (slot / "dylint-trees" / tree).resolve()

    # A concurrent job on the same node gets a different root.
    rt2 = tmp_path / "rt2"
    assert mod.acquire(env, "x86", rt2, tmp_path / "ws2").name == "slot-1"

    # Content persists into the next job once the slot is released.
    (domain / "marker").write_text("warm", encoding="utf-8")
    mod.release(rt)
    mod.release(rt2)
    rt3 = tmp_path / "rt3"
    assert mod.acquire(env, "x86", rt3, tmp_path / "ws3").name == "slot-0"
    assert (rt3 / "soldr-host-ci" / "x86" / "marker").read_text() == "warm"


def test_all_slots_busy_falls_back_to_hosted_cache(tmp_path: Path) -> None:
    mod = _load_script()
    github_env = tmp_path / "github-env"
    github_env.touch()
    env = {
        "FORGE_NODE_CACHE": "1",
        "SOLDR_CACHE_DIR": str(tmp_path / "node"),
        "GITHUB_ENV": str(github_env),
    }
    for i in range(mod.SLOTS):
        assert mod.acquire(env, "x", tmp_path / f"rt{i}", tmp_path / f"ws{i}")
    github_env = tmp_path / "late-env"
    env["GITHUB_ENV"] = str(github_env)
    github_env.touch()
    assert mod.acquire(env, "x", tmp_path / "late", tmp_path / "wsl") is None
    assert not (tmp_path / "late" / "soldr-host-ci").exists()
    store = tmp_path / "late" / "soldr-host-ci" / "x" / "cache" / "zccache"
    assert f"ZCCACHE_CACHE_DIR={store}\n" == github_env.read_text(encoding="utf-8")
    _assert_cache_gates(github_env, restores=True, saves=True)


def test_runner_provided_slot_skips_leasing_and_persists_cache(tmp_path: Path) -> None:
    mod = _load_script()
    github_env = tmp_path / "github-env"
    github_env.touch()
    shared_soldr = tmp_path / "soldr"
    zccache = tmp_path / "zccache"
    env = {
        "FORGE_NODE_CACHE": "1",
        "SOLDR_CACHE_DIR": str(shared_soldr),
        "ZCCACHE_CACHE_DIR": str(zccache),
        "CARGO_HOME": str(tmp_path / "cargo"),
        "RUSTUP_HOME": str(tmp_path / "rustup"),
        "GITHUB_ENV": str(github_env),
    }
    rt, ws = tmp_path / "rt", tmp_path / "ws"
    slot = mod.acquire(env, "x", rt, ws)
    assert slot == zccache / "soldr-host-ci" / "x"
    assert not (slot / mod.LEASE).exists()
    assert not (shared_soldr / "soldr-host-ci").exists()
    assert (rt / "soldr-host-ci" / "x").resolve() == slot / "host-ci"
    _assert_cache_gates(github_env, restores=True, saves=False)
    exported = github_env.read_text(encoding="utf-8")
    for name in ("ZCCACHE_CACHE_DIR", "CARGO_HOME", "RUSTUP_HOME"):
        assert f"{name}=" not in exported

    mod.attach_dylint(rt, ws)
    assert (ws / "target" / "dylint" / "target").resolve() == (
        slot / "dylint-trees" / "target"
    )
    mod.release(rt, success=True)

    github_env.write_text("", encoding="utf-8")
    assert mod.acquire(env, "x", tmp_path / "next-rt", tmp_path / "next-ws") == slot
    _assert_cache_gates(github_env, restores=False, saves=False)


def test_cold_slot_restores_then_marks_warm_on_success(tmp_path: Path) -> None:
    mod = _load_script()
    github_env = tmp_path / "github-env"
    github_env.touch()
    env = {
        "FORGE_NODE_CACHE": "1",
        "SOLDR_CACHE_DIR": str(tmp_path / "node"),
        "GITHUB_ENV": str(github_env),
    }
    rt, ws = tmp_path / "rt", tmp_path / "ws"
    slot = mod.acquire(env, "x", rt, ws)
    _assert_cache_gates(github_env, restores=True, saves=False)

    store = rt / "soldr-host-ci" / "x" / "cache" / "zccache" / "daemon-state"
    store.mkdir(parents=True)
    assert store.resolve().is_relative_to(slot / "host-ci")
    tree = ws / "target" / "dylint" / "libraries"
    assert not tree.is_symlink()
    tree.mkdir(parents=True)
    (tree / "restored").touch()
    workflow = WORKFLOW.read_text(encoding="utf-8")
    attach = "Attach restored Dylint trees to the node cache slot"
    body = _step_body(workflow, attach)
    assert (
        "if: env.FORGE_NODE_CACHE_HELD == '1' && env.FORGE_NODE_CACHE_WARM != '1'"
        in body
    )
    assert "node_cache_domain.py attach-dylint" in body
    assert workflow.index(ACTIONS_CACHE_STEPS[2]) < workflow.index(attach)
    assert workflow.index(attach) < workflow.index("Snapshot Dylint library")
    mod.attach_dylint(rt, ws)
    assert (slot / "dylint-trees" / "libraries" / "restored").is_file()
    assert (tree / "restored").is_file()

    mod.release(rt)
    assert not (slot / ".warm").exists()
    assert mod.acquire(env, "x", rt, ws) == slot
    mod.release(rt, success=True)
    assert (slot / ".warm").is_file()


def test_warm_slot_skips_restore(tmp_path: Path) -> None:
    mod = _load_script()
    github_env = tmp_path / "github-env"
    github_env.touch()
    env = {
        "FORGE_NODE_CACHE": "1",
        "SOLDR_CACHE_DIR": str(tmp_path / "node"),
        "GITHUB_ENV": str(github_env),
    }
    rt, ws = tmp_path / "rt", tmp_path / "ws"
    slot = mod.acquire(env, "x", rt, ws)
    mod.release(rt, success=True)

    github_env.write_text("", encoding="utf-8")
    assert mod.acquire(env, "x", tmp_path / "next-rt", tmp_path / "next-ws") == slot
    _assert_cache_gates(github_env, restores=False, saves=False)
