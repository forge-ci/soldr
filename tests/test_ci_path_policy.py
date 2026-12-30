"""Unit coverage for path-scoped PR and merge_group selection (soldr#5440)."""

from __future__ import annotations

import asyncio
import importlib.util
import json
import subprocess
import sys
from collections.abc import Sequence
from pathlib import Path

import pytest

SCRIPT = Path(__file__).resolve().parents[1] / ".github/scripts/ci_path_policy.py"
SPEC = importlib.util.spec_from_file_location("ci_path_policy", SCRIPT)
assert SPEC is not None and SPEC.loader is not None
MODULE = importlib.util.module_from_spec(SPEC)
# dataclasses resolve string annotations through sys.modules.
sys.modules[SPEC.name] = MODULE
SPEC.loader.exec_module(MODULE)

BASE_SHA = "a" * 40
HEAD_SHA = "b" * 40


def test_docs_only_pr_skips_expensive_jobs() -> None:
    outputs = MODULE.select("pull_request", ["README.md", "docs/API.md"])
    assert outputs.output_lines() == (
        "docs_only=true",
        "rust_changed=false",
        "ui_changed=false",
        "cache_invalidation_expected=false",
    )


def test_docs_only_merge_group_sets_docs_only_and_rust_changed_false() -> None:
    outputs = MODULE.select("merge_group", ["docs/CI_MODES.md", "README.md"])
    assert outputs.docs_only is True
    assert outputs.rust_changed is False
    assert outputs.ui_changed is False
    assert outputs.cache_invalidation_expected is False
    assert outputs.output_lines() == (
        "docs_only=true",
        "rust_changed=false",
        "ui_changed=false",
        "cache_invalidation_expected=false",
    )


def test_non_rust_merge_group_and_pr_skip_rust_build_but_keep_lint() -> None:
    paths = [
        ".claude/hooks/tool_guard.py",
        ".codex/config.toml",
        ".github/scripts/ci_plan.py",
        "ci/push_lint.py",
        "ci/summary-contract.json",
        "tests/test_foo.py",
        "src/soldr/__init__.py",
        "push",
        "lint",
        "test",
    ]
    for event in ("pull_request", "merge_group"):
        outputs = MODULE.select(event, paths)
        assert outputs.docs_only is False, event
        assert outputs.rust_changed is False, event
        assert outputs.ui_changed is False, event
        assert outputs.cache_invalidation_expected is False, event
        assert outputs.output_lines() == (
            "docs_only=false",
            "rust_changed=false",
            "ui_changed=false",
            "cache_invalidation_expected=false",
        )


def test_smoke_paths_do_not_emit_obsolete_job_selectors() -> None:
    outputs = MODULE.select(
        "pull_request",
        [
            "crates/soldr-cache/src/cache_lib/strip_target.rs",
            "action.yml",
        ],
    )
    assert outputs.output_lines() == (
        "docs_only=false",
        "rust_changed=true",
        "ui_changed=false",
        "cache_invalidation_expected=false",
    )


@pytest.mark.parametrize("event", ["pull_request", "merge_group"])
@pytest.mark.parametrize(
    "rust_path",
    [
        "crates/soldr-cli/src/main.rs",
        "crates/soldr-fetch/benchmarks/multipart_scheduler_results.md",
        "Cargo.toml",
        "Cargo.lock",
        "rust-toolchain.toml",
        ".cargo/config.toml",
        "clippy.toml",
        "deny.toml",
        "build.rs",
        "dylints/soldr_dylints/src/lib.rs",
        "_vender/zccache/Cargo.toml",
        "contracts/soldr-host-contract.v1.json",
        "ci/canonical-targets.json",
        "ci/target-run-ownership.json",
        "ci/local_gate.py",
        "ci/audit-policy-cases.json",
        "ci/fixtures/soldr-cc-cmake/hello.c",
        "docs/env.json",
        "src/soldr/_env.py",
        "src/soldr/_env_keys.py",
        "src/soldr/_async_process.py",
        "src/soldr/_soldr_manifest.py",
        "src/soldr/_soldr_client.py",
        "src/soldr/_bundle_bins.py",
        "tests/fixtures/zccache/compile_journal_env_security_v1.json",
        "local-gate.toml",
        "ci-attestations.yml",
        "ci.toml",
        "pyproject.toml",
        "package.json",
        "action.yml",
        ".github/workflows/ci.yml",
        ".github/actions/setup-soldr/action.yml",
        "unclassified-root-file.dat",
    ],
)
def test_rust_and_build_inputs_always_fail_closed_to_rust_changed_true(
    event: str, rust_path: str
) -> None:
    outputs = MODULE.select(event, ["README.md", rust_path])
    assert outputs.rust_changed is True, (event, rust_path)
    assert outputs.docs_only is False, (event, rust_path)


