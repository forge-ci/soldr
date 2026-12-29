"""The CI log index must name every log without printing any of them.

Guards `.github/scripts/index_build_logs.py`, which replaced two steps that
dumped whole compile journals into the job console (soldr#2493 follow-up). The
regression this locks down is twofold: contents must never reach stdout, and
the three log families that live *outside* a `logs/` directory -- archived
compile journals, spawn logs, and the broker bringup timings -- must still be
discovered.
"""

from __future__ import annotations

from pathlib import Path

import pytest
from conftest import load_script_module

SCRIPT = (
    Path(__file__).resolve().parents[1] / ".github" / "scripts" / "index_build_logs.py"
)


@pytest.fixture(scope="module")
def indexer():
    return load_script_module(SCRIPT)


def test_indexes_logs_outside_a_logs_directory(indexer, tmp_path):
    """The paths that were silently missing before must be discovered."""
    (tmp_path / "logs" / "builds").mkdir(parents=True)
    (tmp_path / "logs" / "builds" / "build.xml").write_text(
        "<build/>", encoding="utf-8"
    )
    (tmp_path / "cache" / "zccache" / "history" / "17").mkdir(parents=True)
    (
        tmp_path / "cache" / "zccache" / "history" / "17" / "compile_journal.jsonl"
    ).write_text('{"unit":"a"}\n', encoding="utf-8")
    (tmp_path / "broker").mkdir()
    (tmp_path / "broker" / "broker-spawn.log").write_text("bound\n", encoding="utf-8")
    (tmp_path / "broker" / "broker-bringup.jsonl").write_text(
        '{"phase":"bind"}\n', encoding="utf-8"
    )

    found = {path.name for path in indexer.discover(tmp_path)}
    assert found == {
        "build.xml",
        "compile_journal.jsonl",
        "broker-spawn.log",
        "broker-bringup.jsonl",
    }


def test_index_never_prints_file_contents(indexer, tmp_path):
    """The whole point: names and sizes, not bodies."""
    (tmp_path / "logs").mkdir()
    (tmp_path / "logs" / "compile_journal.jsonl").write_text(
        '{"secret_unit":"must-not-be-printed"}\n', encoding="utf-8"
    )

    rendered = indexer.render([tmp_path], "build-logs-linux")
    assert "compile_journal.jsonl" in rendered
    assert "must-not-be-printed" not in rendered
    assert "build-logs-linux" in rendered


def test_missing_root_is_reported_not_fatal(indexer, tmp_path):
    """`if: always()` steps run on lanes that never created a soldr home."""
    rendered = indexer.render([tmp_path / "absent"], None)
    assert "(none)" in rendered
    assert indexer.main(["--root", str(tmp_path / "absent")]) == 0


def test_build_state_directories_are_not_walked(indexer, tmp_path):
    """Indexing must not degrade into a listing of installed toolchains."""
    (tmp_path / "toolchains" / "1.95.0").mkdir(parents=True)
    (tmp_path / "toolchains" / "1.95.0" / "manifest.json").write_text(
        "{}", encoding="utf-8"
    )
    (tmp_path / "logs").mkdir()
    (tmp_path / "logs" / "build.xml").write_text("<build/>", encoding="utf-8")

    found = {path.name for path in indexer.discover(tmp_path)}
    assert found == {"build.xml"}


