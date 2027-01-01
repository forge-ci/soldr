#!/usr/bin/env python3
"""Fail a full CI run when any canonical target or smoke job was skipped."""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import sys
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import Any, NamedTuple, Sequence

# Resolve the adapter from the same reviewed checkout as this policy.
sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "src"))
from soldr import _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position

ROOT = Path(__file__).resolve().parents[2]
EXTRA_REQUIRED = {
    "setup-soldr-action",
    "lint",
    "build-linux-x64",
    "pep517-daemon-smoke",
    "windows-e2e-policy",
    "e2e-cross-bootstrap-soldr",
    "e2e-linux-x64-gnu-build",
    "wheel-cross-policy",
    "wheel-cross-verify",
}


@dataclass(frozen=True)
class JsonDocument:
    """A parsed JSON object whose schema the consumers validate field by field."""

    fields: dict  # raw JSON object at the parse boundary

    def get(self, key: str, default: Any = None) -> Any:
        return self.fields.get(key, default)


class _JobOutcome(Enum):
    SUCCESS = "success"
    CANCELLED = "cancelled"
    ABANDONED = "abandoned"
    OTHER = "other"


class _EventKind(Enum):
    PULL_REQUEST = "pull_request"
    OTHER = "other"


class _BannedLabel(Enum):
    CI_FULL = "ci-full"


def parse_job_outcome(raw: object) -> _JobOutcome:
    if raw == "success":
        return _JobOutcome.SUCCESS
    if raw == "cancelled":
        return _JobOutcome.CANCELLED
    if raw == "abandoned":
        return _JobOutcome.ABANDONED
    return _JobOutcome.OTHER


# stringly: edge
def _parse_event_kind(raw: object) -> _EventKind:
    if isinstance(raw, str) and raw.strip().lower() == _EventKind.PULL_REQUEST.value:
        return _EventKind.PULL_REQUEST
    return _EventKind.OTHER


# stringly: edge
def _is_banned_pr_label_name(name: str) -> bool:
    return name.strip().casefold() == _BannedLabel.CI_FULL.value


def parse_pr_labels_json(raw: str) -> tuple[str, ...]:
    """Parse a JSON array of PR label strings or GitHub label objects at the CLI edge."""
    parsed = json.loads(raw)
    if not isinstance(parsed, list):
        raise ValueError("expected JSON array of labels")
    names: list[str] = []
    for item in parsed:
        raw_name: object
        if isinstance(item, str):
            raw_name = item
        elif isinstance(item, dict):
            raw_name = item.get("name")
        else:
            continue
        if isinstance(raw_name, str) and raw_name.strip():
            names.append(raw_name.strip())
    return tuple(names)


def banned_pr_label_failures(event_name: str, pr_labels_json: str) -> list[str]:
    """Fail closed if a pull_request full-coverage invocation carries banned `ci-full`."""
    if _parse_event_kind(event_name) is not _EventKind.PULL_REQUEST:
        return []
    cleaned = pr_labels_json.strip()
    if not cleaned:
        return []
    try:
        labels = parse_pr_labels_json(cleaned)
    except ValueError as error:
        return [f"invalid --pr-labels-json payload for pull_request: {error}"]
    failures: list[str] = []
    seen: set[str] = set()
    for label_name in labels:
        if not _is_banned_pr_label_name(label_name):
            continue
        key = label_name.casefold()
        if key in seen:
            continue
        seen.add(key)
        failures.append(
            f"banned PR label {label_name!r}: `ci-full` is retired/banned on pull "
            "requests; remove the label and use local proofing (`./push`), "
            "deterministic path-scoped lanes, or `target-replay.yml` / release "
            "`workflow_dispatch`"
        )
    return failures


_LINT_JOB = "lint"
_REQUIRED_JOBS_KEY = "required_jobs"
_RUN_JOB_FIELD = "run_job"


def required_jobs(contract: JsonDocument, *, skip_lint: bool = False) -> set[str]:  # noqa: C901
    declared = contract.get(_REQUIRED_JOBS_KEY, list(EXTRA_REQUIRED))
    has_required_jobs = _REQUIRED_JOBS_KEY in contract.fields
    if has_required_jobs and (
        not isinstance(contract.get("schema_version"), int)
        or isinstance(contract.get("schema_version"), bool)
        or contract.get("schema_version") != 1
    ):
        raise ValueError("portable coverage contract requires schema_version 1")
    if (
        not isinstance(declared, list)
        or not declared
        or any(
            not isinstance(job, str)
            or not re.fullmatch(r"[A-Za-z_][A-Za-z0-9_-]*", job)
            for job in declared
        )
        or len(set(declared)) != len(declared)
    ):
        raise ValueError("required_jobs must be a nonempty list of unique job names")
    jobs = set(declared)
    targets = contract.get("targets")
    if not isinstance(targets, list):
        raise ValueError("targets must be a list")
    identities = set()
    for target in targets:
        if not isinstance(target, dict) or not isinstance(target.get("ci"), dict):
            raise ValueError("target must declare a ci object")
        if has_required_jobs:
            identity = target.get("triple")
            if (
                not isinstance(identity, str)
                or not identity.strip()
                or identity in identities
            ):
                raise ValueError(
                    "portable target identities must be nonempty and unique"
                )
            identities.add(identity)
        ci = target["ci"]
        for field in ("build_job", _RUN_JOB_FIELD):
            job = ci.get(field)
            if field == _RUN_JOB_FIELD and job is None:
                continue
            if not isinstance(job, str) or not re.fullmatch(
                r"[A-Za-z_][A-Za-z0-9_-]*", job
            ):
                raise ValueError(f"target {field} must be a valid job ID")
        jobs.add(ci["build_job"])
        if ci.get(_RUN_JOB_FIELD):
            jobs.add(ci[_RUN_JOB_FIELD])
    if skip_lint and _LINT_JOB in jobs:
        jobs.remove(_LINT_JOB)
        jobs.add("lint-docs")
    return jobs


