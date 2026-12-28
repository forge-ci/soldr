"""Unit tests for `.github/scripts/check_compile_cache_budget.py` (soldr#5476).

Pure dataclass tests for `evaluate_compile_cache_budget` (zero env-var testing
in decision tests) plus separate eager-parser tests for JSON & log extraction.
"""

# pyright: strict

from __future__ import annotations

import importlib.util
import json
import sys
from pathlib import Path
from types import ModuleType

REPO_ROOT = Path(__file__).resolve().parents[1]
SCRIPT_PATH = REPO_ROOT / ".github" / "scripts" / "check_compile_cache_budget.py"


def _load_budget_module() -> ModuleType:
    spec = importlib.util.spec_from_file_location(
        "check_compile_cache_budget", SCRIPT_PATH
    )
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


_MOD = _load_budget_module()
BudgetMode = _MOD.BudgetMode
BudgetReason = _MOD.BudgetReason
BudgetStatus = _MOD.BudgetStatus
CompileBudgetPolicy = _MOD.CompileBudgetPolicy
CompileCacheSnapshot = _MOD.CompileCacheSnapshot
evaluate_compile_cache_budget = _MOD.evaluate_compile_cache_budget
format_verdict_console = _MOD.format_verdict_console
format_verdict_markdown = _MOD.format_verdict_markdown
parse_cli_args = _MOD.parse_cli_args
parse_compile_cache_snapshot = _MOD.parse_compile_cache_snapshot

BOOTSTRAP_PLUGIN_SHA = (
    "34a56b01c0b3f9eebc44b4a747273a6c00facf49a02cee8d7fd70f2247ab2828"
)
SOURCE_PLUGIN_SHA = "845ee72357717ac4d254c084e05ba32beffe93e4185012b01697194d9188ae1c"


def test_job_160834942598_catastrophic_regression_fails_in_enforce_mode() -> None:
    """Reproduces job 160834942598's exact 10.1% / 515s / 17,195 context_not_found / plugin drift."""
    snapshot = CompileCacheSnapshot(
        build_soldr_wall_seconds=86.5,
        nextest_compile_wall_seconds=428.5,
        third_party_hits=324,
        third_party_misses=2889,
        context_not_found_count=17195,
        bootstrap_plugin_sha256=BOOTSTRAP_PLUGIN_SHA,
        source_plugin_sha256=SOURCE_PLUGIN_SHA,
        duplicate_identities_count=12,
        mode=BudgetMode.ENFORCE,
    )
    verdict = evaluate_compile_cache_budget(snapshot, CompileBudgetPolicy())

    assert verdict.status is BudgetStatus.FAIL
    assert verdict.exit_code == 1
    assert snapshot.third_party_hit_rate_pct is not None
    assert round(snapshot.third_party_hit_rate_pct, 1) == 10.1
    assert snapshot.total_compile_wall_seconds == 515.0
    assert verdict.reasons == (
        BudgetReason.LOW_HIT_RATE,
        BudgetReason.COMPILE_WALL_EXCEEDED,
        BudgetReason.PLUGIN_SHA_DRIFT,
        BudgetReason.CONTEXT_NOT_FOUND_SPIKE,
    )

    console = "\n".join(format_verdict_console(verdict))
    assert "::error title=Compile Cache Budget::" in console
    assert "10.1%" in console
    assert "515.0s" in console
    assert "17,195" in console
    assert "DRIFT" in console

    md = format_verdict_markdown(verdict)
    assert "FAIL" in md
    assert "low_hit_rate" in md
    assert "compile_wall_exceeded" in md
    assert "plugin_sha_drift" in md
    assert "context_not_found_spike" in md


