"""Complete failed-check logs survive the bounded console tail (soldr#3564).

The gate captures a check's output in a temporary file, prints only the last
`LOG_EXCERPT.tail_chars` characters when the check fails, and discards the capture.
The head of a long failure -- the failing assertions of a 3,500-test nextest
run, exactly the evidence needed to triage it -- was gone before anyone could
read it, and the outer `ci-lint` lane log, which receives only what this
prints, could not recover it either.

These tests pin the fix: the complete output lands in a durable file under
the resolved git directory, the exact path is echoed on failure, the console
stays bounded, and the exit code is unchanged. The log location is resolved
through `git rev-parse --git-dir`, so a linked worktree (where `.git` is a
file) gets its own correct, owned directory, and a tree with no git directory
at all degrades to a warning instead of a crash.
"""

from __future__ import annotations

import asyncio
import sys
import threading
from collections.abc import Awaitable, Callable
from dataclasses import replace
from pathlib import Path

import pytest
from conftest import git

ROOT = Path(__file__).resolve().parent.parent
# One module object shared with every test that imports `local_gate`: a second
# copy would have its own `checks` default, which the refusal guard compares by identity.
for _p in (ROOT / "ci",):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))  # pyright: ignore[reportSysPathMutation]

import local_gate as gate  # noqa: E402  # pylint: disable=wrong-import-position

# The marker sits at the HEAD of the fake child's output: a "durable" log
# that kept only the tail would drop it while the bounded-console assertions
# still passed -- which is exactly the loss soldr#3564 reported.
MARKER = "FAIL_MARKER: the assertion detail that used to be lost"
TAIL_CHARS = 20000
HEAD_CHARS = 40000

# The marker is assembled at runtime so it never appears in the child's
# command line: `main` echoes `$ <argv>`, and a literal marker there would
# make the "not in the console" assertion fail for the wrong reason.
_FAILING_CHILD = (
    "import sys\n"
    'm = "FAIL" + "_MARKER: the assertion detail that used to be lost"\n'
    "sys.stdout.write(m + chr(10))\n"
    f"sys.stdout.write('x' * {HEAD_CHARS} + chr(10))\n"
    "sys.exit(3)\n"
)
_PASSING_CHILD = (
    "import sys\nsys.stdout.write('quiet success detail' + chr(10))\nsys.exit(0)\n"
)


def _deps(**changes: object) -> gate.LocalGateDeps:
    """The real collaborators with the named ones replaced by fakes."""
    return replace(gate.LocalGateDeps(), **changes)


def _stub_checks(*items: gate.Check) -> Callable[[str | None], list[gate.Check]]:
    def _checks(_base_ref: str | None = None) -> list[gate.Check]:
        return list(items)

    return _checks


def _git_dir_at(path: Path | None) -> Callable[[Path], Awaitable[Path | None]]:
    async def _probe(_root: Path) -> Path | None:
        return path

    return _probe


@pytest.fixture(autouse=True)
def _scrub_ambient_ci_env(monkeypatch: pytest.MonkeyPatch) -> None:
    """Keep local_gate unit tests isolated from ambient GitHub Actions env
    (e.g. `GITHUB_EVENT_NAME=merge_group` in merge-queue runs)."""
    for key in (
        "GITHUB_EVENT_NAME",
        "GITHUB_EVENT_PATH",
        "GITHUB_BASE_REF",
        "BASE_SHA",
        "SOLDR_SIGNED_MAIN_LINT",
        "SOLDR_HOSTED_LINT_ATTESTATION",
    ):
        monkeypatch.delenv(key, raising=False)


def _failing_check(
    name: str = "fake failing check", *, nonce: bool = False
) -> gate.Check:
    return gate.Check(
        name,
        (sys.executable, "-c", _FAILING_CHILD),
        gate.Lane.GUARDS,
        tree_nonce=nonce,
    )


def _no_temp_dir(_prefix: str) -> str:
    raise OSError("simulated unwritable temp directory")


def _disk_full(_path: Path, _text: str) -> None:
    raise OSError("disk full (ENOSPC)")


