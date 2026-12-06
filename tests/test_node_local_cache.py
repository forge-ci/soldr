"""forge-ci/gh-runner#405: Dell jobs use the node-local cache mount.

On a forge Dell the job container gets a persistent per-tenant cache and
``FORGE_NODE_CACHE=1``. The actions/cache restore/save steps (4-7 min per job)
depend on whether the job holds a slot and whether the slot is warm.
"""

import importlib.util
import sys
from dataclasses import dataclass
from pathlib import Path

import pytest

REPO_ROOT = Path(__file__).resolve().parents[1]
WORKFLOW = REPO_ROOT / ".github" / "workflows" / "_build-and-test.yml"
SCRIPT = REPO_ROOT / ".github" / "scripts" / "node_cache_domain.py"
RESTORE_GATE = "FORGE_NODE_CACHE_WARM"
SAVE_GATE = "FORGE_NODE_CACHE_HELD"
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
    assert workflow.count("uses: actions/cache/") == len(ACTIONS_CACHE_STEPS) + len(
        FRESHNESS_LOOKUP_STEPS
    )
    for name in ACTIONS_CACHE_STEPS:
        body = _step_body(workflow, name)
        is_restore = name.startswith("Restore")
        gate = RESTORE_GATE if is_restore else SAVE_GATE
        if_line = next(
            line.strip() for line in body.splitlines() if line.strip().startswith("if:")
        )
        assert f"env.{gate} != '1'" in if_line, name
        assert (env.get(gate) != "1") == (restores if is_restore else saves), name
    for name in FRESHNESS_LOOKUP_STEPS:
        body = _step_body(workflow, name)
        assert "lookup-only: true" in body, name
        assert "env.FORGE_NODE_CACHE_HELD == '1'" in body, name
        assert "github.ref == 'refs/heads/main'" in body, name


def test_hosted_paths_and_keys_are_unchanged() -> None:
    workflow = WORKFLOW.read_text(encoding="utf-8")
    # soldr#4442: workspace-relative staging paths guarantee identical
    # @actions/cache entry versions across Dell and GitHub-hosted fleets.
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
    domain = _step_body(workflow, "Select canonical host CI cache domain")
    acquire = _step_body(workflow, "Acquire forge node cache slot")
    assert "node_cache_domain.py acquire" in acquire
    assert "node_cache_domain.py select" in domain
    assert workflow.index(acquire) < workflow.index("Setup pinned soldr toolchain")
    assert workflow.index("Setup pinned soldr toolchain") < workflow.index(domain)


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


def test_node_cache_leases_domain_and_links_dylint_trees(tmp_path: Path) -> None:
    mod = _load_script()
    env = {
        "FORGE_NODE_CACHE": "1",
        "SOLDR_CACHE_DIR": str(tmp_path / "node"),
        "GITHUB_ENV": str(tmp_path / "github-env"),
    }
    rt, ws = tmp_path / "rt", tmp_path / "ws"
    slot = mod.acquire(env, "x86", rt, ws)
    assert slot == tmp_path / "node" / "soldr-host-ci" / "x86" / "slot-0"
    mod.select(env, "x86", rt)
    domain = slot / "host-ci"
    assert domain.is_dir() and not domain.is_symlink()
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
    mod.select(env, "x86", rt3)
    assert (domain / "marker").read_text(encoding="utf-8") == "warm"
    assert f"SOLDR_CACHE_DIR={domain}" in Path(env["GITHUB_ENV"]).read_text(
        encoding="utf-8"
    )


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
    env["RUNNER_WORKSPACE"] = str(tmp_path / "runner-workspace")
    mod.select(env, "x", tmp_path / "late")
    root = tmp_path / "runner-workspace" / ".soldr-host-ci" / "x"
    assert github_env.read_text(encoding="utf-8").splitlines() == [
        f"SOLDR_CACHE_DIR={root}",
        f"ZCCACHE_CACHE_DIR={root / 'cache/zccache'}",
    ]
    _assert_cache_gates(github_env, restores=True, saves=True)
    (root / "cache-object").touch()
    mod.release(tmp_path / "late")
    assert not root.exists()
    assert not (tmp_path / "late" / mod.FALLBACK_STATE_FILE).exists()


