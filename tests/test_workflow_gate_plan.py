"""Unit tests for `.github/scripts/workflow_gate_plan.py` (soldr#5418)."""

from __future__ import annotations

import ast
import hashlib
import json
import sys
from collections.abc import Mapping
from pathlib import Path
from typing import Any

import pytest
from conftest import load_script_module

REPO_ROOT = Path(__file__).resolve().parents[1]
SCRIPT = REPO_ROOT / ".github" / "scripts" / "workflow_gate_plan.py"
PLAN: Any = load_script_module(SCRIPT, "workflow_gate_plan")


def _assert_entries(entries: tuple[Any, ...], expected: Mapping[str, str]) -> None:
    assert {e.key: e.value for e in entries} == dict(expected)


@pytest.mark.parametrize(
    ("event", "ref", "default_branch", "expected"),
    [
        ("schedule", "refs/heads/anything", "main", "true"),
        ("push", "refs/heads/main", "main", "true"),
        ("workflow_dispatch", "refs/heads/main", "main", "true"),
        ("push", "refs/heads/feat", "main", "false"),
        ("workflow_dispatch", "refs/heads/feat", "main", "false"),
        ("pull_request", "refs/heads/main", "main", "false"),
    ],
)
def test_benchmark_pages_decision(
    event: str, ref: str, default_branch: str, expected: str
) -> None:
    _assert_entries(
        PLAN.decide_benchmark_pages(
            event=PLAN.parse_event_kind(event),
            ref=ref,
            default_branch=default_branch,
        ),
        {"should_deploy_pages": expected},
    )


@pytest.mark.parametrize(
    ("event", "label", "expected"),
    [
        ("schedule", "", "true"),
        ("workflow_dispatch", "", "true"),
        ("pull_request", "macos-replay", "true"),
        ("pull_request", "ci-test", "false"),
        ("pull_request", "ci-full", "false"),
        ("pull_request", "", "false"),
    ],
)
def test_macos_recovery_replay_decision(event: str, label: str, expected: str) -> None:
    _assert_entries(
        PLAN.decide_macos_recovery_replay(
            event=PLAN.parse_event_kind(event),
            label_name=label,
        ),
        {"should_run": expected},
    )


@pytest.mark.parametrize(
    ("raw_mode", "fixture", "expected_slug", "expected_cold", "expected_sqlite"),
    [
        ("warm-only", "medium", "warm-only", False, False),
        ("purge-and-cold", "sqlite-link", "purge-and-cold", True, True),
        ("Warm build only", "medium", "warm-only", False, False),
        (
            "Purge cache and run cold build before warm build",
            "sqlite-link",
            "purge-and-cold",
            True,
            True,
        ),
    ],
)
def test_perf_cold_warm_plan(
    raw_mode: str,
    fixture: str,
    expected_slug: str,
    expected_cold: bool,
    expected_sqlite: bool,
) -> None:
    entries = PLAN.decide_perf_cold_warm(
        run_mode=PLAN.parse_perf_run_mode(raw_mode),
        fixture=PLAN.parse_perf_fixture(fixture),
    )
    assert len(entries) == 1
    assert entries[0].key == "plan"
    payload = json.loads(entries[0].value)
    assert payload == {
        "run_mode_slug": expected_slug,
        "run_cold": expected_cold,
        "install_sqlite_deps": expected_sqlite,
    }


@pytest.mark.parametrize(
    ("build_res", "cold_res", "run_cold", "cancelled", "expected"),
    [
        ("success", "skipped", False, False, "true"),
        ("success", "success", True, False, "true"),
        ("success", "failure", True, False, "false"),
        ("success", "skipped", True, False, "false"),
        ("failure", "skipped", False, False, "false"),
        ("success", "cancelled", False, False, "false"),
        ("success", "skipped", False, True, "false"),
    ],
)
def test_perf_cold_warm_gate(
    build_res: str,
    cold_res: str,
    run_cold: bool,
    cancelled: bool,
    expected: str,
) -> None:
    needs = PLAN.parse_needs_json(
        json.dumps(
            {
                "plan": {"result": "success"},
                "build-soldr": {"result": build_res},
                "cold-build": {"result": cold_res},
            }
        )
    )
    _assert_entries(
        PLAN.decide_perf_cold_warm_gate(
            needs=needs, run_cold=run_cold, cancelled=cancelled
        ),
        {"allow_warm_build": expected},
    )


