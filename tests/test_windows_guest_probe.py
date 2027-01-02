"""Contract tests for the dispatch-only Windows guest feasibility probe."""

import asyncio
import hashlib
import json
import os
import shutil
import sys
from collections.abc import Callable
from dataclasses import fields, replace
from datetime import datetime, timezone
from pathlib import Path
from types import SimpleNamespace

ROOT = Path(__file__).resolve().parents[1]
for _p in (ROOT / "src", ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))  # pyright: ignore[reportSysPathMutation]

import windows_guest_probe as probe  # noqa: E402
from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncArchiveClient,
    AsyncBinaryHostClient,
    AsyncCommandOutcome,
    AsyncDockerClient,
    AsyncGhOptions,
    AsyncGitHubMutationClient,
    AsyncGitHubReadClient,
    AsyncPipelineOutcome,
    CleanupState,
    PartialOutputStatus,
    PipeDrainState,
    RepoSlug,
    TerminationReason,
)
from network_faults import (  # noqa: E402  # pylint: disable=wrong-import-position
    Reply,
    canned_client,
)


def _completed(res: SimpleNamespace) -> AsyncCommandOutcome:
    return AsyncCommandOutcome(
        reason=TerminationReason.COMPLETED,
        returncode=res.returncode,
        stdout=res.stdout.encode("utf-8"),
        stderr=res.stderr.encode("utf-8"),
        partial=PartialOutputStatus(
            stdout=PipeDrainState.COMPLETE,
            stderr=PipeDrainState.COMPLETE,
            cleanup=CleanupState.NOT_NEEDED,
        ),
        elapsed_secs=0.01,
    )


def _refuse_sudo() -> AsyncBinaryHostClient:
    """The default host client for every test: any command is a failure."""

    async def transport(plan):
        raise AssertionError(f"unexpected host command reached a test: {plan.argv}")

    return AsyncBinaryHostClient(transport=transport)


def _deps(**overrides: object) -> probe.ProbeDeps:
    """The real probe dependencies with the named ones replaced by fakes.

    The binary host refuses every command unless a test supplies its own,
    so no test can reach a real sudo.
    """
    return replace(probe.ProbeDeps(), **{"binary_host": _refuse_sudo, **overrides})


def _binary_host(handler: Callable[..., SimpleNamespace]):
    async def transport(plan):
        return _completed(handler(*plan.argv))

    return lambda: AsyncBinaryHostClient(transport=transport)


def _client_deps(handler: Callable[..., SimpleNamespace], **overrides: object):
    """Docker and GitHub clients answered by `handler`; no real sleeping."""

    async def transport(plan):
        return _completed(handler(*plan.argv))

    async def no_sleep(_secs: float) -> None:
        return None

    return _deps(
        docker=lambda: AsyncDockerClient(transport=transport),
        gh_read=lambda repo: AsyncGitHubReadClient(
            AsyncGhOptions(repo=RepoSlug.parse(repo)), transport=transport
        ),
        gh_mutation=lambda repo: AsyncGitHubMutationClient(
            AsyncGhOptions(repo=RepoSlug.parse(repo)), transport=transport
        ),
        sleep=no_sleep,
        **overrides,
    )


def _args(tmp_path: Path, **overrides: object) -> probe.ProbeArgs:
    """A complete run request under `tmp_path`; keyword overrides replace fields."""
    base = probe.ProbeArgs(
        mode=probe.ProbeMode.COLD,
        repo=str(ROOT),
        artifact=str(tmp_path),
        scratch=str(tmp_path / "scratch"),
        output=str(tmp_path / "result.json"),
        run_id="test",
        guest_edition="server-core",
        timeout_seconds=1,
        export_disk="false",
        export_dir=None,
        disk_run_id="",
        repository=None,
        budget_manifest=None,
    )
    return replace(base, **overrides)


async def _kvm_yes(*, binary_host: object) -> bool:
    return True


async def _kvm_no(*, binary_host: object) -> bool:
    return False


def _roomy_disk(_path: Path) -> int:
    return 60 * 1024**3


async def _stage_noop(
    _repo: object,
    _artifact: object,
    _shared: object,
    _oem: object,
    *,
    fetch_tools: bool = True,
) -> Path:
    return Path(".")


async def _stage_dirs(
    _repo: object,
    _artifact: object,
    shared: Path,
    oem: Path,
    *,
    fetch_tools: bool = True,
) -> Path:
    shared.mkdir()
    oem.mkdir()
    return Path(".")


def test_summary_keeps_unmeasured_capabilities_explicit():
    report = probe.make_report(
        host=probe.HostInfo(kvm=False, free_bytes=20_000_000_000),
        timings=probe.PhaseTimings(),
        guest=None,
        disk=probe.DiskMeasure(),
    )
    assert report.decision == "no-go"
    assert report.detail == "KVM is unavailable on this runner"
    assert report.nextest.status is probe.NextestStatus.NOT_RUN
    assert report.capabilities.powershell == "not-measured"
    assert report.timings.iso_download_seconds is None
    assert report.timings.runtime_prep_seconds is None
    assert report.timings.runtime_install_seconds is None
    assert report.timings.git_prep_seconds is None


def test_vc_redist_download_is_pinned_and_rejects_drift(tmp_path):
    payload = b"test redistributable payload"
    expected = hashlib.sha256(payload).hexdigest()
    http = canned_client(Reply(payload))
    probe._fetch_vc_redist(tmp_path, expected_sha256=expected, http=http)
    assert (tmp_path / "vc_redist.x64.exe").read_bytes() == payload
    try:
        probe._fetch_vc_redist(tmp_path, expected_sha256="0" * 64, http=http)
    except OSError as exc:
        assert "sha256" in str(exc).lower()
    else:
        raise AssertionError("redistributable checksum drift must fail")