def test_prune_stale_removes_previous_run_history_and_xml_keeps_current(
    indexer, tmp_path
):
    """soldr#5798: persistent Dell slots accumulate 1+ GB of old zccache
    compile journals and build XMLs across runs. `--prune-stale --since-file`
    must delete prior-run history dirs and XML logs while preserving everything
    written during the current run and never touching `daemon-state`."""
    import os

    since_file = tmp_path / "zccache-unit-restored-at"
    since_file.write_text("", encoding="utf-8")
    now = 1_700_000_000.0
    os.utime(since_file, (now, now))

    root = tmp_path / "host-ci"
    old_hist = root / "cache" / "zccache" / "history" / "1001"
    cur_hist = root / "cache" / "zccache" / "history" / "1002"
    daemon_state = root / "cache" / "zccache" / "daemon-state"
    builds_dir = root / "logs" / "builds"
    for d in (old_hist, cur_hist, daemon_state, builds_dir):
        d.mkdir(parents=True)

    old_journal = old_hist / "compile_journal.jsonl"
    old_journal.write_text('{"old":1}\n' * 100, encoding="utf-8")
    os.utime(old_journal, (now - 600, now - 600))
    os.utime(old_hist, (now - 600, now - 600))

    cur_journal = cur_hist / "compile_journal.jsonl"
    cur_journal.write_text('{"cur":1}\n', encoding="utf-8")
    os.utime(cur_journal, (now + 10, now + 10))
    os.utime(cur_hist, (now + 10, now + 10))

    state_file = daemon_state / "index.bin"
    state_file.write_bytes(b"keep-me")
    os.utime(state_file, (now - 3600, now - 3600))

    old_xml = builds_dir / "old.xml"
    old_xml.write_text("<old/>", encoding="utf-8")
    os.utime(old_xml, (now - 600, now - 600))

    cur_xml = builds_dir / "cur.xml"
    cur_xml.write_text("<cur/>", encoding="utf-8")
    os.utime(cur_xml, (now + 5, now + 5))

    rc = indexer.main(
        [
            "--root",
            str(root),
            "--since-file",
            str(since_file),
            "--prune-stale",
            "--artifact-name",
            "build-logs-linux",
        ]
    )
    assert rc == 0
    assert not old_hist.exists()
    assert cur_journal.is_file()
    assert not old_xml.exists()
    assert cur_xml.is_file()
    assert state_file.is_file()


def test_prune_stale_without_since_file_caps_history_and_skips_symlinks(
    indexer, tmp_path
):
    """When `--since-file` is absent, `--prune-stale` keeps only the newest
    `--keep-history-dirs` sessions and never follows or deletes symlinked
    targets outside history."""
    import os

    root = tmp_path / "host-ci"
    hist = root / "cache" / "zccache" / "history"
    outside = tmp_path / "outside"
    outside.mkdir()
    outside_file = outside / "precious.jsonl"
    outside_file.write_text("keep", encoding="utf-8")

    now = 1_700_000_000.0
    for idx in range(5):
        session = hist / f"session-{idx}"
        session.mkdir(parents=True)
        journal = session / "compile_journal.jsonl"
        journal.write_text(f"{idx}\n", encoding="utf-8")
        ts = now + idx * 10
        os.utime(journal, (ts, ts))
        os.utime(session, (ts, ts))

    link = hist / "symlink-session"
    link.symlink_to(outside)

    rc = indexer.main(
        [
            "--root",
            str(root),
            "--prune-stale",
            "--keep-history-dirs",
            "2",
        ]
    )
    assert rc == 0
    remaining = sorted(
        p.name for p in hist.iterdir() if p.is_dir() and not p.is_symlink()
    )
    assert remaining == ["session-3", "session-4"]
    assert outside_file.is_file()


def test_build_log_workflows_prune_stale_and_skip_green_bootstrap_uploads():
    """soldr#5798: `_build-and-test.yml` must prune prior-run journals before
    uploading; sibling log-indexing workflows must pass `--prune-stale`, and
    `_bootstrap-e2e.yml` must only upload build logs on failure/cancellation."""
    workflows = Path(__file__).resolve().parents[1] / ".github" / "workflows"
    build_and_test = (workflows / "_build-and-test.yml").read_text(encoding="utf-8")
    assert "--since-file" in build_and_test and "--prune-stale" in build_and_test

    cross_build = (workflows / "_ci-cross-build-linux.yml").read_text(encoding="utf-8")
    assert "index_build_logs.py" in cross_build and "--prune-stale" in cross_build

    bootstrap = (workflows / "_bootstrap-e2e.yml").read_text(encoding="utf-8")
    assert "index_build_logs.py" in bootstrap and "--prune-stale" in bootstrap
    upload_block = bootstrap.split("- name: Upload build log artifacts", 1)[1]
    assert "if: failure() || cancelled()" in [
        line.strip() for line in upload_block.splitlines()[:5]
    ]
