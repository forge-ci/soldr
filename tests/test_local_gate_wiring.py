"""The local gate's wiring stays consistent (zackees/ci.yml#166, #168).

`ci-lint local-gate lint` (a lint-lane check) proves the workflow side over
the network; these offline asserts keep the pieces that ci-lint cannot see
in step: the one ci_lint ref named in three places, and the isolation
guard's actual behaviour.
"""

from __future__ import annotations

import os
import re
import shutil
import subprocess
import tempfile
import threading
import tomllib
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass
from pathlib import Path
from unittest.mock import AsyncMock

import pytest
import yaml
from conftest import load_script_module

from soldr import _env

ROOT = Path(__file__).resolve().parent.parent
GATE = load_script_module(ROOT / "ci" / "local_gate.py", "soldr_local_gate_wiring")
WRAPPER = ROOT / ".github" / "scripts" / "nextest_wrapper.sh"


# Every copy of the ci-lint pin outside ci.toml (soldr#3616). Workflow `ref:`
# lines must stay literal YAML, so this list is what keeps them equal.
CI_LINT_PIN_SITES = (
    ".github/workflows/ci.yml",
    # cache-budget.yml checks out ci-lint for the end-of-queue sweep, which
    # moved here from ci.yml so a queue run's conclusion is only its CI verdict.
    ".github/workflows/cache-budget.yml",
    # sign-pr-attestation.yml checks out ci-lint to recompute base-policy v3
    # domain digests before OIDC-signing external PR receipts (soldr#5579).
    ".github/workflows/sign-pr-attestation.yml",
)


def test_one_ci_lint_ref_everywhere() -> None:
    ref = GATE.ci_lint_ref()
    assert ref == GATE.CI_LINT_REF
    for site in CI_LINT_PIN_SITES:
        text = (ROOT / site).read_text(encoding="utf-8")
        pinned = set(re.findall(r"(?:forge-ci|zackees)/ci\.yml@([0-9a-f]{40})", text))
        refs = re.findall(
            r"repository: (?:forge-ci|zackees)/ci\.yml\n\s+ref: ([0-9a-f]{40})", text
        )
        assert pinned | set(refs), f"{site}: no ci-lint pin found"
        assert pinned | set(refs) == {ref}, (
            f"{site}: pins {pinned | set(refs)} != ci.toml {ref}"
        )
        assert "repository: zackees/ci.yml" not in text, (
            f"{site}: migrate checkout repository from zackees/ci.yml to forge-ci/ci.yml"
        )
    # No other tracked workflow may check out ci.yml unlisted.
    for wf in (ROOT / ".github" / "workflows").glob("*.y*ml"):
        body = wf.read_text(encoding="utf-8")
        if (
            "repository: forge-ci/ci.yml" in body
            or "repository: zackees/ci.yml" in body
        ):
            assert f".github/workflows/{wf.name}" in CI_LINT_PIN_SITES, wf.name


def test_local_gate_toml_does_not_repeat_the_pin() -> None:
    """soldr#3556: local-gate.toml is a mandatory input of every lane; ci.toml
    is the one canonical pin (soldr#3616), so no copy may live here."""
    declaration = (ROOT / "local-gate.toml").read_text(encoding="utf-8")
    assert not re.search(r"[0-9a-f]{40}", declaration), (
        "local-gate.toml duplicates a pin"
    )


def test_ci_toml_does_not_declare_ci_full_tag() -> None:
    """soldr#5826: ci-full tag is retired from ci.toml while remaining tags
    and [gate.trust] fail-closed verification stay intact."""
    ci_doc = tomllib.loads((ROOT / "ci.toml").read_text(encoding="utf-8"))
    tags = ci_doc["tags"]
    assert isinstance(tags, dict)
    assert "ci-full" not in tags
    assert {"ci-cache-save", "no-test", "release"}.issubset(set(tags))

    local_gate_text = (ROOT / "local-gate.toml").read_text(encoding="utf-8")
    assert "banned" in local_gate_text.lower() or "rejected" in local_gate_text.lower()
    trust = tomllib.loads(local_gate_text)["gate"]["trust"]
    assert trust["mode"] == "enforce"
    assert trust["surfaces"]


def test_ci_lint_ref_rejects_malformed_linter(tmp_path: Path) -> None:
    bad = tmp_path / "ci.toml"
    bad.write_text('linter = "zackees/ci.yml@main"\n', encoding="utf-8")
    with pytest.raises(SystemExit):
        GATE.ci_lint_ref(bad)


def test_lint_job_uses_the_standalone_lint_entrypoint() -> None:
    gate = tomllib.loads((ROOT / "local-gate.toml").read_text(encoding="utf-8"))["gate"]
    assert gate["mirrors"] == ["ci.yml:lint"]
    workflow_text = (ROOT / ".github" / "workflows" / "ci.yml").read_text(
        encoding="utf-8"
    )
    assert (
        "run: uv run --no-project --python 3.13 python ci/local_gate.py --lane lint"
        in workflow_text
    )
    workflow = yaml.safe_load(workflow_text)
    steps = {step.get("name"): step for step in workflow["jobs"]["lint"]["steps"]}
    local_gate_env = (
        steps["Rust lint (Clippy, Dylint and Cargo policy)"].get("env") or {}
    )
    assert (
        local_gate_env.get("BASE_SHA")
        == "${{ fromJSON(needs.ci-mode.outputs.plan || '{}').diff_base_sha }}"
    )
    assert (
        local_gate_env.get("SOLDR_SIGNED_MAIN_LINT")
        == "${{ fromJSON(needs.ci-mode.outputs.plan || '{}').signed_main_lint }}"
    )
    assert (
        local_gate_env.get("RUST_LINT_SCOPE")
        == "${{ fromJSON(needs.ci-mode.outputs.plan || '{}').rust_lint_scope }}"
    )