def test_mingit_download_is_pinned_and_rejects_drift(tmp_path):
    payload = b"test MinGit archive"
    expected = hashlib.sha256(payload).hexdigest()
    http = canned_client(Reply(payload))
    probe._fetch_mingit(tmp_path, expected_sha256=expected, http=http)
    assert (tmp_path / "mingit.zip").read_bytes() == payload
    try:
        probe._fetch_mingit(tmp_path, expected_sha256="0" * 64, http=http)
    except OSError as exc:
        assert "sha256" in str(exc).lower()
    else:
        raise AssertionError("MinGit checksum drift must fail")


def test_summary_requires_real_replay_counts_for_go():
    guest = probe.GuestResult(
        nextest=probe.NextestResult(run=8, passed=8, failed=0, exit_code=0),
        capabilities=probe.GuestCapabilities(powershell="5.1", admin=True),
    )
    report = probe.make_report(
        host=probe.HostInfo(kvm=True, free_bytes=60_000_000_000),
        timings=probe.PhaseTimings(
            iso_download_seconds=80, install_seconds=400, boot_seconds=65
        ),
        guest=guest,
        disk=probe.DiskMeasure(
            image_bytes=12_000_000_000, compressed_bytes=6_000_000_000
        ),
    )
    assert report.decision == "go"
    assert report.nextest.passed == 8
    assert report.timings.usable_shell_seconds == 545


def test_desktop_report_identifies_edition_and_selector():
    report = probe.make_report(
        host=probe.HostInfo(kvm=False),
        timings=probe.PhaseTimings(),
        guest=None,
        disk=probe.DiskMeasure(),
        guest_edition="win11-enterprise",
    )
    assert report.edition == "Windows 11 Enterprise evaluation"
    assert report.dockur_version == "11e"


def test_failed_replay_is_not_a_go():
    guest = probe.GuestResult(
        nextest=probe.NextestResult(run=1, passed=0, failed=1, exit_code=100)
    )
    report = probe.make_report(
        host=probe.HostInfo(kvm=True, free_bytes=60_000_000_000),
        timings=probe.PhaseTimings(
            iso_download_seconds=80, install_seconds=400, boot_seconds=65
        ),
        guest=guest,
        disk=probe.DiskMeasure(),
    )
    assert report.decision == "no-go"


def test_guest_exception_is_named_in_no_go_report():
    report = probe.make_report(
        host=probe.HostInfo(kvm=True),
        timings=probe.PhaseTimings(observed_total_seconds=510),
        guest=probe.GuestResult(
            error="native executable could not start",
            nextest=probe.NextestResult(status=probe.NextestStatus.NOT_RUN, run=0),
        ),
        disk=probe.DiskMeasure(),
    )
    assert report.decision == "no-go"
    assert report.guest_error == "native executable could not start"
    assert "native executable could not start" in report.detail


def test_dockur_log_timings_do_not_invent_a_boot_boundary():
    log = "\n".join(
        [
            "2026-09-22T00:00:10Z Downloading Windows Server 2025...",
            "2026-09-22T00:01:10Z Extracting Windows Server 2025 image...",
            "2026-09-22T00:02:00Z Booting Windows using QEMU v10...",
        ]
    )
    shell_ready = datetime(2026, 9, 22, 0, 5, tzinfo=timezone.utc).timestamp()
    timings = probe._phase_timings(log, shell_ready - 300, shell_ready)
    assert timings.iso_download_seconds == 60
    # Without firmware boot markers there is no install/first-boot boundary:
    # report only the combined interval, never a guessed split.
    assert timings.boot_seconds is None
    assert timings.install_seconds is None
    assert timings.install_plus_first_boot_seconds == 180


def test_preflight_reports_no_go_and_removes_its_own_scratch(tmp_path):
    scratch = tmp_path / "unique-scratch"
    output = tmp_path / "result.json"
    args = _args(
        tmp_path,
        artifact=str(tmp_path / "missing"),
        scratch=str(scratch),
        output=str(output),
    )
    assert probe.run_probe(args, _deps(kvm_usable=_kvm_no)) == 0
    report = json.loads(output.read_text())
    assert report["reason"] == "KVM is unavailable on this runner"
    assert not scratch.exists()


def test_root_owned_scratch_parent_is_prepared_for_runner(tmp_path):
    scratch = tmp_path / "unique-scratch"
    calls = []

    def root_owned_mkdir(path: Path) -> None:
        if path == scratch:
            raise PermissionError("root-owned /mnt")
        path.mkdir(parents=True)

    def fake_run(*command):
        calls.append(command)
        scratch.mkdir()
        return SimpleNamespace(stdout="", stderr="", returncode=0)

    asyncio.run(
        probe._prepare_scratch(
            scratch,
            privileged_root=tmp_path,
            make_dir=root_owned_mkdir,
            binary_host=_binary_host(fake_run),
        )
    )
    assert scratch.is_dir()
    assert calls == [
        (
            "sudo",
            "install",
            "-d",
            "-o",
            str(probe.os.getuid()),
            "-g",
            str(probe.os.getgid()),
            str(scratch),
        )
    ]


