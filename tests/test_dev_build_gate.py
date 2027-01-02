"""Dev-channel soldr builds: the commit gate, immutability and retention."""

from __future__ import annotations

import argparse
import asyncio
import importlib.util
import json
import subprocess
import sys
from collections.abc import Sequence
from dataclasses import dataclass, field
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
    assert "prerelease=True" in source and "latest=False" in source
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
                "_release_control/.github/scripts/release_plan.py",
                "_release_control/.github/scripts/pypi_preflight.py",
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
    checkouts = [
        step
        for step in job["steps"]
        if str(step.get("uses", "")).startswith("actions/checkout@")
    ]
    assert checkouts, job_name
    for checkout in checkouts:
        with_cfg = checkout.get("with") or {}
        checkout_root = tmp_path / str(with_cfg.get("path") or "")
        for raw_entry in str(with_cfg["sparse-checkout"]).splitlines():
            entry = raw_entry.strip()
            if not entry:
                continue
            if "*" in entry:
                for src in ROOT.glob(entry):
                    rel = src.relative_to(ROOT)
                    dst = checkout_root / rel
                    dst.parent.mkdir(parents=True, exist_ok=True)
                    shutil.copyfile(src, dst)
            else:
                src = ROOT / entry
                dst = checkout_root / entry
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


@dataclass(frozen=True)
class _GhReply:
    returncode: int
    stdout: str = ""
    stderr: str = ""


@dataclass
class _FakeGh:
    replies: list[_GhReply]
    calls: list[list[str]] = field(default_factory=list)

    def __call__(self, args: Sequence[str]) -> subprocess.CompletedProcess[str]:
        cmd = list(args)
        self.calls.append(cmd)
        reply = self.replies.pop(0) if self.replies else _GhReply(0)
        return subprocess.CompletedProcess(
            cmd, reply.returncode, reply.stdout, reply.stderr
        )


REPO = "forge-ci/soldr"
TAG = f"dev-{SHA}"


def _make_dev_dist(tmp_path: Path) -> Path:
    dist = tmp_path / "dev-dist"
    dist.mkdir()
    (dist / "soldr-x86_64-unknown-linux-gnu.tar.zst").write_bytes(b"archive-bytes")
    return dist


def _draft_view_json(archive_names: Sequence[str], *, is_draft: bool = True) -> str:
    assets = [
        {"name": item_name, "size": item_size}
        for name in archive_names
        for item_name, item_size in ((name, 13), (f"{name}.sha256", 96))
    ]
    return json.dumps({"isDraft": is_draft, "assets": assets})


def test_ensure_tag_creates_missing_tag_via_git_refs_api() -> None:
    run = _FakeGh(
        [
            _GhReply(1, stderr="gh: Not Found (HTTP 404)"),
            _GhReply(0, stdout='{"ref": "refs/tags/' + TAG + '"}'),
        ]
    )
    state = asyncio.run(gate.ensure_tag(REPO, TAG, SHA, run=run))
    assert state == gate.TagState.CREATED
    assert run.calls == [
        ["gh", "api", f"repos/{REPO}/git/ref/tags/{TAG}"],
        [
            "gh",
            "api",
            f"repos/{REPO}/git/refs",
            "-X",
            "POST",
            "-f",
            f"ref=refs/tags/{TAG}",
            "-f",
            f"sha={SHA}",
        ],
    ]


def test_ensure_tag_skips_when_tag_already_exists() -> None:
    run = _FakeGh([_GhReply(0, stdout='{"ref": "refs/tags/' + TAG + '"}')])
    state = asyncio.run(gate.ensure_tag(REPO, TAG, SHA, run=run))
    assert state == gate.TagState.EXISTING
    assert run.calls == [["gh", "api", f"repos/{REPO}/git/ref/tags/{TAG}"]]


@pytest.mark.parametrize(
    "stderr",
    [
        "gh: Resource not accessible by integration (HTTP 403)",
        "gh: Internal Server Error (HTTP 500)",
        "connection refused",
        "",
    ],
)
def test_ensure_tag_fails_loudly_on_non_404_get_error(stderr: str) -> None:
    run = _FakeGh([_GhReply(1, stderr=stderr)])
    with pytest.raises(gate.GateError, match="failed to check tag"):
        asyncio.run(gate.ensure_tag(REPO, TAG, SHA, run=run))
    assert len(run.calls) == 1


