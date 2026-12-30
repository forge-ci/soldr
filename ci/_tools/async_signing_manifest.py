"""Pure typed invocation manifest for Azure Artifact Signing (`az` + `jsign`, soldr#5727).

Only this module spells ``az`` and ``java -jar <jsign.jar>`` executable names,
fixed flags, and output formats. Rendering performs zero filesystem or
subprocess I/O and rejects empty, control-character, or flag-injecting values.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

from dataclasses import dataclass, field
from enum import Enum
from pathlib import Path
from typing import assert_never

from soldr._env import EnvMap

from ._async_transport import (
    AsyncCommandPolicy,
    AsyncInvocationPlan,
    AsyncToolId,
    CancellationToken,
    OutputLimits,
    StdioMode,
)

DEFAULT_CODESIGNING_RESOURCE = "https://codesigning.azure.net"
DEFAULT_TIMESTAMP_URL = "http://timestamp.acs.microsoft.com"
DEFAULT_TOKEN_ENV_VAR = "AZURE_SIGNING_TOKEN"


def _validate_token(
    value: str,
    label: str,
    *,
    allow_whitespace: bool = False,
    allow_leading_dash: bool = False,
) -> str:
    if not value or not value.strip():
        raise ValueError(f"{label} must not be empty")
    if "\x00" in value or "\n" in value or "\r" in value:
        raise ValueError(f"{label} contains forbidden control characters")
    if not allow_whitespace and any(ch.isspace() for ch in value):
        raise ValueError(f"{label} must not contain whitespace: {value!r}")
    if not allow_leading_dash and value.startswith("-"):
        raise ValueError(f"{label} must not start with '-' (flag injection): {value!r}")
    return value


def _validate_path(path: Path, label: str) -> str:
    raw = str(path)
    return _validate_token(raw, label, allow_whitespace=True)


def _validate_deadline(deadline_secs: float) -> float:
    if deadline_secs <= 0:
        raise ValueError(f"deadline_secs must be positive, got {deadline_secs}")
    return deadline_secs


class JsignStoreType(Enum):
    """Supported Jsign keystore types."""

    TRUSTEDSIGNING = "TRUSTEDSIGNING"


class SigningAlgorithm(Enum):
    """Supported Jsign digest algorithms."""

    SHA256 = "SHA-256"


class TimestampMode(Enum):
    """Supported Jsign timestamping protocols."""

    RFC3161 = "RFC3161"


# stringly: edge
def _store_type_wire(val: JsignStoreType) -> str:
    return val.value


# stringly: edge
def _alg_wire(val: SigningAlgorithm) -> str:
    return val.value


# stringly: edge
def _tsmode_wire(val: TimestampMode) -> str:
    return val.value


@dataclass(frozen=True)
class SigningResourceUrl:
    """Validated Azure Artifact Signing resource URI."""

    value: str = DEFAULT_CODESIGNING_RESOURCE

    def __post_init__(self) -> None:
        cleaned = _validate_token(self.value, "resource")
        if not cleaned.startswith("https://"):
            raise ValueError(f"signing resource must be an https:// URL: {cleaned!r}")


@dataclass(frozen=True)
class SigningEndpointHost:
    """Validated Azure Artifact Signing endpoint hostname."""

    value: str

    def __post_init__(self) -> None:
        _validate_token(self.value, "endpoint_host")
        if "/" in self.value or "\\" in self.value:
            raise ValueError(
                f"endpoint_host must be a bare hostname, got {self.value!r}"
            )


@dataclass(frozen=True)
class SigningAccount:
    """Validated Azure Artifact Signing account name."""

    value: str

    def __post_init__(self) -> None:
        _validate_token(self.value, "account")
        if "/" in self.value:
            raise ValueError(f"account must not contain '/': {self.value!r}")


@dataclass(frozen=True)
class SigningProfile:
    """Validated Azure Artifact Signing certificate profile name."""

    value: str

    def __post_init__(self) -> None:
        _validate_token(self.value, "profile")
        if "/" in self.value:
            raise ValueError(f"profile must not contain '/': {self.value!r}")


@dataclass(frozen=True)
class SigningTokenEnvVar:
    """Validated environment variable name carrying the bearer token for Jsign."""

    value: str = DEFAULT_TOKEN_ENV_VAR

    def __post_init__(self) -> None:
        _validate_token(self.value, "token_env")
        if not all(ch.isalnum() or ord(ch) == 95 for ch in self.value):
            raise ValueError(
                f"token_env must be an identifier (A-Z/0-9/_), got {self.value!r}"
            )


@dataclass(frozen=True)
class TimestampUrl:
    """Validated RFC 3161 timestamp authority URL."""

    value: str = DEFAULT_TIMESTAMP_URL

    def __post_init__(self) -> None:
        cleaned = _validate_token(self.value, "tsa_url")
        if not cleaned.startswith(("http://", "https://")):
            raise ValueError(f"tsa_url must be http(s)://, got {cleaned!r}")


@dataclass(frozen=True)
class AsyncSigningOptions:
    """Immutable options for ``AsyncSigningClient`` / ``AsyncSigningManifest``."""

    az_program: str = "az"
    java_program: str = "java"
    cwd: Path | None = None
    output_limits: OutputLimits = field(default_factory=OutputLimits)
    cancellation: CancellationToken | None = None

    def __post_init__(self) -> None:
        _validate_token(self.az_program, "az_program", allow_whitespace=True)
        _validate_token(self.java_program, "java_program", allow_whitespace=True)


@dataclass(frozen=True)
class AzAccessTokenRequest:
    """Mint an Azure Artifact Signing bearer token via ``az account get-access-token``."""

    resource: SigningResourceUrl = field(default_factory=SigningResourceUrl)
    deadline_secs: float = 60.0


@dataclass(frozen=True)
class JsignSignRequest:
    """Sign Windows PE binaries via ``java -jar <jsign.jar> --storetype TRUSTEDSIGNING``."""

    jar: Path
    endpoint_host: SigningEndpointHost
    account: SigningAccount
    profile: SigningProfile
    files: tuple[Path, ...]
    token_env: SigningTokenEnvVar = field(default_factory=SigningTokenEnvVar)
    store_type: JsignStoreType = JsignStoreType.TRUSTEDSIGNING
    algorithm: SigningAlgorithm = SigningAlgorithm.SHA256
    tsa_url: TimestampUrl = field(default_factory=TimestampUrl)
    ts_mode: TimestampMode = TimestampMode.RFC3161
    replace: bool = True
    deadline_secs: float = 600.0

    def __post_init__(self) -> None:
        _validate_path(self.jar, "jar")
        if not self.files:
            raise ValueError("jsign requires at least one file to sign")
        for idx, file_path in enumerate(self.files):
            _validate_path(file_path, f"files[{idx}]")


SigningRequest = AzAccessTokenRequest | JsignSignRequest


class AsyncSigningManifest:
    """Pure renderer translating typed Azure Artifact Signing requests."""

    def __init__(self, options: AsyncSigningOptions | None = None) -> None:
        self._options = options or AsyncSigningOptions()

    @property
    def options(self) -> AsyncSigningOptions:
        return self._options

    def render(
        self,
        request: SigningRequest,
        *,
        base_env: EnvMap | None = None,
        stdio_mode: StdioMode = StdioMode.CAPTURE,
        extra_secrets: tuple[str, ...] = (),
    ) -> AsyncInvocationPlan:
        """Purely render ``request`` with zero filesystem or subprocess I/O."""
        match request:
            case AzAccessTokenRequest(resource=resource, deadline_secs=deadline_secs):
                deadline = _validate_deadline(deadline_secs)
                argv = (
                    self._options.az_program,
                    "account",
                    "get-access-token",
                    "--resource",
                    resource.value,
                    "--query",
                    "accessToken",
                    "-o",
                    "tsv",
                )
                return AsyncInvocationPlan(
                    tool=AsyncToolId.AZ,
                    operation="get-access-token",
                    argv=argv,
                    cwd=self._options.cwd,
                    policy=AsyncCommandPolicy(
                        deadline_secs=deadline,
                        output_limits=self._options.output_limits,
                        cancellation=self._options.cancellation,
                        base_env=base_env,
                    ),
                    stdio_mode=StdioMode.CAPTURE,
                    extra_secrets=extra_secrets,
                )
            case JsignSignRequest():
                deadline = _validate_deadline(request.deadline_secs)
                argv_list: list[str] = [
                    self._options.java_program,
                    "-jar",
                    _validate_path(request.jar, "jar"),
                    "--storetype",
                    _store_type_wire(request.store_type),
                    "--keystore",
                    request.endpoint_host.value,
                    "--storepass",
                    f"env:{request.token_env.value}",
                    "--alias",
                    f"{request.account.value}/{request.profile.value}",
                    "--alg",
                    _alg_wire(request.algorithm),
                    "--tsaurl",
                    request.tsa_url.value,
                    "--tsmode",
                    _tsmode_wire(request.ts_mode),
                ]
                if request.replace:
                    argv_list.append("--replace")
                argv_list.extend(_validate_path(path, "file") for path in request.files)
                return AsyncInvocationPlan(
                    tool=AsyncToolId.JSIGN,
                    operation="sign",
                    argv=tuple(argv_list),
                    cwd=self._options.cwd,
                    policy=AsyncCommandPolicy(
                        deadline_secs=deadline,
                        output_limits=self._options.output_limits,
                        cancellation=self._options.cancellation,
                        base_env=base_env,
                    ),
                    stdio_mode=stdio_mode,
                    extra_secrets=extra_secrets,
                )
            case _:
                assert_never(request)
