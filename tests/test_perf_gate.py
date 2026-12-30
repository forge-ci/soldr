"""The perf/benchmark gate decides whether expensive runs fire at all.

`.github/scripts/perf_gate.py` gates two workflows (perf-matrix and
benchmark-stats, ~30-60 min a piece) and had no tests. Both ways it can be
wrong are silent:

* stuck OFF -- perf regressions stop being measured and nobody is told;
* stuck ON  -- every push to main burns an expensive runner, which is the
  exact compute waste soldr#1978 exists to remove.

The decision is a small matrix -- mode x "was there recent non-bot activity"
-- and the two modes deliberately *invert* the same signal, so a single
flipped branch is easy to introduce and impossible to notice. These tests pin
all six outcomes, plus the bot classifier the signal depends on.
"""

from __future__ import annotations

import sys
from pathlib import Path

import pytest
from conftest import load_script_module

# Use regular-file capture without an installed Python dependency.
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "src"))
from soldr import _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._process import (  # noqa: E402  # pylint: disable=wrong-import-position
    run_captured,
)

SCRIPT = Path(__file__).resolve().parents[1] / ".github" / "scripts" / "perf_gate.py"


@pytest.fixture(scope="module")
def gate():
    return load_script_module(SCRIPT, "perf_gate")


# --- the bot classifier the whole signal rests on -------------------------


@pytest.mark.parametrize(
    "email",
    [
        "github-actions[bot]@users.noreply.github.com",
        "actions@github.com",
        "noreply@github.com",
        "renovate[bot]@users.noreply.github.com",
        "dependabot[bot]@users.noreply.github.com",
        "soldr-release-bot@example.com",
        "  actions@github.com  ",  # surrounding whitespace must not defeat it
        "ACTIONS@GITHUB.COM",  # documented case-insensitive
    ],
)
def test_bot_identities_are_recognized(gate, email):
    assert gate.is_bot(email) is True, email


@pytest.mark.parametrize(
    "email",
    [
        "someone@example.com",
        "zach.vorhies@gmail.com",
        # The subtle one, called out in the script's own docstring: Claude's
        # co-author trailer. `git log --format=%ae` reports the AUTHOR, so a
        # human-authored commit with this trailer must still count as human
        # activity -- classifying it as a bot would make busy days look quiet
        # and fire perf runs during exactly the noise they avoid.
        "noreply@anthropic.com",
    ],
)
def test_human_identities_are_not_bots(gate, email):
    assert gate.is_bot(email) is False, email


# --- the decision matrix --------------------------------------------------


def _git(repo: Path, *args: str, env: "dict[str, str] | None" = None) -> str:
    full_env = {**_env.snapshot(), **(env or {})}
    return run_captured(
        ["git", *args],
        cwd=repo,
        check=True,
        capture_output=True,
        text=True,
        env=_env.child_env(full_env),
    ).stdout


def _commit(repo: Path, email: str, hours_ago: int, message: str) -> None:
    """Commit authored `hours_ago` hours in the past by `email`."""
    import time

    when = int(time.time()) - hours_ago * 3600
    (repo / "f.txt").write_text(message, encoding="utf-8")
    _git(repo, "add", "-A")
    _git(
        repo,
        "commit",
        "-q",
        "-m",
        message,
        env=_env.child_env(
            {},
            values={
                EnvKey.GIT_AUTHOR_EMAIL: email,
                EnvKey.GIT_COMMITTER_EMAIL: email,
                EnvKey.GIT_AUTHOR_DATE: f"{when} +0000",
                EnvKey.GIT_COMMITTER_DATE: f"{when} +0000",
            },
        ),
    )


