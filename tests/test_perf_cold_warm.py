"""Regression tests for perf-cold-warm session metrics and report inventory (soldr#5457).

Covers Findings 21-22:
- Distinguishing unavailable, malformed, measured-zero, and measured session stats
  without discarding `soldr session-end --json` errors or misdiagnosing absent
  telemetry as a 0% cache regression.
- Resolving producer and consumer report paths consistently under the same root,
  verifying each expected session/flush/shutdown report individually, naming
  missing or workspace-diverged files even when a single zccache log matches,
  and keeping evidence collection independent of the build verdict.
"""

from __future__ import annotations

import ast
import json
import sys
from dataclasses import dataclass
from pathlib import Path

import pytest
import yaml
from conftest import load_script_module

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "src"))
from soldr import _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position

REPO_ROOT = Path(__file__).resolve().parents[1]
SCRIPT = REPO_ROOT / ".github" / "scripts" / "perf_cold_warm.py"
WORKFLOW = REPO_ROOT / ".github" / "workflows" / "perf-cold-warm.yml"


class OutputMap(dict[str, str]):
    """Parsed GITHUB_OUTPUT key -> value mapping (PY-002)."""


@dataclass(frozen=True)
class CliRunResult:
    returncode: int
    stdout: str
    stderr: str
    outputs: OutputMap
    summary: str


@pytest.fixture(scope="module")
def helper():
    return load_script_module(SCRIPT, "perf_cold_warm")


def _write_fake_soldr(tmp_path: Path, body: str) -> Path:
    bin_dir = tmp_path / "fake-bin"
    bin_dir.mkdir(parents=True, exist_ok=True)
    tool = bin_dir / "soldr"
    tool.write_text("#!/usr/bin/env bash\n" + body, encoding="utf-8")
    tool.chmod(0o755)
    return tool


def _parse_github_output(text: str) -> OutputMap:
    parsed = OutputMap()
    for line in text.splitlines():
        if "=" in line:
            key, value = line.split("=", 1)
            parsed[key] = value
    return parsed


def _run_cli(helper, tmp_path: Path, argv: list[str], capsys) -> CliRunResult:
    out_file = tmp_path / "gh-output.txt"
    summary_file = tmp_path / "gh-summary.md"
    out_file.write_text("", encoding="utf-8")
    summary_file.write_text("", encoding="utf-8")
    with _env.patch(
        {
            EnvKey.GITHUB_OUTPUT: str(out_file),
            EnvKey.GITHUB_STEP_SUMMARY: str(summary_file),
        }
    ):
        rc = helper.main(argv)
    captured = capsys.readouterr()
    return CliRunResult(
        returncode=rc,
        stdout=captured.out,
        stderr=captured.err,
        outputs=_parse_github_output(out_file.read_text(encoding="utf-8")),
        summary=summary_file.read_text(encoding="utf-8"),
    )


def test_failed_session_collection_with_empty_stdout_is_unavailable_not_zero(
    helper, tmp_path: Path, capsys
) -> None:
    report_dir = tmp_path / "extract" / "medium"
    fake = _write_fake_soldr(
        tmp_path,
        'echo "session-end requires --id or \\$ZCCACHE_SESSION_ID to be set" >&2\nexit 1\n',
    )
    run = _run_cli(
        helper,
        tmp_path,
        [
            "capture-session",
            "--report-dir",
            str(report_dir),
            "--build-outcome",
            "success",
            "--soldr-bin",
            str(fake),
        ],
        capsys,
    )

    assert run.returncode == 0, "telemetry warning must not strengthen build verdict"
    assert run.outputs["status"] == "unavailable"
    assert run.outputs["hits"] == "unavailable"
    assert run.outputs["misses"] == "unavailable"
    assert run.outputs["hit_rate"] == "unavailable"
    assert "::warning::" in run.stdout
    assert "ZCCACHE_SESSION_ID" in run.stdout + run.stderr
    assert "not" in run.outputs["diagnostic"].lower()
    assert "regression" in run.outputs["diagnostic"].lower()

    saved = json.loads((report_dir / "session-end.json").read_text(encoding="utf-8"))
    assert saved["perf_cold_warm_diagnostic"] is True
    assert saved["status"] == "unavailable"
    assert saved["returncode"] == 1
    assert "ZCCACHE_SESSION_ID" in saved["stderr_excerpt"]


