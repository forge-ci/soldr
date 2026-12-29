"""Unit & async cancellation tests for #5719 workflow & shell tool migrations."""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import asyncio
import io
import json
import stat
import sys
import tarfile
import zipfile
from pathlib import Path

import pytest
from conftest import load_script_module

ROOT = Path(__file__).resolve().parent.parent
for _p in (ROOT / "src", ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))  # pyright: ignore[reportSysPathMutation]

from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncCommandOutcome,
    AsyncGitClient,
    AsyncGitError,
    AsyncGitErrorKind,
    AsyncGitHubError,
    AsyncGitHubErrorKind,
    AsyncGitManifest,
    AsyncGitOptions,
    AsyncInvocationPlan,
    CancellationToken,
    CleanupState,
    CommitId,
    GitConfigKey,
    PartialOutputStatus,
    PipeDrainState,
    RefSpec,
    RemoteName,
    RepoSlug,
    TerminationReason,
)
from _tools.async_git_manifest import (  # noqa: E402  # pylint: disable=wrong-import-position
    CatFileBatchCheckObjectsRequest,
    CloneRequest,
    CloneUrl,
    FetchOidsStdinRequest,
    PushBranchRequest,
    RemoteAddRequest,
)

from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position

PURGE = load_script_module(
    ROOT / ".github" / "scripts" / "purge_actions_caches.py",
    "soldr_purge_actions_caches",
)
PREFETCH = load_script_module(
    ROOT / ".github" / "scripts" / "prefetch_proof_blobs.py",
    "soldr_prefetch_proof_blobs",
)
FETCH_TOOL = load_script_module(
    ROOT / ".github" / "scripts" / "fetch_or_build_tool.py",
    "soldr_fetch_or_build_tool",
)
ZIGBUILD = load_script_module(
    ROOT / ".github" / "scripts" / "prefetch_zigbuild_toolchain.py",
    "soldr_prefetch_zigbuild_toolchain",
)
PUBLISH = load_script_module(
    ROOT / "bench" / "publish_benchmark_stats.py",
    "soldr_publish_benchmark_stats",
)


def _ok_outcome(stdout: bytes = b"", returncode: int = 0) -> AsyncCommandOutcome:
    return AsyncCommandOutcome(
        reason=TerminationReason.COMPLETED,
        returncode=returncode,
        stdout=stdout,
        stderr=b"",
        partial=PartialOutputStatus(
            stdout=PipeDrainState.COMPLETE,
            stderr=PipeDrainState.COMPLETE,
            cleanup=CleanupState.NOT_NEEDED,
        ),
        elapsed_secs=0.01,
    )


def _cancelled_outcome() -> AsyncCommandOutcome:
    return AsyncCommandOutcome(
        reason=TerminationReason.CANCELLED,
        returncode=None,
        stdout=b"",
        stderr=b"",
        partial=PartialOutputStatus(
            stdout=PipeDrainState.PARTIAL,
            stderr=PipeDrainState.PARTIAL,
            cleanup=CleanupState.TREE_VERIFIED,
        ),
        elapsed_secs=0.01,
    )