def test_scratch_setup_error_reports_no_go_and_removes_partial_directory(tmp_path):
    scratch = tmp_path / "scratch"

    async def partial_setup(path: Path, *, binary_host: object) -> None:
        path.mkdir()
        raise OSError("simulated sudo install failure")

    output = tmp_path / "result.json"
    args = _args(tmp_path, scratch=str(scratch), output=str(output))
    assert probe.run_probe(args, _deps(prepare_scratch=partial_setup)) == 0
    report = json.loads(output.read_text())
    assert report["decision"] == "no-go"
    assert "simulated sudo install failure" in report["reason"]
    assert not scratch.exists()


def test_root_owned_guest_storage_gets_scoped_privileged_cleanup(tmp_path):
    scratch = tmp_path / "soldr-windows-guest-test"
    scratch.mkdir()
    calls = []

    def denied(_path: Path) -> None:
        raise PermissionError("root-owned Docker storage")

    def fake_run(*command):
        calls.append(command)
        shutil.rmtree(scratch)
        return SimpleNamespace(stdout="", stderr="", returncode=0)

    asyncio.run(
        probe._remove_scratch(
            scratch,
            "test",
            privileged_root=tmp_path,
            remove_tree=denied,
            binary_host=_binary_host(fake_run),
        )
    )
    assert not scratch.exists()
    assert calls == [("sudo", "rm", "-rf", "--", str(scratch))]


def test_privileged_cleanup_refuses_unowned_path(tmp_path):
    scratch = tmp_path / "unrelated"
    scratch.mkdir()

    def denied(_path: Path) -> None:
        raise PermissionError("root-owned")

    def unexpected(*_command):
        raise AssertionError("sudo must not remove an unrelated directory")

    try:
        asyncio.run(
            probe._remove_scratch(
                scratch,
                "test",
                privileged_root=tmp_path,
                remove_tree=denied,
                binary_host=_binary_host(unexpected),
            )
        )
    except PermissionError:
        pass
    else:
        raise AssertionError("unowned scratch path should be rejected")


def test_privileged_cleanup_failure_is_not_hidden(tmp_path):
    scratch = tmp_path / "soldr-windows-guest-test"
    scratch.mkdir()

    def denied(_path: Path) -> None:
        raise PermissionError("root-owned")

    def sudo_denied(*_command):
        return SimpleNamespace(stdout="", stderr="sudo rm denied", returncode=1)

    try:
        asyncio.run(
            probe._remove_scratch(
                scratch,
                "test",
                privileged_root=tmp_path,
                remove_tree=denied,
                binary_host=_binary_host(sudo_denied),
            )
        )
    except OSError as exc:
        assert "sudo rm denied" in str(exc)
    else:
        raise AssertionError("failed privileged cleanup must be reported")
    finally:
        shutil.rmtree(scratch)


def test_scratch_cleanup_failure_is_a_failing_no_go(tmp_path):
    scratch = tmp_path / "soldr-windows-guest-test"
    output = tmp_path / "result.json"

    def denied(_path: Path) -> None:
        raise PermissionError("root-owned")

    args = _args(tmp_path, scratch=str(scratch), output=str(output))
    deps = _deps(kvm_usable=_kvm_no, remove_tree=denied)
    assert probe.run_probe(args, deps) == 1
    report = json.loads(output.read_text())
    assert report["decision"] == "no-go"
    assert "cleanup failed" in report["reason"].lower()


def test_shell_and_replay_have_distinct_timestamps(tmp_path):  # noqa: C901
    marker_times = iter([107.0, 107.5, 108.0, 108.2, 108.7, 110.0])

    def host_created_at(_path: Path, _started: float) -> float | None:
        return next(marker_times)

    async def disk_zero(_storage: Path, *, compress: bool = True) -> probe.DiskMeasure:
        return probe.DiskMeasure()

    shared = tmp_path / "scratch" / "shared"
    inspections = 0

    def fake_run(*command):
        nonlocal inspections
        if command[:2] == ("docker", "inspect") and len(command) == 3:
            return SimpleNamespace(stdout="", stderr="No such object", returncode=1)
        if command[:2] == ("docker", "inspect"):
            inspections += 1
            if inspections == 1:
                (shared / "guest-shell-ready.txt").write_text("ready")
            elif inspections == 2:
                (shared / "runtime-install-start.txt").write_text("ready")
            elif inspections == 3:
                (shared / "runtime-ready.txt").write_text("ready")
            elif inspections == 4:
                (shared / "git-install-start.txt").write_text("ready")
            elif inspections == 5:
                (shared / "tools-ready.txt").write_text("ready")
            elif inspections == 6:
                (shared / "guest-result.json").write_text(
                    json.dumps(
                        {
                            "nextest": {
                                "run": 8,
                                "passed": 8,
                                "failed": 0,
                                "exit_code": 0,
                            }
                        }
                    )
                )
            return SimpleNamespace(stdout="true", stderr="", returncode=0)
        return SimpleNamespace(stdout="", stderr="", returncode=0)

    deps = _client_deps(
        fake_run,
        kvm_usable=_kvm_yes,
        free_bytes=_roomy_disk,
        wall_clock=lambda: 105.0,
        host_created_at=host_created_at,
        stage_payload=_stage_dirs,
        disk_measure=disk_zero,
    )
    output = tmp_path / "result.json"
    args = _args(tmp_path, output=str(output))
    assert probe.run_probe(args, deps) == 0
    report = json.loads(output.read_text())
    assert report["timings"]["usable_shell_seconds"] == 2
    assert report["timings"]["runtime_prep_seconds"] == 0.5
    assert report["timings"]["runtime_install_seconds"] == 0.5
    assert report["timings"]["git_prep_seconds"] == 0.5
    assert round(report["timings"]["replay_seconds"], 1) == 1.3
    assert report["decision"] == "go"
    assert (
        json.loads((tmp_path / "windows-guest-raw-result.json").read_text())["nextest"][
            "passed"
        ]
        == 8
    )
    assert not shared.exists()


