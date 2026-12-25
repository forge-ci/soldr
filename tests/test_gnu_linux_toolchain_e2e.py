"""`soldr env --json` is parsed from stdout alone (soldr#5311).

A slow Dell made soldr print a notice on stderr. The script had merged both
streams, so a healthy cross-build failed with a bare JSON parse error.
"""

from __future__ import annotations

import importlib.util
import os
import sys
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
