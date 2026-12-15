"""Smoke tests for the Expert Cargo Internals Agent Skill (soldr#5037)."""

from __future__ import annotations

import os
import sqlite3
import time
from pathlib import Path

from conftest import load_script_module

ROOT = Path(__file__).resolve().parents[1]
SKILL_DIR = ROOT / "docs" / "skills" / "cargo-cache-internals"
INSPECTOR = load_script_module(
    SKILL_DIR / "inspect_cargo_cache.py", "soldr_cargo_cache_inspector"
)


def test_cargo_internals_skill_doc_covers_required_sections() -> None:
    text = (SKILL_DIR / "SKILL.md").read_text(encoding="utf-8")
    for required in [
        "registry_index",
        "registry_src",
        "git_checkout",
        "invoked.timestamp",
        "build-dir-new-layout",
        "CARGO_LOG=cargo::core::compiler::fingerprint=info",
        "never hardlinks",
        "mode=ro",
    ]:
        assert required in text, f"missing {required!r} in SKILL.md"


def test_inspector_diagnoses_mtime_skew_and_path_leak_read_only(
    tmp_path: Path,
) -> None:
    cargo_home = tmp_path / "cargo-home"
    cargo_home.mkdir()
    db_path = cargo_home / ".global-cache"
    con = sqlite3.connect(db_path)
    con.executescript(
        """
        CREATE TABLE registry_index (id INTEGER PRIMARY KEY, name TEXT UNIQUE, timestamp INTEGER);
        CREATE TABLE registry_src (registry_id INTEGER, name TEXT, size INTEGER, timestamp INTEGER);
        CREATE TABLE registry_crate (registry_id INTEGER, name TEXT, size INTEGER, timestamp INTEGER);
        CREATE TABLE git_db (id INTEGER PRIMARY KEY, name TEXT UNIQUE, timestamp INTEGER);
        CREATE TABLE git_checkout (git_id INTEGER, name TEXT, size INTEGER, timestamp INTEGER);
        INSERT INTO registry_index VALUES (1, 'index.crates.io-test', 100);
        INSERT INTO registry_src VALUES (1, 'serde-1.0.230', 1024, 100);
        """
    )
    con.commit()
    con.close()
    db_mtime_before = db_path.stat().st_mtime_ns

    repo = tmp_path / "repo"
    src_file = repo / "src" / "lib.rs"
    src_file.parent.mkdir(parents=True)
    src_file.write_text("pub fn ok() {}\n", encoding="utf-8")

    target_dir = repo / "target"
    out_dir = target_dir / "debug" / "build" / "demo" / "0123456789abcdef" / "out"
    out_dir.mkdir(parents=True)
    fp_unit = target_dir / "debug" / ".fingerprint" / "demo-0123456789abcdef"
    fp_unit.mkdir(parents=True)
    invoked = fp_unit / "invoked.timestamp"
    invoked.write_text("", encoding="utf-8")
    old_ts = time.time() - 600
    os.utime(invoked, (old_ts, old_ts))

    (fp_unit / "lib-demo.d").write_text(
        f"demo.rlib: {src_file} /foreign/worktree/target/debug/build/demo/out/gen.rs\n",
        encoding="utf-8",
    )

    report = INSPECTOR.inspect_target_dir(target_dir, cargo_home, repo)
    assert report.layout == "build-dir-new-layout"
    assert report.fingerprint_units == 1
    assert report.global_cache.db_exists is True
    assert report.global_cache.registry_src_count == 1
    kinds = {f.kind for f in report.findings}
    assert "mtime_skew" in kinds
    assert "path_leak" in kinds
    # Read-only guarantee: .global-cache mtime is untouched.
    assert db_path.stat().st_mtime_ns == db_mtime_before
