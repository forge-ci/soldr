"""Tests for `.github/scripts/render_nextest_summary.py` and `[profile.ci]` (soldr#5688)."""

from __future__ import annotations

import importlib.util
import json
import sys
import tomllib
from pathlib import Path
from types import ModuleType

REPO_ROOT = Path(__file__).resolve().parents[1]
SCRIPT_PATH = REPO_ROOT / ".github" / "scripts" / "render_nextest_summary.py"
NEXTEST_CONFIG = REPO_ROOT / ".config" / "nextest.toml"


def _load_renderer() -> ModuleType:
    spec = importlib.util.spec_from_file_location("render_nextest_summary", SCRIPT_PATH)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


RENDERER = _load_renderer()


def _sample_junit_xml(case_count: int = 25) -> str:
    cases: list[str] = []
    for idx in range(1, case_count + 1):
        duration = idx * 0.25
        cases.append(
            f'    <testcase name="test_case_{idx:02d}" '
            f'classname="soldr_cli::integration" time="{duration:.3f}"/>'
        )
    cases.append(
        '    <testcase name="test_skipped_one" classname="soldr_core" time="0.001">'
        '      <skipped message="platform-only"/>'
        "    </testcase>"
    )
    cases.append(
        '    <testcase name="test_failed_one" classname="soldr_daemon::broker" time="1.500">'
        '      <failure message="assertion failed: expected 200 | got 500">'
        "thread 'test_failed_one' panicked at src/lib.rs:42\n"
        "left: 200\n"
        "right: 500\n"
        "note: backtrace line 1\n"
        "note: backtrace line 2\n"
        "note: backtrace line 3\n"
        "note: backtrace line 4\n"
        "      </failure>"
        "    </testcase>"
    )
    body = "\n".join(cases)
    return (
        '<?xml version="1.0" encoding="UTF-8"?>\n'
        '<testsuites name="soldr-ci" tests="27" failures="1" errors="0">\n'
        '  <testsuite name="soldr-cli::integration" tests="27" failures="1" '
        'errors="0" skipped="1" time="85.500">\n'
        f"{body}\n"
        "  </testsuite>\n"
        "</testsuites>\n"
    )


def test_valid_junit_renders_totals_top20_slowest_and_failures(tmp_path: Path) -> None:
    junit = tmp_path / "junit-ci.xml"
    junit.write_text(_sample_junit_xml(25), encoding="utf-8")

    stage_log = tmp_path / "ci-test.log"
    stage_log.write_text(
        "soldr ci-test: stage `nextest-compile` completed in 12500 ms\n"
        "soldr ci-test: stage `unit-tests` completed in 9400 ms\n"
        "soldr ci-test: stage `nextest` completed in 45100 ms\n",
        encoding="utf-8",
    )

    report = RENDERER.collect_report(junit_paths=[junit], stage_logs=[stage_log])
    assert report.total_passed == 25
    assert report.total_failed == 1
    assert report.total_errored == 0
    assert report.total_skipped == 1
    assert report.total_tests == 27
    assert len(report.stage_timings) == 3

    md = RENDERER.render_markdown(report, top_n=20)
    assert "### Stage Wall-Clock Timings" in md
    assert "`nextest-compile`" in md
    assert "12.50s" in md
    assert "`unit-tests`" in md
    assert "9.40s" in md
    assert "### Suite Summary" in md
    assert "| **Total** | **25** | **1** | **0** | **1** | **27** |" in md

    # Failure table includes escaped pipe and trace excerpt.
    assert "### Failures (1)" in md
    assert "`soldr_daemon::broker::test_failed_one`" in md
    assert r"assertion failed: expected 200 \| got 500" in md
    assert "thread 'test_failed_one' panicked" in md

    # Top 20 slowest tests are ordered strictly descending by duration.
    assert "### Top 20 Slowest Tests" in md
    slow = RENDERER.slowest_tests(report.cases, top_n=20)
    assert len(slow) == 20
    assert slow[0].name == "test_case_25"
    assert slow[0].duration_seconds == 6.25
    assert slow[1].name == "test_case_24"
    durations = [tc.duration_seconds for tc in slow]
    assert durations == sorted(durations, reverse=True)
    assert "| 1 | `test_case_25` |" in md
    assert "| 20 |" in md
    assert "| 21 |" not in md


def test_missing_empty_and_malformed_junit_handled_gracefully(tmp_path: Path) -> None:
    missing = tmp_path / "does-not-exist.xml"
    empty = tmp_path / "empty.xml"
    empty.write_text("   \n", encoding="utf-8")
    malformed = tmp_path / "bad.xml"
    malformed.write_text("<testsuites><unclosed>", encoding="utf-8")

    summary_out = tmp_path / "summary.md"
    rc = RENDERER.main(
        [
            "--junit",
            str(missing),
            "--junit",
            str(empty),
            "--junit",
            str(malformed),
            "--summary-file",
            str(summary_out),
        ]
    )
    assert rc == 0
    content = summary_out.read_text(encoding="utf-8")
    assert "No JUnit test suites or stage timings were found" in content
    assert "not found" in content
    assert "is empty" in content
    assert "Malformed JUnit XML" in content


def test_stage_timing_json_and_github_summary_env(tmp_path: Path) -> None:
    timing_json = tmp_path / "timings.json"
    timing_json.write_text(
        json.dumps(
            {
                "stages": [
                    {"stage": "lint", "duration_ms": 4200},
                    {"stage": "compile", "duration_seconds": 15.5},
                ]
            }
        ),
        encoding="utf-8",
    )
    gh_summary = tmp_path / "gh-summary.md"
    with RENDERER._env.patch({RENDERER.EnvKey.GITHUB_STEP_SUMMARY: str(gh_summary)}):
        rc = RENDERER.main(
            [
                "--stage-timing-json",
                str(timing_json),
                "--github-summary",
                "--title",
                "CI Stages",
            ]
        )
    assert rc == 0
    text = gh_summary.read_text(encoding="utf-8")
    assert "## CI Stages" in text
    assert "`lint`" in text
    assert "4.20s" in text
    assert "`compile`" in text
    assert "15.50s" in text


def test_nextest_toml_declares_compact_ci_profile() -> None:
    """Verify `.config/nextest.toml` exposes `[profile.ci]` with compact logging and JUnit output."""
    with NEXTEST_CONFIG.open("rb") as handle:
        config = tomllib.load(handle)

    ci_profile = config["profile"]["ci"]
    assert ci_profile["fail-fast"] is False
    assert ci_profile["status-level"] == "fail"
    assert ci_profile["final-status-level"] == "slow"
    assert ci_profile["failure-output"] == "immediate-final"
    assert ci_profile["success-output"] == "never"
    assert ci_profile["hide-progress-bar"] is True

    junit = ci_profile["junit"]
    assert junit["path"] == "junit-ci.xml"
    assert junit["store-success-output"] is False
    assert junit["store-failure-output"] is True
