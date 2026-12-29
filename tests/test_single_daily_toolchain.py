"""Guard Soldr's stable build and release pins and the separate Dylint nightly (#4957)."""

from __future__ import annotations

import re
from dataclasses import dataclass
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[1]
CHANNEL = re.compile(r'^\s*channel\s*=\s*"([^"]+)"', re.MULTILINE)
DATED_NIGHTLY = re.compile(r"^nightly-\d{4}-\d{2}-\d{2}$")

# `toolchain: <pin>` inputs to dtolnay/rust-toolchain in workflows.
WORKFLOW_TOOLCHAIN = re.compile(r"^\s+toolchain:\s*([0-9][^\s#]*|nightly-[^\s#]+)\s*$")

# Python constants that pin the compiler a release/wheel lane builds with.
SCRIPT_PINS = {
    ".github/scripts/install_soldr_maturin.py": "SOLDR_TOOLCHAIN",
    ".github/scripts/pep517_daemon_smoke.py": "DEFAULT_RUST_TOOLCHAIN",
    ".github/scripts/win_gnu_link_smoke.py": "TOOLCHAIN",
    "ci/win_wheel_local.py": "RUST_TOOLCHAIN",
}

# Scripts that read rust-toolchain.toml dynamically via _tools.targets.
DYNAMIC_SCRIPT_PINS = {
    ".github/scripts/native_release_build.py": "TOOLCHAIN",
    ".github/scripts/build_release_wheel.py": "SOLDR_TOOLCHAIN",
}


@dataclass(frozen=True)
class WorkflowPin:
    workflow: str
    line: int
    value: str


@dataclass(frozen=True)
class ScriptPin:
    script: str
    value: str


def channel_of(path: Path) -> str:
    match = CHANNEL.search(path.read_text(encoding="utf-8"))
    assert match, f"{path} declares no [toolchain].channel"
    return match.group(1)


def root_pin() -> str:
    return channel_of(REPO_ROOT / "rust-toolchain.toml")


def lint_library_pin() -> str:
    return channel_of(REPO_ROOT / "dylints" / "soldr_dylints" / "rust-toolchain.toml")


def workflow_pins() -> list[WorkflowPin]:
    found = []
    for path in sorted((REPO_ROOT / ".github" / "workflows").glob("*.y*ml")):
        for lineno, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
            match = WORKFLOW_TOOLCHAIN.match(line)
            if match:
                found.append(WorkflowPin(path.name, lineno, match.group(1)))
    return found


def script_pins() -> list[ScriptPin]:
    found = []
    for rel, name in SCRIPT_PINS.items():
        text = (REPO_ROOT / rel).read_text(encoding="utf-8")
        match = re.search(rf'^{name}\s*=\s*"([^"]+)"', text, re.MULTILINE)
        assert match, f"{rel} no longer defines {name}; update SCRIPT_PINS"
        found.append(ScriptPin(rel, match.group(1)))
    return found


def test_stable_and_lint_toolchains_have_published_forge_plugins():
    assert root_pin() == "1.100.1"
    assert lint_library_pin() == "nightly-2026-11-13"
    assert DATED_NIGHTLY.fullmatch(lint_library_pin())


def test_msrv_stays_a_two_component_train():
    manifest = (REPO_ROOT / "Cargo.toml").read_text(encoding="utf-8")
    match = re.search(r'^rust-version\s*=\s*"([^"]+)"', manifest, re.MULTILINE)
    assert match
    assert match.group(1).count(".") == 1, (
        "a dated nightly reports `X.Y.0-nightly`; a patch-level MSRV makes Cargo "
        "refuse it (soldr#3305)"
    )


def test_the_scans_find_the_pins_they_guard():
    """A guard that scans nothing reports clean (soldr#2013)."""
    assert len(workflow_pins()) >= 10
    assert len(script_pins()) == len(SCRIPT_PINS)


def test_every_workflow_toolchain_input_uses_the_root_pin():
    pin = root_pin()
    stale = [
        f"{pin_.workflow}:{pin_.line} toolchain: {pin_.value}"
        for pin_ in workflow_pins()
        if pin_.value != pin
    ]
    assert not stale, f"workflow toolchain inputs differ from {pin}:\n" + "\n".join(
        stale
    )


def test_every_release_script_pin_uses_the_root_pin():
    pin = root_pin()
    stale = [
        f"{pin_.script}: {pin_.value}" for pin_ in script_pins() if pin_.value != pin
    ]
    assert not stale, f"script pins differ from {pin}:\n" + "\n".join(stale)


def test_dynamic_release_script_pins_read_rust_toolchain_toml():
    from conftest import load_script_module

    pin = root_pin()
    for rel, name in DYNAMIC_SCRIPT_PINS.items():
        mod = load_script_module(REPO_ROOT / rel, f"pin_check_{Path(rel).stem}")
        assert getattr(mod, name) == pin, f"{rel}:{name} drifted from {pin}"


def test_soldr_maturin_task_uses_the_root_pin():
    text = (REPO_ROOT / "pyproject.toml").read_text(encoding="utf-8")
    match = re.search(
        r'soldr-maturin\s*=\s*\{\s*RUSTUP_TOOLCHAIN\s*=\s*"([^"]+)"', text
    )
    assert match
    assert match.group(1) == root_pin()