def test_failed_check_persists_complete_output_and_prints_a_bounded_tail(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    git_dir = tmp_path / ".git"
    git_dir.mkdir()
    deps = _deps(
        git_dir=_git_dir_at(git_dir), checks_for=_stub_checks(_failing_check())
    )

    code = gate.main([], deps=deps)

    captured = capsys.readouterr()
    out = captured.out
    assert code == 1  # exit behavior is unchanged
    assert gate.LOG_EXCERPT.tail_chars == TAIL_CHARS
    logs = sorted((git_dir / "local-gate" / "logs").rglob("*.log"))
    assert len(logs) == 1  # one durable file for the one failed check
    assert str(logs[0]) in out  # the exact path is echoed
    body = logs[0].read_text(encoding="utf-8")
    assert MARKER in body  # the head of the output survives...
    assert "x" * HEAD_CHARS in body  # ...completely
    assert MARKER not in out  # the console shows a tail, not the head
    assert "x" * TAIL_CHARS in out
    assert "x" * (TAIL_CHARS + 1) not in out  # ...and it stays bounded
    assert "last 20000 of" in out  # the truncation is labeled, not silent


def test_each_run_gets_its_own_log_directory(tmp_path: Path) -> None:
    git_dir = tmp_path / ".git"
    git_dir.mkdir()
    deps = _deps(git_dir=_git_dir_at(git_dir))

    first = gate.prepare_log_dir(deps)
    second = gate.prepare_log_dir(deps)

    assert first is not None and second is not None
    assert first != second  # parallel gate runs cannot share a file path
    assert first.parent == second.parent == git_dir / "local-gate" / "logs"
    assert first.is_dir() and second.is_dir()


def test_git_dir_resolves_in_a_clone_and_a_linked_worktree(
    repo: Path, tmp_path: Path
) -> None:
    git(repo, "commit", "-q", "--allow-empty", "-m", "base")
    assert asyncio.run(gate._git_dir_async(repo)) == (repo / ".git").resolve()

    linked = tmp_path / "linked"
    git(repo, "worktree", "add", "-q", "-b", "gate-log-wt", str(linked))
    assert (linked / ".git").is_file()  # the shape path arithmetic gets wrong

    linked_git_dir = asyncio.run(gate._git_dir_async(linked))
    assert linked_git_dir is not None and linked_git_dir.is_dir()
    assert linked_git_dir != (repo / ".git").resolve()
    assert linked.name in linked_git_dir.parts  # .git/worktrees/<name>: per-worktree

    log_dir = gate.prepare_log_dir(_deps(root=linked))
    assert log_dir is not None
    assert log_dir.is_relative_to(linked_git_dir)
    probe = log_dir / "owned.log"
    probe.write_text("durable\n", encoding="utf-8")
    assert probe.read_text(encoding="utf-8") == "durable\n"


def test_a_missing_git_dir_degrades_to_a_temp_log_dir(
    tmp_path: Path, capsys: pytest.CaptureFixture[str], monkeypatch: pytest.MonkeyPatch
) -> None:
    plain = tmp_path / "plain"
    plain.mkdir()
    # GIT_DIR points nowhere, so the answer does not depend on whether some
    # ancestor of the temp directory happens to be a repository.
    monkeypatch.setenv("GIT_DIR", str(tmp_path / "no-such-git-dir"))

    log_dir = gate.prepare_log_dir(_deps(root=plain))

    err = capsys.readouterr().err
    assert log_dir is not None and log_dir.is_dir()
    assert "warning" in err
    assert log_dir.name.startswith("soldr-local-gate-logs-")
    # still durable: a failed check can write its complete output there
    probe = log_dir / "probe.log"
    probe.write_text("kept\n", encoding="utf-8")
    assert probe.read_text(encoding="utf-8") == "kept\n"


def test_an_unwritable_log_location_does_not_crash_the_gate(
    capsys: pytest.CaptureFixture[str],
) -> None:
    deps = _deps(
        git_dir=_git_dir_at(None),
        make_temp_dir=_no_temp_dir,
        checks_for=_stub_checks(_failing_check()),
    )

    code = gate.main([], deps=deps)

    captured = capsys.readouterr()
    assert code == 1  # the failure still fails, with or without a log
    assert "FAIL: fake failing check" in captured.out
    assert "full log: unavailable" in captured.out
    assert "simulated unwritable temp directory" in captured.out
    assert MARKER in captured.out  # first-line sentinel survives when log save fails
    assert "x" * TAIL_CHARS in captured.out  # the bounded tail still prints
    assert "the complete output is in the full log above" not in captured.out
    assert "failed: fake failing check" in captured.out
    assert len(captured.out) < HEAD_CHARS  # console output remains bounded
    assert "warning" in captured.err


def test_unwritable_log_preserves_middle_actionable_diagnostic_and_write_error(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    """soldr#5453: when saving fails on verbose output whose first actionable error
    is buried after a noisy preamble, keep head, first actionable diagnostic, tail,
    command, and write error without pointing to a missing log path."""
    git_dir = tmp_path / ".git"
    git_dir.mkdir()

    sentinel = "FIRST_LINE_SENTINEL: build started"
    buried_err = "error[E0308]: mismatched types in crates/soldr-cli/src/main.rs:42"
    verbose_child = (
        "import sys\n"
        f"sys.stdout.write({sentinel!r} + '\\n')\n"
        "sys.stdout.write(('preamble line\\n') * 500)\n"
        f"sys.stdout.write({buried_err!r} + '\\n')\n"
        f"sys.stdout.write('z' * {HEAD_CHARS} + '\\n')\n"
        "sys.exit(2)\n"
    )
    check = gate.Check(
        "verbose failing check",
        (sys.executable, "-c", verbose_child),
        gate.Lane.GUARDS,
    )
    deps = _deps(
        git_dir=_git_dir_at(git_dir),
        checks_for=_stub_checks(check),
        write_text=_disk_full,
    )

    code = gate.main([], deps=deps)

    captured = capsys.readouterr()
    assert code == 1
    assert "full log: unavailable" in captured.out
    assert "disk full (ENOSPC)" in captured.out
    assert sentinel in captured.out
    assert buried_err in captured.out
    assert "z" * TAIL_CHARS in captured.out
    assert "the complete output is in the full log above" not in captured.out
    assert "verbose failing check" in captured.out
    assert "disk full (ENOSPC)" in captured.err


def test_hosted_attestation_notice_surfaces_rejected_receipts_and_redacts_secrets(
    tmp_path: Path, capsys: pytest.CaptureFixture[str], monkeypatch: pytest.MonkeyPatch
) -> None:
    """soldr#5453: hosted lint fallback warning & summary include revision,
    rejected gate details, fallback, and regenerate command, with no raw receipts."""
    summary_file = tmp_path / "summary.md"
    runner_temp = tmp_path / "runner-temp"
    reason_file = runner_temp / "soldr-hosted-lint" / "owner-attestation-reason.txt"
    reason_file.parent.mkdir(parents=True)
    head_sha = "1234567890abcdef1234567890abcdef12345678"
    reason_file.write_text(
        "rejected 2 receipt(s) on 1234567890ab (base fedcba098765): "
        "rust/x86_64-unknown-linux-gnu/clippy (bad-stamp), "
        "python/all/ruff-check (missing); "
        'Ci-Attestation: {"stamp":"0123456789abcdef0123456789abcdef","sig":"secret"} '
        "ghp_superSecretToken123456\n",
        encoding="utf-8",
    )
    monkeypatch.setenv("SOLDR_HOSTED_LINT_ATTESTATION", "true")
    monkeypatch.setenv("GITHUB_SHA", head_sha)
    monkeypatch.setenv("RUNNER_TEMP", str(runner_temp))
    monkeypatch.setenv("GITHUB_STEP_SUMMARY", str(summary_file))
    passing = gate.Check(
        "passing py-static check",
        (sys.executable, "-c", _PASSING_CHILD),
        gate.Lane.PY_STATIC,
    )
    deps = _deps(checks_for=_stub_checks(passing))

    code = gate.main(["--lane", "lint"], deps=deps)

    out = capsys.readouterr().out
    summary = summary_file.read_text(encoding="utf-8")
    assert code == 0
    for text in (out, summary):
        assert "UNATTESTED: running hosted soldr lint" in text
        assert "1234567890ab" in text
        assert "rust/x86_64-unknown-linux-gnu/clippy (bad-stamp)" in text
        assert "python/all/ruff-check (missing)" in text
        assert "hosted soldr lint" in text
        assert "./push" in text
        assert "0123456789abcdef0123456789abcdef" not in text
        assert "ghp_superSecretToken123456" not in text
        assert '"stamp"' not in text
    assert "::warning::UNATTESTED: running hosted soldr lint" in out


def test_a_nonce_proof_failure_persists_its_provenance(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    git_dir = tmp_path / ".git"
    git_dir.mkdir()
    # Runs, exits clean, never echoes the nonce: `_run` rewrites this into a
    # failure whose added provenance must reach the durable log as well.
    # zackees/ci.yml#414: a missing echo is NOT another worktree's blame --
    # the verdict names the exit code, suggests a rerun, and must never carry
    # the destructive "stop the other session's container" advice.
    child = "import sys\nsys.exit(0)\n"
    check = gate.Check(
        "fake nonce check",
        (sys.executable, "-c", child),
        gate.Lane.TESTS,
        tree_nonce=True,
    )
    # the nonce file lands in the throwaway tree
    deps = _deps(
        root=tmp_path,
        git_dir=_git_dir_at(git_dir),
        checks_for=_stub_checks(check),
    )

    code = gate.main([], deps=deps)

    out = capsys.readouterr().out
    assert code == 1  # the proof failure is a failure, as before
    logs = sorted((git_dir / "local-gate" / "logs").rglob("*.log"))
    assert len(logs) == 1
    assert str(logs[0]) in out
    body = logs[0].read_text(encoding="utf-8")
    assert (
        "exited 0 without echoing a nonce" in body
    )  # the #414 rewrite reaches the log...
    assert gate.NONCE_MARKER in body  # ...with its expected/seen provenance
    assert "zackees/ci.yml#414" in body
    assert "Stop or remove" not in body, (
        "no-echo must never blame another worktree's container"
    )
    assert not (tmp_path / gate.NONCE_FILE).exists()  # nonce cleanup unchanged


def test_a_different_nonce_keeps_the_other_worktree_blame(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    """zackees/ci.yml#414: ONLY a runner that echoed a different nonce gets
    the wrong-worktree verdict with its (destructive, and here correct)
    container advice."""

    git_dir = tmp_path / ".git"
    git_dir.mkdir()
    child = f"print({gate.NONCE_MARKER!r} + '{'0' * 32}')\n"
    check = gate.Check(
        "fake other-tree check",
        (sys.executable, "-c", child),
        gate.Lane.TESTS,
        tree_nonce=True,
    )
    deps = _deps(
        root=tmp_path,
        git_dir=_git_dir_at(git_dir),
        checks_for=_stub_checks(check),
    )

    assert gate.main([], deps=deps) == 1
    body = sorted((git_dir / "local-gate" / "logs").rglob("*.log"))[0].read_text(
        encoding="utf-8"
    )
    assert "proved a DIFFERENT worktree" in body
    assert "not redirected to another checkout" in body  # host-run advice


def test_a_failed_runner_reports_its_exit_code_and_suggests_a_rerun(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    """zackees/ci.yml#414: the soldr 2026-10-22 case -- bosn setup died
    (reaped Docker output) before any test ran, no nonce was ever echoed,
    and the old verdict told the operator to destroy a peer's container.
    Now: exit code, rerun, explicitly not another worktree."""

    git_dir = tmp_path / ".git"
    git_dir.mkdir()
    child = "import sys\nprint('bosn run: ensure of stack cook failed (job 602)')\nsys.exit(2)\n"
    check = gate.Check(
        "fake dying runner",
        (sys.executable, "-c", child),
        gate.Lane.TESTS,
        tree_nonce=True,
    )
    deps = _deps(
        root=tmp_path,
        git_dir=_git_dir_at(git_dir),
        checks_for=_stub_checks(check),
    )

    assert gate.main([], deps=deps) == 1
    capsys.readouterr()
    body = sorted((git_dir / "local-gate" / "logs").rglob("*.log"))[0].read_text(
        encoding="utf-8"
    )
    assert "failed with exit 2" in body
    assert "Rerun" in body
    assert "not evidence of another worktree" in body
    assert "Stop or remove" not in body
    assert (
        "bosn run: ensure of stack cook failed" in body
    )  # the runner's own error stays first


def test_successful_checks_write_no_logs_and_stay_concise(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    git_dir = tmp_path / ".git"
    git_dir.mkdir()
    check = gate.Check(
        "fake passing check",
        (sys.executable, "-c", _PASSING_CHILD),
        gate.Lane.GUARDS,
    )
    deps = _deps(git_dir=_git_dir_at(git_dir), checks_for=_stub_checks(check))

    code = gate.main([], deps=deps)

    out = capsys.readouterr().out
    assert code == 0
    assert "ok" in out
    assert "quiet success detail" not in out  # successful output stays off the console
    assert "full log" not in out
    assert not (git_dir / "local-gate").exists()  # no log machinery runs at all


def test_cli_base_ref_is_accepted_and_forwarded(
    capsys: pytest.CaptureFixture[str],
) -> None:
    """`soldr lint attest-plan` passes `--base-ref <sha>` to `ci/local_gate.py`."""
    base_sha = "0123456789abcdef0123456789abcdef01234567"
    code = gate.main(["--lane", "guards", "--base-ref", base_sha, "--list"])

    out = capsys.readouterr().out
    assert code == 0
    assert f"--base-ref {base_sha}" in out


def test_merge_group_retains_loc_ceiling_and_diff_ratchets(
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
) -> None:
    """soldr#5554: merge_group must never silently drop loc_ceiling,
    loc_ratchet, or swallowed_stdio_ratchet even when BASE_SHA is unset."""
    monkeypatch.setenv("GITHUB_EVENT_NAME", "merge_group")
    monkeypatch.delenv("BASE_SHA", raising=False)
    monkeypatch.delenv("GITHUB_EVENT_PATH", raising=False)
    monkeypatch.delenv("SOLDR_SIGNED_MAIN_LINT", raising=False)
    monkeypatch.delenv("SOLDR_HOSTED_LINT_ATTESTATION", raising=False)

    code = gate.main(["--lane", "lint", "--list"])

    out = capsys.readouterr().out
    assert code == 0
    assert "loc_ceiling.py" in out
    assert "loc_ratchet.py --base-ref " in out
    assert "swallowed_stdio_ratchet.py --base-ref " in out
    assert "dynamic_attribute_lint.py --base-ref " in out
    assert "check_base_sha_script_compat.py --base-ref " in out


def test_merge_group_threads_base_sha_from_env_and_event_payload(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
) -> None:
    """soldr#5554: merge_group resolves BASE_SHA first, then GITHUB_EVENT_PATH."""
    monkeypatch.setenv("GITHUB_EVENT_NAME", "merge_group")
    monkeypatch.delenv("SOLDR_SIGNED_MAIN_LINT", raising=False)
    monkeypatch.delenv("SOLDR_HOSTED_LINT_ATTESTATION", raising=False)

    env_sha = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    payload_sha = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
    event_file = tmp_path / "event.json"
    event_file.write_text(
        f'{{"merge_group": {{"base_sha": "{payload_sha}"}}}}\n',
        encoding="utf-8",
    )
    monkeypatch.setenv("GITHUB_EVENT_PATH", str(event_file))
    monkeypatch.setenv("BASE_SHA", env_sha)

    assert gate.main(["--lane", "lint", "--list"]) == 0
    out_env = capsys.readouterr().out
    assert f"loc_ratchet.py --base-ref {env_sha}" in out_env
    assert f"swallowed_stdio_ratchet.py --base-ref {env_sha}" in out_env
    assert f"check_base_sha_script_compat.py --base-ref {env_sha}" in out_env

    monkeypatch.delenv("BASE_SHA", raising=False)
    assert gate.main(["--lane", "lint", "--list"]) == 0
    out_payload = capsys.readouterr().out
    assert f"loc_ratchet.py --base-ref {payload_sha}" in out_payload
    assert f"swallowed_stdio_ratchet.py --base-ref {payload_sha}" in out_payload


def test_loc_ceiling_runs_on_non_pr_events_without_base_ref(
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
) -> None:
    """soldr#5554: loc_ceiling.py is an absolute whole-tree check (not needs_base)
    and stays selected even on workflow_dispatch / schedule without a base ref."""
    monkeypatch.setenv("GITHUB_EVENT_NAME", "workflow_dispatch")
    monkeypatch.delenv("BASE_SHA", raising=False)
    monkeypatch.delenv("SOLDR_SIGNED_MAIN_LINT", raising=False)
    monkeypatch.delenv("SOLDR_HOSTED_LINT_ATTESTATION", raising=False)

    assert gate.main(["--lane", "lint", "--list"]) == 0
    out = capsys.readouterr().out
    assert "loc_ceiling.py" in out
    assert "loc_ratchet.py" not in out
    assert "swallowed_stdio_ratchet.py" not in out


def test_python_and_ci_lints_use_soldr() -> None:
    all_checks = {c.name: c.argv for c in gate.checks()}
    assert all_checks["Python lint"] == ("soldr", "lint", "--just-python", "--check")
    assert not any(
        tool in argv
        for argv in all_checks.values()
        for tool in ("ruff", "pyrighter", "basedpyright")
    )
    py_policy = all_checks["Python policy ratchet (PY-002..PY-005)"]
    gate_mirror = all_checks["Local gate mirrors the remote quick gate (GATE-001/002)"]
    assert py_policy == ("soldr", "lint", "--only", "py-policy")
    assert gate_mirror == ("soldr", "lint", "--only", "ci-lint")


def test_merge_group_passes_resolved_base_ref_into_checks_and_runs_cleanly(
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Under `GITHUB_EVENT_NAME=merge_group` with `GITHUB_BASE_REF` and
    `BASE_SHA` unset, `lint_base` still resolves a base ref and calls
    `checks(base_ref)` with one positional argument."""
    git_dir = tmp_path / ".git"
    git_dir.mkdir()
    monkeypatch.setenv("GITHUB_EVENT_NAME", "merge_group")

    seen_base_refs: list[str | None] = []
    passing = gate.Check(
        "merge-group passing check",
        (sys.executable, "-c", _PASSING_CHILD),
        gate.Lane.GUARDS,
    )

    def _recording_checks(base_ref: str | None = None) -> list[gate.Check]:
        seen_base_refs.append(base_ref)
        return [passing]

    deps = _deps(git_dir=_git_dir_at(git_dir), checks_for=_recording_checks)

    code = gate.main([], deps=deps)

    out = capsys.readouterr().out
    assert code == 0
    assert len(seen_base_refs) == 1
    assert seen_base_refs[0] is not None and seen_base_refs[0] != ""
    assert "merge-group passing check" in out


def test_signed_main_lint_forwards_base_ref_to_push_rust_lint(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
) -> None:
    """forge-ci/soldr#5798 Item #13: on push to main (SOLDR_SIGNED_MAIN_LINT=true),
    local_gate forwards the resolved base ref (push.before or HEAD^) to
    ci/push_rust_lint.py so cross-target Dylint skips on non-platform commits."""
    monkeypatch.delenv("BASE_SHA", raising=False)
    monkeypatch.setenv("GITHUB_EVENT_NAME", "push")
    monkeypatch.setenv("SOLDR_SIGNED_MAIN_LINT", "true")

    # Default fallback resolves HEAD^ and forwards --base-ref to push_rust_lint.py.
    code = gate.main(["--lane", "lint", "--list"])
    out = capsys.readouterr().out
    assert code == 0
    parent_sha = git(ROOT, "rev-parse", "HEAD^").strip()
    assert f"ci/push_rust_lint.py --base-ref {parent_sha}" in out

    # Multi-commit push: valid ancestor `before` in GITHUB_EVENT_PATH wins over HEAD^.
    grandparent_sha = git(ROOT, "rev-parse", "HEAD~2").strip()
    event_file = tmp_path / "push-event.json"
    event_file.write_text(f'{{"before": "{grandparent_sha}"}}\n', encoding="utf-8")
    monkeypatch.setenv("GITHUB_EVENT_PATH", str(event_file))
    assert gate.main(["--lane", "lint", "--list"]) == 0
    out_before = capsys.readouterr().out
    assert f"ci/push_rust_lint.py --base-ref {grandparent_sha}" in out_before

    # All-zeros `before` (new branch / force-create) falls back safely to HEAD^.
    event_file.write_text(f'{{"before": "{"0" * 40}"}}\n', encoding="utf-8")
    assert gate.main(["--lane", "lint", "--list"]) == 0
    out_zeros = capsys.readouterr().out
    assert f"ci/push_rust_lint.py --base-ref {parent_sha}" in out_zeros


def test_exclusive_check_prints_concise_push_rust_lint_summary_on_pass(
    capsys: pytest.CaptureFixture[str],
) -> None:
    """forge-ci/soldr#5798 Item #13: passing exclusive checks echo concise
    per-target timing/skip summaries from push_rust_lint.py instead of hiding
    a 20-minute black box behind one `ok` line."""
    check = gate.Check(
        "Clippy and Dylint for all declared targets",
        ("uv", "run", "python", "ci/push_rust_lint.py"),
        gate.Lane.RUST,
        exclusive=True,
    )
    output = "\n".join(
        [
            "cross dylint: SKIPPED (soldr#3787) -- changes touch only ['soldr-cli'] [skipped 7 check(s)]",
            "push_rust_lint: running 9 check(s) with concurrency=4, max_cross_targets=4, max_dylint=2, prune_targets=True",
            "clippy x86_64-unknown-linux-gnu: starting",
            "   Compiling noisy-crate v0.1.0",
            "clippy x86_64-unknown-linux-gnu: exit 0 in 18.40s",
            "dylint x86_64-unknown-linux-gnu: exit 0 in 31.20s",
        ]
    )

    def _canned_run(c: gate.Check, _deps: gate.LocalGateDeps) -> gate.Result:
        return gate.Result(c, 0, 49.6, output)

    results: list[gate.Result] = []
    gate._run_exclusive_checks([check], results, _deps(run_check=_canned_run))
    printed = capsys.readouterr().out
    assert "cross dylint: SKIPPED (soldr#3787)" in printed
    assert "push_rust_lint: running 9 check(s)" in printed
    assert "clippy x86_64-unknown-linux-gnu: exit 0 in 18.40s" in printed
    assert "dylint x86_64-unknown-linux-gnu: exit 0 in 31.20s" in printed
    assert "Compiling noisy-crate" not in printed


def test_merge_group_fallback_only_checks_host(
    monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    monkeypatch.setenv("GITHUB_EVENT_NAME", "merge_group")
    assert (
        gate.main(["--lane", "lint", "--rust-lint-scope", "full_cross", "--list"]) == 0
    )
    out = capsys.readouterr().out
    assert (
        "soldr lint --just-rust --check --host-only --only clippy --only dylint" in out
    )
    assert "--cross-dylint" not in out
    assert "ci/push_rust_lint.py" not in out


def test_hosted_rust_proof_is_cross_target_and_signed_main_uses_base_sha(
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
) -> None:
    """GEN-043g: hosted proof covers all targets even with a narrow hint and signed
    main lint prefers BASE_SHA (from CiPlan.diff_base_sha) before HEAD^."""
    base_sha = "c" * 40
    monkeypatch.setenv("SOLDR_SIGNED_MAIN_LINT", "true")
    monkeypatch.setenv("BASE_SHA", base_sha)
    assert (
        gate.main(["--lane", "lint", "--rust-lint-scope", "host_only", "--list"]) == 0
    )
    out = capsys.readouterr().out
    assert (
        "soldr lint --just-rust --check --cross-dylint --only clippy --only dylint"
        in out
    )
    assert "ci/push_rust_lint.py" not in out
    assert f"loc_ratchet.py --base-ref {base_sha}" in out


def test_policy_selector_and_guards_use_the_repo_pin() -> None:
    checks = gate.checks()
    policy = gate._select_lane_checks(
        checks, gate.parse_lane_selector("py-policy"), include_rust=False
    )
    assert len(policy) == 1
    assert policy[0].argv == ("soldr", "lint", "--only", "py-policy")
    entry = next(check for check in checks if "lint-entrypoint" in check.argv)
    assert entry.lane is gate.Lane.GUARDS
    for check in checks:
        if check.lane in (gate.Lane.GUARDS, gate.Lane.PY_STATIC) and check.argv[:2] == (
            "soldr",
            "lint",
        ):
            assert check.launches_soldr, check.name
    assert entry.argv[:-1] == (
        "soldr",
        "lint",
        "--only",
        "lint-entrypoint",
        "--base-ref",
    )


def test_attestation_guards_cover_step_five_without_repeating_hosted_policy() -> None:
    available = gate.checks()
    policy = ("soldr", "ci-test", "--stage", "policy")
    for selector in (gate.Lane.GUARDS, gate.LaneSelector.ATTEST_GUARDS):
        selected = gate._select_lane_checks(available, selector, include_rust=False)
        assert [c.argv for c in selected].count(policy) == 1
        pinned = [c for c in selected if c.name == gate.PINNED_GATE_NAME]
        # The current attest-plan has its own pinned CI step. A legacy
        # plan must still cover that check through the guard script.
        assert len(pinned) == (1 if selector is gate.Lane.GUARDS else 0)
    hosted = gate._select_lane_checks(
        available, gate.LaneSelector.LINT, include_rust=False
    )
    assert all(c.argv != policy for c in hosted)


@pytest.mark.parametrize("planned", [True, False])
def test_hosted_proof_follows_the_same_plan_as_driver_setup(
    monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str], planned: bool
) -> None:
    for key in ("SOLDR_HOSTED_LINT_ATTESTATION", "SOLDR_SIGNED_MAIN_LINT"):
        monkeypatch.delenv(key, raising=False)
    assert (
        gate.main(
            [
                "--lane",
                "lint",
                "--rust-lint-scope",
                "full_cross",
                "--compile-proof",
                str(planned).lower(),
                "--list",
            ]
        )
        == 0
    )
    out = capsys.readouterr().out
    assert ("--only clippy --only dylint" in out) is planned
    assert ("soldr lint --just-rust --check --host-only --only fmt" in out) is planned


@pytest.mark.parametrize("failure", [None, "Python tests", gate._SDIST_CHECK])
def test_python_package_runs_both_checks_together_and_propagates_failure(
    tmp_path: Path, failure: str | None
) -> None:
    rendezvous = threading.Barrier(2, timeout=5)
    expected = {
        check.name: check.argv
        for check in gate.checks()
        if check.lane is gate.Lane.PYTHON_TESTS or check.name == gate._SDIST_CHECK
    }
    assert set(expected) == {"Python tests", gate._SDIST_CHECK}
    seen: list[str] = []

    def run(check: gate.Check, _deps: gate.LocalGateDeps) -> gate.Result:
        assert check.argv == expected[check.name]
        seen.append(check.name)
        rendezvous.wait()
        return gate.Result(check, int(check.name == failure), 0.1, "")

    deps = _deps(run_check=run, git_dir=_git_dir_at(tmp_path))
    result = gate.main(["--lane", "python-package", "--jobs", "2"], deps=deps)
    assert result == int(failure is not None)
    assert sorted(seen) == sorted(expected)


@pytest.mark.parametrize("missing", ["Python tests", gate._SDIST_CHECK])
def test_python_package_rejects_missing_coverage(missing: str) -> None:
    remaining = [check for check in gate.checks() if check.name != missing]
    with pytest.raises(ValueError, match="requires PyZest and one sdist check"):
        gate._select_lane_checks(
            remaining, gate.LaneSelector.PYTHON_PACKAGE, include_rust=False
        )


@pytest.mark.parametrize("include_rust", [False, True])
def test_sdist_runs_in_proof_and_python_fallback_not_hosted_lint(
    include_rust: bool,
) -> None:
    available = gate.checks()
    guards = gate._select_lane_checks(
        available, gate.Lane.GUARDS, include_rust=include_rust
    )
    packaging = [c for c in guards if c.name == gate._SDIST_CHECK]
    assert len(packaging) == 1
    lint = gate._select_lane_checks(
        available, gate.LaneSelector.LINT, include_rust=include_rust
    )
    assert packaging[0] not in lint
    assert {c.name for c in guards if c not in lint and c not in packaging} == {
        gate.DEPENDENCY_POLICY_NAME
    }


@pytest.mark.parametrize("planned", ["true", "false"])
def test_split_lint_preserves_hosted_checks(
    capsys: pytest.CaptureFixture[str], planned: str
) -> None:
    def checks(*options: str) -> list[str]:
        args = ["--lane", "lint", "--rust-lint-scope", "full_cross"]
        assert gate.main([*args, "--compile-proof", planned, "--list", *options]) == 0
        return capsys.readouterr().out.splitlines()

    combined = checks()
    python = checks("--just-python")
    rust = checks("--just-rust")
    assert python and set(python).isdisjoint(rust)
    assert sorted(python + rust) == sorted(combined)
    with pytest.raises(SystemExit):
        checks("--just-python", "--just-rust")


def test_a_test_can_never_launch_the_real_gate() -> None:
    """The command is harmless, so even a broken guard starts nothing here."""
    harmless = gate.Check("harmless", (sys.executable, "-c", "pass"), gate.Lane.GUARDS)
    with pytest.raises(RuntimeError, match="tried to run the real local gate"):
        gate._run(harmless, gate.LocalGateDeps())