def test_async_git_manifest_golden_argv_and_credential_rejection(
    tmp_path: Path,
) -> None:
    manifest = AsyncGitManifest(tmp_path, AsyncGitOptions())
    oid = CommitId("a" * 40)

    batch_plan = manifest.render(CatFileBatchCheckObjectsRequest(oids=(oid,)))
    assert batch_plan.argv == (
        "git",
        "--no-optional-locks",
        "--no-lazy-fetch",
        "cat-file",
        "--batch-check=%(objectname) %(objecttype)",
    )
    assert batch_plan.policy.stdin_data == f"{oid.value}\n".encode("utf-8")

    fetch_plan = manifest.render(
        FetchOidsStdinRequest(remote=RemoteName("origin"), oids=(oid,))
    )
    assert fetch_plan.argv == (
        "git",
        "--no-optional-locks",
        "-c",
        "fetch.negotiationAlgorithm=noop",
        "fetch",
        "origin",
        "--quiet",
        "--no-tags",
        "--no-write-fetch-head",
        "--recurse-submodules=no",
        "--no-auto-maintenance",
        "--filter=blob:none",
        "--stdin",
    )
    assert fetch_plan.policy.stdin_data == f"{oid.value}\n".encode("utf-8")

    auth_cfg = tmp_path / "auth.gitconfig"
    clone_plan = manifest.render(
        CloneRequest(
            source=CloneUrl("https://github.com/forge-ci/soldr.git"),
            dest=tmp_path / "dest",
            branch=RefSpec("benchmark-stats"),
            depth=49,
            git_config_global=auth_cfg,
        )
    )
    assert clone_plan.argv == (
        "git",
        "--no-optional-locks",
        "clone",
        "--depth",
        "49",
        "--branch",
        "benchmark-stats",
        "--",
        "https://github.com/forge-ci/soldr.git",
        str(tmp_path / "dest"),
    )
    assert len(clone_plan.policy.env_overrides) == 1
    assert clone_plan.policy.env_overrides[0].key is EnvKey.GIT_CONFIG_GLOBAL
    assert clone_plan.policy.env_overrides[0].value == str(auth_cfg)

    push_plan = manifest.render(
        PushBranchRequest(
            remote=RemoteName("origin"),
            branch=RefSpec("benchmark-stats"),
            force=True,
            git_config_global=auth_cfg,
        )
    )
    assert push_plan.argv == (
        "git",
        "--no-optional-locks",
        "push",
        "--force",
        "--",
        "origin",
        "benchmark-stats",
    )
    assert push_plan.policy.env_overrides[0].key is EnvKey.GIT_CONFIG_GLOBAL

    # Credential-bearing URLs and option-like URLs are rejected at construction.
    with pytest.raises(ValueError, match="must not embed credentials"):
        CloneRequest(
            source=CloneUrl(
                "https://x-access-token:ghs_secret123@github.com/forge-ci/soldr.git"
            ),
            dest=tmp_path / "dest",
        )
    with pytest.raises(ValueError, match="must not embed credentials"):
        RemoteAddRequest(
            remote=RemoteName("origin"),
            url="https://x-access-token:secret@github.com/forge-ci/soldr.git",
        )
    with pytest.raises(ValueError, match="invalid Git remote URL"):
        CloneRequest(source=CloneUrl("--upload-pack=evil"), dest=tmp_path / "dest")


def test_purge_actions_caches_deletes_matches_and_respects_cancellation(
    tmp_path: Path,
) -> None:
    recorded: list[AsyncInvocationPlan] = []
    cache_rows = json.dumps(
        [
            {
                "id": 101,
                "key": "soldr-perf-cold-warm-medium",
                "ref": "refs/heads/main",
                "sizeInBytes": 1234,
                "createdAt": "2026-01-01T00:00:00Z",
                "lastAccessedAt": "2026-01-01T00:00:00Z",
            },
            {
                "id": 202,
                "key": "unrelated-cache-key",
                "ref": "refs/heads/main",
                "sizeInBytes": 456,
                "createdAt": "2026-01-01T00:00:00Z",
                "lastAccessedAt": "2026-01-01T00:00:00Z",
            },
        ]
    ).encode("utf-8")

    async def transport(plan: AsyncInvocationPlan) -> AsyncCommandOutcome:
        recorded.append(plan)
        if plan.policy.is_cancelled():
            return _cancelled_outcome()
        if plan.operation == "list_caches":
            return _ok_outcome(cache_rows)
        return _ok_outcome()

    summary_file = tmp_path / "summary.md"
    result = asyncio.run(
        PURGE.purge_matching_caches(
            RepoSlug.parse("forge-ci/soldr"),
            key_contains="perf-cold-warm",
            summary_path=summary_file,
            transport=transport,
        )
    )
    assert len(result.matched) == 1
    assert len(result.deleted) == 1
    assert result.deleted[0].cache_id == "101"
    assert [p.operation for p in recorded] == ["list_caches", "delete_cache"]
    summary_text = summary_file.read_text(encoding="utf-8")
    assert "| 101 | `refs/heads/main` | `soldr-perf-cold-warm-medium` |" in summary_text

    # Cooperative cancellation propagates as typed AsyncGitHubErrorKind.CANCELLED.
    token = CancellationToken()
    token.cancel()
    with pytest.raises(AsyncGitHubError) as exc_info:
        asyncio.run(
            PURGE.purge_matching_caches(
                RepoSlug.parse("forge-ci/soldr"),
                key_contains="perf-cold-warm",
                cancellation=token,
                transport=transport,
            )
        )
    assert exc_info.value.kind is AsyncGitHubErrorKind.CANCELLED


