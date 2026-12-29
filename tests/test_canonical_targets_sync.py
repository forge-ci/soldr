"""Canonical Rust <-> JSON <-> Python `TargetTriple` sync tests (#5753 Item #5b)."""

from __future__ import annotations

import ast
import json
import re
import sys
import tomllib
from pathlib import Path

import pytest
from conftest import load_script_module

REPO_ROOT = Path(__file__).resolve().parents[1]
if str(REPO_ROOT / "ci") not in sys.path:
    sys.path.insert(0, str(REPO_ROOT / "ci"))

from _tools.targets import (  # noqa: E402
    CANONICAL_TARGET_TRIPLES,
    CANONICAL_TARGETS_PATH,
    RUST_TOOLCHAIN_PATH,
    TargetAbi,
    TargetArch,
    TargetOs,
    TargetTriple,
    load_canonical_target_triples,
    load_release_included_triples,
    parse_target_triple,
    read_rust_toolchain_channel,
    try_parse_target_triple,
)

SCRIPTS = REPO_ROOT / ".github" / "scripts"


def test_python_target_triple_matches_canonical_targets_json_byte_for_byte() -> None:
    loaded = load_canonical_target_triples(CANONICAL_TARGETS_PATH)
    assert loaded == CANONICAL_TARGET_TRIPLES
    payload = json.loads(CANONICAL_TARGETS_PATH.read_text(encoding="utf-8"))
    json_triples = tuple(row["triple"] for row in payload["targets"])
    py_triples = tuple(t.as_str() for t in CANONICAL_TARGET_TRIPLES)
    assert py_triples == json_triples
    assert len(py_triples) == 9


def test_load_canonical_target_triples_rejects_drift(tmp_path: Path) -> None:
    drifted = tmp_path / "canonical-targets.json"
    drifted.write_text(
        json.dumps(
            {"schema_version": 1, "targets": [{"triple": "x86_64-unknown-linux-gnu"}]}
        ),
        encoding="utf-8",
    )
    with pytest.raises(ValueError, match="drifted"):
        load_canonical_target_triples(drifted)


def test_python_target_triple_matches_rust_soldr_core_constants() -> None:
    canonical_rs = (
        REPO_ROOT / "crates" / "soldr-core" / "src" / "core" / "canonical_targets.rs"
    ).read_text(encoding="utf-8")
    match = re.search(
        r"pub const CANONICAL_TARGETS[^=]*= &\[(.*?)\];", canonical_rs, re.DOTALL
    )
    assert match is not None
    rust_str_list = tuple(re.findall(r'"([^"]+)"', match.group(1)))
    assert tuple(t.as_str() for t in CANONICAL_TARGET_TRIPLES) == rust_str_list

    triple_rs = (
        REPO_ROOT / "crates" / "soldr-core" / "src" / "core" / "target_triple.rs"
    ).read_text(encoding="utf-8")
    typed_match = re.search(
        r"pub const CANONICAL_TARGET_TRIPLES[^=]*= &\[(.*?)\];",
        triple_rs,
        re.DOTALL,
    )
    assert typed_match is not None
    rust_const_names = tuple(
        re.findall(r"TargetTriple::([A-Z0-9_]+)", typed_match.group(1))
    )
    py_member_names = tuple(t.name for t in CANONICAL_TARGET_TRIPLES)
    assert py_member_names == rust_const_names


def test_target_triple_predicates_cover_every_canonical_target() -> None:
    expected = {
        TargetTriple.X86_64_PC_WINDOWS_MSVC: (
            TargetArch.X86_64,
            TargetOs.WINDOWS,
            TargetAbi.MSVC,
            ".exe",
            "zip",
        ),
        TargetTriple.X86_64_PC_WINDOWS_GNU: (
            TargetArch.X86_64,
            TargetOs.WINDOWS,
            TargetAbi.GNU,
            ".exe",
            "zip",
        ),
        TargetTriple.AARCH64_PC_WINDOWS_MSVC: (
            TargetArch.AARCH64,
            TargetOs.WINDOWS,
            TargetAbi.MSVC,
            ".exe",
            "zip",
        ),
        TargetTriple.X86_64_APPLE_DARWIN: (
            TargetArch.X86_64,
            TargetOs.DARWIN,
            TargetAbi.NONE,
            "",
            "tar.gz",
        ),
        TargetTriple.AARCH64_APPLE_DARWIN: (
            TargetArch.AARCH64,
            TargetOs.DARWIN,
            TargetAbi.NONE,
            "",
            "tar.gz",
        ),
        TargetTriple.X86_64_UNKNOWN_LINUX_GNU: (
            TargetArch.X86_64,
            TargetOs.LINUX,
            TargetAbi.GNU,
            "",
            "tar.gz",
        ),
        TargetTriple.AARCH64_UNKNOWN_LINUX_GNU: (
            TargetArch.AARCH64,
            TargetOs.LINUX,
            TargetAbi.GNU,
            "",
            "tar.gz",
        ),
        TargetTriple.X86_64_UNKNOWN_LINUX_MUSL: (
            TargetArch.X86_64,
            TargetOs.LINUX,
            TargetAbi.MUSL,
            "",
            "tar.gz",
        ),
        TargetTriple.AARCH64_UNKNOWN_LINUX_MUSL: (
            TargetArch.AARCH64,
            TargetOs.LINUX,
            TargetAbi.MUSL,
            "",
            "tar.gz",
        ),
    }
    assert set(expected) == set(CANONICAL_TARGET_TRIPLES)
    for triple, (arch, os_, abi, exe, archive) in expected.items():
        assert TargetTriple.parse(triple.as_str()) is triple
        assert parse_target_triple(f"  {triple.as_str()}\n") is triple
        assert str(triple) == triple.as_str()
        assert triple.arch is arch
        assert triple.target_os is os_
        assert triple.abi is abi
        assert triple.is_windows is (os_ is TargetOs.WINDOWS)
        assert triple.is_darwin is (os_ is TargetOs.DARWIN)
        assert triple.is_linux is (os_ is TargetOs.LINUX)
        assert triple.is_unix is (os_ is not TargetOs.WINDOWS)
        assert triple.is_gnu is (abi is TargetAbi.GNU)
        assert triple.is_musl is (abi is TargetAbi.MUSL)
        assert triple.is_msvc is (abi is TargetAbi.MSVC)
        assert triple.is_windows_msvc is (
            os_ is TargetOs.WINDOWS and abi is TargetAbi.MSVC
        )
        assert triple.is_windows_gnu is (
            os_ is TargetOs.WINDOWS and abi is TargetAbi.GNU
        )
        assert triple.is_linux_gnu is (os_ is TargetOs.LINUX and abi is TargetAbi.GNU)
        assert triple.is_linux_musl is (os_ is TargetOs.LINUX and abi is TargetAbi.MUSL)
        assert triple.is_x86_64 is (arch is TargetArch.X86_64)
        assert triple.is_aarch64 is (arch is TargetArch.AARCH64)
        assert triple.exe_suffix == exe
        assert triple.archive_ext == archive


