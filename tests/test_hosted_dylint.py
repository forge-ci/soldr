"""Regression tests for the hosted producer and consumer (#5931)."""

import shutil
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[1]


@pytest.fixture(autouse=True)
def scripts(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.syspath_prepend(ROOT / ".github/scripts")


HOST = "x86_64-unknown-linux-gnu"
CHANNEL = "nightly-2026-11-13"
ABI = f"{CHANNEL}-{HOST}"
ENV = {
    "GITHUB_EVENT_NAME": "push",
    "GITHUB_REF": "refs/heads/main",
    "GITHUB_REPOSITORY": "forge-ci/soldr",
    "FORGE_CACHE_MODE": "node",
    "FORGE_TRUST": "trusted",
}


@pytest.mark.parametrize(
    ("key", "value"),
    [
        ("GITHUB_EVENT_NAME", "merge_group"),
        ("GITHUB_EVENT_NAME", "pull_request"),
        ("GITHUB_EVENT_NAME", "workflow_dispatch"),
        ("GITHUB_REF", "refs/heads/topic"),
        ("GITHUB_REPOSITORY", "fork/soldr"),
        ("FORGE_TRUST", "internal"),
        ("FORGE_TRUST", "fork"),
        ("FORGE_TRUST", ""),
        ("FORGE_CACHE_MODE", "none"),
    ],
)
def test_refuse_untrusted_or_non_push(key: str, value: str) -> None:
    import hosted_dylint as subject

    assert not subject.parse_publication_permission({**ENV, key: value})


def test_host_lane_survives_prune_and_stages_only_complete_pair(tmp_path: Path) -> None:
    import hosted_dylint as subject

    assert subject.parse_publication_permission(ENV)
    actions = {**ENV, "FORGE_TRUST": "hosted", "FORGE_CACHE_MODE": "actions"}
    assert not subject.parse_publication_permission(actions)
    assert not subject.parse_publication_permission(
        {**actions, "FORGE_SAVE_TO_ACTIONS": "0"}
    )
    assert subject.parse_publication_permission(
        {**actions, "FORGE_SAVE_TO_ACTIONS": "1"}
    )
    root = tmp_path / "target/dylint"
    slot = tmp_path / "dylint-trees/target"
    slot.mkdir(parents=True)
    root.mkdir(parents=True)
    (root / "target").symlink_to(slot)
    (root / "libraries").symlink_to(tmp_path / "old")
    subject.prepare(tmp_path, tmp_path / "cache")
    lane = tmp_path / "target/lint-targets" / f"dylint-{HOST}"
    analysis = lane / "dylint/target" / ABI / HOST / "debug"
    analysis.mkdir(parents=True)
    (analysis / "CACHEDIR.TAG").touch()
    cache = tmp_path / "cache"
    store = cache / "dylint/libraries" / f"{ABI}-0123456789abcdef"
    release = store / "shared/release"
    release.mkdir(parents=True)
    (lane / "dylint/libraries").symlink_to(store)
    shutil.rmtree(lane)
    assert not subject.stage(tmp_path, cache, CHANNEL)
    lib = release / f"libsoldr_dylints@{ABI}.so"
    lib.write_bytes(b"library")
    (release.parent / ".soldr-source-digest-soldr_dylints").write_text("a" * 64)
    (release / "unrelated.so").touch()
    assert not subject.stage(tmp_path, cache, CHANNEL)
    metadata = (
        analysis.relative_to(lane / "dylint/target")
        / "build/soldr-platform/abc/out/libsoldr_platform-abc.rmeta"
    )
    (slot / metadata).parent.mkdir(parents=True)
    (slot / metadata).write_bytes(b"analysis")
    assert not subject.stage(tmp_path, cache, CHANNEL)
    fingerprint = (slot / metadata).parents[1] / "fingerprint/lib-soldr_platform"
    fingerprint.parent.mkdir()
    fingerprint.write_text("0123456789abcdef")
    assert not subject.stage(tmp_path, cache, "nightly-2000-01-01")
    assert not subject.stage(tmp_path, tmp_path / "wrong", CHANNEL)
    (slot / "escape").symlink_to(tmp_path)
    assert not subject.stage(tmp_path, cache, CHANNEL)
    (slot / "escape").unlink()
    retained = tmp_path / "target/host/linux/dylint"
    outside = tmp_path / "outside"
    outside.mkdir()
    (retained / "snapshot").symlink_to(outside)
    assert not subject.stage(tmp_path, cache, CHANNEL)
    assert not list(outside.iterdir())
    (retained / "snapshot").unlink()
    assert subject.stage(tmp_path, cache, CHANNEL)
    assert (root / "target" / metadata).read_bytes() == b"analysis"
    assert (root / "libraries/shared/release" / lib.name).read_bytes() == b"library"
    assert not (root / "libraries/shared/release/unrelated.so").exists()
    assert not (root / "target").is_symlink()
    assert (slot / metadata).exists()


def test_main_lint_rechecks_exact_key_after_success() -> None:
    workflow = (ROOT / ".github/workflows/ci.yml").read_text()
    lint = workflow.split("\n  lint:\n")[1].split("\n  signed-lint:")[0]
    assert lint.index("hosted_dylint.py prepare") < lint.index("--just-rust")
    assert lint.index("--just-rust") < lint.index("id: freshness_dylint_trees")
    assert "lookup-only: true" in lint
    keys = [line for line in lint.splitlines() if "key: dylint-foundation-" in line]
    assert len(keys) == 3
    assert keys[0] == keys[1] == keys[2].removesuffix("${{ env.PR_CACHE_TAG }}")
    assert "steps.freshness_dylint_trees.outcome == 'success'" in lint
    assert "steps.host_dylint.outputs.publish_dylint == 'true'" in lint
    assert "steps.dylint_trees.outputs.cache-hit != 'true'" in lint
    assert "steps.freshness_dylint_trees.outputs.cache-hit != 'true'" in lint
    assert "steps.dylint_trees_stage.outputs.staged == 'true'" in lint
    assert "actions/cache/save@" in lint
    assert (
        lint.count("target/dylint/libraries") == lint.count("target/dylint/target") == 3
    )


def test_consumer_workflow_is_independent_of_publication() -> None:
    workflow = (ROOT / ".github/workflows/ci.yml").read_text()
    lint = workflow.split("\n  lint:\n")[1].split("\n  signed-lint:")[0]
    prepare = lint.split("id: host_dylint")[1].split("      - name:")[0]
    assert "run_lint_full_steps" in prepare
    assert "signed_main_lint" not in prepare
    assert "steps.dylint_trees.outputs.cache-hit" in prepare
    attach = lint.split("Attach restored Dylint trees to the node cache slot")[1]
    assert "signed_main_lint" in attach.split("      - name:")[0]


@pytest.mark.parametrize("event", ["merge_group", "pull_request"])
@pytest.mark.parametrize("node", [True, False])
def test_consumer_writes_stay_private(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, event: str, node: bool
) -> None:
    import sys

    import hosted_dylint as subject

    monkeypatch.chdir(tmp_path)
    output = tmp_path / "outputs"
    env = {
        **ENV,
        "GITHUB_EVENT_NAME": event,
        "GITHUB_OUTPUT": str(output),
        "GITHUB_ENV": str(tmp_path / "env"),
        "FORGE_SAVE_TO_ACTIONS": "1",
        "FORGE_CACHE_WARM": str(int(node)),
        "FORGE_SEED_DYLINT": str(int(not node)),
        "SOLDR_CACHE_DIR": str(tmp_path / "host-ci"),
    }
    for key, value in env.items():
        monkeypatch.setenv(key, value)
    monkeypatch.setattr(
        subject.dylint_toolchain_channel,
        "resolve",
        lambda _: subject.dylint_toolchain_channel.DylintToolchain(CHANNEL, "6.6.0"),
    )
    root = tmp_path / "target/dylint/target"
    if node:
        root.parent.mkdir(parents=True)
        root.symlink_to(tmp_path / "dylint-trees/target")
        root.resolve().mkdir(parents=True)
    unit = root / ABI / HOST / "debug/build/soldr-platform/abc"
    (unit / "out").mkdir(parents=True)
    (unit / "fingerprint").mkdir()
    (unit / "out/libsoldr_platform-abc.rmeta").write_bytes(b"metadata")
    (unit / "fingerprint/lib-soldr_platform").write_text("0" * 16)
    monkeypatch.setattr(
        sys, "argv", ["hosted_dylint.py", "prepare", "" if node else "true"]
    )
    lane = tmp_path / "target/lint-targets" / f"dylint-{HOST}" / "dylint/target"
    monkeypatch.setenv("FORGE_TRUST", "fork")
    subject.main()
    assert not lane.exists()
    monkeypatch.setenv("FORGE_TRUST", "trusted")
    with monkeypatch.context() as missing:
        missing.setenv("FORGE_CACHE_WARM", "0")
        missing.setattr(sys, "argv", ["hosted_dylint.py", "prepare", "false"])
        subject.main()
        assert not lane.exists()
    (unit / "redirect").symlink_to(tmp_path)
    subject.main()
    assert not lane.exists()
    (unit / "redirect").unlink()
    redirect = tmp_path / "target/host"
    redirect.symlink_to(root)
    subject.main()
    assert not (root / "linux").exists()
    redirect.unlink()
    subject.main()
    private = lane / unit.relative_to(root) / "out/libsoldr_platform-abc.rmeta"
    assert private.read_bytes() == b"metadata"
    private.write_bytes(b"changed")
    assert (unit / "out/libsoldr_platform-abc.rmeta").read_bytes() == b"metadata"
    monkeypatch.setattr(sys, "argv", ["hosted_dylint.py", "stage"])
    subject.main()
    assert "publish_dylint=true" not in output.read_text()
    assert "staged=false" in output.read_text()

    # The same validated inputs remain available on a trusted main push.
    shutil.rmtree(tmp_path / "target/host")
    shutil.rmtree(tmp_path / "target/lint-targets")
    monkeypatch.setenv("GITHUB_EVENT_NAME", "push")
    monkeypatch.setattr(
        sys, "argv", ["hosted_dylint.py", "prepare", "" if node else "true"]
    )
    subject.main()
    assert lane.resolve() == root.resolve()
    assert (unit / "out/libsoldr_platform-abc.rmeta").is_file()
    assert "publish_dylint=true" in output.read_text()


@pytest.mark.parametrize("mode", ["node", "actions"])
@pytest.mark.parametrize("redirect", ["", "host", "lint-targets", "dylint"])
def test_main_interrupted_restore(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, mode: str, redirect: str
) -> None:
    import sys

    import hosted_dylint as subject

    monkeypatch.chdir(tmp_path)
    output = tmp_path / "output"
    for key, value in {
        **ENV,
        "FORGE_CACHE_MODE": mode,
        "FORGE_CACHE_WARM": "0",
        "FORGE_SAVE_TO_ACTIONS": "1",
        "SOLDR_CACHE_DIR": str(tmp_path / "cache"),
        "GITHUB_OUTPUT": str(output),
    }.items():
        monkeypatch.setenv(key, value)
    monkeypatch.setattr(sys, "argv", ["hosted_dylint.py", "prepare", ""])
    root = tmp_path / "target/dylint"
    root.parent.mkdir()
    outside = tmp_path / "outside"
    outside.mkdir()
    if redirect:
        (root.parent / redirect).symlink_to(outside)
    for name in ("target", "libraries"):
        (root / name).mkdir(parents=True)
        (root / name / "partial").touch()
    subject.main()
    if redirect:
        assert not output.exists()
        assert not (outside / "linux").exists()
        assert not (outside / f"dylint-{HOST}").exists()
        assert (root / "target/partial").exists()
    else:
        assert not (root / "target/partial").exists()
        assert not (root / "libraries/partial").exists()
        assert "publish_dylint=true" in output.read_text()


def test_restore_admission_precedes_attachment() -> None:
    for workflow in ("ci.yml", "_build-and-test.yml"):
        text = (ROOT / ".github/workflows" / workflow).read_text()
        before = text.split("id: dylint_trees\n")[1].split(
            "attach --layer dylint-trees"
        )[0]
        assert "dylint_restore.py" in before
        assert "steps.dylint_trees.outputs.cache-hit" in before


@pytest.mark.parametrize("partial", [True, False])
def test_cold_node_keeps_only_pristine_links(tmp_path: Path, partial: bool) -> None:
    import hosted_dylint as subject

    root = tmp_path / "target/dylint"
    root.mkdir(parents=True)
    for tree in ("target", "libraries"):
        slot = tmp_path / "dylint-trees" / tree
        slot.mkdir(parents=True)
        (root / tree).symlink_to(slot)
        if partial:
            (slot / "partial").touch()
    subject._admit_producer(tmp_path, tmp_path / "host-ci", ENV, exact_hit=False)
    for tree in ("target", "libraries"):
        assert (root / tree).is_symlink() == (not partial)