def test_valid_zero_percent_hit_rate_is_distinct_measured_zero(
    helper, tmp_path: Path, capsys
) -> None:
    report_dir = tmp_path / "extract" / "medium"
    payload = json.dumps(
        {
            "schema_version": 1,
            "command": "session-end",
            "session_id": "warm-1",
            "stats": {
                "status": "ok",
                "hits": 0,
                "misses": 12,
                "hit_rate": 0.0,
            },
            "already_ended": False,
            "cleared": False,
        }
    )
    fake = _write_fake_soldr(tmp_path, f"printf '%s\\n' '{payload}'\nexit 0\n")
    run = _run_cli(
        helper,
        tmp_path,
        [
            "capture-session",
            "--report-dir",
            str(report_dir),
            "--build-outcome",
            "success",
            "--soldr-bin",
            str(fake),
        ],
        capsys,
    )

    assert run.returncode == 0, "0% hit rate remains warning-only in perf-cold-warm"
    assert run.outputs["status"] == "measured_zero"
    assert run.outputs["hits"] == "0"
    assert run.outputs["misses"] == "12"
    assert run.outputs["hit_rate"] == "0.0"
    assert "::warning::" in run.stdout
    assert "measured 0.0%" in run.outputs["diagnostic"].lower()
    assert "0 hits / 12 misses" in run.outputs["diagnostic"]

    saved = json.loads((report_dir / "session-end.json").read_text(encoding="utf-8"))
    assert saved["stats"]["hits"] == 0
    assert saved["stats"]["misses"] == 12
    assert saved["stats"]["hit_rate"] == 0.0


@pytest.mark.parametrize(
    ("stdout_payload", "expected_reason"),
    [
        ("not-json{", "json"),
        ("{}", "stats"),
        ('{"stats": {"hits": "oops", "misses": 2, "hit_rate": 0.0}}', "hits"),
        ('{"stats": {"hits": 3, "misses": 1, "hit_rate": 0.0}}', "inconsistent"),
    ],
)
def test_malformed_session_output_is_distinct_from_measured_zero(
    helper, tmp_path: Path, capsys, stdout_payload: str, expected_reason: str
) -> None:
    report_dir = tmp_path / "extract" / "medium"
    fake = _write_fake_soldr(tmp_path, f"printf '%s\\n' '{stdout_payload}'\nexit 0\n")
    run = _run_cli(
        helper,
        tmp_path,
        [
            "capture-session",
            "--report-dir",
            str(report_dir),
            "--build-outcome",
            "success",
            "--soldr-bin",
            str(fake),
        ],
        capsys,
    )

    assert run.returncode == 0
    assert run.outputs["status"] == "malformed"
    assert run.outputs["hits"] == "malformed"
    assert run.outputs["misses"] == "malformed"
    assert run.outputs["hit_rate"] == "malformed"
    assert expected_reason in run.outputs["diagnostic"].lower()
    assert "::warning::" in run.stdout


def test_zero_exit_empty_stdout_and_null_stats_are_unavailable_not_zero(
    helper, tmp_path: Path, capsys
) -> None:
    empty_dir = tmp_path / "empty-out"
    fake_empty = _write_fake_soldr(tmp_path / "e1", "exit 0\n")
    empty_run = _run_cli(
        helper,
        tmp_path / "e1",
        [
            "capture-session",
            "--report-dir",
            str(empty_dir),
            "--build-outcome",
            "success",
            "--soldr-bin",
            str(fake_empty),
        ],
        capsys,
    )
    assert empty_run.returncode == 0
    assert empty_run.outputs["status"] == "unavailable"
    assert empty_run.outputs["hit_rate"] == "unavailable"

    null_dir = tmp_path / "null-stats"
    null_payload = json.dumps(
        {
            "schema_version": 1,
            "command": "session-end",
            "session_id": "warm-ended",
            "stats": None,
            "already_ended": True,
            "cleared": False,
        }
    )
    fake_null = _write_fake_soldr(
        tmp_path / "e2", f"printf '%s\\n' '{null_payload}'\nexit 0\n"
    )
    null_run = _run_cli(
        helper,
        tmp_path / "e2",
        [
            "capture-session",
            "--report-dir",
            str(null_dir),
            "--build-outcome",
            "success",
            "--soldr-bin",
            str(fake_null),
        ],
        capsys,
    )
    assert null_run.returncode == 0
    assert null_run.outputs["status"] == "unavailable"
    assert null_run.outputs["hit_rate"] == "unavailable"
    assert "already_ended=true" in null_run.outputs["diagnostic"]


