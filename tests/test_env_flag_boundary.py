"""The soldr#2740 environment-flag boundary, scanned over every workspace file."""

import asyncio
import importlib.util
import sys
from pathlib import Path
from typing import Any
from unittest.mock import AsyncMock

REPO_ROOT = Path(__file__).resolve().parents[1]
MODULE_PATH = REPO_ROOT / ".github" / "scripts" / "env_flag_boundary.py"
_spec = importlib.util.spec_from_file_location("env_flag_boundary", MODULE_PATH)
assert _spec is not None
assert _spec.loader is not None
_boundary = importlib.util.module_from_spec(_spec)
sys.modules["env_flag_boundary"] = _boundary
_spec.loader.exec_module(_boundary)
_boundary_dynamic: Any = _boundary


def test_workspace_has_zero_violations(monkeypatch: Any) -> None:
    monkeypatch.chdir(REPO_ROOT)
    assert _boundary.violations() == []


def test_a_copied_on_set_alternation_is_caught() -> None:
    source = 'matches!(v, "1" | "true" | "yes" | "on")'
    assert len(_boundary.hand_rolled_spelling_sets(source)) == 1


def test_an_incomplete_off_set_alternation_is_still_caught() -> None:
    # soldr#2740's defects were incomplete sets; a partial copy must trip it.
    source = '!matches!(v, "0" | "false" | "no")'
    assert len(_boundary.hand_rolled_spelling_sets(source)) == 1


def test_a_test_array_listing_the_spellings_is_not_flagged() -> None:
    truthy = 'for v in ["1", "true", "yes", "on"] { assert!(flag_value(v)); }'
    falsy = 'for v in ["", "0", "false", "no", "off"] { assert!(!flag_value(v)); }'
    assert _boundary.hand_rolled_spelling_sets(truthy) == []
    assert _boundary.hand_rolled_spelling_sets(falsy) == []


def test_an_unrelated_two_value_match_does_not_fire() -> None:
    assert _boundary.hand_rolled_spelling_sets('matches!(mode, "on" | "auto")') == []


def test_prose_naming_the_spellings_is_ignored() -> None:
    source = '// accepts "1" | "true" | "yes" | "on"\nlet x = 1;'
    assert _boundary.hand_rolled_spelling_sets(source) == []


def test_the_definition_site_is_out_of_scope() -> None:
    assert not _boundary.in_scope(Path("crates/soldr-core/src/core/env_flag.rs"))
    assert _boundary.in_scope(Path("crates/soldr-cli/src/wrapper.rs"))


def test_tests_examples_and_benches_are_scanned(tmp_path: Path) -> None:
    # Dylint now checks only `--lib --bins` (soldr#4776); this scan is what
    # still covers integration tests, examples and benches.
    original_root = _boundary_dynamic.SOURCE_ROOT
    test_root = tmp_path / "crates"
    try:
        _boundary_dynamic.SOURCE_ROOT = test_root
        for root in ("src", "tests", "examples", "benches"):
            path = test_root / "demo" / root / "flag.rs"
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(
                'fn on(v: &str) -> bool { matches!(v, "1" | "true") }',
                encoding="utf-8",
            )
        assert len(_boundary.violations()) == 4
    finally:
        _boundary_dynamic.SOURCE_ROOT = original_root


def test_python_hand_rolled_truthy_and_falsy_sets_are_caught() -> None:
    on_src = (
        'enabled = _env.get(EnvKey.FOO, "").strip().lower() in {"1", "true", "yes"}\n'
    )
    off_src = 'disabled = raw in ("0", "false", "no", "off")\n'
    eq_src = 'hosted = _env.get(EnvKey.SOLDR_SIGNED_MAIN_LINT) == "true"\n'
    assert len(_boundary.python_hand_rolled_flag_sets(on_src)) == 1
    assert len(_boundary.python_hand_rolled_flag_sets(off_src)) == 1
    assert len(_boundary.python_hand_rolled_flag_sets(eq_src)) == 1


def test_python_env_flag_ok_escape_and_definition_site() -> None:
    escaped = 'MODES = ("0", "false", "off", "default")  # env-flag-ok: domain mode\n'
    assert _boundary.python_hand_rolled_flag_sets(escaped) == []
    assert not _boundary.python_in_scope("src/soldr/_env.py")
    assert not _boundary.python_in_scope("tests/test_env_typed_python.py")
    assert _boundary.python_in_scope("ci/push_rust_lint.py")


def test_workspace_has_zero_python_violations() -> None:
    assert asyncio.run(_boundary.scan_python(REPO_ROOT)) == {}


def test_python_zero_tolerance_fails_unconditionally(monkeypatch: Any) -> None:
    fake_findings = _boundary.PythonFindingsByFile(
        {
            "ci/bad.py": [
                _boundary.PythonFlagFinding(
                    line=12, detail="direct env == 'true'/'false' comparison"
                )
            ]
        }
    )
    monkeypatch.setattr(_boundary_dynamic, "violations", lambda: [])
    monkeypatch.setattr(
        _boundary_dynamic,
        "scan_python",
        AsyncMock(side_effect=lambda _root: fake_findings),
    )
    assert _boundary.main([]) == 1

    monkeypatch.setattr(
        _boundary_dynamic,
        "scan_python",
        AsyncMock(side_effect=lambda _root: _boundary.PythonFindingsByFile()),
    )
    assert _boundary.main([]) == 0
