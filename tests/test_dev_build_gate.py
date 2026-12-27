"""Dev-channel soldr builds: the commit gate, immutability and retention."""

from __future__ import annotations

import importlib.util
import sys
from pathlib import Path

import pytest
import yaml

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / ".github" / "scripts" / "dev_build_gate.py"
spec = importlib.util.spec_from_file_location("dev_build_gate", SCRIPT)
assert spec and spec.loader
gate = importlib.util.module_from_spec(spec)
sys.modules["dev_build_gate"] = gate
spec.loader.exec_module(gate)
SHA = "b" * 40


def green_push_run(**overrides) -> dict:
    run = {
        "event": "push",
        "head_branch": "main",
        "head_sha": SHA,
        "path": ".github/workflows/ci.yml",
        "status": "completed",
        "conclusion": "success",
        "html_url": "https://example.invalid/run/1",
    }
    run.update(overrides)
    return run


def merged_pr() -> list[dict]:
    return [{"number": 7, "merged_at": "2026-11-29T00:00:00Z", "merge_commit_sha": SHA}]


def test_tag_and_asset_names_are_derived_from_the_commit_only():
    assert gate.dev_tag(SHA) == f"dev-{SHA}"
    assert gate.asset_name("x86_64-unknown-linux-gnu") == (
        "soldr-x86_64-unknown-linux-gnu.tar.zst"
    )
    with pytest.raises(gate.GateError):
        gate.dev_tag("abc1234")


def test_green_main_push_ci_on_a_merged_main_commit_passes():
    proof = gate.evaluate(
        SHA, compare_status="behind", pulls=merged_pr(), runs=[green_push_run()]
    )
    assert "run/1" in proof


def test_head_of_main_is_on_main():
    gate.evaluate(
        SHA, compare_status="identical", pulls=merged_pr(), runs=[green_push_run()]
    )


@pytest.mark.parametrize("status", ["ahead", "diverged", ""])
def test_commit_not_on_main_is_refused_even_with_force(status):
    with pytest.raises(gate.GateError, match="not on main"):
        gate.evaluate(
            SHA, compare_status=status, pulls=merged_pr(), runs=[], force=True
        )


def test_commit_without_a_merged_pr_is_refused():
    with pytest.raises(gate.GateError, match="merged pull request"):
        gate.evaluate(SHA, compare_status="behind", pulls=[], runs=[green_push_run()])
    unmerged = [{"number": 7, "merged_at": None, "merge_commit_sha": SHA}]
    with pytest.raises(gate.GateError, match="merged pull request"):
        gate.evaluate(
            SHA, compare_status="behind", pulls=unmerged, runs=[green_push_run()]
        )


@pytest.mark.parametrize(
    "bad",
    [
        {"conclusion": "failure"},
        {"status": "in_progress", "conclusion": None},
        {"event": "pull_request"},
        {"event": "workflow_dispatch"},
        {"head_sha": "c" * 40},
        {"path": ".github/workflows/auto-release.yml"},
    ],
)
def test_missing_green_main_push_ci_is_refused(bad):
    with pytest.raises(gate.GateError, match="main-push CI"):
        gate.evaluate(
            SHA,
            compare_status="behind",
            pulls=merged_pr(),
            runs=[green_push_run(**bad)],
        )


def test_force_skips_only_the_ci_proof():
    proof = gate.evaluate(
        SHA, compare_status="behind", pulls=merged_pr(), runs=[], force=True
    )
    assert "force" in proof
    with pytest.raises(gate.GateError, match="merged pull request"):
        gate.evaluate(SHA, compare_status="behind", pulls=[], runs=[], force=True)


def test_short_or_uppercase_sha_is_refused():
    for sha in ("abc", "B" * 40):
        with pytest.raises(gate.GateError, match="40"):
            gate.evaluate(
                sha, compare_status="behind", pulls=merged_pr(), runs=[green_push_run()]
            )


def test_republish_with_identical_bytes_is_a_noop_and_different_bytes_fail():
    name = gate.asset_name("x86_64-unknown-linux-gnu")
    assert gate.republish_action({}, name, "1" * 64) == "upload"
    assert gate.republish_action({name: "1" * 64}, name, "1" * 64) == "skip"
    with pytest.raises(gate.GateError, match="different bytes"):
        gate.republish_action({name: "1" * 64}, name, "2" * 64)


def test_collect_renames_the_release_archive_to_the_dev_asset(tmp_path):
    dist = tmp_path / "dist"
    dist.mkdir()
    (dist / "soldr-v0.9.64-x86_64-unknown-linux-gnu.tar.zst").write_bytes(b"x")
    (dist / "soldr-v0.9.64-x86_64-unknown-linux-gnu-symbols.tar.zst").write_bytes(b"y")
    out = gate.collect_archive(dist, tmp_path / "out", "x86_64-unknown-linux-gnu")
    assert out.name == "soldr-x86_64-unknown-linux-gnu.tar.zst"
    assert out.read_bytes() == b"x"
    with pytest.raises(gate.GateError):
        gate.collect_archive(dist, tmp_path / "out", "aarch64-unknown-linux-gnu")


def test_retention_keeps_the_newest_dev_prereleases_only():
    releases = [
        {
            "tag_name": f"dev-{c * 40}",
            "prerelease": True,
            "created_at": f"2026-11-0{i}T00:00:00Z",
        }
        for i, c in enumerate("123456", start=1)
    ] + [
        {
            "tag_name": "v0.9.63",
            "prerelease": False,
            "created_at": "2026-10-01T00:00:00Z",
        },
        {
            "tag_name": "dev-notasha",
            "prerelease": True,
            "created_at": "2026-01-01T00:00:00Z",
        },
        {
            "tag_name": f"dev-{'9' * 40}",
            "prerelease": False,
            "created_at": "2026-01-01T00:00:00Z",
        },
    ]
    doomed = gate.prune_plan(releases, keep=4)
    assert doomed == [f"dev-{'2' * 40}", f"dev-{'1' * 40}"]
    with pytest.raises(gate.GateError):
        gate.prune_plan(releases, keep=0)


