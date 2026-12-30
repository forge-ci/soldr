"""Bounded retention for ~/.cache/soldr-local-gate/ sandboxes (soldr#4074)."""

from __future__ import annotations

import os
import time
from pathlib import Path
from types import ModuleType
from unittest.mock import AsyncMock

import pytest
from conftest import load_script_module

from soldr import _env

fcntl: ModuleType | None
try:
    import fcntl as _fcntl
except ImportError:  # pragma: no cover -- non-POSIX platforms
    fcntl = None
else:
    fcntl = _fcntl

ROOT = Path(__file__).resolve().parent.parent
GC = load_script_module(ROOT / "ci" / "local_gate_gc.py", "soldr_local_gate_gc")
WS = load_script_module(ROOT / "ci" / "workspace_test.py", "soldr_workspace_test_gc")
GATE = load_script_module(ROOT / "ci" / "local_gate.py", "soldr_local_gate_gc_cli")

NOW = 1_800_000_000.0
HOUR = 3600.0


def _make_sandbox(
    cache_root: Path,
    name: str,
    *,
    age_hours: float,
    payload_bytes: int = 1024,
    now: float = NOW,
) -> Path:
    """Create a sandbox directory with home/target files backdated to ``age_hours``."""
    sandbox = cache_root / name
    home_dir = sandbox / "home"
    target_dir = sandbox / "target"
    home_dir.mkdir(parents=True, exist_ok=True)
    target_dir.mkdir(parents=True, exist_ok=True)
    half = payload_bytes // 2
    (home_dir / "state.bin").write_bytes(b"h" * half)
    (target_dir / "artifact.bin").write_bytes(b"t" * (payload_bytes - half))
    ts = now - age_hours * HOUR
    _set_tree_mtime(sandbox, ts)
    return sandbox


def _set_tree_mtime(root: Path, ts: float) -> None:
    """Set mtime bottom-up so parent directory mtimes stay at ``ts``."""
    for dirpath, _dirnames, filenames in os.walk(root, topdown=False):
        for fname in filenames:
            os.utime(Path(dirpath) / fname, (ts, ts))
        os.utime(dirpath, (ts, ts))


def test_evicts_expired_and_over_cap_sandboxes_and_reports_reclaimed_bytes(
    tmp_path: Path,
) -> None:
    cache_root = tmp_path / "soldr-local-gate"
    current = _make_sandbox(cache_root, "aaaa111111", age_hours=0.0, payload_bytes=200)
    warm = _make_sandbox(cache_root, "bbbb222222", age_hours=3.0, payload_bytes=300)
    over_cap = _make_sandbox(
        cache_root, "cccc333333", age_hours=5.0, payload_bytes=4096
    )
    expired = _make_sandbox(
        cache_root, "dddd444444", age_hours=30.0, payload_bytes=8192
    )

    summary = GC.prune_local_gate_cache(
        cache_root,
        current_sandbox=current,
        policy=GC.RetentionPolicy(keep_max=2, max_age_hours=24.0, min_age_secs=3600.0),
        now=NOW,
        proc_root=tmp_path / "empty-proc",
    )

    assert current.is_dir()
    assert warm.is_dir()
    assert not over_cap.exists()
    assert not expired.exists()
    pruned_by_name = {item.path.name: item for item in summary.pruned}
    assert set(pruned_by_name) == {"cccc333333", "dddd444444"}
    assert pruned_by_name["cccc333333"].reason is GC.PruneReason.OVER_KEEP_MAX
    assert pruned_by_name["dddd444444"].reason is GC.PruneReason.EXPIRED
    assert summary.reclaimed_bytes == 4096 + 8192
    line = GC.format_prune_summary(summary)
    assert line is not None
    assert "pruned 2 sandbox(es)" in line
    assert "12.0 KiB reclaimed" in line


def test_evicts_expired_sandbox_even_when_under_keep_max(tmp_path: Path) -> None:
    cache_root = tmp_path / "soldr-local-gate"
    current = _make_sandbox(cache_root, "aaaa111111", age_hours=0.0, payload_bytes=100)
    stale = _make_sandbox(cache_root, "bbbb222222", age_hours=25.0, payload_bytes=2048)

    summary = GC.prune_local_gate_cache(
        cache_root,
        current_sandbox=current,
        policy=GC.RetentionPolicy(keep_max=2, max_age_hours=24.0, min_age_secs=3600.0),
        now=NOW,
        proc_root=tmp_path / "empty-proc",
    )

    assert current.is_dir()
    assert not stale.exists()
    assert [item.path.name for item in summary.pruned] == ["bbbb222222"]
    assert summary.reclaimed_bytes == 2048


