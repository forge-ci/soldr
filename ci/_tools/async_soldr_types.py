"""Typed request and option value objects for `AsyncSoldrManifest` (soldr#5727).

Pure data definitions with eager validation: rejects empty strings, control
characters, whitespace where forbidden, and flag injection (leading ``-``).
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

from collections.abc import Sequence
from dataclasses import dataclass, field
from enum import Enum
from pathlib import Path

from ._async_transport import CancellationToken, OutputLimits


def validate_soldr_token(
    value: str,
    label: str,
    *,
    allow_whitespace: bool = False,
) -> str:
    """Validate a single non-flag argument token for ``AsyncSoldrManifest``."""
    if not value or not value.strip():
        raise ValueError(f"{label} must not be empty")
    if "\x00" in value or "\n" in value or "\r" in value:
        raise ValueError(f"{label} contains forbidden control characters")
    if not allow_whitespace and any(ch.isspace() for ch in value):
        raise ValueError(f"{label} must not contain whitespace: {value!r}")
    if value.startswith("-"):
        raise ValueError(f"{label} must not start with '-' (flag injection): {value!r}")
    return value


def validate_soldr_path(path: Path, label: str) -> str:
    """Validate a filesystem path argument without resolving or touching disk."""
    return validate_soldr_token(str(path), label, allow_whitespace=True)


def validate_soldr_deadline(deadline_secs: float) -> float:
    """Validate a positive command deadline in seconds."""
    if deadline_secs <= 0:
        raise ValueError(f"deadline_secs must be positive, got {deadline_secs}")
    return deadline_secs


class SoldrCacheAction(Enum):
    """Supported ``soldr cache <action>`` subcommands."""

    FLUSH = "flush"
    SHUTDOWN = "shutdown"
    REPORT = "report"


class SoldrDaemonAction(Enum):
    """Supported ``soldr daemon <action>`` subcommands."""

    START = "start"
    STOP = "stop"
    STATUS = "status"


class SoldrBrokerAction(Enum):
    """Supported ``soldr broker <action>`` subcommands."""

    STOP = "stop"
    REMOVE = "remove"


class SoldrBuildFlag(Enum):
    """Allowlisted typed boolean Cargo/Soldr build flags."""

    LOCKED = "--locked"
    OFFLINE = "--offline"
    RELEASE = "--release"
    VERBOSE = "--verbose"
    VERBOSE_SHORT = "-v"
    QUIET = "--quiet"
    QUIET_SHORT = "-q"
    NO_DEFAULT_FEATURES = "--no-default-features"
    ALL_FEATURES = "--all-features"
    ALL_TARGETS = "--all-targets"
    WORKSPACE = "--workspace"
    LIB = "--lib"
    BINS = "--bins"
    NO_RUN = "--no-run"
    TIMINGS = "--timings"


class SoldrBuildValueOption(Enum):
    """Allowlisted typed key-value Cargo/Soldr build options."""

    PACKAGE = "--package"
    BIN = "--bin"
    FEATURES = "--features"
    PROFILE = "--profile"
    TARGET = "--target"
    TARGET_DIR = "--target-dir"
    MANIFEST_PATH = "--manifest-path"
    MESSAGE_FORMAT = "--message-format"
    JOBS = "--jobs"
    CONFIG = "--config"
    COLOR = "--color"


# pyrighter: edge
def build_flag_wire(flag: SoldrBuildFlag) -> str:
    """Serialize one ``SoldrBuildFlag`` enum member to its CLI wire token."""
    return flag.value


# pyrighter: edge
def build_option_wire(option: SoldrBuildValueOption) -> str:
    """Serialize one ``SoldrBuildValueOption`` enum member to its CLI wire token."""
    return option.value


@dataclass(frozen=True)
class SoldrBuildOption:
    """One validated typed passthrough option for ``soldr build`` / ``soldr cargo``."""

    flag: SoldrBuildFlag | None = None
    option: SoldrBuildValueOption | None = None
    value: str | None = None

    def __post_init__(self) -> None:
        if (self.flag is None) == (self.option is None):
            raise ValueError("specify exactly one of flag or option")
        if self.option is not None:
            opt_wire = build_option_wire(self.option)
            if self.value is None:
                raise ValueError(f"option {opt_wire} requires a value")
            allow_ws = self.option in (
                SoldrBuildValueOption.TARGET_DIR,
                SoldrBuildValueOption.MANIFEST_PATH,
                SoldrBuildValueOption.CONFIG,
                SoldrBuildValueOption.FEATURES,
            )
            validate_soldr_token(self.value, opt_wire, allow_whitespace=allow_ws)


# pyrighter: edge
def _parse_build_flag(token: str) -> SoldrBuildFlag | None:
    for member in SoldrBuildFlag:
        if member.value == token:
            return member
    return None


# pyrighter: edge
def _parse_build_option(token: str) -> SoldrBuildValueOption | None:
    if token == "-p":
        return SoldrBuildValueOption.PACKAGE
    if token == "-j":
        return SoldrBuildValueOption.JOBS
    for member in SoldrBuildValueOption:
        if member.value == token:
            return member
    return None


def parse_soldr_build_options(raw_args: Sequence[str]) -> tuple[SoldrBuildOption, ...]:
    """Parse allowlisted Cargo/Soldr build flags into typed ``SoldrBuildOption`` records."""
    parsed: list[SoldrBuildOption] = []
    idx = 0
    while idx < len(raw_args):
        token = raw_args[idx]
        flag = _parse_build_flag(token)
        if flag is not None:
            parsed.append(SoldrBuildOption(flag=flag))
            idx += 1
            continue
        opt = _parse_build_option(token)
        if opt is not None:
            if idx + 1 >= len(raw_args):
                raise ValueError(f"missing value for {token}")
            parsed.append(SoldrBuildOption(option=opt, value=raw_args[idx + 1]))
            idx += 2
            continue
        if "=" in token and token.startswith("--"):
            key, _, val = token.partition("=")
            opt_eq = _parse_build_option(key)
            if opt_eq is None:
                raise ValueError(f"unsupported soldr build option: {token!r}")
            parsed.append(SoldrBuildOption(option=opt_eq, value=val))
            idx += 1
            continue
        raise ValueError(f"unsupported soldr build argument: {token!r}")
    return tuple(parsed)


@dataclass(frozen=True)
class AsyncSoldrOptions:
    """Immutable options for ``AsyncSoldrClient`` / ``AsyncSoldrManifest``."""

    program: str = "soldr"
    cwd: Path | None = None
    output_limits: OutputLimits = field(default_factory=OutputLimits)
    cancellation: CancellationToken | None = None

    def __post_init__(self) -> None:
        validate_soldr_token(self.program, "soldr program", allow_whitespace=True)


@dataclass(frozen=True)
class SoldrVersionRequest:
    """Query ``soldr --version``."""

    deadline_secs: float = 30.0


@dataclass(frozen=True)
class SoldrVersionJsonRequest:
    """Query ``soldr version --json``."""

    deadline_secs: float = 30.0


@dataclass(frozen=True)
class SoldrZccacheVersionRequest:
    """Query ``soldr zccache --version``."""

    deadline_secs: float = 30.0


@dataclass(frozen=True)
class SoldrPrepareRequest:
    """Run ``soldr prepare --target <t> [--github-env <p>] [--save <p>] [--restore <p>]``."""

    target: str
    github_env: Path | None = None
    save: Path | None = None
    restore: Path | None = None
    deadline_secs: float = 1800.0

    def __post_init__(self) -> None:
        validate_soldr_token(self.target, "target")
        if self.github_env is not None:
            validate_soldr_path(self.github_env, "github_env")
        if self.save is not None:
            validate_soldr_path(self.save, "save")
        if self.restore is not None:
            validate_soldr_path(self.restore, "restore")


@dataclass(frozen=True)
class SoldrBuildRequest:
    """Run ``soldr build ...``."""

    release: bool = False
    locked: bool = False
    profile: str | None = None
    target: str | None = None
    packages: tuple[str, ...] = ()
    bin_name: str | None = None
    features: tuple[str, ...] = ()
    manifest_path: Path | None = None
    target_dir: Path | None = None
    extra_options: tuple[SoldrBuildOption, ...] = ()
    deadline_secs: float = 3600.0

    def __post_init__(self) -> None:
        if self.profile is not None:
            validate_soldr_token(self.profile, "profile")
        if self.target is not None:
            validate_soldr_token(self.target, "target")
        for pkg in self.packages:
            validate_soldr_token(pkg, "package")
        if self.bin_name is not None:
            validate_soldr_token(self.bin_name, "bin_name")
        for feat in self.features:
            validate_soldr_token(feat, "feature")
        if self.manifest_path is not None:
            validate_soldr_path(self.manifest_path, "manifest_path")
        if self.target_dir is not None:
            validate_soldr_path(self.target_dir, "target_dir")


@dataclass(frozen=True)
class SoldrWheelRequest:
    """Run ``soldr wheel --release --target <t> ...``."""

    target: str
    release: bool = True
    locked: bool = True
    strip: bool = True
    target_dir: Path = Path("target")
    out_dir: Path = Path("dist")
    deadline_secs: float = 3600.0

    def __post_init__(self) -> None:
        validate_soldr_token(self.target, "target")
        validate_soldr_path(self.target_dir, "target_dir")
        validate_soldr_path(self.out_dir, "out_dir")


@dataclass(frozen=True)
class SoldrArchiveExtractRequest:
    """Extract an archive via ``soldr archive --input <p> --extract-dir <d>``."""

    input_archive: Path
    extract_dir: Path
    deadline_secs: float = 600.0

    def __post_init__(self) -> None:
        validate_soldr_path(self.input_archive, "input_archive")
        validate_soldr_path(self.extract_dir, "extract_dir")


@dataclass(frozen=True)
class SoldrArchivePackRequest:
    """Pack a stage directory via ``soldr archive --stage-dir <d> --output <p>``."""

    stage_dir: Path
    output_archive: Path
    zstd_level: int | None = None
    deadline_secs: float = 600.0

    def __post_init__(self) -> None:
        validate_soldr_path(self.stage_dir, "stage_dir")
        validate_soldr_path(self.output_archive, "output_archive")
        if self.zstd_level is not None and not (1 <= self.zstd_level <= 22):
            raise ValueError(f"zstd_level must be in 1..22, got {self.zstd_level}")


@dataclass(frozen=True)
class SoldrEnvJsonRequest:
    """Query ``soldr env --target <t> --json``."""

    target: str
    deadline_secs: float = 60.0

    def __post_init__(self) -> None:
        validate_soldr_token(self.target, "target")


@dataclass(frozen=True)
class SoldrShimsJsonRequest:
    """Query ``soldr shims --json``."""

    deadline_secs: float = 60.0


@dataclass(frozen=True)
class SoldrLogsPathsJsonRequest:
    """Query ``soldr logs paths --json``."""

    deadline_secs: float = 60.0


@dataclass(frozen=True)
class SoldrGcMaintainJsonRequest:
    """Run ``soldr gc maintain --root <p> --json``."""

    root: Path
    deadline_secs: float = 600.0

    def __post_init__(self) -> None:
        validate_soldr_path(self.root, "root")


@dataclass(frozen=True)
class SoldrSessionEndJsonRequest:
    """Run ``soldr session-end [--id <id>] --json``."""

    session_id: str | None = None
    deadline_secs: float = 60.0

    def __post_init__(self) -> None:
        if self.session_id is not None:
            validate_soldr_token(self.session_id, "session_id")


@dataclass(frozen=True)
class SoldrCacheActionRequest:
    """Run ``soldr cache {flush,shutdown,report} ...``."""

    action: SoldrCacheAction
    shutdown_timeout_seconds: int | None = None
    json_output: bool = False
    deadline_secs: float = 120.0

    def __post_init__(self) -> None:
        if (
            self.shutdown_timeout_seconds is not None
            and self.shutdown_timeout_seconds <= 0
        ):
            raise ValueError(
                "shutdown_timeout_seconds must be positive, "
                f"got {self.shutdown_timeout_seconds}"
            )


@dataclass(frozen=True)
class SoldrDaemonActionRequest:
    """Run ``soldr daemon {start,stop,status} [--json]``."""

    action: SoldrDaemonAction
    json_output: bool = False
    deadline_secs: float = 60.0


@dataclass(frozen=True)
class SoldrTestCapacityRunnerRequest:
    """Run ``soldr test-capacity-runner PROGRAM ARGS``, the cargo test runner.

    The cheapest command that asks the daemon for admission: it needs no
    toolchain and no network.
    """

    program: Path
    args: tuple[str, ...] = ()
    deadline_secs: float = 300.0


@dataclass(frozen=True)
class SoldrBrokerActionRequest:
    """Run ``soldr broker {stop,remove}``."""

    action: SoldrBrokerAction
    deadline_secs: float = 60.0


@dataclass(frozen=True)
class SoldrToolchainDoctorJsonRequest:
    """Run ``soldr toolchain doctor --json``."""

    deadline_secs: float = 120.0


@dataclass(frozen=True)
class SoldrToolchainLinkRequest:
    """Run ``soldr toolchain link --shim-dir <d> [--force]``."""

    shim_dir: Path
    force: bool = True
    deadline_secs: float = 120.0

    def __post_init__(self) -> None:
        validate_soldr_path(self.shim_dir, "shim_dir")


@dataclass(frozen=True)
class SoldrRustupWhichRequest:
    """Run ``soldr rustup which <tool>``."""

    tool: str
    deadline_secs: float = 60.0

    def __post_init__(self) -> None:
        validate_soldr_token(self.tool, "tool")


@dataclass(frozen=True)
class SoldrRustupToolchainUninstallRequest:
    """Run ``soldr rustup toolchain uninstall <channel>``."""

    channel: str
    deadline_secs: float = 300.0

    def __post_init__(self) -> None:
        validate_soldr_token(self.channel, "channel")


@dataclass(frozen=True)
class SoldrRustupToolchainInstallRequest:
    """Run ``soldr rustup toolchain install <channel> ...``."""

    channel: str
    profile: str
    targets: tuple[str, ...] = ()
    components: tuple[str, ...] = ()
    deadline_secs: float = 900.0

    def __post_init__(self) -> None:
        validate_soldr_token(self.channel, "channel")
        validate_soldr_token(self.profile, "profile")
        for target in self.targets:
            validate_soldr_token(target, "target")
        for comp in self.components:
            validate_soldr_token(comp, "component")


@dataclass(frozen=True)
class SoldrRustupComponentAddRequest:
    """Run ``soldr rustup component add --toolchain <ch> <component>``."""

    channel: str
    component: str
    deadline_secs: float = 300.0

    def __post_init__(self) -> None:
        validate_soldr_token(self.channel, "channel")
        validate_soldr_token(self.component, "component")


@dataclass(frozen=True)
class SoldrRustupTargetAddRequest:
    """Run ``soldr rustup target add <target> --toolchain <ch>``."""

    channel: str
    target: str
    deadline_secs: float = 300.0

    def __post_init__(self) -> None:
        validate_soldr_token(self.channel, "channel")
        validate_soldr_token(self.target, "target")


@dataclass(frozen=True)
class SoldrRustcVerboseVersionRequest:
    """Run ``soldr rustc -vV`` (or ``-Vv``)."""

    uppercase_v: bool = False
    deadline_secs: float = 60.0


@dataclass(frozen=True)
class SoldrDylintPrepareRequest:
    """Run ``soldr dylint prepare``."""

    deadline_secs: float = 900.0


@dataclass(frozen=True)
class SoldrDylintRunRequest:
    """Run ``soldr dylint --manifest-path <m> --path <p> --pattern <pat>``."""

    manifest_path: Path
    path: Path
    pattern: str
    deadline_secs: float = 1500.0

    def __post_init__(self) -> None:
        validate_soldr_path(self.manifest_path, "manifest_path")
        validate_soldr_path(self.path, "path")
        validate_soldr_token(self.pattern, "pattern")


@dataclass(frozen=True)
class SoldrLintFmtRequest:
    deadline_secs: float = 600.0


@dataclass(frozen=True)
class SoldrLintCrossRequest:
    target: str
    selectors: tuple[str, ...]
    deadline_secs: float = 3600.0

    def __post_init__(self) -> None:
        validate_soldr_token(self.target, "target")
        if set(self.selectors) - {
            "--all-targets",
            "--lib",
            "--bins",
            "--tests",
            "--examples",
            "--benches",
        }:
            raise ValueError("invalid Dylint selector")


@dataclass(frozen=True)
class SoldrLintAttestPlanRequest:
    """Run ``soldr lint attest-plan ...`` (execution or ``--explain-plan --format json``)."""

    report_out: Path | None = None
    with_guards: bool = False
    base_ref: str | None = None
    python_changed: bool = True
    with_python_tests: bool = False
    remote_only: bool = False
    explain_plan: bool = False
    json_format: bool = False
    deadline_secs: float = 3600.0

    def __post_init__(self) -> None:
        if self.report_out is not None:
            validate_soldr_path(self.report_out, "report_out")
        if self.base_ref is not None:
            validate_soldr_token(self.base_ref, "base_ref")


@dataclass(frozen=True)
class SoldrCargoBuild:
    """Typed ``cargo build`` subcommand under ``soldr``."""

    packages: tuple[str, ...] = ()
    bins: tuple[str, ...] = ()
    features: tuple[str, ...] = ()
    profile: str | None = None
    release: bool = False
    locked: bool = False
    target: str | None = None
    target_dir: Path | None = None
    manifest_path: Path | None = None
    verbose: bool = False
    message_format: str | None = None
    timings: bool = False
    unstable_section_timings: bool = False
    extra_options: tuple[SoldrBuildOption, ...] = ()

    def __post_init__(self) -> None:
        for pkg in self.packages:
            validate_soldr_token(pkg, "package")
        for b in self.bins:
            validate_soldr_token(b, "bin")
        for f in self.features:
            validate_soldr_token(f, "feature")
        if self.profile is not None:
            validate_soldr_token(self.profile, "profile")
        if self.target is not None:
            validate_soldr_token(self.target, "target")
        if self.target_dir is not None:
            validate_soldr_path(self.target_dir, "target_dir")
        if self.manifest_path is not None:
            validate_soldr_path(self.manifest_path, "manifest_path")
        if self.message_format is not None:
            validate_soldr_token(self.message_format, "message_format")


@dataclass(frozen=True)
class SoldrCargoCheck:
    """Typed ``cargo check`` subcommand under ``soldr``."""

    packages: tuple[str, ...] = ()
    manifest_path: Path | None = None
    target: str | None = None
    locked: bool = False
    message_format: str | None = None
    timings: bool = False
    unstable_section_timings: bool = False
    extra_options: tuple[SoldrBuildOption, ...] = ()

    def __post_init__(self) -> None:
        for pkg in self.packages:
            validate_soldr_token(pkg, "package")
        if self.manifest_path is not None:
            validate_soldr_path(self.manifest_path, "manifest_path")
        if self.target is not None:
            validate_soldr_token(self.target, "target")
        if self.message_format is not None:
            validate_soldr_token(self.message_format, "message_format")


@dataclass(frozen=True)
class SoldrCargoClean:
    """Typed ``cargo clean`` subcommand under ``soldr``."""

    packages: tuple[str, ...] = ()
    target: str | None = None
    release: bool = False
    profile: str | None = None

    def __post_init__(self) -> None:
        for pkg in self.packages:
            validate_soldr_token(pkg, "package")
        if self.target is not None:
            validate_soldr_token(self.target, "target")
        if self.profile is not None:
            validate_soldr_token(self.profile, "profile")


@dataclass(frozen=True)
class SoldrCargoClippy:
    """Typed ``cargo clippy`` subcommand under ``soldr``."""

    packages: tuple[str, ...] = ()
    workspace: bool = False
    all_targets: bool = False
    lib: bool = False
    bins: bool = False
    targets: tuple[str, ...] = ()
    deny_warnings: bool = False

    def __post_init__(self) -> None:
        for pkg in self.packages:
            validate_soldr_token(pkg, "package")
        for t in self.targets:
            validate_soldr_token(t, "target")


@dataclass(frozen=True)
class SoldrCargoDylint:
    """Typed ``cargo dylint`` subcommand under ``soldr``."""

    all_libs: bool = False
    path: Path | None = None
    manifest_path: Path | None = None
    workspace: bool = False
    packages: tuple[str, ...] = ()
    lib: bool = False
    bins: bool = False
    tests: bool = False
    examples: bool = False
    benches: bool = False
    all_targets: bool = False
    targets: tuple[str, ...] = ()

    def __post_init__(self) -> None:
        if self.path is not None:
            validate_soldr_path(self.path, "path")
        if self.manifest_path is not None:
            validate_soldr_path(self.manifest_path, "manifest_path")
        for pkg in self.packages:
            validate_soldr_token(pkg, "package")
        for t in self.targets:
            validate_soldr_token(t, "target")


@dataclass(frozen=True)
class SoldrCargoFmt:
    """Typed ``cargo fmt`` subcommand under ``soldr``."""

    all_crates: bool = True
    check: bool = True


@dataclass(frozen=True)
class SoldrCargoAudit:
    """Typed ``cargo audit`` subcommand under ``soldr``."""


@dataclass(frozen=True)
class SoldrCargoTest:
    """Typed ``cargo test`` subcommand under ``soldr``."""

    packages: tuple[str, ...] = ()
    no_run: bool = False
    lib: bool = False
    bins: bool = False
    target: str | None = None
    message_format: str | None = None
    locked: bool = False
    timings: bool = False
    unstable_section_timings: bool = False
    extra_options: tuple[SoldrBuildOption, ...] = ()

    def __post_init__(self) -> None:
        for pkg in self.packages:
            validate_soldr_token(pkg, "package")
        if self.target is not None:
            validate_soldr_token(self.target, "target")
        if self.message_format is not None:
            validate_soldr_token(self.message_format, "message_format")


@dataclass(frozen=True)
class SoldrSdistMetadata:
    """Verify the extracted workspace offline without fetching dependencies."""

    manifest_path: Path


@dataclass(frozen=True)
class SoldrCargoTree:
    """Typed ``cargo tree`` subcommand under ``soldr``."""

    package: str
    edges: str | None = None
    invert: str | None = None

    def __post_init__(self) -> None:
        validate_soldr_token(self.package, "package")
        if self.edges is not None:
            validate_soldr_token(self.edges, "edges")
        if self.invert is not None:
            validate_soldr_token(self.invert, "invert")


@dataclass(frozen=True)
class SoldrCargoNextestArchive:
    """Typed ``cargo nextest archive`` subcommand under ``soldr``."""

    cargo_profile: str
    target: str
    archive_file: Path
    workspace: bool = True
    archive_format: str = "tar-zst"

    def __post_init__(self) -> None:
        validate_soldr_token(self.cargo_profile, "cargo_profile")
        validate_soldr_token(self.target, "target")
        validate_soldr_path(self.archive_file, "archive_file")
        validate_soldr_token(self.archive_format, "archive_format")


@dataclass(frozen=True)
class SoldrCargoNextestRun:
    """Typed ``cargo nextest run`` subcommand under ``soldr``."""

    no_fail_fast: bool = False
    workspace: bool = True
    packages: tuple[str, ...] = ()
    lib: bool = True
    tests: bool = True
    test_threads: int | None = None

    def __post_init__(self) -> None:
        for pkg in self.packages:
            validate_soldr_token(pkg, "package")
        if self.test_threads is not None and self.test_threads <= 0:
            raise ValueError(f"test_threads must be positive, got {self.test_threads}")


SoldrCargoSubcommand = (
    SoldrCargoBuild
    | SoldrCargoCheck
    | SoldrCargoClean
    | SoldrCargoClippy
    | SoldrCargoDylint
    | SoldrCargoFmt
    | SoldrCargoAudit
    | SoldrCargoTest
    | SoldrCargoTree
    | SoldrSdistMetadata
    | SoldrCargoNextestArchive
    | SoldrCargoNextestRun
)


@dataclass(frozen=True)
class SoldrCargoRequest:
    """Run ``soldr cargo <subcommand> ...``."""

    subcommand: SoldrCargoSubcommand
    deadline_secs: float = 3600.0


@dataclass(frozen=True)
class SoldrRustupRunCargoRequest:
    """Run ``soldr rustup run <toolchain> cargo <subcommand> ...``."""

    toolchain: str
    subcommand: SoldrCargoSubcommand
    deadline_secs: float = 3600.0

    def __post_init__(self) -> None:
        validate_soldr_token(self.toolchain, "toolchain")


SoldrCliRequest = (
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
    | SoldrCacheActionRequest
    | SoldrDaemonActionRequest
    | SoldrBrokerActionRequest
    | SoldrTestCapacityRunnerRequest
    | SoldrToolchainDoctorJsonRequest
    | SoldrToolchainLinkRequest
    | SoldrRustupWhichRequest
    | SoldrRustupToolchainUninstallRequest
    | SoldrRustupToolchainInstallRequest
    | SoldrRustupComponentAddRequest
    | SoldrRustupTargetAddRequest
    | SoldrRustcVerboseVersionRequest
    | SoldrDylintPrepareRequest
    | SoldrDylintRunRequest
    | SoldrLintAttestPlanRequest
    | SoldrLintCrossRequest
    | SoldrLintFmtRequest
    | SoldrCargoRequest
    | SoldrRustupRunCargoRequest
)
