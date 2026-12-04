"""Unit tests for `cook_dylint_tests_tree.py` (soldr#3159, soldr#3460).

Covers the lockfile-closure guard -- `lint_roots`, `dependency_closure`, and
`diverging_closures`. The cook itself is `soldr ci-test`'s `dylint-cook-*`
stages, tested by the Rust plan/executor suites.
"""

from __future__ import annotations

from pathlib import Path

import pytest
from conftest import load_script_module

SCRIPT = (
    Path(__file__).resolve().parents[1]
    / ".github"
    / "scripts"
    / "cook_dylint_tests_tree.py"
)
REPO_ROOT = Path(__file__).resolve().parents[1]


@pytest.fixture(scope="module")
def cook():
    return load_script_module(SCRIPT, "cook_dylint_tests_tree")


def test_lint_roots_finds_only_dirs_with_a_cargo_toml(tmp_path, cook):
    lints_dir = tmp_path / "dylints"
    lints_dir.mkdir()

    for name in ("zeta_lint", "alpha_lint"):
        crate = lints_dir / name
        crate.mkdir()
        (crate / "Cargo.toml").write_text("[workspace]\n", encoding="utf-8")

    decoy = lints_dir / "not_a_crate"
    decoy.mkdir()
    (decoy / "README.md").write_text("not a manifest\n", encoding="utf-8")

    roots = cook.lint_roots(tmp_path)

    assert roots == [lints_dir / "alpha_lint", lints_dir / "zeta_lint"]


def test_lint_roots_on_the_real_repo_returns_the_combined_library(cook):
    assert cook.lint_roots(REPO_ROOT) == [REPO_ROOT / "dylints" / "soldr_dylints"]


def test_dependency_closure_excludes_the_crates_own_entry(tmp_path, cook):
    """The root package is the one entry guaranteed to differ between crates."""
    crate = tmp_path / "my_lint"
    crate.mkdir()
    (crate / "Cargo.lock").write_text(
        "version = 4\n\n"
        '[[package]]\nname = "my_lint"\nversion = "0.1.0"\n\n'
        '[[package]]\nname = "libc"\nversion = "0.2.1"\nchecksum = "abc"\n',
        encoding="utf-8",
    )

    assert cook.dependency_closure(crate) == frozenset(
        {cook.LockedPackage("libc", "0.2.1", "abc")}
    )


def test_diverging_closures_names_only_the_crates_that_differ(tmp_path, cook):
    """A divergent crate is reported; matching ones are not."""

    def crate(name: str, libc_version: str) -> Path:
        root = tmp_path / name
        root.mkdir()
        (root / "Cargo.lock").write_text(
            "version = 4\n\n"
            f'[[package]]\nname = "{name}"\nversion = "0.1.0"\n\n'
            f'[[package]]\nname = "libc"\nversion = "{libc_version}"\n',
            encoding="utf-8",
        )
        return root

    reference = crate("a_lint", "0.2.1")
    same = crate("b_lint", "0.2.1")
    drifted = crate("c_lint", "0.2.2")

    assert cook.diverging_closures([reference, same, drifted]) == ["c_lint"]
    assert cook.diverging_closures([reference, same]) == []
    assert cook.diverging_closures([]) == []


def test_diverging_closures_ignores_a_differing_root_package_name(tmp_path, cook):
    """Crates with identical deps agree even though their own names differ."""

    def crate(name: str) -> Path:
        root = tmp_path / name
        root.mkdir()
        (root / "Cargo.lock").write_text(
            "version = 4\n\n"
            f'[[package]]\nname = "{name}"\nversion = "0.1.0"\n\n'
            '[[package]]\nname = "libc"\nversion = "0.2.1"\n',
            encoding="utf-8",
        )
        return root

    assert cook.diverging_closures([crate("a_lint"), crate("z_lint")]) == []
