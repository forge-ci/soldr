from __future__ import annotations

import sys
from collections.abc import Sequence
from pathlib import Path

import pytest

_HERE = str(Path(__file__).resolve().parent)
if _HERE not in sys.path:
    sys.path.insert(0, _HERE)  # pyright: ignore[reportSysPathMutation]
import windows_e2e_policy as policy  # noqa: E402


def test_pushes_always_run_windows_e2e() -> None:
    decision = policy.decide_windows_e2e(
        event_name="push",
        labels=["fast-build"],
        changed_paths=["docs/diagram.png"],
    )
    assert decision.run is True
    assert "push" in decision.explanation


def test_unlabelled_docs_only_pull_request_skips_without_fast_build() -> None:
    """Docs-only PRs skip regardless of the label (ci.yml paths-ignore parity)."""

    decision = policy.decide_windows_e2e(
        event_name="pull_request",
        labels=[],
        changed_paths=["docs/diagram.png"],
    )
    assert decision.run is False
    assert "documentation" in decision.explanation
    assert "fast-build" not in decision.explanation


def test_unlabelled_code_pull_request_runs_windows_e2e() -> None:
    decision = policy.decide_windows_e2e(
        event_name="pull_request",
        labels=[],
        changed_paths=["crates/soldr-cli/src/blessed_build.rs"],
    )
    assert decision.run is True
    assert "fast-build" in decision.explanation


def test_docs_and_repository_metadata_only_skips() -> None:
    decision = policy.decide_windows_e2e(
        event_name="pull_request",
        labels=["fast-build"],
        changed_paths=[
            "README.md",
            "docs/ci/windows-cache.svg",
            ".github/ISSUE_TEMPLATE/bug.yml",
        ],
    )
    assert decision.run is False
    assert "documentation" in decision.explanation


def test_fast_build_cannot_skip_windows_sensitive_code() -> None:
    representative_paths = [
        "crates/soldr-cli/src/blessed_build.rs",
        "crates/soldr-cache/src/cache.rs",
        ".github/workflows/_ci-cross-build-linux.yml",
        ".github/scripts/windows_msvc_cache_roundtrip.py",
        "Cargo.toml",
        "rust-toolchain.toml",
    ]
    for changed_path in representative_paths:
        decision = policy.decide_windows_e2e(
            event_name="pull_request",
            labels=["fast-build"],
            changed_paths=["docs/context.md", changed_path],
        )
        assert decision.run is True, changed_path
        assert changed_path in decision.explanation


def test_empty_or_unclassifiable_diff_fails_safe() -> None:
    decision = policy.decide_windows_e2e(
        event_name="pull_request",
        labels=["fast-build"],
        changed_paths=[],
    )
    assert decision.run is True
    assert "empty" in decision.explanation


def test_full_mode_explanation_never_references_retired_ci_full_label() -> None:
    decision = policy.decide_windows_e2e(
        event_name="pull_request",
        labels=[],
        changed_paths=["README.md"],
        full=True,
    )
    assert decision.run is True
    assert "full mode" in decision.explanation
    assert "ci-full" not in decision.explanation


@pytest.mark.parametrize(
    "windows,platform", [(True, False), (False, True), (False, False)]
)
def test_platform_policy_rejects_partial_full_coverage(
    windows: bool, platform: bool
) -> None:
    plan = policy.WindowsE2ePlan(
        run_windows_e2e=windows, run_platform_e2e=platform, summary="partial"
    )
    with pytest.raises(ValueError, match="requires all platform"):
        plan.require_full_coverage()


@pytest.mark.parametrize("event", ["schedule", "workflow_dispatch"])
def test_policy_failure_blocks_target_fanout(event: str, tmp_path: Path) -> None:
    output = tmp_path / "outputs"

    def denied(
        *,
        event_name: str,
        labels: Sequence[str],
        changed_paths: Sequence[str],
        full: bool = False,
    ) -> policy.Decision:
        return policy.Decision(False, "denied")

    with pytest.raises(ValueError, match="requires all platform"):
        policy.main(
            [
                "--event-name",
                event,
                "--event-path",
                "",
                "--full",
                "--github-output",
                str(output),
            ],
            decide=denied,
        )
    assert not output.exists()
