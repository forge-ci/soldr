"""Run the prooft push lint lane through soldr's single scheduled plan (soldr#4493)."""

from __future__ import annotations

import importlib
import json
import shutil
import subprocess
import sys
import tempfile
import time
import tomllib
from dataclasses import dataclass
from pathlib import Path

import local_gate
from push_rust_lint import run_rust_lint

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "src"))
from soldr import _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position


@dataclass(frozen=True)
class PlanReportCheck:
    ok: bool
    reason: str


def run_python_lint() -> int:
    """Run each check that the prooft Python gates attest."""
    for name, command in local_gate.PYTHON_LINT_CHECKS:
        print(f"Python lint: {name}", flush=True)
        status = subprocess.run(command, check=False).returncode
        if status:
            return status
    return 0


def run_python_tests() -> int:
    return local_gate.main(["--lane", "python-tests"])


def fetch_base(remote: str, branch: str) -> str:
    result = local_gate.run_captured(
        ["git", "fetch", "--no-tags", "--", remote, f"refs/heads/{branch}"]
    )
    if result.returncode:
        raise ValueError(result.output.strip())
    head = local_gate.run_captured(
        ["git", "rev-parse", "--verify", "FETCH_HEAD^{commit}"]
    )
    if head.returncode:
        raise ValueError(head.output.strip())
    return head.output.strip()


def declared_targets(root: Path) -> list[str]:
    manifest = tomllib.loads((root / "Cargo.toml").read_text(encoding="utf-8"))
    targets = manifest["workspace"]["metadata"]["soldr"]["targets"]
    if not isinstance(targets, list) or not all(isinstance(t, str) for t in targets):
        raise ValueError(
            "Cargo.toml workspace.metadata.soldr.targets must be a string list"
        )
    return list(targets)


def required_rust_gates(targets: list[str]) -> set[str]:
    return {
        f"rust/{target}/{tool}" for target in targets for tool in ("clippy", "dylint")
    }


def validate_plan_report(report: object, required: set[str]) -> PlanReportCheck:
    """Refuse authorization if any required gate failed, skipped, missed, or mismatched scope."""
    if not isinstance(report, dict) or report.get("schema_version") != 1:
        return PlanReportCheck(
            False, "attestation plan report missing schema_version=1"
        )
    if report.get("authorized") is not True:
        return PlanReportCheck(
            False,
            f"attestation plan refused authorization: "
            f"failed={report.get('failed_gates')}, "
            f"skipped={report.get('skipped_gates')}, "
            f"missing={report.get('missing_gates')}, "
            f"scope_mismatched={report.get('scope_mismatched_gates')}",
        )
    steps = report.get("steps")
    if not isinstance(steps, list):
        return PlanReportCheck(False, "attestation plan report missing steps list")
    passed: set[str] = set()
    for step in steps:
        if not isinstance(step, dict):
            continue
        gate = step.get("gate")
        if not isinstance(gate, str):
            continue
        if step.get("status") == "passed" and step.get("exit_code") == 0:
            passed.add(gate)
    missing = required - passed
    if missing:
        return PlanReportCheck(
            False,
            f"attestation plan report missing passing required gate(s): {sorted(missing)}",
        )
    return PlanReportCheck(True, "ok")


def build_soldr_plan_command(
    base: str,
    python_changed: bool,
    report_path: Path,
    *,
    with_guards: bool = True,
    with_python_tests: bool = False,
    remote_only: bool = False,
) -> list[str]:
    """Construct the single `soldr lint attest-plan` command for `./push`."""
    cmd = [
        "soldr",
        "lint",
        "attest-plan",
        "--report-out",
        str(report_path),
    ]
    if with_guards:
        cmd.extend(["--with-guards", "--base-ref", base])
    cmd.append("--python-changed" if python_changed else "--python-unchanged")
    if with_python_tests:
        cmd.append("--with-python-tests")
    if remote_only:
        cmd.append("--remote-only")
    return cmd


def soldr_supports_attest_plan(_root: Path) -> bool:
    """Return True when the installed `soldr` binary supports `soldr lint attest-plan`
    and every command in the generated plan is executable on PATH."""
    probe = local_gate.run_captured(
        [
            "soldr",
            "lint",
            "attest-plan",
            "--python-changed",
            "--explain-plan",
            "--format",
            "json",
        ]
    )
    if probe.returncode != 0:
        return False
    try:
        plan = json.loads(probe.output)
    except json.JSONDecodeError:
        return True
    steps = plan.get("steps")
    if isinstance(steps, list):
        for step in steps:
            if not isinstance(step, dict):
                continue
            argv = step.get("argv")
            if isinstance(argv, list) and argv and isinstance(argv[0], str):
                if shutil.which(argv[0]) is None:
                    return False
    return True