def test_ensure_tag_fails_loudly_on_post_error() -> None:
    run = _FakeGh(
        [
            _GhReply(1, stderr="gh: Not Found (HTTP 404)"),
            _GhReply(1, stderr="HTTP 403: Resource not accessible by integration"),
        ]
    )
    with pytest.raises(gate.GateError, match="HTTP 403"):
        asyncio.run(gate.ensure_tag(REPO, TAG, SHA, run=run))
    assert len(run.calls) == 2


def test_publish_creates_missing_tag_before_draft_release_then_verifies_and_publishes(
    tmp_path: Path,
) -> None:
    dist = _make_dev_dist(tmp_path)
    run = _FakeGh(
        [
            _GhReply(1, stderr="release not found"),
            _GhReply(1, stderr="gh: Not Found (HTTP 404)"),
            _GhReply(0, stdout="{}"),
            _GhReply(0, stdout=""),
            _GhReply(
                0,
                stdout=_draft_view_json(["soldr-x86_64-unknown-linux-gnu.tar.zst"]),
            ),
            _GhReply(0, stdout=""),
        ]
    )
    assert (
        asyncio.run(
            gate.publish_dev_release(
                sha=SHA,
                repo=REPO,
                dist=dist,
                built_by="soldr 0.9.69",
                run=run,
            )
        )
        == 0
    )
    verbs = [call[:3] for call in run.calls]
    assert verbs == [
        ["gh", "release", "view"],
        ["gh", "api", f"repos/{REPO}/git/ref/tags/{TAG}"],
        ["gh", "api", f"repos/{REPO}/git/refs"],
        ["gh", "release", "create"],
        ["gh", "release", "view"],
        ["gh", "release", "edit"],
    ]
    create_call = run.calls[3]
    assert "--draft" in create_call
    assert "--prerelease" in create_call
    assert "--latest=false" in create_call
    assert create_call[create_call.index("--target") + 1] == SHA
    edit_call = run.calls[5]
    assert "--draft=false" in edit_call
    assert "--prerelease" in edit_call
    assert "--latest=false" in edit_call


def test_publish_skips_tag_create_when_tag_exists_and_publishes_draft(
    tmp_path: Path,
) -> None:
    dist = _make_dev_dist(tmp_path)
    run = _FakeGh(
        [
            _GhReply(1, stderr="release not found"),
            _GhReply(0, stdout='{"ref": "refs/tags/' + TAG + '"}'),
            _GhReply(0, stdout=""),
            _GhReply(
                0,
                stdout=_draft_view_json(["soldr-x86_64-unknown-linux-gnu.tar.zst"]),
            ),
            _GhReply(0, stdout=""),
        ]
    )
    assert (
        asyncio.run(
            gate.publish_dev_release(
                sha=SHA,
                repo=REPO,
                dist=dist,
                built_by="soldr 0.9.69",
                run=run,
            )
        )
        == 0
    )
    verbs = [call[:3] for call in run.calls]
    assert verbs == [
        ["gh", "release", "view"],
        ["gh", "api", f"repos/{REPO}/git/ref/tags/{TAG}"],
        ["gh", "release", "create"],
        ["gh", "release", "view"],
        ["gh", "release", "edit"],
    ]


def test_publish_aborts_before_release_create_on_non_404_tag_get_error(
    tmp_path: Path,
) -> None:
    dist = _make_dev_dist(tmp_path)
    run = _FakeGh(
        [
            _GhReply(1, stderr="release not found"),
            _GhReply(1, stderr="HTTP 403: Resource not accessible by integration"),
        ]
    )
    with pytest.raises(gate.GateError, match="HTTP 403"):
        asyncio.run(
            gate.publish_dev_release(
                sha=SHA,
                repo=REPO,
                dist=dist,
                built_by="soldr 0.9.69",
                run=run,
            )
        )
    assert len(run.calls) == 2
    assert all(call[:3] != ["gh", "release", "create"] for call in run.calls)


def test_publish_refuses_to_publish_incomplete_draft(tmp_path: Path) -> None:
    dist = _make_dev_dist(tmp_path)
    incomplete = json.dumps(
        {
            "isDraft": True,
            "assets": [{"name": "soldr-x86_64-unknown-linux-gnu.tar.zst", "size": 13}],
        }
    )
    run = _FakeGh(
        [
            _GhReply(1, stderr="release not found"),
            _GhReply(0, stdout="{}"),
            _GhReply(0, stdout=""),
            _GhReply(0, stdout=incomplete),
        ]
    )
    with pytest.raises(gate.GateError, match="incomplete"):
        asyncio.run(
            gate.publish_dev_release(
                sha=SHA,
                repo=REPO,
                dist=dist,
                built_by="soldr 0.9.69",
                run=run,
            )
        )
    assert all(call[:3] != ["gh", "release", "edit"] for call in run.calls)


