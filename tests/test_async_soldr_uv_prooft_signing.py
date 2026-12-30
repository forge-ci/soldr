"""RED -> GREEN unit tests for async soldr, uv/maturin, prooft, and signing tools (soldr#5727).

Covers:
1. Golden argv rendering tests for every new manifest (`AsyncSoldrManifest`,
   `AsyncUvManifest`, `AsyncMaturinManifest`, `AsyncProoftManifest`,
   `AsyncSigningManifest`) with zero I/O.
2. Input validation rejection tests (flag injection, control chars, empty
   strings, empty paths, invalid options).
3. Typed JSON/text decoder tests (success, malformed output, non-zero exit,
   missing executable, timeout, cancellation, output-limit overflow).
4. Mandatory secret redaction tests for `az account get-access-token` and
   `jsign` error paths so bearer tokens never leak into error messages or repr.
5. `default_async_transport` forwarding `base_env` (regression test).
6. `TOOL_REGISTRY` membership for every new async tool adapter.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import asyncio
import sys
from dataclasses import dataclass
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parent.parent
for _p in (ROOT / "src", ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))  # pyright: ignore[reportSysPathMutation]

from _tools import (  # noqa: E402
    TOOL_REGISTRY,
    AsyncCommandOutcome,
    AsyncInvocationPlan,
    AsyncMaturinClient,
    AsyncMaturinManifest,
    AsyncMaturinOptions,
    AsyncProoftClient,
    AsyncProoftError,
    AsyncProoftErrorKind,
    AsyncProoftManifest,
    AsyncSigningClient,
    AsyncSigningError,
    AsyncSigningErrorKind,
    AsyncSigningManifest,
    AsyncSoldrClient,
    AsyncSoldrError,
    AsyncSoldrErrorKind,
    AsyncSoldrManifest,
    AsyncSoldrOptions,
    AsyncToolId,
    AsyncUvClient,
    AsyncUvError,
    AsyncUvErrorKind,
    AsyncUvManifest,
    AzAccessTokenRequest,
    AzureAccessToken,
    CleanupState,
    IndexUrl,
    JsignSignRequest,
    MaturinBuildRequest,
    MaturinCompatibility,
    MaturinSdistRequest,
    OnlyBinarySpec,
    OutputStream,
    PackageNameSpec,
    PartialOutputStatus,
    PipeDrainState,
    ProoftCommitSha,
    ProoftEmitRequest,
    ProoftGateName,
    ProoftLaneCommand,
    ProoftLaneName,
    ProoftRunLaneRequest,
    ProoftVerifyIdentity,
    ProoftVerifySignedRequest,
    PythonSpec,
    RequirementSpec,
    SigningAccount,
    SigningEndpointHost,
    SigningProfile,
    SigningResourceUrl,
    SoldrArchiveExtractRequest,
    SoldrArchivePackRequest,
    SoldrBrokerAction,
    SoldrBrokerActionRequest,
    SoldrBuildRequest,
    SoldrCacheAction,
    SoldrCacheActionRequest,
    SoldrCargoAudit,
    SoldrCargoCheck,
    SoldrCargoClean,
    SoldrCargoClippy,
    SoldrCargoDylint,
    SoldrCargoFmt,
    SoldrCargoNextestArchive,
    SoldrCargoNextestRun,
    SoldrCargoRequest,
    SoldrCargoTest,
    SoldrCargoTree,
    SoldrDaemonAction,
    SoldrDaemonActionRequest,
    SoldrDylintPrepareRequest,
    SoldrDylintRunRequest,
    SoldrEnvJsonRequest,
    SoldrGcMaintainJsonRequest,
    SoldrLintAttestPlanRequest,
    SoldrLogsPathsJsonRequest,
    SoldrPrepareRequest,
    SoldrRustcVerboseVersionRequest,
    SoldrRustupComponentAddRequest,
    SoldrRustupRunCargoRequest,
    SoldrRustupTargetAddRequest,
    SoldrRustupToolchainInstallRequest,
    SoldrRustupToolchainUninstallRequest,
    SoldrRustupWhichRequest,
    SoldrSessionEndJsonRequest,
    SoldrShimsJsonRequest,
    SoldrToolchainDoctorJsonRequest,
    SoldrToolchainLinkRequest,
    SoldrVersionJsonRequest,
    SoldrVersionRequest,
    SoldrWheelRequest,
    SoldrZccacheVersionRequest,
    TerminationReason,
    UvPipInstallRequest,
    UvPythonInstallRequest,
    UvRunPytestRequest,
    UvVenvRequest,
    UvVersionRequest,
    UvxMaturinSdistRequest,
    default_async_transport,
    parse_cli_partition_cargo_request,
    parse_soldr_build_options,
)

import soldr._env as _env  # noqa: E402


def _ok_outcome(
    stdout: bytes = b"", stderr: bytes = b"", returncode: int = 0
) -> AsyncCommandOutcome:
    return AsyncCommandOutcome(
        reason=TerminationReason.COMPLETED,
        returncode=returncode,
        stdout=stdout,
        stderr=stderr,
        partial=PartialOutputStatus(
            stdout=PipeDrainState.COMPLETE,
            stderr=PipeDrainState.COMPLETE,
            cleanup=CleanupState.NOT_NEEDED,
        ),
        elapsed_secs=0.01,
    )


def _fail_outcome(
    reason: TerminationReason,
    *,
    stdout: bytes = b"",
    stderr: bytes = b"",
    missing_executable: bool = False,
    spawn_error: str | None = None,
    exceeded_stream: OutputStream | None = None,
) -> AsyncCommandOutcome:
    return AsyncCommandOutcome(
        reason=reason,
        returncode=None,
        stdout=stdout,
        stderr=stderr,
        partial=PartialOutputStatus(
            stdout=PipeDrainState.PARTIAL,
            stderr=PipeDrainState.PARTIAL,
            cleanup=CleanupState.TREE_VERIFIED,
        ),
        elapsed_secs=0.02,
        exceeded_stream=exceeded_stream,
        missing_executable=missing_executable,
        spawn_error=spawn_error,
    )


def test_tool_registry_contains_all_new_async_tools() -> None:
    ids = {entry.tool_id for entry in TOOL_REGISTRY}
    for required in (
        AsyncToolId.SOLDR,
        AsyncToolId.UV,
        AsyncToolId.MATURIN,
        AsyncToolId.PROOFT,
        AsyncToolId.AZ,
        AsyncToolId.JSIGN,
    ):
        assert required in ids
    for entry in TOOL_REGISTRY:
        assert (ROOT / entry.manifest_module).is_file()
        assert (ROOT / entry.client_module).is_file()


def test_soldr_manifest_golden_argv_coverage() -> None:
    manifest = AsyncSoldrManifest(AsyncSoldrOptions(program="/opt/soldr"))

    assert manifest.render(SoldrVersionRequest()).argv == ("/opt/soldr", "--version")
    assert manifest.render(SoldrVersionJsonRequest()).argv == (
        "/opt/soldr",
        "version",
        "--json",
    )
    assert manifest.render(SoldrZccacheVersionRequest()).argv == (
        "/opt/soldr",
        "zccache",
        "--version",
    )
    assert manifest.render(
        SoldrPrepareRequest(
            target="x86_64-unknown-linux-gnu",
            github_env=Path("gh.env"),
            save=Path("save.tar"),
            restore=Path("rest.tar"),
        )
    ).argv == (
        "/opt/soldr",
        "prepare",
        "--target",
        "x86_64-unknown-linux-gnu",
        "--github-env",
        "gh.env",
        "--save",
        "save.tar",
        "--restore",
        "rest.tar",
    )
    assert manifest.render(
        SoldrBuildRequest(
            release=True,
            target="win-x64",
            packages=("soldr-cli",),
            features=("tokio-console",),
            bin_name="soldr",
            extra_options=parse_soldr_build_options(["--locked", "-j", "4"]),
        )
    ).argv == (
        "/opt/soldr",
        "build",
        "--release",
        "--target",
        "win-x64",
        "--package",
        "soldr-cli",
        "--features",
        "tokio-console",
        "--bin",
        "soldr",
        "--locked",
        "--jobs",
        "4",
    )
    assert manifest.render(
        SoldrWheelRequest(target="x86_64-unknown-linux-gnu")
    ).argv == (
        "/opt/soldr",
        "wheel",
        "--release",
        "--target",
        "x86_64-unknown-linux-gnu",
        "--locked",
        "--strip",
        "--target-dir",
        "target",
        "--out",
        "dist",
    )
    assert manifest.render(
        SoldrArchiveExtractRequest(Path("a.tar.zst"), Path("out"))
    ).argv == ("/opt/soldr", "archive", "--input", "a.tar.zst", "--extract-dir", "out")
    assert manifest.render(
        SoldrArchivePackRequest(Path("pkg"), Path("out.tar.zst"), zstd_level=9)
    ).argv == (
        "/opt/soldr",
        "archive",
        "--stage-dir",
        "pkg",
        "--output",
        "out.tar.zst",
        "--zstd-level",
        "9",
    )
    assert manifest.render(SoldrEnvJsonRequest("x86_64-unknown-linux-gnu")).argv == (
        "/opt/soldr",
        "env",
        "--target",
        "x86_64-unknown-linux-gnu",
        "--json",
    )
    assert manifest.render(SoldrShimsJsonRequest()).argv == (
        "/opt/soldr",
        "shims",
        "--json",
    )
    assert manifest.render(SoldrLogsPathsJsonRequest()).argv == (
        "/opt/soldr",
        "logs",
        "paths",
        "--json",
    )
    assert manifest.render(SoldrGcMaintainJsonRequest(Path("/tmp/root"))).argv == (
        "/opt/soldr",
        "gc",
        "maintain",
        "--root",
        "/tmp/root",
        "--json",
    )
    assert manifest.render(SoldrSessionEndJsonRequest(session_id="abc")).argv == (
        "/opt/soldr",
        "session-end",
        "--id",
        "abc",
        "--json",
    )
    assert manifest.render(
        SoldrCacheActionRequest(
            SoldrCacheAction.SHUTDOWN, shutdown_timeout_seconds=30, json_output=True
        )
    ).argv == (
        "/opt/soldr",
        "cache",
        "shutdown",
        "--shutdown-timeout-seconds",
        "30",
        "--json",
    )
    assert manifest.render(
        SoldrDaemonActionRequest(SoldrDaemonAction.STATUS, json_output=True)
    ).argv == ("/opt/soldr", "daemon", "status", "--json")
    assert manifest.render(SoldrBrokerActionRequest(SoldrBrokerAction.STOP)).argv == (
        "/opt/soldr",
        "broker",
        "stop",
    )
    assert manifest.render(SoldrToolchainDoctorJsonRequest()).argv == (
        "/opt/soldr",
        "toolchain",
        "doctor",
        "--json",
    )
    assert manifest.render(SoldrToolchainLinkRequest(Path("shims"))).argv == (
        "/opt/soldr",
        "toolchain",
        "link",
        "--shim-dir",
        "shims",
        "--force",
    )
    assert manifest.render(SoldrRustupWhichRequest("rustc")).argv == (
        "/opt/soldr",
        "rustup",
        "which",
        "rustc",
    )
    assert manifest.render(SoldrRustupToolchainUninstallRequest("1.100.1")).argv == (
        "/opt/soldr",
        "rustup",
        "toolchain",
        "uninstall",
        "1.100.1",
    )
    assert manifest.render(
        SoldrRustupToolchainInstallRequest(
            channel="1.100.1",
            profile="minimal",
            targets=("x86_64-pc-windows-gnu",),
            components=("clippy",),
        )
    ).argv == (
        "/opt/soldr",
        "rustup",
        "toolchain",
        "install",
        "1.100.1",
        "--profile",
        "minimal",
        "--target",
        "x86_64-pc-windows-gnu",
        "--component",
        "clippy",
    )
    assert manifest.render(
        SoldrRustupComponentAddRequest("1.100.1", "llvm-tools-preview")
    ).argv == (
        "/opt/soldr",
        "rustup",
        "component",
        "add",
        "--toolchain",
        "1.100.1",
        "llvm-tools-preview",
    )
    assert manifest.render(
        SoldrRustupTargetAddRequest("1.100.1", "wasm32-wasip1-threads")
    ).argv == (
        "/opt/soldr",
        "rustup",
        "target",
        "add",
        "wasm32-wasip1-threads",
        "--toolchain",
        "1.100.1",
    )
    assert manifest.render(SoldrRustcVerboseVersionRequest(uppercase_v=True)).argv == (
        "/opt/soldr",
        "rustc",
        "-Vv",
    )
    assert manifest.render(SoldrDylintPrepareRequest()).argv == (
        "/opt/soldr",
        "dylint",
        "prepare",
    )
    assert manifest.render(
        SoldrDylintRunRequest(Path("Cargo.toml"), Path("dylints"), "soldr_dylints")
    ).argv == (
        "/opt/soldr",
        "dylint",
        "--manifest-path",
        "Cargo.toml",
        "--path",
        "dylints",
        "--pattern",
        "soldr_dylints",
    )
    assert manifest.render(
        SoldrLintAttestPlanRequest(
            report_out=Path("r.json"),
            with_guards=True,
            base_ref="origin/main",
            python_changed=False,
            with_python_tests=True,
            remote_only=True,
        )
    ).argv == (
        "/opt/soldr",
        "lint",
        "attest-plan",
        "--report-out",
        "r.json",
        "--with-guards",
        "--base-ref",
        "origin/main",
        "--python-unchanged",
        "--with-python-tests",
        "--remote-only",
    )
    assert manifest.render(
        SoldrCargoRequest(SoldrCargoFmt(all_crates=True, check=True))
    ).argv == ("/opt/soldr", "cargo", "fmt", "--all", "--", "--check")
    assert manifest.render(SoldrCargoRequest(SoldrCargoAudit())).argv == (
        "/opt/soldr",
        "cargo",
        "audit",
    )
    assert manifest.render(
        SoldrCargoRequest(
            SoldrCargoTree(package="soldr-cli", edges="features", invert="zccache")
        )
    ).argv == (
        "/opt/soldr",
        "cargo",
        "tree",
        "-p",
        "soldr-cli",
        "-e",
        "features",
        "-i",
        "zccache",
    )
    assert manifest.render(
        SoldrCargoRequest(
            SoldrCargoClippy(workspace=True, all_targets=True, deny_warnings=True)
        )
    ).argv == (
        "/opt/soldr",
        "cargo",
        "clippy",
        "--workspace",
        "--all-targets",
        "--",
        "-D",
        "warnings",
    )
    assert manifest.render(
        SoldrCargoRequest(
            SoldrCargoDylint(
                all_libs=True,
                workspace=True,
                lib=True,
                bins=True,
                targets=("x86_64-unknown-linux-gnu",),
            )
        )
    ).argv == (
        "/opt/soldr",
        "cargo",
        "dylint",
        "--all",
        "--",
        "--workspace",
        "--lib",
        "--bins",
        "--target",
        "x86_64-unknown-linux-gnu",
    )
    assert manifest.render(
        SoldrCargoRequest(
            SoldrCargoNextestArchive(
                cargo_profile="ci-fast",
                target="x86_64-pc-windows-msvc",
                archive_file=Path("tests.tar.zst"),
            )
        )
    ).argv == (
        "/opt/soldr",
        "cargo",
        "nextest",
        "archive",
        "--cargo-profile",
        "ci-fast",
        "--target",
        "x86_64-pc-windows-msvc",
        "--workspace",
        "--archive-file",
        "tests.tar.zst",
        "--archive-format",
        "tar-zst",
    )
    assert manifest.render(
        SoldrCargoRequest(
            SoldrCargoNextestRun(no_fail_fast=True, workspace=True, test_threads=1)
        )
    ).argv == (
        "/opt/soldr",
        "cargo",
        "nextest",
        "run",
        "--no-fail-fast",
        "--workspace",
        "--lib",
        "--tests",
        "--test-threads",
        "1",
    )
    assert manifest.render(
        SoldrRustupRunCargoRequest(
            "1.100.1",
            SoldrCargoClean(
                packages=("soldr-cli",),
                target="aarch64-unknown-linux-musl",
                release=True,
            ),
        )
    ).argv == (
        "/opt/soldr",
        "rustup",
        "run",
        "1.100.1",
        "cargo",
        "clean",
        "--package",
        "soldr-cli",
        "--target",
        "aarch64-unknown-linux-musl",
        "--release",
    )
    assert manifest.render(
        SoldrCargoRequest(SoldrCargoCheck(manifest_path=Path("f/Cargo.toml")))
    ).argv == ("/opt/soldr", "cargo", "check", "--manifest-path", "f/Cargo.toml")
    assert manifest.render(
        SoldrCargoRequest(
            SoldrCargoTest(
                packages=("soldr-platform",),
                no_run=True,
                lib=True,
                bins=True,
                target="x86_64-pc-windows-msvc",
                message_format="json",
            )
        )
    ).argv == (
        "/opt/soldr",
        "cargo",
        "test",
        "--no-run",
        "--lib",
        "--bins",
        "--target",
        "x86_64-pc-windows-msvc",
        "--message-format=json",
        "-p",
        "soldr-platform",
    )
    part_req = parse_cli_partition_cargo_request(
        ["build", "-p", "soldr-cli"], empty_target=True
    )
    assert manifest.render(part_req).argv == (
        "/opt/soldr",
        "cargo",
        "build",
        "--locked",
        "--package",
        "soldr-cli",
        "--timings",
        "-Zsection-timings",
        "--message-format=json-render-diagnostics",
    )


def test_uv_maturin_prooft_signing_golden_argv() -> None:
    uv = AsyncUvManifest()
    assert uv.render(UvVersionRequest()).argv == ("uv", "--version")
    assert uv.render(
        UvVenvRequest(Path("v"), python=PythonSpec("/usr/bin/python3"), clear=True)
    ).argv == ("uv", "venv", "--python", "/usr/bin/python3", "--clear", "v")
    assert uv.render(
        UvPipInstallRequest(
            python=Path("v/bin/python"),
            requirements=(RequirementSpec("soldr==0.9.70"),),
            no_config=True,
            refresh=True,
            index_url=IndexUrl("https://pypi.org/simple"),
            only_binary=OnlyBinarySpec(":all:"),
            no_binary=(PackageNameSpec("soldr-maturin"),),
        )
    ).argv == (
        "uv",
        "pip",
        "install",
        "--python",
        "v/bin/python",
        "--no-config",
        "--refresh",
        "--no-binary",
        "soldr-maturin",
        "--index-url",
        "https://pypi.org/simple",
        "--only-binary=:all:",
        "soldr==0.9.70",
    )
    assert uv.render(UvPythonInstallRequest(PythonSpec("3.13"))).argv == (
        "uv",
        "python",
        "install",
        "3.13",
    )
    assert uv.render(
        UvRunPytestRequest(
            test_paths=(Path("tests/test_x.py"),),
            with_specs=(RequirementSpec("pytest>=8.0"),),
        )
    ).argv == (
        "uv",
        "run",
        "--no-project",
        "--with",
        "pytest>=8.0",
        "python",
        "-m",
        "pytest",
        "-q",
        "tests/test_x.py",
    )
    assert uv.render(
        UvxMaturinSdistRequest(
            from_spec=RequirementSpec("maturin>=1.7,<2"),
            manifest_path=Path("crates/soldr-cli/Cargo.toml"),
            out_dir=Path("dist"),
        )
    ).argv == (
        "uvx",
        "--from",
        "maturin>=1.7,<2",
        "maturin",
        "sdist",
        "--manifest-path",
        "crates/soldr-cli/Cargo.toml",
        "--out",
        "dist",
    )

    maturin = AsyncMaturinManifest(AsyncMaturinOptions(program="/venv/bin/maturin"))
    assert maturin.render(
        MaturinSdistRequest(Path("crates/soldr-cli/Cargo.toml"), Path("dist"))
    ).argv == (
        "/venv/bin/maturin",
        "sdist",
        "--manifest-path",
        "crates/soldr-cli/Cargo.toml",
        "--out",
        "dist",
    )
    assert maturin.render(
        MaturinBuildRequest(
            target="x86_64-unknown-linux-gnu",
            target_dir=Path("target"),
            out_dir=Path("dist"),
            compatibility=MaturinCompatibility.MANYLINUX_2_17,
        )
    ).argv == (
        "/venv/bin/maturin",
        "build",
        "--release",
        "--locked",
        "--strip",
        "--target",
        "x86_64-unknown-linux-gnu",
        "--target-dir",
        "target",
        "--out",
        "dist",
        "--compatibility",
        "manylinux_2_17",
    )

    prooft = AsyncProoftManifest()
    assert prooft.render(
        ProoftVerifySignedRequest(
            attestation_path=Path("att.json"),
            bundle_path=Path("att.sigstore.json"),
            identity=ProoftVerifyIdentity(
                repository="forge-ci/soldr",
                workflow="forge-ci/soldr/.github/workflows/ci.yml@refs/heads/main",
                ref="refs/heads/main",
                head=ProoftCommitSha("a" * 40),
            ),
            checks=(ProoftGateName("rust/all/ci-static"),),
        )
    ).argv == (
        "prooft",
        "verify-signed",
        "att.json",
        "att.sigstore.json",
        "--repository",
        "forge-ci/soldr",
        "--workflow",
        "forge-ci/soldr/.github/workflows/ci.yml@refs/heads/main",
        "--ref",
        "refs/heads/main",
        "--head",
        "a" * 40,
        "--check",
        "rust/all/ci-static",
    )
    assert prooft.render(ProoftEmitRequest(ProoftCommitSha("b" * 40))).argv == (
        "prooft",
        "emit",
        "b" * 40,
    )
    assert prooft.render(
        ProoftRunLaneRequest(
            ProoftLaneCommand(ProoftLaneName("rust"), ("python", "ci/push_lint.py"))
        )
    ).argv == ("prooft", "run", "rust", "--", "python", "ci/push_lint.py")

    signing = AsyncSigningManifest()
    assert signing.render(AzAccessTokenRequest()).argv == (
        "az",
        "account",
        "get-access-token",
        "--resource",
        "https://codesigning.azure.net",
        "--query",
        "accessToken",
        "-o",
        "tsv",
    )
    sign_plan = signing.render(
        JsignSignRequest(
            jar=Path("jsign.jar"),
            endpoint_host=SigningEndpointHost("eus.codesigning.azure.net"),
            account=SigningAccount("acct"),
            profile=SigningProfile("prof"),
            files=(Path("soldr.exe"),),
        )
    )
    assert sign_plan.tool is AsyncToolId.JSIGN
    assert sign_plan.argv == (
        "java",
        "-jar",
        "jsign.jar",
        "--storetype",
        "TRUSTEDSIGNING",
        "--keystore",
        "eus.codesigning.azure.net",
        "--storepass",
        "env:AZURE_SIGNING_TOKEN",
        "--alias",
        "acct/prof",
        "--alg",
        "SHA-256",
        "--tsaurl",
        "http://timestamp.acs.microsoft.com",
        "--tsmode",
        "RFC3161",
        "--replace",
        "soldr.exe",
    )


def test_input_validation_rejects_injection_control_chars_and_empty_values() -> None:
    with pytest.raises(ValueError, match="flag injection"):
        SoldrPrepareRequest(target="--evil")
    with pytest.raises(ValueError, match="control characters"):
        SoldrPrepareRequest(target="x86_64\n--evil")
    with pytest.raises(ValueError, match="must not be empty"):
        SoldrBuildRequest(packages=("",))
    with pytest.raises(ValueError, match="unsupported soldr build"):
        parse_soldr_build_options(["--arbitrary-evil-flag"])
    with pytest.raises(ValueError, match="flag injection"):
        RequirementSpec("--index-url=evil")
    with pytest.raises(ValueError, match="control characters"):
        PythonSpec("3.13\x00")
    with pytest.raises(ValueError, match="at least one requirement"):
        UvPipInstallRequest(python=Path("py"), requirements=())
    with pytest.raises(ValueError, match="flag injection"):
        ProoftCommitSha("-HEAD")
    with pytest.raises(ValueError, match="must not be empty"):
        ProoftLaneCommand(ProoftLaneName("rust"), ())
    with pytest.raises(ValueError, match="https://"):
        SigningResourceUrl("http://insecure.example")
    with pytest.raises(ValueError, match="flag injection"):
        SigningAccount("--bad")
    with pytest.raises(ValueError, match="at least one file"):
        JsignSignRequest(
            jar=Path("jsign.jar"),
            endpoint_host=SigningEndpointHost("eus.codesigning.azure.net"),
            account=SigningAccount("acct"),
            profile=SigningProfile("prof"),
            files=(),
        )


def test_async_soldr_client_decoders_and_error_kinds() -> None:
    async def _run() -> None:
        async def ok_version(plan: AsyncInvocationPlan) -> AsyncCommandOutcome:
            if plan.operation == "version":
                return _ok_outcome(b"soldr 0.9.70 (abcdef 2026-12-01)\n")
            if plan.operation == "version-json":
                return _ok_outcome(
                    b'{"soldr_version": "0.9.70", "root_dir": "/tmp/root"}\n'
                )
            return _ok_outcome(b"rustc 1.100.1\nhost: x86_64-unknown-linux-gnu\n")

        client = AsyncSoldrClient(transport=ok_version)
        assert (await client.version()).version == "0.9.70"
        vj = await client.version_json()
        assert vj.soldr_version == "0.9.70"
        assert vj.root_dir == "/tmp/root"
        assert (await client.rustc_verbose_version()).host == "x86_64-unknown-linux-gnu"

        # Malformed JSON / banner
        async def bad_json(_plan: AsyncInvocationPlan) -> AsyncCommandOutcome:
            return _ok_outcome(b"not-json")

        with pytest.raises(AsyncSoldrError) as exc_malformed:
            await AsyncSoldrClient(transport=bad_json).version_json()
        assert exc_malformed.value.kind is AsyncSoldrErrorKind.MALFORMED_OUTPUT

        # Non-zero exit, missing exe, timeout, cancellation, output limit
        @dataclass(frozen=True)
        class _ErrorCase:
            outcome: AsyncCommandOutcome
            expected: AsyncSoldrErrorKind

        cases: tuple[_ErrorCase, ...] = (
            _ErrorCase(
                _ok_outcome(stderr=b"boom", returncode=2),
                AsyncSoldrErrorKind.EXIT_ERROR,
            ),
            _ErrorCase(
                _fail_outcome(
                    TerminationReason.SPAWN_FAILED,
                    missing_executable=True,
                    spawn_error="not found",
                ),
                AsyncSoldrErrorKind.UNAVAILABLE,
            ),
            _ErrorCase(
                _fail_outcome(TerminationReason.TIMED_OUT),
                AsyncSoldrErrorKind.TIMEOUT,
            ),
            _ErrorCase(
                _fail_outcome(TerminationReason.CANCELLED),
                AsyncSoldrErrorKind.CANCELLED,
            ),
            _ErrorCase(
                _fail_outcome(
                    TerminationReason.OUTPUT_LIMIT_EXCEEDED,
                    exceeded_stream=OutputStream.STDOUT,
                ),
                AsyncSoldrErrorKind.OUTPUT_LIMIT,
            ),
        )
        for case in cases:

            async def _transport(
                _p: AsyncInvocationPlan, res: AsyncCommandOutcome = case.outcome
            ) -> AsyncCommandOutcome:
                return res

            with pytest.raises(AsyncSoldrError) as exc_info:
                await AsyncSoldrClient(transport=_transport).version()
            assert exc_info.value.kind is case.expected

    asyncio.run(_run())


def test_async_uv_and_prooft_client_decoders_and_error_kinds() -> None:
    async def _run() -> None:
        async def uv_ok(_plan: AsyncInvocationPlan) -> AsyncCommandOutcome:
            return _ok_outcome(b"uv 0.7.12 (abcdef 2026-10-01)\n")

        assert (await AsyncUvClient(transport=uv_ok).version()).release == "0.7.12"

        async def uv_bad(_plan: AsyncInvocationPlan) -> AsyncCommandOutcome:
            return _ok_outcome(b"garbage\n")

        with pytest.raises(AsyncUvError) as uv_exc:
            await AsyncUvClient(transport=uv_bad).version()
        assert uv_exc.value.kind is AsyncUvErrorKind.MALFORMED_OUTPUT

        async def uv_timeout(_plan: AsyncInvocationPlan) -> AsyncCommandOutcome:
            return _fail_outcome(TerminationReason.TIMED_OUT)

        with pytest.raises(AsyncUvError) as uv_to:
            await AsyncMaturinClient(transport=uv_timeout).sdist(
                MaturinSdistRequest(Path("Cargo.toml"), Path("dist"))
            )
        assert uv_to.value.kind is AsyncUvErrorKind.TIMEOUT

        async def prooft_ok(_plan: AsyncInvocationPlan) -> AsyncCommandOutcome:
            return _ok_outcome(b'{"gates": ["rust/all/ci-static"]}')

        bundle = await AsyncProoftClient(transport=prooft_ok).emit(
            ProoftCommitSha("c" * 40)
        )
        assert bundle.payload == {"gates": ["rust/all/ci-static"]}

        async def prooft_bad_json(_plan: AsyncInvocationPlan) -> AsyncCommandOutcome:
            return _ok_outcome(b"{bad")

        with pytest.raises(AsyncProoftError) as pr_exc:
            await AsyncProoftClient(transport=prooft_bad_json).emit(
                ProoftCommitSha("c" * 40)
            )
        assert pr_exc.value.kind is AsyncProoftErrorKind.MALFORMED_OUTPUT

        async def prooft_cancel(_plan: AsyncInvocationPlan) -> AsyncCommandOutcome:
            return _fail_outcome(TerminationReason.CANCELLED)

        with pytest.raises(AsyncProoftError) as pr_cancel:
            await AsyncProoftClient(transport=prooft_cancel).emit(
                ProoftCommitSha("c" * 40)
            )
        assert pr_cancel.value.kind is AsyncProoftErrorKind.CANCELLED

    asyncio.run(_run())


def test_async_signing_client_mandatory_secret_redaction() -> None:
    secret_jwt = "eyJhbGciOiJSUzI1NiJ9.eyJzdWIiOiJ0ZXN0In0.SUPERSECRET_SIG_XYZ123"
    partial_token = "RAW_PARTIAL_AZURE_SECRET_TOKEN_999888"

    async def _run() -> None:
        # 1. Success returns opaque wrapper whose repr/str never reveal token
        async def ok_az(_plan: AsyncInvocationPlan) -> AsyncCommandOutcome:
            return _ok_outcome(f"{secret_jwt}\n".encode())

        token = await AsyncSigningClient(transport=ok_az).get_access_token()
        assert isinstance(token, AzureAccessToken)
        assert token.secret_value() == secret_jwt
        assert secret_jwt not in repr(token)
        assert secret_jwt not in str(token)

        # 2. Malformed multi-token output MUST redact token bytes
        async def malformed_az(_plan: AsyncInvocationPlan) -> AsyncCommandOutcome:
            return _ok_outcome(f"{partial_token} extra-junk".encode())

        with pytest.raises(AsyncSigningError) as malformed_exc:
            await AsyncSigningClient(transport=malformed_az).get_access_token()
        assert malformed_exc.value.kind is AsyncSigningErrorKind.MALFORMED_OUTPUT
        assert partial_token not in str(malformed_exc.value)

        # 3. Non-zero exit echoing token in stderr/stdout MUST redact token bytes
        async def failed_az(_plan: AsyncInvocationPlan) -> AsyncCommandOutcome:
            return _ok_outcome(
                stdout=partial_token.encode(),
                stderr=f"AADSTS error with token={partial_token} and {secret_jwt}".encode(),
                returncode=1,
            )

        with pytest.raises(AsyncSigningError) as exit_exc:
            await AsyncSigningClient(transport=failed_az).get_access_token()
        assert exit_exc.value.kind is AsyncSigningErrorKind.EXIT_ERROR
        assert partial_token not in str(exit_exc.value)
        assert secret_jwt not in str(exit_exc.value)

        # 4. jsign failure echoing the injected token MUST redact it and keep token off argv
        captured_plans: list[AsyncInvocationPlan] = []

        async def failed_jsign(plan: AsyncInvocationPlan) -> AsyncCommandOutcome:
            captured_plans.append(plan)
            return _ok_outcome(
                stderr=f"jsign error while using {secret_jwt}".encode(),
                returncode=1,
            )

        req = JsignSignRequest(
            jar=Path("jsign.jar"),
            endpoint_host=SigningEndpointHost("eus.codesigning.azure.net"),
            account=SigningAccount("acct"),
            profile=SigningProfile("prof"),
            files=(Path("a.exe"),),
        )
        with pytest.raises(AsyncSigningError) as jsign_exc:
            await AsyncSigningClient(transport=failed_jsign).sign_files(
                req, token=token
            )
        assert jsign_exc.value.kind is AsyncSigningErrorKind.EXIT_ERROR
        assert secret_jwt not in str(jsign_exc.value)
        assert len(captured_plans) == 1
        assert all(secret_jwt not in arg for arg in captured_plans[0].argv)
        assert captured_plans[0].policy.base_env is not None
        assert captured_plans[0].policy.base_env["AZURE_SIGNING_TOKEN"] == secret_jwt

    asyncio.run(_run())


def test_default_async_transport_forwards_base_env() -> None:
    """Regression: `default_async_transport` must preserve `plan.policy.base_env`."""

    async def _run() -> None:
        env = _env.child_env()
        env["SOLDR_TEST_ENV_FORWARD_PROBE"] = "forwarded-ok"
        plan = AsyncInvocationPlan(
            tool=AsyncToolId.SOLDR,
            operation="env-probe",
            argv=(
                sys.executable,
                "-c",
                "import os; print(os.environ['SOLDR_TEST_ENV_FORWARD_PROBE'])",
            ),
            policy=AsyncSoldrManifest()
            .render(SoldrVersionRequest(), base_env=env)
            .policy,
        )
        outcome = await default_async_transport(plan)
        assert outcome.reason is TerminationReason.COMPLETED
        assert outcome.returncode == 0
        assert outcome.stdout.decode("utf-8").strip() == "forwarded-ok"

    asyncio.run(_run())