def test_operational_failure_reports_no_go_and_cleans_unique_container(tmp_path):
    calls = []

    def fake_run(*command):
        calls.append(command)
        if command[:2] == ("docker", "run"):
            raise OSError("simulated Docker launch failure")
        if command[:2] == ("docker", "inspect"):
            return SimpleNamespace(stdout="", stderr="No such object", returncode=1)
        return SimpleNamespace(stdout="", stderr="", returncode=0)

    deps = _client_deps(
        fake_run,
        kvm_usable=_kvm_yes,
        free_bytes=_roomy_disk,
        stage_payload=_stage_noop,
    )
    output = tmp_path / "result.json"
    args = _args(tmp_path, output=str(output))
    assert probe.run_probe(args, deps) == 0
    report = json.loads(output.read_text())
    assert report["decision"] == "no-go"
    assert "simulated Docker launch failure" in report["reason"]
    assert any(command[:3] == ("docker", "rm", "-f") for command in calls)
    assert not (tmp_path / "scratch").exists()


def test_desktop_launch_uses_11e_without_server_core_override(tmp_path):
    launches = []

    def fake_run(*command):
        if command[:2] == ("docker", "run"):
            launches.append(command)
            raise OSError("simulated Docker launch failure")
        if command[:2] == ("docker", "inspect"):
            return SimpleNamespace(stdout="", stderr="No such object", returncode=1)
        return SimpleNamespace(stdout="", stderr="", returncode=0)

    deps = _client_deps(
        fake_run,
        kvm_usable=_kvm_yes,
        free_bytes=_roomy_disk,
        stage_payload=_stage_noop,
    )
    output = tmp_path / "result.json"
    args = _args(tmp_path, output=str(output), guest_edition="win11-enterprise")
    assert probe.run_probe(args, deps) == 0
    assert len(launches) == 1
    assert "VERSION=11e" in launches[0]
    assert "EDITION=core" not in launches[0]
    assert (
        json.loads(output.read_text())["edition"] == "Windows 11 Enterprise evaluation"
    )


def test_host_marker_time_uses_file_change_time(tmp_path):
    marker = tmp_path / "ready"
    started = probe.time.time() - 1
    marker.write_text("ready")
    created = probe._host_created_at(marker, started)
    assert created is not None
    assert started <= created <= probe.time.time()


def test_cleanup_failure_is_reported_and_fails_workflow(tmp_path):
    def fake_run(*command):
        if command[:2] == ("docker", "run"):
            raise OSError("launch failed")
        return SimpleNamespace(stdout="", stderr="", returncode=0)

    deps = _client_deps(
        fake_run,
        kvm_usable=_kvm_yes,
        free_bytes=_roomy_disk,
        stage_payload=_stage_noop,
    )
    output = tmp_path / "result.json"
    args = _args(tmp_path, output=str(output))
    assert probe.run_probe(args, deps) == 1
    report = json.loads(output.read_text())
    assert report["decision"] == "no-go"
    assert "cleanup failed" in report["reason"].lower()


def test_log_failure_still_attempts_container_removal(tmp_path):
    calls = []

    def fake_run(*command):
        calls.append(command)
        if command[:2] == ("docker", "run"):
            raise OSError("launch failed")
        if command[:2] == ("docker", "logs"):
            raise OSError("log unavailable")
        if command[:2] == ("docker", "inspect"):
            return SimpleNamespace(stdout="", stderr="No such object", returncode=1)
        return SimpleNamespace(stdout="", stderr="", returncode=0)

    deps = _client_deps(
        fake_run,
        kvm_usable=_kvm_yes,
        free_bytes=_roomy_disk,
        stage_payload=_stage_noop,
    )
    args = _args(tmp_path)
    assert probe.run_probe(args, deps) == 0
    assert any(command[:3] == ("docker", "rm", "-f") for command in calls)
    assert not (tmp_path / "scratch").exists()


def test_workflow_is_dispatch_only_and_not_a_required_gate():
    workflow = (ROOT / ".github/workflows/windows-guest-probe.yml").read_text()
    assert "workflow_dispatch:" in workflow
    assert "pull_request:" not in workflow
    assert "push:" not in workflow
    assert "schedule:" not in workflow
    assert "_ci-cross-build-linux.yml" in workflow
    assert "windows_guest_probe.py" in workflow
    assert "windows-guest-nextest.log" in workflow
    assert "windows-guest-vc-redist.log" in workflow
    assert "windows-guest-raw-result.json" in workflow
    assert "guest_edition:" in workflow
    assert "win11-enterprise" in workflow


def test_guest_installs_signed_runtime_before_native_replay():
    guest = (ROOT / "ci" / "windows_guest_probe.ps1").read_text()
    assert "Get-AuthenticodeSignature" in guest
    assert "vc_redist.x64.exe" in guest
    assert "runtime-install-start.txt" in guest
    assert "runtime-ready.txt" in guest
    assert guest.index("runtime-install-start.txt") < guest.index(
        "Invoke-Installer $localRuntime"
    )
    assert guest.index("runtime-ready.txt") < guest.index(
        "$result.nextest = Invoke-Replay"
    )


