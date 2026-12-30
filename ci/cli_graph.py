"""Advisory workspace and Rust module graph for CLI partition experiments.

The scheduling gate in crate_graph.py intentionally unions all dependency
contexts. Keep this analysis separate so findings can never skip gate work.
"""

from __future__ import annotations

import argparse
import gzip
import json
import re
import tomllib
from collections import defaultdict, deque
from collections.abc import Iterator, Sequence
from dataclasses import asdict, dataclass, field
from enum import Enum
from graphlib import TopologicalSorter
from itertools import combinations
from pathlib import Path
from typing import NamedTuple, NewType


class EdgeKind(Enum):
    NORMAL = "normal"
    DEV = "dev"
    BUILD = "build"


def parse_edge_kind(raw: EdgeKind | str) -> EdgeKind:
    if isinstance(raw, EdgeKind):
        return raw
    for member in EdgeKind:
        if member.value == raw:
            return member
    raise ValueError(f"unknown edge kind: {raw!r}")


GraphNode = NewType("GraphNode", str)


@dataclass(frozen=True)
class Edge:
    source: GraphNode
    target: str | None
    kind: EdgeKind
    condition: str
    site: str
    via: str


@dataclass(frozen=True)
class Siblings:
    left: str
    right: str


@dataclass(frozen=True)
class Consumers:
    transitive: list[str]


@dataclass(frozen=True)
class Analysis:
    components: list[tuple[str, ...]]
    cycles: list[list[Edge]]
    longest_chain: list[list[str]]
    chain_weight: float
    independent: list[Siblings]
    dependents: dict[str, Consumers]


# stringly: edge
def manifest_edges(root: Path) -> list[Edge]:
    """Resolve renamed path dependencies, including [workspace.dependencies]."""
    manifests = sorted((root / "crates").glob("*/Cargo.toml"))
    names = {p.parent.name for p in manifests}
    workspace = tomllib.loads((root / "Cargo.toml").read_text()).get("workspace", {})
    shared = workspace.get("dependencies", {})
    result = []
    for manifest in manifests:
        data = tomllib.loads(manifest.read_text())
        site = manifest.relative_to(root).as_posix()
        for cfg, table in [("", data), *data.get("target", {}).items()]:
            for key, kind in (
                ("dependencies", EdgeKind.NORMAL),
                ("dev-dependencies", EdgeKind.DEV),
                ("build-dependencies", EdgeKind.BUILD),
            ):
                for alias, spec in table.get(key, {}).items():
                    if isinstance(spec, dict) and spec.get("workspace"):
                        spec = shared.get(alias)
                    if isinstance(spec, dict) and "path" in spec:
                        target = spec.get("package", alias)
                        if target in names:
                            result.append(
                                Edge(
                                    GraphNode(data["package"]["name"]),
                                    target,
                                    kind,
                                    cfg,
                                    site,
                                    alias,
                                )
                            )
    return result


@dataclass(frozen=True)
class Neighbors:
    direct: dict[str, Edge] = field(default_factory=dict)


@dataclass(frozen=True)
class Witness:
    edges: list[Edge]


@dataclass(frozen=True, order=True)
class Chain:
    weight: float
    groups: list[list[str]]


Adjacency = dict[str, Neighbors]


def paths(start: str, graph: Adjacency) -> dict[str, Witness]:
    """Shortest witness from start to each dependency, including a cycle to start."""
    result: dict[str, Witness] = {}
    todo = deque([start])
    while todo:
        source = todo.popleft()
        for target, edge in graph[source].direct.items():
            if target not in result:
                result[target] = Witness([*result.get(source, Witness([])).edges, edge])
                if target != start:
                    todo.append(target)
    return result


