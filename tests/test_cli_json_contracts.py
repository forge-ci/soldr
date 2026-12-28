"""Contract drift and RED->GREEN tests for typed CI receipts and soldr --json schemas (#5753, #5748)."""

# pyright: strict

from __future__ import annotations

import importlib.util
import json
import sys
from pathlib import Path
from types import ModuleType
from typing import cast

import pytest

REPO_ROOT = Path(__file__).resolve().parents[1]
CONTRACT_PATH = REPO_ROOT / "contracts" / "soldr-cli-json.v1.json"
BUDGET_SCRIPT = REPO_ROOT / ".github" / "scripts" / "check_compile_cache_budget.py"
ALIGNMENT_SCRIPT = (
    REPO_ROOT / ".github" / "scripts" / "check_codegen_plugin_alignment.py"
)
SRC_ROOT = REPO_ROOT / "src"

if str(SRC_ROOT) not in sys.path:
    sys.path.insert(0, str(SRC_ROOT))


def _load_script(name: str, path: Path) -> ModuleType:
    spec = importlib.util.spec_from_file_location(name, path)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


_BUDGET = _load_script("check_compile_cache_budget_contract_test", BUDGET_SCRIPT)
_ALIGNMENT = _load_script(
    "check_codegen_plugin_alignment_contract_test", ALIGNMENT_SCRIPT
)

HOST_LINUX = "x86_64-unknown-linux-gnu"
RUSTC_COMMIT = "20ddd01716a87c0fcf06ae4752d85a4abc15bcdf"
SHA_V022 = "34a56b01c0b3f9eebc44b4a747273a6c00facf49a02cee8d7fd70f2247ab2828"
SHA_V023 = "845ee72357717ac4d254c084e05ba32beffe93e4185012b01697194d9188ae1c"


# ---------------------------------------------------------------------------
# #5748 RED->GREEN regressions: stdout scraping blind spots
# ---------------------------------------------------------------------------


def test_stage3_mock_nextest_compile_line_cannot_overwrite_stage2_duration(
    tmp_path: Path,
) -> None:
    """#5748: Stage 3 test stdout emitting a 23ms mock line must not clobber Stage 2's 120s compile."""
    ci_test_log = tmp_path / "ci-test.log"
    ci_test_log.write_text(
        (
            f"soldr: info: codegen backend=forge (auto, {HOST_LINUX}, "
            f"rustc {RUSTC_COMMIT}, plugin sha256={SHA_V023})\n"
            "soldr ci-test: stage `nextest-compile` completed in 120000 ms\n"
            "running 14 tests\n"
            "test ci_test::execute::tests::mock_stage ... ok\n"
            "soldr ci-test: stage `nextest-compile` completed in 23 ms\n"
        ),
        encoding="utf-8",
    )

    cli = _BUDGET.parse_cli_args(["--ci-test-log", str(ci_test_log), "--enforce"])
    snapshot = _BUDGET.parse_compile_cache_snapshot(cli).snapshot

    assert snapshot.nextest_compile_wall_seconds == 120.0
    verdict = _BUDGET.evaluate_compile_cache_budget(snapshot, cli.policy)
    assert verdict.exit_code == 1
    assert _BUDGET.BudgetReason.COMPILE_WALL_EXCEEDED in verdict.reasons


def test_missing_bootstrap_codegen_line_fails_closed_when_build_ran(
    tmp_path: Path,
) -> None:
    """#5748: A bootstrap build log without codegen proof must fail closed, not exit 0."""
    boot_log = tmp_path / "bootstrap-driver-build.log"
    boot_log.write_text(
        (
            "   Compiling soldr-cli v0.9.72\n"
            "    Finished `dev` profile [unoptimized + debuginfo] target(s) in 42.10s\n"
            "driver_build_wall_seconds=42.1\n"
        ),
        encoding="utf-8",
    )
    source_log = tmp_path / "ci-test.log"
    source_log.write_text(
        (
            f"soldr: info: codegen backend=forge (auto, {HOST_LINUX}, "
            f"rustc {RUSTC_COMMIT}, plugin sha256={SHA_V023})\n"
        ),
        encoding="utf-8",
    )

    code = _ALIGNMENT.main(
        [
            "--bootstrap-log",
            str(boot_log),
            "--source-log",
            str(source_log),
        ]
    )
    assert code == 1


def test_missing_receipt_fails_closed_when_expect_receipt_set(tmp_path: Path) -> None:
    """#5748: --expect-receipt fails closed when no codegen receipt/identity is present."""
    missing = tmp_path / "does-not-exist-receipt.json"
    code = _ALIGNMENT.main(
        [
            "--bootstrap-receipt",
            str(missing),
            "--expect-receipt",
        ]
    )
    assert code == 1


# ---------------------------------------------------------------------------
# Typed CiStageReport receipt consumption (receipt-first over stdout regex)
# ---------------------------------------------------------------------------


