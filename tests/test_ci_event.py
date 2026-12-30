"""Exercise the provider edge independently of checkout and proof policy."""

import json
from pathlib import Path

import pytest
from conftest import load_script_module

EDGE = load_script_module(
    Path(__file__).parents[1] / ".github/scripts/ci_event.py", "ci_event"
)


@pytest.mark.parametrize(
    ("provider", "source", "reviewed", "review", "queue", "schedule"),
    [
        ("github", "pull_request", True, True, False, False),
        ("github", "workflow_dispatch", True, False, False, False),
        ("github", "merge_group", False, False, True, False),
        ("github", "schedule", False, False, False, True),
        ("github", "push", False, False, False, False),
        ("gitlab", "merge_request_event", True, True, False, False),
        ("gitlab", "web", True, False, False, False),
        ("gitlab", "schedule", False, False, False, True),
        ("gitlab", "push", False, False, False, False),
    ],
)
def test_provider_plan(
    provider: str,
    source: str,
    reviewed: bool,
    review: bool,
    queue: bool,
    schedule: bool,
    capsys: pytest.CaptureFixture[str],
) -> None:
    EDGE.main(["--provider", provider, "--source", source])
    key, raw = capsys.readouterr().out.strip().split("=", 1)
    assert key == "event"
    assert json.loads(raw) == {
        "script_dir": ".ci-selector/.github/scripts" if reviewed else ".github/scripts",
        "reviewed_selector": reviewed,
        "is_review": review,
        "is_queue": queue,
        "prefetch_proofs": review or queue,
        "use_workflow_sha": schedule,
    }


@pytest.mark.parametrize(
    ("provider", "source"),
    [
        ("unknown", "push"),
        ("github", "pull_request_target"),
        ("github", ""),
        ("github", "merge_request_event"),
        ("gitlab", "merge_group"),
        ("gitlab", "external_pull_request_event"),
    ],
)
def test_unsupported_event_has_no_outputs(
    provider: str, source: str, capsys: pytest.CaptureFixture[str]
) -> None:
    with pytest.raises(SystemExit) as exc:
        EDGE.main(["--provider", provider, "--source", source])
    assert exc.value.code != 0
    assert not capsys.readouterr().out


@pytest.mark.parametrize(
    "field,value",
    [
        ("is_review", 1),
        ("is_review", "true"),
        ("extra", False),
        ("script_dir", ".github/scripts"),
        ("script_dir", "../untrusted"),
        ("is_queue", True),
    ],
)
def test_event_schema_rejects_forged_decisions(
    field: str, value: int | str | bool
) -> None:
    event = EDGE.Event.REVIEW
    raw = json.loads(EDGE.plan(event).to_json())
    with pytest.raises(ValueError):
        EDGE.parse_plan(json.dumps(raw | {field: value}), event)
    del raw["is_review"]
    with pytest.raises(ValueError):
        EDGE.parse_plan(json.dumps(raw), event)