def analyze(
    edges: list[Edge],
    weights: dict[str, float] | None = None,
    kinds: tuple[EdgeKind | str, ...] = (EdgeKind.NORMAL,),
    siblings: Sequence[str] | None = None,
) -> Analysis:
    """Contract mutually reachable nodes, then find the longest weighted chain."""
    allowed = {parse_edge_kind(kind) for kind in kinds}
    graph: Adjacency = defaultdict(Neighbors)
    for edge in edges:
        if edge.kind in allowed and edge.target is not None:
            graph[edge.source].direct.setdefault(edge.target, edge)
            graph.setdefault(edge.target, Neighbors())
    reach = {name: paths(name, graph) for name in sorted(graph)}
    groups = {
        name: tuple(sorted({name} | {peer for peer in deps if name in reach[peer]}))
        for name, deps in reach.items()
    }
    cycles = [
        reach[first][first].edges
        for first, *_ in sorted(set(groups.values()))
        if first in reach[first]
    ]
    dag: dict[tuple[str, ...], set[tuple[str, ...]]] = defaultdict(set)
    for name, group in groups.items():
        dag[group].update(groups[d] for d in graph[name].direct if groups[d] != group)
    chains: dict[tuple[str, ...], Chain] = {}
    for group in TopologicalSorter(dag).static_order():
        chain = max((chains[d] for d in dag[group]), default=Chain(0.0, []))
        own = sum(weights.get(n, 0.0) for n in group) if weights is not None else 1
        chains[group] = Chain(chain.weight + own, [list(group), *chain.groups])
    longest = max(chains.values(), default=Chain(0.0, []))
    candidates = (
        sorted(reach) if siblings is None else sorted(set(siblings) & reach.keys())
    )
    independent = [
        Siblings(a, b)
        for a, b in combinations(candidates, 2)
        if b not in reach[a] and a not in reach[b]
    ]
    dependents = {
        a: Consumers([b for b in reach if b != a and a in reach[b]]) for a in reach
    }
    return Analysis(
        sorted(set(groups.values())),
        cycles,
        longest.groups,
        longest.weight,
        independent,
        dependents,
    )


# Deliberately lexical. Preserve source offsets so edges remain inspectable.
_NON_CODE = re.compile(
    r'//[^\n]*|/\*.*?\*/|\b(?:b|c)?r(\#*)".*?"\1|"(?:\\.|[^"\\])*"|\'[{};"]\'', re.S
)
_CFG = re.compile(r"#\[cfg\(([^\]]+)\)\]")
_MODULE = re.compile(
    r'(?:(#\[path\s*=\s*"([^"]+)"\])\s*)?(?:pub(?:\(crate\))?\s+)?mod\s+(\w+)\s*;'
)
_USE = re.compile(r"\buse\s+([^;]+);")


@dataclass(frozen=True)
class Condition:
    start: int
    end: int
    expression: str


def cfg_ranges(code: str, raw: str) -> Iterator[Condition]:
    """Attach cfg to the next declaration or block, including inline tests."""
    for attr in _CFG.finditer(code):
        depth = 0
        for mark in re.finditer("[{};]", code[attr.end() :]):
            depth += {"{": 1, "}": -1, ";": 0}[mark[0]]
            if depth == 0:
                yield Condition(
                    attr.end(),
                    attr.end() + mark.end(),
                    raw[attr.start(1) : attr.end(1)],
                )
                break


@dataclass(frozen=True)
class Module:
    path: Path
    group: str
    depth: int
    inherited: tuple[str, ...]


@dataclass(frozen=True)
class Source(Module):
    code: str
    raw: str
    conditions: list[Condition]

    def cfg(self, offset: int) -> tuple[str, ...]:
        return self.inherited + tuple(
            c.expression for c in self.conditions if c.start <= offset < c.end
        )


