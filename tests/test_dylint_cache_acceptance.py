from __future__ import annotations

from pathlib import Path

from conftest import load_script_module


def load_module():
    path = (
        Path(__file__).parents[1] / ".github" / "scripts" / "dylint_cache_acceptance.py"
    )
    return load_script_module(path, "dylint_cache_acceptance")


dylint_acceptance = load_module()


def test_absolute_watchdog_survives_noisy_semantic_progress() -> None:
    script = dylint_acceptance.BASH
    assert "WATCHDOG_ABSOLUTE_SECS=1800" in script
    assert 'elapsed_secs="$((elapsed_secs + WATCHDOG_POLL_SECS))"' in script

    progress_branch = script.split('if [[ "$semantic_progress" -eq 1 ]]', maxsplit=1)[
        1
    ].split('if [[ "$captured" -eq 1 ]]', maxsplit=1)[0]
    assert "elapsed_secs=0" not in progress_branch
    assert "continue" not in progress_branch

    absolute_branch = script.split(
        'if [[ "$elapsed_secs" -ge "$WATCHDOG_ABSOLUTE_SECS" ]]', maxsplit=1
    )[1].split('elif [[ "$idle_secs"', maxsplit=1)[0]
    assert "absolute_deadline=1" in absolute_branch

    capture_tail = script.split('cat "$dump" >&2', maxsplit=1)[1]
    assert 'if [[ "$absolute_deadline" -eq 1 ]]' in capture_tail
    assert 'terminate_scope "$command_pid"' in capture_tail


def test_initial_dylint_bootstrap_is_inside_monitored_cold_case() -> None:
    script = dylint_acceptance.BASH
    assert "cargo dylint --version" not in script
    assert script.count('"$SOLDR" cargo dylint --all') == 1
    assert "> >(" not in script
    assert '2>&1 | tee -a "$live_log"' in script
    assert 'run_case "$name" /tmp/dylint-acceptance/a' in script
    assert (
        "The cold case intentionally owns first-time cargo-dylint and driver" in script
    )


def test_cross_worktree_registration_trace_is_collected() -> None:
    script = dylint_acceptance.BASH
    assert (
        "ZCCACHE_INNER_TRACE=/tmp/dylint-acceptance/diagnostics/"
        "context-registration-trace.jsonl"
    ) in script


def test_watchdog_symbol_smoke_uses_line_tables_and_real_gdb_attach() -> None:
    """soldr#5400: keep only line tables (`line-tables-only`) and `bt 64` so
    debug info does not exhaust runner disk space (matching soldr#5387)."""
    script = dylint_acceptance.BASH
    assert "run_symbolized_watchdog_smoke" in script
    assert 'dump_one_pid "$command_pid"' in script
    assert "watchdog-symbol-smoke-stacks.txt" in script
    assert "watchdog-symbol-smoke-passed" in script
    assert "grep -Fq 'exe=/target/debug/soldr'" in script
    assert "grep -Eq 'soldr_(cli|daemon|core)::'" in script
    assert "grep -Eq 'crates/soldr-(cli|daemon|core)/src/[^ ]*\\.rs:[0-9]+'" in script
    assert "thread apply all bt 64" in script

    root = Path(__file__).parents[1]
    cache_source = (
        root / ".github" / "scripts" / "dylint_cache_acceptance.py"
    ).read_text(encoding="utf-8")
    cook_source = (
        root / ".github" / "scripts" / "dylint_cook_acceptance.py"
    ).read_text(encoding="utf-8")

    assert 'profile.dev.debug="line-tables-only"' in cache_source
    for name, src in (
        ("dylint_cache_acceptance.py", cache_source),
        ("dylint_cook_acceptance.py", cook_source),
    ):
        assert "profile.dev.debug=2" not in src, f"{name} must not set debug=2"
        assert "CARGO_PROFILE_DEV_DEBUG=2" not in src, f"{name} must not set DEBUG=2"
        assert "bt full" not in src, f"{name} must not pass `bt full` to gdb"


def test_dylint_cache_workflow_passes_github_token_to_setup_uv() -> None:
    """soldr#5400: authenticate setup-uv against GitHub API."""
    import yaml

    workflow_path = (
        Path(__file__).parents[1]
        / ".github"
        / "workflows"
        / "dylint-cache-acceptance.yml"
    )
    workflow = yaml.safe_load(workflow_path.read_text(encoding="utf-8"))
    steps = workflow["jobs"]["dylint-cache"]["steps"]
    uv_steps = [
        step
        for step in steps
        if str(step.get("uses", "")).startswith("astral-sh/setup-uv@")
    ]
    assert len(uv_steps) == 1
    with_block = uv_steps[0].get("with") or {}
    assert with_block.get("github-token") == "${{ github.token }}"