def test_guest_native_stderr_cannot_abort_nextest_replay():
    guest = (ROOT / "ci" / "windows_guest_probe.ps1").read_text()
    assert "# Windows PowerShell 5.1 promotes a native program's stderr" in guest
    assert "'Continue'" in guest
    assert guest.index("$ErrorActionPreference = 'Continue'") < guest.index(
        "& $nextest nextest run"
    )
    assert guest.index("$exitCode = $LASTEXITCODE") < guest.index(
        "$ErrorActionPreference = $savedErrorActionPreference"
    )


def test_guest_stages_mingit_before_full_selected_replay():
    guest = (ROOT / "ci" / "windows_guest_probe.ps1").read_text()
    assert "mingit.zip" in guest
    assert "Expand-Archive" in guest
    assert "cmd\\git.exe" in guest
    assert "tools-ready.txt" in guest
    assert guest.index("Expand-Archive -LiteralPath") < guest.index(
        "$result.nextest = Invoke-Replay"
    )
    assert "package(soldr-core)" in guest
    assert "not test(" not in guest


# --- soldr#3295 reopen: install/first-boot split, desktop hang, cache restore ---

FIRMWARE_LOG = "\n".join(
    [
        "2026-09-22T00:00:10Z Downloading Windows Server 2025...",
        "2026-09-22T00:01:10Z Extracting Windows Server 2025 image...",
        "2026-09-22T00:02:00Z Booting Windows using QEMU v10...",
        '2026-09-22T00:02:02Z BdsDxe: starting Boot0001 "UEFI QEMU DVD-ROM QM00013 "',
        '2026-09-22T00:07:02Z BdsDxe: starting Boot0004 "Windows Boot Manager" from HD',
        '2026-09-22T00:09:02Z BdsDxe: starting Boot0004 "Windows Boot Manager" from HD',
    ]
)


def _at(minute: int, second: int = 0) -> float:
    return datetime(2026, 9, 22, 0, minute, second, tzinfo=timezone.utc).timestamp()


def test_firmware_boot_markers_split_install_from_first_boot():
    shell_ready = _at(11, 2)
    timings = probe._phase_timings(FIRMWARE_LOG, _at(0), shell_ready)
    assert timings.iso_download_seconds == 60
    assert timings.media_prep_seconds == 50
    # Setup media boot (00:02:02) to the last firmware boot from disk (00:09:02).
    assert timings.install_seconds == 420
    # The last disk boot is the installed OS's first boot: OOBE, logon, OEM.
    assert timings.boot_seconds == 120
    assert timings.install_plus_first_boot_seconds == 542
    assert timings.firmware_disk_boots == 2


def test_disk_boot_after_the_shell_is_not_the_first_boot():
    log = FIRMWARE_LOG + (
        '\n2026-09-22T00:30:00Z BdsDxe: starting Boot0004 "Windows Boot Manager" from HD'
    )
    timings = probe._phase_timings(log, _at(0), _at(11, 2))
    assert timings.boot_seconds == 120
    assert timings.firmware_disk_boots == 2


def test_disk_boots_without_setup_media_are_not_called_an_install():
    log = "\n".join(
        [
            "2026-09-22T00:02:00Z Booting Windows using QEMU v10...",
            '2026-09-22T00:02:30Z BdsDxe: starting Boot0004 "Windows Boot Manager" from HD',
        ]
    )
    timings = probe._phase_timings(log, _at(0), _at(4))
    assert timings.install_seconds is None
    assert timings.boot_seconds is None


BUDGET_MANIFEST = probe.CacheManifest(
    total_max_bytes=9 * 1024**3,
    fail_total_bytes=10_200_547_328,
    family_max_bytes=(5 * 1024**3, 4 * 1024**3),
)


def test_cache_budget_rejects_an_image_with_no_unallocated_room():
    budget = probe.cache_budget(4_891_000_000, BUDGET_MANIFEST, 8_847_955_590)
    assert budget.unallocated_bytes == 0
    assert budget.fits_unallocated is False
    assert budget.projected_live_bytes == 8_847_955_590 + 4_891_000_000
    assert budget.projected_over_fail_total is True
    assert budget.share_of_total_budget == round(4_891_000_000 / (9 * 1024**3), 3)
    assert budget.cache_viable == "no"


def test_cache_budget_without_live_usage_does_not_invent_a_projection():
    budget = probe.cache_budget(None, BUDGET_MANIFEST, None)
    assert budget.projected_live_bytes is None
    assert budget.cache_viable == "not-measured"


def test_restored_boot_timings_come_from_the_restored_container_log():
    log = "\n".join(
        [
            "2026-09-22T01:00:05Z Booting Windows using QEMU v10...",
            '2026-09-22T01:00:07Z BdsDxe: starting Boot0004 "Windows Boot Manager" from HD',
        ]
    )
    started = datetime(2026, 9, 22, 1, 0, 0, tzinfo=timezone.utc).timestamp()
    timings = probe._restore_timings(log, started, started + 67)
    assert timings.reinstalled is False
    assert timings.restored_boot_seconds == 67
    assert timings.restored_firmware_to_shell_seconds == 60