@pytest.mark.parametrize(
    (
        "target",
        "runs_on",
        "pool_runs_on",
        "use_forge_pool",
        "target_execution",
        "run_pep517_smoke",
        "extended_replay",
        "expected_timeout",
        "expected_runs_on",
        "expected_objcopy",
    ),
    [
        (
            "x86_64-apple-darwin",
            "ubuntu-24.04",
            '["self-hosted","forge-pool"]',
            True,
            "x86_64-recovery",
            False,
            False,
            "90",
            '"ubuntu-24.04"',
            "false",
        ),
        (
            "x86_64-pc-windows-msvc",
            "windows-2025",
            "",
            False,
            "native",
            True,
            True,
            "65",
            '"windows-2025"',
            "false",
        ),
        (
            "aarch64-apple-darwin",
            "macos-15",
            "",
            False,
            "native",
            False,
            True,
            "55",
            '"macos-15"',
            "true",
        ),
        (
            "x86_64-unknown-linux-musl",
            "ubuntu-24.04",
            '["self-hosted","forge-pool"]',
            True,
            "native",
            False,
            False,
            "30",
            '["self-hosted","forge-pool"]',
            "false",
        ),
    ],
)
def test_target_run_plan(
    target: str,
    runs_on: str,
    pool_runs_on: str,
    use_forge_pool: bool,
    target_execution: str,
    run_pep517_smoke: bool,
    extended_replay: bool,
    expected_timeout: str,
    expected_runs_on: str,
    expected_objcopy: str,
) -> None:
    entries = PLAN.decide_target_run(
        PLAN.TargetRunPlanInput(
            target=target,
            runs_on=runs_on,
            pool_runs_on=pool_runs_on,
            use_forge_pool=use_forge_pool,
            target_execution=PLAN.parse_target_execution(target_execution),
            run_pep517_smoke=run_pep517_smoke,
            extended_replay=extended_replay,
        )
    )
    out = {e.key: e.value for e in entries}
    assert out["timeout_minutes"] == expected_timeout
    assert out["runs_on"] == expected_runs_on
    assert out["provision_arm_objcopy"] == expected_objcopy
    assert out["require_wasm_materialization"] == "0"


