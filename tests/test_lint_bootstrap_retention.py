"""Retention of ./push lint bootstrap roots (soldr#5167). Temporary dirs only."""

from __future__ import annotations

import os
import sys
import time
from pathlib import Path
from typing import TYPE_CHECKING, Any

import pytest
from conftest import fake_tool_transport, load_script_module

from soldr import _env
from soldr._env import EnvKey

ROOT = Path(__file__).resolve().parents[1]
DAY = 24 * 3600.0
CURRENT = "0" * 16
OTHER = "a" * 16

if TYPE_CHECKING:
    import push_rust_lint as runner
else:
    runner = load_script_module(
        ROOT / "ci" / "push_rust_lint.py", "soldr_push_rust_lint_5167"
    )

pytestmark = pytest.mark.skipif(
    sys.platform == "win32", reason="retention needs flock; Windows never prunes"
)


def _module() -> Any:
    return load_script_module(
        ROOT / "ci" / "lint_bootstrap_retention.py", "soldr_lint_retention_5167"
    )


def _age(path: Path, days: float) -> None:
    stamp = time.time() - days * DAY
    for dirpath, dirnames, filenames in os.walk(path):
        for name in (*dirnames, *filenames):
            os.utime(Path(dirpath) / name, (stamp, stamp), follow_symlinks=False)
    os.utime(path, (stamp, stamp))


def _make(base: Path, name: str, days: float, owner: Path | None = None) -> Path:
    root = base / name
    (root / "cache" / "soldr-daemon").mkdir(parents=True)
    (root / "cache" / "blob").write_text("x", encoding="utf-8")
    if owner is not None:
        (root / ".lint-bootstrap-owner").write_text(f"{owner}\n", encoding="utf-8")
    _age(root, days)
    return root


@pytest.fixture(name="base")
def _base(tmp_path: Path) -> Path:
    base = tmp_path / "xdg" / "soldr-lint-bootstrap"
    base.mkdir(parents=True)
    return base


def _prune(module: Any, base: Path, **kwargs: Any) -> None:
    module.prune(base, CURRENT, now=time.time(), **kwargs)


@pytest.mark.parametrize(
    ("days", "owner_exists", "removed"),
    [
        (15, None, True),  # no record: age only
        (13, None, False),
        (15, True, True),
        (13, True, False),
        (2, False, True),  # clone gone
        (0.5, False, False),  # clone gone but touched recently
    ],
)
def test_age_and_owner_decide(
    base: Path, tmp_path: Path, days: float, owner_exists: bool | None, removed: bool
) -> None:
    owner = None
    if owner_exists is not None:
        owner = tmp_path / "clone" / ".git"
        if owner_exists:
            owner.mkdir(parents=True)
    root = _make(base, OTHER, days, owner)
    _prune(_module(), base)
    assert root.exists() is not removed
    assert not list(base.glob(".pruning/*"))


def test_one_recent_file_keeps_an_old_root(base: Path) -> None:
    root = _make(base, OTHER, 30)
    (root / "cache" / "blob").write_text("new", encoding="utf-8")
    old = time.time() - 30 * DAY
    os.utime(root / "cache", (old, old))
    _prune(_module(), base)
    assert root.exists()


def test_current_and_non_digest_names_are_never_touched(base: Path) -> None:
    keep = [
        _make(base, name, 30)
        for name in (CURRENT, "soldr-root", "A" * 16, "a" * 15, "a" * 17)
    ]
    _prune(_module(), base)
    assert all(path.exists() for path in keep)


def test_symlinks_are_not_followed(base: Path, tmp_path: Path) -> None:
    outside = _make(tmp_path, "outside", 30)
    (base / ("c" * 16)).symlink_to(outside, target_is_directory=True)
    stale = _make(base, OTHER, 30)
    (stale / "link").symlink_to(outside, target_is_directory=True)
    _age(stale, 30)
    _prune(_module(), base)
    assert not stale.exists()
    assert (base / ("c" * 16)).is_symlink()
    assert (outside / "cache" / "blob").is_file()


@pytest.mark.parametrize("lock", ["run", "daemon"])
def test_locked_root_is_skipped(base: Path, lock: str) -> None:
    fcntl = pytest.importorskip("fcntl")
    root = _make(base, OTHER, 30)
    path = base / ".locks" / f"{OTHER}.lock"
    mode = fcntl.LOCK_SH
    if lock == "daemon":
        path = root / "cache" / "soldr-daemon" / "root-owner.lock"
        mode = fcntl.LOCK_EX
    path.parent.mkdir(exist_ok=True)
    with path.open("w") as held:
        fcntl.flock(held, mode)
        _age(root, 30)
        _prune(_module(), base)
        assert root.exists()
    _prune(_module(), base)
    assert not root.exists()