def test_restored_disk_that_boots_setup_media_is_a_reinstall():
    log = '2026-09-22T01:00:07Z BdsDxe: starting Boot0001 "UEFI QEMU DVD-ROM QM00013 "'
    started = datetime(2026, 9, 22, 1, 0, 0, tzinfo=timezone.utc).timestamp()
    timings = probe._restore_timings(log, started, None)
    assert timings.reinstalled is True
    report = probe.make_restore_report(
        host=probe.HostInfo(kvm=True),
        timings=replace(
            timings, restore_download_seconds=60, restore_extract_seconds=30
        ),
        guest=None,
        cache=probe.cache_budget(1, BUDGET_MANIFEST, 0),
    )
    assert report.decision == "no-go"
    assert "reinstall" in report.detail.lower()


def _green_restore_timings(**overrides):
    return replace(
        probe.PhaseTimings(
            reinstalled=False,
            restore_download_seconds=90.0,
            restore_extract_seconds=40.0,
            restored_boot_seconds=70.0,
            restored_firmware_to_shell_seconds=60.0,
            restored_replay_seconds=30.0,
        ),
        **overrides,
    )


def test_restore_go_requires_replay_time_and_budget():
    guest = probe.GuestResult(
        nextest=probe.NextestResult(run=220, passed=220, failed=0, exit_code=0)
    )
    host = probe.HostInfo(kvm=True)
    fits = probe.CacheBudget(cache_viable="unproven-restore", fits_unallocated=True)
    report = probe.make_restore_report(
        host=host, timings=_green_restore_timings(), guest=guest, cache=fits
    )
    assert report.decision == "go"
    assert report.timings.restore_to_shell_seconds == 200
    no_room = probe.CacheBudget(cache_viable="no", fits_unallocated=False)
    report = probe.make_restore_report(
        host=host, timings=_green_restore_timings(), guest=guest, cache=no_room
    )
    assert report.decision == "no-go"
    assert any("budget" in reason for reason in report.reasons)
    slow = _green_restore_timings(restore_download_seconds=700.0)
    report = probe.make_restore_report(host=host, timings=slow, guest=guest, cache=fits)
    assert report.decision == "no-go"
    assert any("ten-minute" in reason for reason in report.reasons)


def test_export_refuses_a_disk_dockur_never_marked_installed(tmp_path):
    storage = tmp_path / "storage"
    storage.mkdir()
    (storage / "data.img").write_bytes(b"\0" * 16)
    try:
        asyncio.run(probe._export_disk(storage, tmp_path / "disk.tar.zst"))
    except OSError as exc:
        assert "windows.boot" in str(exc)
    else:
        raise AssertionError("an unfinished install must not be exported")


def test_export_is_a_sparse_tar_without_the_iso(tmp_path):
    storage = tmp_path / "storage"
    storage.mkdir()
    (storage / "windows.boot").write_text("")
    commands = []

    async def fake_pipeline_transport(plan):
        commands.append(plan.upstream.argv)
        commands.append(plan.downstream.argv)
        assert plan.stdout_path is not None
        plan.stdout_path.write_bytes(b"tar-stream")
        partial = PartialOutputStatus(
            stdout=PipeDrainState.COMPLETE,
            stderr=PipeDrainState.COMPLETE,
            cleanup=CleanupState.NOT_NEEDED,
        )
        return AsyncPipelineOutcome(
            reason=TerminationReason.COMPLETED,
            upstream_returncode=0,
            downstream_returncode=0,
            stdout=b"",
            upstream_stderr=b"",
            downstream_stderr=b"",
            upstream_partial=partial,
            downstream_partial=partial,
            elapsed_secs=0.01,
        )

    destination = tmp_path / "disk.tar.zst"
    measured = asyncio.run(
        probe._export_disk(
            storage,
            destination,
            make_archive=lambda: AsyncArchiveClient(
                pipeline_transport=fake_pipeline_transport
            ),
        )
    )
    tar = commands[0]
    assert tar[:2] == ("sudo", "tar")
    assert "--sparse" in tar and "--exclude=*.iso" in tar
    assert commands[1][0] == "zstd"
    assert measured.compressed_bytes == len(b"tar-stream")
    assert measured.export_seconds is not None and measured.export_seconds >= 0


def test_delete_artifact_removes_only_the_named_run_artifact():
    calls = []

    def fake_run(*command):
        calls.append(command)
        if "-X" not in command:
            payload = json.dumps(
                {
                    "artifacts": [
                        {"id": 111, "name": "windows-guest-disk-image"},
                        {"id": 999, "name": "other-artifact"},
                        {"id": 222, "name": "windows-guest-disk-image"},
                    ]
                }
            )
            return SimpleNamespace(stdout=payload, stderr="", returncode=0)
        return SimpleNamespace(stdout="", stderr="", returncode=0)

    deps = _client_deps(fake_run)
    assert (
        probe.delete_run_artifact(
            "o/r",
            "42",
            "windows-guest-disk-image",
            gh_read=deps.gh_read,
            gh_mutation=deps.gh_mutation,
        )
        == 2
    )
    assert "repos/o/r/actions/runs/42/artifacts" in calls[0]
    assert calls[1][-1] == "repos/o/r/actions/artifacts/111"
    assert calls[2][-1] == "repos/o/r/actions/artifacts/222"


def test_workflow_measures_restore_in_a_second_job_and_deletes_the_disk():
    workflow = (ROOT / ".github/workflows/windows-guest-probe.yml").read_text()
    assert "measure_restore:" in workflow
    assert "--mode restore" in workflow
    assert "--mode delete-artifact" in workflow
    assert "windows-guest-disk-image" in workflow
    assert "retention-days: 1" in workflow
    assert "actions/cache" not in workflow
    # /mnt is root-owned: an unprivileged rm of the export dir fails the job
    # and skips the restore (run 36241951118).
    assert 'sudo rm -rf -- "$EXPORT_DIR"' in workflow


