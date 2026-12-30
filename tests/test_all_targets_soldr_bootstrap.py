"""The all-targets workflow and its banner use the managed toolchain."""

import os
import shutil
import subprocess
import tempfile
from pathlib import Path

import pytest
import yaml

from soldr import _env
from soldr._env import EnvKey

ROOT = Path(__file__).resolve().parents[1]
WORKFLOW = ROOT / ".github/workflows/cross-compile-all-targets.yml"
BANNER = ROOT / ".github/scripts/print_build_banner.sh"
BASH = shutil.which("bash")


def banner_path(scratch, *front):
    """A PATH with no real soldr or rustc: `front` dirs, then only the tools
    the banner runs, linked from wherever this host keeps them. A hard-coded
    /usr/bin:/bin lacks bash and coreutils on hosts without an FHS layout
    (NixOS), and on others it can carry a real rustc or soldr."""
    tools = scratch / "banner-tools"
    tools.mkdir()
    for name in ("bash", "uname", "date"):
        found = shutil.which(name)
        assert found, f"{name} not on PATH"
        (tools / name).symlink_to(found)
    return os.pathsep.join([*(str(d) for d in front), str(tools)])


def run_banner(env):
    assert BASH is not None, "the Linux workflow banner requires bash"
    with tempfile.TemporaryFile(mode="w+") as output:
        subprocess.run(
            [BASH, str(BANNER), "demo", "debug", "target", "soldr cargo"],
            env=_env.child_env(env),
            stdout=output,
            text=True,
            check=True,
        )
        output.seek(0)
        return output.read()


def test_source_bootstrap_installs_soldr_before_build():
    workflow = yaml.safe_load(WORKFLOW.read_text())
    assert workflow["env"]["SOLDR_NO_GLOBAL_DELEGATION"] == "1"
    steps = workflow["jobs"]["bootstrap-and-linux-x86"]["steps"]
    build = next(
        i
        for i, step in enumerate(steps)
        if "Build soldr — debug" in step.get("name", "")
    )
    setup = next(
        step for step in steps[:build] if "setup-soldr@" in str(step.get("uses", ""))
    )
    assert str(setup["with"]["toolchain"]) == "nightly-2026-11-13"
    assert setup["with"]["cache"] is False
    assert setup["with"]["prebuild-deps"] == "none"
    assert "soldr cargo build" in steps[build]["run"]
    assert "--target x86_64-unknown-linux-gnu" in steps[build]["run"]
    assert "SOLDR_RUSTC_WRAPPER" not in steps[build]["env"]
    assert "verify_bootstrap_cache.py" in steps[build]["run"]


@pytest.mark.skipif(
    os.name == "nt", reason="the workflow and its shell banner run on Linux"
)
def test_banner_queries_soldr_and_handles_probe_failure(tmp_path, capfd):
    fake = tmp_path / "soldr"
    fake.write_text(
        '#!/bin/sh\nif [ "$1" = rustc ]; then echo probe-failed >&2; exit 7; fi\necho soldr-test\n'
    )
    fake.chmod(0o755)
    forbidden = tmp_path / "rustc"
    forbidden.write_text("#!/bin/sh\necho WRONG-RUSTC\n")
    forbidden.chmod(0o755)
    env = _env.child_env(values={EnvKey.PATH: banner_path(tmp_path, tmp_path)})
    output = run_banner(env)
    assert "WRONG-RUSTC" not in output
    assert "soldr rustc unavailable" in output
    assert "soldr-test" in output
    assert "probe-failed" in capfd.readouterr().err


@pytest.mark.skipif(
    os.name == "nt", reason="the workflow and its shell banner run on Linux"
)
def test_banner_reports_missing_soldr_without_using_rustc(tmp_path):
    env = _env.child_env(values={EnvKey.PATH: banner_path(tmp_path)})
    output = run_banner(env)
    assert "soldr rustc unavailable" in output
    assert "soldr not on PATH yet" in output


@pytest.mark.skipif(
    os.name == "nt", reason="the workflow and its shell banner run on Linux"
)
def test_banner_uses_soldr_compiler_probe(tmp_path):
    fake = tmp_path / "soldr"
    fake.write_text(
        '#!/bin/sh\nif [ "$1" = rustc ]; then echo "rustc 1.98.1"; '
        'else echo "soldr 0.9"; fi\n'
    )
    fake.chmod(0o755)
    env = _env.child_env(values={EnvKey.PATH: banner_path(tmp_path, tmp_path)})
    output = run_banner(env)
    assert "rustc      : rustc 1.98.1" in output
    assert "soldr      : soldr 0.9" in output