def test_prefetch_proof_blobs_reclaims_configures_and_fetches_missing(
    tmp_path: Path,
) -> None:
    reclaim_dir = tmp_path / ".ci-head"
    reclaim_dir.mkdir()
    (reclaim_dir / "temp.py").write_text("x = 1\n", encoding="utf-8")

    base_sha = "1" * 40
    head_sha = "2" * 40
    rs_oid_1 = "a" * 40
    rs_oid_2 = "b" * 40
    md_oid = "c" * 40

    recorded: list[AsyncInvocationPlan] = []

    async def transport(plan: AsyncInvocationPlan) -> AsyncCommandOutcome:
        recorded.append(plan)
        if plan.policy.is_cancelled():
            return _cancelled_outcome()
        if plan.operation == "ls_tree_recursive":
            lines = (
                f"100644 blob {rs_oid_1}\tcrates/soldr-cli/src/main.rs\n"
                f"100644 blob {rs_oid_2}\tcrates/soldr-core/src/lib.rs\n"
                f"100644 blob {md_oid}\tREADME.md\n"
            )
            return _ok_outcome(lines.encode("utf-8"))
        if plan.operation == "cat_file_batch_check_objects":
            assert plan.policy.stdin_data == f"{rs_oid_1}\n{rs_oid_2}\n".encode("utf-8")
            return _ok_outcome(f"{rs_oid_1} blob\n{rs_oid_2} missing\n".encode("utf-8"))
        if plan.operation == "fetch_oids_stdin":
            assert plan.policy.stdin_data == f"{rs_oid_2}\n".encode("utf-8")
            return _ok_outcome()
        return _ok_outcome()

    report = asyncio.run(
        PREFETCH.prefetch_rust_proof_blobs(
            tmp_path,
            base_sha=base_sha,
            head_sha=head_sha,
            reclaim_dir=Path(".ci-head"),
            transport=transport,
        )
    )
    assert not reclaim_dir.exists()
    assert report.candidate_rust_blobs == 2
    assert report.missing_blobs == 1
    assert report.fetched is True
    config_ops = [p for p in recorded if p.operation == "set_config"]
    assert len(config_ops) == len(PREFETCH.LOW_MEMORY_GIT_CONFIG)
    assert any("core.packedGitLimit" in p.argv and "4m" in p.argv for p in config_ops)

    # Cancellation propagates as typed AsyncGitErrorKind.CANCELLED.
    token = CancellationToken()
    token.cancel()
    with pytest.raises(AsyncGitError) as exc_info:
        asyncio.run(
            PREFETCH.resolve_head_sha(tmp_path, cancellation=token, transport=transport)
        )
    assert exc_info.value.kind is AsyncGitErrorKind.CANCELLED


