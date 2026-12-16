"""Enforce workspace layer directions, sibling independence, and cycle freedom (soldr#4821, soldr#4964).

Architecture layers (lower rank -> higher rank; dependencies may only flow
downward to strictly lower-ranked layers, never upward or sideways within a
sibling group):

  Layer 0 (leaf):      soldr-platform
  Layer 1 (core):      soldr-core, soldr-nextest-wrapper
  Layer 2 (services):  soldr-fetch, soldr-cache
  Layer 3 (runtime):   soldr-daemon, soldr-agent
  Layer 4 (CLI libs):  soldr-cli-build, soldr-cli-diagnostics, soldr-cli-remote
  Layer 5 (frontdoor): soldr-cli
"""

from __future__ import annotations

from collections import deque
from collections.abc import Mapping
from pathlib import Path

from conftest import load_script_module

ROOT = Path(__file__).resolve().parents[1]
GRAPH = load_script_module(ROOT / "ci" / "crate_graph.py", "soldr_cli_graph")

WORKSPACE_LAYERS: dict[str, int] = {
    "soldr-platform": 0,
    "soldr-core": 1,
    "soldr-nextest-wrapper": 1,
    "soldr-fetch": 2,
    "soldr-cache": 2,
    "soldr-daemon": 3,
    "soldr-agent": 3,
    "soldr-cli-build": 4,
    "soldr-cli-diagnostics": 4,
    "soldr-cli-remote": 4,
    "soldr-cli": 5,
}

SIBLING_GROUPS: tuple[frozenset[str], ...] = (
    frozenset({"soldr-cli-build", "soldr-cli-diagnostics", "soldr-cli-remote"}),
)


def _shortest_path(
    deps: Mapping[str, frozenset[str]], start: str, goal: str
) -> list[str] | None:
    """Return the shortest directed path `start -> ... -> goal` (at least 1 edge)."""
    queue: deque[list[str]] = deque()
    seen: set[str] = set()
    for nxt in sorted(deps.get(start, ())):
        if nxt == goal:
            return [start, nxt]
        if nxt not in seen:
            seen.add(nxt)
            queue.append([start, nxt])
    while queue:
        path = queue.popleft()
        tail = path[-1]
        for nxt in sorted(deps.get(tail, ())):
            if nxt == goal:
                return [*path, nxt]
            if nxt not in seen:
                seen.add(nxt)
                queue.append([*path, nxt])
    return None


def _cycle_violations(crates: Mapping[str, frozenset[str]]) -> list[str]:
    violations: list[str] = []
    for name in sorted(crates):
        cycle = _shortest_path(crates, name, name)
        if cycle is not None:
            violations.append(f"cycle: {' -> '.join(cycle)}")
    return violations


def _layer_violations(
    crates: Mapping[str, frozenset[str]], layers: Mapping[str, int]
) -> list[str]:
    violations: list[str] = []
    for src in sorted(crates):
        src_rank = layers.get(src)
        if src_rank is None:
            continue
        for dst in sorted(crates[src]):
            dst_rank = layers.get(dst)
            if dst_rank is not None and dst_rank > src_rank:
                violations.append(
                    f"upward layer edge (L{src_rank} -> L{dst_rank}): {src} -> {dst}"
                )
    return violations


def _sibling_violations(
    crates: Mapping[str, frozenset[str]], sibling_groups: tuple[frozenset[str], ...]
) -> list[str]:
    violations: list[str] = []
    for group in sibling_groups:
        ordered = sorted(group)
        for src in ordered:
            for dst in ordered:
                if src == dst:
                    continue
                path = _shortest_path(crates, src, dst)
                if path is not None:
                    kind = "direct" if len(path) == 2 else "indirect"
                    violations.append(f"{kind} sibling dependency: {' -> '.join(path)}")
    return violations


def find_graph_violations(
    crates: Mapping[str, frozenset[str]],
    *,
    layers: Mapping[str, int] = WORKSPACE_LAYERS,
    sibling_groups: tuple[frozenset[str], ...] = SIBLING_GROUPS,
) -> list[str]:
    """Return every cycle, upward layer edge, or direct/indirect sibling edge."""
    return [
        *_cycle_violations(crates),
        *_layer_violations(crates, layers),
        *_sibling_violations(crates, sibling_groups),
    ]


def test_cli_libraries_can_compile_in_parallel() -> None:
    libraries = {"soldr-cli-build", "soldr-cli-diagnostics", "soldr-cli-remote"}
    crates = {crate.name: crate.deps for crate in GRAPH.workspace_crates(ROOT)}
    assert libraries <= crates.keys()
    assert libraries <= crates["soldr-cli"]
    for library in libraries:
        closure = GRAPH.dependency_closure(ROOT, (library,))
        assert closure & (libraries | {"soldr-cli"}) == {library}


def test_workspace_crate_graph_respects_layers_siblings_and_acyclicity() -> None:
    crates = {
        crate.name: frozenset(crate.deps) for crate in GRAPH.workspace_crates(ROOT)
    }
    violations = find_graph_violations(crates)
    assert violations == [], "Crate graph violations:\n  " + "\n  ".join(violations)


def test_guard_catches_indirect_sibling_edge_cycle_and_upward_layer_edge() -> None:
    """RED -> GREEN synthetic fixtures proving each guard rule prints the offending path."""
    # Indirect sibling dependency: soldr-cli-build -> helper -> soldr-cli-remote
    indirect = {
        "soldr-cli-build": frozenset({"helper"}),
        "helper": frozenset({"soldr-cli-remote"}),
        "soldr-cli-remote": frozenset(),
        "soldr-cli-diagnostics": frozenset(),
    }
    indirect_v = find_graph_violations(indirect)
    assert any(
        "indirect sibling dependency: soldr-cli-build -> helper -> soldr-cli-remote"
        in v
        for v in indirect_v
    ), indirect_v

    # Upward layer edge: soldr-core (L1) -> soldr-daemon (L3)
    upward = {
        "soldr-core": frozenset({"soldr-daemon"}),
        "soldr-daemon": frozenset(),
    }
    upward_v = find_graph_violations(upward)
    assert any(
        "upward layer edge (L1 -> L3): soldr-core -> soldr-daemon" in v
        for v in upward_v
    ), upward_v

    # Cycle: a -> b -> a
    cyclic = {
        "a": frozenset({"b"}),
        "b": frozenset({"a"}),
    }
    cyclic_v = find_graph_violations(cyclic)
    assert any("cycle: a -> b -> a" in v for v in cyclic_v), cyclic_v