def test_cli_subcommands_write_github_output(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    out = tmp_path / "out.txt"
    event = tmp_path / "event.json"
    event.write_text(json.dumps({"label": {"name": "macos-replay"}}), encoding="utf-8")
    assert (
        PLAN.main(
            [
                "macos-recovery-replay",
                "--event-name",
                "pull_request",
                "--event-path",
                str(event),
                "--github-output",
                str(out),
            ]
        )
        == 0
    )
    assert out.read_text(encoding="utf-8").strip() == "should_run=true"

    gate_out = tmp_path / "gate.out"
    monkeypatch.setenv(
        "NEEDS_JSON",
        json.dumps(
            {
                "plan": {"result": "success"},
                "build-soldr": {"result": "success"},
                "cold-build": {"result": "success"},
            }
        ),
    )
    assert (
        PLAN.main(
            [
                "perf-cold-warm-gate",
                "--run-cold",
                "true",
                "--github-output",
                str(gate_out),
            ]
        )
        == 0
    )
    assert gate_out.read_text(encoding="utf-8").strip() == "allow_warm_build=true"


def test_workflow_gate_plan_is_stdlib_only() -> None:
    tree = ast.parse(SCRIPT.read_text(encoding="utf-8"))
    imported: set[str] = set()
    for node in ast.walk(tree):
        if isinstance(node, ast.Import):
            imported.update(alias.name.split(".")[0] for alias in node.names)
        elif isinstance(node, ast.ImportFrom) and node.module:
            imported.add(node.module.split(".")[0])
    non_stdlib = {
        name
        for name in imported
        if name not in {"__future__", "soldr"} and name not in sys.stdlib_module_names
    }
    assert not non_stdlib, non_stdlib


@pytest.mark.parametrize("plan_state", ["failure", "skipped", "cancelled", None])
def test_perf_cold_warm_gate_fails_closed_when_plan_not_success(
    plan_state: str | None,
) -> None:
    """RED -> GREEN (#5564): warm-gate must fail closed unless plan succeeded."""
    raw_needs = (
        json.dumps(
            {
                "plan": {"result": plan_state, "outputs": {}},
                "build-soldr": {"result": "success"},
                "cold-build": {"result": "skipped"},
            }
        )
        if plan_state is not None
        else json.dumps(
            {
                "build-soldr": {"result": "success"},
                "cold-build": {"result": "skipped"},
            }
        )
    )
    needs = PLAN.parse_needs_json(raw_needs)
    _assert_entries(
        PLAN.decide_perf_cold_warm_gate(needs=needs, run_cold=False),
        {"allow_warm_build": "false"},
    )


@pytest.mark.parametrize("raw_run_cold", ["", "invalid", "yes", "0", "1"])
def test_perf_cold_warm_gate_cli_rejects_empty_or_invalid_run_cold(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    raw_run_cold: str,
) -> None:
    """RED -> GREEN (#5564): --run-cold must be strictly 'true' or 'false'; else fail closed."""
    gate_out = tmp_path / "gate.out"
    monkeypatch.setenv(
        "NEEDS_JSON",
        json.dumps(
            {
                "plan": {"result": "success"},
                "build-soldr": {"result": "success"},
                "cold-build": {"result": "skipped"},
            }
        ),
    )
    assert (
        PLAN.main(
            [
                "perf-cold-warm-gate",
                "--run-cold",
                raw_run_cold,
                "--github-output",
                str(gate_out),
            ]
        )
        == 0
    )
    assert gate_out.read_text(encoding="utf-8").strip() == "allow_warm_build=false"


def test_perf_cold_warm_gate_cli_plan_failure_with_empty_run_cold_fails_closed(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """RED -> GREEN (#5564): reproduction where plan failed and --run-cold is empty."""
    gate_out = tmp_path / "gate_plan_fail.out"
    monkeypatch.setenv(
        "NEEDS_JSON",
        json.dumps(
            {
                "plan": {"result": "failure", "outputs": {}},
                "build-soldr": {"result": "success"},
                "cold-build": {"result": "skipped"},
            }
        ),
    )
    assert (
        PLAN.main(
            [
                "perf-cold-warm-gate",
                "--run-cold",
                "",
                "--github-output",
                str(gate_out),
            ]
        )
        == 0
    )
    assert gate_out.read_text(encoding="utf-8").strip() == "allow_warm_build=false"


@pytest.mark.parametrize(
    ("target", "runner", "wasm", "expected"),
    [
        (
            "x86_64-pc-windows-msvc",
            "windows-2025",
            True,
            "x86_64-pc-windows-msvc-wasm32-wasip1-threads",
        ),
        (
            "x86_64-pc-windows-gnu",
            "windows-2025",
            True,
            "x86_64-pc-windows-gnu-wasm32-wasip1-threads",
        ),
        (
            "aarch64-apple-darwin",
            "macos-15",
            False,
            "aarch64-apple-darwin-llvm-tools-preview",
        ),
        ("aarch64-apple-darwin", "macos-15", True, ""),
        ("x86_64-pc-windows-msvc", "windows-2025", False, ""),
        ("aarch64-pc-windows-msvc", "windows-11-arm", True, ""),
        ("x86_64-pc-windows-gnu", "self-hosted", True, ""),
        ("x86_64-unknown-linux-gnu", "ubuntu-24.04", True, ""),
    ],
)
def test_only_budgeted_native_downloads(
    target: str, runner: str, wasm: bool, expected: str
) -> None:
    from dataclasses import replace

    inp = PLAN.TargetRunPlanInput(
        target=target,
        runs_on=runner,
        pool_runs_on="dell",
        use_forge_pool=False,
        target_execution=PLAN.TargetExecution.NATIVE,
        run_pep517_smoke=False,
        extended_replay=False,
        require_wasm=wasm,
        event=PLAN.EventKind.SCHEDULE,
        ref="refs/heads/main",
        source_ref="a" * 40,
        sha="a" * 40,
    )

    def output(key: str, **changes: Any) -> str:
        entries = PLAN.decide_target_run(replace(inp, **changes))
        return next(entry.value for entry in entries if entry.key == key)

    assert output("archive_variant") == expected
    assert output("write_archives") == ("true" if expected else "false")
    assert output("write_archives", event=PLAN.EventKind.WORKFLOW_DISPATCH) == (
        "true" if expected else "false"
    )
    assert output("archive_variant", use_forge_pool=True) == ""
    for execution in (
        PLAN.TargetExecution.X86_64_RECOVERY,
        PLAN.TargetExecution.X86_64_ROSETTA,
    ):
        assert output("archive_variant", target_execution=execution) == ""
    assert output("write_archives", event=PLAN.EventKind.PULL_REQUEST) == "false"
    assert output("write_archives", ref="refs/heads/topic") == "false"
    assert output("write_archives", source_ref="b" * 40) == "false"


def test_archive_pin_covers_component_changes(tmp_path: Path) -> None:
    pin = tmp_path / "rust-toolchain.toml"
    pin.write_text('channel = "1.100.1"', encoding="utf-8")
    old = PLAN._archive_pin(pin)
    pin.write_text('channel = "1.100.1"\ncomponents = ["clippy"]', encoding="utf-8")
    new = PLAN._archive_pin(pin)
    assert old != new
    assert new == hashlib.sha256(pin.read_bytes()).hexdigest()
