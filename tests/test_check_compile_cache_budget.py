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
CacheExemptionReason = _MOD.CacheExemptionReason
CacheWarmthState = _MOD.CacheWarmthState
CompileBudgetPolicy = _MOD.CompileBudgetPolicy
CompileCacheSnapshot = _MOD.CompileCacheSnapshot
derive_cache_warmth = _MOD.derive_cache_warmth
evaluate_compile_cache_budget = _MOD.evaluate_compile_cache_budget
format_verdict_console = _MOD.format_verdict_console
format_verdict_json = _MOD.format_verdict_json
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


def test_warm_under_60s_and_99_pct_hit_rate_passes_in_enforce_mode() -> None:
    """soldr#5748: >= 99.0% (990/10) passes in ENFORCE mode while 98.9% (989/11) fails."""
    passing = CompileCacheSnapshot(
        build_soldr_wall_seconds=16.0,
        nextest_compile_wall_seconds=26.5,
        third_party_hits=990,
        third_party_misses=10,
        context_not_found_count=12,
        bootstrap_plugin_sha256=BOOTSTRAP_PLUGIN_SHA,
        source_plugin_sha256=BOOTSTRAP_PLUGIN_SHA,
        mode=BudgetMode.ENFORCE,
        cache_warmth=CacheWarmthState.WARM_NODE_SLOT,
    )
    pass_verdict = evaluate_compile_cache_budget(passing, CompileBudgetPolicy())

    assert pass_verdict.status is BudgetStatus.PASS
    assert pass_verdict.exit_code == 0
    assert pass_verdict.reasons == (BudgetReason.OK,)
    assert pass_verdict.findings == ()
    assert passing.third_party_hit_rate_pct == 99.0
    assert passing.total_compile_wall_seconds == 42.5

    failing = CompileCacheSnapshot(
        build_soldr_wall_seconds=16.0,
        nextest_compile_wall_seconds=26.5,
        third_party_hits=989,
        third_party_misses=11,
        context_not_found_count=12,
        bootstrap_plugin_sha256=BOOTSTRAP_PLUGIN_SHA,
        source_plugin_sha256=BOOTSTRAP_PLUGIN_SHA,
        mode=BudgetMode.ENFORCE,
        cache_warmth=CacheWarmthState.WARM_NODE_SLOT,
    )
    fail_verdict = evaluate_compile_cache_budget(failing, CompileBudgetPolicy())
    assert fail_verdict.status is BudgetStatus.FAIL
    assert fail_verdict.exit_code == 1
    assert fail_verdict.reasons == (BudgetReason.LOW_HIT_RATE,)
    console = "\n".join(format_verdict_console(fail_verdict))
    assert "::error title=Compile Cache Budget::" in console
    assert "98.9%" in console


def test_individual_violation_reasons_trigger_independently() -> None:
    """Each violation enum fires cleanly in isolation without false positives."""
    policy = CompileBudgetPolicy()
    assert policy.min_third_party_hit_rate_pct == 99.0
    assert policy.max_context_not_found == 25
    assert policy.max_infra_errors == 0

    only_hit_rate = evaluate_compile_cache_budget(
        CompileCacheSnapshot(
            build_soldr_wall_seconds=15.0,
            nextest_compile_wall_seconds=20.0,
            third_party_hits=989,
            third_party_misses=11,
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
            third_party_hits=990,
            third_party_misses=10,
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
            third_party_hits=990,
            third_party_misses=10,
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
            third_party_hits=990,
            third_party_misses=10,
            context_not_found_count=26,
            bootstrap_plugin_sha256=BOOTSTRAP_PLUGIN_SHA,
            source_plugin_sha256=BOOTSTRAP_PLUGIN_SHA,
            mode=BudgetMode.ENFORCE,
        ),
        policy,
    )
    assert only_context_spike.reasons == (BudgetReason.CONTEXT_NOT_FOUND_SPIKE,)

    only_infra_error = evaluate_compile_cache_budget(
        CompileCacheSnapshot(
            build_soldr_wall_seconds=15.0,
            nextest_compile_wall_seconds=20.0,
            third_party_hits=995,
            third_party_misses=5,
            context_not_found_count=5,
            bootstrap_plugin_sha256=BOOTSTRAP_PLUGIN_SHA,
            source_plugin_sha256=BOOTSTRAP_PLUGIN_SHA,
            mode=BudgetMode.ENFORCE,
            infra_errors=1,
            compiler_probe_errors=27,
        ),
        policy,
    )
    assert only_infra_error.status is BudgetStatus.FAIL
    assert only_infra_error.exit_code == 1
    assert only_infra_error.reasons == (BudgetReason.ZCCACHE_INFRA_ERROR,)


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


