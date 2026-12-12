"""soldr#4779: the soldr-platform API-parity guard behind the orthogonal matrix."""

from __future__ import annotations

from pathlib import Path

from conftest import load_script_module

ROOT = Path(__file__).resolve().parents[1]
MODULE = load_script_module(ROOT / ".github" / "scripts" / "platform_api_parity.py")


def test_the_clean_tree_is_arch_invariant() -> None:
    assert MODULE.check_tree(ROOT) == []


def test_an_arch_gated_public_item_fails() -> None:
    source = """
#[cfg(target_arch = "aarch64")]
pub fn page_size() -> usize { 16384 }
"""
    [violation] = MODULE.check_source("x.rs", source)
    assert "x.rs:3" in violation and "arch/env cfg" in violation


def test_an_env_gated_public_item_behind_other_attributes_fails() -> None:
    source = """
#[cfg(all(unix, target_env = "musl"))]
#[must_use]
pub struct MuslOnly;
"""
    assert len(MODULE.check_source("x.rs", source)) == 1


def test_private_and_crate_visible_arch_branches_are_allowed() -> None:
    source = """
#[cfg(target_env = "gnu")]
fn running_glibc_version() -> Option<String> { None }
#[cfg(not(target_env = "gnu"))]
pub(crate) fn running_glibc_version() -> Option<String> { None }
"""
    assert MODULE.check_source("x.rs", source) == []


def test_public_signatures_may_not_name_arch_varying_c_types() -> None:
    assert MODULE.check_source("x.rs", "pub fn name(p: *const c_char) -> i32;")
    assert MODULE.check_source(
        "x.rs", "pub fn stat(\n    path: &Path,\n    out: &mut libc::stat,\n) -> bool {"
    )
    assert MODULE.check_source("x.rs", "pub struct S {\n    pub raw: c_long,\n}")
    assert MODULE.check_source("x.rs", "fn private(p: *const c_char) {}") == []
    assert (
        MODULE.check_source("x.rs", "pub fn ok(p: &CStr) -> i32 { // c_char\n}") == []
    )