def test_valid_nonzero_hit_rate_reports_measured_without_warning(
    helper, tmp_path: Path, capsys
) -> None:
    report_dir = tmp_path / "extract" / "medium"
    payload = json.dumps(
        {
            "schema_version": 1,
            "command": "session-end",
            "session_id": "warm-2",
            "stats": {
                "status": "ok",
                "hits": 15,
                "misses": 1,
                "hit_rate": 0.9375,
            },
            "already_ended": False,
            "cleared": False,
        }
    )
    fake = _write_fake_soldr(tmp_path, f"printf '%s\\n' '{payload}'\nexit 0\n")
    run = _run_cli(
        helper,
        tmp_path,
        [
            "capture-session",
            "--report-dir",
            str(report_dir),
            "--build-outcome",
            "success",
            "--soldr-bin",
            str(fake),
        ],
        capsys,
    )

    assert run.returncode == 0
    assert run.outputs["status"] == "measured"
    assert run.outputs["hits"] == "15"
    assert run.outputs["misses"] == "1"
    assert run.outputs["hit_rate"] == "0.9375"
    assert "::warning::" not in run.stdout


def test_mixed_artifact_roots_with_one_matching_log_names_all_omissions(
    helper, tmp_path: Path, capsys
) -> None:
    report_dir = tmp_path / "runner-temp" / "warm-medium" / "medium"
    report_dir.mkdir(parents=True)
    workspace_dir = tmp_path / "workspace"
    workspace_dir.mkdir(parents=True)
    cache_root = tmp_path / "soldr-perf"
    logs_dir = cache_root / "cache" / "zccache" / "logs"
    logs_dir.mkdir(parents=True)

    # One matching zccache log makes a naive actions/upload-artifact look green.
    (logs_dir / "last-session.log").write_text("daemon log line\n", encoding="utf-8")
    # Producer wrote flush.json into the workspace instead of report_dir.
    (workspace_dir / "flush.json").write_text('{"flushed":true}\n', encoding="utf-8")

    run = _run_cli(
        helper,
        tmp_path,
        [
            "verify-reports",
            "--phase",
            "warm",
            "--report-dir",
            str(report_dir),
            "--cache-root",
            str(cache_root),
            "--workspace-dir",
            str(workspace_dir),
        ],
        capsys,
    )

    assert run.returncode == 0, "report verification must not override build verdict"
    assert run.outputs["completeness"] == "partial"
    assert run.outputs["present_count"] == "1"
    assert run.outputs["missing_count"] == "5"
    assert "session-end.json" in run.outputs["missing_files"]
    assert "flush.json" in run.outputs["missing_files"]
    assert "shutdown.json" in run.outputs["missing_files"]
    assert "::warning::" in run.stdout
    assert "session-end.json" in run.stdout
    assert "shutdown.json" in run.stdout
    assert "flush.json" in run.stdout
    assert "diverged" in run.stdout.lower()

    inventory = json.loads(
        (report_dir / "artifact-inventory.json").read_text(encoding="utf-8")
    )
    assert inventory["completeness"] == "partial"
    by_label = {item["label"]: item for item in inventory["checks"]}
    assert by_label["last-session.log"]["presence"] == "present"
    assert by_label["flush.json"]["presence"] == "missing_diverged"
    assert by_label["flush.json"]["diverged_path"] == str(
        (workspace_dir / "flush.json").resolve()
    )
    assert by_label["session-end.json"]["presence"] == "missing"
    assert by_label["shutdown.json"]["presence"] == "missing"


