"""Golden argv, validation, decoder, and live worker tests for release probes (#5663)."""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import json
import sys
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[1]
for _p in (ROOT / "src", ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))

from _tools import (  # noqa: E402
    AUTHENTICODE_SCRIPT,
    WORKER_SCRIPT,
    AuthenticodeStatusRequest,
    AuthenticodeVerdict,
    CheckDistVersionRequest,
    CheckModuleImportRequest,
    DistVersionResult,
    InvocationPlan,
    ModuleImportResult,
    ModuleName,
    PackageName,
    ProbeBinaryPath,
    ProcessOutput,
    ReleaseProbeClient,
    ReleaseProbeError,
    ReleaseProbeErrorKind,
    ReleaseProbeManifest,
    ToolId,
    VersionSpec,
    decode_authenticode_output,
    decode_dist_version_output,
    decode_module_import_output,
)


def test_release_probe_value_types_reject_unsafe_inputs() -> None:
    for bad_pkg in ("", "-bad", "bad pkg", "soldr;id", "bad\nname"):
        with pytest.raises(ValueError):
            PackageName(bad_pkg)
    for bad_ver in ("", "-1.0", "1.0 2.0", "1.0\n2.0"):
        with pytest.raises(ValueError):
            VersionSpec(bad_ver)
    for bad_mod in ("", "soldr..bad", "123mod", "soldr;import os", "soldr-pkg"):
        with pytest.raises(ValueError):
            ModuleName(bad_mod)
    for bad_path in (Path(""), Path("   "), Path("bad\npath"), Path("bad\x00path")):
        with pytest.raises(ValueError):
            ProbeBinaryPath(bad_path)

    assert PackageName("soldr-maturin").value == "soldr-maturin"
    assert VersionSpec("1.14.1.post1").value == "1.14.1.post1"
    assert ModuleName("soldr._process").value == "soldr._process"


def test_release_probe_manifest_renders_golden_argv_without_dash_c_or_dash_command(
    tmp_path: Path,
) -> None:
    worker = tmp_path / "worker.py"
    ps1 = tmp_path / "authenticode.ps1"
    manifest = ReleaseProbeManifest(worker_script=worker, authenticode_script=ps1)

    py = ProbeBinaryPath(tmp_path / "venv" / "bin" / "python")
    dist_plan = manifest.render(
        CheckDistVersionRequest(
            python=py,
            package=PackageName("soldr-maturin"),
            expected_version=VersionSpec("1.14.1.post1"),
        )
    )
    assert dist_plan.tool is ToolId.RELEASE_PROBE
    assert dist_plan.operation == "dist-version"
    assert "-c" not in dist_plan.argv
    assert dist_plan.argv == (
        str(py.value),
        "-I",
        str(worker),
        "dist-version",
        "--package",
        "soldr-maturin",
        "--expected",
        "1.14.1.post1",
    )

    mod_plan = manifest.render(
        CheckModuleImportRequest(
            python=py,
            module=ModuleName("soldr"),
        )
    )
    assert mod_plan.operation == "module-import"
    assert "-c" not in mod_plan.argv
    assert mod_plan.argv == (
        str(py.value),
        "-I",
        str(worker),
        "module-import",
        "--module",
        "soldr",
    )

    binary = tmp_path / "bin with 'quotes'" / "soldr.exe"
    auth_plan = manifest.render(
        AuthenticodeStatusRequest(binary=ProbeBinaryPath(binary))
    )
    assert auth_plan.operation == "authenticode-status"
    assert "-Command" not in auth_plan.argv
    assert auth_plan.argv == (
        "powershell",
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-File",
        str(ps1),
        "-LiteralPath",
        str(binary),
    )


