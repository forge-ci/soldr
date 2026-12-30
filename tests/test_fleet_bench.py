from __future__ import annotations

from pathlib import Path

from conftest import load_script_module

fleet_bench = load_script_module(
    Path(__file__).parents[1] / "ci" / "fleet_bench.py", "fleet_bench"
)


def _result(label: str, scenario: str, run: int, **overrides):
    values = {
        "label": label,
        "run": run,
        "scenario": scenario,
        "exit_code": 0,
        "wall_s": 10.0,
        "cpu_user_s": 8.0,
        "cpu_sys_s": 1.0,
        "peak_child_rss_mib": 100.0,
        "hits": 0,
        "misses": 0,
        "uncacheable": 0,
        "load_1m": 1.0,
    }
    values.update(overrides)
    return fleet_bench.ScenarioResult(**values)


def test_cache_lines_are_counted_by_outcome_through_colour_codes() -> None:
    stderr = "\n".join(
        [
            "   12.3 soldr[cache] serde [HIT!]",
            "   12.4 soldr[cache] toml \x1b[33m[MISS]\x1b[0m",
            "soldr[cache] proc_macro2 [NC]",
            "soldr[cache] syn [HIT!]",
            "Compiling serde v1.0.0",
            "soldr: 2 HIT 1 MISS",
        ]
    )
    counts = fleet_bench.parse_cache_lines(stderr)
    assert (counts.hits, counts.misses, counts.uncacheable) == (2, 1, 1)
    assert counts.hit_ratio == 2 / 3


def test_hit_ratio_is_none_without_cacheable_units() -> None:
    assert fleet_bench.parse_cache_lines("soldr[cache] x [NC]").hit_ratio is None


def test_busy_host_is_refused_without_allow_busy(tmp_path: Path, monkeypatch) -> None:
    monkeypatch.setattr(fleet_bench.os, "getloadavg", lambda: (40.0, 40.0, 40.0))
    monkeypatch.setattr(fleet_bench.os, "cpu_count", lambda: 16)
    code = fleet_bench.main(
        [
            "--baseline",
            "/nonexistent/a",
            "--candidate",
            "/nonexistent/b",
            "--out-json",
            str(tmp_path / "o.json"),
            "--out-md",
            str(tmp_path / "o.md"),
        ]
    )
    assert code == 3
    assert not (tmp_path / "o.json").exists()


def test_load_verdict_compares_per_cpu_load_to_the_limit() -> None:
    quiet = fleet_bench.load_verdict(0.5, lambda: (8.0, 0, 0), lambda: 16)
    busy = fleet_bench.load_verdict(0.5, lambda: (8.1, 0, 0), lambda: 16)
    assert quiet.quiet and quiet.per_cpu == 0.5
    assert not busy.quiet


def test_sessions_alternate_order_between_runs() -> None:
    slots = fleet_bench.interleaved_sessions(["a", "b"], 3)
    assert [(s.label, s.run) for s in slots] == [
        ("a", 0),
        ("b", 0),
        ("b", 1),
        ("a", 1),
        ("a", 2),
        ("b", 2),
    ]


def test_every_scenario_goes_through_the_given_soldr_never_bare_cargo() -> None:
    for scenario in fleet_bench.SCENARIOS:
        for argv in fleet_bench.scenario_argv("/x/soldr", scenario, "soldr-core"):
            assert argv[0] == "/x/soldr"
            assert "cargo" not in Path(argv[0]).name


def test_session_env_isolates_cache_and_target_and_drops_outer_wrapper(
    monkeypatch, tmp_path: Path
) -> None:
    monkeypatch.setenv("RUSTC_WRAPPER", "/outer/shim")
    monkeypatch.setenv("SOLDR_BUILD_SESSION_ID", "outer")
    env = fleet_bench.session_env(tmp_path / "c", tmp_path / "t")
    assert env["SOLDR_CACHE_DIR"] == str(tmp_path / "c")
    assert env["CARGO_TARGET_DIR"] == str(tmp_path / "t")
    assert "RUSTC_WRAPPER" not in env
    assert "SOLDR_BUILD_SESSION_ID" not in env


