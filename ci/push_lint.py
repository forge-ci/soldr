"""Run the prooft push lint lane and record its Python decision."""

from __future__ import annotations

import importlib
import os
import subprocess
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

import local_gate
from push_rust_lint import run_rust_lint


def run_python_lint() -> int:
    for _, command in local_gate.PYTHON_LINT_CHECKS:
        status = subprocess.run(command, check=False).returncode
        if status:
            return status
    return 0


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


def run_policy(base: str) -> int:
    for lane in ("guards", "dependency-policy"):
        status = local_gate.main(["--lane", lane], base_ref=base)
        if status:
            return status
    return 0


def run_lint(base: str, python_changed: bool) -> int:
    with ThreadPoolExecutor(max_workers=2) as pool:
        rust = pool.submit(run_rust_lint)
        policy = pool.submit(run_policy, base)
        python_status = 0
        if python_changed:
            python_status = run_python_lint()
        else:
            print("Python lint skipped: no Python inputs changed", flush=True)
        rust_status = rust.result()
        policy_status = policy.result()
    return rust_status or python_status or policy_status


def main() -> int:
    prooft = importlib.import_module("prooft")
    runner = importlib.import_module("prooft.runner")
    rule = importlib.import_module("ci_lint.python_attestation")
    repo = prooft.open(".")
    if not repo.git.is_clean():
        raise ValueError("commit the working tree before running the push lint lane")
    head = repo.commit()
    remote = os.environ.get("SOLDR_PUSH_REMOTE", "origin")
    branch = os.environ.get("SOLDR_PUSH_BASE") or runner.default_base(repo, remote)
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