def test_publish_benchmark_stats_never_exposes_token_in_argv_or_git_config(
    tmp_path: Path,
) -> None:
    source_dir = tmp_path / "benchmark-stats"
    source_dir.mkdir()
    (source_dir / "index.html").write_text("<h1>stats</h1>", encoding="utf-8")

    secret_token = "ghs_SUPER_SECRET_BENCH_TOKEN_987654321"
    recorded: list[AsyncInvocationPlan] = []
    seen_auth_mode: list[int] = []

    async def transport(plan: AsyncInvocationPlan) -> AsyncCommandOutcome:
        recorded.append(plan)
        if plan.policy.is_cancelled():
            return _cancelled_outcome()
        # Verify secret token NEVER appears in argv!
        for arg in plan.argv:
            assert secret_token not in arg, f"GH_TOKEN leaked into argv: {plan.argv}"
            assert "x-access-token:" not in arg
        # Verify GIT_CONFIG_GLOBAL auth file exists with 0o600 permissions when passed.
        for ov in plan.policy.env_overrides:
            if ov.key is EnvKey.GIT_CONFIG_GLOBAL and ov.value is not None:
                cfg_path = Path(ov.value)
                assert cfg_path.is_file()
                seen_auth_mode.append(stat.S_IMODE(cfg_path.stat().st_mode))
        if plan.operation == "clone":
            # Simulate fresh-init fallback (branch does not exist yet).
            return AsyncCommandOutcome(
                reason=TerminationReason.COMPLETED,
                returncode=128,
                stdout=b"",
                stderr=b"remote branch benchmark-stats not found",
                partial=PartialOutputStatus(
                    stdout=PipeDrainState.COMPLETE,
                    stderr=PipeDrainState.COMPLETE,
                    cleanup=CleanupState.NOT_NEEDED,
                ),
                elapsed_secs=0.01,
            )
        if plan.operation == "diff_cached_quiet":
            return _ok_outcome(returncode=1)
        if plan.operation == "remote_get_url":
            return _ok_outcome(returncode=2)
        return _ok_outcome()

    report = asyncio.run(
        PUBLISH.publish_benchmark_stats(
            source_dir=source_dir,
            repo_full="forge-ci/soldr",
            git_sha="a" * 40,
            gh_token=secret_token,
            transport=transport,
        )
    )
    assert report.outcome is PUBLISH.PublishOutcome.PUSHED
    assert report.clone_mode is PUBLISH.CloneMode.FRESH_INIT
    assert report.remote_url == "https://github.com/forge-ci/soldr.git"
    assert seen_auth_mode and all(mode == 0o600 for mode in seen_auth_mode)
    # Remote added must be clean URL with zero embedded token.
    remote_add_plans = [p for p in recorded if p.operation == "remote_add"]
    assert len(remote_add_plans) == 1
    assert remote_add_plans[0].argv[-1] == "https://github.com/forge-ci/soldr.git"
    # Push must pass GIT_CONFIG_GLOBAL env override.
    push_plans = [p for p in recorded if p.operation == "push_branch"]
    assert len(push_plans) == 1
    assert any(
        ov.key is EnvKey.GIT_CONFIG_GLOBAL for ov in push_plans[0].policy.env_overrides
    )


def test_fetch_or_build_tool_version_resolution_and_safe_archive_extraction(
    tmp_path: Path,
) -> None:
    crgx_ver = FETCH_TOOL.resolve_pinned_version(
        ROOT, FETCH_TOOL.tool_spec(FETCH_TOOL.ManagedTool.CRGX)
    )
    chef_ver = FETCH_TOOL.resolve_pinned_version(
        ROOT, FETCH_TOOL.tool_spec(FETCH_TOOL.ManagedTool.CARGO_CHEF)
    )
    assert crgx_ver and "." in crgx_ver
    assert chef_ver and "." in chef_ver

    # Safe tar.gz extraction
    tar_path = tmp_path / "crgx.tar.gz"
    with tarfile.open(tar_path, "w:gz") as handle:
        info = tarfile.TarInfo("crgx-v1/crgx")
        payload = b"#!/bin/sh\necho ok\n"
        info.size = len(payload)
        handle.addfile(info, io.BytesIO(payload))
    extracted = asyncio.run(
        FETCH_TOOL.extract_binary_from_archive(tar_path, expected_name="crgx")
    )
    assert extracted == payload

    # Path-traversal zip rejected
    bad_zip = tmp_path / "evil.zip"
    with zipfile.ZipFile(bad_zip, "w") as zhandle:
        zhandle.writestr("../escape/crgx.exe", b"evil")
    with pytest.raises(ValueError, match="unsafe zip path"):
        asyncio.run(
            FETCH_TOOL.extract_binary_from_archive(bad_zip, expected_name="crgx.exe")
        )