@pytest.mark.skipif(sys.platform != "linux", reason="Linux mountinfo paths")
def test_workspace_fallback_uses_deepest_mount(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    mod = _load_script()
    runner_workspace = tmp_path / "runner work"
    workspace_parent = tmp_path / "workspace"
    runner_temp = tmp_path / "temp"
    github_env = tmp_path / "github-env"
    mounts = [
        "1 0 0:1 / / rw - overlay overlay rw",
        rf"2 1 0:2 / {tmp_path}/runner\040work rw - tmpfs tmpfs rw",
    ]
    read_text = Path.read_text

    def read_mountinfo(path: Path, *args, **kwargs) -> str:
        if path == Path("/proc/self/mountinfo"):
            return "\n".join(mounts)
        return read_text(path, *args, **kwargs)

    monkeypatch.setattr(Path, "read_text", read_mountinfo)
    env = {
        "RUNNER_WORKSPACE": str(runner_workspace),
        "GITHUB_WORKSPACE": str(workspace_parent / "repo"),
        "GITHUB_ENV": str(github_env),
    }
    mod.select(env, "x", runner_temp)
    root = workspace_parent / ".soldr-host-ci" / "x"
    assert f"SOLDR_CACHE_DIR={root}\n" in github_env.read_text(encoding="utf-8")
    mod.release(runner_temp)
    assert not root.exists()

    mounts.append(f"3 1 0:3 / {workspace_parent} rw - tmpfs tmpfs rw")
    mod.select(env, "x", runner_temp)
    root = runner_temp / "soldr-host-ci" / "x"
    assert f"SOLDR_CACHE_DIR={root}\n" in github_env.read_text(encoding="utf-8")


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

    mod.select(env, "x", rt)
    store = slot / "host-ci/cache/zccache/daemon-state"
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
    mod.attach_dylint(rt, ws)
    mod.release(rt, success=True)
    assert (slot / ".warm").is_file()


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
    for path, content in ((restored, "new"), (dest, "old")):
        (path / "out").mkdir(parents=True)
        (path / "out" / "artifact.o").write_text(content, encoding="utf-8")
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
    monkeypatch: pytest.MonkeyPatch,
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

    monkeypatch.setattr(mod.shutil, "copytree", interrupted_copy)
    assert (
        mod.main(
            [
                "attach-dylint",
                "--runner-temp",
                str(restored_dylint.runner_temp),
                "--workspace",
                str(restored_dylint.workspace),
            ]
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
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
) -> None:
    restored, dest = restored_dylint.source, restored_dylint.destination
    rename = Path.rename

    def fail_promotion(path: Path, target: Path) -> Path:
        if path.name.endswith(".incoming"):
            assert not dest.exists()
            raise PermissionError("could not promote staged tree")
        return rename(path, target)

    monkeypatch.setattr(Path, "rename", fail_promotion)
    _load_script().attach_dylint(restored_dylint.runner_temp, restored_dylint.workspace)

    assert "::warning::" in capsys.readouterr().out
    assert (dest / "out" / "artifact.o").read_text(encoding="utf-8") == "old"
    assert (dest / "stale").is_file()
    assert not restored.is_symlink()
    assert list(dest.parent.iterdir()) == [dest]
    # A successful fallback build in the workspace cannot bless an old slot.
    mod = _load_script()
    mod.release(restored_dylint.runner_temp, success=True)
    assert not (dest.parent.parent / mod.WARM).exists()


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
    mod.attach_dylint(rt, ws)
    mod.release(rt, success=True)

    github_env.write_text("", encoding="utf-8")
    assert mod.acquire(env, "x", tmp_path / "next-rt", tmp_path / "next-ws") == slot
    _assert_cache_gates(github_env, restores=False, saves=False)


def test_partial_dylint_tree_is_a_cold_miss(tmp_path: Path) -> None:
    mod = _load_script()
    github_env = tmp_path / "github-env"
    env = {
        "FORGE_NODE_CACHE": "1",
        "SOLDR_CACHE_DIR": str(tmp_path / "node"),
        "GITHUB_ENV": str(github_env),
    }
    rt, ws = tmp_path / "rt", tmp_path / "ws"
    slot = mod.acquire(env, "x", rt, ws)
    mod.attach_dylint(rt, ws)
    deps = slot / "dylint-trees" / "target" / "debug" / "deps"
    deps.mkdir(parents=True)
    dependency = deps / "libonce_cell.rmeta"
    dependency.write_bytes(b"metadata")
    sibling = deps / "libproc_macro2.rlib"
    sibling.write_bytes(b"library")
    mod.release(rt, success=True)
    dependency.unlink()

    github_env.write_text("", encoding="utf-8")
    next_ws = tmp_path / "next-ws"
    assert mod.acquire(env, "x", rt, next_ws) == slot
    _assert_cache_gates(github_env, restores=True, saves=False)
    assert not (slot / mod.WARM).exists()
    assert not (next_ws / "target" / "dylint" / "target").is_symlink()

    # If Actions also misses, the compiler must see an empty tree.
    mod.attach_dylint(rt, next_ws)
    assert not sibling.exists()
    assert (next_ws / "target" / "dylint" / "target").is_dir()


def test_daemon_domain_is_real_and_reexported_after_setup(tmp_path: Path) -> None:
    mod = _load_script()
    rt, ws = tmp_path / "runner-temp", tmp_path / "workspace"
    node = tmp_path / "node"
    github_env = tmp_path / "github-env"
    env = {
        "FORGE_NODE_CACHE": "1",
        "SOLDR_CACHE_DIR": str(node / "soldr"),
        "ZCCACHE_CACHE_DIR": str(node / "zccache"),
        "CARGO_HOME": str(node / "cargo"),
        "RUSTUP_HOME": str(node / "rustup"),
        "GITHUB_ENV": str(github_env),
    }
    slot = mod.acquire(env, "x", rt, ws)
    assert slot == node / "zccache" / "soldr-host-ci" / "x"

    # setup-soldr overwrites both variables between acquire and select.
    env["SOLDR_CACHE_DIR"] = str(rt / "setup-soldr-soldr")
    env["ZCCACHE_CACHE_DIR"] = str(rt / "setup-soldr-soldr/cache/zccache")
    github_env.write_text("", encoding="utf-8")
    mod.select(env, "x", rt)

    root = slot / "host-ci"
    assert root.is_dir() and not root.is_symlink()
    assert not (rt / "soldr-host-ci" / "x").is_symlink()
    assert github_env.read_text(encoding="utf-8").splitlines() == [
        f"SOLDR_CACHE_DIR={root}",
        f"ZCCACHE_CACHE_DIR={root / 'cache/zccache'}",
    ]


def test_runner_temp_cannot_claim_a_persistent_slot(tmp_path: Path) -> None:
    mod = _load_script()
    rt = tmp_path / "runner-temp"
    env = {
        "FORGE_NODE_CACHE": "1",
        "SOLDR_CACHE_DIR": str(rt / "setup-soldr-soldr"),
        "ZCCACHE_CACHE_DIR": str(rt / "setup-soldr-soldr/cache/zccache"),
        "CARGO_HOME": str(tmp_path / "cargo"),
        "RUSTUP_HOME": str(tmp_path / "rustup"),
    }
    assert mod.acquire(env, "x", rt, tmp_path / "ws") is None
    assert not (rt / mod.STATE_FILE).exists()


def test_relative_actions_cache_stage_and_attach_roundtrip(tmp_path: Path) -> None:
    """soldr#4442: workspace-relative stage/attach round-trips both Tier-2 and
    Dylint driver into a real non-symlink SOLDR_CACHE_DIR and leaves the
    workspace clean."""
    mod = _load_script()
    ws = tmp_path / "workspace"
    cache_dir = tmp_path / "soldr-cache"
    ws.mkdir()
    cache_dir.mkdir()

    # Seed restored Tier-2 payload under workspace-relative path.
    tier2_stage = ws / mod.ACTIONS_CACHE_STAGE_ROOT / "zccache-daemon-state" / "v1"
    tier2_stage.mkdir(parents=True)
    (tier2_stage / "obj.zst").write_text("cached-bytes", encoding="utf-8")

    assert mod.attach_restored(ws, cache_dir, "tier-2") is True
    assert not (ws / mod.ACTIONS_CACHE_STAGE_ROOT).exists()
    assert not cache_dir.is_symlink()
    assert (
        cache_dir / "cache" / "zccache" / "daemon-state" / "v1" / "obj.zst"
    ).read_text(encoding="utf-8") == "cached-bytes"

    # Stage back for hosted main save and clean up.
    assert mod.stage_save(ws, cache_dir, "tier-2") is True
    assert (
        ws / mod.ACTIONS_CACHE_STAGE_ROOT / "zccache-daemon-state" / "v1" / "obj.zst"
    ).read_text(encoding="utf-8") == "cached-bytes"
    mod.cleanup_stage(ws)
    assert not (ws / mod.ACTIONS_CACHE_STAGE_ROOT).exists()

    # Refuse a symlinked SOLDR_CACHE_DIR (soldr#4420).
    link_cache = tmp_path / "linked-cache"
    link_cache.symlink_to(cache_dir, target_is_directory=True)
    with pytest.raises(ValueError, match="symlink"):
        mod.attach_restored(ws, link_cache, "tier-2")


def test_dell_main_freshness_probe_reports_missing_exact_entries(
    capsys: pytest.CaptureFixture[str],
) -> None:
    """soldr#4442: a trusted Dell main job reports any missing exact Actions
    cache entry visibly without uploading from the Dell."""
    probe_spec = importlib.util.spec_from_file_location(
        "node_cache_probe_4442",
        REPO_ROOT / ".github" / "scripts" / "node_cache_probe.py",
    )
    assert probe_spec is not None and probe_spec.loader is not None
    sys.path.insert(0, str(REPO_ROOT / ".github" / "scripts"))
    probe_mod = importlib.util.module_from_spec(probe_spec)
    sys.modules["node_cache_probe_4442"] = probe_mod
    probe_spec.loader.exec_module(probe_mod)

    records = probe_mod.check_freshness(
        {
            "RUNNER_NAME": "dell-e640-1",
            "FRESHNESS_DYLINT_TREES_KEY": "dylint-foundation-v2-linux-abc",
            "FRESHNESS_DYLINT_TREES_HIT": "false",
            "FRESHNESS_DYLINT_DRIVER_KEY": "dylint-driver-v1-linux-nightly",
            "FRESHNESS_DYLINT_DRIVER_HIT": "true",
        }
    )
    captured = capsys.readouterr().out
    assert records[0].layer == "dylint-trees"
    assert records[0].actions_cache_present is False
    assert records[1].layer == "dylint-driver"
    assert records[1].actions_cache_present is True
    assert (
        "::warning::actions cache fallback missing on main for dylint-trees" in captured
    )
    assert "missing on main for dylint-driver" not in captured


def _fill_pr_shape_env(env: dict[str, str], tmp_path: Path, clone: Path) -> None:
    github_env = tmp_path / "github-env"
    github_env.touch()
    env |= {
        "FORGE_NODE_CACHE_TRUST": "internal",
        "FORGE_NODE_CACHE_RO_SOLDR": str(tmp_path / "ro-soldr"),
        "FORGE_NODE_CACHE_RO_CARGO": str(tmp_path / "ro-cargo"),
        "FORGE_NODE_CACHE_RO_RUSTUP": str(tmp_path / "ro-rustup"),
        "FORGE_NODE_CACHE_DISABLED_REASON": "readonly:soldr,readonly:cargo,readonly:rustup",
        "GITHUB_ENV": str(github_env),
        "ZCCACHE_CACHE_DIR": str(clone),
    }


def test_pr_job_uses_its_writable_zccache_clone_alone(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    """soldr#4618: zccache writable, soldr/cargo/rustup read-only."""
    mod = _load_script()
    clone = tmp_path / "zccache-clone"
    clone.mkdir()
    env: dict[str, str] = {}
    _fill_pr_shape_env(env, tmp_path, clone)
    rt, ws = tmp_path / "rt", tmp_path / "ws"
    slot = mod.acquire(env, "x", rt, ws)
    assert "persistent cache unavailable" not in capsys.readouterr().out
    assert slot == clone.resolve() / "soldr-host-ci" / "x"
    assert not (slot / mod.LEASE).exists()
    assert "FORGE_NODE_CACHE_HELD=1" in Path(env["GITHUB_ENV"]).read_text("utf-8")
    mod.select(env, "x", rt)
    assert f"SOLDR_CACHE_DIR={slot / 'host-ci'}\n" in Path(env["GITHUB_ENV"]).read_text(
        "utf-8"
    )
    mod.release(rt, success=True)


@pytest.mark.parametrize(
    "shape",
    ["zccache-missing", "zccache-not-a-dir", "no-trust-class", "untrusted-class"],
)
def test_pr_shape_without_a_usable_zccache_clone_falls_back(
    tmp_path: Path, capsys: pytest.CaptureFixture[str], shape: str
) -> None:
    mod = _load_script()
    clone = tmp_path / "zccache-clone"
    clone.mkdir()
    env: dict[str, str] = {}
    _fill_pr_shape_env(env, tmp_path, clone)
    if shape == "zccache-missing":
        del env["ZCCACHE_CACHE_DIR"]
    elif shape == "zccache-not-a-dir":
        env["ZCCACHE_CACHE_DIR"] = str(tmp_path / "absent")
    elif shape == "no-trust-class":
        del env["FORGE_NODE_CACHE_TRUST"]
    else:
        env["FORGE_NODE_CACHE_TRUST"] = "fork"
    assert mod.acquire(env, "x", tmp_path / "rt", tmp_path / "ws") is None
    assert "persistent cache unavailable" in capsys.readouterr().out
    assert not (clone / "soldr-host-ci").exists()
    assert "FORGE_NODE_CACHE_HELD" not in Path(env["GITHUB_ENV"]).read_text("utf-8")


def test_tier2_trim_also_runs_on_the_node_cache_path() -> None:
    """soldr#4618: an attached slot is trimmed too, or it grows without bound."""
    body = _step_body(
        WORKFLOW.read_text(encoding="utf-8"),
        "Measure, prune and trim the Tier-2 zccache store (soldr#3120, soldr#3252)",
    )
    if_line = next(
        line.strip() for line in body.splitlines() if line.strip().startswith("if:")
    )
    assert "FORGE_NODE_CACHE_HELD" not in if_line
    assert "--trim" in body


def test_scope_version_separates_soldr_generations_on_a_node_cache(
    tmp_path: Path,
) -> None:
    # One daemon generation owns a root (soldr#3456); the job's setup-soldr
    # daemon and the source-built soldr must not share one node-cache root.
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
    assert github_env.read_text(encoding="utf-8") == f"SOLDR_CACHE_DIR={scoped}\n"

    # Idempotent, and inert without a cache root. A shared root is scoped
    # even when FORGE_NODE_CACHE is not set (concurrent containers).
    module.scope_version({**env, "SOLDR_CACHE_DIR": str(scoped)}, tmp_path)
    module.scope_version({"GITHUB_ENV": str(github_env)}, tmp_path)
    assert github_env.read_text(encoding="utf-8") == f"SOLDR_CACHE_DIR={scoped}\n"
    github_env.write_text("", encoding="utf-8")
    module.scope_version(
        {k: v for k, v in env.items() if k != "FORGE_NODE_CACHE"}, tmp_path
    )
    assert github_env.read_text(encoding="utf-8") == f"SOLDR_CACHE_DIR={scoped}\n"