def test_complete_artifacts_report_complete_with_no_warnings(
    helper, tmp_path: Path, capsys
) -> None:
    report_dir = tmp_path / "extract" / "medium"
    report_dir.mkdir(parents=True)
    cache_root = tmp_path / "soldr-perf"
    logs_dir = cache_root / "cache" / "zccache" / "logs"
    logs_dir.mkdir(parents=True)

    for name in ("flush.json", "shutdown.json"):
        (report_dir / name).write_text('{"ok":true}\n', encoding="utf-8")
    for name in (
        "last-session.log",
        "last-session.jsonl",
        "last-session-stats.json",
    ):
        (logs_dir / name).write_text("ok\n", encoding="utf-8")

    run = _run_cli(
        helper,
        tmp_path,
        [
            "verify-reports",
            "--phase",
            "cold",
            "--report-dir",
            str(report_dir),
            "--cache-root",
            str(cache_root),
            "--workspace-dir",
            str(tmp_path / "workspace"),
        ],
        capsys,
    )

    assert run.returncode == 0
    assert run.outputs["completeness"] == "complete"
    assert run.outputs["missing_count"] == "0"
    assert "::warning::" not in run.stdout


def test_flush_shutdown_writes_into_report_dir_and_stays_independent_of_failed_build(
    helper, tmp_path: Path, capsys
) -> None:
    report_dir = tmp_path / "extract" / "medium"
    fake = _write_fake_soldr(
        tmp_path,
        'if [ "$2" = "flush" ]; then echo \'{"flushed":true}\'; exit 0; fi\n'
        'echo "daemon shutdown timed out" >&2\nexit 1\n',
    )

    # When build failed, flush-shutdown still writes both files and returns 0
    # so evidence collection does not override the primary build verdict.
    failed_build_run = _run_cli(
        helper,
        tmp_path,
        [
            "flush-shutdown",
            "--phase",
            "cold",
            "--report-dir",
            str(report_dir),
            "--build-outcome",
            "failure",
            "--soldr-bin",
            str(fake),
        ],
        capsys,
    )
    assert failed_build_run.returncode == 0
    assert (report_dir / "flush.json").is_file()
    assert (report_dir / "shutdown.json").is_file()
    shutdown_doc = json.loads(
        (report_dir / "shutdown.json").read_text(encoding="utf-8")
    )
    assert shutdown_doc["status"] == "failed"
    assert "daemon shutdown timed out" in shutdown_doc["stderr_excerpt"]

    # When build succeeded, shutdown failure still fails the cold cache-durability step.
    ok_build_run = _run_cli(
        helper,
        tmp_path,
        [
            "flush-shutdown",
            "--phase",
            "cold",
            "--report-dir",
            str(report_dir),
            "--build-outcome",
            "success",
            "--soldr-bin",
            str(fake),
        ],
        capsys,
    )
    assert ok_build_run.returncode == 1
    assert "::error::" in ok_build_run.stdout
    assert "daemon shutdown timed out" in ok_build_run.stdout + ok_build_run.stderr


def test_emit_summary_renders_unavailable_telemetry_and_omitted_artifacts(
    helper, tmp_path: Path, capsys
) -> None:
    report_dir = tmp_path / "extract" / "medium"
    report_dir.mkdir(parents=True)
    cache_root = tmp_path / "soldr-perf"
    (cache_root / "cache" / "zccache" / "logs").mkdir(parents=True)
    (cache_root / "cache" / "zccache" / "logs" / "last-session.log").write_text(
        "line\n", encoding="utf-8"
    )
    fake = _write_fake_soldr(tmp_path, 'echo "no session id" >&2\nexit 1\n')

    _run_cli(
        helper,
        tmp_path,
        [
            "capture-session",
            "--report-dir",
            str(report_dir),
            "--build-outcome",
            "failure",
            "--soldr-bin",
            str(fake),
        ],
        capsys,
    )
    _run_cli(
        helper,
        tmp_path,
        [
            "verify-reports",
            "--phase",
            "warm",
            "--report-dir",
            str(report_dir),
            "--cache-root",
            str(cache_root),
        ],
        capsys,
    )
    summary_run = _run_cli(
        helper,
        tmp_path,
        [
            "emit-summary",
            "--phase",
            "warm",
            "--fixture",
            "medium",
            "--build-outcome",
            "failure",
            "--elapsed-ms",
            "",
            "--cache-hit",
            "true",
            "--cache-prefix",
            "perf-cold-warm-zccache-medium",
            "--report-dir",
            str(report_dir),
        ],
        capsys,
    )

    assert summary_run.returncode == 0
    assert "unavailable" in summary_run.summary
    assert "flush.json" in summary_run.summary
    assert "shutdown.json" in summary_run.summary
    assert "last-session.log" in summary_run.summary
    assert "failure" in summary_run.summary