@pytest.mark.parametrize(
    "bad_triple",
    [
        "",
        "x86_64-pc-windows-gnullvm",
        "aarch64-pc-windows-gnullvm",
        "x86_64-unknown-linux-gnux32",
        "x86_64-unknown-linux-gnueabihf",
        "x86_64-pc-windows-msvc-extra",
        "x86_64-apple-darwin-foo",
        "riscv64gc-unknown-linux-gnu",
    ],
)
def test_parse_rejects_abi_variants_and_unknown_triples(bad_triple: str) -> None:
    assert try_parse_target_triple(bad_triple) is None
    with pytest.raises(ValueError, match="unsupported target triple"):
        TargetTriple.parse(bad_triple)


def test_release_included_triples_matches_contract() -> None:
    included = load_release_included_triples()
    assert len(included) == 8
    assert TargetTriple.X86_64_PC_WINDOWS_GNU not in included
    assert TargetTriple.X86_64_PC_WINDOWS_MSVC in included


def test_windows_gnu_classified_as_windows_across_release_scripts() -> None:
    """RED -> GREEN: `-pc-windows-gnu` must be treated as Windows (`.exe`), not Linux/Unix."""
    release_artifacts = load_script_module(
        SCRIPTS / "release_artifacts.py", "release_artifacts_sync_check"
    )
    assert release_artifacts.binary_suffix("x86_64-pc-windows-gnu") == ".exe"
    assert release_artifacts.binary_suffix("x86_64-pc-windows-msvc") == ".exe"
    assert release_artifacts.binary_suffix("aarch64-pc-windows-msvc") == ".exe"
    assert release_artifacts.binary_suffix("x86_64-unknown-linux-gnu") == ""

    archive_smoke = load_script_module(
        SCRIPTS / "release_archive_smoke.py", "release_archive_smoke_sync_check"
    )
    assert (
        archive_smoke.native_arch_match("Windows", "x86_64", "x86_64-pc-windows-gnu")
        is True
    )
    assert (
        archive_smoke.native_arch_match("Linux", "x86_64", "x86_64-pc-windows-gnu")
        is False
    )

    smoke_release = load_script_module(
        REPO_ROOT / "ci" / "smoke_release_artifacts.py",
        "smoke_release_artifacts_sync_check",
    )
    assert smoke_release.exe_suffix("x86_64-pc-windows-gnu") == ".exe"


def test_native_release_build_reads_toolchain_from_rust_toolchain_toml() -> None:
    """RED -> GREEN: native_release_build.TOOLCHAIN must come from rust-toolchain.toml."""
    expected = tomllib.loads(RUST_TOOLCHAIN_PATH.read_text(encoding="utf-8"))[
        "toolchain"
    ]["channel"]
    assert read_rust_toolchain_channel() == expected
    mod = load_script_module(
        SCRIPTS / "native_release_build.py", "native_release_build_sync_check"
    )
    assert mod.TOOLCHAIN == expected
    src = (SCRIPTS / "native_release_build.py").read_text(encoding="utf-8")
    assert f'TOOLCHAIN = "{expected}"' not in src, (
        "native_release_build.py must read TOOLCHAIN from rust-toolchain.toml, not hardcode it"
    )


def test_targets_module_is_stdlib_only() -> None:
    targets_py = REPO_ROOT / "ci" / "_tools" / "targets.py"
    tree = ast.parse(targets_py.read_text(encoding="utf-8"))
    imported: set[str] = set()
    for node in ast.walk(tree):
        if isinstance(node, ast.Import):
            imported.update(alias.name.split(".")[0] for alias in node.names)
        elif isinstance(node, ast.ImportFrom) and node.module:
            imported.add(node.module.split(".")[0])
    non_stdlib = {
        name
        for name in imported
        if name != "__future__" and name not in sys.stdlib_module_names
    }
    assert not non_stdlib, non_stdlib