def _run_legacy_fanout(
    base: str,
    python_changed: bool,
    run_py_tests: bool,
) -> int:
    policy_status = local_gate.main(["--lane", "guards"], base_ref=base)
    if policy_status:
        return policy_status
    py_status = run_python_lint() if python_changed else 0
    if py_status:
        return py_status
    rust_status = run_rust_lint()
    if rust_status:
        return rust_status
    return run_python_tests() if run_py_tests else 0


def run_lint(
    base: str,
    python_changed: bool,
    *,
    root: Path | None = None,
    with_python_tests: bool | None = None,
    remote_only: bool | None = None,
) -> int:
    repo_root = root if root is not None else Path.cwd()
    run_py_tests = (
        with_python_tests
        if with_python_tests is not None
        else _env.get(EnvKey.SOLDR_PUSH_PYTHON_TESTS, "").strip()
        in {"1", "true", "yes"}
    )
    use_remote_only = (
        remote_only
        if remote_only is not None
        else _env.get(EnvKey.SOLDR_REMOTE_ONLY, "").strip() in {"1", "true", "yes"}
    )
    if _env.get(EnvKey.SOLDR_PUSH_LEGACY_FANOUT, "").strip() in {"1", "true", "yes"}:
        return _run_legacy_fanout(base, python_changed, run_py_tests)

    require_plan = use_remote_only or _env.get(
        EnvKey.SOLDR_PUSH_REQUIRE_ATTEST_PLAN, ""
    ).strip() in {"1", "true", "yes"}
    if not require_plan and not soldr_supports_attest_plan(repo_root):
        print(
            "push_lint: installed soldr predates 'soldr lint attest-plan' (soldr#4493); "
            "falling back to legacy fan-out",
            flush=True,
        )
        return _run_legacy_fanout(base, python_changed, run_py_tests)

    targets = declared_targets(repo_root)
    required = required_rust_gates(targets) | {"general/all/lint-policy"}
    if python_changed:
        required.update(
            {
                "python/all/ruff-format",
                "python/all/ruff-check",
                "python/all/basedpyright",
            }
        )
    if run_py_tests:
        required.add("python/all/tests")

    with tempfile.TemporaryDirectory(prefix="soldr-attest-plan-") as tmp:
        report_path = Path(tmp) / "attest-plan-report.json"
        cmd = build_soldr_plan_command(
            base,
            python_changed,
            report_path,
            with_guards=True,
            with_python_tests=run_py_tests,
            remote_only=use_remote_only,
        )
        status = subprocess.run(cmd, cwd=repo_root, check=False).returncode
        if status:
            return status
        if not report_path.is_file():
            print(
                "push_lint: soldr lint attest-plan did not write its report",
                file=sys.stderr,
            )
            return 1
        report = json.loads(report_path.read_text(encoding="utf-8"))
        check = validate_plan_report(report, required)
        if not check.ok:
            print(f"push_lint: {check.reason}", file=sys.stderr)
            return 1
    if not python_changed:
        print("Python lint skipped: no Python inputs changed", flush=True)
    return 0


def main() -> int:
    prooft = importlib.import_module("prooft")
    runner = importlib.import_module("prooft.runner")
    rule = importlib.import_module("ci_lint.python_attestation")
    repo = prooft.open(".")
    if not repo.git.is_clean():
        raise ValueError("commit the working tree before running the push lint lane")
    head = repo.commit()
    remote = _env.get(EnvKey.SOLDR_PUSH_REMOTE, "origin")
    branch = _env.get(EnvKey.SOLDR_PUSH_BASE) or runner.default_base(repo, remote)
    base = fetch_base(remote, branch)
    changed = rule.python_changed(Path.cwd(), base, head.sha)
    start = time.monotonic()
    status = run_lint(base, changed)
    if status:
        return status
    if repo.commit().sha != head.sha or not repo.git.is_clean():
        raise ValueError("lint changed the commit or worktree")
    gates = rule.PYTHON_LINT if changed else (rule.PYTHON_UNCHANGED,)
    repo.stamp([gate.path for gate in gates], secs=int(time.monotonic() - start))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