def test_job_160834942598_regression_warns_non_fatally_in_report_only_mode() -> None:
    """In report-only mode (default until #5472-#5475 land), breaches emit WARN with exit 0."""
    snapshot = CompileCacheSnapshot(
        build_soldr_wall_seconds=86.5,
        nextest_compile_wall_seconds=428.5,
        third_party_hits=324,
        third_party_misses=2889,
        context_not_found_count=17195,
        bootstrap_plugin_sha256=BOOTSTRAP_PLUGIN_SHA,
        source_plugin_sha256=SOURCE_PLUGIN_SHA,
        mode=BudgetMode.REPORT_ONLY,
    )
    verdict = evaluate_compile_cache_budget(snapshot, CompileBudgetPolicy())

    assert verdict.status is BudgetStatus.WARN
    assert verdict.exit_code == 0
    assert BudgetReason.LOW_HIT_RATE in verdict.reasons
    assert BudgetReason.COMPILE_WALL_EXCEEDED in verdict.reasons
    assert BudgetReason.PLUGIN_SHA_DRIFT in verdict.reasons
    assert BudgetReason.CONTEXT_NOT_FOUND_SPIKE in verdict.reasons
    console = "\n".join(format_verdict_console(verdict))
    assert "::warning title=Compile Cache Budget::" in console


def test_warm_under_60s_and_98_pct_hit_rate_passes_in_enforce_mode() -> None:
    """Healthy warm Linux x64 snapshot (<60s wall, 98% hit rate, aligned plugin) passes."""
    snapshot = CompileCacheSnapshot(
        build_soldr_wall_seconds=16.0,
        nextest_compile_wall_seconds=26.5,
        third_party_hits=784,
        third_party_misses=16,
        context_not_found_count=12,
        bootstrap_plugin_sha256=BOOTSTRAP_PLUGIN_SHA,
        source_plugin_sha256=BOOTSTRAP_PLUGIN_SHA,
        mode=BudgetMode.ENFORCE,
    )
    verdict = evaluate_compile_cache_budget(snapshot, CompileBudgetPolicy())

    assert verdict.status is BudgetStatus.PASS
    assert verdict.exit_code == 0
    assert verdict.reasons == (BudgetReason.OK,)
    assert verdict.findings == ()
    assert snapshot.third_party_hit_rate_pct == 98.0
    assert snapshot.total_compile_wall_seconds == 42.5


def test_individual_violation_reasons_trigger_independently() -> None:
    """Each violation enum fires cleanly in isolation without false positives."""
    policy = CompileBudgetPolicy()

    only_hit_rate = evaluate_compile_cache_budget(
        CompileCacheSnapshot(
            build_soldr_wall_seconds=15.0,
            nextest_compile_wall_seconds=20.0,
            third_party_hits=90,
            third_party_misses=10,
            context_not_found_count=10,
            bootstrap_plugin_sha256=BOOTSTRAP_PLUGIN_SHA,
            source_plugin_sha256=BOOTSTRAP_PLUGIN_SHA,
            mode=BudgetMode.ENFORCE,
        ),
        policy,
    )
    assert only_hit_rate.reasons == (BudgetReason.LOW_HIT_RATE,)

    only_wall = evaluate_compile_cache_budget(
        CompileCacheSnapshot(
            build_soldr_wall_seconds=35.0,
            nextest_compile_wall_seconds=30.0,
            third_party_hits=980,
            third_party_misses=20,
            context_not_found_count=5,
            bootstrap_plugin_sha256=BOOTSTRAP_PLUGIN_SHA,
            source_plugin_sha256=BOOTSTRAP_PLUGIN_SHA,
            mode=BudgetMode.ENFORCE,
        ),
        policy,
    )
    assert only_wall.reasons == (BudgetReason.COMPILE_WALL_EXCEEDED,)

    only_plugin_drift = evaluate_compile_cache_budget(
        CompileCacheSnapshot(
            build_soldr_wall_seconds=15.0,
            nextest_compile_wall_seconds=20.0,
            third_party_hits=980,
            third_party_misses=20,
            context_not_found_count=5,
            bootstrap_plugin_sha256=BOOTSTRAP_PLUGIN_SHA,
            source_plugin_sha256=SOURCE_PLUGIN_SHA,
            mode=BudgetMode.ENFORCE,
        ),
        policy,
    )
    assert only_plugin_drift.reasons == (BudgetReason.PLUGIN_SHA_DRIFT,)

    only_context_spike = evaluate_compile_cache_budget(
        CompileCacheSnapshot(
            build_soldr_wall_seconds=15.0,
            nextest_compile_wall_seconds=20.0,
            third_party_hits=980,
            third_party_misses=20,
            context_not_found_count=51,
            bootstrap_plugin_sha256=BOOTSTRAP_PLUGIN_SHA,
            source_plugin_sha256=BOOTSTRAP_PLUGIN_SHA,
            mode=BudgetMode.ENFORCE,
        ),
        policy,
    )
    assert only_context_spike.reasons == (BudgetReason.CONTEXT_NOT_FOUND_SPIKE,)