def coverage_failures(
    contract: JsonDocument,
    needs: JsonDocument,
    *,
    expected_sha: str | None = None,
    selected_sha: str | None = None,
    skip_lint: bool = False,
) -> list[str]:
    failures = []
    if expected_sha is not None or selected_sha is not None:
        if (
            not isinstance(expected_sha, str)
            or not re.fullmatch(r"[0-9a-fA-F]{40}", expected_sha)
            or not isinstance(selected_sha, str)
            or selected_sha.lower() != expected_sha.lower()
        ):
            failures.append(
                "candidate SHA is missing, invalid, or does not match selection"
            )
    for job in sorted(required_jobs(contract, skip_lint=skip_lint)):
        result = needs.get(job)
        state = result.get("result") if isinstance(result, dict) else "missing"
        outcome = parse_job_outcome(state)
        if outcome in (_JobOutcome.CANCELLED, _JobOutcome.ABANDONED):
            # No runner means no execution proof, even for capacity starvation.
            # `needs` cannot attest runner allocation; never infer a waiver from
            # a cancellation. Keep the required check and release gate closed.
            failures.append(
                f"{job}: {state} (execution unproven; runner capacity does not "
                "waive required coverage; rerun the lane)"
            )
        elif outcome is not _JobOutcome.SUCCESS:
            failures.append(f"{job}: {state or 'missing'}")
    for target in contract.fields["targets"]:
        ci = target["ci"]
        if ci.get("run_job"):
            continue
        issue = ci.get("execution_exception", {}).get("issue")
        reference = f" (soldr#{issue})" if issue else ""
        failures.append(f"{target['triple']}: no full-CI execution job{reference}")
    return failures


class _CliArgs(NamedTuple):
    contract: Path | None
    expected_sha: str | None
    selected_sha: str | None
    report: Path | None
    event_name: str
    pr_labels_json: str


def _parse_cli_args(
    parser: argparse.ArgumentParser, argv: Sequence[str] | None = None
) -> _CliArgs:
    raw = parser.parse_args(argv)
    if (
        not isinstance(raw.contract, Path | None)
        or not isinstance(raw.expected_sha, str | None)
        or not isinstance(raw.selected_sha, str | None)
        or not isinstance(raw.report, Path | None)
        or not isinstance(raw.event_name, str)
        or not isinstance(raw.pr_labels_json, str)
    ):
        raise ValueError("Invalid parsed command-line arguments")
    return _CliArgs(
        contract=raw.contract,
        expected_sha=raw.expected_sha,
        selected_sha=raw.selected_sha,
        report=raw.report,
        event_name=raw.event_name,
        pr_labels_json=raw.pr_labels_json,
    )


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--contract", type=Path)
    parser.add_argument("--expected-sha")
    parser.add_argument("--selected-sha")
    parser.add_argument("--report", type=Path)
    parser.add_argument("--event-name", default="")
    parser.add_argument("--pr-labels-json", default="")
    args = _parse_cli_args(parser, argv)
    contract_path = args.contract or ROOT / "ci" / "canonical-targets.json"
    raw = contract_path.read_bytes()
    contract = JsonDocument(json.loads(raw))
    needs = JsonDocument(json.loads(_env.require(EnvKey.CI_NEEDS_JSON)))
    if args.contract and "required_jobs" not in contract.fields:
        raise ValueError("portable contract requires explicit required_jobs")
    if (args.contract or args.report) and (
        not args.expected_sha or not args.selected_sha
    ):
        raise ValueError("portable coverage and reports require both candidate SHAs")
    skip_lint = _env.flag(EnvKey.CI_SKIP_LINT)
    effective_event = args.event_name or (
        _env.get(EnvKey.GITHUB_EVENT_NAME, "") if args.pr_labels_json else ""
    )
    failures = banned_pr_label_failures(
        effective_event, args.pr_labels_json
    ) + coverage_failures(
        contract,
        needs,
        expected_sha=args.expected_sha,
        selected_sha=args.selected_sha,
        skip_lint=skip_lint,
    )
    if args.report and args.expected_sha and args.selected_sha:
        jobs = sorted(required_jobs(contract, skip_lint=skip_lint))
        args.report.parent.mkdir(parents=True, exist_ok=True)
        args.report.write_text(
            json.dumps(
                {
                    "schema": "fleet-ci-coverage/v1",
                    "manifest_sha256": hashlib.sha256(raw).hexdigest(),
                    "candidate_sha": args.expected_sha.lower(),
                    "selected_sha": args.selected_sha.lower(),
                    "required_jobs": jobs,
                    "outcomes": {
                        job: (
                            needs.get(job, {}).get("result", "missing")
                            if isinstance(needs.get(job, {}), dict)
                            else "missing"
                        )
                        for job in jobs
                    },
                    "failures": failures,
                    "success": not failures,
                },
                indent=2,
            )
            + "\n",
            encoding="utf-8",
        )
    if failures:
        for failure in failures:
            print(f"::error::full CI coverage incomplete: {failure}")
        return 1
    print("Full CI coverage complete for all declared targets and smoke jobs")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
