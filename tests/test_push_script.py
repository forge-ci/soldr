"""./push delegates to the prooft runner and attests lint only
(ci.yml GATE-014/017/019)."""

from __future__ import annotations

import re
import sys
import tomllib
from pathlib import Path
from types import SimpleNamespace

import yaml
from conftest import load_script_module

ROOT = Path(__file__).resolve().parents[1]


def test_push_execs_prooft_from_one_pin() -> None:
    text = (ROOT / "push").read_text(encoding="utf-8")
    assert re.search(r"forge-ci/prooft@[0-9a-f]{40}", text)
    assert '"prooft", "--push", *sys.argv[1:]' in text


def test_push_defaults_both_prooft_and_python_lint_to_main() -> None:
    text = (ROOT / "push").read_text(encoding="utf-8")
    assert 'base = target.base or "main"' in text
    assert "SOLDR_PUSH_BASE=base" in text
    assert '["--base", base]' in text


def test_push_runs_no_tests_and_no_bypass() -> None:
    text = (ROOT / "push").read_text(encoding="utf-8")
    for flag in ("--test", "--no-lint", "--no-proof", "--no-attest"):
        assert flag not in text, flag


def test_push_declares_parallel_all_target_rust_and_conditional_python_lint() -> None:
    policy = yaml.safe_load((ROOT / "ci-attestations.yml").read_text(encoding="utf-8"))
    assert policy["lanes"] == {
        "rust": {"stage": "lint", "run": ["python3", "ci/push_lint.py"]}
    }
    manifest = tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf-8"))
    targets = manifest["workspace"]["metadata"]["soldr"]["targets"]
    assert {
        gate for gate, spec in policy["gates"].items() if spec["lane"] == "rust"
    } == {
        f"rust/{target}/{check}" for target in targets for check in ("clippy", "dylint")
    }
    assert "rust/all/lint" not in policy["gates"]
    assert "python/all/lint" not in policy["gates"]
    for check in ("basedpyright", "ruff-check", "ruff-format"):
        assert policy["gates"][f"python/all/{check}"] == {"lane": "py-static"}
    assert policy["gates"]["python/all/unchanged"] == {"lane": "py-static"}


def test_prooft_admission_runs_hosted_python_checks() -> None:
    workflow = yaml.safe_load(
        (ROOT / ".github" / "workflows" / "ci.yml").read_text(encoding="utf-8")
    )
    job = workflow["jobs"]["ci-mode"]
    gate = next(step for step in job["steps"] if step.get("id") == "gate")
    assert gate["if"] == "${{ steps.mode.outputs.prooft_attested != 'true' }}"
    legacy_checkout = next(
        step for step in job["steps"] if step.get("with", {}).get("path") == ".ci-lint"
    )
    mode = next(step for step in job["steps"] if step.get("id") == "mode")
    assert job["steps"].index(legacy_checkout) < job["steps"].index(mode)
    assert mode["env"]["PYTHONPATH"] == ".ci-lint"
    assert job["outputs"]["skip_lint"] == "${{ steps.gate.outputs.skip_lint }}"
    assert any(
        step.get("run", "").endswith("ci/local_gate.py --lane lint")
        for step in workflow["jobs"]["lint"]["steps"]
    )


def test_all_target_runner_checks_the_native_host_and_each_cross_target(
    monkeypatch,
) -> None:
    monkeypatch.syspath_prepend(str(ROOT / "ci"))
    runner = load_script_module(ROOT / "ci" / "push_rust_lint.py")
    host = "x86_64-unknown-linux-gnu"
    windows = "aarch64-pc-windows-msvc"
    mac = "aarch64-apple-darwin"
    plan = list(runner.rust_lint_commands([windows, host, mac], host))
    assert [(check.tool, check.target) for check in plan] == [
        (tool, target)
        for tool in ("clippy", "dylint")
        for target in (host, windows, mac)
    ]
    for check in plan:
        args = check.command
        assert args[:3] == ("soldr", "cargo", check.tool)
        if check.target == host:
            assert "--target" not in args
        else:
            index = args.index("--target")
            assert args[index + 1] == check.target


def test_ci_requires_both_checks_for_base_and_candidate_targets(monkeypatch) -> None:
    selector = load_script_module(ROOT / ".github" / "scripts" / "ci_mode.py")
    base_target = "x86_64-unknown-linux-gnu"
    head_target = "aarch64-apple-darwin"
    valid = {"rust/all/lint"}
    verdict = SimpleNamespace(malformed=False, ok=valid.__contains__)

    def show(_verb: str, spec: str) -> str:
        target = base_target if spec == "base:Cargo.toml" else head_target
        return f'[workspace.metadata.soldr]\ntargets = ["{target}"]'

    repo = SimpleNamespace(
        git=SimpleNamespace(run=show), verify=lambda *_a, **_kw: verdict
    )
    prooft = SimpleNamespace(open=lambda _path: repo, Policy=SimpleNamespace(parse=str))
    monkeypatch.setitem(sys.modules, "prooft", prooft)
    assert not selector.verify_prooft("head", "base", ROOT)
    valid.update(f"rust/{base_target}/{check}" for check in ("clippy", "dylint"))
    valid.add(f"rust/{head_target}/clippy")
    assert not selector.verify_prooft("head", "base", ROOT)
    valid.add(f"rust/{head_target}/dylint")
    assert selector.verify_prooft("head", "base", ROOT)
