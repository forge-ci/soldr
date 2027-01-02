"""Pure typed invocation manifest for `soldr` CLI commands in CI & scripts (soldr#5727).

Only this module spells ``soldr`` subcommands, flags, and output formats for
``ci/`` and ``.github/scripts/``. Rendering performs zero filesystem or
subprocess I/O and produces deterministic ``AsyncInvocationPlan`` records.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

from collections.abc import Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import assert_never

from soldr._env import EnvMap

from ._async_transport import (
    AsyncCommandPolicy,
    AsyncInvocationPlan,
    AsyncToolId,
    StdioMode,
)
from .async_soldr_types import (
    AsyncSoldrOptions,
    SoldrArchiveExtractRequest,
    SoldrArchivePackRequest,
    SoldrBrokerAction,
    SoldrBrokerActionRequest,
    SoldrBuildOption,
    SoldrBuildRequest,
    SoldrCacheAction,
    SoldrCacheActionRequest,
    SoldrCargoAudit,
    SoldrCargoBuild,
    SoldrCargoCheck,
    SoldrCargoClean,
    SoldrCargoClippy,
    SoldrCargoDylint,
    SoldrCargoFmt,
    SoldrCargoNextestArchive,
    SoldrCargoNextestRun,
    SoldrCargoRequest,
    SoldrCargoSubcommand,
    SoldrCargoTest,
    SoldrCargoTree,
    SoldrCliRequest,
    SoldrDaemonAction,
    SoldrDaemonActionRequest,
    SoldrDylintPrepareRequest,
    SoldrDylintRunRequest,
    SoldrEnvJsonRequest,
    SoldrGcMaintainJsonRequest,
    SoldrLintAttestPlanRequest,
    SoldrLintCrossRequest,
    SoldrLintFmtRequest,
    SoldrLogsPathsJsonRequest,
    SoldrPrepareRequest,
    SoldrRustcVerboseVersionRequest,
    SoldrRustupComponentAddRequest,
    SoldrRustupRunCargoRequest,
    SoldrRustupTargetAddRequest,
    SoldrRustupToolchainInstallRequest,
    SoldrRustupToolchainUninstallRequest,
    SoldrRustupWhichRequest,
    SoldrSdistMetadata,
    SoldrSessionEndJsonRequest,
    SoldrShimsJsonRequest,
    SoldrTestCapacityRunnerRequest,
    SoldrToolchainDoctorJsonRequest,
    SoldrToolchainLinkRequest,
    SoldrVersionJsonRequest,
    SoldrVersionRequest,
    SoldrWheelRequest,
    SoldrZccacheVersionRequest,
    build_flag_wire,
    build_option_wire,
    parse_soldr_build_options,
    validate_soldr_deadline,
)


@dataclass(frozen=True)
class _BoolFlag:
    enabled: bool
    flag: str


@dataclass(frozen=True)
class _OptValue:
    value: str | Path | None
    flag: str


@dataclass(frozen=True)
class _RenderedCargoSub:
    operation: str
    argv: tuple[str, ...]


# stringly: edge
def _cache_action_wire(action: SoldrCacheAction) -> str:
    return action.value


# stringly: edge
def _daemon_action_wire(action: SoldrDaemonAction) -> str:
    return action.value


# stringly: edge
def _broker_action_wire(action: SoldrBrokerAction) -> str:
    return action.value


def _append_build_options(argv: list[str], options: Sequence[SoldrBuildOption]) -> None:
    for opt in options:
        if opt.flag is not None:
            argv.append(build_flag_wire(opt.flag))
        elif opt.option is not None and opt.value is not None:
            argv.extend([build_option_wire(opt.option), opt.value])


def _append_bool_flags(argv: list[str], items: Sequence[_BoolFlag]) -> None:
    for item in items:
        if item.enabled:
            argv.append(item.flag)


def _append_opt_values(argv: list[str], items: Sequence[_OptValue]) -> None:
    for item in items:
        if item.value is not None:
            argv.extend([item.flag, str(item.value)])


def _render_cargo_build(sub: SoldrCargoBuild) -> _RenderedCargoSub:
    argv: list[str] = ["build"]
    _append_bool_flags(
        argv, (_BoolFlag(sub.release, "--release"), _BoolFlag(sub.locked, "--locked"))
    )
    if sub.profile is not None:
        argv.extend(["--profile", sub.profile])
    for pkg in sub.packages:
        argv.extend(["-p", pkg])
    for b in sub.bins:
        argv.extend(["--bin", b])
    if sub.features:
        argv.extend(["--features", ",".join(sub.features)])
    _append_opt_values(
        argv,
        (
            _OptValue(sub.target, "--target"),
            _OptValue(sub.target_dir, "--target-dir"),
            _OptValue(sub.manifest_path, "--manifest-path"),
        ),
    )
    if sub.verbose:
        argv.append("-v")
    _append_build_options(argv, sub.extra_options)
    _append_bool_flags(
        argv,
        (
            _BoolFlag(sub.timings, "--timings"),
            _BoolFlag(sub.unstable_section_timings, "-Zsection-timings"),
        ),
    )
    if sub.message_format is not None:
        argv.append(f"--message-format={sub.message_format}")
    return _RenderedCargoSub("cargo-build", tuple(argv))


def _render_cargo_check(sub: SoldrCargoCheck) -> _RenderedCargoSub:
    argv: list[str] = ["check"]
    for pkg in sub.packages:
        argv.extend(["-p", pkg])
    _append_opt_values(
        argv,
        (
            _OptValue(sub.manifest_path, "--manifest-path"),
            _OptValue(sub.target, "--target"),
        ),
    )
    _append_build_options(argv, sub.extra_options)
    _append_bool_flags(
        argv,
        (
            _BoolFlag(sub.locked, "--locked"),
            _BoolFlag(sub.timings, "--timings"),
            _BoolFlag(sub.unstable_section_timings, "-Zsection-timings"),
        ),
    )
    if sub.message_format is not None:
        argv.append(f"--message-format={sub.message_format}")
    return _RenderedCargoSub("cargo-check", tuple(argv))


def _render_cargo_dylint(sub: SoldrCargoDylint) -> _RenderedCargoSub:
    argv: list[str] = ["dylint"]
    if sub.all_libs:
        argv.append("--all")
    _append_opt_values(
        argv,
        (
            _OptValue(sub.path, "--path"),
            _OptValue(sub.manifest_path, "--manifest-path"),
        ),
    )
    argv.append("--")
    if sub.workspace:
        argv.append("--workspace")
    for pkg in sub.packages:
        argv.extend(["-p", pkg])
    _append_bool_flags(
        argv,
        (
            _BoolFlag(sub.all_targets, "--all-targets"),
            _BoolFlag(sub.lib, "--lib"),
            _BoolFlag(sub.bins, "--bins"),
            _BoolFlag(sub.tests, "--tests"),
            _BoolFlag(sub.examples, "--examples"),
            _BoolFlag(sub.benches, "--benches"),
        ),
    )
    for target in sub.targets:
        argv.extend(["--target", target])
    return _RenderedCargoSub("cargo-dylint", tuple(argv))


def _render_cargo_test(sub: SoldrCargoTest) -> _RenderedCargoSub:
    argv: list[str] = ["test"]
    _append_bool_flags(
        argv,
        (
            _BoolFlag(sub.no_run, "--no-run"),
            _BoolFlag(sub.lib, "--lib"),
            _BoolFlag(sub.bins, "--bins"),
        ),
    )
    _append_opt_values(argv, (_OptValue(sub.target, "--target"),))
    if sub.message_format is not None:
        argv.append(f"--message-format={sub.message_format}")
    for pkg in sub.packages:
        argv.extend(["-p", pkg])
    _append_build_options(argv, sub.extra_options)
    _append_bool_flags(
        argv,
        (
            _BoolFlag(sub.locked, "--locked"),
            _BoolFlag(sub.timings, "--timings"),
            _BoolFlag(sub.unstable_section_timings, "-Zsection-timings"),
        ),
    )
    return _RenderedCargoSub("cargo-test", tuple(argv))


def _render_cargo_clippy(sub: SoldrCargoClippy) -> _RenderedCargoSub:
    argv: list[str] = ["clippy"]
    if sub.workspace:
        argv.append("--workspace")
    for pkg in sub.packages:
        argv.extend(["-p", pkg])
    _append_bool_flags(
        argv,
        (
            _BoolFlag(sub.all_targets, "--all-targets"),
            _BoolFlag(sub.lib, "--lib"),
            _BoolFlag(sub.bins, "--bins"),
        ),
    )
    for target in sub.targets:
        argv.extend(["--target", target])
    if sub.deny_warnings:
        argv.extend(["--", "-D", "warnings"])
    return _RenderedCargoSub("cargo-clippy", tuple(argv))


def _render_cargo_clean(sub: SoldrCargoClean) -> _RenderedCargoSub:
    argv: list[str] = ["clean"]
    for pkg in sub.packages:
        argv.extend(["--package", pkg])
    _append_opt_values(argv, (_OptValue(sub.target, "--target"),))
    if sub.release:
        argv.append("--release")
    _append_opt_values(argv, (_OptValue(sub.profile, "--profile"),))
    return _RenderedCargoSub("cargo-clean", tuple(argv))


def _render_cargo_nextest(
    sub: SoldrCargoNextestArchive | SoldrCargoNextestRun,
) -> _RenderedCargoSub:
    match sub:
        case SoldrCargoNextestArchive():
            argv: list[str] = [
                "nextest",
                "archive",
                "--cargo-profile",
                sub.cargo_profile,
                "--target",
                sub.target,
            ]
            if sub.workspace:
                argv.append("--workspace")
            argv.extend(
                [
                    "--archive-file",
                    str(sub.archive_file),
                    "--archive-format",
                    sub.archive_format,
                ]
            )
            return _RenderedCargoSub("cargo-nextest-archive", tuple(argv))
        case SoldrCargoNextestRun():
            argv = ["nextest", "run"]
            _append_bool_flags(
                argv,
                (
                    _BoolFlag(sub.no_fail_fast, "--no-fail-fast"),
                    _BoolFlag(sub.workspace, "--workspace"),
                ),
            )
            for pkg in sub.packages:
                argv.extend(["-p", pkg])
            _append_bool_flags(
                argv, (_BoolFlag(sub.lib, "--lib"), _BoolFlag(sub.tests, "--tests"))
            )
            if sub.test_threads is not None:
                argv.extend(["--test-threads", str(sub.test_threads)])
            return _RenderedCargoSub("cargo-nextest-run", tuple(argv))
        case _:
            assert_never(sub)


def _render_cargo_simple(
    sub: (
        SoldrCargoClean
        | SoldrCargoFmt
        | SoldrCargoAudit
        | SoldrCargoTree
        | SoldrSdistMetadata
        | SoldrCargoNextestArchive
        | SoldrCargoNextestRun
    ),
) -> _RenderedCargoSub:
    match sub:
        case SoldrCargoClean():
            return _render_cargo_clean(sub)
        case SoldrCargoFmt():
            argv: list[str] = ["fmt"]
            _append_bool_flags(argv, (_BoolFlag(sub.all_crates, "--all"),))
            if sub.check:
                argv.extend(["--", "--check"])
            return _RenderedCargoSub("cargo-fmt", tuple(argv))
        case SoldrCargoAudit():
            return _RenderedCargoSub("cargo-audit", ("audit",))
        case SoldrSdistMetadata():
            return _RenderedCargoSub(
                "cargo-metadata",
                (
                    "metadata",
                    "--offline",
                    "--no-deps",
                    "--format-version",
                    "1",
                    "--manifest-path",
                    str(sub.manifest_path),
                ),
            )
        case SoldrCargoTree():
            argv = ["tree", "-p", sub.package]
            _append_opt_values(
                argv, (_OptValue(sub.edges, "-e"), _OptValue(sub.invert, "-i"))
            )
            return _RenderedCargoSub("cargo-tree", tuple(argv))
        case SoldrCargoNextestArchive() | SoldrCargoNextestRun():
            return _render_cargo_nextest(sub)
        case _:
            assert_never(sub)


def _render_cargo_subcommand(sub: SoldrCargoSubcommand) -> _RenderedCargoSub:
    match sub:
        case SoldrCargoBuild():
            return _render_cargo_build(sub)
        case SoldrCargoCheck():
            return _render_cargo_check(sub)
        case SoldrCargoClippy():
            return _render_cargo_clippy(sub)
        case SoldrCargoDylint():
            return _render_cargo_dylint(sub)
        case SoldrCargoTest():
            return _render_cargo_test(sub)
        case (
            SoldrCargoClean()
            | SoldrCargoFmt()
            | SoldrCargoAudit()
            | SoldrCargoTree()
            | SoldrSdistMetadata()
            | SoldrCargoNextestArchive()
            | SoldrCargoNextestRun()
        ):
            return _render_cargo_simple(sub)
        case _:
            assert_never(sub)


def parse_cli_partition_cargo_request(
    args: Sequence[str],
    *,
    empty_target: bool,
    deadline_secs: float = 1800.0,
) -> SoldrCargoRequest:
    """Parse validated Cargo partition args (``build``/``check``/``test``) into ``SoldrCargoRequest``."""
    if not args:
        raise ValueError("cargo subcommand args must not be empty")
    verb = args[0]
    options = parse_soldr_build_options(args[1:])
    msg_fmt = "json-render-diagnostics" if empty_target else None
    if verb == "build":
        sub: SoldrCargoSubcommand = SoldrCargoBuild(
            locked=True,
            timings=True,
            unstable_section_timings=True,
            message_format=msg_fmt,
            extra_options=options,
        )
    elif verb == "check":
        sub = SoldrCargoCheck(
            locked=True,
            timings=True,
            unstable_section_timings=True,
            message_format=msg_fmt,
            extra_options=options,
        )
    elif verb == "test":
        sub = SoldrCargoTest(
            locked=True,
            timings=True,
            unstable_section_timings=True,
            message_format=msg_fmt,
            extra_options=options,
        )
    else:
        raise ValueError(f"unsupported cli_partition cargo subcommand: {verb!r}")
    return SoldrCargoRequest(subcommand=sub, deadline_secs=deadline_secs)


@dataclass(frozen=True)
class _RenderedSoldrOp:
    operation: str
    tail: tuple[str, ...]
    deadline_secs: float


def _render_soldr_build(req: SoldrBuildRequest) -> _RenderedSoldrOp:
    argv: list[str] = ["build"]
    _append_bool_flags(
        argv, (_BoolFlag(req.release, "--release"), _BoolFlag(req.locked, "--locked"))
    )
    _append_opt_values(
        argv,
        (
            _OptValue(req.profile, "--profile"),
            _OptValue(req.manifest_path, "--manifest-path"),
            _OptValue(req.target, "--target"),
        ),
    )
    for pkg in req.packages:
        argv.extend(["--package", pkg])
    if req.features:
        argv.extend(["--features", ",".join(req.features)])
    _append_opt_values(
        argv,
        (_OptValue(req.bin_name, "--bin"), _OptValue(req.target_dir, "--target-dir")),
    )
    _append_build_options(argv, req.extra_options)
    return _RenderedSoldrOp("build", tuple(argv), req.deadline_secs)


def _render_soldr_lint_attest_plan(
    req: SoldrLintAttestPlanRequest,
) -> _RenderedSoldrOp:
    argv: list[str] = ["lint", "attest-plan"]
    if req.report_out is not None:
        argv.extend(["--report-out", str(req.report_out)])
    if req.with_guards:
        argv.append("--with-guards")
        if req.base_ref is not None:
            argv.extend(["--base-ref", req.base_ref])
    argv.append("--python-changed" if req.python_changed else "--python-unchanged")
    if req.with_python_tests:
        argv.append("--with-python-tests")
    if req.remote_only:
        argv.append("--remote-only")
    if req.explain_plan:
        argv.append("--explain-plan")
    if req.json_format:
        argv.extend(["--format", "json"])
    return _RenderedSoldrOp("lint-attest-plan", tuple(argv), req.deadline_secs)


def _render_soldr_queries(
    request: (
        SoldrEnvJsonRequest
        | SoldrShimsJsonRequest
        | SoldrLogsPathsJsonRequest
        | SoldrGcMaintainJsonRequest
        | SoldrSessionEndJsonRequest
    ),
) -> _RenderedSoldrOp:
    match request:
        case SoldrEnvJsonRequest(target=target, deadline_secs=deadline):
            return _RenderedSoldrOp(
                "env-json", ("env", "--target", target, "--json"), deadline
            )
        case SoldrShimsJsonRequest(deadline_secs=deadline):
            return _RenderedSoldrOp("shims-json", ("shims", "--json"), deadline)
        case SoldrLogsPathsJsonRequest(deadline_secs=deadline):
            return _RenderedSoldrOp(
                "logs-paths-json", ("logs", "paths", "--json"), deadline
            )
        case SoldrGcMaintainJsonRequest(root=root, deadline_secs=deadline):
            return _RenderedSoldrOp(
                "gc-maintain-json",
                ("gc", "maintain", "--root", str(root), "--json"),
                deadline,
            )
        case SoldrSessionEndJsonRequest(session_id=session_id, deadline_secs=deadline):
            argv: list[str] = ["session-end"]
            _append_opt_values(argv, (_OptValue(session_id, "--id"),))
            argv.append("--json")
            return _RenderedSoldrOp("session-end-json", tuple(argv), deadline)
        case _:
            assert_never(request)


def _render_soldr_lifecycle(
    request: (
        SoldrVersionRequest
        | SoldrVersionJsonRequest
        | SoldrZccacheVersionRequest
        | SoldrPrepareRequest
        | SoldrBuildRequest
        | SoldrWheelRequest
        | SoldrArchiveExtractRequest
        | SoldrArchivePackRequest
        | SoldrEnvJsonRequest
        | SoldrShimsJsonRequest
        | SoldrLogsPathsJsonRequest
        | SoldrGcMaintainJsonRequest
        | SoldrSessionEndJsonRequest
    ),
) -> _RenderedSoldrOp:
    match request:
        case SoldrVersionRequest(deadline_secs=deadline):
            return _RenderedSoldrOp("version", ("--version",), deadline)
        case SoldrVersionJsonRequest(deadline_secs=deadline):
            return _RenderedSoldrOp("version-json", ("version", "--json"), deadline)
        case SoldrZccacheVersionRequest(deadline_secs=deadline):
            return _RenderedSoldrOp(
                "zccache-version", ("zccache", "--version"), deadline
            )
        case SoldrPrepareRequest():
            argv: list[str] = ["prepare", "--target", request.target]
            _append_opt_values(
                argv,
                (
                    _OptValue(request.github_env, "--github-env"),
                    _OptValue(request.save, "--save"),
                    _OptValue(request.restore, "--restore"),
                ),
            )
            return _RenderedSoldrOp("prepare", tuple(argv), request.deadline_secs)
        case SoldrBuildRequest():
            return _render_soldr_build(request)
        case SoldrWheelRequest():
            argv = ["wheel"]
            _append_bool_flags(argv, (_BoolFlag(request.release, "--release"),))
            argv.extend(["--target", request.target])
            _append_bool_flags(
                argv,
                (
                    _BoolFlag(request.locked, "--locked"),
                    _BoolFlag(request.strip, "--strip"),
                ),
            )
            argv.extend(
                ["--target-dir", str(request.target_dir), "--out", str(request.out_dir)]
            )
            return _RenderedSoldrOp("wheel", tuple(argv), request.deadline_secs)
        case SoldrArchiveExtractRequest():
            return _RenderedSoldrOp(
                "archive-extract",
                (
                    "archive",
                    "--input",
                    str(request.input_archive),
                    "--extract-dir",
                    str(request.extract_dir),
                ),
                request.deadline_secs,
            )
        case SoldrArchivePackRequest():
            argv = [
                "archive",
                "--stage-dir",
                str(request.stage_dir),
                "--output",
                str(request.output_archive),
            ]
            _append_opt_values(
                argv,
                (
                    _OptValue(
                        str(request.zstd_level)
                        if request.zstd_level is not None
                        else None,
                        "--zstd-level",
                    ),
                ),
            )
            return _RenderedSoldrOp("archive-pack", tuple(argv), request.deadline_secs)
        case (
            SoldrEnvJsonRequest()
            | SoldrShimsJsonRequest()
            | SoldrLogsPathsJsonRequest()
            | SoldrGcMaintainJsonRequest()
            | SoldrSessionEndJsonRequest()
        ):
            return _render_soldr_queries(request)
        case _:
            assert_never(request)


def _render_rustup_install(
    request: SoldrRustupToolchainInstallRequest,
) -> _RenderedSoldrOp:
    argv: list[str] = [
        "rustup",
        "toolchain",
        "install",
        request.channel,
        "--profile",
        request.profile,
    ]
    for target in request.targets:
        argv.extend(["--target", target])
    for comp in request.components:
        argv.extend(["--component", comp])
    return _RenderedSoldrOp(
        "rustup-toolchain-install", tuple(argv), request.deadline_secs
    )


def _render_soldr_toolchain(
    request: (
        SoldrToolchainDoctorJsonRequest
        | SoldrToolchainLinkRequest
        | SoldrRustupWhichRequest
        | SoldrRustupToolchainUninstallRequest
        | SoldrRustupToolchainInstallRequest
        | SoldrRustupComponentAddRequest
        | SoldrRustupTargetAddRequest
        | SoldrRustcVerboseVersionRequest
    ),
) -> _RenderedSoldrOp:
    match request:
        case SoldrToolchainDoctorJsonRequest(deadline_secs=deadline):
            return _RenderedSoldrOp(
                "toolchain-doctor-json", ("toolchain", "doctor", "--json"), deadline
            )
        case SoldrToolchainLinkRequest(
            shim_dir=shim_dir, force=force, deadline_secs=deadline
        ):
            argv: list[str] = ["toolchain", "link", "--shim-dir", str(shim_dir)]
            _append_bool_flags(argv, (_BoolFlag(force, "--force"),))
            return _RenderedSoldrOp("toolchain-link", tuple(argv), deadline)
        case SoldrRustupWhichRequest(tool=tool, deadline_secs=deadline):
            return _RenderedSoldrOp("rustup-which", ("rustup", "which", tool), deadline)
        case SoldrRustupToolchainUninstallRequest(
            channel=channel, deadline_secs=deadline
        ):
            return _RenderedSoldrOp(
                "rustup-toolchain-uninstall",
                ("rustup", "toolchain", "uninstall", channel),
                deadline,
            )
        case SoldrRustupToolchainInstallRequest():
            return _render_rustup_install(request)
        case SoldrRustupComponentAddRequest(
            channel=channel, component=component, deadline_secs=deadline
        ):
            return _RenderedSoldrOp(
                "rustup-component-add",
                ("rustup", "component", "add", "--toolchain", channel, component),
                deadline,
            )
        case SoldrRustupTargetAddRequest(
            channel=channel, target=target, deadline_secs=deadline
        ):
            return _RenderedSoldrOp(
                "rustup-target-add",
                ("rustup", "target", "add", target, "--toolchain", channel),
                deadline,
            )
        case SoldrRustcVerboseVersionRequest(
            uppercase_v=uppercase_v, deadline_secs=deadline
        ):
            flag = "-Vv" if uppercase_v else "-vV"
            return _RenderedSoldrOp("rustc-verbose-version", ("rustc", flag), deadline)
        case _:
            assert_never(request)


def _render_soldr_service(
    request: (
        SoldrCacheActionRequest
        | SoldrDaemonActionRequest
        | SoldrBrokerActionRequest
        | SoldrTestCapacityRunnerRequest
    ),
) -> _RenderedSoldrOp:
    match request:
        case SoldrCacheActionRequest():
            verb = _cache_action_wire(request.action)
            argv: list[str] = ["cache", verb]
            _append_opt_values(
                argv,
                (
                    _OptValue(
                        str(request.shutdown_timeout_seconds)
                        if request.shutdown_timeout_seconds is not None
                        else None,
                        "--shutdown-timeout-seconds",
                    ),
                ),
            )
            _append_bool_flags(argv, (_BoolFlag(request.json_output, "--json"),))
            return _RenderedSoldrOp(f"cache-{verb}", tuple(argv), request.deadline_secs)
        case SoldrDaemonActionRequest():
            verb = _daemon_action_wire(request.action)
            argv = ["daemon", verb]
            _append_bool_flags(argv, (_BoolFlag(request.json_output, "--json"),))
            return _RenderedSoldrOp(
                f"daemon-{verb}", tuple(argv), request.deadline_secs
            )
        case SoldrBrokerActionRequest(action=action, deadline_secs=deadline):
            verb = _broker_action_wire(action)
            return _RenderedSoldrOp(f"broker-{verb}", ("broker", verb), deadline)
        case SoldrTestCapacityRunnerRequest():
            return _RenderedSoldrOp(
                "test-capacity-runner",
                ("test-capacity-runner", str(request.program), *request.args),
                request.deadline_secs,
            )
        case _:
            assert_never(request)


def _render_soldr_runtime(
    request: (
        SoldrCacheActionRequest
        | SoldrDaemonActionRequest
        | SoldrBrokerActionRequest
        | SoldrTestCapacityRunnerRequest
        | SoldrDylintPrepareRequest
        | SoldrDylintRunRequest
        | SoldrLintAttestPlanRequest
        | SoldrLintCrossRequest
        | SoldrLintFmtRequest
        | SoldrCargoRequest
        | SoldrRustupRunCargoRequest
    ),
) -> _RenderedSoldrOp:
    match request:
        case (
            SoldrCacheActionRequest()
            | SoldrDaemonActionRequest()
            | SoldrBrokerActionRequest()
            | SoldrTestCapacityRunnerRequest()
        ):
            return _render_soldr_service(request)
        case SoldrDylintPrepareRequest(deadline_secs=deadline):
            return _RenderedSoldrOp("dylint-prepare", ("dylint", "prepare"), deadline)
        case SoldrDylintRunRequest():
            return _RenderedSoldrOp(
                "dylint-run",
                (  # ci-lint: allow GEN-039 published driver smoke test exercises one packaged lint on its isolated fixture
                    "dylint",
                    "--manifest-path",
                    str(request.manifest_path),
                    "--path",
                    str(request.path),
                    "--pattern",
                    request.pattern,
                ),
                request.deadline_secs,
            )
        case SoldrLintFmtRequest():
            return _RenderedSoldrOp(
                "lint-fmt",
                ("lint", "rust", "--check", "--host-only", "--only", "fmt"),
                request.deadline_secs,
            )
        case SoldrLintCrossRequest(target=target, selectors=selectors):
            return _RenderedSoldrOp(
                "lint-cross",
                (
                    "lint",
                    "rust",
                    "--check",
                    "--cross-dylint",
                    "--only",
                    f"dylint --target {target}",
                    "--workspace",
                    *selectors,
                    "--target",
                    target,
                ),
                request.deadline_secs,
            )
        case SoldrLintAttestPlanRequest():
            return _render_soldr_lint_attest_plan(request)
        case SoldrCargoRequest(subcommand=sub, deadline_secs=deadline):
            rendered_sub = _render_cargo_subcommand(sub)
            return _RenderedSoldrOp(
                rendered_sub.operation, ("cargo", *rendered_sub.argv), deadline
            )
        case SoldrRustupRunCargoRequest(
            toolchain=toolchain, subcommand=sub, deadline_secs=deadline
        ):
            rendered_sub = _render_cargo_subcommand(sub)
            return _RenderedSoldrOp(
                f"rustup-run-{rendered_sub.operation}",
                ("rustup", "run", toolchain, "cargo", *rendered_sub.argv),
                deadline,
            )
        case _:
            assert_never(request)


def _render_soldr_request(request: SoldrCliRequest) -> _RenderedSoldrOp:
    match request:
        case (
            SoldrVersionRequest()
            | SoldrVersionJsonRequest()
            | SoldrZccacheVersionRequest()
            | SoldrPrepareRequest()
            | SoldrBuildRequest()
            | SoldrWheelRequest()
            | SoldrArchiveExtractRequest()
            | SoldrArchivePackRequest()
            | SoldrEnvJsonRequest()
            | SoldrShimsJsonRequest()
            | SoldrLogsPathsJsonRequest()
            | SoldrGcMaintainJsonRequest()
            | SoldrSessionEndJsonRequest()
        ):
            return _render_soldr_lifecycle(request)
        case (
            SoldrToolchainDoctorJsonRequest()
            | SoldrToolchainLinkRequest()
            | SoldrRustupWhichRequest()
            | SoldrRustupToolchainUninstallRequest()
            | SoldrRustupToolchainInstallRequest()
            | SoldrRustupComponentAddRequest()
            | SoldrRustupTargetAddRequest()
            | SoldrRustcVerboseVersionRequest()
        ):
            return _render_soldr_toolchain(request)
        case (
            SoldrCacheActionRequest()
            | SoldrDaemonActionRequest()
            | SoldrBrokerActionRequest()
            | SoldrTestCapacityRunnerRequest()
            | SoldrDylintPrepareRequest()
            | SoldrDylintRunRequest()
            | SoldrLintAttestPlanRequest()
            | SoldrLintCrossRequest()
            | SoldrLintFmtRequest()
            | SoldrCargoRequest()
            | SoldrRustupRunCargoRequest()
        ):
            return _render_soldr_runtime(request)
        case _:
            assert_never(request)


class AsyncSoldrManifest:
    """Pure renderer translating typed ``soldr`` requests into ``AsyncInvocationPlan``."""

    def __init__(self, options: AsyncSoldrOptions | None = None) -> None:
        self._options = options or AsyncSoldrOptions()

    @property
    def options(self) -> AsyncSoldrOptions:
        return self._options

    def render(
        self,
        request: SoldrCliRequest,
        *,
        cwd: Path | None = None,
        base_env: EnvMap | None = None,
        stdio_mode: StdioMode = StdioMode.CAPTURE,
        stdout_path: Path | None = None,
        stderr_path: Path | None = None,
    ) -> AsyncInvocationPlan:
        """Purely render ``request`` with zero filesystem or subprocess I/O."""
        rendered = _render_soldr_request(request)
        deadline = validate_soldr_deadline(rendered.deadline_secs)
        effective_cwd = cwd if cwd is not None else self._options.cwd
        return AsyncInvocationPlan(
            tool=AsyncToolId.SOLDR,
            operation=rendered.operation,
            argv=(self._options.program, *rendered.tail),
            cwd=effective_cwd,
            policy=AsyncCommandPolicy(
                deadline_secs=deadline,
                output_limits=self._options.output_limits,
                cancellation=self._options.cancellation,
                base_env=base_env,
            ),
            stdio_mode=stdio_mode,
            stdout_path=stdout_path,
            stderr_path=stderr_path,
        )