def _run(
    gate, repo: Path, mode: str, tmp_path: Path, hours: int = 24
) -> "tuple[bool, str]":
    """Invoke `main()` against `repo` and read the decision back out of the
    emitted `$GITHUB_OUTPUT`, which is how the workflows consume it."""
    import os

    out = tmp_path / f"gh-output-{mode}.txt"
    out.write_text("", encoding="utf-8")
    argv = sys.argv[:]
    cwd = Path.cwd()
    _env.set_value(EnvKey.GITHUB_OUTPUT, str(out))
    sys.argv = ["perf_gate.py", "--mode", mode, "--hours", str(hours)]
    os.chdir(repo)
    try:
        assert gate.main() == 0, "the gate must always exit 0"
    finally:
        os.chdir(cwd)
        sys.argv = argv
        _env.unset(EnvKey.GITHUB_OUTPUT)

    text = out.read_text(encoding="utf-8")
    should_run = "should_run=true" in text
    reason = next(
        (
            line.split("=", 1)[1]
            for line in text.splitlines()
            if line.startswith("reason=")
        ),
        "",
    )
    return should_run, reason


def test_push_skips_during_an_active_burst(gate, repo, tmp_path):
    # A busy day already produces benchmark noise, so per-merge runs are
    # suppressed and the nightly cron captures the cumulative trend.
    _commit(repo, "human@example.com", hours_ago=2, message="recent human work")
    should_run, reason = _run(gate, repo, "push", tmp_path)
    assert should_run is False, reason
    assert "skipping perf run" in reason, reason


def test_push_runs_after_a_quiet_window(gate, repo, tmp_path):
    _commit(repo, "human@example.com", hours_ago=100, message="old human work")
    should_run, reason = _run(gate, repo, "push", tmp_path)
    assert should_run is True, reason


def test_schedule_runs_when_the_day_had_activity(gate, repo, tmp_path):
    _commit(repo, "human@example.com", hours_ago=2, message="recent human work")
    should_run, reason = _run(gate, repo, "schedule", tmp_path)
    assert should_run is True, reason


def test_schedule_skips_a_quiet_day(gate, repo, tmp_path):
    _commit(repo, "human@example.com", hours_ago=100, message="old human work")
    should_run, reason = _run(gate, repo, "schedule", tmp_path)
    assert should_run is False, reason


def test_the_two_modes_invert_the_same_signal(gate, repo, tmp_path):
    # The property that makes a flipped branch dangerous: for identical
    # history the modes must disagree. Asserting it directly means a change
    # that accidentally aligns them fails here even if each mode's own test
    # were updated to match the new behaviour.
    _commit(repo, "human@example.com", hours_ago=2, message="recent human work")
    push, _ = _run(gate, repo, "push", tmp_path)
    sched, _ = _run(gate, repo, "schedule", tmp_path)
    assert push != sched, "push and schedule must invert the same activity signal"


def test_bot_commits_do_not_count_as_activity(gate, repo, tmp_path):
    # A fresh bot commit on top of old human work must not read as a busy
    # day -- otherwise release automation pushing to main would suppress
    # every subsequent perf run.
    _commit(repo, "human@example.com", hours_ago=100, message="old human work")
    _commit(repo, "github-actions[bot]@users.noreply.github.com", 0, "bot bump")
    should_run, reason = _run(gate, repo, "push", tmp_path)
    assert should_run is True, reason
    assert "human@example.com" in reason, reason


def test_no_human_commits_at_all_biases_each_mode_safely(gate, repo, tmp_path):
    # No signal either way. Push mode calls that quiet enough to run;
    # schedule mode has nothing new to benchmark and skips.
    _commit(repo, "github-actions[bot]@users.noreply.github.com", 1, "bot only")
    push, push_reason = _run(gate, repo, "push", tmp_path)
    sched, sched_reason = _run(gate, repo, "schedule", tmp_path)
    assert push is True, push_reason
    assert sched is False, sched_reason


def test_emit_output_is_a_noop_without_github_output(gate, capsys):
    # Running the script locally (no $GITHUB_OUTPUT) must print the reason
    # and not raise -- the gate is also a human-readable diagnostic.

    _env.unset(EnvKey.GITHUB_OUTPUT)
    gate.emit_output(True, "some reason")
    assert "some reason" in capsys.readouterr().out


