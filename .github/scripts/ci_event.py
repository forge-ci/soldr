"""Normalize provider metadata before running CI selector scripts.

This bootstrap runs from a reviewed checkout with Python isolated. It selects
script locations and proof operations only. It grants no permissions or trust.
"""

# pyright: strict

from __future__ import annotations

import argparse
import json
from collections.abc import Sequence
from dataclasses import dataclass
from enum import Enum
from typing import TypedDict, cast


class Provider(Enum):
    GITHUB = "github"
    GITLAB = "gitlab"


class Event(Enum):
    REVIEW = "review"
    QUEUE = "queue"
    PUSH = "push"
    SCHEDULE = "schedule"
    DISPATCH = "dispatch"


_EVENTS = {
    Provider.GITHUB: {
        "pull_request": Event.REVIEW,
        "merge_group": Event.QUEUE,
        "push": Event.PUSH,
        "schedule": Event.SCHEDULE,
        "workflow_dispatch": Event.DISPATCH,
    },
    Provider.GITLAB: {
        # Merge request pipelines (including merge trains) do not prove
        # GitHub queue trust. Use the reviewed selector for every MR.
        "merge_request_event": Event.REVIEW,
        "push": Event.PUSH,
        "schedule": Event.SCHEDULE,
        "web": Event.DISPATCH,
    },
}


def parse_event(provider: Provider, source: str) -> Event:
    try:
        return _EVENTS[provider][source]
    except KeyError as exc:
        raise ValueError(f"unsupported {provider.value} CI event: {source!r}") from exc


class EventWire(TypedDict):
    script_dir: str
    reviewed_selector: bool
    is_review: bool
    is_queue: bool
    prefetch_proofs: bool
    use_workflow_sha: bool


@dataclass(frozen=True)
class EventPlan:
    script_dir: str
    reviewed_selector: bool
    is_review: bool
    is_queue: bool
    prefetch_proofs: bool
    use_workflow_sha: bool

    def to_wire(self) -> EventWire:
        return {
            "script_dir": self.script_dir,
            "reviewed_selector": self.reviewed_selector,
            "is_review": self.is_review,
            "is_queue": self.is_queue,
            "prefetch_proofs": self.prefetch_proofs,
            "use_workflow_sha": self.use_workflow_sha,
        }

    def to_json(self) -> str:
        return json.dumps(self.to_wire(), separators=(",", ":"))


def plan(event: Event) -> EventPlan:
    reviewed = event in (Event.REVIEW, Event.DISPATCH)
    return EventPlan(
        script_dir=".ci-selector/.github/scripts" if reviewed else ".github/scripts",
        reviewed_selector=reviewed,
        is_review=event is Event.REVIEW,
        is_queue=event is Event.QUEUE,
        prefetch_proofs=event in (Event.REVIEW, Event.QUEUE),
        use_workflow_sha=event is Event.SCHEDULE,
    )


def parse_plan(raw: str, event: Event) -> EventPlan:
    """Reject extra or missing keys, coerced booleans and path substitution."""
    expected = plan(event)
    payload: object = json.loads(raw)
    if payload != expected.to_wire():
        raise ValueError("CI event plan does not match the provider event")
    # Python dictionary equality treats integer 0/1 as equal to false/true.
    if any(
        type(value) is not bool
        for key, value in cast(dict[str, object], payload).items()
        if key != "script_dir"
    ):
        raise ValueError("CI event plan requires JSON booleans")
    return expected


@dataclass(frozen=True)
class EventArgs:
    event: Event


def parse_cli(argv: Sequence[str] | None) -> EventArgs:
    parser = argparse.ArgumentParser(allow_abbrev=False)
    parser.add_argument("--provider", type=Provider, required=True)
    parser.add_argument("--source", required=True)
    args = parser.parse_args(argv)
    try:
        return EventArgs(parse_event(args.provider, args.source))
    except ValueError as exc:
        parser.error(str(exc))


def main(argv: Sequence[str] | None = None) -> None:
    event = parse_cli(argv).event
    encoded = plan(event).to_json()
    parse_plan(encoded, event)
    print(f"event={encoded}")


if __name__ == "__main__":
    main()