def test_eager_parser_builds_snapshot_from_journal_json_and_logs(
    tmp_path: Path,
) -> None:
    """Eagerly parse analyze_compile_journal JSON + build/ci-test logs into CompileCacheSnapshot."""
    summary_json = tmp_path / "compile-journal-analysis.json"
    summary_json.write_text(
        json.dumps(
            {
                "third_party": {"hits": 324, "misses": 2900},
                "cost": {"third_party_miss_records": 2889},
                "miss_reasons": {"context_not_found": 17195},
            }
        ),
        encoding="utf-8",
    )
    build_log = tmp_path / "driver-build.log"
    build_log.write_text(
        (
            "soldr: info: codegen backend=forge (auto, x86_64-unknown-linux-gnu, "
            f"rustc deadbeef, plugin sha256={BOOTSTRAP_PLUGIN_SHA})\n"
            "driver_build_wall_seconds=86.5\n"
        ),
        encoding="utf-8",
    )
    ci_test_log = tmp_path / "ci-test.log"
    ci_test_log.write_text(
        (
            "soldr: info: codegen backend=forge (auto, x86_64-unknown-linux-gnu, "
            f"rustc deadbeef, plugin sha256={SOURCE_PLUGIN_SHA})\n"
            "soldr ci-test: stage `nextest-compile` completed in 321200 ms\n"
            "warning: soldr ci-test: duplicate compiler identity abc executed 2 times\n"
        ),
        encoding="utf-8",
    )

    cli = parse_cli_args(
        [
            "--summary-json",
            str(summary_json),
            "--build-log",
            str(build_log),
            "--ci-test-log",
            str(ci_test_log),
            "--enforce",
        ]
    )
    parsed = parse_compile_cache_snapshot(cli)
    assert parsed.notes == ()
    snapshot = parsed.snapshot
    assert snapshot.mode is BudgetMode.ENFORCE
    assert snapshot.build_soldr_wall_seconds == 86.5
    assert snapshot.nextest_compile_wall_seconds == 321.2
    assert snapshot.third_party_hits == 324
    assert snapshot.third_party_misses == 2889
    assert snapshot.context_not_found_count == 17195
    assert snapshot.bootstrap_plugin_sha256 == BOOTSTRAP_PLUGIN_SHA
    assert snapshot.source_plugin_sha256 == SOURCE_PLUGIN_SHA
    assert snapshot.duplicate_identities_count == 1

    verdict = evaluate_compile_cache_budget(snapshot, cli.policy)
    assert verdict.status is BudgetStatus.FAIL
    assert verdict.exit_code == 1