def test_release_probe_manifest_render_performs_zero_filesystem_io(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    def _boom(self: Path, strict: bool = False) -> Path:
        del self, strict
        raise AssertionError("Path.resolve() must not be called inside pure render()")

    monkeypatch.setattr(Path, "resolve", _boom)
    manifest = ReleaseProbeManifest(
        worker_script=tmp_path / "worker.py",
        authenticode_script=tmp_path / "authenticode.ps1",
    )
    target = Path("nonexistent-dir") / "soldr.exe"
    plan = manifest.render(AuthenticodeStatusRequest(binary=ProbeBinaryPath(target)))
    assert plan.argv[-2:] == ("-LiteralPath", str(target))


def test_release_probe_decoders_classify_valid_and_error_outputs() -> None:
    assert decode_dist_version_output(
        json.dumps({"package": "soldr-maturin", "version": "1.14.1.post1"}),
        expected_package="soldr-maturin",
        expected_version="1.14.1.post1",
    ) == DistVersionResult(package="soldr-maturin", version="1.14.1.post1")

    with pytest.raises(ReleaseProbeError) as mismatch:
        decode_dist_version_output(
            json.dumps({"package": "soldr-maturin", "version": "0.0.1"}),
            expected_package="soldr-maturin",
            expected_version="1.14.1.post1",
        )
    assert mismatch.value.kind is ReleaseProbeErrorKind.VERSION_MISMATCH

    assert decode_module_import_output(
        json.dumps({"module": "soldr", "file": "/venv/soldr/__init__.py"}),
        expected_module="soldr",
    ) == ModuleImportResult(module="soldr", file_path="/venv/soldr/__init__.py")

    with pytest.raises(ReleaseProbeError) as missing_file:
        decode_module_import_output(
            json.dumps({"module": "soldr", "file": ""}),
            expected_module="soldr",
        )
    assert missing_file.value.kind is ReleaseProbeErrorKind.MISSING_MODULE_FILE

    valid_auth = decode_authenticode_output("Valid\r\n")
    assert valid_auth.verdict is AuthenticodeVerdict.VALID
    assert valid_auth.is_valid
    assert valid_auth.raw_label == "Valid"

    unsigned_auth = decode_authenticode_output("NotSigned\n")
    assert unsigned_auth.verdict is AuthenticodeVerdict.NOT_SIGNED
    assert not unsigned_auth.is_valid

    other_auth = decode_authenticode_output("CustomStatus")
    assert other_auth.verdict is AuthenticodeVerdict.OTHER
    assert other_auth.raw_label == "CustomStatus"

    with pytest.raises(ReleaseProbeError) as empty_auth:
        decode_authenticode_output("   ")
    assert empty_auth.value.kind is ReleaseProbeErrorKind.INVALID_OUTPUT


def test_release_probe_client_maps_transport_errors_and_inherited_output(
    tmp_path: Path,
) -> None:
    recorded: list[InvocationPlan] = []

    def ok_inherited(plan: InvocationPlan) -> ProcessOutput:
        recorded.append(plan)
        return ProcessOutput(returncode=0, stdout="", stderr="")

    res = ReleaseProbeClient(transport=ok_inherited).check_dist_version(
        Path(sys.executable),
        "soldr-maturin",
        "1.14.1.post1",
        inherited_output=True,
    )
    assert res == DistVersionResult(package="soldr-maturin", version="1.14.1.post1")
    assert len(recorded) == 1

    def missing_exe(plan: InvocationPlan) -> ProcessOutput:
        return ProcessOutput(
            returncode=127,
            stdout="",
            stderr=f"{plan.argv[0]}: not found",
            missing_executable=True,
        )

    with pytest.raises(ReleaseProbeError) as missing_err:
        ReleaseProbeClient(transport=missing_exe).authenticode_status(
            tmp_path / "soldr.exe"
        )
    assert missing_err.value.kind is ReleaseProbeErrorKind.MISSING_EXECUTABLE

    def timed_out(_plan: InvocationPlan) -> ProcessOutput:
        return ProcessOutput(
            returncode=124, stdout="", stderr="timeout", timed_out=True
        )

    with pytest.raises(ReleaseProbeError) as timeout_err:
        ReleaseProbeClient(transport=timed_out).check_module_import(
            Path(sys.executable), "json"
        )
    assert timeout_err.value.kind is ReleaseProbeErrorKind.TIMED_OUT


def test_live_release_probe_worker_runs_isolated_module_import() -> None:
    assert WORKER_SCRIPT.is_file()
    assert AUTHENTICODE_SCRIPT.is_file()
    client = ReleaseProbeClient()
    result = client.check_module_import(Path(sys.executable), "json")
    assert result.module == "json"
    assert result.file_path.endswith("__init__.py")
