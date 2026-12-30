"""Unit and workflow-contract tests for .github/scripts/source_wheel_shim_smoke.py (soldr#5450)."""

from __future__ import annotations

import json
import subprocess
from dataclasses import dataclass
from pathlib import Path
from unittest import mock

import pytest
from conftest import fake_tool_transport, load_script_module, workflow_step

REPO_ROOT = Path(__file__).resolve().parents[1]
SCRIPTS = REPO_ROOT / ".github" / "scripts"
WORKFLOWS = REPO_ROOT / ".github" / "workflows"
MODULE = load_script_module(
    SCRIPTS / "source_wheel_shim_smoke.py", "source_wheel_shim_smoke_5450"
)

_FAKE_GH_TOKEN = "ghp_0123456789abcdef0123456789abcdef0123"
_FAKE_PAT = "github_pat_11AAAAAA_0123456789abcdefghijklmnopqrstuvwxyz"
_FAKE_BEARER = "Bearer eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.secretpayload"


@dataclass(frozen=True)
class FakeSmokeFixture:
    """Isolated checkout and wheel fixture for source_wheel_shim_smoke tests."""

    source_dir: Path
    wheel_path: Path
    log_dir: Path
    broker_log: Path


def _make_fixture(tmp_path: Path) -> FakeSmokeFixture:
    source_dir = tmp_path / "repo"
    source_dir.mkdir()
    (source_dir / "pyproject.toml").write_text(
        "[project]\nname='soldr'\n", encoding="utf-8"
    )
    dist_dir = tmp_path / "dist"
    dist_dir.mkdir()
    wheel_path = dist_dir / "soldr-0.9.99-py3-none-win_amd64.whl"
    wheel_path.write_bytes(b"fake-wheel")
    broker_log = tmp_path / "home" / ".soldr" / "broker" / "broker-spawn.log"
    broker_log.parent.mkdir(parents=True)
    return FakeSmokeFixture(
        source_dir=source_dir,
        wheel_path=wheel_path,
        log_dir=tmp_path / "saved-logs",
        broker_log=broker_log,
    )


def _seed_private_cache(cache_dir: Path) -> None:
    """Create selected daemon logs (with secrets & noise) plus unrelated cache blobs."""
    daemon_dir = cache_dir / "cache" / "soldr-daemon"
    daemon_dir.mkdir(parents=True, exist_ok=True)
    noise = "\n".join(
        f"noise-line-{idx:04d} padding-value-for-truncation" for idx in range(600)
    )
    (daemon_dir / "daemon.log").write_text(
        "SENTINEL_DAEMON_FIRST_ERROR: named pipe bind failed (os error 5)\n"
        f"token={_FAKE_GH_TOKEN} auth={_FAKE_BEARER}\n"
        f"url=https://storage.example.test/blob?sig=TOPSECRETSIG123&part=1\n"
        f"{noise}\n"
        "TAIL_STALL_LINE: daemon timed out waiting for compile worker\n",
        encoding="utf-8",
    )
    (cache_dir / "daemon-spawn.log").write_text(
        f"spawn error with {_FAKE_PAT}\n",
        encoding="utf-8",
    )
    # Unrelated cache blobs that MUST NOT be captured.
    unrelated = cache_dir / "bin" / "syslib"
    unrelated.mkdir(parents=True, exist_ok=True)
    (unrelated / "huge-cache-blob.rlib").write_bytes(b"X" * 4096)
    (unrelated / "license.txt").write_text(
        "unrelated fetched payload", encoding="utf-8"
    )
    obj_dir = cache_dir / "cache" / "zccache" / "objects"
    obj_dir.mkdir(parents=True, exist_ok=True)
    (obj_dir / "cached-object.o").write_bytes(b"Y" * 4096)