# --- Git history lookup failure diagnostics (soldr#5457) ------------------


def test_git_128_bad_revision_fails_with_sanitized_diagnostic_and_not_quiet_day(
    gate, repo: Path, tmp_path: Path, capsys
) -> None:
    """Git 128 bad revision must surface bounded stderr, ref, limit, depth advice,
    and repro command — never labeling a failed lookup a quiet day."""
    import os

    out = tmp_path / "gh-output-bad-ref.txt"
    summary = tmp_path / "gh-summary-bad-ref.md"
    out.write_text("", encoding="utf-8")
    summary.write_text("", encoding="utf-8")
    argv = sys.argv[:]
    cwd = Path.cwd()
    _env.set_value(EnvKey.GITHUB_OUTPUT, str(out))
    _env.set_value(EnvKey.GITHUB_STEP_SUMMARY, str(summary))
    sys.argv = [
        "perf_gate.py",
        "--mode",
        "schedule",
        "--hours",
        "24",
        "--limit",
        "200",
        "--ref",
        "refs/heads/nonexistent-5457",
        "--checkout-depth",
        "250",
    ]
    os.chdir(repo)
    try:
        rc = gate.main()
    finally:
        os.chdir(cwd)
        sys.argv = argv
        _env.unset(EnvKey.GITHUB_OUTPUT)
        _env.unset(EnvKey.GITHUB_STEP_SUMMARY)

    captured = capsys.readouterr()
    combined = captured.out + "\n" + captured.err
    summary_text = summary.read_text(encoding="utf-8")
    output_text = out.read_text(encoding="utf-8")

    assert rc == 1
    assert "should_run=false" not in output_text
    assert "quiet day" not in output_text.lower()
    assert "::error::" in captured.out
    assert "not a quiet day" in combined.lower()
    assert "refs/heads/nonexistent-5457" in combined
    assert "200" in combined
    assert "fetch-depth" in combined.lower()
    assert "250" in combined
    assert "git log -n200" in combined
    assert (
        "bad revision" in combined.lower()
        or "unknown revision" in combined.lower()
        or "ambiguous argument" in combined.lower()
    )
    assert "refs/heads/nonexistent-5457" in summary_text
    assert "fetch-depth" in summary_text.lower()
    assert "git log -n200" in summary_text


def test_git_stderr_sanitization_redacts_secrets_and_bounds_length(gate) -> None:
    raw = (
        "\x1b[31mfatal: unable to access "
        "'https://x-access-token:ghs_SuperSecretToken98765@github.com/org/repo.git/': "
        "bad revision ghp_AnotherSecretToken12345\x1b[0m\n" + ("detail-line " * 120)
    )
    sanitized = gate.sanitize_git_stderr(raw, max_chars=240)
    assert "ghs_SuperSecretToken98765" not in sanitized
    assert "ghp_AnotherSecretToken12345" not in sanitized
    assert "\x1b" not in sanitized
    assert "***" in sanitized
    assert "truncated" in sanitized
    assert len(sanitized) <= 280


def test_perf_workflows_pass_matching_checkout_depth_to_perf_gate() -> None:
    repo_root = Path(__file__).resolve().parents[1]
    for name in ("benchmark-stats.yml", "perf-matrix.yml"):
        text = (repo_root / ".github" / "workflows" / name).read_text(encoding="utf-8")
        assert "fetch-depth: 250" in text, name
        assert "--checkout-depth 250" in text, name
        assert "--limit 200" in text, name
        assert "--ref HEAD" in text, name


def test_dispatch_runs_even_without_history(gate, repo, tmp_path):
    should_run, reason = _run(gate, repo, "workflow_dispatch", tmp_path)
    assert should_run
    assert reason == "bypass: workflow_dispatch"


def test_unknown_event_cannot_schedule_benchmarks(gate):
    with pytest.raises(SystemExit) as exc:
        gate.main(["--mode", "unsupported"])
    assert exc.value.code != 0