def test_auto_release_dev_channel_never_runs_the_production_path():
    workflow = yaml.safe_load(
        (ROOT / ".github" / "workflows" / "auto-release.yml").read_text()
    )
    on = workflow.get("on", workflow.get(True))
    channel = on["workflow_dispatch"]["inputs"]["channel"]
    assert channel["default"] == "release"
    assert set(channel["options"]) == {"release", "dev"}
    jobs = workflow["jobs"]
    assert "inputs.channel != 'dev'" in jobs["prepare"]["if"]
    assert "inputs.channel == 'dev'" in str(jobs["dev_gate"]["if"])
    for name in ("dev_build", "dev_publish"):
        assert "dev_gate" in jobs[name]["needs"], name
        assert (
            jobs[name]["if"] == "${{ fromJSON(needs.dev_gate.outputs.plan).run_dev }}"
        ), name
    text = (ROOT / ".github" / "workflows" / "auto-release.yml").read_text()
    publish = str(jobs["dev_publish"])
    assert "dev_build_gate.py publish" in publish
    source = SCRIPT.read_text()
    assert '"--prerelease",' in source and '"--latest=false",' in source
    assert "pypi" not in publish.lower() and "npm" not in publish.lower()
    assert "SOLDR_BUILD_COMMIT" in str(jobs["dev_build"])
    assert "macos" not in str(jobs["dev_build"]["runs-on"])
    assert "dev_build_gate.py" in text


def test_workspace_version_matches_the_release_archive_form():
    assert gate.workspace_version(ROOT / "Cargo.toml").startswith("v0.")


def test_package_chain_matches_the_release_scripts_and_threads_source_commits():
    env = gate.parse_env_file("CRGX_SOURCE_COMMIT=abc\nCARGO_CHEF_SOURCE_COMMIT=def\n")
    steps = gate.package_steps("x86_64-unknown-linux-gnu", "v0.9.64", SHA, env)
    names = [Path(step[0]).name for step in steps]
    assert names == [
        "stage_release_binaries.py",
        "release_manifest.py",
        "verify_release_manifest.py",
        "package_release_archive.py",
        "release_archive_smoke.py",
    ]
    manifest = steps[1]
    assert manifest[manifest.index("--crgx-source-commit") + 1] == "abc"
    assert manifest[manifest.index("--commit-sha") + 1] == SHA
    for step in steps:
        assert (ROOT / step[0]).is_file(), step[0]


def test_publish_plan_creates_once_with_every_asset_and_never_extends():
    name = gate.asset_name("x86_64-unknown-linux-gnu")
    digests = {name: "1" * 64}
    assert gate.publish_plan(None, digests) == "create"
    assert gate.publish_plan({name: "1" * 64}, digests) == "skip"
    # GitHub immutable releases cannot gain assets after publication.
    with pytest.raises(gate.GateError, match="immutable"):
        gate.publish_plan({}, digests)
    with pytest.raises(gate.GateError, match="different bytes"):
        gate.publish_plan({name: "2" * 64}, digests)


@pytest.mark.parametrize(
    ("job_name", "scripts"),
    [
        (
            "prepare",
            [
                ".github/scripts/release_full_ci_gate.py",
                ".github/scripts/release_completeness.py",
                ".github/scripts/release_detect.py",
                ".github/scripts/release_plan.py",
            ],
        ),
        (
            "full_ci_gate",
            [
                ".github/scripts/release_full_ci_gate.py",
                ".github/scripts/release_promotion_gate.py",
            ],
        ),
        ("verify_github_release", [".github/scripts/verify_github_release_assets.py"]),
        (
            "release-completeness",
            [
                ".github/scripts/release_plan.py",
                ".github/scripts/release_completeness.py",
            ],
        ),
        ("dev_gate", [".github/scripts/dev_build_gate.py"]),
    ],
)
def test_auto_release_forge_quick_scripts_run_from_sparse_checkout(
    tmp_path: Path, job_name: str, scripts: list[str]
) -> None:
    """soldr#5640: every forge-quick release script imports cleanly from its declared sparse-checkout."""
    import shutil
    import sys

    from soldr._process import run_captured

    workflow = yaml.safe_load(
        (ROOT / ".github" / "workflows" / "auto-release.yml").read_text(
            encoding="utf-8"
        )
    )
    job = workflow["jobs"][job_name]
    checkout = next(
        step
        for step in job["steps"]
        if str(step.get("uses", "")).startswith("actions/checkout@")
    )
    for raw_entry in str(checkout["with"]["sparse-checkout"]).splitlines():
        entry = raw_entry.strip()
        if not entry:
            continue
        if "*" in entry:
            for src in ROOT.glob(entry):
                rel = src.relative_to(ROOT)
                dst = tmp_path / rel
                dst.parent.mkdir(parents=True, exist_ok=True)
                shutil.copyfile(src, dst)
        else:
            src = ROOT / entry
            dst = tmp_path / entry
            dst.parent.mkdir(parents=True, exist_ok=True)
            if src.is_dir():
                shutil.copytree(src, dst)
            else:
                shutil.copyfile(src, dst)
    for script in scripts:
        proc = run_captured(
            [sys.executable, "-E", "-s", str(tmp_path / script), "--help"],
            capture_output=True,
            text=True,
            cwd=tmp_path,
            check=False,
        )
        assert proc.returncode == 0, f"{job_name}/{script} failed: {proc.stderr}"