def test_guest_never_shell_executes_a_share_hosted_installer():
    guest = (ROOT / "ci" / "windows_guest_probe.ps1").read_text()
    assert "Start-Process" not in guest
    assert "UseShellExecute = $false" in guest
    assert guest.index("Copy-Item -LiteralPath $runtime") < guest.index(
        "Invoke-Installer $localRuntime"
    )
    assert "WaitForExit($TimeoutSeconds * 1000)" in guest


def test_guest_registers_a_warm_logon_probe_for_the_restored_disk():
    guest = (ROOT / "ci" / "windows_guest_probe.ps1").read_text()
    assert "Register-ScheduledTask" in guest
    assert "-Mode warm" in guest
    assert "$prefix = if ($Mode -eq 'warm') { 'warm-' }" in guest
    # The warm task is registered only after the cold replay produced a result.
    assert guest.index("$result.nextest = Invoke-Replay") < guest.index(
        "Register-ScheduledTask"
    )


def _restore_args(tmp_path):
    return _args(
        tmp_path,
        mode=probe.ProbeMode.RESTORE,
        output=str(tmp_path / "restore.json"),
        run_id="7-restore",
        disk_run_id="7",
        repository="o/r",
    )


def _restore_run_stub(shared, calls):
    """A `_run` stub that plays back one warm-replay restore, recording calls.

    Each `docker inspect` advances the replay by one step, so the caller sees
    the shell-ready, tools-ready, then result checkpoints in order; anything
    else answers with an inert success.
    """
    state = {"inspections": 0}

    def fake_run(*command):
        calls.append(command)
        if command[:3] == ("gh", "run", "download"):
            target = Path(command[command.index("-D") + 1])
            (target / probe.DISK_EXPORT_NAME).write_bytes(b"x" * 1234)
        if command[:2] == ("gh", "api"):
            return SimpleNamespace(
                stdout=json.dumps({"active_caches_size_in_bytes": 8000000000}),
                stderr="",
                returncode=0,
            )
        if command[:2] == ("docker", "logs"):
            return SimpleNamespace(
                stdout='1970-01-01T00:16:50Z BdsDxe: starting Boot0004 "Windows Boot '
                'Manager" from HD\n',
                stderr="",
                returncode=0,
            )
        if command[:2] == ("docker", "inspect") and len(command) == 3:
            return SimpleNamespace(stdout="", stderr="No such object", returncode=1)
        if command[:2] == ("docker", "inspect"):
            state["inspections"] += 1
            _advance_warm_replay(shared, state["inspections"])
            return SimpleNamespace(stdout="true", stderr="", returncode=0)
        return SimpleNamespace(stdout="", stderr="", returncode=0)

    return fake_run


def _advance_warm_replay(shared, inspection):
    """Write the checkpoint the n-th `docker inspect` observes."""
    if inspection == 1:
        (shared / "warm-guest-shell-ready.txt").write_text("ready")
    elif inspection == 2:
        (shared / "warm-tools-ready.txt").write_text("ready")
    elif inspection == 3:
        (shared / "warm-guest-result.json").write_text(
            json.dumps(
                {
                    "mode": "warm",
                    "nextest": {
                        "run": 220,
                        "passed": 220,
                        "failed": 0,
                        "exit_code": 0,
                    },
                }
            )
        )


def test_restore_mode_times_download_extract_boot_and_warm_replay(tmp_path):
    marker_times = iter([1070.0, 1080.0, 1110.0])
    staged = []

    def host_created_at(_path: Path, _started: float) -> float | None:
        return next(marker_times)

    async def extract(_archive: Path, _storage: Path) -> float:
        return 40.0

    async def stage(
        _repo: object,
        _artifact: object,
        shared_dir: Path,
        oem_dir: Path,
        *,
        fetch_tools: bool = True,
    ) -> Path:
        staged.append(fetch_tools)
        shared_dir.mkdir()
        oem_dir.mkdir()
        return Path(".")

    shared = tmp_path / "scratch" / "shared"
    calls = []
    fake_run = _restore_run_stub(shared, calls)
    deps = _client_deps(
        fake_run,
        kvm_usable=_kvm_yes,
        free_bytes=_roomy_disk,
        wall_clock=lambda: 1000.0,
        host_created_at=host_created_at,
        stage_payload=stage,
        extract_disk=extract,
    )
    args = _restore_args(tmp_path)
    assert probe.run_probe(args, deps) == 0
    report = json.loads(Path(args.output).read_text())
    assert staged == [False]
    assert report["mode"] == "restore"
    assert report["reinstalled"] is False
    assert report["timings"]["restore_extract_seconds"] == 40.0
    assert report["timings"]["restored_boot_seconds"] == 70.0
    assert report["timings"]["restored_firmware_to_shell_seconds"] == 60.0
    assert report["timings"]["restored_replay_seconds"] == 30.0
    assert report["nextest"]["passed"] == 220
    assert report["cache"]["compressed_bytes"] == 1234
    assert report["cache"]["live_usage_bytes"] == 8_000_000_000
    # The real manifest's families already fill the whole budget.
    assert report["cache"]["cache_viable"] == "no"
    assert report["decision"] == "no-go"
    download = next(c for c in calls if c[:3] == ("gh", "run", "download"))
    assert download[3] == "7" and "windows-guest-disk-image" in download
    assert (tmp_path / "windows-guest-restore-raw-result.json").is_file()
    assert (tmp_path / "windows-guest-restore-container.log").is_file()
    assert not (tmp_path / "scratch").exists()


