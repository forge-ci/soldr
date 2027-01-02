"""Guard the shared nightly for Soldr builds, releases, Clippy and Dylint (#5935).

The tree-wide scans (soldr#5953) read every tracked file except ``_vender/``
(synced from upstream) and test data (``tests/`` and ``test_*`` files). A
``FROM rust:<version>`` base image is not a pin: it only bootstraps rustup, and
the repository's ``rust-toolchain.toml`` selects the compiler. A floating
``stable`` names no version, so it is not a pin either.
"""

from __future__ import annotations

import re
from collections.abc import Callable
from dataclasses import dataclass
from pathlib import Path
from types import ModuleType

from soldr._process import run_captured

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
# Each script's module-level pin, read by name so a rename is a visible failure.
DYNAMIC_SCRIPT_PINS: dict[str, Callable[[ModuleType], str]] = {
    ".github/scripts/native_release_build.py": lambda mod: mod.TOOLCHAIN,
    ".github/scripts/build_release_wheel.py": lambda mod: mod.SOLDR_TOOLCHAIN,
}


# An exact compiler: a patch release or a dated nightly.
EXACT = r"(?:1\.\d+\.\d+|nightly-\d{4}-\d{2}-\d{2})"

# Ways a script, Dockerfile or workflow selects a compiler by exact version.
SELECTORS = re.compile(
    rf"""(?:rustup\s+default\s+
          |--default-toolchain[\s=]+
          |toolchain\s+install\s+
          |--toolchain[\s=]+
          |channel\s*=\s*\\?["']
          |(?:cargo|rustc|"car""go")\s+\+
        )({EXACT})""",
    re.VERBOSE,
)

# `dylint_linting = "..."`, `{ version = "..." }` forms included.
DYLINT_DEPENDENCY = re.compile(
    r'^(dylint_[a-z_]+)\s*=\s*(?:\{[^}]*?\bversion\s*=\s*)?"([^"]+)"', re.MULTILINE
)
LOCKED_PACKAGE = re.compile(
    r'^name = "(dylint_[a-z_]+)"\nversion = "([^"]+)"', re.MULTILINE
)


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


def test_build_and_lint_use_the_same_published_nightly():
    assert root_pin() == lint_library_pin() == "nightly-2026-11-13"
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
    for rel, pin_of in DYNAMIC_SCRIPT_PINS.items():
        mod = load_script_module(REPO_ROOT / rel, f"pin_check_{Path(rel).stem}")
        assert pin_of(mod) == pin, f"{rel} drifted from {pin}"


def test_soldr_maturin_task_uses_the_root_pin():
    text = (REPO_ROOT / "pyproject.toml").read_text(encoding="utf-8")
    match = re.search(
        r'soldr-maturin\s*=\s*\{\s*RUSTUP_TOOLCHAIN\s*=\s*"([^"]+)"', text
    )
    assert match
    assert match.group(1) == root_pin()


def tracked_files() -> list[str]:
    out = run_captured(
        ["git", "ls-files", "-z"],
        cwd=REPO_ROOT,
        check=True,
        capture_output=True,
        text=True,
    ).stdout
    return [
        rel
        for rel in out.split("\0")
        if rel
        and not rel.startswith(("_vender/", "tests/"))
        and "/tests/" not in rel
        and not Path(rel).name.startswith("test_")
    ]


def read(rel: str) -> str:
    return (REPO_ROOT / rel).read_text(encoding="utf-8")


def toolchain_files() -> list[str]:
    return [
        rel
        for rel in tracked_files()
        if Path(rel).name in ("rust-toolchain", "rust-toolchain.toml")
    ]


def selector_files() -> list[str]:
    return [
        rel
        for rel in tracked_files()
        if rel.endswith((".yml", ".yaml", ".sh", ".py", ".ps1"))
        or "Dockerfile" in Path(rel).name
    ]


def pinned_dylint() -> str:
    from conftest import load_script_module

    guard = load_script_module(
        REPO_ROOT / ".github" / "scripts" / "check_dylint_driver_assets.py",
        "pin_check_dylint_assets",
    )
    return guard.pinned_dylint_version(read(guard.KNOWN_TOOLS_RELATIVE))


def test_the_tree_scans_find_the_files_they_guard():
    assert {
        "rust-toolchain.toml",
        "dylints/soldr_dylints/rust-toolchain.toml",
        "bench/dylint_fixture/rust-toolchain.toml",
    } <= set(toolchain_files())
    assert "docker/cook-shared-cache/Dockerfile" in selector_files()
    assert DYLINT_DEPENDENCY.search(read("ci/fixtures/dylint-cache/lint/Cargo.toml"))
    assert LOCKED_PACKAGE.search(read("bench/dylint_fixture/Cargo.lock"))


def test_every_toolchain_file_uses_the_root_pin():
    pin = root_pin()
    stale = [
        f"{rel}: {channel_of(REPO_ROOT / rel)}"
        for rel in toolchain_files()
        if channel_of(REPO_ROOT / rel) != pin
    ]
    assert not stale, f"toolchain files differ from {pin}:\n" + "\n".join(stale)


def test_every_exact_toolchain_selector_uses_the_root_pin():
    pin = root_pin()
    stale = [
        f"{rel}:{lineno}: {match.group(1)}"
        for rel in selector_files()
        for lineno, line in enumerate(read(rel).splitlines(), 1)
        for match in SELECTORS.finditer(line)
        if not line.lstrip().startswith("#") and match.group(1) != pin
    ]
    assert not stale, f"compiler selections differ from {pin}:\n" + "\n".join(stale)


def test_every_dylint_crate_pin_uses_the_managed_dylint_version():
    version = pinned_dylint()
    stale: list[str] = []
    for rel in tracked_files():
        if Path(rel).name == "Cargo.toml":
            pattern, expected = DYLINT_DEPENDENCY, f"={version}"
        elif Path(rel).name == "Cargo.lock":
            pattern, expected = LOCKED_PACKAGE, version
        else:
            continue
        stale += [
            f"{rel}: {match.group(1)} {match.group(2)} (want {expected})"
            for match in pattern.finditer(read(rel))
            if match.group(2) != expected
        ]
    assert not stale, "Dylint crate pins differ:\n" + "\n".join(stale)
