"""Unit coverage for path-scoped PR and merge_group selection (soldr#5440)."""

from __future__ import annotations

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
        "src/soldr/_process.py",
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
        GitClient,
        GitOptions,
        OptionalLocks,
        from_completed_process_runner,
    )

    monkeypatch.setattr(
        MODULE,
        "_git_client",
        lambda: GitClient(
            Path.cwd(),
            GitOptions(locks=OptionalLocks.GIT_DEFAULT),
            transport=from_completed_process_runner(fake_run),
        ),
    )

    payload_with_base = json.dumps(
        {"merge_group": {"base_sha": BASE_SHA, "head_sha": HEAD_SHA}}
    )
    paths = MODULE.changed_paths_for_event("merge_group", payload_with_base)
    assert paths == [".claude/skills/foo/SKILL.md", "tests/test_foo.py"]
    assert calls[-1][-1] == f"{BASE_SHA}...{HEAD_SHA}"

    # Without base_sha, fall back to HEAD^1 HEAD.
    payload_no_base = json.dumps({"merge_group": {"head_sha": HEAD_SHA}})
    paths = MODULE.changed_paths_for_event("merge_group", payload_no_base)
    assert paths == [".claude/skills/foo/SKILL.md", "tests/test_foo.py"]
    assert calls[-1][-2:] == ["HEAD^1", "HEAD"]


def test_git_diff_failure_fails_closed_to_none_and_rust_changed_true(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    def fail_run(cmd: Sequence[str]) -> subprocess.CompletedProcess[str]:
        raise subprocess.CalledProcessError(128, list(cmd))

    from _tools import (
        GitClient,
        GitOptions,
        OptionalLocks,
        from_completed_process_runner,
    )

    monkeypatch.setattr(
        MODULE,
        "_git_client",
        lambda: GitClient(
            Path.cwd(),
            GitOptions(locks=OptionalLocks.GIT_DEFAULT),
            transport=from_completed_process_runner(fail_run),
        ),
    )

    payload = json.dumps({"merge_group": {"base_sha": BASE_SHA, "head_sha": HEAD_SHA}})
    paths = MODULE.changed_paths_for_event("merge_group", payload)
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
    monkeypatch.setattr(
        MODULE,
        "changed_paths_for_event",
        lambda *_args: [".claude/hooks/tool_guard.py", "tests/test_foo.py"],
    )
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