def test_prefetch_zigbuild_toolchain_safe_extraction_and_symlink_boundary(
    tmp_path: Path,
) -> None:
    # Build a valid cargo-zigbuild tar.gz
    zb_tar = tmp_path / "cargo-zigbuild.tar.gz"
    with tarfile.open(zb_tar, "w:gz") as handle:
        info = tarfile.TarInfo("cargo-zigbuild")
        data = b"ELF-zigbuild"
        info.size = len(data)
        handle.addfile(info, io.BytesIO(data))
    dest = tmp_path / "cross-bin"
    out_zb = ZIGBUILD.extract_cargo_zigbuild(zb_tar, dest)
    assert out_zb.read_bytes() == data

    # Build a valid zig tar.xz with top-level dir and safe internal symlink
    zig_tar = tmp_path / "zig.tar.xz"
    with tarfile.open(zig_tar, "w:xz") as handle:
        zig_info = tarfile.TarInfo("zig-linux-x86_64-0.13.0/zig")
        zig_bytes = b"#!/bin/sh\necho 0.13.0\n"
        zig_info.size = len(zig_bytes)
        zig_info.mode = 0o755
        handle.addfile(zig_info, io.BytesIO(zig_bytes))

        lib_info = tarfile.TarInfo("zig-linux-x86_64-0.13.0/lib/real.txt")
        lib_info.size = 2
        handle.addfile(lib_info, io.BytesIO(b"ok"))

        sym_info = tarfile.TarInfo("zig-linux-x86_64-0.13.0/lib/alias.txt")
        sym_info.type = tarfile.SYMTYPE
        sym_info.linkname = "real.txt"
        handle.addfile(sym_info)

    zig_bin = ZIGBUILD.extract_zig_tarball(zig_tar, dest / "zig")
    assert zig_bin.is_file()
    assert (dest / "zig" / "lib" / "alias.txt").is_symlink()

    # Escaping symlink is rejected
    evil_tar = tmp_path / "evil-zig.tar.xz"
    with tarfile.open(evil_tar, "w:xz") as handle:
        sym = tarfile.TarInfo("zig-0.13.0/lib/escape")
        sym.type = tarfile.SYMTYPE
        sym.linkname = "../../../../etc/passwd"
        handle.addfile(sym)
    with pytest.raises(ValueError, match="symlink escapes destination"):
        ZIGBUILD.extract_zig_tarball(evil_tar, tmp_path / "evil-dest")


def test_async_git_client_set_local_config_and_ls_tree_blobs(tmp_path: Path) -> None:
    oid = "f" * 40

    async def transport(plan: AsyncInvocationPlan) -> AsyncCommandOutcome:
        if plan.operation == "ls_tree_recursive":
            return _ok_outcome(
                f"100644 blob {oid}\tsrc/a.rs\n160000 commit {oid}\tsubmod\n".encode(
                    "utf-8"
                )
            )
        return _ok_outcome()

    client = AsyncGitClient(tmp_path, transport=transport)
    asyncio.run(client.set_local_config(GitConfigKey.GC_AUTO, "0"))
    blobs = asyncio.run(client.ls_tree_blobs(PREFETCH.Revision("HEAD")))
    assert len(blobs) == 1
    assert blobs[0].path == "src/a.rs"
    assert blobs[0].blob_sha == CommitId(oid)
