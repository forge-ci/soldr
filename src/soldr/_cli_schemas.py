"""Typed decoders for Rust <-> Python ``soldr --json`` contracts (#5753, #5748).

Matches ``contracts/soldr-cli-json.v1.json`` and replaces ad-hoc ``dict.get(...)``
scraping with frozen dataclasses and explicit :class:`CliSchemaError` failures.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import json
from dataclasses import dataclass
from enum import Enum
from typing import NewType

CLI_JSON_SCHEMA_VERSION: int = 1
CI_STAGE_REPORT_SCHEMA_VERSION: int = 1


class CliSchemaError(ValueError):
    """Raised when a ``soldr --json`` or ``CiStageReport`` payload violates its schema."""


class JsonObject(dict[str, object]):
    """Typed JSON object mapping adapter for opaque nested blobs (PY-002)."""


class CliCommand(Enum):
    """Closed set of contracted ``soldr --json`` command discriminators."""

    VERSION = "version"
    STATUS = "status"
    SESSION_START = "session-start"
    SESSION_END = "session-end"
    DOCTOR = "doctor"
    CI_TEST = "ci-test"


class CiStageGroup(Enum):
    """Closed set of ``soldr ci-test --stage`` execution groups."""

    LINT = "lint"
    COMPILE = "compile"
    UNIT_TESTS = "unit-tests"
    INTEGRATION_TESTS = "integration-tests"
    TESTS = "tests"
    POLICY = "policy"


class CiStageId(Enum):
    """Closed set of canonical stage identifiers emitted in ``CiStageReport``."""

    RUSTFMT = "rustfmt"
    LINT_CI = "lint-ci"
    CARGO_DENY_BANS = "cargo-deny-bans"
    CARGO_AUDIT = "cargo-audit"
    CARGO_MACHETE = "cargo-machete"
    CLIPPY = "clippy"
    DYLINT_LIBRARY = "dylint-library"
    DYLINT_COOK = "dylint-cook"
    DYLINT_WORKSPACE = "dylint-workspace"
    DYLINT_TEST = "dylint-test"
    NEXTEST_COMPILE = "nextest-compile"
    NEXTEST_ARCHIVE = "nextest-archive"
    NEXTEST = "nextest"
    UNIT_LIB_BINS = "unit-lib-bins"
    UNIT_GUARDS = "unit-guards"
    UNIT_TESTS = "unit-tests"
    UNKNOWN = "unknown"


class ResolvedCodegenBackend(Enum):
    """Resolved codegen backend emitted in ``CodegenBackendReceipt``."""

    FORGE = "forge"
    LLVM = "llvm"


@dataclass(frozen=True)
class VersionPayload:
    """Typed payload for ``soldr version --json``."""

    schema_version: int
    command: CliCommand
    soldr_version: str
    build_commit: str | None
    root_dir: str | None


CargoHomeSource = NewType("CargoHomeSource", str)


@dataclass(frozen=True)
class StatusPayload:
    """Typed payload for ``soldr status --json``."""

    schema_version: int
    command: CliCommand
    soldr_version: str
    target: str
    root_dir: str
    cache_dir: str
    cache_default_enabled: bool
    cache_enabled_for_invocation: bool
    managed_zccache_version: str
    zccache: JsonObject
    maintenance: JsonObject | None
    fallbacks: JsonObject
    cache_bypasses: JsonObject
    adaptive_admission: JsonObject | None = None
    cargo_home: str | None = None
    cargo_home_source: CargoHomeSource | None = None


@dataclass(frozen=True)
class RootDirProbePayload:
    """Compatibility payload for ``soldr {version,status} --json`` root_dir probes."""

    root_dir: str


@dataclass(frozen=True)
class SessionStartPayload:
    """Typed payload for ``soldr session-start --json``."""

    schema_version: int
    command: CliCommand
    session_id: str
    log_path: str
    journal_path: str
    stats_path: str
    cache_dir: str
    reused: bool


@dataclass(frozen=True)
class SessionStatsPayload:
    """Typed ``stats`` object inside ``soldr session-end --json``."""

    hits: int
    misses: int
    hit_rate: float
    time_saved_ms: int
    non_cacheable: int | None
    errors: int | None
    compilations: int | None
    fresh_units: int | None
    raw_fields: JsonObject


@dataclass(frozen=True)
class SessionEndPayload:
    """Typed payload for ``soldr session-end --json``."""

    schema_version: int
    command: CliCommand
    session_id: str
    stats: SessionStatsPayload | None
    already_ended: bool
    cleared: bool


@dataclass(frozen=True)
class DoctorPayload:
    """Typed payload for ``soldr doctor --json``."""

    schema_version: int
    command: CliCommand
    manifest_path: str | None
    toolchain: JsonObject | None
    components: tuple[object, ...]
    targets: tuple[object, ...]
    drift: bool
    missing_components: tuple[str, ...]
    missing_targets: tuple[str, ...]
    timeouts: tuple[object, ...]
    broker_deadlines: tuple[object, ...]
    broker_endpoint: JsonObject
    broker_skew: JsonObject | None
    leaked_processes: JsonObject | None
    fallbacks: JsonObject
    zccache: JsonObject
    soldr_debug_info: JsonObject
    defender_probe: JsonObject | None
    cook: JsonObject | None
    cache_health: JsonObject
    last_daemon_exit: JsonObject | None
    worktree_target: JsonObject | None


@dataclass(frozen=True)
class CodegenBackendReceipt:
    """Typed codegen backend receipt emitted by ``soldr ci-test``."""

    backend: ResolvedCodegenBackend
    plugin_sha256: str | None
    host: str | None
    rustc_commit: str | None
    fallback_detail: str | None


@dataclass(frozen=True)
class ZccacheReceiptCounts:
    """Typed zccache hit/miss/error/context_not_found counters."""

    hits: int
    misses: int
    errors: int
    unknown: int
    context_not_found: int


@dataclass(frozen=True)
class StageExecutionReceipt:
    """Typed execution timing and cache counters for one ``ci-test`` stage."""

    stage_id: CiStageId
    stage_name: str
    duration_ms: int
    exit_code: int
    zccache: ZccacheReceiptCounts


@dataclass(frozen=True)
class CiStageReport:
    """Typed receipt emitted by ``soldr ci-test --receipt-path <PATH>``."""

    schema_version: int
    command: CliCommand
    stage_group: CiStageGroup | None
    host_triple: str
    target_triple: str
    exit_code: int
    total_duration_ms: int
    codegen: CodegenBackendReceipt | None
    zccache: ZccacheReceiptCounts
    duplicate_identities_count: int
    stages: tuple[StageExecutionReceipt, ...]

    def stage_duration_ms(self, stage_id: CiStageId) -> int | None:
        """Return recorded wall-clock milliseconds for ``stage_id``, if executed."""
        for stage in self.stages:
            if stage.stage_id is stage_id:
                return stage.duration_ms
        return None

    def stage_duration_seconds(self, stage_id: CiStageId) -> float | None:
        """Return recorded wall-clock seconds for ``stage_id``, if executed."""
        duration_ms = self.stage_duration_ms(stage_id)
        if duration_ms is None:
            return None
        return duration_ms / 1000.0


# stringly: edge
def _cli_command_wire(command: CliCommand) -> str:
    return command.value


# stringly: edge
def _stage_group_wire(group: CiStageGroup) -> str:
    return group.value


# stringly: edge
def _stage_id_wire(stage_id: CiStageId) -> str:
    return stage_id.value


# stringly: edge
def _codegen_backend_wire(backend: ResolvedCodegenBackend) -> str:
    return backend.value


# stringly: edge
def parse_cli_command(raw: object, *, expected: CliCommand | None = None) -> CliCommand:
    if not isinstance(raw, str):
        raise CliSchemaError(f"command must be a string, got {type(raw).__name__}")
    for candidate in CliCommand:
        if _cli_command_wire(candidate) == raw:
            if expected is not None and candidate is not expected:
                raise CliSchemaError(
                    f"expected command {_cli_command_wire(expected)!r}, got {raw!r}"
                )
            return candidate
    raise CliSchemaError(f"unknown soldr JSON command {raw!r}")


# stringly: edge
def parse_ci_stage_group(raw: object) -> CiStageGroup:
    if not isinstance(raw, str):
        raise CliSchemaError(f"stage_group must be a string, got {type(raw).__name__}")
    for candidate in CiStageGroup:
        if _stage_group_wire(candidate) == raw:
            return candidate
    raise CliSchemaError(f"unknown ci-test stage_group {raw!r}")


# stringly: edge
def parse_ci_stage_id(raw: object) -> CiStageId:
    if not isinstance(raw, str):
        raise CliSchemaError(f"stage_id must be a string, got {type(raw).__name__}")
    for candidate in CiStageId:
        if _stage_id_wire(candidate) == raw:
            return candidate
    raise CliSchemaError(f"unknown ci-test stage_id {raw!r}")


# stringly: edge
def parse_codegen_backend(raw: object) -> ResolvedCodegenBackend:
    if not isinstance(raw, str):
        raise CliSchemaError(f"backend must be a string, got {type(raw).__name__}")
    normalized = raw.strip().lower()
    for candidate in ResolvedCodegenBackend:
        if _codegen_backend_wire(candidate) == normalized:
            return candidate
    raise CliSchemaError(f"unknown codegen backend {raw!r}")


def _load_json_object(raw_text: str, *, context: str) -> JsonObject:
    try:
        loaded: object = json.loads(raw_text)
    except (TypeError, ValueError) as exc:
        raise CliSchemaError(f"{context}: invalid JSON: {exc}") from exc
    return _require_object(loaded, field=context)


def _require_object(value: object, *, field: str) -> JsonObject:
    if not isinstance(value, dict):
        raise CliSchemaError(
            f"{field} must be a JSON object, got {type(value).__name__}"
        )
    out = JsonObject()
    for key, item in value.items():  # pyright: ignore[reportUnknownVariableType]
        if not isinstance(key, str):
            raise CliSchemaError(f"{field} keys must be strings")
        out[key] = item  # pyright: ignore[reportUnknownVariableType]
    return out


def _optional_object(obj: JsonObject, key: str, *, context: str) -> JsonObject | None:
    if key not in obj or obj[key] is None:
        return None
    return _require_object(obj[key], field=f"{context}.{key}")


def _require_key(obj: JsonObject, key: str, *, context: str) -> object:
    if key not in obj:
        raise CliSchemaError(f"{context}: missing required field {key!r}")
    return obj[key]


def _require_str(obj: JsonObject, key: str, *, context: str) -> str:
    value = _require_key(obj, key, context=context)
    if not isinstance(value, str):
        raise CliSchemaError(
            f"{context}.{key} must be a string, got {type(value).__name__}"
        )
    return value


def _optional_str(
    obj: JsonObject, key: str, *, context: str, require_key: bool = False
) -> str | None:
    if require_key:
        value = _require_key(obj, key, context=context)
    else:
        value = obj.get(key)
    if value is None:
        return None
    if not isinstance(value, str):
        raise CliSchemaError(
            f"{context}.{key} must be a string or null, got {type(value).__name__}"
        )
    return value


def _require_bool(obj: JsonObject, key: str, *, context: str) -> bool:
    value = _require_key(obj, key, context=context)
    if not isinstance(value, bool):
        raise CliSchemaError(
            f"{context}.{key} must be a boolean, got {type(value).__name__}"
        )
    return value


def _require_int(
    obj: JsonObject, key: str, *, context: str, non_negative: bool = False
) -> int:
    value = _require_key(obj, key, context=context)
    if isinstance(value, bool) or not isinstance(value, int):
        raise CliSchemaError(
            f"{context}.{key} must be an integer, got {type(value).__name__}"
        )
    if non_negative and value < 0:
        raise CliSchemaError(f"{context}.{key} must be >= 0, got {value}")
    return value


def _optional_int(
    obj: JsonObject, key: str, *, context: str, non_negative: bool = False
) -> int | None:
    value = obj.get(key)
    if value is None:
        return None
    if isinstance(value, bool) or not isinstance(value, int):
        raise CliSchemaError(
            f"{context}.{key} must be an integer or null, got {type(value).__name__}"
        )
    if non_negative and value < 0:
        raise CliSchemaError(f"{context}.{key} must be >= 0, got {value}")
    return value


def _optional_float(obj: JsonObject, key: str, *, context: str) -> float | None:
    value = obj.get(key)
    if value is None:
        return None
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        raise CliSchemaError(
            f"{context}.{key} must be a number or null, got {type(value).__name__}"
        )
    return float(value)


def _require_list(obj: JsonObject, key: str, *, context: str) -> tuple[object, ...]:
    value = _require_key(obj, key, context=context)
    if not isinstance(value, list):
        raise CliSchemaError(
            f"{context}.{key} must be an array, got {type(value).__name__}"
        )
    items: list[object] = []
    for item in value:  # pyright: ignore[reportUnknownVariableType]
        items.append(item)  # pyright: ignore[reportUnknownArgumentType]
    return tuple(items)


def _require_str_list(obj: JsonObject, key: str, *, context: str) -> tuple[str, ...]:
    items = _require_list(obj, key, context=context)
    out: list[str] = []
    for index, item in enumerate(items):
        if not isinstance(item, str):
            raise CliSchemaError(
                f"{context}.{key}[{index}] must be a string, got {type(item).__name__}"
            )
        out.append(item)
    return tuple(out)


def _require_schema_version(obj: JsonObject, *, expected: int, context: str) -> int:
    version = _require_int(obj, "schema_version", context=context, non_negative=True)
    if version != expected:
        raise CliSchemaError(
            f"{context}: unsupported schema_version {version}, expected {expected}"
        )
    return version


def decode_version_json(raw_text: str) -> VersionPayload:
    """Strictly decode ``soldr version --json`` per ``contracts/soldr-cli-json.v1.json``."""
    context = "version"
    obj = _load_json_object(raw_text, context=context)
    schema_version = _require_schema_version(
        obj, expected=CLI_JSON_SCHEMA_VERSION, context=context
    )
    command = parse_cli_command(
        _require_key(obj, "command", context=context), expected=CliCommand.VERSION
    )
    return VersionPayload(
        schema_version=schema_version,
        command=command,
        soldr_version=_require_str(obj, "soldr_version", context=context),
        build_commit=_optional_str(
            obj, "build_commit", context=context, require_key=True
        ),
        root_dir=_optional_str(obj, "root_dir", context=context, require_key=True),
    )


def decode_status_json(raw_text: str) -> StatusPayload:
    """Strictly decode ``soldr status --json`` per ``contracts/soldr-cli-json.v1.json``."""
    context = "status"
    obj = _load_json_object(raw_text, context=context)
    schema_version = _require_schema_version(
        obj, expected=CLI_JSON_SCHEMA_VERSION, context=context
    )
    command = parse_cli_command(
        _require_key(obj, "command", context=context), expected=CliCommand.STATUS
    )
    _require_key(obj, "maintenance", context=context)
    source = _optional_str(obj, "cargo_home_source", context=context)
    return StatusPayload(
        schema_version=schema_version,
        command=command,
        soldr_version=_require_str(obj, "soldr_version", context=context),
        target=_require_str(obj, "target", context=context),
        root_dir=_require_str(obj, "root_dir", context=context),
        cache_dir=_require_str(obj, "cache_dir", context=context),
        cache_default_enabled=_require_bool(
            obj, "cache_default_enabled", context=context
        ),
        cache_enabled_for_invocation=_require_bool(
            obj, "cache_enabled_for_invocation", context=context
        ),
        managed_zccache_version=_require_str(
            obj, "managed_zccache_version", context=context
        ),
        zccache=_require_object(
            _require_key(obj, "zccache", context=context), field=f"{context}.zccache"
        ),
        maintenance=_optional_object(obj, "maintenance", context=context),
        fallbacks=_require_object(
            _require_key(obj, "fallbacks", context=context),
            field=f"{context}.fallbacks",
        ),
        cache_bypasses=_require_object(
            _require_key(obj, "cache_bypasses", context=context),
            field=f"{context}.cache_bypasses",
        ),
        adaptive_admission=_optional_object(obj, "adaptive_admission", context=context),
        cargo_home=_optional_str(obj, "cargo_home", context=context),
        cargo_home_source=CargoHomeSource(source) if source is not None else None,
    )


# stringly: edge
def decode_root_dir_probe_compat(
    raw_text: str, *, expected_command: CliCommand
) -> RootDirProbePayload:
    """Decode ``root_dir`` from ``soldr {version,status} --json`` with older-binary compat.

    Validates types strictly and raises :class:`CliSchemaError` when ``root_dir`` is
    missing, empty, non-string, or the command tag disagrees with ``expected_command``.
    """
    context = "root-dir-probe"
    obj = _load_json_object(raw_text, context=context)
    if "command" in obj and obj["command"] is not None:
        parse_cli_command(obj["command"], expected=expected_command)
    root_dir = _require_str(obj, "root_dir", context=context).strip()
    if not root_dir:
        raise CliSchemaError(f"{context}.root_dir must be a non-empty string")
    return RootDirProbePayload(root_dir=root_dir)


# stringly: edge
def decode_session_start_json(
    raw_text: str, *, strict: bool = True
) -> SessionStartPayload:
    """Decode ``soldr session-start --json``."""
    context = "session-start"
    obj = _load_json_object(raw_text, context=context)
    if strict:
        schema_version = _require_schema_version(
            obj, expected=CLI_JSON_SCHEMA_VERSION, context=context
        )
        command = parse_cli_command(
            _require_key(obj, "command", context=context),
            expected=CliCommand.SESSION_START,
        )
        return SessionStartPayload(
            schema_version=schema_version,
            command=command,
            session_id=_require_str(obj, "session_id", context=context),
            log_path=_require_str(obj, "log_path", context=context),
            journal_path=_require_str(obj, "journal_path", context=context),
            stats_path=_require_str(obj, "stats_path", context=context),
            cache_dir=_require_str(obj, "cache_dir", context=context),
            reused=_require_bool(obj, "reused", context=context),
        )
    schema_version = (
        _require_schema_version(obj, expected=CLI_JSON_SCHEMA_VERSION, context=context)
        if "schema_version" in obj
        else CLI_JSON_SCHEMA_VERSION
    )
    command = (
        parse_cli_command(obj["command"], expected=CliCommand.SESSION_START)
        if "command" in obj
        else CliCommand.SESSION_START
    )
    session_id = _require_str(obj, "session_id", context=context)
    if not session_id.strip():
        raise CliSchemaError(f"{context}.session_id must be non-empty")
    return SessionStartPayload(
        schema_version=schema_version,
        command=command,
        session_id=session_id,
        log_path=_optional_str(obj, "log_path", context=context) or "",
        journal_path=_optional_str(obj, "journal_path", context=context) or "",
        stats_path=_optional_str(obj, "stats_path", context=context) or "",
        cache_dir=_optional_str(obj, "cache_dir", context=context) or "",
        reused=(
            _require_bool(obj, "reused", context=context) if "reused" in obj else False
        ),
    )


def _decode_session_stats_object(
    raw: JsonObject, *, context: str
) -> SessionStatsPayload:
    hits = _optional_int(raw, "hits", context=context, non_negative=True)
    misses = _optional_int(raw, "misses", context=context, non_negative=True)
    hit_rate = _optional_float(raw, "hit_rate", context=context)
    time_saved_ms = _optional_int(
        raw, "time_saved_ms", context=context, non_negative=True
    )
    return SessionStatsPayload(
        hits=hits if hits is not None else 0,
        misses=misses if misses is not None else 0,
        hit_rate=hit_rate if hit_rate is not None else 0.0,
        time_saved_ms=time_saved_ms if time_saved_ms is not None else 0,
        non_cacheable=_optional_int(
            raw, "non_cacheable", context=context, non_negative=True
        ),
        errors=_optional_int(raw, "errors", context=context, non_negative=True),
        compilations=_optional_int(
            raw, "compilations", context=context, non_negative=True
        ),
        fresh_units=_optional_int(
            raw, "fresh_units", context=context, non_negative=True
        ),
        raw_fields=raw,
    )


# stringly: edge
def decode_session_end_json(raw_text: str, *, strict: bool = True) -> SessionEndPayload:
    """Decode ``soldr session-end --json``."""
    context = "session-end"
    obj = _load_json_object(raw_text, context=context)
    if strict:
        schema_version = _require_schema_version(
            obj, expected=CLI_JSON_SCHEMA_VERSION, context=context
        )
        command = parse_cli_command(
            _require_key(obj, "command", context=context),
            expected=CliCommand.SESSION_END,
        )
        _require_key(obj, "stats", context=context)
        stats_obj = _optional_object(obj, "stats", context=context)
        return SessionEndPayload(
            schema_version=schema_version,
            command=command,
            session_id=_require_str(obj, "session_id", context=context),
            stats=(
                _decode_session_stats_object(stats_obj, context=f"{context}.stats")
                if stats_obj is not None
                else None
            ),
            already_ended=_require_bool(obj, "already_ended", context=context),
            cleared=_require_bool(obj, "cleared", context=context),
        )
    schema_version = (
        _require_schema_version(obj, expected=CLI_JSON_SCHEMA_VERSION, context=context)
        if "schema_version" in obj
        else CLI_JSON_SCHEMA_VERSION
    )
    command = (
        parse_cli_command(obj["command"], expected=CliCommand.SESSION_END)
        if "command" in obj
        else CliCommand.SESSION_END
    )
    stats_obj = _optional_object(obj, "stats", context=context)
    return SessionEndPayload(
        schema_version=schema_version,
        command=command,
        session_id=_optional_str(obj, "session_id", context=context) or "",
        stats=(
            _decode_session_stats_object(stats_obj, context=f"{context}.stats")
            if stats_obj is not None
            else None
        ),
        already_ended=(
            _require_bool(obj, "already_ended", context=context)
            if "already_ended" in obj
            else False
        ),
        cleared=(
            _require_bool(obj, "cleared", context=context)
            if "cleared" in obj
            else False
        ),
    )


def decode_doctor_json(raw_text: str) -> DoctorPayload:
    """Strictly decode ``soldr doctor --json`` per ``contracts/soldr-cli-json.v1.json``."""
    context = "doctor"
    obj = _load_json_object(raw_text, context=context)
    schema_version = _require_schema_version(
        obj, expected=CLI_JSON_SCHEMA_VERSION, context=context
    )
    command = parse_cli_command(
        _require_key(obj, "command", context=context), expected=CliCommand.DOCTOR
    )
    for nullable_obj_key in (
        "toolchain",
        "broker_skew",
        "leaked_processes",
        "defender_probe",
        "cook",
        "last_daemon_exit",
        "worktree_target",
    ):
        _require_key(obj, nullable_obj_key, context=context)
    return DoctorPayload(
        schema_version=schema_version,
        command=command,
        manifest_path=_optional_str(
            obj, "manifest_path", context=context, require_key=True
        ),
        toolchain=_optional_object(obj, "toolchain", context=context),
        components=_require_list(obj, "components", context=context),
        targets=_require_list(obj, "targets", context=context),
        drift=_require_bool(obj, "drift", context=context),
        missing_components=_require_str_list(
            obj, "missing_components", context=context
        ),
        missing_targets=_require_str_list(obj, "missing_targets", context=context),
        timeouts=_require_list(obj, "timeouts", context=context),
        broker_deadlines=_require_list(obj, "broker_deadlines", context=context),
        broker_endpoint=_require_object(
            _require_key(obj, "broker_endpoint", context=context),
            field=f"{context}.broker_endpoint",
        ),
        broker_skew=_optional_object(obj, "broker_skew", context=context),
        leaked_processes=_optional_object(obj, "leaked_processes", context=context),
        fallbacks=_require_object(
            _require_key(obj, "fallbacks", context=context),
            field=f"{context}.fallbacks",
        ),
        zccache=_require_object(
            _require_key(obj, "zccache", context=context), field=f"{context}.zccache"
        ),
        soldr_debug_info=_require_object(
            _require_key(obj, "soldr_debug_info", context=context),
            field=f"{context}.soldr_debug_info",
        ),
        defender_probe=_optional_object(obj, "defender_probe", context=context),
        cook=_optional_object(obj, "cook", context=context),
        cache_health=_require_object(
            _require_key(obj, "cache_health", context=context),
            field=f"{context}.cache_health",
        ),
        last_daemon_exit=_optional_object(obj, "last_daemon_exit", context=context),
        worktree_target=_optional_object(obj, "worktree_target", context=context),
    )


def decode_codegen_receipt_object(
    obj: JsonObject, *, context: str = "codegen"
) -> CodegenBackendReceipt:
    """Strictly decode a ``CodegenBackendReceipt`` JSON object."""
    backend = parse_codegen_backend(_require_key(obj, "backend", context=context))
    plugin_sha256 = _optional_str(obj, "plugin_sha256", context=context)
    if plugin_sha256 is not None:
        plugin_sha256 = plugin_sha256.strip().lower() or None
    if backend is ResolvedCodegenBackend.FORGE and plugin_sha256 is None:
        raise CliSchemaError(
            f"{context}: forge codegen receipt must include non-empty plugin_sha256"
        )
    return CodegenBackendReceipt(
        backend=backend,
        plugin_sha256=plugin_sha256,
        host=_optional_str(obj, "host", context=context),
        rustc_commit=_optional_str(obj, "rustc_commit", context=context),
        fallback_detail=_optional_str(obj, "fallback_detail", context=context),
    )


def decode_codegen_receipt_json(raw_text: str) -> CodegenBackendReceipt:
    """Strictly decode a standalone ``CodegenBackendReceipt`` JSON string."""
    obj = _load_json_object(raw_text, context="codegen-receipt")
    return decode_codegen_receipt_object(obj, context="codegen-receipt")


def _decode_zccache_counts(obj: JsonObject, *, context: str) -> ZccacheReceiptCounts:
    return ZccacheReceiptCounts(
        hits=_require_int(obj, "hits", context=context, non_negative=True),
        misses=_require_int(obj, "misses", context=context, non_negative=True),
        errors=_require_int(obj, "errors", context=context, non_negative=True),
        unknown=_require_int(obj, "unknown", context=context, non_negative=True),
        context_not_found=_require_int(
            obj, "context_not_found", context=context, non_negative=True
        ),
    )


def decode_ci_stage_report_json(raw_text: str) -> CiStageReport:
    """Strictly decode a ``soldr ci-test`` ``CiStageReport`` receipt JSON."""
    context = "ci-test-receipt"
    obj = _load_json_object(raw_text, context=context)
    schema_version = _require_schema_version(
        obj, expected=CI_STAGE_REPORT_SCHEMA_VERSION, context=context
    )
    command = parse_cli_command(
        _require_key(obj, "command", context=context), expected=CliCommand.CI_TEST
    )
    raw_stage_group = obj.get("stage_group")
    stage_group = (
        parse_ci_stage_group(raw_stage_group) if raw_stage_group is not None else None
    )
    codegen_obj = _optional_object(obj, "codegen", context=context)
    codegen = (
        decode_codegen_receipt_object(codegen_obj, context=f"{context}.codegen")
        if codegen_obj is not None
        else None
    )
    zccache_obj = _require_object(
        _require_key(obj, "zccache", context=context), field=f"{context}.zccache"
    )
    zccache = _decode_zccache_counts(zccache_obj, context=f"{context}.zccache")
    raw_stages = _require_list(obj, "stages", context=context)
    stages: list[StageExecutionReceipt] = []
    for index, raw_stage in enumerate(raw_stages):
        stage_ctx = f"{context}.stages[{index}]"
        stage_obj = _require_object(raw_stage, field=stage_ctx)
        stage_zccache_obj = _require_object(
            _require_key(stage_obj, "zccache", context=stage_ctx),
            field=f"{stage_ctx}.zccache",
        )
        stages.append(
            StageExecutionReceipt(
                stage_id=parse_ci_stage_id(
                    _require_key(stage_obj, "stage_id", context=stage_ctx)
                ),
                stage_name=_require_str(stage_obj, "stage_name", context=stage_ctx),
                duration_ms=_require_int(
                    stage_obj, "duration_ms", context=stage_ctx, non_negative=True
                ),
                exit_code=_require_int(stage_obj, "exit_code", context=stage_ctx),
                zccache=_decode_zccache_counts(
                    stage_zccache_obj, context=f"{stage_ctx}.zccache"
                ),
            )
        )
    return CiStageReport(
        schema_version=schema_version,
        command=command,
        stage_group=stage_group,
        host_triple=_require_str(obj, "host_triple", context=context),
        target_triple=_require_str(obj, "target_triple", context=context),
        exit_code=_require_int(obj, "exit_code", context=context),
        total_duration_ms=_require_int(
            obj, "total_duration_ms", context=context, non_negative=True
        ),
        codegen=codegen,
        zccache=zccache,
        duplicate_identities_count=_require_int(
            obj, "duplicate_identities_count", context=context, non_negative=True
        ),
        stages=tuple(stages),
    )