def test_timeout_rescues_bounded_redacted_daemon_logs_and_preserves_exit_classification(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    fixture = _make_fixture(tmp_path)
    fixture.broker_log.write_text(
        f"broker-first-error: pipe busy token={_FAKE_GH_TOKEN}\n",
        encoding="utf-8",
    )
    seen_tmp_dirs: list[Path] = []
    stop_verbs: list[list[str]] = []

    def fake_run(
        args: list[str],
        *,
        cwd: Path | None = None,
        env: dict[str, str] | None = None,
        timeout: int | None = None,
    ) -> None:
        del cwd
        if args[1:3] == ["-m", "venv"]:
            venv_dir = Path(args[3])
            scripts_dir = venv_dir / "Scripts"
            scripts_dir.mkdir(parents=True, exist_ok=True)
            (scripts_dir / "python.exe").write_bytes(b"")
            (scripts_dir / "soldr.exe").write_bytes(b"")
            seen_tmp_dirs.append(venv_dir.parent)
            return
        if args[1:3] == ["-m", "pip"] and args[3] == "wheel":
            assert env is not None
            cache_dir = Path(env["SOLDR_CACHE_DIR"])
            _seed_private_cache(cache_dir)
            raise subprocess.TimeoutExpired(cmd=args, timeout=timeout or 900)

    def fake_shims_path(soldr: Path, env: dict[str, str]) -> Path:
        assert Path(env["ZCCACHE_CACHE_DIR"]) == (
            Path(env["SOLDR_CACHE_DIR"]) / "cache" / "zccache"
        )
        shim_dir = soldr.parent.parent / "shims"
        shim_dir.mkdir(parents=True, exist_ok=True)
        (shim_dir / "cargo.exe").write_bytes(b"")
        return shim_dir

    def fake_subprocess_run(
        args: list[str], **kwargs: object
    ) -> subprocess.CompletedProcess[str]:
        del kwargs
        stop_verbs.append(args[1:])
        return subprocess.CompletedProcess(args, 0)

    fake_tool_transport(
        monkeypatch, "soldr", lambda plan: fake_subprocess_run(list(plan.argv))
    )
    with (
        mock.patch.object(MODULE, "_is_windows_host", return_value=True),
        mock.patch.object(MODULE.sysconfig, "get_config_var", return_value=1),
        mock.patch.object(MODULE, "run", side_effect=fake_run),
        mock.patch.object(MODULE, "shims_path", side_effect=fake_shims_path),
        mock.patch.object(
            MODULE.shutil,
            "which",
            side_effect=lambda _cmd, path: str(
                Path(path.split(MODULE.os.pathsep)[0]) / "cargo.exe"
            ),
        ),
        mock.patch.object(
            MODULE, "default_broker_spawn_log", return_value=fixture.broker_log
        ),
    ):
        with pytest.raises(subprocess.TimeoutExpired) as exc_info:
            MODULE.main(
                [
                    "--wheel",
                    str(fixture.wheel_path),
                    "--source",
                    str(fixture.source_dir),
                    "--timeout",
                    "123",
                    "--require-free-threaded",
                    "--log-dir",
                    str(fixture.log_dir),
                    "--artifact-name",
                    "source-wheel-shim-soldr-logs-windows-x64",
                    "--target",
                    "x86_64-pc-windows-msvc",
                    "--max-file-bytes",
                    "2048",
                ]
            )

    # Original exit classification preserved after temp-dir teardown.
    assert exc_info.value.timeout == 123
    assert seen_tmp_dirs and not seen_tmp_dirs[0].exists()
    assert stop_verbs == [["daemon", "stop"], ["broker", "stop"]]

    # Selected logs were rescued BEFORE teardown, bounded, and redacted.
    rescued_daemon = fixture.log_dir / "cache" / "cache" / "soldr-daemon" / "daemon.log"
    rescued_spawn = fixture.log_dir / "cache" / "daemon-spawn.log"
    rescued_broker = fixture.log_dir / "broker" / "broker-spawn.log"
    assert rescued_daemon.is_file()
    assert rescued_spawn.is_file()
    assert rescued_broker.is_file()
    daemon_text = rescued_daemon.read_text(encoding="utf-8")
    assert "SENTINEL_DAEMON_FIRST_ERROR" in daemon_text
    assert "TAIL_STALL_LINE" in daemon_text
    assert "[truncated " in daemon_text
    assert _FAKE_GH_TOKEN not in daemon_text
    assert _FAKE_BEARER not in daemon_text
    assert "TOPSECRETSIG123" not in daemon_text
    assert "[REDACTED]" in daemon_text
    assert _FAKE_PAT not in rescued_spawn.read_text(encoding="utf-8")
    assert _FAKE_GH_TOKEN not in rescued_broker.read_text(encoding="utf-8")

    # Unrelated cache payloads were NOT captured.
    assert not (
        fixture.log_dir / "cache" / "bin" / "syslib" / "huge-cache-blob.rlib"
    ).exists()
    assert not (fixture.log_dir / "cache" / "bin" / "syslib" / "license.txt").exists()
    assert not (
        fixture.log_dir / "cache" / "cache" / "zccache" / "objects" / "cached-object.o"
    ).exists()

    # Manifest records rescued files cleanly.
    manifest = json.loads(
        (fixture.log_dir / "manifest.json").read_text(encoding="utf-8")
    )
    assert manifest["status"] == "saved"
    assert manifest["total_bytes"] > 0

    # Stderr + annotation include first error, target, artifact, recovery, and zero secrets.
    captured = capsys.readouterr()
    combined = captured.out + captured.err
    assert "::error title=" in combined
    assert "SENTINEL_DAEMON_FIRST_ERROR" in combined
    assert "x86_64-pc-windows-msvc" in combined
    assert "source-wheel-shim-soldr-logs-windows-x64" in combined
    assert "timed out" in combined
    assert "Recovery:" in combined or "Inspect " in combined
    assert _FAKE_GH_TOKEN not in combined
    assert _FAKE_PAT not in combined
    assert _FAKE_BEARER not in combined
    assert "TOPSECRETSIG123" not in combined


def test_cleanup_and_rescue_errors_never_replace_primary_failure(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    fixture = _make_fixture(tmp_path)
    primary = subprocess.CalledProcessError(42, ["python.exe", "-m", "pip", "wheel"])

    def fake_run(
        args: list[str],
        *,
        cwd: Path | None = None,
        env: dict[str, str] | None = None,
        timeout: int | None = None,
    ) -> None:
        del cwd, env, timeout
        if args[1:3] == ["-m", "venv"]:
            scripts_dir = Path(args[3]) / "Scripts"
            scripts_dir.mkdir(parents=True, exist_ok=True)
            (scripts_dir / "python.exe").write_bytes(b"")
            (scripts_dir / "soldr.exe").write_bytes(b"")
            return
        if args[1:3] == ["-m", "pip"] and args[3] == "wheel":
            raise primary

    def fake_shims_path(soldr: Path, env: dict[str, str]) -> Path:
        assert Path(env["ZCCACHE_CACHE_DIR"]) == (
            Path(env["SOLDR_CACHE_DIR"]) / "cache" / "zccache"
        )
        shim_dir = soldr.parent.parent / "shims"
        shim_dir.mkdir(parents=True, exist_ok=True)
        (shim_dir / "cargo.exe").write_bytes(b"")
        return shim_dir

    # Block log_dir creation by placing a regular file at log_dir.
    blocked_log_dir = tmp_path / "blocked-log-dir"
    blocked_log_dir.write_text("not a directory", encoding="utf-8")

    with (
        mock.patch.object(MODULE, "_is_windows_host", return_value=True),
        mock.patch.object(MODULE.sysconfig, "get_config_var", return_value=1),
        mock.patch.object(MODULE, "run", side_effect=fake_run),
        mock.patch.object(MODULE, "shims_path", side_effect=fake_shims_path),
        mock.patch.object(
            MODULE.shutil,
            "which",
            side_effect=lambda _cmd, path: str(
                Path(path.split(MODULE.os.pathsep)[0]) / "cargo.exe"
            ),
        ),
        mock.patch.object(
            MODULE.subprocess, "run", side_effect=OSError("cleanup boom")
        ),
        mock.patch.object(
            MODULE,
            "default_broker_spawn_log",
            return_value=tmp_path / "missing-broker.log",
        ),
    ):
        with pytest.raises(subprocess.CalledProcessError) as exc_info:
            MODULE.main(
                [
                    "--wheel",
                    str(fixture.wheel_path),
                    "--source",
                    str(fixture.source_dir),
                    "--log-dir",
                    str(blocked_log_dir),
                    "--artifact-name",
                    "source-wheel-shim-soldr-logs-windows-x64",
                ]
            )

    assert exc_info.value is primary
    assert exc_info.value.returncode == 42
    stderr = capsys.readouterr().err
    assert "exited 42" in stderr
    assert "source-wheel-shim-soldr-logs-windows-x64" in stderr


def test_missing_artifact_and_missing_logs_handled_cleanly_on_failure(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    fixture = _make_fixture(tmp_path)

    def fake_run(
        args: list[str],
        *,
        cwd: Path | None = None,
        env: dict[str, str] | None = None,
        timeout: int | None = None,
    ) -> None:
        del cwd, env, timeout
        if args[1:3] == ["-m", "venv"]:
            scripts_dir = Path(args[3]) / "Scripts"
            scripts_dir.mkdir(parents=True, exist_ok=True)
            (scripts_dir / "python.exe").write_bytes(b"")
            (scripts_dir / "soldr.exe").write_bytes(b"")
            return
        if args[1:3] == ["-m", "pip"] and args[3] == "wheel":
            raise subprocess.CalledProcessError(1, args)

    def fake_shims_path(soldr: Path, env: dict[str, str]) -> Path:
        assert Path(env["ZCCACHE_CACHE_DIR"]) == (
            Path(env["SOLDR_CACHE_DIR"]) / "cache" / "zccache"
        )
        shim_dir = soldr.parent.parent / "shims"
        shim_dir.mkdir(parents=True, exist_ok=True)
        (shim_dir / "cargo.exe").write_bytes(b"")
        return shim_dir

    with (
        mock.patch.object(MODULE, "_is_windows_host", return_value=True),
        mock.patch.object(MODULE.sysconfig, "get_config_var", return_value=1),
        mock.patch.object(MODULE, "run", side_effect=fake_run),
        mock.patch.object(MODULE, "shims_path", side_effect=fake_shims_path),
        mock.patch.object(
            MODULE.shutil,
            "which",
            side_effect=lambda _cmd, path: str(
                Path(path.split(MODULE.os.pathsep)[0]) / "cargo.exe"
            ),
        ),
        mock.patch.object(
            MODULE.subprocess, "run", return_value=subprocess.CompletedProcess([], 0)
        ),
        mock.patch.object(
            MODULE, "default_broker_spawn_log", return_value=tmp_path / "no-broker.log"
        ),
    ):
        with pytest.raises(subprocess.CalledProcessError) as exc_info:
            MODULE.main(
                [
                    "--wheel",
                    str(fixture.wheel_path),
                    "--source",
                    str(fixture.source_dir),
                    "--log-dir",
                    str(fixture.log_dir),
                ]
            )

    assert exc_info.value.returncode == 1
    manifest = json.loads(
        (fixture.log_dir / "manifest.json").read_text(encoding="utf-8")
    )
    assert manifest["status"] == "empty"
    assert manifest["rescued_files"] == []
    stderr = capsys.readouterr().err
    assert "no daemon or broker logs were present" in stderr.lower()


def test_success_path_returns_zero_without_error_annotation(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    fixture = _make_fixture(tmp_path)

    def fake_run(
        args: list[str],
        *,
        cwd: Path | None = None,
        env: dict[str, str] | None = None,
        timeout: int | None = None,
    ) -> None:
        del cwd, env, timeout
        if args[1:3] == ["-m", "venv"]:
            scripts_dir = Path(args[3]) / "Scripts"
            scripts_dir.mkdir(parents=True, exist_ok=True)
            (scripts_dir / "python.exe").write_bytes(b"")
            (scripts_dir / "soldr.exe").write_bytes(b"")
            return
        if args[1:3] == ["-m", "pip"] and args[3] == "wheel":
            wheel_dir = Path(args[args.index("--wheel-dir") + 1])
            (wheel_dir / "soldr-0.9.99-py3-none-win_amd64.whl").write_bytes(b"ok")

    def fake_shims_path(soldr: Path, env: dict[str, str]) -> Path:
        assert Path(env["ZCCACHE_CACHE_DIR"]) == (
            Path(env["SOLDR_CACHE_DIR"]) / "cache" / "zccache"
        )
        shim_dir = soldr.parent.parent / "shims"
        shim_dir.mkdir(parents=True, exist_ok=True)
        (shim_dir / "cargo.exe").write_bytes(b"")
        return shim_dir

    with (
        mock.patch.object(MODULE, "_is_windows_host", return_value=True),
        mock.patch.object(MODULE.sysconfig, "get_config_var", return_value=1),
        mock.patch.object(MODULE, "run", side_effect=fake_run),
        mock.patch.object(MODULE, "shims_path", side_effect=fake_shims_path),
        mock.patch.object(
            MODULE.shutil,
            "which",
            side_effect=lambda _cmd, path: str(
                Path(path.split(MODULE.os.pathsep)[0]) / "cargo.exe"
            ),
        ),
        mock.patch.object(
            MODULE.subprocess, "run", return_value=subprocess.CompletedProcess([], 0)
        ),
        mock.patch.object(
            MODULE, "default_broker_spawn_log", return_value=tmp_path / "no-broker.log"
        ),
    ):
        rc = MODULE.main(
            [
                "--wheel",
                str(fixture.wheel_path),
                "--source",
                str(fixture.source_dir),
                "--log-dir",
                str(fixture.log_dir),
                "--artifact-name",
                "source-wheel-shim-soldr-logs-windows-x64",
            ]
        )

    assert rc == 0
    captured = capsys.readouterr()
    assert "::error" not in captured.out
    assert "::error" not in captured.err
    assert (
        "source-wheel shim smoke built soldr-0.9.99-py3-none-win_amd64.whl"
        in captured.out
    )


def test_isolated_cache_env_isolates_zccache_and_scrubs_outer_soldr_env(
    tmp_path: Path,
) -> None:
    """Hunter 3 P1: scrub outer setup-soldr wrapper/daemon keys alongside ZCCACHE_CACHE_DIR."""
    cache_dir = tmp_path / "soldr-cache"
    env = MODULE.isolated_cache_env(
        cache_dir,
        {
            "PATH": "/tools",
            "SOLDR_CACHE_DIR": "/opt/forge-cache/soldr",
            "ZCCACHE_CACHE_DIR": "/opt/forge-cache/zccache",
            "RUSTC_WRAPPER": "/setup-soldr/shims/rustc",
            "RUSTC_WORKSPACE_WRAPPER": "/setup-soldr/shims/workspace-rustc",
            "SOLDR_BROKER_SERVICE": "outer-broker-route",
            "SOLDR_INTERNAL_DAEMON_EXE": "/setup-soldr/soldr-daemon",
            "SOLDR_FORGE_NODE_CACHE_DIR": "/opt/forge-cache/zccache",
            "SOLDR_MANAGED_ZCCACHE_CACHE_DIR": "/opt/forge-cache/managed",
        },
    )
    assert env["PATH"] == "/tools"
    assert env["SOLDR_CACHE_DIR"] == str(cache_dir)
    assert env["ZCCACHE_CACHE_DIR"] == str(cache_dir / "cache" / "zccache")
    for scrubbed in (
        "RUSTC_WRAPPER",
        "RUSTC_WORKSPACE_WRAPPER",
        "SOLDR_BROKER_SERVICE",
        "SOLDR_INTERNAL_DAEMON_EXE",
        "SOLDR_FORGE_NODE_CACHE_DIR",
        "SOLDR_MANAGED_ZCCACHE_CACHE_DIR",
    ):
        assert scrubbed not in env, scrubbed


def test_ci_workflow_publishes_source_wheel_shim_logs_after_step() -> None:
    ci_text = (WORKFLOWS / "ci.yml").read_text(encoding="utf-8")
    smoke_step = workflow_step(
        ci_text, "Build source wheel with installed shims first on PATH"
    )
    upload_step = workflow_step(ci_text, "Upload source-wheel shim Soldr logs")

    assert '--log-dir "${{ runner.temp }}/source-wheel-shim-soldr-logs"' in smoke_step
    assert (
        '--artifact-name "source-wheel-shim-soldr-logs-${{ matrix.name }}"'
        in smoke_step
    )
    assert "if: ${{ always() && runner.os == 'Windows' }}" in upload_step
    assert "name: source-wheel-shim-soldr-logs-${{ matrix.name }}" in upload_step
    assert "path: ${{ runner.temp }}/source-wheel-shim-soldr-logs" in upload_step
    assert ci_text.index(
        "Build source wheel with installed shims first on PATH"
    ) < ci_text.index("Upload source-wheel shim Soldr logs")


def test_unconfigured_log_dir_and_total_cap_bounds(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    """Missing --log-dir reports cleanly; total byte cap prevents runaway capture."""
    fixture = _make_fixture(tmp_path)

    def fake_run(
        args: list[str],
        *,
        cwd: Path | None = None,
        env: dict[str, str] | None = None,
        timeout: int | None = None,
    ) -> None:
        del cwd, env
        if args[1:3] == ["-m", "venv"]:
            scripts_dir = Path(args[3]) / "Scripts"
            scripts_dir.mkdir(parents=True, exist_ok=True)
            (scripts_dir / "python.exe").write_bytes(b"")
            (scripts_dir / "soldr.exe").write_bytes(b"")
            return
        if args[1:3] == ["-m", "pip"] and args[3] == "wheel":
            raise subprocess.TimeoutExpired(cmd=args, timeout=timeout or 900)

    def fake_shims_path(soldr: Path, env: dict[str, str]) -> Path:
        assert Path(env["ZCCACHE_CACHE_DIR"]) == (
            Path(env["SOLDR_CACHE_DIR"]) / "cache" / "zccache"
        )
        shim_dir = soldr.parent.parent / "shims"
        shim_dir.mkdir(parents=True, exist_ok=True)
        (shim_dir / "cargo.exe").write_bytes(b"")
        return shim_dir

    with (
        mock.patch.object(MODULE, "_is_windows_host", return_value=True),
        mock.patch.object(MODULE.sysconfig, "get_config_var", return_value=1),
        mock.patch.object(MODULE, "run", side_effect=fake_run),
        mock.patch.object(MODULE, "shims_path", side_effect=fake_shims_path),
        mock.patch.object(
            MODULE.shutil,
            "which",
            side_effect=lambda _cmd, path: str(
                Path(path.split(MODULE.os.pathsep)[0]) / "cargo.exe"
            ),
        ),
        mock.patch.object(
            MODULE.subprocess,
            "run",
            return_value=subprocess.CompletedProcess([], 0),
        ),
        mock.patch.object(
            MODULE,
            "default_broker_spawn_log",
            return_value=tmp_path / "no-broker.log",
        ),
    ):
        with pytest.raises(subprocess.TimeoutExpired):
            MODULE.main(
                [
                    "--wheel",
                    str(fixture.wheel_path),
                    "--source",
                    str(fixture.source_dir),
                    "--timeout",
                    "77",
                ]
            )

    stderr = capsys.readouterr().err
    assert "unconfigured" in stderr
    assert "--log-dir" in stderr

    # Direct rescue total-cap enforcement test.
    cache_dir = tmp_path / "cap-cache"
    _seed_private_cache(cache_dir)
    cap_log_dir = tmp_path / "cap-logs"
    report = MODULE.rescue_soldr_logs(
        cache_dir,
        cap_log_dir,
        broker_log=tmp_path / "no-broker.log",
        max_file_bytes=256,
        max_total_bytes=200,
    )
    assert report.rescue_state is MODULE.RescueStatus.SAVED
    assert report.total_bytes <= 300
    assert any(
        item.skip_cause is MODULE.RescueSkipReason.TOTAL_CAP
        for item in report.skipped_files
    )


def test_parse_args_defaults_github_summary_from_env(tmp_path: Path) -> None:
    """RED -> GREEN (#5565): parse_args defaults --github-summary from GITHUB_STEP_SUMMARY."""
    env_summary = tmp_path / "env-summary.md"
    cli_summary = tmp_path / "cli-summary.md"

    with MODULE._env.patch({MODULE.EnvKey.GITHUB_STEP_SUMMARY: str(env_summary)}):
        cfg = MODULE.parse_args(["--wheel", "dist/soldr.whl"])
        assert cfg.github_summary == env_summary

        override_cfg = MODULE.parse_args(
            ["--wheel", "dist/soldr.whl", "--github-summary", str(cli_summary)]
        )
        assert override_cfg.github_summary == cli_summary

    with MODULE._env.patch({}, remove=(MODULE.EnvKey.GITHUB_STEP_SUMMARY,)):
        unset_cfg = MODULE.parse_args(["--wheel", "dist/soldr.whl"])
        assert unset_cfg.github_summary is None


def test_pre_wheel_shims_failure_rescues_logs_and_writes_step_summary(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    """RED -> GREEN (#5565): failure in shims_path before pip wheel rescues logs and writes summary."""
    fixture = _make_fixture(tmp_path)
    summary_path = tmp_path / "step-summary.md"
    stop_calls: list[list[str]] = []

    def fake_run(
        args: list[str],
        *,
        cwd: Path | None = None,
        env: dict[str, str] | None = None,
        timeout: int | None = None,
    ) -> None:
        del cwd, env, timeout
        if args[1:3] == ["-m", "venv"]:
            scripts_dir = Path(args[3]) / "Scripts"
            scripts_dir.mkdir(parents=True, exist_ok=True)
            (scripts_dir / "python.exe").write_bytes(b"")
            (scripts_dir / "soldr.exe").write_bytes(b"")

    def failing_shims_path(soldr: Path, env: dict[str, str]) -> Path:
        del soldr
        cache_dir = Path(env["SOLDR_CACHE_DIR"])
        _seed_private_cache(cache_dir)
        raise subprocess.CalledProcessError(
            returncode=2, cmd=["soldr.exe", "shims", "--json"]
        )

    def fake_subprocess_run(
        args: list[str], **_kwargs: object
    ) -> subprocess.CompletedProcess[bytes]:
        stop_calls.append(list(args))
        return subprocess.CompletedProcess(args, 0)

    fake_tool_transport(
        monkeypatch, "soldr", lambda plan: fake_subprocess_run(list(plan.argv))
    )
    with (
        MODULE._env.patch({MODULE.EnvKey.GITHUB_STEP_SUMMARY: str(summary_path)}),
        mock.patch.object(MODULE, "_is_windows_host", return_value=True),
        mock.patch.object(MODULE.sysconfig, "get_config_var", return_value=1),
        mock.patch.object(MODULE, "run", side_effect=fake_run),
        mock.patch.object(MODULE, "shims_path", side_effect=failing_shims_path),
        mock.patch.object(
            MODULE, "default_broker_spawn_log", return_value=fixture.broker_log
        ),
    ):
        with pytest.raises(subprocess.CalledProcessError):
            MODULE.main(
                [
                    "--wheel",
                    str(fixture.wheel_path),
                    "--source",
                    str(fixture.source_dir),
                    "--log-dir",
                    str(fixture.log_dir),
                    "--artifact-name",
                    "source-wheel-shim-soldr-logs-win",
                ]
            )

    stderr = capsys.readouterr().err
    assert any(cmd[-2:] == ["daemon", "stop"] for cmd in stop_calls)
    assert any(cmd[-2:] == ["broker", "stop"] for cmd in stop_calls)
    assert (fixture.log_dir / "manifest.json").is_file()
    assert (
        fixture.log_dir / "cache" / "cache" / "soldr-daemon" / "daemon.log"
    ).is_file()
    assert "::error title=" in stderr
    assert "SENTINEL_DAEMON_FIRST_ERROR" in stderr
    assert summary_path.is_file()
    summary_md = summary_path.read_text(encoding="utf-8")
    assert "Windows source-wheel shim smoke failure" in summary_md
    assert "SENTINEL_DAEMON_FIRST_ERROR" in summary_md


def test_pre_wheel_oserror_rescues_logs_and_emits_diagnostics(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    """RED -> GREEN (#5565): OSError in pre-wheel shim setup still rescues logs and annotates."""
    fixture = _make_fixture(tmp_path)

    def fake_run(
        args: list[str],
        *,
        cwd: Path | None = None,
        env: dict[str, str] | None = None,
        timeout: int | None = None,
    ) -> None:
        del cwd, env, timeout
        if args[1:3] == ["-m", "venv"]:
            scripts_dir = Path(args[3]) / "Scripts"
            scripts_dir.mkdir(parents=True, exist_ok=True)
            (scripts_dir / "python.exe").write_bytes(b"")
            (scripts_dir / "soldr.exe").write_bytes(b"")

    def oserror_shims_path(soldr: Path, env: dict[str, str]) -> Path:
        del soldr
        _seed_private_cache(Path(env["SOLDR_CACHE_DIR"]))
        raise OSError("Access is denied spawning soldr.exe")

    with (
        MODULE._env.patch({}, remove=(MODULE.EnvKey.GITHUB_STEP_SUMMARY,)),
        mock.patch.object(MODULE, "_is_windows_host", return_value=True),
        mock.patch.object(MODULE.sysconfig, "get_config_var", return_value=1),
        mock.patch.object(MODULE, "run", side_effect=fake_run),
        mock.patch.object(MODULE, "shims_path", side_effect=oserror_shims_path),
        mock.patch.object(
            MODULE.subprocess, "run", return_value=subprocess.CompletedProcess([], 0)
        ),
        mock.patch.object(
            MODULE, "default_broker_spawn_log", return_value=fixture.broker_log
        ),
    ):
        with pytest.raises(OSError):
            MODULE.main(
                [
                    "--wheel",
                    str(fixture.wheel_path),
                    "--source",
                    str(fixture.source_dir),
                    "--log-dir",
                    str(fixture.log_dir),
                ]
            )

    stderr = capsys.readouterr().err
    assert (fixture.log_dir / "manifest.json").is_file()
    assert "::error title=" in stderr
    assert "precondition" in stderr
