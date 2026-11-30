"""forge-ci/gh-runner#405: Dell jobs use the node-local cache mount.

On a forge Dell the job container gets a persistent per-tenant cache and
``FORGE_NODE_CACHE=1``. The actions/cache restore/save steps (4-7 min per job)
depend on whether the job holds a slot and whether the slot is warm.
"""

import importlib.util
import sys
import tarfile
from dataclasses import dataclass
from pathlib import Path

import pytest

REPO_ROOT = Path(__file__).resolve().parents[1]
WORKFLOW = REPO_ROOT / ".github" / "workflows" / "_build-and-test.yml"
SCRIPT = REPO_ROOT / ".github" / "scripts" / "node_cache_domain.py"
RESTORE_GATE = "FORGE_NODE_CACHE_WARM"
SAVE_GATE = "FORGE_NODE_CACHE_HELD"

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


def test_canonical_domain_and_dylint_paths() -> None:
    workflow = WORKFLOW.read_text(encoding="utf-8")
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
    mod.select(env, "x", tmp_path / "late")
    root = tmp_path / "late" / "soldr-host-ci" / "x"
    assert github_env.read_text(encoding="utf-8").splitlines() == [
        f"SOLDR_CACHE_DIR={root}",
        f"ZCCACHE_CACHE_DIR={root / 'cache/zccache'}",
        f"SOLDR_MANAGED_ZCCACHE_CACHE_DIR={root / 'cache/zccache'}",
    ]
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
        f"SOLDR_MANAGED_ZCCACHE_CACHE_DIR={root / 'cache/zccache'}",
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


def test_tier_two_archive_path_is_the_same_on_both_runner_fleets() -> None:
    workflow = WORKFLOW.read_text(encoding="utf-8")
    for name in (ACTIONS_CACHE_STEPS[0], ACTIONS_CACHE_STEPS[-1]):
        assert "path: target/.soldr-tier2/daemon-state" in _step_body(workflow, name)


def test_tier_two_archive_moves_between_real_runner_directories(tmp_path: Path) -> None:
    script = _load_script()
    hosted = tmp_path / "hosted"
    hosted_domain = tmp_path / "temp" / "host-ci"
    dell = tmp_path / "dell"
    dell_domain = tmp_path / "persistent" / "host-ci"
    path = Path("target/.soldr-tier2/daemon-state")
    store = Path("cache/zccache/daemon-state")
    generation = "embedded-v1-soldr-daemon-existing"
    source = hosted_domain / store / generation
    source.mkdir(parents=True)
    (source / "index.bin").write_bytes(b"archive index")

    script.stage_tier_two_archive(hosted, hosted_domain)
    assert not (hosted / path).parent.is_symlink()
    assert (hosted / path / generation / "index.bin").read_bytes() == b"archive index"
    assert (source / "index.bin").is_file()

    archive = tmp_path / "cache.tar"
    with tarfile.open(archive, "w") as output:
        output.add(hosted / path, arcname=str(path))
    dell.mkdir()
    with tarfile.open(archive) as saved:
        saved.extractall(dell, filter="data")

    local = dell_domain / store / generation
    local.mkdir(parents=True)
    (local / "index.bin").write_bytes(b"newer local index")
    (dell / path / "embedded-v1-soldr-daemon-seed").mkdir()
    (dell / path / "embedded-v1-soldr-daemon-seed" / "index.bin").write_bytes(b"seed")
    script.import_tier_two_archive(dell, dell_domain)
    assert (local / "index.bin").read_bytes() == b"newer local index"
    assert (
        dell_domain / store / "embedded-v1-soldr-daemon-seed" / "index.bin"
    ).read_bytes() == b"seed"


def test_restored_tier_two_store_retains_both_lineages_on_another_runner(
    tmp_path: Path,
) -> None:
    script = _load_script()
    domain = tmp_path / "persistent" / "host-ci"
    source = tmp_path / "dell-temp/soldr-source-driver/linux/debug/soldr-daemon"
    bootstrap = tmp_path / "dell-tools/setup-soldr/bin/soldr-daemon"
    store = domain / "cache/zccache/daemon-state"
    lineages = {
        "bootstrap": "/hosted-temp/setup-soldr/bin/soldr-daemon",
        "source": "/hosted-temp/soldr-source-driver/linux/debug/soldr-daemon",
        "other": "/another-job/debug/soldr-daemon",
    }
    for name, lineage in lineages.items():
        marker = store / f"embedded-v1-soldr-daemon-{name}" / "image-source"
        marker.parent.mkdir(parents=True)
        marker.write_text(lineage, encoding="utf-8")

    script.rebase_tier_two_lineages(store, source, bootstrap)
    for name, lineage in {
        "bootstrap": str(bootstrap),
        "source": str(source),
        "other": lineages["other"],
    }.items():
        marker = store / f"embedded-v1-soldr-daemon-{name}" / "image-source"
        assert marker.read_text(encoding="utf-8") == lineage