@pytest.mark.parametrize("event", ["pull_request", "merge_group"])
@pytest.mark.parametrize("changed_paths", [None, []])
def test_empty_or_unreadable_diff_fails_closed(
    event: str, changed_paths: list[str] | None
) -> None:
    outputs = MODULE.select(event, changed_paths)
    assert outputs.docs_only is False
    assert outputs.rust_changed is True
    assert outputs.ui_changed is True


@pytest.mark.parametrize("event", ["push", "schedule", "workflow_dispatch", ""])
def test_non_path_scoped_events_never_skip_rust(event: str) -> None:
    outputs = MODULE.select(event, ["README.md", "docs/API.md"])
    assert outputs.docs_only is False
    assert outputs.rust_changed is True
    assert outputs.ui_changed is True


@pytest.mark.parametrize("event", ["pull_request", "merge_group"])
@pytest.mark.parametrize(
    "ui_path",
    [
        "crates/soldr-ui/Cargo.toml",
        "crates/soldr-ui/src/lib.rs",
        "crates/soldr-ui/src/view.rs",
        "crates/soldr-ui/fixtures/demo.json",
        "_vender/kernal-api/Cargo.toml",
        "_vender/kernal-api/src/gfx.rs",
        "Cargo.toml",
        "Cargo.lock",
        "rust-toolchain.toml",
        ".cargo/config.toml",
        "crates/soldr-cli/Cargo.toml",
        "crates/soldr-cli/build.rs",
        "crates/soldr-cli/src/ui_cmd.rs",
        "crates/soldr-cli/src/binaries.rs",
        "crates/soldr-cli/src/binaries_shims.rs",
        "crates/soldr-cli/src/multicall.rs",
        "crates/soldr-cli/src/cli_args.rs",
    ],
)
def test_ui_crate_and_wiring_paths_trigger_ui_changed(event: str, ui_path: str) -> None:
    outputs = MODULE.select(event, ["crates/soldr-daemon/src/lib.rs", ui_path])
    assert isinstance(outputs, MODULE.PathSelection)
    assert outputs.rust_changed is True, (event, ui_path)
    assert outputs.ui_changed is True, (event, ui_path)


@pytest.mark.parametrize("event", ["pull_request", "merge_group"])
@pytest.mark.parametrize(
    "headless_rust_path",
    [
        "crates/soldr-daemon/src/lib.rs",
        "crates/soldr-cache/src/cache_lib/save.rs",
        "crates/soldr-fetch/src/lib.rs",
        "crates/soldr-cli/src/ci_test/plan.rs",
        "crates/soldr-cli/src/ci_test/parse.rs",
        "crates/soldr-cli/tests/guards/cli_ci_test.rs",
        "crates/soldr-core/src/core/env_keys.rs",
    ],
)
def test_non_ui_rust_changes_keep_ui_changed_false_for_headless_ci(
    event: str, headless_rust_path: str
) -> None:
    outputs = MODULE.select(event, [headless_rust_path])
    assert outputs.docs_only is False
    assert outputs.rust_changed is True
    assert outputs.ui_changed is False