def test_nextest_compile_parser_ignores_indented_stage3_mock_lines(
    tmp_path: Path,
) -> None:
    """soldr#5748: indented Stage 3 mock line never clobbers or fakes Stage 2 timing."""
    ci_test_log = tmp_path / "ci-test.log"
    ci_test_log.write_text(
        (
            "soldr ci-test: stage `nextest-compile` completed in 164541 ms\n"
            "    10.90 soldr ci-test: stage `nextest-compile` completed in 6 ms\n"
        ),
        encoding="utf-8",
    )
    cli = parse_cli_args(["--ci-test-log", str(ci_test_log)])
    snap = parse_compile_cache_snapshot(cli).snapshot
    assert snap.nextest_compile_wall_seconds == 164.541

    # Indented mock line alone must NOT masquerade as Stage 2 timing.
    mock_only_log = tmp_path / "mock-only.log"
    mock_only_log.write_text(
        "    10.90 soldr ci-test: stage `nextest-compile` completed in 6 ms\n",
        encoding="utf-8",
    )
    cli_mock = parse_cli_args(["--ci-test-log", str(mock_only_log)])
    snap_mock = parse_compile_cache_snapshot(cli_mock).snapshot
    assert snap_mock.nextest_compile_wall_seconds is None

    # Isolated --compile-stage-log takes precedence over combined --ci-test-log.
    stage_log = tmp_path / "ci-test-compile.log"
    stage_log.write_text(
        "soldr ci-test: stage `nextest-compile` completed in 42500 ms\n",
        encoding="utf-8",
    )
    cli_stage = parse_cli_args(
        [
            "--compile-stage-log",
            str(stage_log),
            "--ci-test-log",
            str(ci_test_log),
        ]
    )
    snap_stage = parse_compile_cache_snapshot(cli_stage).snapshot
    assert snap_stage.nextest_compile_wall_seconds == 42.5