def sources(src: Path) -> Iterator[Source]:
    """Follow mod, path and literal include declarations rather than filename guesses."""
    todo = [Module(src / "lib.rs", "", 0, ())]
    seen = set()
    while todo:
        module = todo.pop()
        path = module.path
        if path in seen or not path.is_file():
            continue
        seen.add(path)
        raw = path.read_text()
        code = _NON_CODE.sub(lambda m: " " * len(m[0]), raw)
        unit = Source(
            path,
            module.group,
            module.depth,
            module.inherited,
            code,
            raw,
            list(cfg_ranges(code, raw)),
        )
        yield unit
        base = (
            path.parent if path.name in ("mod.rs", "lib.rs") else path.with_suffix("")
        )
        for decl in _MODULE.finditer(raw):
            if not code[decl.start(3)].strip():
                continue
            name = decl[3]
            if decl[2]:
                child = path.parent / decl[2]
            else:
                child = base / f"{name}.rs"
                if not child.exists():
                    child = base / name / "mod.rs"
            todo.append(
                Module(
                    child, unit.group or name, unit.depth + 1, unit.cfg(decl.start())
                )
            )
        for include in re.finditer(r'include!\("([^"]+\.rs)"\)', raw):
            if code[include.start()].strip():
                todo.append(
                    Module(
                        path.parent / include[1],
                        unit.group,
                        unit.depth,
                        unit.cfg(include.start()),
                    )
                )


def imports(tree: str) -> Iterator[tuple[str, ...]]:
    """Expand grouped use trees and retain aliases as the final component."""
    prefix, sep, tail = tree.strip().partition("{")
    if not sep:
        yield tuple(re.split(r"\s*::\s*|\s+as\s+", prefix))
        return
    depth = start = 0
    for i, char in enumerate(tail):
        if not depth and char in ",}":
            if child := tail[start:i].strip():
                yield from imports(prefix + child)
            start = i + 1
        depth += (char == "{") - (char == "}")


@dataclass(frozen=True)
class Reexport:
    origin: str
    alias: str


# stringly: edge
def reexports(unit: Source) -> Iterator[Reexport]:
    for stmt in re.finditer(
        r"(?:^|(?<=;))[ \t]*(pub(?:\(crate\))? )?use ([^;]+);", unit.code, re.M
    ):
        if unit.group and not stmt[1]:
            continue
        for parts in imports(stmt[2]):
            first, *rest = parts
            if first in ("crate", "self") and rest:
                first = rest[0]
            yield Reexport(first, parts[-1])


def resolve_root_names(files: list[Source], names: dict[str, str]) -> None:
    """Resolve explicit facade re-exports and follow local glob re-exports."""
    names.update({f.group: f.group for f in files if f.group})
    todo = [""]
    seen = set()
    while todo:
        group = todo.pop()
        if group in seen:
            continue
        seen.add(group)
        for unit in files:
            if unit.group != group or unit.depth > 1:
                continue
            for item in re.finditer(
                r"^pub(?:\(crate\))? (?:async )?(?:fn|type|struct|enum|const|static) (\w+)",
                unit.code,
                re.M,
            ):
                names[item[1]] = group or "lib"
            for item_alias in reexports(unit):
                if item_alias.alias == "*":
                    todo.append(item_alias.origin)
                elif item_alias.origin in names:
                    names[item_alias.alias] = names[item_alias.origin]


@dataclass(frozen=True)
class Reference:
    offset: int
    symbol: str


# stringly: edge
def references(unit: Source, external: dict[str, str]) -> Iterator[Reference]:
    # Direct paths (including simple imports) and grouped imports at the root.
    for path in re.finditer(r"\b(crate::|(?:super::)+)(\w+)", unit.code):
        if path[1] == "crate::" or path[1] == "super::" * unit.depth:
            yield Reference(path.start(), path[2])
    for stmt in _USE.finditer(unit.code):
        if stmt[1].startswith(("crate::{", "super::" * unit.depth + "{")):
            for parts in imports(stmt[1]):
                yield Reference(
                    stmt.start(), parts[unit.depth if parts[0] == "super" else 1]
                )
    for path in re.finditer(r"\b(\w+)::", unit.code):
        if path[1] in external:
            yield Reference(path.start(), path[1])


