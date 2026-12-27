"""Read back Prooft lint evidence before publishing the exact attested commit."""

from __future__ import annotations

import argparse
import importlib
import json
import subprocess
import sys
import time
from collections.abc import Iterable
from dataclasses import replace
from pathlib import Path
from typing import Any

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "src"))
from soldr import _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position


def emitted_gates(bundle: object) -> set[str]:
    """Use the OBS Rust emit v1 coverage contract."""
    if not isinstance(bundle, dict) or bundle.get("v") != 1:
        return set()
    records = bundle.get("attestations")
    if not isinstance(records, list):
        return set()
    return {
        record["gate"]
        for record in records
        if isinstance(record, dict) and isinstance(record.get("gate"), str)
    }


def sign_ci(output: Path) -> int:
    """Sign and verify the lint job's exact, already-tested CI commit."""
    if not _env.get(EnvKey.ACTIONS_ID_TOKEN_REQUEST_URL) or not _env.get(
        EnvKey.ACTIONS_ID_TOKEN_REQUEST_TOKEN
    ):
        raise RuntimeError("CI signing requires GitHub OIDC credentials")
    prooft = importlib.import_module("prooft")
    repo = prooft.open(".")
    identity = [
        "--repository",
        _env.require(EnvKey.GITHUB_REPOSITORY),
        "--workflow",
        _env.require(EnvKey.GITHUB_WORKFLOW_REF),
        "--ref",
        _env.require(EnvKey.GITHUB_REF),
        "--head",
        _env.require(EnvKey.GITHUB_SHA),
    ]
    for lane in ("rust", "py-static"):
        directory = output / lane
        # CI runs both lanes unconditionally; exclude local diff-based
        # unchanged markers from the signed predicate.
        gates = set(repo.lane(lane).gates) - {
            "python/all/unchanged",
            "rust/all/unchanged",
        }
        checks = [part for gate in sorted(gates) for part in ("--check", gate)]
        signing = importlib.import_module("prooft.signing")
        head = repo.commit()
        if head.sha != _env.require(EnvKey.GITHUB_SHA):
            raise ValueError("CI signing requires the exact GITHUB_SHA")
        payload = signing.statement(
            tree=head.tree,
            parents=head.parents,
            predicate={
                "scope": _env.require(EnvKey.GITHUB_REPOSITORY_ID),
                "head": head.sha,
                "lane": lane,
                "gates": sorted(gates),
                "key": repo.keys(repo.policy(head.sha), head.sha).get(lane, ""),
                "at": int(time.time()),
            },
        )
        directory.mkdir(parents=True, exist_ok=True)
        (directory / "attestation.json").write_bytes(payload)
        (directory / "attestation.sigstore.json").write_bytes(
            signing.SigstoreSigner().sign(payload)
        )
        subprocess.run(
            [
                "prooft",
                "verify-signed",
                str(directory / "attestation.json"),
                str(directory / "attestation.sigstore.json"),
                *identity,
                *checks,
            ],
            check=True,
        )
    return 0


def check_emitted(root: Path, sha: str, required: set[str], *, strict: bool) -> bool:
    proc = importlib.import_module("ci_lint.proc")
    emitted = proc.run_captured(["prooft", "emit", sha], cwd=root, timeout=30)
    if not emitted.ok:
        raise ValueError(emitted.stderr.strip() or "prooft emit failed")
    print(emitted.stdout, end="", flush=True)
    missing = required - emitted_gates(json.loads(emitted.stdout))
    if not missing:
        return True
    message = "incomplete Prooft attestation: " + ", ".join(sorted(missing))
    if strict:
        raise ValueError(message)
    print(message, file=sys.stderr)
    return False


def read_back(root: Path, sha: str, required: set[str], *, strict: bool) -> bool | None:
    """Check emitted gates; `None` means a required attestation is missing.

    Lanes this run executed must leave a complete attestation: a lane that
    exits 0 yet stamps nothing is a failure, not a warning.
    """
    strict = strict or _env.get(EnvKey.PUSH_REQUIRE_ATTESTATION) == "1"
    try:
        return check_emitted(root, sha, required, strict=strict)
    except ValueError as exc:
        print(f"prooft: {exc}; nothing was pushed", file=sys.stderr)
        return None


def run_lanes(steps: Iterable[Any], root: Path) -> int:
    """Run each lane through `prooft run`; return the first failing exit code."""
    for step in steps:
        code = subprocess.run(
            ["prooft", "run", step.lane, "--", *step.argv],
            cwd=root,
            check=False,
        ).returncode
        if code != 0:
            print(
                f"prooft: lane {step.lane!r} failed (exit {code}); "
                "not pushing an unattested commit",
                file=sys.stderr,
            )
            return code
    return 0


def _execute_required_lanes(
    repo: Any,
    policy: Any,
    runner: Any,
    opts: Any,
    *,
    branch: str,
    base_name: str,
    rust_unchanged: bool,
) -> int:
    if rust_unchanged:
        return subprocess.run(
            [sys.executable, "ci/push_lint.py"],
            cwd=repo.root,
            check=False,
        ).returncode
    lanes = runner.plan(
        policy, replace(opts, push=False), branch=branch, base=base_name
    )
    return run_lanes(lanes, repo.root)