def test_infra_errors_vs_compiler_probe_errors_and_warmth_exemptions(
    tmp_path: Path,
) -> None:
    """soldr#5748: benign probes pass; infra_errors always fail; cold/diff exemptions warn explicitly."""
    policy = CompileBudgetPolicy()

    # 27 benign autocfg compiler probe errors (exit_code > 0) with 0 infra errors PASS.
    probes_ok = evaluate_compile_cache_budget(
        CompileCacheSnapshot(
            build_soldr_wall_seconds=15.0,
            nextest_compile_wall_seconds=20.0,
            third_party_hits=990,
            third_party_misses=10,
            context_not_found_count=0,
            bootstrap_plugin_sha256=BOOTSTRAP_PLUGIN_SHA,
            source_plugin_sha256=BOOTSTRAP_PLUGIN_SHA,
            mode=BudgetMode.ENFORCE,
            infra_errors=0,
            compiler_probe_errors=27,
            cache_warmth=CacheWarmthState.WARM_NODE_SLOT,
        ),
        policy,
    )
    assert probes_ok.status is BudgetStatus.PASS
    assert probes_ok.exit_code == 0

    # 50% hit rate on COLD_SEED_SLOT in ENFORCE mode downgrades to explicit WARN + exit 0.
    cold_warn = evaluate_compile_cache_budget(
        CompileCacheSnapshot(
            build_soldr_wall_seconds=90.0,
            nextest_compile_wall_seconds=120.0,
            third_party_hits=500,
            third_party_misses=500,
            context_not_found_count=200,
            bootstrap_plugin_sha256=BOOTSTRAP_PLUGIN_SHA,
            source_plugin_sha256=BOOTSTRAP_PLUGIN_SHA,
            mode=BudgetMode.ENFORCE,
            infra_errors=0,
            compiler_probe_errors=27,
            cache_warmth=CacheWarmthState.COLD_SEED_SLOT,
        ),
        policy,
    )
    assert cold_warn.status is BudgetStatus.WARN
    assert cold_warn.exit_code == 0
    assert cold_warn.exemption_reasons == (CacheExemptionReason.COLD_CACHE_SLOT,)
    assert BudgetReason.LOW_HIT_RATE in cold_warn.reasons
    cold_console = "\n".join(format_verdict_console(cold_warn))
    assert "WARN" in cold_console
    assert "cold_cache_slot" in cold_console
    assert "::warning title=Compile Cache Budget::" in cold_console
    assert "::error title=Compile Cache Budget::" not in cold_console

    # 50% hit rate when cache_invalidation_expected=True downgrades to explicit WARN + exit 0.
    diff_warn = evaluate_compile_cache_budget(
        CompileCacheSnapshot(
            build_soldr_wall_seconds=40.0,
            nextest_compile_wall_seconds=40.0,
            third_party_hits=500,
            third_party_misses=500,
            context_not_found_count=100,
            bootstrap_plugin_sha256=BOOTSTRAP_PLUGIN_SHA,
            source_plugin_sha256=BOOTSTRAP_PLUGIN_SHA,
            mode=BudgetMode.ENFORCE,
            infra_errors=0,
            cache_warmth=CacheWarmthState.WARM_NODE_SLOT,
            cache_invalidation_expected=True,
        ),
        policy,
    )
    assert diff_warn.status is BudgetStatus.WARN
    assert diff_warn.exit_code == 0
    assert diff_warn.exemption_reasons == (
        CacheExemptionReason.DEPS_OR_TOOLCHAIN_CHANGED,
    )
    diff_console = "\n".join(format_verdict_console(diff_warn))
    assert "deps_or_toolchain_changed" in diff_console
    assert "::error title=Compile Cache Budget::" not in diff_console

    # infra_errors=1 ALWAYS fails in ENFORCE mode even on COLD_SEED_SLOT or dep bump.
    for warmth, inv in (
        (CacheWarmthState.COLD_SEED_SLOT, False),
        (CacheWarmthState.WARM_NODE_SLOT, True),
        (CacheWarmthState.COLD_SEED_SLOT, True),
    ):
        infra_fail = evaluate_compile_cache_budget(
            CompileCacheSnapshot(
                build_soldr_wall_seconds=90.0,
                nextest_compile_wall_seconds=90.0,
                third_party_hits=500,
                third_party_misses=500,
                context_not_found_count=200,
                bootstrap_plugin_sha256=BOOTSTRAP_PLUGIN_SHA,
                source_plugin_sha256=BOOTSTRAP_PLUGIN_SHA,
                mode=BudgetMode.ENFORCE,
                infra_errors=1,
                compiler_probe_errors=27,
                cache_warmth=warmth,
                cache_invalidation_expected=inv,
            ),
            policy,
        )
        assert infra_fail.status is BudgetStatus.FAIL
        assert infra_fail.exit_code == 1
        assert BudgetReason.ZCCACHE_INFRA_ERROR in infra_fail.reasons
        console = "\n".join(format_verdict_console(infra_fail))
        assert "::error title=Compile Cache Budget::[zccache_infra_error]" in console
        payload = json.loads(format_verdict_json(infra_fail))
        assert payload["snapshot"]["infra_errors"] == 1
        assert payload["snapshot"]["compiler_probe_errors"] == 27

    # WARM_ACTIONS_SEED enforces >= 99% strictly when no diff invalidation.
    actions_fail = evaluate_compile_cache_budget(
        CompileCacheSnapshot(
            build_soldr_wall_seconds=15.0,
            nextest_compile_wall_seconds=20.0,
            third_party_hits=989,
            third_party_misses=11,
            context_not_found_count=5,
            bootstrap_plugin_sha256=BOOTSTRAP_PLUGIN_SHA,
            source_plugin_sha256=BOOTSTRAP_PLUGIN_SHA,
            mode=BudgetMode.ENFORCE,
            cache_warmth=CacheWarmthState.WARM_ACTIONS_SEED,
            cache_invalidation_expected=False,
        ),
        policy,
    )
    assert actions_fail.status is BudgetStatus.FAIL
    assert actions_fail.exit_code == 1

    # Summary JSON parses errors.infra_errors and errors.compiler_probe_errors.
    summary_json = tmp_path / "compile-journal-analysis.json"
    summary_json.write_text(
        json.dumps(
            {
                "third_party": {"hits": 995, "misses": 5},
                "cost": {"third_party_miss_records": 5},
                "miss_reasons": {"context_not_found": 2},
                "errors": {
                    "total": 28,
                    "infra_errors": 1,
                    "compiler_probe_errors": 27,
                    "other_errors": 0,
                },
            }
        ),
        encoding="utf-8",
    )
    cli = parse_cli_args(
        [
            "--summary-json",
            str(summary_json),
            "--cache-warmth",
            "cold_seed_slot",
            "--cache-invalidation-expected",
            "true",
            "--enforce",
        ]
    )
    snap = parse_compile_cache_snapshot(cli).snapshot
    assert snap.infra_errors == 1
    assert snap.compiler_probe_errors == 27
    assert snap.cache_warmth is CacheWarmthState.COLD_SEED_SLOT
    assert snap.cache_invalidation_expected is True
    assert evaluate_compile_cache_budget(snap, cli.policy).exit_code == 1

    # Empty string (e.g. unset/base.sha workflow fallback) parses safely as False.
    cli_empty = parse_cli_args(["--cache-invalidation-expected", ""])
    assert cli_empty.cache_invalidation_expected is False