def test_publish_resumes_existing_draft_with_clobber_and_publishes(
    tmp_path: Path,
) -> None:
    dist = _make_dev_dist(tmp_path)
    run = _FakeGh(
        [
            _GhReply(0, stdout=json.dumps({"isDraft": True, "assets": []})),
            _GhReply(0, stdout="{}"),
            _GhReply(0, stdout=""),
            _GhReply(
                0,
                stdout=_draft_view_json(["soldr-x86_64-unknown-linux-gnu.tar.zst"]),
            ),
            _GhReply(0, stdout=""),
        ]
    )
    assert (
        asyncio.run(
            gate.publish_dev_release(
                sha=SHA,
                repo=REPO,
                dist=dist,
                built_by="soldr 0.9.69",
                run=run,
            )
        )
        == 0
    )
    verbs = [call[:3] for call in run.calls]
    assert verbs == [
        ["gh", "release", "view"],
        ["gh", "api", f"repos/{REPO}/git/ref/tags/{TAG}"],
        ["gh", "release", "upload"],
        ["gh", "release", "view"],
        ["gh", "release", "edit"],
    ]
    assert "--clobber" in run.calls[2]


def test_publish_skips_when_published_release_already_has_identical_assets(
    tmp_path: Path,
) -> None:
    dist = _make_dev_dist(tmp_path)
    archive_name = "soldr-x86_64-unknown-linux-gnu.tar.zst"
    digest = gate._sha256(dist / archive_name)
    published_dir = dist / ".published"
    published_dir.mkdir()
    (published_dir / f"{archive_name}.sha256").write_text(
        f"{digest}  {archive_name}\n", encoding="utf-8"
    )
    run = _FakeGh(
        [
            _GhReply(
                0,
                stdout=_draft_view_json([archive_name], is_draft=False),
            ),
            _GhReply(0, stdout=""),
        ]
    )
    assert (
        asyncio.run(
            gate.publish_dev_release(
                sha=SHA,
                repo=REPO,
                dist=dist,
                built_by="soldr 0.9.69",
                run=run,
            )
        )
        == 0
    )
    verbs = [call[:3] for call in run.calls]
    assert verbs == [
        ["gh", "release", "view"],
        ["gh", "release", "download"],
    ]


def test_auto_release_dev_publish_has_immutable_release_permissions() -> None:
    workflow = yaml.safe_load(
        (ROOT / ".github" / "workflows" / "auto-release.yml").read_text(
            encoding="utf-8"
        )
    )
    perms = (
        workflow["jobs"]["dev_publish"].get("permissions") or workflow["permissions"]
    )
    assert perms["contents"] == "write"
    assert perms["attestations"] == "write"
    assert perms["id-token"] == "write"


def test_release_asset_deadlines(tmp_path: Path) -> None:
    deadlines: list[float] = []

    async def record(plan):
        deadlines.append(plan.policy.deadline_secs)
        return await gate._runner_to_transport(
            lambda argv: subprocess.CompletedProcess(argv, 0, "{}", "")
        )(plan)

    client = gate.GhClient(transport=record)
    repo, tag = "forge-ci/soldr", f"dev-{SHA}"
    files = [str(tmp_path / "soldr-x86_64-unknown-linux-gnu.tar.zst")]
    asyncio.run(client.create_draft_release(repo, tag, SHA, files, built_by="soldr"))
    asyncio.run(client.upload_release_assets(repo, tag, files))
    asyncio.run(client.download_asset(repo, tag, "*.tar.zst", tmp_path))
    asyncio.run(client.view_release(repo, tag))
    assert deadlines == [600.0, 600.0, 600.0, 30.0]


@pytest.mark.parametrize(
    ("raw", "expected"), [("true", True), ("false", False), ("", False)]
)
def test_workflow_boolean_inputs_are_read_as_written(raw: str, expected: bool) -> None:
    assert gate.parse_bool_flag(raw) is expected


def test_an_unknown_boolean_is_refused() -> None:
    with pytest.raises(argparse.ArgumentTypeError):
        gate.parse_bool_flag("maybe")


def test_only_the_shared_cache_build_is_packaged_from_the_dev_profile() -> None:
    target = "x86_64-unknown-linux-gnu"
    assert gate.release_dir_args(target, shared_cache=False) == ()
    assert gate.release_dir_args(target, shared_cache=True) == (
        "--release-dir",
        f"target/{target}/debug",
    )
