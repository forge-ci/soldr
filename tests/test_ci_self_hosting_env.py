"""Regression locks for checkout-built Soldr isolation in CI smokes."""

from pathlib import Path
from tempfile import TemporaryDirectory
from unittest import mock

import pytest
from conftest import fake_tool_transport, load_script_module

REPO_ROOT = Path(__file__).resolve().parents[1]
SCRIPTS = REPO_ROOT / ".github" / "scripts"


def _fill_outer_env(env: dict[str, str]) -> None:
    env.update(
        {
            "PATH": "/tools",
            "RUSTC_WRAPPER": "/setup-soldr/shims/rustc",
            "RUSTC_WORKSPACE_WRAPPER": "/setup-soldr/shims/workspace-rustc",
            "SOLDR_BROKER_SERVICE": "old-route",
            "SOLDR_INTERNAL_DAEMON_EXE": "/setup-soldr/soldr-daemon",
        }
    )


def _assert_isolated(env: dict[str, str]) -> None:
    assert env == {"PATH": "/tools"}


def test_gnu_proof_uses_checkout_owned_wrapper_and_daemon(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    module = load_script_module(
        SCRIPTS / "gnu_linux_toolchain_e2e.py", "gnu_linux_toolchain_e2e_env"
    )
    source: dict[str, str] = {}
    _fill_outer_env(source)
    _assert_isolated(module.fresh_checkout_env(source))
    assert source["SOLDR_BROKER_SERVICE"] == "old-route"
    env: dict[str, str] = {}
    _fill_outer_env(env)
    run = mock.Mock(return_value=None)
    fake_tool_transport(monkeypatch, "soldr", run)
    module.stop_soldr_broker("soldr", env)
    # Routes are path-derived (soldr#2479); the checkout-built binary's
    # broker is the isolated one, so no program name is passed.
    run.assert_called_once()
    plan = run.call_args.args[0]
    assert plan.argv == ("soldr", "broker", "stop")
    assert plan.policy.base_env == env
    assert plan.policy.deadline_secs == 20


def test_gnu_proof_ignores_the_runners_toolchain_lower() -> None:
    module = load_script_module(
        SCRIPTS / "gnu_linux_toolchain_e2e.py", "gnu_linux_toolchain_e2e_lower"
    )
    source = {
        "PATH": "/tools",
        "SOLDR_TOOLCHAIN_LOWER": "/opt/runner/soldr-lower",
        "SOLDR_TOOLCHAIN_LOWER_STRICT": "1",
        "SOLDR_SHARED_TOOLS_DIR": "/opt/runner/shared-tools",
    }
    assert dict(module.fresh_checkout_env(source)) == {"PATH": "/tools"}


def test_gnu_proof_restored_env_isolates_zccache_cache_dir(tmp_path: Path) -> None:
    """Restored root must not inherit an ambient ZCCACHE_CACHE_DIR or Forge node-cache dir."""
    module = load_script_module(
        SCRIPTS / "gnu_linux_toolchain_e2e.py", "gnu_linux_toolchain_e2e_zccache"
    )
    restored_root = tmp_path / "restored-soldr"
    source = {
        "PATH": "/tools",
        "SOLDR_CACHE_DIR": "/opt/forge-cache/soldr",
        "ZCCACHE_CACHE_DIR": "/opt/forge-cache/zccache",
        "SOLDR_FORGE_NODE_CACHE_DIR": "/opt/forge-cache/zccache",
        "SOLDR_MANAGED_ZCCACHE_CACHE_DIR": "/opt/forge-cache/managed",
        "RUSTC_WRAPPER": "/setup-soldr/shims/rustc",
    }
    env = module.isolated_restored_env(restored_root, source)
    assert env["SOLDR_CACHE_DIR"] == str(restored_root)
    assert env["ZCCACHE_CACHE_DIR"] == str(restored_root / "cache" / "zccache")
    assert env["SOLDR_TEST_NO_NETWORK"] == "1"
    assert "RUSTC_WRAPPER" not in env
    assert "SOLDR_FORGE_NODE_CACHE_DIR" not in env
    assert "SOLDR_MANAGED_ZCCACHE_CACHE_DIR" not in env

    source_root = tmp_path / "source-soldr"
    src_env = module.isolated_source_env(source_root, source)
    assert src_env["SOLDR_CACHE_DIR"] == str(source_root)
    assert src_env["ZCCACHE_CACHE_DIR"] == str(source_root / "cache" / "zccache")
    assert "SOLDR_TEST_NO_NETWORK" not in src_env
    assert "SOLDR_FORGE_NODE_CACHE_DIR" not in src_env
    assert "SOLDR_MANAGED_ZCCACHE_CACHE_DIR" not in src_env


def test_pep517_smoke_env_isolates_zccache_cache_dir(tmp_path: Path) -> None:
    """PEP 517 daemon smoke scrubs ambient ZCCACHE_CACHE_DIR and Forge node-cache dir."""
    module = load_script_module(
        SCRIPTS / "pep517_daemon_smoke.py", "pep517_daemon_smoke_zccache"
    )
    cache_dir = tmp_path / "soldr-cache"
    target_dir = tmp_path / "target"
    venv = tmp_path / "venv"
    source = {
        "PATH": "/tools",
        "SOLDR_CACHE_DIR": "/opt/forge-cache/soldr",
        "ZCCACHE_CACHE_DIR": "/opt/forge-cache/zccache",
        "SOLDR_FORGE_NODE_CACHE_DIR": "/opt/forge-cache/zccache",
        "SOLDR_MANAGED_ZCCACHE_CACHE_DIR": "/opt/forge-cache/managed",
        "SOLDR_BROKER_SERVICE": "old-route",
    }
    scrubbed = dict(source)
    module.scrub_outer_soldr_env(scrubbed)
    assert "ZCCACHE_CACHE_DIR" not in scrubbed
    assert "SOLDR_FORGE_NODE_CACHE_DIR" not in scrubbed
    assert "SOLDR_MANAGED_ZCCACHE_CACHE_DIR" not in scrubbed

    env = module.build_smoke_env(
        source, venv=venv, cache_dir=cache_dir, target_dir=target_dir
    )
    assert env["SOLDR_CACHE_DIR"] == str(cache_dir)
    assert env["ZCCACHE_CACHE_DIR"] == str(cache_dir / "cache" / "zccache")
    assert "SOLDR_BROKER_SERVICE" not in env
    assert "SOLDR_FORGE_NODE_CACHE_DIR" not in env
    assert "SOLDR_MANAGED_ZCCACHE_CACHE_DIR" not in env


def test_source_wheel_shim_smoke_isolates_zccache_cache_dir(tmp_path: Path) -> None:
    """Source-wheel shim smoke isolates SOLDR_CACHE_DIR + ZCCACHE_CACHE_DIR and scrubs Forge node-cache dir."""
    module = load_script_module(
        SCRIPTS / "source_wheel_shim_smoke.py", "source_wheel_shim_smoke_zccache"
    )
    cache_dir = tmp_path / "soldr-cache"
    env = module.isolated_cache_env(
        cache_dir,
        {
            "PATH": "/tools",
            "SOLDR_CACHE_DIR": "/opt/forge-cache/soldr",
            "ZCCACHE_CACHE_DIR": "/opt/forge-cache/zccache",
            "SOLDR_FORGE_NODE_CACHE_DIR": "/opt/forge-cache/zccache",
            "SOLDR_MANAGED_ZCCACHE_CACHE_DIR": "/opt/forge-cache/managed",
        },
    )
    assert env["SOLDR_CACHE_DIR"] == str(cache_dir)
    assert env["ZCCACHE_CACHE_DIR"] == str(cache_dir / "cache" / "zccache")
    assert "SOLDR_FORGE_NODE_CACHE_DIR" not in env
    assert "SOLDR_MANAGED_ZCCACHE_CACHE_DIR" not in env


def test_pep517_smoke_uses_wheel_owned_wrapper_and_daemon(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    module = load_script_module(
        SCRIPTS / "pep517_daemon_smoke.py", "pep517_daemon_smoke_env"
    )
    source: dict[str, str] = {}
    _fill_outer_env(source)
    scrubbed = dict(source)
    module.scrub_outer_soldr_env(scrubbed)
    _assert_isolated(scrubbed)
    assert source["SOLDR_BROKER_SERVICE"] == "old-route"
    env: dict[str, str] = {}
    _fill_outer_env(env)
    run = mock.Mock(return_value=None)
    fake_tool_transport(monkeypatch, "soldr", run)
    module.stop_soldr_broker(Path("soldr"), env)
    run.assert_called_once()
    plan = run.call_args.args[0]
    assert plan.argv == ("soldr", "broker", "stop")
    assert plan.policy.base_env == env
    assert plan.policy.deadline_secs == 20


def test_pep517_smoke_preserves_root_daemon_spawn_log() -> None:
    module = load_script_module(
        SCRIPTS / "pep517_daemon_smoke.py", "pep517_daemon_smoke_logs"
    )
    with TemporaryDirectory() as tmp_str:
        tmp = Path(tmp_str)
        cache_dir = tmp / "cache"
        cache_dir.mkdir()
        (cache_dir / "daemon-spawn.log").write_text("daemon startup failed")
        fetched = cache_dir / "bin" / "syslib"
        fetched.mkdir(parents=True)
        (fetched / "license.txt").write_text("not a Soldr log")
        log_dir = tmp / "artifacts"

        module.archive_soldr_logs(cache_dir, log_dir)

        assert (
            log_dir / "cache" / "daemon-spawn.log"
        ).read_text() == "daemon startup failed"
        assert not (log_dir / "cache" / "bin" / "syslib" / "license.txt").exists()


def test_pep517_failure_summary_has_searchable_log_markers() -> None:
    module = load_script_module(
        SCRIPTS / "pep517_daemon_smoke.py", "pep517_daemon_smoke_failure_summary"
    )
    error = module.subprocess.CalledProcessError(1, ["python", "-m", "pip", "wheel"])

    summary = module.failure_summary(error, Path("/tmp/pep517-soldr-logs"))

    assert "[pep517-smoke:failure]" in summary
    assert "[pep517-smoke:daemon-log]" in summary
    assert "[pep517-smoke:broker-log]" in summary
    assert "exited 1" in summary


def test_source_wheel_smoke_uses_the_wheel_under_test_as_backend() -> None:
    source = (SCRIPTS / "source_wheel_shim_smoke.py").read_text(encoding="utf-8")
    assert '"--no-build-isolation"' in source
    assert source.index('"--no-build-isolation"') < source.index('"--no-cache-dir"')


def test_temporary_root_teardown_stops_the_daemon_before_the_broker(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """The rmtree race is the daemon's, not the broker's (soldr#2521 B2).

    `broker stop` reports `daemon routes retained` by design — the broker is
    a stable singleton and stopping it must not take compile daemons with it
    (soldr#2549). So a teardown that only stopped the broker left the actual
    writer running, and `TemporaryDirectory.__exit__` raced it into
    `OSError: [Errno 39] Directory not empty: 'restored-soldr'` on `main`
    (run 32071372721).

    Order matters as much as coverage: stopping the broker first would leave
    the daemon running with nothing left to reach it through.
    """
    module = load_script_module(
        SCRIPTS / "gnu_linux_toolchain_e2e.py", "gnu_linux_toolchain_e2e_teardown"
    )
    env: dict[str, str] = {}
    _fill_outer_env(env)
    run = mock.Mock(return_value=None)
    fake_tool_transport(monkeypatch, "soldr", run)
    module.stop_soldr_root("soldr", env)

    verbs = [list(call.args[0].argv[1:]) for call in run.call_args_list]
    assert verbs == [["daemon", "stop"], ["broker", "stop"]], verbs
    for call in run.call_args_list:
        assert call.args[0].policy.base_env == env
        assert call.args[0].policy.base_env is not env
        assert call.args[0].policy.deadline_secs > 0


def test_temporary_root_cleanup_never_fails_the_lane() -> None:
    """An undeleted temp file must not turn a passing e2e red.

    The runner discards this filesystem moments later, so a straggler is
    worth nothing next to a red lane. This is the safety net behind
    `stop_soldr_root`, not a substitute for it.
    """
    source = (SCRIPTS / "gnu_linux_toolchain_e2e.py").read_text(encoding="utf-8")
    assert "ignore_cleanup_errors=True" in source
    assert "stop_soldr_root(soldr, restored_env)" in source
