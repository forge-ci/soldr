"""./push delegates to the prooft runner and attests lint only
(ci.yml GATE-014/017/019)."""

from __future__ import annotations

import re
import tomllib
from pathlib import Path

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
    } | {"general/all/lint-policy", "rust/all/ci-static"}
    assert "rust/all/lint" not in policy["gates"]
    assert "python/all/lint" not in policy["gates"]
    for check in ("basedpyright", "ruff-check", "ruff-format"):
        assert policy["gates"][f"python/all/{check}"] == {"lane": "py-static"}
    assert policy["gates"]["python/all/unchanged"] == {"lane": "py-static"}


def test_hosted_lint_fallback_and_python_tests_are_separate_jobs() -> None:
    workflow = yaml.safe_load(
        (ROOT / ".github" / "workflows" / "ci.yml").read_text(encoding="utf-8")
    )
    jobs = workflow["jobs"]
    assert any(
        step.get("run", "").endswith("ci/local_gate.py --lane lint")
        for step in jobs["lint"]["steps"]
    )
    assert "skip_lint" not in str(jobs["python-tests"])
    assert "python-tests" in jobs["ci-summary"]["needs"]
    commands = [step["run"] for step in jobs["python-tests"]["steps"] if "run" in step]
    install = next(
        index
        for index, command in enumerate(commands)
        if "apt-get install --no-install-recommends -y ripgrep" in command
    )
    suite = next(
        index
        for index, command in enumerate(commands)
        if command.endswith("ci/local_gate.py --lane python-tests")
    )
    assert install < suite


def test_rust_runner_checks_workspace_and_standalone_lint_tests() -> None:
    runner = load_script_module(ROOT / "ci" / "push_rust_lint.py")
    manifests = sorted((ROOT / "dylints").glob("*/Cargo.toml"))
    assert manifests
    plan = list(runner.rust_lint_commands(ROOT))
    workspace, linux_x64, linux_arm64, windows_x64, *ui_check = plan[len(manifests) :]
    assert workspace.command == ("soldr", "lint", "rust", "--check", "--cross-dylint")
    assert workspace.cwd == ROOT
    for check, target in zip(
        (linux_x64, linux_arm64, windows_x64),
        (
            "x86_64-unknown-linux-gnu",
            "aarch64-unknown-linux-gnu",
            "x86_64-pc-windows-msvc",
        ),
        strict=True,
    ):
        assert check.cwd == ROOT
        assert check.command[:3] == ("soldr", "--no-cache", "check")
        assert check.command[-6:] == (
            "--features",
            "tokio-console",
            "--target",
            target,
            "--target-dir",
            str(ROOT / "target/push-stable-wheel-check"),
        )
    for manifest, fmt, check in zip(
        manifests, plan[: len(manifests)], ui_check, strict=True
    ):
        assert fmt.command == ("soldr", "fmt", "--all", "--", "--check")
        assert fmt.cwd == manifest.parent
        assert check.command[:4] == ("soldr", "check", "--locked", "--tests")
        assert check.command[4:] == (
            "--target-dir",
            str(ROOT / "target/dylint/push-ui-check"),
        )
        assert check.cwd == manifest.parent
