"""forge-ci/gh-runner#405: Dell jobs use the node-local cache mount.

On a forge Dell the job container gets a persistent per-tenant cache and
``FORGE_NODE_CACHE=1``. The actions/cache restore/save steps (4-7 min per job)
must be skipped there, and hosted runners -- which never set the variable --
must keep the exact paths and keys they use today.
"""

import importlib.util
import sys
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[1]
WORKFLOW = REPO_ROOT / ".github" / "workflows" / "_build-and-test.yml"
SCRIPT = REPO_ROOT / ".github" / "scripts" / "node_cache_domain.py"
GATE = "env.FORGE_NODE_CACHE != '1'"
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


def test_every_actions_cache_step_is_skipped_on_node_cache_hosts() -> None:
    workflow = WORKFLOW.read_text(encoding="utf-8")
    cache_steps = [
        line
        for line in workflow.splitlines()
        if "uses: actions/cache" in line
    ]
    assert len(cache_steps) == len(ACTIONS_CACHE_STEPS)
    for name in ACTIONS_CACHE_STEPS:
        body = _step_body(workflow, name)
        assert "uses: actions/cache/" in body, name
        if_line = next(
            line.strip() for line in body.splitlines() if line.strip().startswith("if:")
        )
        assert GATE in if_line, name


def test_hosted_paths_and_keys_are_unchanged() -> None:
    workflow = WORKFLOW.read_text(encoding="utf-8")
    assert (
        f"path: {HOST_CI}/cache/zccache/daemon-state"
        in _step_body(workflow, ACTIONS_CACHE_STEPS[0])
    )
    trees = _step_body(workflow, ACTIONS_CACHE_STEPS[1])
    assert "target/dylint/libraries" in trees and "target/dylint/target" in trees
    domain = _step_body(workflow, "Select canonical host CI cache domain")
    assert f'echo "SOLDR_CACHE_DIR={HOST_CI}" >> "$GITHUB_ENV"' in domain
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


def test_all_slots_busy_runs_cold(tmp_path: Path) -> None:
    mod = _load_script()
    env = {"FORGE_NODE_CACHE": "1", "SOLDR_CACHE_DIR": str(tmp_path / "node")}
    for i in range(mod.SLOTS):
        assert mod.acquire(env, "x", tmp_path / f"rt{i}", tmp_path / f"ws{i}")
    assert mod.acquire(env, "x", tmp_path / "late", tmp_path / "wsl") is None
    assert not (tmp_path / "late" / "soldr-host-ci").exists()