def test_cold_mode_exports_only_a_disk_with_the_warm_task(tmp_path, monkeypatch):
    async def disk_measure(
        _storage: Path, *, compress: bool = True
    ) -> probe.DiskMeasure:
        return probe.DiskMeasure(image_bytes=1, emit=("image_bytes",))

    exports = []

    async def fake_export(storage: Path, destination: Path) -> probe.DiskMeasure:
        exports.append(destination)
        return probe.DiskMeasure(compressed_bytes=99, export_seconds=3.0)

    github_output = tmp_path / "github-output"
    monkeypatch.setenv("GITHUB_OUTPUT", str(github_output))
    shared = tmp_path / "scratch" / "shared"
    warm_task = True

    def fake_run(*command):
        if command[:2] == ("docker", "inspect") and len(command) == 3:
            return SimpleNamespace(stdout="", stderr="No such object", returncode=1)
        if command[:2] == ("docker", "inspect"):
            (shared / "guest-result.json").write_text(
                json.dumps({"capabilities": {"warm_task": warm_task}})
            )
            return SimpleNamespace(stdout="true", stderr="", returncode=0)
        return SimpleNamespace(stdout="", stderr="", returncode=0)

    deps = _client_deps(
        fake_run,
        kvm_usable=_kvm_yes,
        free_bytes=_roomy_disk,
        host_created_at=lambda _path, _started: None,
        stage_payload=_stage_dirs,
        disk_measure=disk_measure,
        export_disk=fake_export,
    )

    def cold_args(name: str) -> probe.ProbeArgs:
        return _args(
            tmp_path,
            output=str(tmp_path / f"{name}.json"),
            export_disk="true",
            export_dir=str(tmp_path / "export"),
        )

    assert probe.run_probe(cold_args("with-task"), deps) == 0
    report = json.loads((tmp_path / "with-task.json").read_text())
    assert exports == [tmp_path / "export" / probe.DISK_EXPORT_NAME]
    assert report["disk"]["compressed_bytes"] == 99
    assert report["disk"]["export_seconds"] == 3.0
    assert github_output.read_text() == "disk_exported=true\n"

    warm_task = False
    exports.clear()
    github_output.unlink()
    assert probe.run_probe(cold_args("without-task"), deps) == 0
    assert not exports
    assert not github_output.exists()


def test_every_record_field_is_serialized_by_name():
    """A field added to a record must also reach `_named`, or this fails."""
    report = probe.make_report(
        host=probe.HostInfo(kvm=True),
        timings=probe.PhaseTimings(),
        guest=None,
        disk=probe.DiskMeasure(),
    )
    records = (
        probe.HostInfo(),
        probe.PhaseTimings(),
        probe.DiskMeasure(),
        probe.CacheBudget(),
        report.nextest,
        probe.GuestCapabilities(),
        report,
    )
    for record in records:
        declared = {item.name for item in fields(record)}
        if isinstance(record, probe.ProbeReport):
            # The JSON spells `detail` as `reason`; every other field is kept.
            declared = (declared - {"detail"}) | {"reason"}
        assert set(probe._named(record)) == declared, type(record).__name__


def _only(expected: tuple[str, ...], effect: Callable[[], None]):
    """A host command fake that performs `effect` for `expected` and fails otherwise."""

    def run(*command):
        if command != expected:
            raise AssertionError(f"unexpected host command: {command}")
        effect()
        return SimpleNamespace(stdout="", stderr="", returncode=0)

    return run


def test_sudo_scratch_removal_runs_only_the_scoped_rm(tmp_path):
    scratch = tmp_path / "soldr-windows-guest-test"
    scratch.mkdir()

    def denied(_path: Path) -> None:
        raise PermissionError("root-owned Docker storage")

    fake = _only(
        ("sudo", "rm", "-rf", "--", str(scratch)),
        lambda: shutil.rmtree(scratch),
    )
    asyncio.run(
        probe._remove_scratch(
            scratch,
            "test",
            privileged_root=tmp_path,
            remove_tree=denied,
            binary_host=_binary_host(fake),
        )
    )
    assert not scratch.exists()


def test_sudo_kvm_chmod_runs_only_the_device_chmod():
    device = Path("/dev/null")  # a character device this test can stat
    answers = iter([False, True])  # root-only until the chmod, then usable
    fake = _only(
        ("sudo", "chmod", "0666", str(device)),
        lambda: None,
    )
    usable = asyncio.run(
        probe._kvm_usable(
            binary_host=_binary_host(fake),
            device=device,
            access=lambda _path, _mode: next(answers),
        )
    )
    assert usable is True


def test_sudo_scratch_install_runs_only_the_scoped_install(tmp_path):
    scratch = tmp_path / "unique-scratch"

    def root_owned_mkdir(path: Path) -> None:
        if path == scratch:
            raise PermissionError("root-owned /mnt")
        path.mkdir(parents=True)

    fake = _only(
        (
            "sudo",
            "install",
            "-d",
            "-o",
            str(os.getuid()),
            "-g",
            str(os.getgid()),
            str(scratch),
        ),
        lambda: scratch.mkdir(),
    )
    asyncio.run(
        probe._prepare_scratch(
            scratch,
            privileged_root=tmp_path,
            make_dir=root_owned_mkdir,
            binary_host=_binary_host(fake),
        )
    )
    assert scratch.is_dir()