def test_acceptance_uses_the_per_checkout_perf_runner_identity() -> None:
    source = (
        Path(__file__).parents[1] / ".github" / "scripts" / "dylint_cache_acceptance.py"
    ).read_text(encoding="utf-8")
    assert 'runpy.run_path(str(ROOT / "ci" / "perf_local.py"))' in source
    assert "runner_container = runner.container" in source
    assert '"soldr-perf-local"' not in source


def test_second_identical_run_carries_the_a5_compile_bound() -> None:
    """soldr#2436 phase 6 / soldr#2645: the full-mode check list must bound
    the second identical run's compiles under 20% of the cold run — the
    #2435 pathology was a warm run recompiling the world, and hit-count
    checks alone cannot see it."""
    mode = dylint_acceptance.AcceptanceMode.FULL
    bad_rows = [
        dylint_acceptance.ScenarioRow(
            name=dylint_acceptance.ScenarioName.COLD,
            wall_ms=1000,
            stats_present=True,
            hits=0,
            misses=10,
            verdict_replayed=False,
        ),
        dylint_acceptance.ScenarioRow(
            name=dylint_acceptance.ScenarioName.WARM_SAME_TARGET,
            wall_ms=500,
            stats_present=True,
            hits=0,
            misses=2,
            verdict_replayed=False,
        ),
        dylint_acceptance.ScenarioRow(
            name=dylint_acceptance.ScenarioName.WARM_CLEAN_TARGET,
            wall_ms=400,
            stats_present=True,
            hits=10,
            misses=0,
            verdict_replayed=False,
        ),
        dylint_acceptance.ScenarioRow(
            name=dylint_acceptance.ScenarioName.SIBLING_WORKTREE,
            wall_ms=450,
            stats_present=True,
            hits=10,
            misses=0,
            verdict_replayed=False,
        ),
        dylint_acceptance.ScenarioRow(
            name=dylint_acceptance.ScenarioName.CHANGED_SOURCE,
            wall_ms=420,
            stats_present=True,
            hits=9,
            misses=1,
            verdict_replayed=False,
        ),
        dylint_acceptance.ScenarioRow(
            name=dylint_acceptance.ScenarioName.VERDICT_REPLAY,
            wall_ms=95,
            stats_present=True,
            hits=0,
            misses=0,
            verdict_replayed=True,
        ),
    ]
    evaluation = dylint_acceptance.evaluate_acceptance_rows(bad_rows, mode)
    assert not evaluation.ok
    assert evaluation.exit_code == 3
    assert evaluation.error is not None
    assert "second identical run must compile <20% of the cold run" in evaluation.error

    good_rows = [
        row
        if row.name is not dylint_acceptance.ScenarioName.WARM_SAME_TARGET
        else dylint_acceptance.ScenarioRow(
            name=row.name,
            wall_ms=row.wall_ms,
            stats_present=True,
            hits=0,
            misses=1,
            verdict_replayed=False,
        )
        for row in bad_rows
    ]
    good_eval = dylint_acceptance.evaluate_acceptance_rows(good_rows, mode)
    assert good_eval.ok
    assert good_eval.exit_code == 0


def test_killed_symbol_smoke_never_races_first_toolchain_acquisition() -> None:
    script = dylint_acceptance.BASH
    cold = script.index("run_case cold /tmp/dylint-acceptance/a")
    smoke = script.index("  run_symbolized_watchdog_smoke\n")
    assert cold < smoke, (
        "the watchdog symbol smoke kills its soldr process; it must run after "
        "the cold case has installed the pinned toolchain"
    )


def test_zccache_matrix_disables_verdict_short_circuit_and_incremental() -> None:
    """The cache acceptance matrix asserts zccache object-cache hits across
    sibling worktrees; SOLDR_VERDICTS=off prevents the verdict layer from
    short-circuiting sibling_worktree before zccache executes."""
    script = dylint_acceptance.BASH
    assert "export SOLDR_VERDICTS=off" in script
    assert "export CARGO_INCREMENTAL=0" in script
    assert "export SOLDR_TARGET_BLOCK_FREE_GB=1" in script
    assert (
        "rm -rf /target/debug/deps /target/debug/build "
        "/target/debug/incremental /target/debug/.fingerprint" in script
    )
    source = (
        Path(__file__).parents[1] / ".github" / "scripts" / "dylint_cache_acceptance.py"
    ).read_text(encoding="utf-8")
    assert '"--no-default-features"' in source