def test_missing_bootstrap_sha_is_never_masked_by_ci_test_log_shas(
    tmp_path: Path,
) -> None:
    """soldr#5671 (ZC-03): multiple Forge lines in ci-test.log must never populate bootstrap_sha."""
    build_log = tmp_path / "driver-build.log"
    build_log.write_text(
        (
            "soldr: info: codegen backend=llvm (explicit selection)\n"
            "driver_build_wall_seconds=45.0\n"
        ),
        encoding="utf-8",
    )
    ci_test_log = tmp_path / "ci-test.log"
    ci_test_log.write_text(
        (
            "soldr: info: codegen backend=forge (auto, x86_64-unknown-linux-gnu, "
            f"rustc deadbeef, plugin sha256={SOURCE_PLUGIN_SHA})\n"
            "soldr: info: codegen backend=forge (auto, x86_64-unknown-linux-gnu, "
            f"rustc deadbeef, plugin sha256={SOURCE_PLUGIN_SHA})\n"
            "soldr ci-test: stage `nextest-compile` completed in 20000 ms\n"
        ),
        encoding="utf-8",
    )

    cli = parse_cli_args(
        [
            "--build-log",
            str(build_log),
            "--ci-test-log",
            str(ci_test_log),
        ]
    )
    snapshot = parse_compile_cache_snapshot(cli).snapshot
    assert snapshot.bootstrap_plugin_sha256 is None
    assert snapshot.source_plugin_sha256 == SOURCE_PLUGIN_SHA

    verdict = evaluate_compile_cache_budget(snapshot, cli.policy)
    console = "\n".join(format_verdict_console(verdict))
    markdown = format_verdict_markdown(verdict)
    assert "aligned" not in console.lower()
    assert "single-stage" in console
    assert "single-stage" in markdown


def test_alignment_json_supplies_bootstrap_sha_without_masking_llvm(
    tmp_path: Path,
) -> None:
    """soldr#5671 (ZC-03): --alignment-json surfaces bootstrap Forge SHA and keeps LLVM as None."""
    ci_test_log = tmp_path / "ci-test.log"
    ci_test_log.write_text(
        (
            "soldr: info: codegen backend=forge (auto, x86_64-unknown-linux-gnu, "
            f"rustc deadbeef, plugin sha256={SOURCE_PLUGIN_SHA})\n"
        ),
        encoding="utf-8",
    )

    drift_alignment = tmp_path / "alignment-forge.json"
    drift_alignment.write_text(
        json.dumps(
            {
                "status": "drift_plugin_sha256",
                "bootstrap": {
                    "backend": "forge",
                    "plugin_sha256": BOOTSTRAP_PLUGIN_SHA,
                },
            }
        ),
        encoding="utf-8",
    )
    cli_drift = parse_cli_args(
        [
            "--ci-test-log",
            str(ci_test_log),
            "--alignment-json",
            str(drift_alignment),
            "--enforce",
        ]
    )
    snap_drift = parse_compile_cache_snapshot(cli_drift).snapshot
    assert snap_drift.bootstrap_plugin_sha256 == BOOTSTRAP_PLUGIN_SHA
    assert snap_drift.source_plugin_sha256 == SOURCE_PLUGIN_SHA
    verdict_drift = evaluate_compile_cache_budget(snap_drift, cli_drift.policy)
    assert verdict_drift.status is BudgetStatus.FAIL
    assert BudgetReason.PLUGIN_SHA_DRIFT in verdict_drift.reasons

    llvm_alignment = tmp_path / "alignment-llvm.json"
    llvm_alignment.write_text(
        json.dumps(
            {
                "status": "drift_backend",
                "bootstrap": {"backend": "llvm", "plugin_sha256": None},
            }
        ),
        encoding="utf-8",
    )
    cli_llvm = parse_cli_args(
        [
            "--ci-test-log",
            str(ci_test_log),
            "--alignment-json",
            str(llvm_alignment),
        ]
    )
    snap_llvm = parse_compile_cache_snapshot(cli_llvm).snapshot
    assert snap_llvm.bootstrap_plugin_sha256 is None
    assert snap_llvm.source_plugin_sha256 == SOURCE_PLUGIN_SHA
