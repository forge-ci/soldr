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