def _sample_ci_stage_report_json(
    *,
    nextest_compile_ms: int = 84500,
    plugin_sha256: str = SHA_V023,
    hits: int = 410,
    misses: int = 12,
    context_not_found: int = 3,
    duplicate_identities_count: int = 2,
) -> str:
    return json.dumps(
        {
            "schema_version": 1,
            "command": "ci-test",
            "stage_group": "compile",
            "host_triple": HOST_LINUX,
            "target_triple": HOST_LINUX,
            "exit_code": 0,
            "total_duration_ms": nextest_compile_ms + 250,
            "codegen": {
                "backend": "forge",
                "plugin_sha256": plugin_sha256,
                "host": HOST_LINUX,
                "rustc_commit": RUSTC_COMMIT,
            },
            "zccache": {
                "hits": hits,
                "misses": misses,
                "errors": 0,
                "unknown": 0,
                "context_not_found": context_not_found,
            },
            "duplicate_identities_count": duplicate_identities_count,
            "stages": [
                {
                    "stage_id": "nextest-compile",
                    "stage_name": "nextest-compile",
                    "duration_ms": nextest_compile_ms,
                    "exit_code": 0,
                    "zccache": {
                        "hits": hits,
                        "misses": misses,
                        "errors": 0,
                        "unknown": 0,
                        "context_not_found": context_not_found,
                    },
                }
            ],
        }
    )


def test_compile_cache_budget_prefers_typed_ci_stage_report_over_mock_stdout(
    tmp_path: Path,
) -> None:
    """Typed CiStageReport receipt takes precedence over polluted stdout logs."""
    receipt_path = tmp_path / "ci-stage-report.json"
    receipt_path.write_text(
        _sample_ci_stage_report_json(nextest_compile_ms=91200),
        encoding="utf-8",
    )
    polluted_log = tmp_path / "ci-test.log"
    polluted_log.write_text(
        "soldr ci-test: stage `nextest-compile` completed in 15 ms\n",
        encoding="utf-8",
    )

    cli = _BUDGET.parse_cli_args(
        [
            "--ci-stage-report",
            str(receipt_path),
            "--ci-test-log",
            str(polluted_log),
            "--bootstrap-plugin-sha256",
            SHA_V022,
            "--enforce",
        ]
    )
    parsed = _BUDGET.parse_compile_cache_snapshot(cli)
    assert parsed.notes == ()
    snap = parsed.snapshot
    assert snap.nextest_compile_wall_seconds == 91.2
    assert snap.source_plugin_sha256 == SHA_V023
    assert snap.duplicate_identities_count == 2
    assert snap.third_party_hits == 410
    assert snap.third_party_misses == 12
    assert snap.context_not_found_count == 3

    verdict = _BUDGET.evaluate_compile_cache_budget(snap, cli.policy)
    assert verdict.exit_code == 1
    assert _BUDGET.BudgetReason.COMPILE_WALL_EXCEEDED in verdict.reasons
    assert _BUDGET.BudgetReason.PLUGIN_SHA_DRIFT in verdict.reasons


def test_codegen_alignment_consumes_typed_ci_stage_report_receipts(
    tmp_path: Path,
) -> None:
    """check_codegen_plugin_alignment reads typed CiStageReport receipts first."""
    boot_receipt = tmp_path / "bootstrap-receipt.json"
    boot_receipt.write_text(
        _sample_ci_stage_report_json(plugin_sha256=SHA_V022),
        encoding="utf-8",
    )
    source_receipt = tmp_path / "source-receipt.json"
    source_receipt.write_text(
        _sample_ci_stage_report_json(plugin_sha256=SHA_V023),
        encoding="utf-8",
    )
    json_out = tmp_path / "alignment.json"

    code = _ALIGNMENT.main(
        [
            "--bootstrap-receipt",
            str(boot_receipt),
            "--source-receipt",
            str(source_receipt),
            "--strict",
            "--json-out",
            str(json_out),
        ]
    )
    assert code == 1
    report = cast(dict[str, object], json.loads(json_out.read_text(encoding="utf-8")))
    assert report["status"] == "drift_plugin_sha256"


# ---------------------------------------------------------------------------
# Rust <-> Python soldr --json contract manifest & typed decoders
# ---------------------------------------------------------------------------


def test_contract_manifest_covers_all_core_cli_json_surfaces() -> None:
    """contracts/soldr-cli-json.v1.json declares every core shipped/CI --json surface."""
    assert CONTRACT_PATH.is_file(), f"missing contract manifest: {CONTRACT_PATH}"
    manifest = cast(
        dict[str, object], json.loads(CONTRACT_PATH.read_text(encoding="utf-8"))
    )
    assert manifest["schema"] == "soldr-cli-json"
    assert manifest["contract_version"] == 1
    commands = cast(dict[str, object], manifest["commands"])
    for expected in (
        "version",
        "status",
        "session-start",
        "session-end",
        "doctor",
        "ci-test-receipt",
    ):
        assert expected in commands, f"contract missing surface {expected!r}"

    import soldr._cli_schemas as schemas

    enums = cast(dict[str, list[str]], manifest["enums"])
    assert enums["ci_stage_id"] == [member.value for member in schemas.CiStageId]
    assert enums["ci_stage_group"] == [member.value for member in schemas.CiStageGroup]
    assert enums["codegen_backend"] == [
        member.value for member in schemas.ResolvedCodegenBackend
    ]


