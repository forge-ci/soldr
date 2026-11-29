"""./push delegates to the prooft runner and attests lint only
(ci.yml GATE-014/017/019)."""

from __future__ import annotations

import importlib.util
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


def _push_gate():
    spec = importlib.util.spec_from_file_location(
        "soldr_push_gate", ROOT / "ci" / "push_gate.py"
    )
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.path.insert(0, str(ROOT / "ci"))
    spec.loader.exec_module(module)
    return module


def test_push_execs_prooft_from_one_pin() -> None:
    text = (ROOT / "push").read_text(encoding="utf-8")
    assert re.search(r"forge-ci/prooft@[0-9a-f]{40}", text)
    assert '"prooft", "--push", *sys.argv[1:]' in text


def test_push_runs_no_tests_and_no_bypass() -> None:
    text = (ROOT / "push").read_text(encoding="utf-8")
    for flag in ("--test", "--no-lint", "--no-proof", "--no-attest"):
        assert flag not in text, flag


def test_lint_lane_runs_the_local_gate_at_the_ci_toml_pin() -> None:
    gate = _push_gate()
    argv = gate.gate_argv()
    assert argv[-3:] == ["ci-lint", "local-gate", "run"]
    assert any(gate.CI_LINT_REF in part for part in argv)
    text = (ROOT / "ci-attestations.yml").read_text(encoding="utf-8")
    assert "ci/push_gate.py]" in text and "stage: lint" in text
    assert "  ci-lint:\n    stage: lint" in text


def test_lint_lane_drops_only_its_own_records_for_prooft() -> None:
    gate = _push_gate()
    deps = 'Ci-Attestation: {"gate":"rust/all/deps","lane":"ci-lint"}'
    fmt = 'Ci-Attestation: {"gate":"rust/all/fmt","lane":"rust"}'
    message = f"subject\n\nLocal-Gate: v1 tree=abc\n{fmt}\n{deps}\n"
    trimmed = gate.without_lane(message)
    assert deps not in trimmed
    assert fmt in trimmed and "Local-Gate: v1 tree=abc" in trimmed