def test_hosted_attestation_uses_installed_soldr() -> None:
    workflow = ROOT / ".github" / "workflows" / "ci.yml"
    lint = yaml.safe_load(workflow.read_text(encoding="utf-8"))["jobs"]["lint"]
    steps = {step.get("name"): step for step in lint["steps"]}
    setup = steps["Install Soldr for lint"]
    for suffix in ("URL", "SHA256", "VERSION"):
        assert setup["env"][f"SETUP_SOLDR_SOLDR_{suffix}"] == ""
    assert setup["with"]["prebuild-deps"] == "none"
    assert not any("soldr cargo build" in step.get("run", "") for step in lint["steps"])
    gate = steps["Rust lint (Clippy, Dylint and Cargo policy)"]
    python = steps["Python lint (Pyrighter, Ruff and guards)"]
    order = lint["steps"].index
    assert order(setup) < order(python) < order(gate)
    assert "--just-python" in python["run"] and "--just-rust" in gate["run"]
    assert python["env"] == gate["env"]
    assert gate["env"]["COMPILE_PROOF"] == setup["if"]
    assert '--compile-proof "$COMPILE_PROOF"' in gate["run"]
    assert "--rust-lint-scope" in gate["run"]
    assert "rust_lint_scope" in gate["env"]["RUST_LINT_SCOPE"]
    shutdown = steps["Shut down hosted lint Soldr daemon"]
    assert shutdown["if"] == steps["Release forge environment"]["if"]
    assert "cache shutdown" in shutdown["run"]
    assert "broker remove" in shutdown["run"]
    assert (
        lint["steps"].index(steps["Rust lint (Clippy, Dylint and Cargo policy)"])
        < lint["steps"].index(shutdown)
        < lint["steps"].index(steps["Release forge environment"])
    )


@pytest.mark.parametrize("failures", [[], ["missing"], ["bad-stamp"], ["malformed"]])
def test_owner_lint_receipt_falls_back_to_hosted_lint(
    failures: list[str],
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
) -> None:
    script = ROOT / ".github" / "scripts" / "verify_owner_attestation.py"
    verifier = load_script_module(script, "soldr_owner_attestation")
    output = tmp_path / "output"
    summary = tmp_path / "summary"
    monkeypatch.setenv("AUTHOR_PERMISSION", "write")
    monkeypatch.setenv("BASE_SHA", "base")
    monkeypatch.setenv("HEAD_SHA", "head")
    monkeypatch.setenv("GITHUB_OUTPUT", str(output))
    monkeypatch.setenv("GITHUB_STEP_SUMMARY", str(summary))
    monkeypatch.setattr(verifier, "verify", AsyncMock(side_effect=lambda *_: failures))
    assert verifier.main() == 0
    log = capsys.readouterr().out
    if failures:
        lines = dict(
            line.split("=", 1)
            for line in output.read_text(encoding="utf-8").splitlines()
            if "=" in line
        )
        assert "writer_verified" not in lines
        assert lines["verified"] == "false"
        assert lines.get("reason")
        warning = "UNATTESTED: running hosted soldr lint"
        assert f"::warning::{warning}" in log
        assert "base" in log and "head" in log
        assert "./push" in log
        summary_text = summary.read_text(encoding="utf-8")
        assert warning in summary_text
        assert "./push" in summary_text
    else:
        assert (
            output.read_text(encoding="utf-8")
            == "verified=true\nwriter_verified=true\n"
        )
        assert "::warning::" not in log
        assert not summary.exists()


def test_owner_attestation_two_rejected_receipts_diagnostic_and_redaction(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
) -> None:
    """soldr#5453: two rejected receipts with hosted fallback expose gate names,
    reasons, revision, fallback, and regenerate hint while redacting raw receipts
    and signatures."""
    script = ROOT / ".github" / "scripts" / "verify_owner_attestation.py"
    verifier = load_script_module(script, "soldr_owner_attestation_5453")
    output = tmp_path / "output"
    summary = tmp_path / "summary"
    base_sha = "aaaa1111bbbb2222cccc3333dddd4444eeee5555"
    head_sha = "1111aaaa2222bbbb3333cccc4444dddd5555eeee"
    monkeypatch.setenv("BASE_SHA", base_sha)
    monkeypatch.setenv("HEAD_SHA", head_sha)
    monkeypatch.setenv("GITHUB_OUTPUT", str(output))
    monkeypatch.setenv("GITHUB_STEP_SUMMARY", str(summary))
    monkeypatch.setattr(
        verifier,
        "verify",
        AsyncMock(
            side_effect=lambda *_: [
                'rust/x86_64-unknown-linux-gnu/clippy: bad-stamp (stamp does not match: {"stamp":"0123456789abcdef0123456789abcdef","sig":"deadbeefcafebabe0123456789abcdef"})',
                "python/all/ruff-check: missing (omitted: not run locally)",
            ]
        ),
    )

    assert verifier.main() == 0

    log = capsys.readouterr().out
    summary_text = summary.read_text(encoding="utf-8")
    out_lines = dict(
        line.split("=", 1)
        for line in output.read_text(encoding="utf-8").splitlines()
        if "=" in line
    )
    assert out_lines["verified"] == "false"
    for surface in (log, summary_text, out_lines["reason"]):
        assert "rust/x86_64-unknown-linux-gnu/clippy" in surface
        assert "bad-stamp" in surface
        assert "python/all/ruff-check" in surface
        assert "missing" in surface
        assert head_sha[:12] in surface
        assert base_sha[:12] in surface
        assert "0123456789abcdef0123456789abcdef" not in surface
        assert "deadbeefcafebabe0123456789abcdef" not in surface
        assert '"stamp"' not in surface
    warning_line = next(
        line for line in log.splitlines() if line.startswith("::warning::")
    )
    assert warning_line.startswith("::warning::UNATTESTED: running hosted soldr lint")
    assert "rust/x86_64-unknown-linux-gnu/clippy (bad-stamp)" in warning_line
    assert "python/all/ruff-check (missing)" in warning_line
    assert "hosted soldr lint" in warning_line
    assert "./push --prove-only" in warning_line
    assert "hosted soldr lint" in summary_text
    assert "./push --prove-only" in summary_text


