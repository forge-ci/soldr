"""Unit tests for forge-ci/soldr#5479 (Remote Dell Attestation <= 120s SLA)."""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import asyncio
import importlib.machinery
import importlib.util
import io
import shutil
import sys
from collections.abc import Mapping
from pathlib import Path
from typing import Any

import pytest
from conftest import git, load_script_module

import soldr._env as _env

ROOT = Path(__file__).resolve().parents[1]


def _load_ci(monkeypatch: pytest.MonkeyPatch, rel: str, name: str) -> Any:
    monkeypatch.setattr(sys, "path", [str(ROOT / "ci"), *sys.path])
    return load_script_module(ROOT / rel, name)


def test_candidate_base_refs_honors_push_base_remote_and_detached_remote_gate_fallback(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    graph = _load_ci(monkeypatch, "ci/crate_graph.py", "soldr_crate_graph_5479")

    custom = graph.BaseRefConfig(
        remote="upstream", base="release", is_remote_gate=False
    )
    assert graph.candidate_base_refs(custom, detached_head=False) == (
        "upstream/release",
        "release",
        "origin/main",
    )
    # Non-remote-gate detached HEAD NEVER guesses HEAD~1 (fail-closed).
    assert "HEAD~1" not in graph.candidate_base_refs(custom, detached_head=True)

    # Full commit SHA or refs/ passed in SOLDR_PUSH_BASE + BASE_SHA.
    sha = "a" * 40
    with_sha = graph.BaseRefConfig(
        remote="origin", base=sha, base_sha="b" * 40, is_remote_gate=False
    )
    assert graph.candidate_base_refs(with_sha, detached_head=False) == (
        sha,
        "b" * 40,
        "origin/main",
    )

    # Detached HEAD inside a remote gate unit falls back to HEAD~1 after origin/main.
    remote_gate = graph.BaseRefConfig(remote="origin", base="main", is_remote_gate=True)
    assert graph.candidate_base_refs(remote_gate, detached_head=True) == (
        "origin/main",
        "main",
        "HEAD~1",
    )
    assert graph.candidate_base_refs(remote_gate, detached_head=False) == (
        "origin/main",
        "main",
    )


def test_changed_paths_honors_custom_base_and_detached_remote_gate_repo(
    repo: Path, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    graph = _load_ci(monkeypatch, "ci/crate_graph.py", "soldr_crate_graph_git_5479")

    # Seed base commit on `release` (no `origin/main` ref exists!).
    git(repo, "checkout", "-q", "-b", "release")
    (repo / "README.md").write_text("base\n", encoding="utf-8")
    git(repo, "add", "README.md")
    git(repo, "commit", "-qm", "base")

    # Create a remote named `upstream` so `upstream/release` exists, not `origin/main`.
    bare = tmp_path / "upstream.git"
    git(tmp_path, "init", "--bare", "-q", str(bare))
    git(repo, "remote", "add", "upstream", str(bare))
    git(repo, "push", "-q", "upstream", "release")

    # Feature commit on topic branch touching one non-platform Rust file.
    git(repo, "checkout", "-q", "-b", "topic")
    target_file = repo / "crates" / "soldr-daemon" / "src" / "server.rs"
    target_file.parent.mkdir(parents=True, exist_ok=True)
    target_file.write_text("pub fn serve() {}\n", encoding="utf-8")
    git(repo, "add", ".")
    git(repo, "commit", "-qm", "touch daemon")

    # Custom remote/base config resolves exact diff without origin/main!
    custom_cfg = graph.BaseRefConfig(remote="upstream", base="release")
    assert asyncio.run(graph.changed_paths(repo, config=custom_cfg)) == [
        "crates/soldr-daemon/src/server.rs"
    ]

    # Detached remote-gate unit without origin/main or upstream/release:
    # delete remote refs to simulate a minimal remote-gate detached checkout.
    git(repo, "checkout", "-q", "--detach", "HEAD")
    git(repo, "branch", "-D", "topic")
    git(repo, "branch", "-D", "release")
    git(repo, "remote", "remove", "upstream")

    # Outside remote gate -> fail-closed None.
    local_cfg = graph.BaseRefConfig(remote="origin", base="main", is_remote_gate=False)
    assert asyncio.run(graph.changed_paths(repo, config=local_cfg)) is None

    # Inside remote gate (detached) -> safe fallback to HEAD~1 recovers diff!
    gate_cfg = graph.BaseRefConfig(remote="origin", base="main", is_remote_gate=True)
    assert asyncio.run(graph.changed_paths(repo, config=gate_cfg)) == [
        "crates/soldr-daemon/src/server.rs"
    ]

    # Dirty tree always returns None even inside remote gate.
    (repo / "README.md").write_text("dirty\n", encoding="utf-8")
    assert asyncio.run(graph.changed_paths(repo, config=gate_cfg)) is None


def test_source_soldr_decision_skips_bootstrap_when_driver_untouched(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    runner = _load_ci(monkeypatch, "ci/push_rust_lint.py", "soldr_push_rust_5479")

    capable = runner.SoldrVersion(0, 9, 68)
    old = runner.SoldrVersion(0, 9, 66)

    # Known non-driver diff + capable installed soldr -> NEVER build ci-bootstrap.
    assert (
        runner.should_build_source_soldr(
            runner.SourceSoldrInput(
                has_batched_checks=True,
                installed_version=capable,
                changed_paths=("crates/soldr-daemon/src/server.rs", "Cargo.toml"),
            )
        )
        is False
    )

    # Unknown diff (None) -> fail-closed build.
    assert (
        runner.should_build_source_soldr(
            runner.SourceSoldrInput(
                has_batched_checks=True,
                installed_version=capable,
                changed_paths=None,
            )
        )
        is True
    )

    # Driver/prep path changed -> build source soldr.
    assert (
        runner.should_build_source_soldr(
            runner.SourceSoldrInput(
                has_batched_checks=True,
                installed_version=capable,
                changed_paths=("crates/soldr-cli/src/prepare_cmd.rs",),
            )
        )
        is True
    )

    # Old installed soldr (< 0.9.67) -> build source soldr.
    assert (
        runner.should_build_source_soldr(
            runner.SourceSoldrInput(
                has_batched_checks=True,
                installed_version=old,
                changed_paths=("crates/soldr-daemon/src/server.rs",),
            )
        )
        is True
    )

    # Hosted source soldr or unbatched checks -> skip bootstrap.
    assert (
        runner.should_build_source_soldr(
            runner.SourceSoldrInput(
                has_batched_checks=True,
                installed_version=old,
                changed_paths=None,
                hosted_source_soldr=True,
            )
        )
        is False
    )
    assert (
        runner.should_build_source_soldr(
            runner.SourceSoldrInput(
                has_batched_checks=False,
                installed_version=None,
                changed_paths=None,
            )
        )
        is False
    )


def test_cross_target_concurrency_uncaps_high_vcpu_and_high_disk_dells(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    runner = _load_ci(monkeypatch, "ci/push_rust_lint.py", "soldr_push_conc_5479")
    gib = 1024**3

    # 64-vCPU / 500 GiB Forge Dell (even without CI=1) runs all 10 targets in parallel.
    dell = runner.CrossTargetConcurrencyInput(
        workers=10,
        cpu_count=64,
        available_disk_bytes=500 * gib,
        is_ci=False,
        is_forge_dell=True,
        explicit=None,
    )
    assert runner.compute_cross_target_concurrency_from_input(dell) == 10

    # 16-vCPU / 128 GiB host unlocks parallel cross targets.
    high_vcpu = runner.CrossTargetConcurrencyInput(
        workers=8,
        cpu_count=16,
        available_disk_bytes=128 * gib,
        is_ci=False,
        is_forge_dell=False,
        explicit=None,
    )
    assert runner.compute_cross_target_concurrency_from_input(high_vcpu) == 8

    # Standard 8-vCPU / 50 GiB local laptop stays capped at 3.
    laptop = runner.CrossTargetConcurrencyInput(
        workers=10,
        cpu_count=8,
        available_disk_bytes=50 * gib,
        is_ci=False,
        is_forge_dell=False,
        explicit=None,
    )
    assert runner.compute_cross_target_concurrency_from_input(laptop) == 3

    # Small hosted CI runner (4 vCPU, 50 GiB) stays capped at 2.
    hosted_ci = runner.CrossTargetConcurrencyInput(
        workers=10,
        cpu_count=4,
        available_disk_bytes=50 * gib,
        is_ci=True,
        is_forge_dell=False,
        explicit=None,
    )
    assert runner.compute_cross_target_concurrency_from_input(hosted_ci) == 2

    # Tight disk still protects the host even if Dell flag is set.
    tight_disk = runner.CrossTargetConcurrencyInput(
        workers=10,
        cpu_count=64,
        available_disk_bytes=8 * gib,
        is_ci=False,
        is_forge_dell=True,
        explicit=None,
    )
    assert runner.compute_cross_target_concurrency_from_input(tight_disk) == 2

    # Explicit override always wins (clamped by workers).
    explicit = runner.CrossTargetConcurrencyInput(
        workers=6,
        cpu_count=64,
        available_disk_bytes=500 * gib,
        is_ci=True,
        is_forge_dell=True,
        explicit=4,
    )
    assert runner.compute_cross_target_concurrency_from_input(explicit) == 4


def test_issue_5558_dell_96gib_volume_and_high_vcpu_governed_by_disk_cap(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """forge-ci/soldr#5558: Dell `@soldr-gates` has a 96 GiB DISK_LIMIT, so
    free space can never reach 128 GiB; disk_cap = (free - 2 GiB) / 3 GiB
    and workers must govern Dell and high-vCPU hosts directly."""
    runner = _load_ci(monkeypatch, "ci/push_rust_lint.py", "soldr_push_conc_5558")
    gib = 1024**3

    for is_ci in (False, True):
        for free_gib in (35, 64, 90):
            dell_96g = runner.CrossTargetConcurrencyInput(
                workers=10,
                cpu_count=64,
                available_disk_bytes=free_gib * gib,
                is_ci=is_ci,
                is_forge_dell=True,
                explicit=None,
            )
            assert runner.compute_cross_target_concurrency_from_input(dell_96g) == 10

    # 20 GiB free on Dell -> (20 - 2) // 3 = 6 (governed by disk_cap, not 2-3).
    dell_20g = runner.CrossTargetConcurrencyInput(
        workers=10,
        cpu_count=64,
        available_disk_bytes=20 * gib,
        is_ci=True,
        is_forge_dell=True,
        explicit=None,
    )
    assert runner.compute_cross_target_concurrency_from_input(dell_20g) == 6

    # 16-vCPU workstation with 40 GiB free -> full concurrency (not throttled to 3).
    workstation_40g = runner.CrossTargetConcurrencyInput(
        workers=8,
        cpu_count=16,
        available_disk_bytes=40 * gib,
        is_ci=False,
        is_forge_dell=False,
        explicit=None,
    )
    assert runner.compute_cross_target_concurrency_from_input(workstation_40g) == 8

    # 16-vCPU workstation with 14 GiB free -> (14 - 2) // 3 = 4.
    workstation_14g = runner.CrossTargetConcurrencyInput(
        workers=8,
        cpu_count=16,
        available_disk_bytes=14 * gib,
        is_ci=False,
        is_forge_dell=False,
        explicit=None,
    )
    assert runner.compute_cross_target_concurrency_from_input(workstation_14g) == 4

    # Unknown disk free space stays fail-closed even on Dell / high-vCPU.
    assert (
        runner.compute_cross_target_concurrency_from_input(
            runner.CrossTargetConcurrencyInput(
                workers=10,
                cpu_count=64,
                available_disk_bytes=None,
                is_ci=True,
                is_forge_dell=True,
                explicit=None,
            )
        )
        == 2
    )
    assert (
        runner.compute_cross_target_concurrency_from_input(
            runner.CrossTargetConcurrencyInput(
                workers=10,
                cpu_count=64,
                available_disk_bytes=None,
                is_ci=False,
                is_forge_dell=True,
                explicit=None,
            )
        )
        == 3
    )

    # Custom frozen policy dataclass is respected.
    custom_policy = runner.CrossTargetConcurrencyPolicy(high_vcpu_threshold=8)
    assert (
        runner.compute_cross_target_concurrency_from_input(
            runner.CrossTargetConcurrencyInput(
                workers=8,
                cpu_count=8,
                available_disk_bytes=40 * gib,
                is_ci=False,
                is_forge_dell=False,
                explicit=None,
            ),
            policy=custom_policy,
        )
        == 8
    )


def test_attest_sla_evaluator_pure_within_and_breached_snapshots(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    sla = _load_ci(monkeypatch, "ci/attest_sla.py", "soldr_attest_sla_5479")

    # Within SLA (42.5s <= 120s).
    ok_snap = sla.AttestTimingSnapshot(
        mode=sla.AttestExecutionMode.REMOTE_DELL,
        total_secs=42.5,
        stages=(
            sla.AttestStageTiming("resolve_remote_gate", 1.2),
            sla.AttestStageTiming("remote_gate_run", 41.3),
        ),
        exit_code=0,
        host="dell-48z23l3",
    )
    ok_eval = sla.evaluate_attest_sla(ok_snap)
    assert ok_eval.verdict is sla.SlaVerdict.WITHIN_SLA
    assert ok_eval.overage_secs == 0.0
    assert ok_eval.warning_line is None
    assert ok_eval.slowest_stage == sla.AttestStageTiming("remote_gate_run", 41.3)
    assert "total=42.50s" in ok_eval.summary_line
    assert "host=dell-48z23l3" in ok_eval.summary_line
    assert "remote_gate_run=41.30s" in ok_eval.summary_line

    # Exact 120.0s boundary is still within SLA.
    edge_snap = sla.AttestTimingSnapshot(
        mode=sla.AttestExecutionMode.REMOTE_DELL,
        total_secs=120.0,
    )
    assert sla.evaluate_attest_sla(edge_snap).verdict is sla.SlaVerdict.WITHIN_SLA

    # Breached SLA (152.75s > 120s) emits loud P0 warning naming slowest stage.
    slow_snap = sla.AttestTimingSnapshot(
        mode=sla.AttestExecutionMode.REMOTE_DELL,
        total_secs=152.75,
        stages=(
            sla.AttestStageTiming("resolve_remote_gate", 2.0),
            sla.AttestStageTiming("remote_gate_run", 150.75),
        ),
        exit_code=0,
        host="dell-jw22zc3",
    )
    buf = io.StringIO()
    slow_eval = sla.emit_attest_sla_report(slow_snap, stream=buf)
    assert slow_eval.verdict is sla.SlaVerdict.EXCEEDED_SLA
    assert slow_eval.overage_secs == pytest.approx(32.75)
    assert slow_eval.warning_line is not None
    assert "WARNING [SLA BREACH forge-ci/soldr#5479]" in slow_eval.warning_line
    assert "+32.75s" in slow_eval.warning_line
    assert "remote_gate_run (150.75s)" in slow_eval.warning_line
    emitted = buf.getvalue()
    assert slow_eval.summary_line in emitted
    assert slow_eval.warning_line in emitted

    # Local prooft runs do not emit false-positive remote Dell SLA breach warnings.
    local_slow_snap = sla.AttestTimingSnapshot(
        mode=sla.AttestExecutionMode.LOCAL_PROOFT,
        total_secs=210.5,
        stages=(sla.AttestStageTiming("attest_lanes", 205.0),),
        exit_code=0,
    )
    local_buf = io.StringIO()
    local_eval = sla.emit_attest_sla_report(local_slow_snap, stream=local_buf)
    assert local_eval.verdict is sla.SlaVerdict.NOT_APPLICABLE
    assert local_eval.overage_secs == 0.0
    assert local_eval.warning_line is None
    assert "local-prooft" in local_eval.summary_line
    assert "SLA BREACH" not in local_buf.getvalue()


def test_push_emits_sla_warning_when_remote_offload_exceeds_120s(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
) -> None:
    loader = importlib.machinery.SourceFileLoader(
        "soldr_push_sla_5479", str(ROOT / "push")
    )
    spec = importlib.util.spec_from_loader(loader.name, loader)
    assert spec is not None and spec.loader is not None
    push_mod: Any = importlib.util.module_from_spec(spec)
    sys.modules[loader.name] = push_mod
    spec.loader.exec_module(push_mod)

    repo_root = tmp_path / "soldr"
    repo_root.mkdir()
    (repo_root / "ci.toml").write_text(
        'schema = 3\nlinter = "zackees/ci.yml@' + ("a" * 40) + '"\n',
        encoding="utf-8",
    )
    (repo_root / "ci").mkdir()
    shutil.copy2(ROOT / "ci" / "attest_sla.py", repo_root / "ci" / "attest_sla.py")
    remote_gate = tmp_path / "gh-runner" / "scripts" / "remote-gate.py"
    remote_gate.parent.mkdir(parents=True)
    remote_gate.write_text("#!/usr/bin/env python3\n", encoding="utf-8")

    # Simulate a 145s remote Dell attestation using a deterministic monotonic clock.
    ticks = iter([1000.0, 1002.0, 1002.0, 1145.0, 1145.0])
    monkeypatch.setattr(push_mod.time, "monotonic", lambda: next(ticks))

    def fake_run(_cmd: list[str]) -> int:
        return 0

    def fake_exec(_cmd: list[str], _env_map: Mapping[str, str]) -> int:
        return 0

    rc = push_mod.main(
        ["--no-pr"],
        env=_env.child_env({}),
        repo_root=repo_root,
        run_cmd=fake_run,
        exec_prooft=fake_exec,
    )
    assert rc == 0
    err = capsys.readouterr().err
    assert "attest-sla [remote-dell]: total=145.00s" in err
    assert "WARNING [SLA BREACH forge-ci/soldr#5479]" in err
    assert "remote_gate_run (143.00s)" in err


def test_candidate_base_refs_prefers_explicit_base_and_base_sha_over_default_origin_main(
    repo: Path, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """forge-ci/soldr#5798 Item #13: on main push (HEAD == origin/main) and
    merge_group, explicit --base-ref and BASE_SHA must take precedence over
    the default origin/main fallback so changed_paths never returns []."""
    graph = _load_ci(monkeypatch, "ci/crate_graph.py", "soldr_crate_graph_5798")

    # BASE_SHA without explicit SOLDR_PUSH_BASE must come before origin/main.
    base_sha = "b" * 40
    from_base_sha = graph.BaseRefConfig.from_env({"BASE_SHA": base_sha})
    candidates = graph.candidate_base_refs(from_base_sha, detached_head=False)
    assert candidates.index(base_sha) < candidates.index("origin/main")

    # Explicit --base-ref takes highest precedence even over SOLDR_PUSH_BASE.
    explicit_sha = "c" * 40
    with_explicit = graph.BaseRefConfig(
        remote="origin",
        base="main",
        base_sha=base_sha,
        explicit_base=explicit_sha,
    )
    assert graph.candidate_base_refs(with_explicit, detached_head=False)[0] == (
        explicit_sha
    )

    # Real git repo simulating a push to main where origin/main == HEAD.
    git(repo, "checkout", "-q", "-b", "main")
    (repo / "README.md").write_text("v1\n", encoding="utf-8")
    git(repo, "add", "README.md")
    git(repo, "commit", "-qm", "parent")
    parent_sha = git(repo, "rev-parse", "HEAD").strip()

    bare = tmp_path / "origin.git"
    git(tmp_path, "init", "--bare", "-q", str(bare))
    git(repo, "remote", "add", "origin", str(bare))

    target_file = repo / "crates" / "soldr-cli" / "src" / "lib.rs"
    target_file.parent.mkdir(parents=True, exist_ok=True)
    target_file.write_text("pub fn main_push() {}\n", encoding="utf-8")
    git(repo, "add", ".")
    git(repo, "commit", "-qm", "merge non-platform change")
    git(repo, "push", "-q", "origin", "main")

    # origin/main == HEAD, so BASE_SHA and explicit_base must recover the diff.
    assert asyncio.run(
        graph.changed_paths(
            repo, config=graph.BaseRefConfig.from_env({"BASE_SHA": parent_sha})
        )
    ) == ["crates/soldr-cli/src/lib.rs"]
    assert asyncio.run(
        graph.changed_paths(
            repo,
            config=graph.BaseRefConfig(explicit_base=parent_sha),
        )
    ) == ["crates/soldr-cli/src/lib.rs"]