def test_current_sandbox_is_never_removed_even_when_old_or_keep_max_zero(
    tmp_path: Path,
) -> None:
    cache_root = tmp_path / "soldr-local-gate"
    current = _make_sandbox(cache_root, "aaaa111111", age_hours=72.0, payload_bytes=512)
    other = _make_sandbox(cache_root, "bbbb222222", age_hours=72.0, payload_bytes=512)

    summary = GC.prune_local_gate_cache(
        cache_root,
        current_sandbox=current,
        policy=GC.RetentionPolicy(keep_max=0, max_age_hours=1.0, min_age_secs=0.0),
        now=NOW,
        proc_root=tmp_path / "empty-proc",
    )

    assert current.is_dir()
    assert not other.exists()
    assert current in summary.kept
    assert [item.path.name for item in summary.pruned] == ["bbbb222222"]


def test_recently_modified_sandbox_is_preserved_by_grace_period(tmp_path: Path) -> None:
    cache_root = tmp_path / "soldr-local-gate"
    current = _make_sandbox(cache_root, "aaaa111111", age_hours=0.0, payload_bytes=100)
    warm = _make_sandbox(cache_root, "bbbb222222", age_hours=0.1, payload_bytes=100)
    # Over keep_max=2, and parent dir is old, but nested target/artifact.bin was
    # touched 10 minutes ago (< 3600s grace period).
    recent = _make_sandbox(cache_root, "cccc333333", age_hours=48.0, payload_bytes=2048)
    fresh_ts = NOW - 600.0
    os.utime(recent / "target" / "artifact.bin", (fresh_ts, fresh_ts))

    summary = GC.prune_local_gate_cache(
        cache_root,
        current_sandbox=current,
        policy=GC.RetentionPolicy(keep_max=2, max_age_hours=24.0, min_age_secs=3600.0),
        now=NOW,
        proc_root=tmp_path / "empty-proc",
    )

    assert current.is_dir()
    assert warm.is_dir()
    assert recent.is_dir()
    assert summary.pruned == ()
    assert [(s.path.name, s.reason) for s in summary.skipped] == [
        ("cccc333333", GC.SkipReason.RECENT)
    ]
    line = GC.format_prune_summary(summary)
    assert line is not None
    assert "skipped 1 (recent: 1)" in line