def test_budget_bounds_a_prune_and_the_next_run_finishes(base: Path) -> None:
    module = _module()
    root = _make(base, OTHER, 30)
    _prune(module, base, budget_secs=0.0)
    assert root.exists()

    _prune(module, base, delete_tree=lambda *_a: False)
    assert not root.exists()
    assert list(base.glob(".pruning/*"))
    _prune(module, base)
    assert not list(base.glob(".pruning/*"))


def test_failure_warns_and_does_not_raise(
    base: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    module = _module()
    _make(base, OTHER, 30)

    def fail(*_args: object) -> bool:
        raise PermissionError("nope")

    _prune(module, base, delete_tree=fail)
    assert "warning" in capsys.readouterr().out


def test_dry_run_lists_without_removing(
    base: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    root = _make(base, OTHER, 30)
    assert _module().main(["--base", str(base)]) == 0
    assert f"would remove {root}" in capsys.readouterr().out
    assert sorted(path.name for path in base.iterdir()) == [OTHER]


def test_run_rust_lint_holds_its_root_and_prunes_siblings(
    base: Path, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    fcntl = pytest.importorskip("fcntl")
    monkeypatch.syspath_prepend(str(ROOT / "ci"))
    monkeypatch.setenv("CARGO_TARGET_DIR", str(tmp_path / "target"))
    monkeypatch.setenv("XDG_CACHE_HOME", str(base.parent))
    for key in (
        "SOLDR_CACHE_DIR",
        "SOLDR_HOSTED_LINT_ATTESTATION",
        "SOLDR_SIGNED_MAIN_LINT",
    ):
        monkeypatch.delenv(key, raising=False)
    stale = _make(base, OTHER, 30)
    batch = runner.RustLintCheck(
        runner.LintTool.CLIPPY, "h", ("soldr", "cargo"), batch_targets=("t",)
    )

    class Done:
        returncode = 0
        output = "host: h\n"

    def run_checks(
        _checks: tuple[runner.RustLintCheck, ...],
        _host: str,
        _deps: runner.RustLintDeps,
    ) -> int:
        root = Path(_env.require(EnvKey.SOLDR_CACHE_DIR))
        record = (root / ".lint-bootstrap-owner").read_text(encoding="utf-8")
        assert Path(record.strip()).is_dir()
        with (base / ".locks" / f"{root.name}.lock").open("r+") as probe:
            with pytest.raises(BlockingIOError):
                fcntl.flock(probe, fcntl.LOCK_EX | fcntl.LOCK_NB)
        return 0

    fake_tool_transport(
        monkeypatch, "soldr", lambda plan: (lambda *_a, **_k: Done())(list(plan.argv))
    )

    async def fake_source_soldr(_host: str, _target_dir: Path) -> Path:
        return tmp_path / "soldr"

    async def no_changed_paths(
        _root: Path, *, config: runner.BaseRefConfig | None = None
    ) -> list[str] | None:
        return None

    def fake_select_checks(
        _targets: list[str],
        _host: str,
        _root: Path,
        _changed: list[str] | None,
        *,
        lint_scope: runner.RustLintScope | None = None,
    ) -> runner.SelectedChecks:
        return runner.SelectedChecks((batch,), None, 0)

    real = runner.default_deps()
    deps = runner.RustLintDeps(
        source_soldr=fake_source_soldr,
        changed_paths=no_changed_paths,
        select_checks=fake_select_checks,
        combine_checks=real.combine_checks,
        run_checks=run_checks,
        run_one=real.run_one,
        declared_targets=real.declared_targets,
        cpu_count=real.cpu_count,
        available_memory_bytes=real.available_memory_bytes,
        cgroup_cpu_quota_cpus=real.cgroup_cpu_quota_cpus,
        resolve_dylint_concurrency=real.resolve_dylint_concurrency,
        process_run=real.process_run,
    )
    try:
        assert runner.run_rust_lint(deps=deps) == 0
    finally:
        _env.unset(EnvKey.SOLDR_CACHE_DIR)
    assert not stale.exists()