def test_parse_diff_range_supports_pull_request_and_merge_group() -> None:
    pr_payload = json.dumps(
        {"pull_request": {"base": {"sha": BASE_SHA}, "head": {"sha": HEAD_SHA}}}
    )
    mq_payload = json.dumps(
        {"merge_group": {"base_sha": BASE_SHA, "head_sha": HEAD_SHA}}
    )
    assert MODULE.parse_diff_range("pull_request", pr_payload) == (
        MODULE.PullRequestRange(base_sha=BASE_SHA, head_sha=HEAD_SHA)
    )
    assert MODULE.parse_diff_range("merge_group", mq_payload) == (
        MODULE.PullRequestRange(base_sha=BASE_SHA, head_sha=HEAD_SHA)
    )
    assert MODULE.parse_diff_range("merge_group", "{not-json") is None
    assert MODULE.parse_diff_range("push", pr_payload) is None


def test_merge_group_uses_base_head_range_and_falls_back_to_head_parent(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    calls: list[list[str]] = []

    def fake_run(cmd: Sequence[str]) -> subprocess.CompletedProcess[str]:
        calls.append(list(cmd))
        return subprocess.CompletedProcess(
            list(cmd),
            0,
            stdout=".claude/skills/foo/SKILL.md\ntests/test_foo.py\n",
            stderr="",
        )

    from _tools import (
        AsyncGitClient,
        AsyncGitOptions,
        OptionalLocks,
        async_transport_from_completed_process_runner,
    )

    monkeypatch.setattr(
        MODULE,
        "_git_client",
        lambda: AsyncGitClient(
            Path.cwd(),
            AsyncGitOptions(locks=OptionalLocks.GIT_DEFAULT),
            transport=async_transport_from_completed_process_runner(fake_run),
        ),
    )

    payload_with_base = json.dumps(
        {"merge_group": {"base_sha": BASE_SHA, "head_sha": HEAD_SHA}}
    )
    paths = asyncio.run(
        MODULE.changed_paths_for_event("merge_group", payload_with_base)
    )
    assert paths == [".claude/skills/foo/SKILL.md", "tests/test_foo.py"]
    assert calls[-1][-2:] == [f"{BASE_SHA}...{HEAD_SHA}", "--"]

    # Without base_sha, fall back to HEAD^1 HEAD.
    payload_no_base = json.dumps({"merge_group": {"head_sha": HEAD_SHA}})
    paths = asyncio.run(MODULE.changed_paths_for_event("merge_group", payload_no_base))
    assert paths == [".claude/skills/foo/SKILL.md", "tests/test_foo.py"]
    assert calls[-1][-3:] == ["HEAD^1", "HEAD", "--"]


def test_git_diff_failure_fails_closed_to_none_and_rust_changed_true(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    def fail_run(cmd: Sequence[str]) -> subprocess.CompletedProcess[str]:
        return subprocess.CompletedProcess(list(cmd), 128, "", "fatal: bad rev")

    from _tools import (
        AsyncGitClient,
        AsyncGitOptions,
        OptionalLocks,
        async_transport_from_completed_process_runner,
    )

    monkeypatch.setattr(
        MODULE,
        "_git_client",
        lambda: AsyncGitClient(
            Path.cwd(),
            AsyncGitOptions(locks=OptionalLocks.GIT_DEFAULT),
            transport=async_transport_from_completed_process_runner(fail_run),
        ),
    )

    payload = json.dumps({"merge_group": {"base_sha": BASE_SHA, "head_sha": HEAD_SHA}})
    paths = asyncio.run(MODULE.changed_paths_for_event("merge_group", payload))
    assert paths is None
    outputs = MODULE.select("merge_group", paths)
    assert outputs.docs_only is False
    assert outputs.rust_changed is True


def test_cli_writes_docs_only_and_rust_changed_outputs(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    event_file = tmp_path / "event.json"
    event_file.write_text(
        json.dumps({"merge_group": {"base_sha": BASE_SHA, "head_sha": HEAD_SHA}}),
        encoding="utf-8",
    )
    output_file = tmp_path / "github_output.txt"

    async def _fake_changed(*_args: object) -> list[str]:
        return [".claude/hooks/tool_guard.py", "tests/test_foo.py"]

    monkeypatch.setattr(MODULE, "changed_paths_for_event", _fake_changed)
    monkeypatch.setattr(
        sys,
        "argv",
        [
            "ci_path_policy.py",
            "--event-name",
            "merge_group",
            "--event-path",
            str(event_file),
            "--github-output",
            str(output_file),
        ],
    )
    assert MODULE.main() == 0
    assert output_file.read_text(encoding="utf-8").splitlines() == [
        "docs_only=false",
        "rust_changed=false",
        "ui_changed=false",
        "cache_invalidation_expected=false",
    ]


@pytest.mark.parametrize("event", ["pull_request", "merge_group", "push"])
@pytest.mark.parametrize(
    "invalidation_path",
    [
        "Cargo.lock",
        "dylints/soldr_dylints/Cargo.lock",
        "dylints/nested/sub/Cargo.lock",
        "Cargo.toml",
        "rust-toolchain.toml",
        "dylints/soldr_dylints/rust-toolchain.toml",
        "crates/soldr-fetch/src/fetch/forge-pins.json",
        ".cargo/config.toml",
        ".cargo/config",
    ],
)
def test_cache_invalidation_paths_set_cache_invalidation_expected(
    event: str, invalidation_path: str
) -> None:
    outputs = MODULE.select(event, ["crates/soldr-cli/src/main.rs", invalidation_path])
    assert outputs.cache_invalidation_expected is True, (event, invalidation_path)
    if event == "push":
        assert outputs.docs_only is False
        assert outputs.rust_changed is True
        assert outputs.ui_changed is True


@pytest.mark.parametrize("event", ["pull_request", "merge_group", "push"])
@pytest.mark.parametrize(
    "normal_path",
    [
        "crates/soldr-cli/src/main.rs",
        "crates/soldr-cli/Cargo.toml",
        "dylints/soldr_dylints/Cargo.toml",
        "dylints/soldr_dylints/src/lib.rs",
        "docs/API.md",
        ".github/scripts/check_compile_cache_budget.py",
    ],
)
def test_non_invalidation_paths_keep_cache_invalidation_expected_false(
    event: str, normal_path: str
) -> None:
    outputs = MODULE.select(event, [normal_path])
    assert outputs.cache_invalidation_expected is False, (event, normal_path)


def test_cache_invalidation_fails_closed_false_on_schedule_dispatch_or_missing_diff() -> (
    None
):
    for event in ("schedule", "workflow_dispatch", ""):
        assert MODULE.select(event, ["Cargo.lock"]).cache_invalidation_expected is False
    for event in ("pull_request", "merge_group", "push"):
        assert MODULE.select(event, None).cache_invalidation_expected is False
        assert MODULE.select(event, []).cache_invalidation_expected is False


ALLOWED_SELECTOR_DOMAINS = frozenset(
    {
        "core",
        "toolchain",
        "sysroot",
        "platform",
        "broker",
        "daemon",
        "cargo",
        "wheel",
        "cache",
    }
)


def _load_wheel_lane_policy_files() -> frozenset[str]:
    script = (
        Path(__file__).resolve().parents[1] / ".github/scripts/wheel_lane_policy.py"
    )
    spec = importlib.util.spec_from_file_location("wheel_lane_policy_for_test", script)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = mod
    spec.loader.exec_module(mod)
    return frozenset(mod.WHEEL_FILES)


def test_target_scope_defaults_frozen_and_helpers() -> None:
    default = MODULE.TargetScope()
    assert default.linux_gnu is False
    assert default.linux_musl is False
    assert default.windows_msvc is False
    assert default.windows_gnu is False
    assert default.macos is False
    assert default.packaging_wheels is False
    assert default.pep517 is False
    assert default.smoke_gates is False
    assert default.cross_shared is False
    assert default.selector_domains == ()
    assert default.any_target_family() is False
    assert default.to_dict() == {
        "linux_gnu": False,
        "linux_musl": False,
        "windows_msvc": False,
        "windows_gnu": False,
        "macos": False,
        "packaging_wheels": False,
        "pep517": False,
        "smoke_gates": False,
        "cross_shared": False,
        "selector_domains": [],
    }
    attr = "macos"
    with pytest.raises(AttributeError):
        setattr(default, attr, True)


@pytest.mark.parametrize(
    "path",
    [
        "crates/soldr-fetch/src/fetch/alsa_sysroot.rs",
        "crates/soldr-fetch/src/fetch/xcb_sysroot.rs",
        "crates/soldr-fetch/src/fetch/libuuid_sysroot.rs",
        "crates/soldr-fetch/src/fetch/gnu_linux_toolchain.rs",
        "crates/soldr-fetch/src/fetch/catalogue_linux_host.rs",
        "crates/soldr-cli/src/target_lifecycle/gnu_bundle.rs",
        ".github/scripts/assert_native_gnu_prepare.py",
        ".github/scripts/glibc_container_smoke.py",
        ".github/scripts/gnu_linux_toolchain_e2e.py",
        ".github/scripts/verify_glibc_baseline.py",
    ],
)
def test_classify_target_scope_linux_gnu(path: str) -> None:
    scope = MODULE.classify_target_scope([path])
    assert scope.linux_gnu is True
    assert scope.linux_musl is False
    assert scope.windows_msvc is False
    assert scope.windows_gnu is False
    assert scope.macos is False
    assert scope.cross_shared is False
    assert scope.any_target_family() is True
    assert {"sysroot", "toolchain"}.issubset(scope.selector_domains)
    assert set(scope.selector_domains).issubset(ALLOWED_SELECTOR_DOMAINS)


@pytest.mark.parametrize(
    "path",
    [
        "crates/soldr-fetch/src/fetch/musl_linux_toolchain.rs",
        "crates/soldr-cli/src/musl_host.rs",
        "crates/soldr-cli/src/target_lifecycle/musl_bundle.rs",
        "ci/alpine_musl_host_e2e.py",
        ".github/scripts/smoke_musl_binary.py",
        ".github/scripts/smoke_musllinux_wheel.py",
    ],
)
def test_classify_target_scope_linux_musl(path: str) -> None:
    scope = MODULE.classify_target_scope([path])
    assert scope.linux_musl is True
    assert scope.linux_gnu is False
    assert scope.windows_msvc is False
    assert scope.windows_gnu is False
    assert scope.macos is False
    assert scope.cross_shared is False
    assert {"sysroot", "toolchain"}.issubset(scope.selector_domains)


@pytest.mark.parametrize(
    "path",
    [
        "crates/soldr-platform/src/platform_linux.rs",
        "crates/soldr-platform/src/platform_linux/fs/replace.rs",
        "crates/soldr-platform/src/platform_linux/ipc/peer.rs",
    ],
)
def test_classify_target_scope_linux_platform(path: str) -> None:
    scope = MODULE.classify_target_scope([path])
    assert scope.linux_gnu is True
    assert scope.linux_musl is True
    assert scope.windows_msvc is False
    assert scope.windows_gnu is False
    assert scope.macos is False
    assert scope.cross_shared is False
    assert "platform" in scope.selector_domains


@pytest.mark.parametrize(
    "path",
    [
        "crates/soldr-fetch/src/fetch/xwin_cache.rs",
        "crates/soldr-fetch/src/fetch/xwin_case_overlay.rs",
        "crates/soldr-fetch/src/fetch/xwin_header_names.rs",
        "crates/soldr-fetch/src/fetch/msvc_resources.rs",
        "crates/soldr-fetch/src/fetch/msvc_toolset.rs",
        "crates/soldr-cli/src/blessed_build_xwin.rs",
        "crates/soldr-cli/src/cc_msvc_driver.rs",
        "crates/soldr-cli/src/optimize_windows.rs",
        "crates/soldr-cli-build/src/msvc_host.rs",
        "crates/soldr-cli-build/src/msvc_host_tests.rs",
        "crates/soldr-cli/tests/toolchain_env/msvc_host_discovery_windows.rs",
        ".github/scripts/windows_msvc_cache_roundtrip.py",
    ],
)
def test_classify_target_scope_windows_msvc(path: str) -> None:
    scope = MODULE.classify_target_scope([path])
    assert scope.windows_msvc is True
    assert scope.windows_gnu is False
    assert scope.linux_gnu is False
    assert scope.linux_musl is False
    assert scope.macos is False
    assert scope.cross_shared is False
    assert {"sysroot", "toolchain"}.issubset(scope.selector_domains)


@pytest.mark.parametrize(
    "path",
    [
        "crates/soldr-fetch/src/fetch/mingw_w64_gcc.rs",
        ".github/scripts/win_gnu_link_smoke.py",
    ],
)
def test_classify_target_scope_windows_gnu(path: str) -> None:
    scope = MODULE.classify_target_scope([path])
    assert scope.windows_gnu is True
    assert scope.windows_msvc is False
    assert scope.linux_gnu is False
    assert scope.macos is False
    assert scope.cross_shared is False
    assert "toolchain" in scope.selector_domains


@pytest.mark.parametrize(
    "path",
    [
        "crates/soldr-platform/src/platform_win.rs",
        "crates/soldr-platform/src/platform_win/ipc/peer.rs",
        "crates/soldr-cli/tests/cache_gc/windows_delete_semantics.rs",
        "crates/soldr-cli/tests/guards/replay_nextest_windows.rs",
        "crates/soldr-daemon/tests/daemon_integration/daemon_windows_pipe_peer.rs",
    ],
)
def test_classify_target_scope_windows_platform(path: str) -> None:
    scope = MODULE.classify_target_scope([path])
    assert scope.windows_msvc is True
    assert scope.windows_gnu is True
    assert scope.linux_gnu is False
    assert scope.linux_musl is False
    assert scope.macos is False
    assert scope.cross_shared is False
    assert "platform" in scope.selector_domains


@pytest.mark.parametrize(
    "path",
    [
        "crates/soldr-platform/src/platform_macos.rs",
        "crates/soldr-platform/src/platform_macos/fs/replace.rs",
        "crates/soldr-fetch/src/fetch/apple_sdk.rs",
        "crates/soldr-fetch/src/fetch/apple_sdk_tests.rs",
        "crates/soldr-fetch/src/fetch/darwin_toolchain.rs",
        "crates/soldr-fetch/src/fetch/darwin_toolchain_tests.rs",
        "crates/soldr-cli/src/darwin_lld_config.rs",
        "crates/soldr-cli/src/blessed_build/darwin_arch.rs",
        "crates/soldr-cli/src/cargo_front_door/darwin_embed.rs",
        ".github/scripts/provision_macos_objcopy.py",
        ".github/scripts/verify_macos_min_version.py",
    ],
)
def test_classify_target_scope_macos(path: str) -> None:
    scope = MODULE.classify_target_scope([path])
    assert scope.macos is True
    assert scope.linux_gnu is False
    assert scope.linux_musl is False
    assert scope.windows_msvc is False
    assert scope.windows_gnu is False
    assert scope.cross_shared is False
    assert {"platform", "toolchain"}.issubset(scope.selector_domains)


@pytest.mark.parametrize(
    "path",
    [
        "pyproject.toml",
        "src/soldr/__init__.py",
        "src/soldr/_bundle_bins.py",
        "crates/soldr-cli/src/wheel_cmd.rs",
        "crates/soldr-cli/src/wheel_bundle.rs",
        "crates/soldr-cli/src/wheel_stamp.rs",
        "crates/soldr-cli/tests/fetch_tools/cli_wheel.rs",
        ".github/scripts/build_release_wheel.py",
        ".github/scripts/smoke_release_wheel.py",
        ".github/scripts/install_soldr_maturin.py",
    ],
)
def test_classify_target_scope_packaging_wheels(path: str) -> None:
    scope = MODULE.classify_target_scope([path])
    assert scope.packaging_wheels is True
    assert "wheel" in scope.selector_domains


def test_classify_target_scope_covers_all_wheel_lane_policy_files() -> None:
    wheel_files = _load_wheel_lane_policy_files()
    assert wheel_files
    for path in sorted(wheel_files):
        scope = MODULE.classify_target_scope([path])
        assert scope.packaging_wheels is True, path
        assert "wheel" in scope.selector_domains, path


@pytest.mark.parametrize(
    "path",
    [
        ".github/scripts/pep517_daemon_smoke.py",
        ".github/scripts/source_wheel_shim_smoke.py",
        "src/soldr/_pep517.py",
        "src/soldr/_pep517_backend.py",
        "pyproject.toml",
    ],
)
def test_classify_target_scope_pep517(path: str) -> None:
    scope = MODULE.classify_target_scope([path])
    assert scope.pep517 is True
    assert "wheel" in scope.selector_domains


@pytest.mark.parametrize(
    "path",
    [
        "install.sh",
        ".github/workflows/setup-soldr-action.yml",
        ".github/workflows/cook-size-gate.yml",
        "crates/soldr-cli/src/cook.rs",
        "crates/soldr-cli/src/cook_watchdog.rs",
    ],
)
def test_classify_target_scope_smoke_gates(path: str) -> None:
    scope = MODULE.classify_target_scope([path])
    assert scope.smoke_gates is True
    assert "cache" in scope.selector_domains


def test_vendored_install_sh_does_not_trigger_smoke_gates() -> None:
    scope = MODULE.classify_target_scope(["_vender/zccache/install.sh"])
    assert scope.smoke_gates is False
    assert "cache" in scope.selector_domains


@pytest.mark.parametrize(
    "path",
    [
        "crates/soldr-fetch/src/fetch/syslib_common.rs",
        "crates/soldr-fetch/src/fetch/toolchain_assets.rs",
        "crates/soldr-cli/src/blessed_build.rs",
        "crates/soldr-cli/src/target_lifecycle.rs",
        "crates/soldr-fetch/src/fetch/openssl_sysroot.rs",
        "crates/soldr-fetch/src/fetch/sqlite_sysroot.rs",
        "crates/soldr-fetch/src/fetch/zlib_ng_sysroot.rs",
        "crates/soldr-fetch/src/fetch/zstd_sysroot.rs",
        "crates/soldr-fetch/src/fetch/bzip2_sysroot.rs",
        "crates/soldr-fetch/src/fetch/lzma_sysroot.rs",
        "crates/soldr-fetch/src/fetch/mimalloc_sysroot.rs",
        "crates/soldr-fetch/src/fetch/python_sysroot.rs",
        "crates/soldr-fetch/src/fetch/future_new_sysroot.rs",
        ".github/workflows/_ci-cross-build-linux.yml",
        ".github/workflows/_ci-target-run.yml",
        "ci/canonical-targets.json",
        "ci/target-run-ownership.json",
    ],
)
def test_classify_target_scope_cross_shared(path: str) -> None:
    scope = MODULE.classify_target_scope([path])
    assert scope.cross_shared is True
    assert scope.any_target_family() is True
    assert {"sysroot", "toolchain"}.issubset(scope.selector_domains)


def test_classify_target_scope_shared_platform_and_workspace_manifests_fail_closed() -> (
    None
):
    platform_shared = MODULE.classify_target_scope(["crates/soldr-platform/src/lib.rs"])
    assert platform_shared.cross_shared is True
    assert "platform" in platform_shared.selector_domains

    for root_manifest in ("Cargo.toml", "Cargo.lock", "rust-toolchain.toml"):
        scope = MODULE.classify_target_scope([root_manifest])
        assert scope.cross_shared is True, root_manifest
        assert {"core", "toolchain"}.issubset(scope.selector_domains), root_manifest


@pytest.mark.parametrize(
    ("path", "expected_domains"),
    [
        ("README.md", ()),
        ("docs/API.md", ()),
        ("crates/soldr-core/src/core/env_keys.rs", ("core",)),
        ("crates/soldr-cli/src/broker_server.rs", ("broker",)),
        ("crates/soldr-daemon/src/lib.rs", ("daemon",)),
        ("crates/soldr-cache/src/cache_lib/save.rs", ("cache",)),
        ("crates/soldr-cli/src/cargo_front_door/mod.rs", ("cargo",)),
    ],
)
def test_classify_target_scope_portable_and_docs_paths_stay_scoped(
    path: str, expected_domains: tuple[str, ...]
) -> None:
    scope = MODULE.classify_target_scope([path])
    assert scope.any_target_family() is False
    assert scope.selector_domains == expected_domains


def test_classify_target_scope_fail_closed_on_empty_or_malformed_inputs() -> None:
    expected = MODULE.TargetScope.fail_closed()
    assert expected.linux_gnu is True
    assert expected.linux_musl is True
    assert expected.windows_msvc is True
    assert expected.windows_gnu is True
    assert expected.macos is True
    assert expected.packaging_wheels is True
    assert expected.pep517 is True
    assert expected.smoke_gates is True
    assert expected.cross_shared is True
    assert expected.selector_domains == tuple(sorted(ALLOWED_SELECTOR_DOMAINS))
    assert expected.any_target_family() is True

    assert MODULE.classify_target_scope([]) == expected
    assert MODULE.classify_target_scope(()) == expected
    assert MODULE.classify_target_scope(p for p in []) == expected
    assert MODULE.classify_target_scope([""]) == expected
    assert MODULE.classify_target_scope(["./"]) == expected
    assert MODULE.classify_target_scope(["   "]) == expected
    assert MODULE.classify_target_scope(["README.md", ""]) == expected


def test_classify_target_scope_is_deterministic_normalized_and_order_independent() -> (
    None
):
    paths_a = [
        r".\crates\soldr-fetch\src\fetch\mingw_w64_gcc.rs",
        "crates/soldr-cli/src/musl_host.rs",
        "install.sh",
        "crates/soldr-cli/src/musl_host.rs",
    ]
    paths_b = [
        "INSTALL.SH",
        "crates/soldr-cli/src/musl_host.rs",
        "crates/soldr-fetch/src/fetch/mingw_w64_gcc.rs",
    ]
    scope_a = MODULE.classify_target_scope(paths_a)
    scope_b = MODULE.classify_target_scope(iter(paths_b))
    assert scope_a == scope_b
    assert scope_a.windows_gnu is True
    assert scope_a.linux_musl is True
    assert scope_a.smoke_gates is True
    assert scope_a.linux_gnu is False
    assert scope_a.macos is False
    assert scope_a.selector_domains == ("cache", "sysroot", "toolchain")
    assert list(scope_a.selector_domains) == sorted(set(scope_a.selector_domains))


def test_select_preserves_output_lines_and_populates_target_scope() -> None:
    scoped = MODULE.select(
        "pull_request", ["crates/soldr-fetch/src/fetch/mingw_w64_gcc.rs"]
    )
    assert scoped.output_lines() == (
        "docs_only=false",
        "rust_changed=true",
        "ui_changed=false",
        "cache_invalidation_expected=false",
    )
    assert scoped.target_scope.windows_gnu is True
    assert scoped.target_scope.windows_msvc is False

    fail_closed = MODULE.select("push", ["README.md"])
    assert fail_closed.target_scope == MODULE.TargetScope.fail_closed()

    empty_diff = MODULE.select("pull_request", None)
    assert empty_diff.target_scope == MODULE.TargetScope.fail_closed()
