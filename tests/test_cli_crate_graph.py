"""Keep the CLI libraries independently schedulable by Cargo (soldr#4821)."""

from pathlib import Path

from conftest import load_script_module

ROOT = Path(__file__).resolve().parents[1]
GRAPH = load_script_module(ROOT / "ci" / "crate_graph.py", "soldr_cli_graph")


def test_cli_libraries_can_compile_in_parallel() -> None:
    libraries = {"soldr-cli-build", "soldr-cli-diagnostics", "soldr-cli-remote"}
    crates = {crate.name: crate.deps for crate in GRAPH.workspace_crates(ROOT)}
    assert libraries <= crates.keys()
    assert libraries <= crates["soldr-cli"]
    for library in libraries:
        closure = GRAPH.dependency_closure(ROOT, (library,))
        assert closure & (libraries | {"soldr-cli"}) == {library}