def test_perf_cold_warm_workflow_wiring_and_stdlib_contract() -> None:
    raw = WORKFLOW.read_text(encoding="utf-8")
    assert "2>/dev/null || echo '{}'" not in raw
    assert ".stats.hit_rate // 0" not in raw
    assert ".stats.hits // 0" not in raw
    assert ".stats.misses // 0" not in raw

    doc = yaml.safe_load(raw)
    for job_id, expected_reports in (
        ("cold-build", ("flush.json", "shutdown.json", "artifact-inventory.json")),
        (
            "warm-build",
            (
                "session-end.json",
                "flush.json",
                "shutdown.json",
                "artifact-inventory.json",
            ),
        ),
    ):
        steps = doc["jobs"][job_id]["steps"]
        by_name = {step["name"]: step for step in steps if "name" in step}
        flush_step = by_name["Flush + shutdown soldr cache"]
        assert "perf_cold_warm.py flush-shutdown" in flush_step["run"]
        assert '--report-dir "${{ steps.extract.outputs.dir }}"' in flush_step["run"]
        assert "always()" in str(flush_step.get("if", ""))

        verify_name = (
            "Verify cold reports" if job_id == "cold-build" else "Verify warm reports"
        )
        verify_step = by_name[verify_name]
        assert "perf_cold_warm.py verify-reports" in verify_step["run"]
        assert '--report-dir "${{ steps.extract.outputs.dir }}"' in verify_step["run"]
        assert '--cache-root "${{ env.SOLDR_CACHE_ROOT }}"' in verify_step["run"]
        assert "always()" in str(verify_step.get("if", ""))

        upload_name = (
            "Upload cold artifacts"
            if job_id == "cold-build"
            else "Upload warm artifacts"
        )
        upload_step = by_name[upload_name]
        assert upload_step["with"]["if-no-files-found"] == "warn"
        upload_paths = str(upload_step["with"]["path"])
        for filename in expected_reports:
            assert f"${{{{ steps.extract.outputs.dir }}}}/{filename}" in upload_paths

    warm_steps = {
        step["name"]: step
        for step in doc["jobs"]["warm-build"]["steps"]
        if "name" in step
    }
    stats_step = warm_steps["Capture session stats"]
    assert "perf_cold_warm.py capture-session" in stats_step["run"]
    assert '--report-dir "${{ steps.extract.outputs.dir }}"' in stats_step["run"]
    assert "always()" in str(stats_step.get("if", ""))

    # Verify perf_cold_warm.py is stdlib-only + repo-local soldr/_tools with floor.
    source = SCRIPT.read_text(encoding="utf-8")
    assert "STDLIB_PYTHON_FLOOR = (3, 10)" in source
    local_modules = {"soldr", "_tools"}
    imported: set[str] = set()
    for node in ast.walk(ast.parse(source)):
        if isinstance(node, ast.Import):
            imported.update(alias.name.split(".")[0] for alias in node.names)
        elif isinstance(node, ast.ImportFrom) and node.module:
            imported.add(node.module.split(".")[0])
    non_stdlib = {
        name
        for name in imported
        if name not in local_modules
        and name != "__future__"
        and name not in sys.stdlib_module_names
    }
    assert not non_stdlib, non_stdlib
