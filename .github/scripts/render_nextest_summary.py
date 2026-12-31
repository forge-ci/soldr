#!/usr/bin/env python3
"""Render Nextest JUnit XML and `soldr ci-test` stage timings as Markdown (soldr#5688).

Designed for GitHub Actions `$GITHUB_STEP_SUMMARY` alongside Nextest's
`[profile.ci]` compact console output (`status-level = "fail"`). Pure stdlib
Python with `# pyright: strict` typing and zero raw environment-dict access.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import argparse
import json
import re
import sys
import xml.etree.ElementTree as ET
from collections.abc import Sequence
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import NewType

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "src"))
import soldr._env as _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position


@dataclass(frozen=True)
class SummaryDefaults:
    top_n: int = 20
    trace_lines: int = 6
    trace_max_chars: int = 400


SUMMARY = SummaryDefaults()


DEFAULT_TITLE: str = "Nextest Execution Summary"

_ANSI_RE = re.compile(r"\x1b\[[0-9;]*[A-Za-z]")
_STAGE_MS_RE = re.compile(r"soldr ci-test: stage `([^`]+)` completed in (\d+) ms")
_STAGE_GROUP_MS_RE = re.compile(
    r"soldr ci-test: stage group \[([^\]]+)\] completed in (\d+) ms"
)


class JsonObject(dict[str, object]):
    """Typed JSON object mapping adapter (PY-002)."""


class JUnitRootKind(Enum):
    """Supported JUnit XML root element names."""

    TESTSUITES = "testsuites"
    TESTSUITE = "testsuite"


class TestOutcome(Enum):
    """Typed classification of one JUnit `<testcase>` element."""

    PASSED = "passed"
    FAILED = "failed"
    ERRORED = "errored"
    SKIPPED = "skipped"


@dataclass(frozen=True)
class FailureDetails:
    """Failure or skip message and trace body extracted from XML."""

    message: str | None
    trace: str | None


@dataclass(frozen=True)
class TestCaseRecord:
    """One parsed JUnit `<testcase>` record."""

    name: str
    classname: str
    suite: str
    duration_seconds: float
    outcome: TestOutcome
    failure_message: str | None = None
    failure_trace: str | None = None

    @property
    def qualified_name(self) -> str:
        """Return `classname::name` when classname is non-empty."""
        if self.classname:
            return f"{self.classname}::{self.name}"
        return self.name


@dataclass(frozen=True)
class SuiteSummary:
    """Aggregate pass/fail/skip counts for one JUnit `<testsuite>`."""

    name: str
    passed: int
    failed: int
    errored: int
    skipped: int
    duration_seconds: float
    source_path: str

    @property
    def total(self) -> int:
        """Total test cases counted in this suite."""
        return self.passed + self.failed + self.errored + self.skipped


@dataclass(frozen=True)
class ParsedSuite:
    """One parsed `<testsuite>` summary and its test cases."""

    summary: SuiteSummary
    cases: tuple[TestCaseRecord, ...]


@dataclass(frozen=True)
class JUnitParseResult:
    """Outcome of parsing one JUnit XML file."""

    suites: tuple[SuiteSummary, ...]
    cases: tuple[TestCaseRecord, ...]
    note: str | None


TimingSource = NewType("TimingSource", str)


@dataclass(frozen=True)
class StageTiming:
    """Wall-clock timing for one `soldr ci-test` stage."""

    stage: str
    duration_seconds: float
    source: TimingSource


@dataclass(frozen=True)
class StageTimingsResult:
    """Outcome of parsing stage wall-clock timings from one log or JSON file."""

    timings: tuple[StageTiming, ...]
    note: str | None


@dataclass(frozen=True)
class ParsedTestReport:
    """All JUnit suites, test cases, stage timings, and diagnostic notes."""

    suites: tuple[SuiteSummary, ...]
    cases: tuple[TestCaseRecord, ...]
    stage_timings: tuple[StageTiming, ...]
    notes: tuple[str, ...]

    @property
    def total_passed(self) -> int:
        return sum(suite.passed for suite in self.suites)

    @property
    def total_failed(self) -> int:
        return sum(suite.failed for suite in self.suites)

    @property
    def total_errored(self) -> int:
        return sum(suite.errored for suite in self.suites)

    @property
    def total_skipped(self) -> int:
        return sum(suite.skipped for suite in self.suites)

    @property
    def total_tests(self) -> int:
        return sum(suite.total for suite in self.suites)

    @property
    def total_duration_seconds(self) -> float:
        return sum(suite.duration_seconds for suite in self.suites)


@dataclass(frozen=True)
class SummaryCliArgs:
    """Parsed CLI options for `render_nextest_summary.py`."""

    junit_paths: tuple[Path, ...]
    stage_logs: tuple[Path, ...]
    stage_timing_jsons: tuple[Path, ...]
    summary_file: Path | None
    use_github_summary: bool
    append: bool
    top_n: int
    trace_lines: int
    title: str


# stringly: edge
def _parse_junit_root_kind(tag: str) -> JUnitRootKind | None:
    for kind in JUnitRootKind:
        if kind.value == tag:
            return kind
    return None


def _parse_float(raw: str | None, default: float = 0.0) -> float:
    if raw is None:
        return default
    try:
        value = float(raw.strip())
    except ValueError:
        return default
    if value < 0.0:
        return default
    return value


def _strip_ansi(text: str) -> str:
    return _ANSI_RE.sub("", text)


def _strip_namespace(tag: str) -> str:
    if "}" in tag:
        return tag.rsplit("}", 1)[1]
    return tag


def _find_child(elem: ET.Element, local_name: str) -> ET.Element | None:
    for child in elem:
        if _strip_namespace(child.tag) == local_name:
            return child
    return None


def _iter_children(elem: ET.Element, local_name: str) -> tuple[ET.Element, ...]:
    return tuple(child for child in elem if _strip_namespace(child.tag) == local_name)


def _extract_failure_details(elem: ET.Element) -> FailureDetails:
    raw_msg = elem.attrib.get("message")
    message = raw_msg.strip() if raw_msg is not None and raw_msg.strip() else None
    raw_text = elem.text or ""
    cleaned_trace = _strip_ansi(raw_text).strip()
    trace = cleaned_trace if cleaned_trace else None
    return FailureDetails(message=message, trace=trace)


def _parse_testsuite_element(
    suite_elem: ET.Element,
    source_path: str,
) -> ParsedSuite:
    suite_name = suite_elem.attrib.get("name", "").strip() or Path(source_path).stem
    cases: list[TestCaseRecord] = []
    passed = 0
    failed = 0
    errored = 0
    skipped = 0
    case_duration_sum = 0.0

    for tc in _iter_children(suite_elem, "testcase"):
        name = tc.attrib.get("name", "").strip() or "<unnamed>"
        classname = tc.attrib.get("classname", "").strip()
        duration = _parse_float(tc.attrib.get("time"), 0.0)
        case_duration_sum += duration

        failure_elem = _find_child(tc, "failure")
        error_elem = _find_child(tc, "error")
        skipped_elem = _find_child(tc, "skipped")

        if failure_elem is not None:
            outcome = TestOutcome.FAILED
            details = _extract_failure_details(failure_elem)
            failed += 1
        elif error_elem is not None:
            outcome = TestOutcome.ERRORED
            details = _extract_failure_details(error_elem)
            errored += 1
        elif skipped_elem is not None:
            outcome = TestOutcome.SKIPPED
            details = _extract_failure_details(skipped_elem)
            skipped += 1
        else:
            outcome = TestOutcome.PASSED
            details = FailureDetails(message=None, trace=None)
            passed += 1

        cases.append(
            TestCaseRecord(
                name=name,
                classname=classname,
                suite=suite_name,
                duration_seconds=duration,
                outcome=outcome,
                failure_message=details.message,
                failure_trace=details.trace,
            )
        )

    suite_time = _parse_float(suite_elem.attrib.get("time"), case_duration_sum)
    summary = SuiteSummary(
        name=suite_name,
        passed=passed,
        failed=failed,
        errored=errored,
        skipped=skipped,
        duration_seconds=suite_time,
        source_path=source_path,
    )
    return ParsedSuite(summary=summary, cases=tuple(cases))


def parse_junit_file(path: Path) -> JUnitParseResult:
    """Parse one JUnit XML file into suites and test cases, never raising."""
    if not path.is_file():
        return JUnitParseResult((), (), f"JUnit XML file not found: `{path}`")
    try:
        raw_text = path.read_text(encoding="utf-8", errors="replace")
    except OSError as exc:
        return JUnitParseResult((), (), f"Could not read JUnit XML `{path}`: {exc}")
    if not raw_text.strip():
        return JUnitParseResult((), (), f"JUnit XML file is empty: `{path}`")
    try:
        root = ET.fromstring(raw_text)
    except ET.ParseError as exc:
        return JUnitParseResult((), (), f"Malformed JUnit XML `{path}`: {exc}")

    root_tag = _strip_namespace(root.tag)
    root_kind = _parse_junit_root_kind(root_tag)
    match root_kind:
        case JUnitRootKind.TESTSUITES:
            suite_elements = _iter_children(root, "testsuite")
        case JUnitRootKind.TESTSUITE:
            suite_elements = (root,)
        case None:
            return JUnitParseResult(
                (),
                (),
                f"Unexpected JUnit root element `<{root_tag}>` in `{path}`",
            )

    suites: list[SuiteSummary] = []
    cases: list[TestCaseRecord] = []
    source = str(path)
    for suite_elem in suite_elements:
        parsed = _parse_testsuite_element(suite_elem, source)
        suites.append(parsed.summary)
        cases.extend(parsed.cases)
    return JUnitParseResult(tuple(suites), tuple(cases), None)


def parse_stage_log_file(path: Path) -> StageTimingsResult:
    """Extract `soldr ci-test` stage completion timings from a log file."""
    if not path.is_file():
        return StageTimingsResult((), f"Stage log file not found: `{path}`")
    try:
        raw_text = path.read_text(encoding="utf-8", errors="replace")
    except OSError as exc:
        return StageTimingsResult((), f"Could not read stage log `{path}`: {exc}")

    clean = _strip_ansi(raw_text)
    timings: list[StageTiming] = []
    source = str(path)
    for line in clean.splitlines():
        stage_match = _STAGE_MS_RE.search(line)
        if stage_match is not None:
            timings.append(
                StageTiming(
                    stage=stage_match.group(1).strip(),
                    duration_seconds=int(stage_match.group(2)) / 1000.0,
                    source=TimingSource(source),
                )
            )
            continue
        group_match = _STAGE_GROUP_MS_RE.search(line)
        if group_match is not None:
            timings.append(
                StageTiming(
                    stage=f"[{group_match.group(1).strip()}]",
                    duration_seconds=int(group_match.group(2)) / 1000.0,
                    source=TimingSource(source),
                )
            )
    return StageTimingsResult(tuple(timings), None)


def _extract_timing_number(entry: JsonObject) -> float | None:
    raw_ms = entry.get("duration_ms")
    if isinstance(raw_ms, (int, float)) and not isinstance(raw_ms, bool):
        return max(0.0, float(raw_ms) / 1000.0)
    raw_secs = entry.get("duration_seconds")
    if isinstance(raw_secs, (int, float)) and not isinstance(raw_secs, bool):
        return max(0.0, float(raw_secs))
    raw_s = entry.get("duration_s")
    if isinstance(raw_s, (int, float)) and not isinstance(raw_s, bool):
        return max(0.0, float(raw_s))
    return None


def _coerce_json_object(raw: object) -> JsonObject | None:
    if not isinstance(raw, dict):
        return None
    out = JsonObject()
    for key, val in raw.items():  # pyright: ignore[reportUnknownVariableType]
        if isinstance(key, str):
            out[key] = val  # pyright: ignore[reportUnknownVariableType]
    return out


def _timings_from_entries(
    items: Sequence[object], source: str
) -> tuple[StageTiming, ...]:
    timings: list[StageTiming] = []
    for item in items:
        obj = _coerce_json_object(item)
        if obj is None:
            continue
        stage_name = obj.get("stage") or obj.get("name")
        duration = _extract_timing_number(obj)
        if isinstance(stage_name, str) and stage_name.strip() and duration is not None:
            timings.append(
                StageTiming(
                    stage=stage_name.strip(),
                    duration_seconds=duration,
                    source=TimingSource(source),
                )
            )
    return tuple(timings)


def parse_stage_timing_json_file(path: Path) -> StageTimingsResult:
    """Parse stage timing JSON (`{"stages": [...]}` or `[{stage, duration_ms}]` or `{stage: seconds}`)."""
    if not path.is_file():
        return StageTimingsResult((), f"Stage timing JSON file not found: `{path}`")
    try:
        loaded: object = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError) as exc:
        return StageTimingsResult(
            (), f"Could not parse stage timing JSON `{path}`: {exc}"
        )

    source = str(path)
    if isinstance(loaded, list):
        return StageTimingsResult(
            _timings_from_entries(list(loaded), source),  # pyright: ignore[reportUnknownArgumentType]
            None,
        )

    root_obj = _coerce_json_object(loaded)
    if root_obj is None:
        return StageTimingsResult(
            (), f"Unsupported stage timing JSON structure in `{path}`"
        )

    stages_field = root_obj.get("stages")
    if isinstance(stages_field, list):
        return StageTimingsResult(
            _timings_from_entries(list(stages_field), source),  # pyright: ignore[reportUnknownArgumentType]
            None,
        )

    timings = tuple(
        StageTiming(
            stage=key,
            duration_seconds=max(0.0, float(val)),
            source=TimingSource(source),
        )
        for key, val in root_obj.items()
        if isinstance(val, (int, float)) and not isinstance(val, bool)
    )
    return StageTimingsResult(timings, None)


def collect_report(
    junit_paths: Sequence[Path],
    stage_logs: Sequence[Path] = (),
    stage_timing_jsons: Sequence[Path] = (),
) -> ParsedTestReport:
    """Load all requested JUnit XML and stage-timing inputs into one report."""
    suites: list[SuiteSummary] = []
    cases: list[TestCaseRecord] = []
    timings: list[StageTiming] = []
    notes: list[str] = []

    for junit_path in junit_paths:
        parsed = parse_junit_file(junit_path)
        suites.extend(parsed.suites)
        cases.extend(parsed.cases)
        if parsed.note is not None:
            notes.append(parsed.note)

    for log_path in stage_logs:
        parsed_log = parse_stage_log_file(log_path)
        timings.extend(parsed_log.timings)
        if parsed_log.note is not None:
            notes.append(parsed_log.note)

    for json_path in stage_timing_jsons:
        parsed_json = parse_stage_timing_json_file(json_path)
        timings.extend(parsed_json.timings)
        if parsed_json.note is not None:
            notes.append(parsed_json.note)

    return ParsedTestReport(
        suites=tuple(suites),
        cases=tuple(cases),
        stage_timings=tuple(timings),
        notes=tuple(notes),
    )


def slowest_tests(
    cases: Sequence[TestCaseRecord],
    top_n: int = SUMMARY.top_n,
) -> tuple[TestCaseRecord, ...]:
    """Return the top N slowest tests ordered descending by duration."""
    if top_n <= 0:
        return ()
    ordered = sorted(
        cases,
        key=lambda tc: (-tc.duration_seconds, tc.classname, tc.name),
    )
    return tuple(ordered[:top_n])


def failed_tests(cases: Sequence[TestCaseRecord]) -> tuple[TestCaseRecord, ...]:
    """Return all failed or errored test cases in deterministic order."""
    return tuple(
        tc for tc in cases if tc.outcome in (TestOutcome.FAILED, TestOutcome.ERRORED)
    )


def _escape_md_cell(text: str) -> str:
    return text.replace("|", "\\|").replace("\r\n", "\n").replace("\r", "\n")


def _format_trace_preview(
    trace: str | None,
    max_lines: int = SUMMARY.trace_lines,
    max_chars: int = SUMMARY.trace_max_chars,
) -> str:
    if not trace:
        return "—"
    lines = [line.rstrip() for line in trace.splitlines() if line.strip()]
    if not lines:
        return "—"
    clipped = lines[:max_lines]
    joined = "<br>".join(_escape_md_cell(line) for line in clipped)
    if len(joined) > max_chars:
        joined = joined[: max_chars - 3] + "..."
    elif len(lines) > max_lines:
        joined += f"<br>… (+{len(lines) - max_lines} more lines)"
    return joined


def _format_duration(seconds: float) -> str:
    return f"{seconds:.2f}s"


def _render_stage_timings_section(timings: Sequence[StageTiming]) -> list[str]:
    if not timings:
        return []
    lines = [
        "### Stage Wall-Clock Timings",
        "",
        "| Stage | Wall-Clock Duration |",
        "| --- | ---: |",
    ]
    total_stage_s = 0.0
    for timing in timings:
        total_stage_s += timing.duration_seconds
        lines.append(
            f"| `{_escape_md_cell(timing.stage)}` | {_format_duration(timing.duration_seconds)} |"
        )
    lines.append(f"| **Total** | **{_format_duration(total_stage_s)}** |")
    lines.append("")
    return lines


def _render_suite_summary_section(report: ParsedTestReport) -> list[str]:
    if not report.suites:
        if not report.stage_timings:
            return ["_No JUnit test suites or stage timings were found._", ""]
        return []
    lines = [
        "### Suite Summary",
        "",
        "| Suite | Passed | Failed | Errored | Skipped | Total | Duration |",
        "| --- | ---: | ---: | ---: | ---: | ---: | ---: |",
    ]
    for suite in report.suites:
        lines.append(
            f"| `{_escape_md_cell(suite.name)}` | {suite.passed} | {suite.failed} | "
            f"{suite.errored} | {suite.skipped} | {suite.total} | "
            f"{_format_duration(suite.duration_seconds)} |"
        )
    lines.append(
        f"| **Total** | **{report.total_passed}** | **{report.total_failed}** | "
        f"**{report.total_errored}** | **{report.total_skipped}** | "
        f"**{report.total_tests}** | **{_format_duration(report.total_duration_seconds)}** |"
    )
    lines.append("")
    return lines


def _render_failures_section(
    cases: Sequence[TestCaseRecord],
    trace_lines: int,
) -> list[str]:
    failures = failed_tests(cases)
    if not failures:
        return []
    lines = [
        f"### Failures ({len(failures)})",
        "",
        "| Test | Message | Failure Trace (excerpt) |",
        "| --- | --- | --- |",
    ]
    for tc in failures:
        msg = _escape_md_cell(tc.failure_message) if tc.failure_message else "—"
        msg = msg.replace("\n", "<br>")
        trace_excerpt = _format_trace_preview(tc.failure_trace, max_lines=trace_lines)
        lines.append(
            f"| `{_escape_md_cell(tc.qualified_name)}` | {msg} | {trace_excerpt} |"
        )
    lines.append("")
    return lines


def _render_slowest_section(
    cases: Sequence[TestCaseRecord],
    top_n: int,
) -> list[str]:
    top_slow = slowest_tests(cases, top_n=top_n)
    if not top_slow:
        return []
    lines = [
        f"### Top {len(top_slow)} Slowest Tests",
        "",
        "| Rank | Test | Binary / Class | Duration |",
        "| ---: | --- | --- | ---: |",
    ]
    for rank, tc in enumerate(top_slow, start=1):
        binary_col = tc.classname or tc.suite
        lines.append(
            f"| {rank} | `{_escape_md_cell(tc.name)}` | "
            f"`{_escape_md_cell(binary_col)}` | {_format_duration(tc.duration_seconds)} |"
        )
    lines.append("")
    return lines


def _render_notes_section(notes: Sequence[str]) -> list[str]:
    if not notes:
        return []
    lines = ["### Notes", ""]
    lines.extend(f"- {note}" for note in notes)
    lines.append("")
    return lines


def render_markdown(
    report: ParsedTestReport,
    *,
    title: str = DEFAULT_TITLE,
    top_n: int = SUMMARY.top_n,
    trace_lines: int = SUMMARY.trace_lines,
) -> str:
    """Render a crisp GitHub Actions `$GITHUB_STEP_SUMMARY` Markdown report."""
    lines: list[str] = [f"## {title}", ""]
    lines.extend(_render_stage_timings_section(report.stage_timings))
    lines.extend(_render_suite_summary_section(report))
    lines.extend(_render_failures_section(report.cases, trace_lines=trace_lines))
    lines.extend(_render_slowest_section(report.cases, top_n=top_n))
    lines.extend(_render_notes_section(report.notes))
    return "\n".join(lines)


def parse_cli_args(argv: Sequence[str] | None = None) -> SummaryCliArgs:
    """Parse CLI arguments into a frozen `SummaryCliArgs` record."""
    parser = argparse.ArgumentParser(
        description=(
            "Render Nextest JUnit XML and soldr ci-test stage timings to Markdown."
        )
    )
    parser.add_argument(
        "positional_junits",
        nargs="*",
        type=Path,
        help="Optional positional JUnit XML file paths.",
    )
    parser.add_argument(
        "--junit",
        dest="junits",
        action="append",
        type=Path,
        default=[],
        help="Path to a JUnit XML file (repeatable).",
    )
    parser.add_argument(
        "--stage-log",
        dest="stage_logs",
        action="append",
        type=Path,
        default=[],
        help="Path to a soldr ci-test log file for stage wall-clock timings (repeatable).",
    )
    parser.add_argument(
        "--stage-timing-json",
        dest="stage_timing_jsons",
        action="append",
        type=Path,
        default=[],
        help="Path to a JSON file containing stage timings (repeatable).",
    )
    parser.add_argument(
        "--summary-file",
        type=Path,
        default=None,
        help="Destination Markdown file (e.g. $GITHUB_STEP_SUMMARY).",
    )
    parser.add_argument(
        "--github-summary",
        action="store_true",
        help="Append rendered Markdown to $GITHUB_STEP_SUMMARY when set.",
    )
    parser.add_argument(
        "--append",
        action="store_true",
        help="Append to --summary-file instead of overwriting.",
    )
    parser.add_argument(
        "--top-n",
        type=int,
        default=SUMMARY.top_n,
        help=f"Number of slowest tests to list (default: {SUMMARY.top_n}).",
    )
    parser.add_argument(
        "--trace-lines",
        type=int,
        default=SUMMARY.trace_lines,
        help=f"Max trace lines per failure row (default: {SUMMARY.trace_lines}).",
    )
    parser.add_argument(
        "--title",
        type=str,
        default=DEFAULT_TITLE,
        help="Top-level Markdown heading.",
    )

    ns = parser.parse_args(argv)
    all_junits = tuple(ns.junits) + tuple(ns.positional_junits)
    return SummaryCliArgs(
        junit_paths=all_junits,
        stage_logs=tuple(ns.stage_logs),
        stage_timing_jsons=tuple(ns.stage_timing_jsons),
        summary_file=ns.summary_file,
        use_github_summary=bool(ns.github_summary),
        append=bool(ns.append),
        top_n=max(0, int(ns.top_n)),
        trace_lines=max(1, int(ns.trace_lines)),
        title=str(ns.title),
    )


def _resolve_summary_target(args: SummaryCliArgs) -> Path | None:
    if args.summary_file is not None:
        return args.summary_file
    if args.use_github_summary:
        raw = _env.get(EnvKey.GITHUB_STEP_SUMMARY)
        if raw is not None and raw.strip():
            return Path(raw)
    return None


def main(argv: Sequence[str] | None = None) -> int:
    """CLI entry point: parse inputs, render Markdown, and write/print output."""
    args = parse_cli_args(argv)
    report = collect_report(
        junit_paths=args.junit_paths,
        stage_logs=args.stage_logs,
        stage_timing_jsons=args.stage_timing_jsons,
    )
    markdown = render_markdown(
        report,
        title=args.title,
        top_n=args.top_n,
        trace_lines=args.trace_lines,
    )
    target = _resolve_summary_target(args)
    if target is not None:
        target.parent.mkdir(parents=True, exist_ok=True)
        mode = "a" if (args.append or args.use_github_summary) else "w"
        with target.open(mode, encoding="utf-8") as handle:
            handle.write(markdown)
    else:
        sys.stdout.write(markdown)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