# stringly: edge
def is_test(cfg: str) -> bool:
    return cfg == "test" or bool(
        re.fullmatch(r"all\((?:[^(),]+,\s*)*test(?:,\s*[^(),]+)*\)", cfg)
    )


def module_edges(src: Path, external: dict[str, str]) -> list[Edge]:
    files = list(sources(src))
    names = external.copy()
    resolve_root_names(files, names)
    edges = []
    for unit in files:
        if not unit.group:
            continue
        for ref in references(unit, external):
            offset, via = ref.offset, ref.symbol
            target = names.get(via)
            if target == unit.group:
                continue
            conditions = unit.cfg(offset)
            dev = any(is_test(c) for c in conditions)
            line = unit.raw.count("\n", 0, offset) + 1
            site = f"{unit.path.relative_to(src).as_posix()}:{line}"
            edges.append(
                Edge(
                    GraphNode(unit.group),
                    target,
                    EdgeKind.DEV if dev else EdgeKind.NORMAL,
                    " && ".join(conditions),
                    site,
                    via,
                )
            )
    return sorted(set(edges), key=lambda e: (e.site, e.via))


@dataclass(frozen=True)
class LibraryTiming:
    seconds: float


@dataclass(frozen=True)
class Report:
    package: str
    manifest_edges: list[Edge]
    workspace: Analysis
    workspace_with_build: Analysis
    workspace_with_tests: Analysis
    module_edges: list[Edge]
    modules: Analysis
    module_test_cycles: list[list[Edge]]
    library_seconds: dict[str, LibraryTiming] | None
    weighted_chain: Analysis | None


def library_seconds(sample: Path) -> dict[str, LibraryTiming]:
    """Only use normal libraries. A workspace test build may compile a second copy."""
    data = (
        gzip.decompress(sample.read_bytes())
        if sample.suffix == ".gz"
        else sample.read_bytes()
    )
    units = json.loads(data)["report"]["units"]
    seconds = {
        u["package"]: LibraryTiming(u["duration"]) for u in units if u["target"] == ""
    }
    if not seconds:
        raise ValueError("timing sample contains no normal libraries")
    return seconds


def report(root: Path, package: str, sample: Path | None) -> Report:
    edges = manifest_edges(root)
    external = {
        e.via.replace("-", "_"): e.target
        for e in edges
        if e.source == package and e.target is not None
    }
    src = root / "crates" / package / "src"
    if not (src / "lib.rs").is_file():
        raise ValueError(f"no library in {src}")
    modules = module_edges(src, external)
    groups = sorted({e.source for e in modules if e.kind is EdgeKind.NORMAL})
    weights = library_seconds(sample) if sample else None
    return Report(
        package,
        edges,
        analyze(edges),
        analyze(edges, kinds=(EdgeKind.NORMAL, EdgeKind.BUILD)),
        analyze(edges, kinds=(EdgeKind.NORMAL, EdgeKind.BUILD, EdgeKind.DEV)),
        modules,
        analyze(modules, siblings=groups),
        analyze(modules, kinds=(EdgeKind.NORMAL, EdgeKind.DEV), siblings=[]).cycles,
        weights,
        analyze(edges, {name: time.seconds for name, time in weights.items()})
        if weights
        else None,
    )


class _CliArgs(NamedTuple):
    package: str
    sample: Path | None


def parse_cli_args(parser: argparse.ArgumentParser) -> _CliArgs:
    raw = parser.parse_args()
    return _CliArgs(package=raw.package, sample=raw.sample)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--package", default="soldr-cli")
    parser.add_argument("--sample", type=Path, help="cli_partition sample.json")
    args = parse_cli_args(parser)
    result = report(Path(__file__).resolve().parents[1], args.package, args.sample)
    print(
        json.dumps(
            asdict(result),
            sort_keys=True,
            default=lambda value: value.value if isinstance(value, Enum) else value,
        )
    )


if __name__ == "__main__":
    main()
