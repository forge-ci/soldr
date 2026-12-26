"""Ratchets for the #2493 platform-cfg directory boundary."""

import importlib.util
from pathlib import Path
from typing import Any

REPO_ROOT = Path(__file__).resolve().parents[1]
MODULE_PATH = REPO_ROOT / ".github" / "scripts" / "platform_cfg_boundary_ratchet.py"
_spec = importlib.util.spec_from_file_location("boundary_ratchet", MODULE_PATH)
assert _spec is not None
assert _spec.loader is not None
_ratchet = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(_ratchet)
_ratchet_dynamic: Any = _ratchet


def test_workspace_has_zero_boundary_violations() -> None:
    assert _ratchet.violations() == set()


def test_test_examples_and_benches_are_scanned(tmp_path: Path) -> None:
    roots = ["tests", "examples", "benches"]
    original_root = _ratchet_dynamic.SOURCE_ROOT
    test_root = tmp_path / "crates"
    try:
        _ratchet_dynamic.SOURCE_ROOT = test_root
        for root in roots:
            path = test_root / "demo" / root / "host.rs"
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text("#[cfg(windows)] fn host_only() {}", encoding="utf-8")
        assert len(_ratchet.violations()) == 3
    finally:
        _ratchet_dynamic.SOURCE_ROOT = original_root


def test_detector_flags_private_cfg_and_statements() -> None:
    masked = _ratchet.mask_comments_and_strings(
        """
        #[cfg(target_os = "windows")]
        fn private() { if cfg!(unix) {} }
        pub fn outer() {
            #[cfg_attr(windows, allow(dead_code))]
            let _ = 1;
        }
        """
    )
    invocations = _ratchet.platform_cfg_invocations(masked)
    assert len(invocations) == 3, invocations


def test_detector_flags_crate_level_host_cfg() -> None:
    masked = _ratchet.mask_comments_and_strings("#![cfg(unix)]\nfn main() {}")
    assert _ratchet.platform_cfg_invocations(masked) == ["#![cfg(unix)"]


def test_detector_ignores_comments_strings_and_feature_cfgs() -> None:
    masked = _ratchet.mask_comments_and_strings(
        """
        fn neutral() {
            let _ = "#[cfg(windows)]";
            let _ = r###"cfg!(target_os = "linux")"###;
            /* cfg!(unix) */
            #[cfg(feature = "tokio-console")]
            let _ = 1;
        }
        """
    )
    assert _ratchet.platform_cfg_invocations(masked) == []


def test_detector_finds_concrete_tree_references() -> None:
    masked = _ratchet.mask_comments_and_strings(
        "crate::platform_imp::fs::x(); platform_win::y();"
    )
    assert set(_ratchet.concrete_tree_references(masked)) == {
        "platform_imp",
        "platform_win",
    }


def test_detector_finds_native_platform_references() -> None:
    masked = _ratchet.mask_comments_and_strings(
        "use std::os::unix::fs::PermissionsExt; windows_sys::Win32::Foundation::HANDLE;"
    )
    assert set(_ratchet.native_platform_references(masked)) == {
        "std::os::unix",
        "windows_sys",
    }
    masked = _ratchet.mask_comments_and_strings("platform_win32; platform_windows;")
    assert _ratchet.concrete_tree_references(masked) == []


def test_boundary_files_are_never_violations() -> None:
    assert _ratchet.is_boundary(Path("crates/soldr-platform/src/lib.rs"))
    assert _ratchet.is_boundary(
        Path("crates/soldr-platform/src/platform_win/fs/identity.rs")
    )
    assert not _ratchet.is_boundary(
        Path("crates/soldr-platform/src/platform/fs/identity.rs")
    )
    assert not _ratchet.is_boundary(Path("crates/soldr-cli/src/broker_spawn.rs"))


def _legacy_mask_comments_and_strings(source: str) -> str:  # noqa: C901
    """Reference O(N^2) implementation kept solely for differential equivalence tests."""
    import re

    output: list[str] = []
    index = 0
    length = len(source)
    while index < length:
        raw = re.match(r'b?r(#*)"', source[index:])
        if raw:
            hashes = raw.group(1)
            start = index
            index += raw.end()
            terminator = '"' + hashes
            end = source.find(terminator, index)
            if end == -1:
                end = length
            else:
                end += len(terminator)
            for char in source[start:end]:
                output.append("\n" if char == "\n" else " ")
            index = end
            continue
        if source.startswith("//", index):
            while index < length and source[index] != "\n":
                output.append(" ")
                index += 1
            continue
        if source.startswith("/*", index):
            depth = 1
            output.append("  ")
            index += 2
            while index < length and depth:
                if source.startswith("/*", index):
                    depth += 1
                    output.append("  ")
                    index += 2
                elif source.startswith("*/", index):
                    depth -= 1
                    output.append("  ")
                    index += 2
                else:
                    output.append("\n" if source[index] == "\n" else " ")
                    index += 1
            continue
        if source[index] == '"':
            output.append(" ")
            index += 1
            while index < length:
                char = source[index]
                output.append("\n" if char == "\n" else " ")
                index += 1
                if char == "\\" and index < length:
                    output.append(" ")
                    index += 1
                elif char == '"':
                    break
            continue
        output.append(source[index])
        index += 1
    return "".join(output)


def test_fast_mask_matches_legacy_byte_for_byte_on_tricky_rust_edge_cases() -> None:
    cases = [
        # Nested block comments, edge delimiters, unclosed comment
        "/* outer /* inner */ still comment */ fn a() {}",
        "/**/ fn a() {} /*/ unclosed",
        "/*/*/\n#[cfg(windows)]",
        "/* multi\n/* nested\n*/ line\n*/\nfn keep() {}",
        # Raw strings & byte raw strings with hashes and embedded quotes/newlines
        'let a = r"hello #[cfg(windows)]";\nlet b = r#"quote " inside"#;\n',
        'let c = br##"raw\nline2 "# still raw"##; fn ok() {}',
        'let d = br"unterminated raw string #[cfg(unix)]',
        # Normal & byte strings with escapes, continuations, trailing backslash
        'let s = b"escaped \\" quote \\\\ end";\n',
        'let cont = "line1 \\\nline2 \\\\\nline3";\nfn after() {}',
        'let eof_bs = "trailing \\',
        # Char literals and lifetimes
        "fn life<'a, 'static>(x: &'a str) -> char { let _ = 'a'; '\\'' }",
        # Line comments containing quotes and comment openers
        '// "unclosed quote /* /* r###"\n#[cfg(windows)]\nfn real() {}',
        # Mixed identifier ending in r or br before quote
        'foo_r"not really raw in rustc but legacy matches"; br#"x"#; b"y";',
    ]
    for case in cases:
        expected = _legacy_mask_comments_and_strings(case)
        actual = _ratchet.mask_comments_and_strings(case)
        assert actual == expected, f"mismatch for case={case!r}"


def test_fast_mask_matches_legacy_on_real_workspace_rust_files() -> None:
    """Differential parity across real workspace `.rs` files (bounded size for speed)."""
    checked = 0
    for path in sorted((REPO_ROOT / "crates").rglob("*.rs")):
        if path.stat().st_size > 4096:
            continue
        source = path.read_text(encoding="utf-8")
        assert _ratchet.mask_comments_and_strings(
            source
        ) == _legacy_mask_comments_and_strings(source), path.as_posix()
        checked += 1
        if checked >= 60:
            break
    assert checked >= 20