# stringly: edge
def _publish_steps(
    repo: Any,
    runner: Any,
    steps: Iterable[Any],
    head_sha: str,
    branch: str,
    remote: str,
) -> None:
    for step in steps:
        if step.stage == "push":
            subprocess.run(
                runner._pinned_push(step.argv, head_sha), cwd=repo.root, check=True
            )
        elif step.stage == "pr":
            print(f"prooft: {runner._pr(repo, step, branch, remote)}", flush=True)


def main(argv: list[str]) -> int:
    from attest_sla import (
        AttestExecutionMode,
        AttestStageTiming,
        AttestTimingSnapshot,
        emit_attest_sla_report,
    )
    from push_lint import fetch_base
    from rust_attestation import (
        GENERAL_LINT_POLICY_GATE,
        RUST_UNCHANGED_GATE,
        can_use_rust_unchanged,
    )

    prooft = importlib.import_module("prooft")
    repo_api = importlib.import_module("prooft.repo")
    runner = importlib.import_module("prooft.runner")
    python = importlib.import_module("ci_lint.python_attestation")
    parser = argparse.ArgumentParser(prog="./push", allow_abbrev=False)
    parser.add_argument(
        "--prove-only", action="store_true", help="attest without pushing"
    )
    parser.add_argument(
        "--no-pr", action="store_true", help="push without opening a PR"
    )
    parser.add_argument("--base", default="main")
    parser.add_argument("--remote", default="origin")
    parser.add_argument("--dry-run", action="store_true")
    args = parser.parse_args(argv)
    repo = prooft.open(".")
    opts = runner.Options(
        base=args.base, remote=args.remote, pr=not args.no_pr, push=not args.prove_only
    )
    if args.dry_run:
        return runner.run(repo, replace(opts, dry_run=True))
    if not repo.git.is_clean():
        raise runner.Refused("commit the working tree before attesting")
    started_total = time.monotonic()
    branch = repo.git.branch()
    policy = repo.policy()
    steps = runner.plan(policy, opts, branch=branch, base=args.base)
    before = repo.commit()
    started_fetch = time.monotonic()
    base = fetch_base(args.remote, args.base)
    fetch_secs = time.monotonic() - started_fetch
    python_gates = (
        python.PYTHON_LINT
        if python.python_changed(repo.root, base, before.sha)
        else (python.PYTHON_UNCHANGED,)
    )
    rust_unchanged = can_use_rust_unchanged(
        repo.root, base, before.sha, check_clean=True
    )
    required = (
        {RUST_UNCHANGED_GATE, GENERAL_LINT_POLICY_GATE}
        if rust_unchanged
        else {
            gate.path
            for gate in policy.lane_gates("rust")
            if gate.path != RUST_UNCHANGED_GATE
        }
    )
    required.update(gate.path for gate in python_gates)
    ran_lanes = bool(required - emitted_gates(repo.emit(before.sha)))
    lane_secs = 0.0
    if ran_lanes:
        started_lanes = time.monotonic()
        code = _execute_required_lanes(
            repo,
            policy,
            runner,
            opts,
            branch=branch,
            base_name=args.base,
            rust_unchanged=rust_unchanged,
        )
        lane_secs = time.monotonic() - started_lanes
        if code:
            mode = (
                AttestExecutionMode.REMOTE_DELL
                if _env.flag(EnvKey.SOLDR_REMOTE_GATE)
                else AttestExecutionMode.LOCAL_PROOFT
            )
            emit_attest_sla_report(
                AttestTimingSnapshot(
                    mode=mode,
                    total_secs=time.monotonic() - started_total,
                    stages=(
                        AttestStageTiming("fetch_base", fetch_secs),
                        AttestStageTiming("attest_lanes", lane_secs),
                    ),
                    exit_code=code,
                )
            )
            return code
    head = repo.commit()
    if (
        not repo.git.is_clean()
        or repo.git.branch() != branch
        or not repo_api.same_content(before, head)
    ):
        raise runner.Refused("repository changed during attestation")
    started_readback = time.monotonic()
    complete = read_back(
        repo.root, head.sha, required, strict=ran_lanes or args.prove_only
    )
    readback_secs = time.monotonic() - started_readback
    if ran_lanes:
        mode = (
            AttestExecutionMode.REMOTE_DELL
            if _env.flag(EnvKey.SOLDR_REMOTE_GATE)
            else AttestExecutionMode.LOCAL_PROOFT
        )
        emit_attest_sla_report(
            AttestTimingSnapshot(
                mode=mode,
                total_secs=time.monotonic() - started_total,
                stages=(
                    AttestStageTiming("fetch_base", fetch_secs),
                    AttestStageTiming("attest_lanes", lane_secs),
                    AttestStageTiming("prooft_readback", readback_secs),
                ),
                exit_code=0 if complete is not None else 1,
            )
        )
    if complete is None:
        return 1
    if complete:
        runner.record_lint(repo, head.tree)
    _publish_steps(repo, runner, steps, head.sha, branch, args.remote)
    return 0


if __name__ == "__main__":
    try:
        if len(sys.argv) == 3 and sys.argv[1] == "--sign-ci":
            raise SystemExit(sign_ci(Path(sys.argv[2])))
        raise SystemExit(main(sys.argv[1:]))
    except (RuntimeError, ValueError, subprocess.CalledProcessError) as exc:
        print(f"prooft: {exc}", file=sys.stderr)
        raise SystemExit(1) from exc