def test_derive_cache_warmth_never_depends_on_forge_cache_warm() -> None:
    """soldr#5748: warmth derives strictly from FORGE_CACHE_MODE, FORGE_SEED_ZCCACHE, cache-matched-key."""
    assert (
        derive_cache_warmth(
            forge_cache_mode="node",
            forge_seed_zccache="0",
            cache_matched_key="",
        )
        is CacheWarmthState.WARM_NODE_SLOT
    )
    assert (
        derive_cache_warmth(
            forge_cache_mode="node",
            forge_seed_zccache="1",
            cache_matched_key="zccache-unit-v1-x86_64-unknown-linux-gnu-abc-123",
        )
        is CacheWarmthState.WARM_ACTIONS_SEED
    )
    assert (
        derive_cache_warmth(
            forge_cache_mode="actions",
            forge_seed_zccache="1",
            cache_matched_key="zccache-unit-v1-x86_64-unknown-linux-gnu-abc-123",
        )
        is CacheWarmthState.WARM_ACTIONS_SEED
    )
    assert (
        derive_cache_warmth(
            forge_cache_mode="node",
            forge_seed_zccache="1",
            cache_matched_key="",
        )
        is CacheWarmthState.COLD_SEED_SLOT
    )
    assert (
        derive_cache_warmth(
            forge_cache_mode="actions",
            forge_seed_zccache="1",
            cache_matched_key="",
        )
        is CacheWarmthState.COLD_SEED_SLOT
    )
    assert (
        derive_cache_warmth(
            forge_cache_mode="none",
            forge_seed_zccache="0",
            cache_matched_key="ignored",
        )
        is CacheWarmthState.COLD_SEED_SLOT
    )
    assert (
        derive_cache_warmth(
            forge_cache_mode="",
            forge_seed_zccache="",
            cache_matched_key="",
        )
        is CacheWarmthState.COLD_SEED_SLOT
    )

    # Guard against accidentally reading FORGE_CACHE_WARM in the script.
    script_text = SCRIPT_PATH.read_text(encoding="utf-8")
    assert "EnvKey.FORGE_CACHE_WARM" not in script_text
