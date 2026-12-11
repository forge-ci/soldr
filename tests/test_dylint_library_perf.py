"""Performance contract for the soldr_dylints lint library (soldr#4776).

`dylint_linting::init_config(sess)` runs `cargo metadata --no-deps` once per
checked crate to locate a `dylint.toml`. None of soldr's lints read
configuration, so the call only spawned ~35 Cargo processes per Dylint run.
"""

from __future__ import annotations

import re
import tomllib
from pathlib import Path

LIB_RS = Path(__file__).parents[1] / "dylints" / "soldr_dylints" / "src" / "lib.rs"
SRC_DIR = LIB_RS.parent


def _code(text: str) -> str:
    """Drop line comments so prose that names a call does not count."""
    return "\n".join(line.split("//", 1)[0] for line in text.splitlines())


def test_register_lints_does_not_spawn_cargo_metadata() -> None:
    assert "init_config" not in _code(LIB_RS.read_text(encoding="utf-8"))


def test_no_lint_reads_dylint_configuration() -> None:
    # If a lint starts reading dylint.toml, init_config must come back.
    pattern = re.compile(
        r"\bconfig_or_default\b|\bconfig_toml\b|dylint_linting::config"
    )
    offenders = [
        path.name
        for path in sorted(SRC_DIR.glob("*.rs"))
        if pattern.search(_code(path.read_text(encoding="utf-8")))
    ]
    assert offenders == []


def test_lint_library_is_optimized() -> None:
    # The late passes walk every expression of every checked crate; an -O0
    # build made them the slow part of a warm Dylint run (soldr#4776).
    manifest = LIB_RS.parents[1] / "Cargo.toml"
    profile = tomllib.loads(manifest.read_text(encoding="utf-8"))["profile"]["release"]
    assert int(profile["opt-level"]) >= 2


def test_late_lints_share_one_pass() -> None:
    # Six late passes each looked up every expression's source file; one
    # merged pass looks it up once and skips unlinted expression kinds.
    code = _code(LIB_RS.read_text(encoding="utf-8"))
    assert code.count("register_late_lint_pass") == 1


def test_extern_blocks_are_matched_structurally() -> None:
    # `span_to_snippet` re-read the source text of every item in scope.
    process = (SRC_DIR / "ban_raw_process_creation.rs").read_text(encoding="utf-8")
    assert "span_to_snippet" not in _code(process)
    assert "ItemKind::ForeignMod" in process
