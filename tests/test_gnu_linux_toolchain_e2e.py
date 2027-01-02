"""`soldr env --json` is parsed from stdout alone (soldr#5311).

A slow Dell made soldr print a notice on stderr. The script had merged both
streams, so a healthy cross-build failed with a bare JSON parse error.
"""

from __future__ import annotations

import importlib.util
import os
import sys
from collections.abc import Mapping
from pathlib import Path

import pytest

REPO_ROOT = Path(__file__).resolve().parents[1]
SCRIPT = REPO_ROOT / ".github" / "scripts" / "gnu_linux_toolchain_e2e.py"
PLAN = (
    '{"target_plan": {"toolchain": {"family": "linux-gnu"},'
    ' "platform": {"provider": "soldr-toolchain"},'
    ' "cache_identity": "gnu-linux-toolchain/x"}}'
)

pytestmark = pytest.mark.skipif(os.name != "posix", reason="the fake soldr is a script")


def _module():
    spec = importlib.util.spec_from_file_location("gnu_linux_toolchain_e2e", SCRIPT)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


def _assert_plan(soldr: str) -> None:
    module = _module()
    module.assert_plan(soldr, "aarch64-unknown-linux-gnu", module.fresh_checkout_env())


def _fake_soldr(tmp_path: Path, stdout: str) -> str:
    soldr = tmp_path / "soldr"
    soldr.write_text(
        "#!/bin/sh\n"
        "echo 'soldr: still working after 60s' >&2\n"
        f"cat <<'EOF'\n{stdout}\nEOF\n",
        encoding="utf-8",
    )
    soldr.chmod(0o755)
    return str(soldr)


def test_a_notice_on_stderr_does_not_break_the_plan(tmp_path, capfd) -> None:
    _assert_plan(_fake_soldr(tmp_path, PLAN))
    assert "still working after 60s" in capfd.readouterr().err


def test_output_that_is_not_json_is_shown(tmp_path) -> None:
    with pytest.raises(RuntimeError, match="did not print JSON(.|\n)*not a plan"):
        _assert_plan(_fake_soldr(tmp_path, "not a plan"))


def test_main_isolates_source_root_and_stops_source_before_restored(
    tmp_path: Path,
) -> None:
    """soldr#5303: source-build must use its own private SOLDR_CACHE_DIR and
    stop its daemon/broker BEFORE restored-build launches."""
    from dataclasses import dataclass
    from types import MappingProxyType

    from soldr import _env
    from soldr._env import EnvKey

    @dataclass(frozen=True)
    class _LifecycleEvent:
        kind: str
        label: str

    @dataclass(frozen=True)
    class _PhaseEnv:
        phase: str
        values: MappingProxyType[str, str]

    module = _module()
    fake_soldr = tmp_path / "soldr"
    fake_soldr.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
    fake_soldr.chmod(0o755)
    repo = tmp_path / "repo"
    repo.mkdir()

    events: list[_LifecycleEvent] = []
    seen_envs: list[_PhaseEnv] = []

    def fake_prepare(
        soldr: str,
        target: str,
        env_file: Path,
        *,
        env=None,
        save=None,
        restore=None,
    ):
        del soldr, target, env_file, restore
        phase = "source" if save is not None else "restored"
        captured = MappingProxyType(dict(env or {}))
        seen_envs.append(_PhaseEnv(phase=phase, values=captured))
        events.append(_LifecycleEvent(kind="prepare", label=phase))
        return module.PreparedEnvironment(captured, MappingProxyType({}))

    def fake_assert_managed(env, target, managed):
        del target, managed
        root = Path(env["SOLDR_CACHE_DIR"]) / "gnu-root"
        return module.ManagedRoots(root=root, sysroot=root / "sysroot")

    def fake_build_fixture(soldr: str, target: str, env, work: Path) -> Path:
        del soldr, target, env
        events.append(_LifecycleEvent(kind="build", label=work.name))
        return work / "gnu-toolchain-e2e"

    def fake_stop_root(soldr: str, env) -> None:
        del soldr
        events.append(
            _LifecycleEvent(kind="stop_root", label=Path(env["SOLDR_CACHE_DIR"]).name)
        )

    def fake_stop_broker(soldr: str, env) -> None:
        del soldr, env
        events.append(_LifecycleEvent(kind="stop_broker", label="checkout"))

    def fake_assert_plan(soldr: str, target: str, env: Mapping[str, str]) -> None:
        del soldr, target, env

    def fake_verify(
        repo: Path, target: str, root: Path, binary: Path, env: Mapping[str, str]
    ) -> None:
        del repo, target, root, binary, env

    seams = module.E2ESeams(
        assert_plan=fake_assert_plan,
        prepare=fake_prepare,
        assert_managed_environment=fake_assert_managed,
        build_fixture=fake_build_fixture,
        verify_artifact=fake_verify,
        stop_soldr_root=fake_stop_root,
        stop_soldr_broker=fake_stop_broker,
    )

    with _env.patch(
        {
            EnvKey.ZCCACHE_CACHE_DIR: "/opt/forge-cache/zccache",
            EnvKey.SOLDR_FORGE_NODE_CACHE_DIR: "/opt/forge-cache/zccache",
            EnvKey.SOLDR_MANAGED_ZCCACHE_CACHE_DIR: "/opt/forge-cache/managed",
            EnvKey.SOLDR_CACHE_DIR: "/opt/outer/slot-cache",
        }
    ):
        assert (
            module.main(
                [
                    "--soldr",
                    str(fake_soldr),
                    "--target",
                    "x86_64-unknown-linux-gnu",
                    "--repo",
                    str(repo),
                ],
                seams=seams,
            )
            == 0
        )

    assert events == [
        _LifecycleEvent("prepare", "source"),
        _LifecycleEvent("build", "source-build"),
        _LifecycleEvent("stop_root", "source-soldr"),
        _LifecycleEvent("prepare", "restored"),
        _LifecycleEvent("build", "restored-build"),
        _LifecycleEvent("stop_root", "restored-soldr"),
        _LifecycleEvent("stop_broker", "checkout"),
    ]
    by_phase = {item.phase: item.values for item in seen_envs}
    for phase in ("source", "restored"):
        env = by_phase[phase]
        cache_root = Path(env["SOLDR_CACHE_DIR"])
        assert cache_root.name == f"{phase}-soldr"
        assert Path(env["ZCCACHE_CACHE_DIR"]) == cache_root / "cache" / "zccache"
        assert "SOLDR_FORGE_NODE_CACHE_DIR" not in env
        assert "SOLDR_MANAGED_ZCCACHE_CACHE_DIR" not in env
    assert "SOLDR_TEST_NO_NETWORK" not in by_phase["source"]
    assert by_phase["restored"]["SOLDR_TEST_NO_NETWORK"] == "1"