def test_cli_schemas_decode_valid_payloads_and_reject_malformed_ones() -> None:
    """src/soldr/_cli_schemas.py strictly decodes valid JSON and raises CliSchemaError on drift."""
    import soldr._cli_schemas as schemas

    version = schemas.decode_version_json(
        json.dumps(
            {
                "schema_version": 1,
                "command": "version",
                "soldr_version": "0.9.72",
                "build_commit": None,
                "root_dir": "/home/runner/.soldr",
            }
        )
    )
    assert version.soldr_version == "0.9.72"
    assert version.root_dir == "/home/runner/.soldr"
    assert version.command is schemas.CliCommand.VERSION

    status = schemas.decode_status_json(
        json.dumps(
            {
                "schema_version": 1,
                "command": "status",
                "soldr_version": "0.9.72",
                "target": HOST_LINUX,
                "root_dir": "/home/runner/.soldr",
                "cache_dir": "/home/runner/.soldr/cache",
                "cache_default_enabled": True,
                "cache_enabled_for_invocation": True,
                "managed_zccache_version": "0.1.0",
                "zccache": {},
                "maintenance": None,
                "fallbacks": {},
                "cache_bypasses": {},
            }
        )
    )
    assert status.root_dir == "/home/runner/.soldr"
    assert status.command is schemas.CliCommand.STATUS

    session_start = schemas.decode_session_start_json(
        json.dumps(
            {
                "schema_version": 1,
                "command": "session-start",
                "session_id": "abc123",
                "log_path": "/tmp/log",
                "journal_path": "/tmp/journal.jsonl",
                "stats_path": "/tmp/stats.json",
                "cache_dir": "/tmp/cache",
                "reused": False,
            }
        )
    )
    assert session_start.session_id == "abc123"
    assert session_start.reused is False

    session_end = schemas.decode_session_end_json(
        json.dumps(
            {
                "schema_version": 1,
                "command": "session-end",
                "session_id": "abc123",
                "stats": {
                    "hits": 9,
                    "misses": 3,
                    "hit_rate": 0.75,
                    "time_saved_ms": 1500,
                    "phase_profile": {"staged": {}},
                },
                "already_ended": False,
                "cleared": False,
            }
        )
    )
    assert session_end.stats is not None
    assert session_end.stats.hits == 9
    assert session_end.stats.misses == 3
    assert session_end.stats.hit_rate == 0.75
    assert session_end.stats.time_saved_ms == 1500
    assert "phase_profile" in session_end.stats.raw_fields

    doctor = schemas.decode_doctor_json(
        json.dumps(
            {
                "schema_version": 1,
                "command": "doctor",
                "manifest_path": "/repo/rust-toolchain.toml",
                "toolchain": {"channel": "1.100.1", "installed": True},
                "components": [],
                "targets": [],
                "drift": False,
                "missing_components": [],
                "missing_targets": [],
                "timeouts": [],
                "broker_deadlines": [],
                "broker_endpoint": {},
                "broker_skew": None,
                "leaked_processes": None,
                "fallbacks": {},
                "zccache": {},
                "soldr_debug_info": {},
                "defender_probe": None,
                "cook": None,
                "cache_health": {},
                "last_daemon_exit": None,
                "worktree_target": None,
            }
        )
    )
    assert doctor.command is schemas.CliCommand.DOCTOR
    assert doctor.drift is False

    receipt = schemas.decode_ci_stage_report_json(_sample_ci_stage_report_json())
    assert receipt.command is schemas.CliCommand.CI_TEST
    assert receipt.stage_group is schemas.CiStageGroup.COMPILE
    assert receipt.codegen is not None
    assert receipt.codegen.backend is schemas.ResolvedCodegenBackend.FORGE
    assert receipt.codegen.plugin_sha256 == SHA_V023
    assert receipt.stage_duration_seconds(schemas.CiStageId.NEXTEST_COMPILE) == 84.5

    # Malformed payloads MUST raise CliSchemaError rather than silently returning None.
    with pytest.raises(schemas.CliSchemaError):
        schemas.decode_version_json("{}")
    with pytest.raises(schemas.CliSchemaError):
        schemas.decode_session_start_json(
            json.dumps(
                {"schema_version": 1, "command": "session-start", "session_id": 42}
            )
        )
    with pytest.raises(schemas.CliSchemaError):
        schemas.decode_session_end_json(
            json.dumps(
                {
                    "schema_version": 1,
                    "command": "session-end",
                    "session_id": "abc",
                    "stats": {"hits": "not-an-int"},
                    "already_ended": False,
                    "cleared": False,
                }
            )
        )
    with pytest.raises(schemas.CliSchemaError):
        schemas.decode_ci_stage_report_json(
            json.dumps({"schema_version": 99, "command": "ci-test"})
        )
