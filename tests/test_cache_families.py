"""Cache family lineage rules for the hosted target archive store."""

from pathlib import Path

from conftest import load_script_module

guard = load_script_module(
    Path(__file__).resolve().parents[1] / ".github/scripts/cache_families.py",
    "cache_families_lineage",
)


def test_target_archives_keep_one_lineage_per_target_and_component_set() -> None:
    prefix = "target-archives-v1-x86_64-pc-windows-msvc-wasm32-wasip1-threads-"
    old, new = "a" * 64, "b" * 64
    lineage = guard.lineage_of(prefix + old)
    assert guard.lineage_of(prefix + new) == lineage
    assert guard.lineage_of(prefix.replace("msvc", "gnu") + old) != lineage
    assert guard.lineage_of(prefix.replace("threads", "other") + old) != lineage
    assert guard.lineage_of(prefix + "a" * 63) != lineage
    assert guard.lineage_of("rustup-" + old) != guard.lineage_of("rustup-" + new)