@pytest.mark.skipif(fcntl is None, reason="flock advisory locks require POSIX fcntl")
def test_locked_sandbox_is_skipped_until_lock_is_released(tmp_path: Path) -> None:
    assert fcntl is not None
    cache_root = tmp_path / "soldr-local-gate"
    current = _make_sandbox(cache_root, "aaaa111111", age_hours=0.0, payload_bytes=100)
    shared_locked = _make_sandbox(
        cache_root, "bbbb222222", age_hours=48.0, payload_bytes=1024
    )
    excl_locked = _make_sandbox(
        cache_root, "cccc333333", age_hours=48.0, payload_bytes=1024
    )
    idle_old = _make_sandbox(
        cache_root, "dddd444444", age_hours=48.0, payload_bytes=2048
    )

    shared_lock = GC.acquire_sandbox_lock(shared_locked)
    # Re-backdate after acquire_sandbox_lock touched mtimes so it is old and eligible.
    _set_tree_mtime(shared_locked, NOW - 48.0 * HOUR)

    excl_path = excl_locked / GC.LOCK_FILENAME
    excl_fd = os.open(excl_path, os.O_CREAT | os.O_RDWR, 0o644)
    fcntl.flock(excl_fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
    _set_tree_mtime(excl_locked, NOW - 48.0 * HOUR)

    try:
        summary = GC.prune_local_gate_cache(
            cache_root,
            current_sandbox=current,
            policy=GC.RetentionPolicy(keep_max=1, max_age_hours=24.0, min_age_secs=0.0),
            now=NOW,
            proc_root=tmp_path / "empty-proc",
        )
        assert shared_locked.is_dir()
        assert excl_locked.is_dir()
        assert not idle_old.exists()
        assert [item.path.name for item in summary.pruned] == ["dddd444444"]
        assert sorted((s.path.name, s.reason) for s in summary.skipped) == [
            ("bbbb222222", GC.SkipReason.LOCKED),
            ("cccc333333", GC.SkipReason.LOCKED),
        ]
    finally:
        shared_lock.close()
        os.close(excl_fd)

    # Once locks are released, the next pass reclaims both stale sandboxes.
    after = GC.prune_local_gate_cache(
        cache_root,
        current_sandbox=current,
        policy=GC.RetentionPolicy(keep_max=1, max_age_hours=24.0, min_age_secs=0.0),
        now=NOW,
        proc_root=tmp_path / "empty-proc",
    )
    assert not shared_locked.exists()
    assert not excl_locked.exists()
    assert sorted(item.path.name for item in after.pruned) == [
        "bbbb222222",
        "cccc333333",
    ]


@pytest.mark.skipif(os.name == "nt", reason="POSIX /proc symlinks are Linux-style")
def test_proc_live_references_protect_sandbox_without_unreadable_pids_blocking_gc(
    tmp_path: Path,
) -> None:
    cache_root = tmp_path / "soldr-local-gate"
    cwd_busy = _make_sandbox(
        cache_root, "aaaa111111", age_hours=48.0, payload_bytes=512
    )
    fd_busy = _make_sandbox(cache_root, "bbbb222222", age_hours=48.0, payload_bytes=512)
    idle = _make_sandbox(cache_root, "cccc333333", age_hours=48.0, payload_bytes=4096)

    fake_proc = tmp_path / "proc"
    pid_cwd = fake_proc / "1001"
    pid_cwd.mkdir(parents=True)
    (pid_cwd / "cwd").symlink_to(cwd_busy / "target")

    pid_fd = fake_proc / "1002"
    (pid_fd / "fd").mkdir(parents=True)
    # Include Linux's " (deleted)" suffix on an open unlinked file inside the sandbox.
    (pid_fd / "fd" / "7").symlink_to(f"{fd_busy}/home/socket (deleted)")

    # Unrelated unreadable PID must not prevent eviction of `idle`.
    pid_unreadable = fake_proc / "1003"
    (pid_unreadable / "fd").mkdir(parents=True)
    pid_unreadable.chmod(0o000)

    try:
        summary = GC.prune_local_gate_cache(
            cache_root,
            current_sandbox=None,
            policy=GC.RetentionPolicy(keep_max=0, max_age_hours=24.0, min_age_secs=0.0),
            now=NOW,
            proc_root=fake_proc,
        )
    finally:
        pid_unreadable.chmod(0o755)

    assert cwd_busy.is_dir()
    assert fd_busy.is_dir()
    assert not idle.exists()
    assert [item.path.name for item in summary.pruned] == ["cccc333333"]
    assert sorted((s.path.name, s.reason) for s in summary.skipped) == [
        ("aaaa111111", GC.SkipReason.LIVE_PROC),
        ("bbbb222222", GC.SkipReason.LIVE_PROC),
    ]


def test_prunes_release_build_target_and_other_non_hash_dirs_while_ignoring_symlinks(
    tmp_path: Path,
) -> None:
    cache_root = tmp_path / "soldr-local-gate"
    current = _make_sandbox(cache_root, "8cc76525d6", age_hours=0.0, payload_bytes=128)
    release_target = _make_sandbox(
        cache_root, "release-build-target", age_hours=36.0, payload_bytes=16384
    )
    extra_stale = _make_sandbox(
        cache_root, "scratch-old-dir", age_hours=40.0, payload_bytes=4096
    )
    # External directory pointed to by a top-level symlink must NEVER be followed/deleted.
    external = tmp_path / "do-not-delete"
    external.mkdir()
    (external / "precious.txt").write_text("keep", encoding="utf-8")
    symlink_entry = cache_root / "linked-dir"
    symlink_entry.symlink_to(external)

    summary = GC.prune_local_gate_cache(
        cache_root,
        current_sandbox=current,
        policy=GC.RetentionPolicy(keep_max=2, max_age_hours=24.0, min_age_secs=3600.0),
        now=NOW,
        proc_root=tmp_path / "empty-proc",
    )

    assert current.is_dir()
    assert not release_target.exists()
    assert not extra_stale.exists()
    assert symlink_entry.is_symlink()
    assert (external / "precious.txt").read_text(encoding="utf-8") == "keep"
    assert sorted(item.path.name for item in summary.pruned) == [
        "release-build-target",
        "scratch-old-dir",
    ]
    assert summary.reclaimed_bytes == 16384 + 4096


def test_policy_from_env_parses_overrides_and_rejects_invalid_values() -> None:
    parsed = GC.policy_from_env(
        {
            "SOLDR_LOCAL_GATE_KEEP_MAX": "3",
            "SOLDR_LOCAL_GATE_MAX_AGE_HOURS": "12.5",
            "SOLDR_LOCAL_GATE_MIN_AGE_SECS": "60",
        }
    )
    assert parsed == GC.RetentionPolicy(
        keep_max=3, max_age_hours=12.5, min_age_secs=60.0
    )

    fallback = GC.policy_from_env(
        {
            "SOLDR_LOCAL_GATE_KEEP_MAX": "-1",
            "SOLDR_LOCAL_GATE_MAX_AGE_HOURS": "not-a-number",
            "SOLDR_LOCAL_GATE_MIN_AGE_SECS": "-5",
        }
    )
    assert fallback == GC.RetentionPolicy(
        keep_max=GC.DEFAULT_KEEP_MAX,
        max_age_hours=GC.DEFAULT_MAX_AGE_HOURS,
        min_age_secs=GC.DEFAULT_MIN_AGE_SECS,
    )


def test_prepare_host_locks_current_sandbox_and_prunes_stale_siblings(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
) -> None:
    cache_home = tmp_path / "cache"
    cache_root = cache_home / "soldr-local-gate"
    now = time.time()
    stale_hash = _make_sandbox(
        cache_root,
        "deadbeef00",
        age_hours=48.0,
        payload_bytes=4096,
        now=now,
    )
    stale_release = _make_sandbox(
        cache_root,
        "release-build-target",
        age_hours=48.0,
        payload_bytes=8192,
        now=now,
    )
    fake_bin = tmp_path / "bin"
    fake_bin.mkdir()
    fake_soldr = fake_bin / "soldr"
    fake_soldr.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
    fake_soldr.chmod(0o755)

    repo_dir = tmp_path / "repo"
    git_dir = repo_dir / ".git"
    git_dir.mkdir(parents=True)

    monkeypatch.setenv("PATH", str(fake_bin))
    monkeypatch.setenv("XDG_CACHE_HOME", str(cache_home))
    monkeypatch.setenv("SOLDR_LOCAL_GATE_MIN_AGE_SECS", "0")
    monkeypatch.setattr(WS, "absolute_git_dir_async", AsyncMock(return_value=git_dir))

    saved_env = _env.snapshot()
    run = None
    try:
        run = WS.prepare_host(repo_dir)
        assert run.lock is not None
        assert run.lock.path.is_file()
        assert run.target.is_dir()
        assert not stale_hash.exists()
        assert not stale_release.exists()
    finally:
        if run is not None and run.lock is not None:
            run.lock.close()
        _env.install_snapshot(saved_env)

    out = capsys.readouterr().out
    assert "local-gate gc: pruned 2 sandbox(es)" in out


def test_cli_prune_flags_on_workspace_test_and_local_gate(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
) -> None:
    cache_home = tmp_path / "cache"
    cache_root = cache_home / "soldr-local-gate"
    now = time.time()
    stale = _make_sandbox(
        cache_root, "old0000001", age_hours=48.0, payload_bytes=2048, now=now
    )
    monkeypatch.setenv("XDG_CACHE_HOME", str(cache_home))
    monkeypatch.setenv("SOLDR_LOCAL_GATE_MIN_AGE_SECS", "0")

    assert GC.main(["--cache-root", str(cache_root), "--dry-run"]) == 0
    assert stale.is_dir()
    assert "would prune 1 sandbox(es)" in capsys.readouterr().out

    assert WS.main(["--prune"]) == 0
    assert not stale.exists()
    assert "pruned 1 sandbox(es)" in capsys.readouterr().out

    stale2 = _make_sandbox(
        cache_root, "release-build-target", age_hours=48.0, payload_bytes=4096, now=now
    )
    assert GATE.main(["--prune"]) == 0
    assert not stale2.exists()
    assert "pruned 1 sandbox(es)" in capsys.readouterr().out


@pytest.mark.skipif(
    os.name == "nt" or os.geteuid() == 0,
    reason="chmod 000 permission checks require non-root POSIX user",
)
def test_unreadable_sandbox_fails_closed_without_blocking_other_evictions(
    tmp_path: Path,
) -> None:
    cache_root = tmp_path / "soldr-local-gate"
    unreadable = _make_sandbox(
        cache_root, "bad0000001", age_hours=48.0, payload_bytes=512
    )
    removable = _make_sandbox(
        cache_root, "good000002", age_hours=48.0, payload_bytes=2048
    )
    unreadable.chmod(0o000)
    try:
        summary = GC.prune_local_gate_cache(
            cache_root,
            current_sandbox=None,
            policy=GC.RetentionPolicy(keep_max=0, max_age_hours=24.0, min_age_secs=0.0),
            now=NOW,
            proc_root=tmp_path / "empty-proc",
        )
    finally:
        unreadable.chmod(0o755)

    assert unreadable.is_dir()
    assert not removable.exists()
    assert [item.path.name for item in summary.pruned] == ["good000002"]
    assert [(s.path.name, s.reason) for s in summary.skipped] == [
        ("bad0000001", GC.SkipReason.UNREADABLE)
    ]