def test_summary_takes_medians_and_keeps_scenario_order() -> None:
    rows = [
        _result("candidate", "clippy-warm", 0, wall_s=4.0, hits=90, misses=10),
        _result("candidate", "clippy-warm", 1, wall_s=6.0, hits=90, misses=10),
        _result("baseline", "clippy-cold", 0, wall_s=30.0, misses=100, exit_code=1),
    ]
    summaries = fleet_bench.summarize(rows)
    assert [s.scenario for s in summaries] == ["clippy-cold", "clippy-warm"]
    warm = summaries[1]
    assert warm.wall_s == 5.0 and warm.hit_ratio == 0.9 and warm.runs == 2
    assert summaries[0].failed_runs == 1


def test_markdown_marks_a_busy_host() -> None:
    verdict = fleet_bench.LoadVerdict(load_1m=40.0, cpus=16, max_load_per_cpu=0.5)
    text = fleet_bench.render_markdown(
        fleet_bench.summarize([_result("baseline", "test-build", 0, hits=1)]),
        verdict,
    )
    assert "BUSY" in text
    assert "| test-build | baseline | 1 (0) |" in text


def test_session_env_turns_verdict_reuse_off(tmp_path: Path, monkeypatch) -> None:
    monkeypatch.setenv("SOLDR_VERDICTS", "on")
    env = fleet_bench.session_env(tmp_path / "c", tmp_path / "t")
    assert env["SOLDR_VERDICTS"] == "off"


def test_low_disk_is_refused(tmp_path: Path, monkeypatch) -> None:
    monkeypatch.setattr(fleet_bench.os, "getloadavg", lambda: (0.0, 0.0, 0.0))
    monkeypatch.setattr(fleet_bench, "free_gib", lambda _path: 4.4)
    code = fleet_bench.main(
        [
            "--baseline",
            "/nonexistent/a",
            "--candidate",
            "/nonexistent/b",
            "--work-dir",
            str(tmp_path),
            "--out-json",
            str(tmp_path / "o.json"),
            "--out-md",
            str(tmp_path / "o.md"),
        ]
    )
    assert code == 4
    assert not (tmp_path / "o.json").exists()


def test_measured_run_reports_the_childs_own_cpu_and_exit(tmp_path: Path) -> None:
    fake_soldr = tmp_path / "fake-soldr"
    fake_soldr.write_text(
        "#!/bin/sh\ni=0; while [ $i -lt 200000 ]; do i=$((i+1)); done; exit 3\n",
        encoding="utf-8",
    )
    fake_soldr.chmod(0o755)
    client = fleet_bench.AsyncSoldrClient(
        fleet_bench.AsyncSoldrOptions(program=str(fake_soldr))
    )
    log_path = tmp_path / "log"
    measured = fleet_bench._run_measured(  # pylint: disable=protected-access
        client,
        fleet_bench.SoldrCargoCheck(),
        fleet_bench._env.snapshot(),
        log_path,
    )
    assert measured.exit_code == 3
    assert measured.user_s + measured.sys_s > 0
    assert measured.peak_rss_mib > 0


def test_no_scenario_pre_starts_the_daemon_or_broker() -> None:
    # soldr#2424: the first cacheable compile starts the daemon; a benchmark
    # that runs `soldr daemon start` measures a path real builds never take.
    for scenario in fleet_bench.SCENARIOS:
        for argv in fleet_bench.scenario_argv("/x/soldr", scenario, "soldr-core"):
            assert argv[1:3] not in (["daemon", "start"], ["broker", "start"])


def test_first_compile_checks_the_fixture_crate(tmp_path: Path) -> None:
    manifest = fleet_bench.write_first_compile_fixture(tmp_path / "fx")
    assert manifest.is_file()
    assert (tmp_path / "fx" / "src" / "lib.rs").is_file()
    assert "[workspace]" in manifest.read_text(encoding="utf-8")
    argv = fleet_bench.scenario_argv(
        "/x/soldr", "first-compile", "soldr-core", manifest
    )
    assert argv == [["/x/soldr", "cargo", "check", "--manifest-path", str(manifest)]]