@pytest.mark.parametrize("unattested", ["true", "false"])
def test_hosted_attestation_adds_all_target_lint(
    unattested: str, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    monkeypatch.setenv("SOLDR_HOSTED_LINT_ATTESTATION", unattested)
    assert GATE.main(["--lane", "lint", "--list"]) == 0
    log = capsys.readouterr().out
    assert ("ci/push_rust_lint.py" in log) == (unattested == "true")
    assert "[py-static]" in log
    assert "[guards]" in log


def test_contributor_entrypoints_use_soldr_lint_gate() -> None:
    legacy = re.compile(r"\b(?:ci-lint|ci_lint)[\s\"',]+local-gate\b")
    paths = [
        ROOT / "push",
        ROOT / "local-gate.toml",
        ROOT / "AGENTS.md",
        ROOT / "CLAUDE.md",
        *ROOT.glob("CONTRIBUTING*"),
        *(ROOT / "docs").glob("CONTRIBUTING*"),
    ]
    for directory in ("scripts", ".github/scripts", "ci"):
        paths.extend(
            path
            for path in (ROOT / directory).rglob("*")
            if path.suffix in {".py", ".sh", ".ps1", ".md"}
        )
    violations = []
    for path in paths:
        if not path.is_file():
            continue
        source = path.read_text(encoding="utf-8")
        violations.extend(
            f"{path.relative_to(ROOT)}:{source.count(chr(10), 0, match.start()) + 1}"
            for match in legacy.finditer(source)
        )
    assert not violations, "Use soldr lint gate in " + ", ".join(violations)


def test_merge_queue_trust_has_api_credentials() -> None:
    """ci-lint's merge_group trust (merge_queue_trust) reads the queue commit
    and the queued PR over the GitHub API. Without GITHUB_TOKEN on the verify
    step it sent an empty bearer, got HTTP 401, and failed closed on every
    queue entry (`queue-unreadable`), so attested PRs reran Lint + Linux x64
    in the queue."""
    workflow = yaml.safe_load(
        (ROOT / ".github" / "workflows" / "ci.yml").read_text(encoding="utf-8")
    )
    job = workflow["jobs"]["ci-mode"]
    assert job["permissions"]["pull-requests"] == "read"
    assert job["permissions"]["contents"] == "read"
    (step,) = [s for s in job["steps"] if s.get("id") == "gate"]
    assert "local-gate verify" in step["run"]
    assert step["env"]["GITHUB_TOKEN"] == "${{ github.token }}"


def test_attested_skip_is_declared_and_wired() -> None:
    """zackees/ci.yml#190 (GATE-008): the skip jobs consume ci-mode's
    `trusted` output, the protected `Lint` status still reports through
    lint-docs, and pushes to main always run (verify never trusts them)."""
    gate = tomllib.loads((ROOT / "local-gate.toml").read_text(encoding="utf-8"))["gate"]
    trust = gate["trust"]
    assert trust["mode"] == "enforce"
    # ci.yml GATE-019: only the lint job skips; Linux x64 runs the tests.
    assert trust["skip"] == ["ci.yml:lint"]
    assert trust.get("audit-rate", 10) >= 2
    workflow = (ROOT / ".github" / "workflows" / "ci.yml").read_text(encoding="utf-8")
    assert "local-gate verify --repo . --trust --github-output" in workflow
    assert "trusted: ${{ steps.gate.outputs.trusted }}" in workflow
    # zackees/ci.yml#198 (GATE-010) & soldr#5560: each skip job consumes its
    # own typed decision from ci_plan.py; attested minimal PRs run Linux x64
    # through build-linux-x64-mq (needs: [ci-mode]) while serial runs use
    # build-linux-x64 (needs: [ci-mode, lint]) without a !cancelled() bridge.
    assert "fromJSON(needs.ci-mode.outputs.plan).run_lint" in workflow
    assert "skip_build-linux-x64" not in workflow
    assert "fromJSON(needs.ci-mode.outputs.plan).run_build_linux_x64_serial" in workflow
    assert "fromJSON(needs.ci-mode.outputs.plan).run_build_linux_x64_mq" in workflow
    assert "fromJSON(needs.ci-mode.outputs.plan).run_lint_docs" in workflow  # lint-docs
    assert "\n    branches:\n      - main\n" in workflow


def test_ci_attestations_cover_every_skip_job() -> None:
    """zackees/ci.yml#198: every [gate.trust] skip job is mapped to gates,
    and every gate names a declared lane (ci-lint local-gate lint checks the
    same; this keeps it offline)."""
    gate = tomllib.loads((ROOT / "local-gate.toml").read_text(encoding="utf-8"))["gate"]
    text = (ROOT / "ci-attestations.yml").read_text(encoding="utf-8")
    for job in gate["trust"]["skip"]:
        assert f"  {job}:" in text, job
    for lane in re.findall(r"\{lane: ([a-z-]+)\}", text):
        assert lane in gate["lanes"], lane
    # The att1-* side-entry publisher is retired (prooft era); admission
    # reads the trailers from the commit, never a cache entry.
    pre = (ROOT / ".github" / "workflows" / "ci-pre.yml").read_text(encoding="utf-8")
    assert "ci_lint attest keys" not in pre


# soldr#3703: the scan/Python lanes never compile into the shared target
# dir, so ci-lint runs them concurrently beside the heavy (compiling) chain.
# Every compiling lane must stay heavy: two cargo builds at once would contend
# for the target dir and every core.
LIGHT_LANES = {"py-static", "guards"}


def test_only_the_non_compiling_lanes_are_light() -> None:
    lanes = tomllib.loads((ROOT / "local-gate.toml").read_text(encoding="utf-8"))[
        "gate"
    ]["lanes"]
    light = {name for name, lane in lanes.items() if lane.get("weight") == "light"}
    assert light == LIGHT_LANES
    for name, lane in lanes.items():
        assert lane.get("weight", "heavy") in {"light", "heavy"}, name


# ci.yml GATE-019 (owner directive 2026-11-28): the gate behind ./push is
# lint only; tests, cross, Wine and the Windows VM run in CI.
PUSH_LANES = {"py-static", "guards", "rust"}


def test_the_push_gate_is_lint_only() -> None:
    lanes = tomllib.loads((ROOT / "local-gate.toml").read_text(encoding="utf-8"))[
        "gate"
    ]["lanes"]
    assert set(lanes) == PUSH_LANES
    assert not any("group" in lane for lane in lanes.values())
    text = (ROOT / "ci-attestations.yml").read_text(encoding="utf-8")
    doc = yaml.safe_load(text)
    assert "/test:" not in text and "fidelity" not in text
    assert all(
        spec.get("stage") != "test"
        for spec in (doc.get("lanes") or {}).values()
        if isinstance(spec, dict)
    )
    # Any v3 `stage: test` surface (e.g. runner-signed OIDC `soldr-ci-test`)
    # must never map to skippable remote jobs or accept local stamps (GATE-019).
    for name, spec in (doc.get("surfaces") or {}).items():
        if isinstance(spec, dict) and spec.get("stage") == "test":
            assert not spec.get("proves-jobs"), name
    push = (ROOT / "push").read_text(encoding="utf-8")
    assert '"ci/push_prooft.py"' in push and "--test" not in push


def test_local_gate_all_lane_does_not_duplicate_cross_lint(
    capsys: pytest.CaptureFixture[str],
) -> None:
    """soldr#4775: `--lane all` must not run the redundant `cross` lane
    alongside `--lane rust` (`ci/push_rust_lint.py` already covers every
    canonical target)."""
    assert GATE.main(["--lane", "all", "--list"]) == 0
    listed = capsys.readouterr().out
    assert "[rust]" in listed
    assert "[cross]" not in listed
    assert "ci/cross_dylint.py" not in listed


def test_pull_requests_run_the_tests_on_the_pool() -> None:
    workflow = (ROOT / ".github" / "workflows" / "_build-and-test.yml").read_text(
        encoding="utf-8"
    )
    ci = (ROOT / ".github" / "workflows" / "ci.yml").read_text(encoding="utf-8")
    assert "github.event.pull_request.number" in workflow
    assert "fromJSON(inputs.runs_on)" in workflow
    assert "runs_on: ${{ needs.ci-mode.outputs.runs-on }}" in ci


def test_the_isolated_test_run_proves_its_tree() -> None:
    """zackees/ci.yml#196: the test check carries a nonce the driver must echo
    from the tree it tests, so a run against another worktree fails the gate
    instead of attesting the wrong tree."""
    tests = next(c for c in GATE.checks() if c.lane is GATE.Lane.TESTS)
    assert tests.tree_nonce
    task = (ROOT / "ci" / "workspace_test.py").read_text(encoding="utf-8")
    assert '".gate-nonce"' in task and "gate-nonce: " in task
    assert GATE.NONCE_FILE in (ROOT / ".gitignore").read_text(encoding="utf-8")


def test_the_test_suite_only_runs_isolated_locally() -> None:
    lanes = {check.name: check for check in GATE.checks()}
    tests = lanes["soldr tests (isolated, host private root)"]
    assert tests.argv == (
        "uv",
        "run",
        "--no-project",
        "--python",
        "3.13",
        "python",
        "ci/workspace_test.py",
        "--host",
    )
    gate = tomllib.loads((ROOT / "local-gate.toml").read_text(encoding="utf-8"))
    assert tuple(gate["gate"]["isolation"]["runner"]) == tests.argv
    assert all("bosn" not in check.argv[0] for check in GATE.checks())
    for check in GATE.checks():
        if check.lane is not GATE.Lane.TESTS:
            assert "nextest" not in check.argv and "ci-test" not in check.argv, check


@dataclass(frozen=True)
class WrapperRun:
    returncode: int
    stderr: str
    stdout: str


def _shim(args: list[str], native: str | None, **extra: str) -> WrapperRun:
    """Run nextest_wrapper.sh with stderr captured through a file, not a pipe
    (zackees/ci.yml PY-003). ``native`` sets SOLDR_NEXTEST_NATIVE_WRAPPER."""
    env = {
        k: v
        for k, v in _env.snapshot().items()
        if k
        not in ("CI", "SOLDR_TEST_ISOLATED", "SOLDR_NEXTEST_NATIVE_WRAPPER", "CARGO")
    }
    env.update(extra)
    if native is not None:
        env["SOLDR_NEXTEST_NATIVE_WRAPPER"] = native
    with tempfile.TemporaryFile() as out, tempfile.TemporaryFile() as err:
        proc = subprocess.run(
            ["sh", str(WRAPPER), *args],
            env=_env.child_env(env),
            stdout=out,
            stderr=err,
            check=False,
        )
        out.seek(0)
        err.seek(0)
        return WrapperRun(
            proc.returncode,
            err.read().decode("utf-8", errors="replace"),
            out.read().decode("utf-8", errors="replace"),
        )


def _wrapper(**extra: str) -> WrapperRun:
    return _shim(["true"], "/bin/true", **extra)


def _echo_script(path: Path, label: str) -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(f'#!/bin/sh\necho "{label} $*"\n', encoding="utf-8")
    path.chmod(0o755)
    return path


@pytest.mark.skipif(os.name == "nt", reason="the nextest run-wrapper is Unix-only")
def test_a_native_wrapper_override_is_refused_on_a_developer_host() -> None:
    """soldr#3516: only soldr-nextest-wrapper isolates a test's soldr state,
    so replacing it is honoured only under CI=true or inside an isolated test
    (SOLDR_TEST_ISOLATED=1, which that wrapper exports)."""
    refused = _wrapper()
    assert refused.returncode == 97
    assert "refusing SOLDR_NEXTEST_NATIVE_WRAPPER" in refused.stderr
    assert "ci/workspace_test.py --host" in refused.stderr
    assert _wrapper(CI="true").returncode == 0
    assert _wrapper(SOLDR_TEST_ISOLATED="1").returncode == 0


@pytest.mark.skipif(os.name == "nt", reason="the nextest run-wrapper is Unix-only")
def test_the_override_guard_runs_before_the_override_is_execed(tmp_path: Path) -> None:
    native = _echo_script(tmp_path / "native", "native")
    refused = _shim(["true"], str(native))
    assert refused.returncode == 97
    assert "native" not in refused.stdout


@pytest.mark.skipif(os.name == "nt", reason="the nextest run-wrapper is Unix-only")
def test_the_isolating_wrapper_needs_no_marker_on_a_developer_host(
    tmp_path: Path,
) -> None:
    """The derived soldr-nextest-wrapper isolates every test itself, so a
    host run neither needs nor reads the marker."""
    profile = tmp_path / "target" / "debug"
    _echo_script(profile / "soldr-nextest-wrapper", "derived")
    test_binary = _echo_script(profile / "deps" / "suite-0123", "test")
    run = _shim([str(test_binary)], None)
    assert run.returncode == 0, run.stderr
    assert run.stdout.strip() == f"derived {test_binary}"


@pytest.mark.skipif(os.name == "nt", reason="the nextest run-wrapper is Unix-only")
def test_an_explicit_native_wrapper_is_execed_with_the_test_argv(
    tmp_path: Path,
) -> None:
    """soldr#3454 resolution rule, step 1: SOLDR_NEXTEST_NATIVE_WRAPPER wins."""
    native = _echo_script(tmp_path / "native", "native")
    profile = tmp_path / "target" / "debug"
    _echo_script(profile / "soldr-nextest-wrapper", "derived")
    test_binary = _echo_script(profile / "deps" / "suite-0123", "test")
    run = _shim([str(test_binary), "--exact", "a::b"], str(native), CI="true")
    assert run.returncode == 0, run.stderr
    assert run.stdout.strip() == f"native {test_binary} --exact a::b"


@pytest.mark.skipif(os.name == "nt", reason="the nextest run-wrapper is Unix-only")
@pytest.mark.parametrize("runner", [[], ["/usr/bin/env"]])
@pytest.mark.parametrize("layout", ["deps", "build/suite/0123/out"])
def test_the_wrapper_is_found_beside_the_test_binary_profile_dir(
    tmp_path: Path, runner: list[str], layout: str
) -> None:
    """Step 2 finds the profile wrapper under both Cargo test layouts.

    The same relative layout holds for a workspace build, a `--target` build
    (`<target>/<triple>/<profile>`) and an extracted Nextest archive, and the
    test binary is found even behind a target runner.
    """
    profile = tmp_path / "extract" / "target" / "x86_64-apple-darwin" / "ci-nextest"
    _echo_script(profile / "soldr-nextest-wrapper", "derived")
    test_binary = _echo_script(profile / layout / "suite-0123", "test")
    argv = [*runner, str(test_binary), "--exact", "a::b"]
    run = _shim(argv, None, SOLDR_TEST_ISOLATED="1")
    assert run.returncode == 0, run.stderr
    assert run.stdout.strip() == "derived " + " ".join(argv)


UNIX_ONLY = pytest.mark.skipif(
    os.name == "nt", reason="the nextest run-wrapper is Unix-only"
)


@UNIX_ONLY
def test_a_missing_wrapper_without_cargo_refuses_instead_of_running_unwrapped(
    tmp_path: Path,
) -> None:
    """Step 4: nothing beside the test binary and no $CARGO (an archive host,
    where a build must not be attempted) -> loud refusal."""
    test_binary = _echo_script(tmp_path / "target" / "debug" / "deps" / "t", "test")
    run = _shim([str(test_binary)], None, CI="true")
    assert run.returncode == 98
    assert "soldr-nextest-wrapper unavailable" in run.stderr
    assert "no $CARGO to build it with" in run.stderr
    assert "soldr cargo build -p soldr-nextest-wrapper" in run.stderr
    assert "test" not in run.stdout, "the test must not run unwrapped"


@UNIX_ONLY
def test_no_test_binary_under_deps_refuses(tmp_path: Path) -> None:
    run = _shim(["/bin/true"], None, CI="true", CARGO="/bin/false")
    assert run.returncode == 98
    assert "no test binary under a deps/ directory" in run.stderr


@dataclass(frozen=True)
class FakeCargo:
    """A fake `$CARGO` executable and the log of argv it was invoked with."""

    path: Path
    log: Path


def _fake_cargo(tmp_path: Path, *, build: bool = True) -> FakeCargo:
    """A `$CARGO` that logs its argv and (optionally) links an echo wrapper at
    `<--target-dir>/[<--target>/]<profile dir>/soldr-nextest-wrapper`."""
    log = tmp_path / "cargo.log"
    cargo = tmp_path / "bin" / "cargo-under-test"
    cargo.parent.mkdir(parents=True, exist_ok=True)
    body = (
        "#!/bin/sh\n"
        f'echo "$*" >> "{log}"\n'
        "sleep 0.3\n"
        'dir=""; triple=""; profile=""\n'
        "while [ $# -gt 0 ]; do\n"
        '  case "$1" in\n'
        '  --target-dir) dir="$2"; shift ;;\n'
        '  --target) triple="$2"; shift ;;\n'
        '  --profile) profile="$2"; shift ;;\n'
        "  esac\n"
        "  shift\n"
        "done\n"
        '[ "$profile" = test ] && profile=debug\n'
        '[ -n "$triple" ] && dir="$dir/$triple"\n'
    )
    if build:
        body += (
            'mkdir -p "$dir/$profile"\n'
            'out="$dir/$profile/soldr-nextest-wrapper"\n'
            'printf \'#!/bin/sh\\necho "built $*"\\n\' > "$out"\n'
            'chmod +x "$out"\n'
        )
    else:
        body += "exit 101\n"
    cargo.write_text(body, encoding="utf-8")
    cargo.chmod(0o755)
    return FakeCargo(path=cargo, log=log)


@UNIX_ONLY
@pytest.mark.parametrize(
    ("layout", "expected", "stale_lock"),
    [
        (("debug",), ["--profile", "test"], False),
        (("debug",), ["--profile", "test"], True),
        (
            ("x86_64-unknown-linux-gnu", "ci-nextest"),
            ["--profile", "ci-nextest", "--target", "x86_64-unknown-linux-gnu"],
            False,
        ),
    ],
)
def test_a_scoped_run_builds_the_wrapper_once_into_the_test_profile_dir(
    tmp_path: Path, layout: tuple[str, ...], expected: list[str], stale_lock: bool
) -> None:
    """Step 3 (soldr#3454): `nextest run -p soldr-cli` never builds the
    wrapper's package, so the first test builds it with the run's own $CARGO,
    for the profile and triple its own path names, and concurrent first tests
    share that one build."""
    target = tmp_path / "target"
    target.mkdir()
    # Cargo's rustc info cache marks the target root (a bosn volume has no
    # CACHEDIR.TAG, because Cargo did not create the directory).
    (target / ".rustc_info.json").write_text("{}")
    test_binary = _echo_script(target.joinpath(*layout, "deps", "t-0123"), "test")
    if stale_lock:
        lock = test_binary.parent.parent / ".soldr-nextest-wrapper.build-lock"
        lock.mkdir()
        (lock / "pid").write_text("999999999\n", encoding="utf-8")
    fake = _fake_cargo(tmp_path)
    cargo, log = fake.path, fake.log
    runs: list[WrapperRun] = []

    def one() -> None:
        runs.append(
            _shim(
                [str(test_binary), "--exact", "a::b"], None, CI="true", CARGO=str(cargo)
            )
        )

    threads = [threading.Thread(target=one) for _ in range(4)]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join()

    assert len(runs) == len(threads)
    for run in runs:
        assert run.returncode == 0, run.stderr
        assert run.stdout.strip() == f"built {test_binary} --exact a::b"
    builds = log.read_text(encoding="utf-8").splitlines()
    assert len(builds) == 1, builds
    argv = builds[0].split()
    assert argv[:5] == [
        "build",
        "-p",
        "soldr-nextest-wrapper",
        "--bin",
        "soldr-nextest-wrapper",
    ]
    for flag, value in zip(expected[::2], expected[1::2], strict=True):
        assert argv[argv.index(flag) + 1] == value
    assert argv[argv.index("--target-dir") + 1] == str(target)
    assert not list(target.rglob(".soldr-nextest-wrapper.build-lock")), (
        "lock left behind"
    )


@UNIX_ONLY
@pytest.mark.skipif(shutil.which("flock") is None, reason="flock is unavailable")
def test_scoped_wrapper_waits_for_the_kernel_build_lock(tmp_path: Path) -> None:
    import fcntl

    profile = tmp_path / "target" / "debug"
    test_binary = _echo_script(profile / "deps" / "t", "test")
    fake = _fake_cargo(tmp_path)
    script = fake.path.read_text(encoding="utf-8")
    fake.path.write_text(
        script.replace(
            "#!/bin/sh\n", "#!/bin/sh\nif (: >&9) 2>/dev/null; then exit 77; fi\n", 1
        ),
        encoding="utf-8",
    )
    lock = profile / ".soldr-nextest-wrapper.build-lock.guard"
    with ThreadPoolExecutor(max_workers=1) as pool, lock.open("a") as guard:
        fcntl.flock(guard, fcntl.LOCK_EX)
        waiter = pool.submit(
            _shim, [str(test_binary)], None, CI="true", CARGO=str(fake.path)
        )
        try:
            with pytest.raises(TimeoutError):
                waiter.result(timeout=1.5)
            assert not fake.log.exists()
        finally:
            fcntl.flock(guard, fcntl.LOCK_UN)
        run = waiter.result(timeout=10)
    assert run.returncode == 0, run.stderr
    assert run.stdout.strip() == f"built {test_binary}"
    assert len(fake.log.read_text(encoding="utf-8").splitlines()) == 1


@UNIX_ONLY
def test_a_dashed_target_dir_name_is_not_mistaken_for_a_triple(
    tmp_path: Path,
) -> None:
    target = tmp_path / "my-target-dir"
    test_binary = _echo_script(target / "debug" / "deps" / "t", "test")
    fake = _fake_cargo(tmp_path)
    cargo, log = fake.path, fake.log
    run = _shim([str(test_binary)], None, CI="true", CARGO=str(cargo))
    assert run.returncode == 0, run.stderr
    argv = log.read_text(encoding="utf-8").split()
    assert "--target" not in argv
    assert argv[argv.index("--target-dir") + 1] == str(target)


@UNIX_ONLY
def test_a_failed_build_refuses_and_releases_its_lock(tmp_path: Path) -> None:
    profile = tmp_path / "target" / "debug"
    test_binary = _echo_script(profile / "deps" / "t", "test")
    cargo = _fake_cargo(tmp_path, build=False).path
    run = _shim([str(test_binary)], None, CI="true", CARGO=str(cargo))
    assert run.returncode == 98
    assert "did not produce" in run.stderr
    assert "test" not in run.stdout
    assert not (profile / ".soldr-nextest-wrapper.build-lock").exists()


@UNIX_ONLY
def test_a_dead_builders_lock_is_taken_over(tmp_path: Path) -> None:
    profile = tmp_path / "target" / "debug"
    test_binary = _echo_script(profile / "deps" / "t", "test")
    stale = profile / ".soldr-nextest-wrapper.build-lock"
    stale.mkdir()
    (stale / "999999999").touch()
    fake = _fake_cargo(tmp_path)
    cargo, log = fake.path, fake.log
    run = _shim([str(test_binary)], None, CI="true", CARGO=str(cargo))
    assert run.returncode == 0, run.stderr
    assert run.stdout.strip() == f"built {test_binary}"
    assert len(log.read_text(encoding="utf-8").splitlines()) == 1


@UNIX_ONLY
def test_no_lazy_build_flag_refuses_without_compiling_inside_test_budget(
    tmp_path: Path,
) -> None:
    """soldr#4211: when the front door disables in-test lazy builds, a missing
    wrapper fails fast (exit 98) without invoking $CARGO inside a test budget."""
    profile = tmp_path / "target" / "debug"
    test_binary = _echo_script(profile / "deps" / "t", "test")
    fake = _fake_cargo(tmp_path)
    run = _shim(
        [str(test_binary)],
        None,
        CI="true",
        CARGO=str(fake.path),
        SOLDR_NEXTEST_WRAPPER_NO_LAZY_BUILD="1",
    )
    assert run.returncode == 98
    assert "soldr#4211" in run.stderr
    assert not fake.log.exists(), (
        "must not invoke $CARGO inside the test timeout budget"
    )


def _workspace_test():  # type: ignore[no-untyped-def]
    return load_script_module(
        ROOT / "ci" / "workspace_test.py", "soldr_workspace_test_host"
    )


def test_host_run_moves_every_identity_root_off_the_callers_state(
    tmp_path: Path,
) -> None:
    """soldr#3516: the driver's own daemon lifecycle steps resolve a private
    root, and it never claims or forwards the test-isolation marker."""
    ws = _workspace_test()
    real_home = tmp_path / "real"
    layout = ws.host_layout(tmp_path / "gitdir", tmp_path / "cache")
    shims = real_home / ".soldr" / "v0.9.49" / "shims"
    caller = {
        "PATH": f"{shims}:/bin:{real_home / '.soldr' / 'bin'}",
        "CI": "true",
        "SOLDR_TEST_ISOLATED": "0",
        "IN_CLUD": "1",
        "CLUD_SESSION_ID": "x",
        "BASH_ENV": "/x",
    }
    env: dict[str, str] = {}
    ws.host_environment(layout, caller, real_home, env)
    assert not {"IN_CLUD", "CLUD_SESSION_ID", "BASH_ENV"} & set(env)
    assert "SOLDR_TEST_ISOLATED" not in env
    assert "CI" not in env
    assert env["PATH"] == "/bin"
    for name in ("HOME", "XDG_CONFIG_HOME", "TMPDIR", "SOLDR_CACHE_DIR"):
        assert not Path(env[name]).is_relative_to(real_home), name
    assert env["XDG_RUNTIME_DIR"] == str(layout.runtime)
    assert env["CARGO_HOME"] == str(real_home / ".cargo")


@pytest.mark.parametrize("cargo_home", ["", "/custom/cargo", "relative-cargo"])
def test_host_run_preserves_explicit_cargo_home(
    tmp_path: Path, cargo_home: str
) -> None:
    ws = _workspace_test()
    real_home = tmp_path / "real"
    layout = ws.host_layout(tmp_path / "gitdir", tmp_path / "cache")
    env: dict[str, str] = {}
    ws.host_environment(layout, {"CARGO_HOME": cargo_home}, real_home, env)
    assert env["CARGO_HOME"] == cargo_home


@pytest.mark.parametrize(
    ("cpus", "load", "threads"),
    [(16, 0.5, 16), (16, 16.0, 16), (16, 32.0, 8), (16, 110.0, 2), (4, 400.0, 2)],
)
def test_test_threads_shrink_with_host_load(
    cpus: int, load: float, threads: int
) -> None:
    """A loaded shared host gets fewer concurrent tests, an idle one all CPUs."""
    assert _workspace_test().load_aware_test_threads(cpus, load) == threads


def test_explicit_test_threads_are_kept(tmp_path: Path) -> None:
    ws = _workspace_test()
    layout = ws.host_layout(tmp_path / "gitdir", tmp_path / "cache")
    env: dict[str, str] = {}
    ws.host_environment(layout, {"NEXTEST_TEST_THREADS": "3"}, tmp_path / "real", env)
    assert env["NEXTEST_TEST_THREADS"] == "3"
    env = {}
    ws.host_environment(layout, {}, tmp_path / "real", env)
    assert int(env["NEXTEST_TEST_THREADS"]) >= 2


def test_host_run_preserves_jobs_env_and_carries_config_bound(tmp_path: Path) -> None:
    """soldr#4210: explicit CARGO_BUILD_JOBS/SOLDR_JOBS stay intact, and the
    caller's config.toml [jobs].max_parallel_compiles carries into the private
    root as SOLDR_JOBS when SOLDR_JOBS is unset."""
    ws = _workspace_test()
    real_home = tmp_path / "real"
    soldr_dir = real_home / ".soldr"
    soldr_dir.mkdir(parents=True)
    (soldr_dir / "config.toml").write_text(
        "[jobs]\nmax_parallel_compiles = 6\n", encoding="utf-8"
    )
    layout = ws.host_layout(tmp_path / "gitdir", tmp_path / "cache")

    # Config bound carries over when SOLDR_JOBS is unset.
    env: dict[str, str] = {}
    ws.host_environment(layout, {"CARGO_BUILD_JOBS": "4"}, real_home, env)
    assert env["CARGO_BUILD_JOBS"] == "4"
    assert env["SOLDR_JOBS"] == "6"

    # Explicit SOLDR_JOBS wins over config.toml.
    env = {}
    ws.host_environment(layout, {"SOLDR_JOBS": "3"}, real_home, env)
    assert env["SOLDR_JOBS"] == "3"

    # Caller's SOLDR_CACHE_DIR config.toml takes precedence over ~/.soldr.
    custom_root = tmp_path / "custom-soldr"
    custom_root.mkdir()
    (custom_root / "config.toml").write_text(
        "[jobs]\nmax_parallel_compiles = 5\n", encoding="utf-8"
    )
    env = {}
    ws.host_environment(layout, {"SOLDR_CACHE_DIR": str(custom_root)}, real_home, env)
    assert env["SOLDR_JOBS"] == "5"

    # No step in the validation plan unsets CARGO_BUILD_JOBS or SOLDR_JOBS.
    plan = ws.workspace_test_plan(target=tmp_path / "t", bootstrap=tmp_path / "b")
    for step in (*plan.steps, plan.timeout_rerun):
        assert "CARGO_BUILD_JOBS" not in step.unset, step.argv
        assert "SOLDR_JOBS" not in step.unset, step.argv


TIMED_OUT_RUN = [
    "  TIMEOUT [ 124.919s] (2605/2846) soldr-cli::cargo_front_door"
    " cli_cargo_trampoline_workspace::legacy_no_trampoline_flag_is_not_forwarded\n",
    "  \x1b[33mTIMEOUT\x1b[0m [ 123.271s] (2820/2846) soldr-cli::toolchain_env"
    " source_mtime_freshness::default_build_script_stays_fresh\n",
    "     Summary [1639.844s] 2846 tests run: 2844 passed (2 slow), 2 timed out, 24 skipped\n",
    "  TIMEOUT [ 124.919s] (2605/2846) soldr-cli::cargo_front_door"
    " cli_cargo_trampoline_workspace::legacy_no_trampoline_flag_is_not_forwarded\n",
]


def test_timeout_only_runs_name_each_timed_out_test_once() -> None:
    ws = _workspace_test()
    tests = ws.timed_out_only([ws.ANSI.sub("", line) for line in TIMED_OUT_RUN])
    assert tests == [
        ws.TimedOutTest(
            "soldr-cli::cargo_front_door",
            "cli_cargo_trampoline_workspace::legacy_no_trampoline_flag_is_not_forwarded",
        ),
        ws.TimedOutTest(
            "soldr-cli::toolchain_env",
            "source_mtime_freshness::default_build_script_stays_fresh",
        ),
    ]
    assert ws.rerun_filter(tests[:1]) == (
        "(binary_id(=soldr-cli::cargo_front_door) & test(="
        "cli_cargo_trampoline_workspace::legacy_no_trampoline_flag_is_not_forwarded))"
    )


@pytest.mark.parametrize(
    "summary",
    [
        "2846 tests run: 2842 passed, 1 failed, 3 timed out, 24 skipped",
        "2846 tests run: 2845 passed, 1 leaky, 1 timed out",
        "2846 tests run: 2846 passed, 24 skipped",
    ],
)
def test_a_real_failure_or_no_timeout_is_never_rerun(summary: str) -> None:
    ws = _workspace_test()
    lines = [TIMED_OUT_RUN[0], f"     Summary [1.0s] {summary}\n"]
    assert ws.timed_out_only(lines) == []


def test_no_summary_means_the_build_failed() -> None:
    assert _workspace_test().timed_out_only(TIMED_OUT_RUN[:1]) == []


def test_timeout_rerun_runs_one_test_at_a_time() -> None:
    ws = _workspace_test()
    plan = ws.workspace_test_plan(
        target=Path("/t"), bootstrap=Path("/b/soldr"), packages=("soldr-cli",)
    )
    argv = plan.timeout_rerun.argv
    assert argv[1:4] == ["cargo", "nextest", "run"]
    assert argv[-2:] == ["--test-threads", "1"]
    assert plan.timeout_rerun not in plan.steps


def test_host_root_is_never_inside_a_checkout(tmp_path: Path) -> None:
    """Fixtures make their pin-free cwd under TMPDIR; a private root below a
    rust-toolchain.toml would hand every one of them the repository's pin."""
    ws = _workspace_test()
    layout = ws.host_layout(ROOT / ".git", tmp_path)
    assert not layout.tmp.is_relative_to(ROOT)
    # Nor under the user's home, where a walk up finds the real ~/.cargo.
    assert not layout.tmp.is_relative_to(Path.home())
    (tmp_path / "rust-toolchain.toml").write_text("", encoding="utf-8")
    (tmp_path / "sub").mkdir()
    assert ws.pinned_ancestor(tmp_path / "sub") == tmp_path / "rust-toolchain.toml"


def test_host_run_refuses_the_callers_home(tmp_path: Path) -> None:
    ws = _workspace_test()
    layout = ws.host_layout(tmp_path, tmp_path / "cache")
    with pytest.raises(ws.IsolationError):
        ws.host_environment(layout, {}, layout.home, {})


def test_fleet_evidence_dumps_are_not_tracked(tmp_path: Path) -> None:
    """soldr#3946: bosn fleet run dumps are run metadata, never source.

    PY-003 forbids capture_output here, so the listing goes to a file.
    """
    ignore = (ROOT / ".gitignore").read_text(encoding="utf-8")
    assert "/ci/fleet-evidence/" in ignore
    listing = tmp_path / "ls-files.txt"
    with listing.open("w", encoding="utf-8") as handle:
        subprocess.run(
            ["git", "ls-files", "ci/fleet-evidence"],
            cwd=ROOT,
            stdout=handle,
            check=True,
        )
    assert listing.read_text(encoding="utf-8").strip() == ""


def test_python_gate_runs_published_pyzest_without_xdist() -> None:
    suite = next(check for check in GATE.checks() if check.name == "Python tests")
    assert "pyzest==0.2.3" in suite.argv
    assert suite.argv[suite.argv.index("-m") + 1] == "pyzest"
    assert not {"pytest-xdist", "--maxprocesses", "--dist"}.intersection(suite.argv)
    assert {"tests/", ".github/scripts/"}.issubset(suite.argv)


def test_python_workers_respect_single_core_and_ceiling() -> None:
    assert GATE.python_workers(1) == 1
    assert GATE.python_workers(8) == 8
    assert GATE.python_workers(128) == 16