def test_verdict_replay_scenario_exercises_verdict_fast_path_separately() -> None:
    """soldr#5798: zccache scenarios default to SOLDR_VERDICTS=off, while a
    dedicated verdict_record -> clean target -> verdict_replay check verifies
    the SOLDR_VERDICTS=on fast-path without short-circuiting sibling_worktree."""
    script = dylint_acceptance.BASH
    assert 'verdicts="${5:-off}"' in script
    assert 'SOLDR_VERDICTS="$verdicts"' in script
    assert (
        "run_case verdict_record /tmp/dylint-acceptance/a "
        "/tmp/dylint-acceptance/a/target 0 on" in script
    )
    assert (
        "run_case verdict_replay /tmp/dylint-acceptance/a "
        "/tmp/dylint-acceptance/a/target 1 on" in script
    )
    assert "test ! -e /tmp/dylint-acceptance/a/target" in script


def test_parse_and_evaluate_rejects_verdict_short_circuit_on_sibling_worktree() -> None:
    """Regression for soldr#5798 (run 52297791470): if sibling_worktree is
    short-circuited by the verdict cache (hits=0, misses=0, verdict_replayed=True),
    evaluation must fail loudly pointing at SOLDR_VERDICTS=off."""
    lines = [
        "noise line",
        '{"name":"cold","wall_ms":380447,"stats_present":true,"hits":0,"misses":1,"verdict_replayed":false}',
        '{"name":"sibling_worktree","wall_ms":98,"stats_present":true,"hits":0,"misses":0,"verdict_replayed":true}',
    ]
    rows = dylint_acceptance.parse_scenario_rows(lines)
    assert [row.name for row in rows] == [
        dylint_acceptance.ScenarioName.COLD,
        dylint_acceptance.ScenarioName.SIBLING_WORKTREE,
    ]
    evaluation = dylint_acceptance.evaluate_acceptance_rows(
        rows, dylint_acceptance.AcceptanceMode.SIBLING_DIAGNOSTIC
    )
    assert not evaluation.ok
    assert evaluation.exit_code == 3
    assert evaluation.error is not None
    assert "SOLDR_VERDICTS=off" in evaluation.error


def test_evaluate_verdict_replay_requires_verdict_skip_and_zero_compiles() -> None:
    """The dedicated verdict_replay scenario must short-circuit via verdict
    replay without triggering zccache hits or misses."""
    base_lines = [
        '{"name":"cold","wall_ms":380447,"stats_present":true,"hits":0,"misses":1,"verdict_replayed":false}',
        '{"name":"warm_same_target","wall_ms":3032,"stats_present":true,"hits":0,"misses":0,"verdict_replayed":false}',
        '{"name":"warm_clean_target","wall_ms":2595,"stats_present":true,"hits":1,"misses":0,"verdict_replayed":false}',
        '{"name":"sibling_worktree","wall_ms":3365,"stats_present":true,"hits":1,"misses":0,"verdict_replayed":false}',
        '{"name":"changed_source","wall_ms":2711,"stats_present":true,"hits":0,"misses":1,"verdict_replayed":false}',
    ]
    passing = dylint_acceptance.parse_scenario_rows(
        [
            *base_lines,
            '{"name":"verdict_replay","wall_ms":98,"stats_present":true,"hits":0,"misses":0,"verdict_replayed":true}',
        ]
    )
    ok_eval = dylint_acceptance.evaluate_acceptance_rows(
        passing, dylint_acceptance.AcceptanceMode.FULL
    )
    assert ok_eval.ok
    assert ok_eval.exit_code == 0

    not_replayed = dylint_acceptance.parse_scenario_rows(
        [
            *base_lines,
            '{"name":"verdict_replay","wall_ms":2500,"stats_present":true,"hits":1,"misses":0,"verdict_replayed":false}',
        ]
    )
    bad_eval = dylint_acceptance.evaluate_acceptance_rows(
        not_replayed, dylint_acceptance.AcceptanceMode.FULL
    )
    assert not bad_eval.ok
    assert bad_eval.exit_code == 3
    assert bad_eval.error is not None
    assert "verdict replay" in bad_eval.error.lower()


def test_full_acceptance_lints_with_and_without_the_cache_at_default_parallelism() -> (
    None
):
    """soldr#5950: a workaround variable in the script would hide the bug."""
    assert "lint_dylint_acceptance.sh" in dylint_acceptance.BASH
    script = (
        Path(__file__)
        .with_name("lint_dylint_acceptance.sh")
        .read_text(encoding="utf-8")
    )
    assert "run_lint cached yes ||" in script
    assert (
        "run_lint uncached no SOLDR_CACHE_ENABLED=0 SOLDR_RUSTC_WRAPPER=none" in script
    )
    assert "export SOLDR_VERDICTS=off" in script
    assert "SOLDR_LINT_PARALLELISM=" not in script
    assert "unset SOLDR_CACHE_ENABLED SOLDR_LINT_PARALLELISM" in script
