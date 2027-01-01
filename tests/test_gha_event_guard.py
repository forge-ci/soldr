"""The event check extends beyond annotated downstream job conditions."""

from __future__ import annotations

from pathlib import Path

import pytest
from conftest import load_script_module

from soldr._process import run_captured

SCRIPTS = Path(__file__).parents[1] / ".github/scripts"
gha = load_script_module(SCRIPTS / "gha_workflow_ast.py", "gha_workflow_ast")
guard = load_script_module(SCRIPTS / "gha_event_guard.py", "gha_event_guard")


@pytest.mark.parametrize(
    "line",
    [
        'if [ "${GITHUB_EVENT_NAME:-}" = "pull_request" ]; then :; fi',
        'if [ "$GITHUB_EVENT_NAME" = "pull_request" ]; then :; fi',
        'case "${{ github.event_name }}" in push) : ;; esac',
        'if [[ "$CI_PIPELINE_SOURCE" == "merge_request_event" ]]; then :; fi',
        '[ "$GITLAB_CI" = true ]',
        'if ($env:GITHUB_EVENT_NAME -eq "workflow_dispatch") {}',
        'case "$TRIGGER" in schedule) : ;; esac',
        'source="$GITHUB_EVENT_NAME"\ncase "$source" in *) : ;; esac',
        'if event_name == "push": pass',
        'if [ "${{ github.event.action }}" = "closed" ]; then :; fi',
        "case \"${{ github['event'].workflow_run.conclusion }}\" in cancelled) : ;; esac",
    ],
)
def test_shell_decisions_in_unannotated_workflows(tmp_path: Path, line: str) -> None:
    path = tmp_path / "workflow.yaml"
    path.write_text(
        "jobs:\n  planner:\n    env:\n      TRIGGER: ${{ github.event_name }}\n"
        "    steps:\n      - run: |\n          "
        + line.replace("\n", "\n          ")
        + "\n"
    )
    findings = guard.check_tree(tmp_path)
    assert len(findings) == 1
    assert findings[0].line == 7 + line.count("\n")
    assert "EXPR-010" in findings[0].format_line()


@pytest.mark.parametrize(
    "source",
    [
        "concurrency: ${{ github.event_name == 'push' }}",
        "runs-on: ${{ 'push' == github['event_name'] && 'host' || 'pool' }}",
        "if: github.event.action != 'closed'",
        "if: github.event.pull_request.state == 'closed'",
        "if: github.event.workflow_job.status != 'completed'",
        "if: github.event.workflow_run.event == 'pull_request'",
        "if: github.event.workflow_run.conclusion != 'cancelled'",
        "if: contains(fromJSON('[1]'), github.event_name)",
        "if: env.CI_PROVIDER == 'gitlab'",
        "env:\n  TRIGGER: ${{ github.event_name }}\nif: env.TRIGGER != 'push'",
        "rules:\n  - if: '$CI_PIPELINE_SOURCE == \"web\"'",
        "runs:\n  steps:\n    - run: '[ $GITHUB_ACTIONS = true ]'",
    ],
)
def test_nested_action_or_reusable_yaml(tmp_path: Path, source: str) -> None:
    path = tmp_path / "nested/actions/sub/action.yml"
    path.parent.mkdir(parents=True)
    path.write_text(source + "\n")
    assert any(finding.path == path for finding in guard.check_tree(tmp_path))


def test_event_data_comments_and_typed_decisions_are_allowed(tmp_path: Path) -> None:
    path = tmp_path / "action.yml"
    path.write_text(
        """runs:
  steps:
    - if: fromJSON(steps.edge.outputs.event).is_queue
      env:
        EVENT: ${{ github.event_name }}
      run: |
        # if [ "$GITHUB_EVENT_NAME" = "pull_request" ]; then
        echo "received: $GITHUB_EVENT_NAME"
        args=(--source "$EVENT")
        python3 -I "$ADAPTER" --provider github "${args[@]}"
    - run: echo "${{ 'github.event_name == ''push''' }}"
"""
    )
    assert guard.check_tree(tmp_path) == []


DECISION = "if: github.event_name == 'push'\n"


def write_decision(root: Path, relative: str) -> Path:
    path = root / relative
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(DECISION)
    return path


def git(root: Path, *args: str) -> None:
    assert run_captured(["git", "-C", str(root), *args], timeout=30).returncode == 0


@pytest.mark.parametrize("cache", ["registry", "git"])
def test_an_untracked_repo_root_cargo_cache_is_not_an_owned_workflow(
    tmp_path: Path, cache: str
) -> None:
    git(tmp_path, "init", "--quiet")
    write_decision(tmp_path, f".cargo/{cache}/src/dep-1.0/.github/workflows/ci.yml")
    scanned = [
        write_decision(tmp_path, ".cargo/other/ci.yml"),
        write_decision(tmp_path, ".cargo/ci.yml"),
        write_decision(tmp_path, f"nested/.cargo/{cache}/ci.yml"),
    ]
    found = {finding.path for finding in guard.check_tree(tmp_path)}
    assert found == set(scanned)


def test_a_cargo_cache_with_a_tracked_file_is_still_scanned(tmp_path: Path) -> None:
    git(tmp_path, "init", "--quiet")
    tracked = write_decision(tmp_path, ".cargo/registry/ci.yml")
    git(tmp_path, "add", "--force", ".cargo/registry/ci.yml")
    assert [finding.path for finding in guard.check_tree(tmp_path)] == [tracked]


def test_a_cargo_cache_is_scanned_when_git_cannot_answer(tmp_path: Path) -> None:
    path = write_decision(tmp_path, ".cargo/registry/ci.yml")
    assert [finding.path for finding in guard.check_tree(tmp_path)] == [path]


def test_walker_cli_fails_without_ci_plan_marker(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    directory = tmp_path / ".github/workflows"
    directory.mkdir(parents=True)
    workflow = directory / "ci.yml"
    workflow.write_text("jobs:\n  route:\n    if: github.event_name == 'push'\n")
    assert gha.main(["--workflows-dir", str(directory)]) == 1
    assert "EXPR-010" in capsys.readouterr().out
    workflow.write_text("jobs:\n  route:\n    if: inputs.enabled\n")
    assert gha.main(["--workflows-dir", str(directory)]) == 0
