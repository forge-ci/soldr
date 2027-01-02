"""Guard tests for `ci/check_zccache_feature_graph.py` (soldr#2901)."""

from __future__ import annotations

from pathlib import Path
from typing import TYPE_CHECKING, Protocol

import pytest
from conftest import load_script_module

if TYPE_CHECKING:
    from _tools import SoldrCommandResult

SCRIPT = Path(__file__).resolve().parents[1] / "ci" / "check_zccache_feature_graph.py"
# Loading the script puts ci/ on sys.path, which makes `_tools` importable below.
_GUARD = load_script_module(SCRIPT, "check_zccache_feature_graph")


class RunTree(Protocol):
    """The real signature of the guard's `_run_tree`."""

    def __call__(
        self,
        soldr: str,
        package: str,
        *,
        edges: str | None = None,
        invert: str | None = None,
    ) -> SoldrCommandResult: ...


@pytest.fixture(scope="module")
def guard():
    return _GUARD


def completed(
    returncode: int, stdout: str = "", stderr: str = ""
) -> SoldrCommandResult:
    from _tools import (
        CleanupState,
        PartialOutputStatus,
        PipeDrainState,
        SoldrCommandResult,
    )

    return SoldrCommandResult(
        returncode=returncode,
        stdout=stdout,
        stderr=stderr,
        partial=PartialOutputStatus(
            stdout=PipeDrainState.COMPLETE,
            stderr=PipeDrainState.COMPLETE,
            cleanup=CleanupState.NOT_NEEDED,
        ),
    )


def tree_returning(result: SoldrCommandResult) -> RunTree:
    """A typed stand-in for `_run_tree` that answers every query with `result`."""

    def run_tree(
        soldr: str,
        package: str,
        *,
        edges: str | None = None,
        invert: str | None = None,
    ) -> SoldrCommandResult:
        return result

    return run_tree


def test_repository_manifests_match_the_settled_feature_set(guard) -> None:
    assert guard._check_manifest_features() == []


def test_manifest_feature_set_is_exactly_as_settled(guard) -> None:
    # soldr#3053: soldr-cli requests `formatter` + `mimalloc-allocator`,
    # soldr-daemon requests `mimalloc-allocator`, soldr-cache requests none.
    assert guard.MANIFEST_FEATURES["crates/soldr-cli/Cargo.toml"] == [
        "formatter",
        "mimalloc-allocator",
    ]
    assert guard.MANIFEST_FEATURES["crates/soldr-cache/Cargo.toml"] == []
    assert guard.MANIFEST_FEATURES["crates/soldr-cli-remote/Cargo.toml"] == []
    assert guard.MANIFEST_FEATURES["crates/soldr-daemon/Cargo.toml"] == [
        "mimalloc-allocator"
    ]


def test_cli_and_its_expansion_are_all_forbidden(guard) -> None:
    # Every feature `cli` turns on is independently a way back in, so each
    # must be named. `formatter` is deliberately absent: soldr-cli needs it.
    assert "cli" in guard.FORBIDDEN_FEATURES
    assert "formatter" not in guard.FORBIDDEN_FEATURES
    for expansion in ("daemon-entry", "download-client", "gha", "symbols"):
        assert expansion in guard.FORBIDDEN_FEATURES


def test_normal_tree_without_the_archive_stack_passes(guard) -> None:
    assert not guard._check_no_normal_archive_stack(
        "soldr",
        run_tree=tree_returning(
            completed(0, "soldr-cli v0.9.13\n`-- zccache v1.13.22\n")
        ),
    )


def test_normal_tree_with_sevenz_fails(guard) -> None:
    failures = guard._check_no_normal_archive_stack(
        "soldr",
        run_tree=tree_returning(completed(0, "`-- sevenz-rust2 v0.19.0\n")),
    )

    assert len(failures) == 1
    assert "normal dependency path to sevenz-rust2" in failures[0]


def test_normal_tree_command_error_fails_closed(guard) -> None:
    failures = guard._check_no_normal_archive_stack(
        "soldr",
        run_tree=tree_returning(completed(101, stderr="metadata failed")),
    )

    assert len(failures) == 1
    assert "could not inspect normal dependency tree" in failures[0]
    assert "metadata failed" in failures[0]


def test_feature_tree_flags_a_restored_cli_feature(guard) -> None:
    tree = (
        'zccache v1.13.22\n|-- zccache feature "cli"\n|-- zccache feature "formatter"\n'
    )
    failures = guard._check_tree(
        "soldr",
        "soldr-cli",
        required_features=("formatter",),
        forbidden_features=guard.FORBIDDEN_FEATURES,
        run_tree=tree_returning(completed(0, tree)),
    )

    assert len(failures) == 1
    assert "forbidden zccache feature 'cli'" in failures[0]


def test_feature_tree_flags_a_missing_required_feature(guard) -> None:
    tree = 'zccache v1.13.22\n|-- zccache feature "default"\n'
    failures = guard._check_tree(
        "soldr",
        "soldr-cli",
        required_features=("formatter",),
        forbidden_features=guard.FORBIDDEN_FEATURES,
        run_tree=tree_returning(completed(0, tree)),
    )

    assert failures == ["soldr-cli: must resolve zccache/formatter"]


def test_feature_tree_command_error_fails_closed(guard) -> None:
    failures = guard._check_tree(
        "soldr",
        "soldr-cache",
        required_features=(),
        forbidden_features=guard.FORBIDDEN_FEATURES,
        run_tree=tree_returning(completed(101, stderr="boom")),
    )

    assert len(failures) == 1
    assert "could not inspect zccache features" in failures[0]
