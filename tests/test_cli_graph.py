"""Architectural dependency report fixtures for soldr#4962."""

import gzip
from pathlib import Path

from conftest import load_script_module

GRAPH = load_script_module(Path(__file__).parents[1] / "ci" / "cli_graph.py")


def test_diamond_and_indirect_sibling() -> None:
    edges = [
        GRAPH.Edge(a, b, GRAPH.EdgeKind.NORMAL, "", "Cargo.toml", b)
        for a, b in [("cli", "a"), ("cli", "b"), ("a", "core"), ("b", "core")]
    ]
    view = GRAPH.analyze(edges, {"a": 4, "core": 1, "b": 3, "cli": 2})
    assert view.independent == [GRAPH.Siblings("a", "b")]
    assert view.longest_chain == [["cli"], ["a"], ["core"]]
    assert view.chain_weight == 7
    assert view.dependents["core"].transitive == ["a", "b", "cli"]
    edges.extend(
        [
            GRAPH.Edge("a", "helper", GRAPH.EdgeKind.NORMAL, "", "a", "helper"),
            GRAPH.Edge("helper", "b", GRAPH.EdgeKind.NORMAL, "", "helper", "b"),
        ]
    )
    chain = GRAPH.analyze(edges)
    assert not chain.cycles
    assert not chain.independent
    assert chain.longest_chain == [["cli"], ["a"], ["helper"], ["b"], ["core"]]


def test_workspace_contexts(tmp_path: Path) -> None:
    (tmp_path / "Cargo.toml").write_text(
        '[workspace.dependencies]\nshared = {package = "base", path = "crates/base"}\n'
    )
    for name, deps in [
        ("app", "[target.'cfg(unix)'.dependencies]\nshared = { workspace = true }"),
        (
            "base",
            '[dev-dependencies]\napp = {path = "../app"}\n'
            '[build-dependencies]\nutil = {path = "../util"}',
        ),
        ("util", ""),
    ]:
        directory = tmp_path / "crates" / name
        directory.mkdir(parents=True)
        (directory / "Cargo.toml").write_text(f'[package]\nname = "{name}"\n{deps}\n')
    edges = GRAPH.manifest_edges(tmp_path)
    assert (
        GRAPH.Edge(
            "app",
            "base",
            GRAPH.EdgeKind.NORMAL,
            "cfg(unix)",
            "crates/app/Cargo.toml",
            "shared",
        )
        in edges
    )
    assert {e.kind for e in edges} == {
        GRAPH.EdgeKind.NORMAL,
        GRAPH.EdgeKind.BUILD,
        GRAPH.EdgeKind.DEV,
    }
    assert not GRAPH.analyze(edges).cycles
    assert not GRAPH.analyze(edges, kinds=("normal", "build")).cycles
    assert GRAPH.analyze(edges, kinds=("normal", "dev")).cycles


def test_module_cycle_and_alias_provenance(tmp_path: Path) -> None:
    (tmp_path / "lib.rs").write_text(
        "mod a; mod b; mod c; pub use b::{foo as alias, bar};\n"
        "pub use soldr_core::core;\n#[cfg(test)] mod checks;\n"
    )
    (tmp_path / "a.rs").write_text(
        "use crate::{alias, core::Thing};\n"
        'fn f(){ let x = "crate::c::fake"; } // crate::c\n'
        "#[cfg(test)] mod internal { use crate::c; }\n"
        "fn unknown(){crate::missing::run()}\n"
    )
    (tmp_path / "b.rs").write_text("#[cfg(unix)]\nuse super::a;\n")
    (tmp_path / "c.rs").write_text("use crate::b;\n")
    (tmp_path / "checks.rs").write_text("use crate::a;\n")
    edges = GRAPH.module_edges(tmp_path, {"soldr_core": "soldr-core"})
    view = GRAPH.analyze(edges)
    assert [[e.site for e in cycle] for cycle in view.cycles] == [["a.rs:1", "b.rs:2"]]
    assert view.cycles[0][1].condition == "unix"
    assert view.longest_chain == [["c"], ["a", "b"], ["soldr-core"]]
    assert {(e.source, e.target) for e in edges if e.kind is GRAPH.EdgeKind.DEV} == {
        ("a", "c"),
        ("checks", "a"),
    }
    assert [e.via for e in edges if e.target is None] == ["missing"]


def test_include_glob_and_test_path(tmp_path: Path) -> None:
    (tmp_path / "lib.rs").write_text(
        "mod command; mod helpers; pub(crate) use helpers::*;\n"
    )
    (tmp_path / "helpers.rs").write_text("pub(crate) fn helper() {}\n")
    (tmp_path / "command.rs").write_text(
        'include!("body.rs");\n'
        '#[cfg(all(unix, test))]\n#[path = "extra.rs"]\nmod checks;\n'
    )
    (tmp_path / "body.rs").write_text(
        """fn run() { let _ = '"'; let _ = r#"crate::ghost"#; crate::helper() }"""
    )
    (tmp_path / "extra.rs").write_text("use crate::helpers::helper;\n")
    assert GRAPH.module_edges(tmp_path, {}) == [
        GRAPH.Edge(
            "command", "helpers", GRAPH.EdgeKind.NORMAL, "", "body.rs:1", "helper"
        ),
        GRAPH.Edge(
            "command",
            "helpers",
            GRAPH.EdgeKind.DEV,
            "all(unix, test)",
            "extra.rs:1",
            "helpers",
        ),
    ]


def test_normal_library_weight_ignores_test_copy(tmp_path: Path) -> None:
    sample = tmp_path / "sample.json"
    sample.write_text(
        '{"report":{"units":['
        '{"package":"a","target":"","duration":2.1},'
        '{"package":"a","target":"lib (test)","duration":4.2}]}}'
    )
    assert GRAPH.library_seconds(sample) == {"a": GRAPH.LibraryTiming(2.1)}
    compressed = tmp_path / "sample.json.gz"
    compressed.write_bytes(gzip.compress(sample.read_bytes()))
    assert GRAPH.library_seconds(compressed) == {"a": GRAPH.LibraryTiming(2.1)}
