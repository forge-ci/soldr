#!/usr/bin/env python3
"""Typed decision planner for `.github/workflows/target-replay.yml` (soldr#5823, Refs #5819).

Validates a single requested canonical target triple against `ci/canonical-targets.json`
in stdlib-only isolated Python (`python -I`), failing closed on any unknown target or
invalid boolean flag, and emits a flat typed JSON `plan` output for `cross-build` and
optional `target-run` replay.

Usage:
    python3 -I .github/scripts/target_replay_plan.py \
      --target x86_64-unknown-linux-gnu \
      --source-ref "" \
      --run-target-tests false \
      --selector-domains "" \
      --github-output "$GITHUB_OUTPUT"
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import argparse
import json
import sys
from collections.abc import Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import NamedTuple, TypedDict, cast

STDLIB_PYTHON_FLOOR = (3, 10)
if sys.version_info < STDLIB_PYTHON_FLOOR:  # pragma: no cover - old runner image
    sys.exit(
        f"target_replay_plan.py needs Python >= "
        f"{'.'.join(map(str, STDLIB_PYTHON_FLOOR))}, got {sys.version.split()[0]}"
    )

REPO_ROOT = Path(__file__).resolve().parents[2]
DEFAULT_TARGETS_PATH = REPO_ROOT / "ci" / "canonical-targets.json"


@dataclass(frozen=True)
class CanonicalTargetSpec:
    """One canonical target entry decoded from `ci/canonical-targets.json`."""

    triple: str
    alias: str
    runner: str
    has_run_job: bool


@dataclass(frozen=True)
class TargetReplayPlan:
    """Typed replay plan emitted to `GITHUB_OUTPUT` as `plan=<json>`."""

    target: str
    source_ref: str
    artifact_name: str
    upload_test_archive: bool
    run_target_run: bool
    runs_on: str
    selector_domains: tuple[str, ...]
    summary: str


class TargetReplayPlanWire(TypedDict):
    """Exact JSON schema emitted for `TargetReplayPlan`."""

    target: str
    source_ref: str
    artifact_name: str
    upload_test_archive: bool
    run_target_run: bool
    runs_on: str
    selector_domains: list[str]
    summary: str


def serialize_typed_plan(plan: TargetReplayPlan) -> str:
    """Serialize `TargetReplayPlan` into compact single-line JSON."""
    payload: TargetReplayPlanWire = {
        "target": plan.target,
        "source_ref": plan.source_ref,
        "artifact_name": plan.artifact_name,
        "upload_test_archive": plan.upload_test_archive,
        "run_target_run": plan.run_target_run,
        "runs_on": plan.runs_on,
        "selector_domains": list(plan.selector_domains),
        "summary": plan.summary,
    }
    encoded = json.dumps(payload, separators=(",", ":"), ensure_ascii=True)
    if "\n" in encoded or "\r" in encoded:  # pragma: no cover
        raise ValueError("serialized typed plan must be single-line JSON")
    return encoded


def write_typed_plan(
    plan: TargetReplayPlan, output_path: Path | str | None, *, key: str = "plan"
) -> str:
    """Serialize `TargetReplayPlan` and append `<key>=<json>` to `GITHUB_OUTPUT`."""
    encoded = serialize_typed_plan(plan)
    if output_path is not None:
        path = Path(output_path)
        path.parent.mkdir(parents=True, exist_ok=True)
        with path.open("a", encoding="utf-8") as handle:
            handle.write(f"{key}={encoded}\n")
    return encoded


# stringly: edge
def parse_bool(raw: str) -> bool:
    """Strictly parse a boolean CLI argument (`true` or `false`)."""
    cleaned = raw.strip().lower()
    if cleaned == "true":
        return True
    if cleaned == "false":
        return False
    raise ValueError(f"invalid boolean value {raw!r}; expected 'true' or 'false'")


# stringly: edge
def parse_selector_domains(raw: str) -> tuple[str, ...]:
    """Parse a comma-separated list of selector domains into a sorted unique tuple."""
    domains = {part.strip() for part in raw.split(",") if part.strip()}
    return tuple(sorted(domains))


# stringly: edge
def load_canonical_targets(
    targets_path: Path = DEFAULT_TARGETS_PATH,
) -> tuple[CanonicalTargetSpec, ...]:
    """Load canonical target metadata from `ci/canonical-targets.json`."""
    raw_doc: object = json.loads(targets_path.read_text(encoding="utf-8"))
    if not isinstance(raw_doc, dict):
        raise ValueError(f"{targets_path} must contain a JSON object")
    doc = cast(dict[str, object], raw_doc)
    raw_targets = doc.get("targets")
    if not isinstance(raw_targets, list) or not raw_targets:
        raise ValueError(f"{targets_path} missing non-empty 'targets' list")

    specs: list[CanonicalTargetSpec] = []
    for idx, entry_obj in enumerate(cast(list[object], raw_targets)):
        if not isinstance(entry_obj, dict):
            raise ValueError(f"{targets_path}: targets[{idx}] must be an object")
        entry = cast(dict[str, object], entry_obj)
        triple = entry.get("triple")
        alias = entry.get("alias")
        ci_obj = entry.get("ci")
        if (
            not isinstance(triple, str)
            or not triple.strip()
            or not isinstance(alias, str)
            or not alias.strip()
            or not isinstance(ci_obj, dict)
        ):
            raise ValueError(f"{targets_path}: malformed targets[{idx}] entry")
        ci_meta = cast(dict[str, object], ci_obj)
        runner = ci_meta.get("runner")
        if not isinstance(runner, str) or not runner.strip():
            raise ValueError(f"{targets_path}: targets[{idx}].ci.runner must be set")
        run_job = ci_meta.get("run_job")
        has_run_job = isinstance(run_job, str) and bool(run_job.strip())
        specs.append(
            CanonicalTargetSpec(
                triple=triple.strip(),
                alias=alias.strip(),
                runner=runner.strip(),
                has_run_job=has_run_job,
            )
        )
    return tuple(specs)


def build_target_replay_plan(
    *,
    target: str,
    source_ref: str,
    run_target_tests: bool,
    selector_domains: tuple[str, ...],
    catalog: Sequence[CanonicalTargetSpec],
) -> TargetReplayPlan:
    """Validate `target` against the canonical catalog and compute the replay plan."""
    cleaned_target = target.strip()
    by_triple = {spec.triple: spec for spec in catalog}
    spec = by_triple.get(cleaned_target)
    if spec is None:
        valid = ", ".join(entry.triple for entry in catalog)
        raise ValueError(
            f"unknown canonical target triple {target!r}; expected one of: {valid}"
        )

    cleaned_ref = source_ref.strip()
    should_run_target = run_target_tests and spec.has_run_job
    mode_label = "build+test" if should_run_target else "build-only"
    summary_parts = [
        f"target={spec.triple}",
        f"mode={mode_label}",
        f"runner={spec.runner}",
    ]
    if cleaned_ref:
        summary_parts.append(f"ref={cleaned_ref}")
    if selector_domains:
        summary_parts.append(f"domains={','.join(selector_domains)}")

    return TargetReplayPlan(
        target=spec.triple,
        source_ref=cleaned_ref,
        artifact_name=f"soldr-target-replay-{spec.alias}",
        upload_test_archive=should_run_target,
        run_target_run=should_run_target,
        runs_on=spec.runner,
        selector_domains=selector_domains,
        summary=" ".join(summary_parts),
    )


class _CliArgs(NamedTuple):
    target: str
    source_ref: str
    run_target_tests: str
    selector_domains: str
    targets_file: Path
    github_output: str


def _parse_cli_args(
    parser: argparse.ArgumentParser, argv: list[str] | None
) -> _CliArgs:
    raw = parser.parse_args(argv)
    if (
        not isinstance(raw.target, str)
        or not isinstance(raw.source_ref, str)
        or not isinstance(raw.run_target_tests, str)
        or not isinstance(raw.selector_domains, str)
        or not isinstance(raw.targets_file, Path)
        or not isinstance(raw.github_output, str)
    ):
        raise ValueError("Invalid parsed command-line arguments")
    return _CliArgs(
        target=raw.target,
        source_ref=raw.source_ref,
        run_target_tests=raw.run_target_tests,
        selector_domains=raw.selector_domains,
        targets_file=raw.targets_file,
        github_output=raw.github_output,
    )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--target",
        required=True,
        help="canonical target triple from ci/canonical-targets.json",
    )
    parser.add_argument(
        "--source-ref",
        default="",
        help="optional git ref or commit SHA to replay",
    )
    parser.add_argument(
        "--run-target-tests",
        default="false",
        help="whether to upload the nextest archive and execute _ci-target-run.yml (true|false)",
    )
    parser.add_argument(
        "--selector-domains",
        default="",
        help="optional comma-separated selector domains for diagnostics/planning",
    )
    parser.add_argument(
        "--targets-file",
        type=Path,
        default=DEFAULT_TARGETS_PATH,
        help="path to canonical-targets.json (default: ci/canonical-targets.json)",
    )
    parser.add_argument(
        "--github-output",
        default="",
        help="path to GITHUB_OUTPUT file to append plan=<json>",
    )
    args = _parse_cli_args(parser, argv)

    try:
        catalog = load_canonical_targets(args.targets_file)
        run_tests = parse_bool(args.run_target_tests)
        domains = parse_selector_domains(args.selector_domains)
        plan = build_target_replay_plan(
            target=args.target,
            source_ref=args.source_ref,
            run_target_tests=run_tests,
            selector_domains=domains,
            catalog=catalog,
        )
    except (OSError, ValueError) as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1

    output_path = args.github_output.strip()
    encoded = write_typed_plan(plan, Path(output_path) if output_path else None)
    print(f"target_replay_plan: plan={encoded}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
