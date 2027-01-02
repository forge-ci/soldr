"""soldr — Instant tools. Instant builds.

PEP 517 build backend that delegates to a managed maturin binary.

Set in your pyproject.toml::

    [build-system]
    requires = ["soldr"]
    build-backend = "soldr"

soldr fetches a pinned maturin from GitHub Releases on first build
(cached under ~/.soldr/bin/) and delegates to it via
``soldr maturin pep517 <hook>``. Builds run with ``RUSTC_WRAPPER=soldr``
and ``ZCCACHE_PATH_REMAP=auto`` so rustc invocations are cached and
git-worktree caches share via path normalization.

``requires = ["soldr"]`` alone is sufficient — there is no separate
``maturin`` Python dependency to add, because soldr handles maturin
acquisition itself.
"""
# pyright: strict

import codecs
import hashlib
import importlib
import importlib.util
import json
import os
import re
import shutil
import signal
import subprocess
import sys
import sysconfig
import threading
import time
from collections.abc import Callable, Generator
from contextlib import contextmanager
from enum import Enum
from pathlib import Path
from types import FrameType
from typing import (
    TYPE_CHECKING,
    Any,
    BinaryIO,
    Mapping,
    Optional,
    Protocol,
    TextIO,
    cast,
)

if TYPE_CHECKING:
    from . import _cli_schemas as _cli_schemas_types
    from . import _pep517_deps as _deps_types

    class _CliSchemasModule(Protocol):
        CliCommand: type[_cli_schemas_types.CliCommand]
        CliSchemaError: type[_cli_schemas_types.CliSchemaError]

        def decode_root_dir_probe_compat(
            self,
            raw_text: str,
            *,
            expected_command: _cli_schemas_types.CliCommand,
        ) -> _cli_schemas_types.RootDirProbePayload: ...

        def decode_session_start_json(
            self, raw_text: str, *, strict: bool = True
        ) -> _cli_schemas_types.SessionStartPayload: ...

        def decode_session_end_json(
            self, raw_text: str, *, strict: bool = True
        ) -> _cli_schemas_types.SessionEndPayload: ...


class _Hasher(Protocol):
    def update(self, data: bytes, /) -> None: ...


class _ConfigSettingsMap(Protocol):
    def get(self, key: str, /) -> object: ...


_ConfigSettings = Optional[_ConfigSettingsMap]


class _HookName(Enum):
    """The PEP 517/660 hooks this backend answers, plus the delegate's lookups.

    A closed set, so a hook is chosen by member, never by a string.
    """

    GET_REQUIRES_WHEEL = "get_requires_for_build_wheel"
    GET_REQUIRES_SDIST = "get_requires_for_build_sdist"
    GET_REQUIRES_EDITABLE = "get_requires_for_build_editable"
    PREPARE_WHEEL = "prepare_metadata_for_build_wheel"
    PREPARE_EDITABLE = "prepare_metadata_for_build_editable"
    BUILD_WHEEL = "build_wheel"
    BUILD_EDITABLE = "build_editable"
    BUILD_SDIST = "build_sdist"

    @property
    def is_requires(self) -> bool:
        return self.value.startswith("get_requires_for_build_")

    @property
    def is_editable(self) -> bool:
        return self.value.endswith("_editable")


class _DelegateBackend(Protocol):
    """The attributes a `delegate-backend` must answer; any may be missing."""

    get_requires_for_build_wheel: Callable[..., object]
    get_requires_for_build_sdist: Callable[..., object]
    get_requires_for_build_editable: Callable[..., object]
    prepare_metadata_for_build_wheel: Callable[..., object]
    prepare_metadata_for_build_editable: Callable[..., object]
    build_wheel: Callable[..., object]
    build_editable: Callable[..., object]
    build_sdist: Callable[..., object]


# stringly: edge
def _is_soldr_package() -> bool:
    return __package__ == "soldr"


if _is_soldr_package():
    from . import _env
    from ._env import EnvKey, EnvMap
else:
    # Backend fixtures load this file directly under an isolated module name.
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
    _env = importlib.import_module("soldr._env")
    EnvKey = _env.EnvKey

_FAST_PROFILE_ENV = "SOLDR_PEP517_PROFILE"
_STATS_ENV = "SOLDR_PEP517_STATS"
_WHEEL_CACHE_ENV = "SOLDR_PEP517_WHEEL_CACHE"
_DISABLE_PROFILE_VALUES = {
    "",
    "none",
    "default",
    "off",
    "false",
    "0",
}  # env-flag-ok: profile-disable domain values
_DELEGATE_BACKEND_SECTION = "tool.soldr.pep517"
_PEP517_ENV_KEYS = {
    EnvKey.RUSTC_WRAPPER,
    EnvKey.ZCCACHE_PATH_REMAP,
    EnvKey.ZCCACHE_STAGED_ARTIFACTS,
    EnvKey.SOLDR_PEP517_LINKER,
    EnvKey.SOLDR_PEP517_PROJECT_ID,
    EnvKey.CARGO_TARGET_DIR,
    EnvKey.CARGO_PROFILE_DEV_OPT_LEVEL,
    EnvKey.CARGO_PROFILE_DEV_CODEGEN_UNITS,
    EnvKey.CARGO_PROFILE_DEV_DEBUG,
    EnvKey.CARGO_PROFILE_DEV_LTO,
    EnvKey.CARGO_PROFILE_DEV_INCREMENTAL,
    EnvKey.CARGO_BUILD_TARGET,
    EnvKey.CARGO_ENCODED_RUSTFLAGS,
    EnvKey.RUSTFLAGS,
    EnvKey.SOLDR_CACHE_DIR,
    EnvKey.SOLDR_PEP517_PROFILE,
    EnvKey.SOLDR_LINKER,
}
_PEP517_TARGET_SCHEMA = b"pep517-target-v3"
_WHEEL_CACHE_SCHEMA = b"pep517-wheel-cache-v1"
_WHEEL_CACHE_IGNORED_DIRECTORIES = {
    "build",
    ".git",
    ".hg",
    ".mypy_cache",
    ".nox",
    ".pytest_cache",
    ".ruff_cache",
    ".svn",
    ".tox",
    ".venv",
    "__pycache__",
    "node_modules",
    "target",
    "venv",
}
_WHEEL_CACHE_IGNORED_DIRECTORY_SUFFIXES = (".dist-info", ".egg-info")
_WHEEL_CACHE_IGNORED_RELATIVE_DIRECTORIES = {
    ".claude/worktrees",
    ".claude/workspaces",
    ".codex/worktrees",
    ".clud",
}
_SOLDR_ROOT_CACHE: "dict[tuple[str, ...], Path]" = {}
_SOLDR_ROOT_CACHE_LOCK = threading.Lock()
_FAST_DEV_PROFILE_DEFAULTS = {
    "CARGO_PROFILE_DEV_OPT_LEVEL": ("opt-level", "0"),
    "CARGO_PROFILE_DEV_CODEGEN_UNITS": ("codegen-units", "256"),
    "CARGO_PROFILE_DEV_DEBUG": ("debug", "line-tables-only"),
    "CARGO_PROFILE_DEV_LTO": ("lto", "false"),
    "CARGO_PROFILE_DEV_INCREMENTAL": ("incremental", "true"),
}


def _project_root() -> Path:
    """Find the project root used by the PEP 517 invocation.

    PEP 517 frontends invoke the backend from the source tree, while the
    backend package itself lives in the isolated build environment. Walking
    from the current directory therefore works for both an in-tree backend
    test and an installed soldr wheel.
    """
    current = Path.cwd().resolve()
    for directory in (current, *current.parents):
        if (directory / "pyproject.toml").is_file():
            return directory
    return current


def _strip_toml_comment(line: str) -> str:
    quote = None
    for index, char in enumerate(line):
        if quote:
            if char == quote:
                quote = None
        elif char in "\"'":
            quote = char
        elif char == "#":
            return line[:index]
    return line


def _load_toml_helper() -> Any:
    """Lazily load ``soldr._toml`` so sparse checkouts (e.g. ``ci-pre.yml``) that
    only materialize ``__init__.py``, ``_env.py``, ``_env_keys.py``, and
    ``_process.py`` can import ``soldr._env`` without requiring ``_toml.py``.
    """
    try:
        if __package__:
            from . import _toml as helper

            return helper
        return importlib.import_module("soldr._toml")
    except ImportError:
        return None


def _toml_section_values(path: Path, section: str) -> "dict[str, str]":  # noqa: C901
    """Read the small TOML subset needed before Python 3.11's tomllib.

    The backend must remain dependency-free in an isolated build environment.
    Use tomllib when available and a deliberately narrow fallback parser on
    Python 3.10. Any present key is recorded, with bare values (integers and
    the like) kept verbatim. A malformed or unreadable optional config is ignored here;
    maturin/Cargo remains responsible for reporting the authoritative TOML
    error during the build.
    """
    toml_helper = _load_toml_helper()
    document = toml_helper.load_file_optional(path) if toml_helper is not None else None
    if document is not None:
        value: object = document
        for component in section.split("."):
            if not isinstance(value, dict):
                return {}
            value = cast("dict[str, object]", value).get(component)
        if not isinstance(value, dict):
            return {}
        return {
            str(key): str(item)
            for key, item in cast("dict[str, object]", value).items()
            if isinstance(item, (str, int, float, bool))
        }
    if toml_helper is not None and toml_helper.available():
        return {}

    values: dict[str, str] = {}
    active = False
    try:
        lines = path.read_text(encoding="utf-8").splitlines()
    except OSError:
        return values
    for line in lines:
        stripped = _strip_toml_comment(line).strip()
        if stripped.startswith("[") and stripped.endswith("]"):
            active = stripped[1:-1].strip() == section
            continue
        if not active or "=" not in stripped:
            continue
        key, raw = (part.strip() for part in stripped.split("=", 1))
        if not re.fullmatch(r"[A-Za-z0-9_-]+", key):
            continue
        match = re.fullmatch(r"[\"'](.*)[\"']", raw)
        if match:
            values[key] = match.group(1)
        elif raw:
            values[key] = raw
    return values


def _project_maturin_options() -> "dict[str, str]":
    return _toml_section_values(_project_root() / "pyproject.toml", "tool.maturin")


def _project_dev_profile_options() -> "dict[str, str]":
    return _toml_section_values(_project_root() / "Cargo.toml", "profile.dev")


def _project_soldr_options() -> "dict[str, str]":
    return _toml_section_values(
        _project_root() / "pyproject.toml", _DELEGATE_BACKEND_SECTION
    )


def _delegate_backend_name() -> Optional[str]:
    value = _project_soldr_options().get("delegate-backend")
    return value.strip() if value and value.strip() else None


# stringly: edge
def _delegate_backend() -> object | None:
    name = _delegate_backend_name()
    if not name:
        return None
    if _project_bundle_bins():
        raise RuntimeError(
            "soldr PEP 517 bundle-bins is applied by soldr's native maturin build; "
            "remove delegate-backend or stage the bins inside the delegate"
        )
    module_name, separator, attribute = name.partition(":")
    if module_name == "soldr" or module_name.startswith("soldr."):
        raise RuntimeError(
            "soldr PEP 517 delegate-backend cannot delegate back to soldr; "
            "select a concrete backend such as setuptools.build_meta"
        )
    backend = importlib.import_module(module_name)
    if separator and attribute:
        return getattr(backend, attribute)
    if separator:
        raise RuntimeError(f"invalid soldr delegate-backend `{name}`")
    return backend


@contextmanager
def _managed_pep517_environment(
    config_settings: _ConfigSettings = None,
    *,
    editable: bool = False,
    deps: "_deps_types.Pep517Deps",
) -> Generator[None, None, None]:
    """Apply soldr's child-build environment around a delegated backend."""
    prepared = deps.prep_env(
        config_settings,
        editable=editable,
        query_soldr_root=deps.query_soldr_root,
    )
    previous = {key: _env.get(key) for key in _PEP517_ENV_KEYS}
    try:
        for key in _PEP517_ENV_KEYS:
            value = prepared.get(key.value)
            if value is None:
                _env.unset(key)
            else:
                _env.set_value(key, value)
        yield
    finally:
        for key, previous_value in previous.items():
            if previous_value is None:
                _env.unset(key)
            else:
                _env.set_value(key, previous_value)


def _make_soldr_client() -> Any:
    """Lazily construct the package-internal async ``soldr`` client."""
    return _sibling_module("_soldr_client").AsyncSoldrClient()


@contextmanager
def _hold_build_lease(
    environment: dict[str, str],
    *,
    make_soldr_client: "_deps_types.MakeSoldrClient" = _make_soldr_client,
) -> Generator[None, None, None]:
    """Hold Soldr's OS-backed root lease for an in-process delegate hook.

    The helper owns the actual file lock and reads a private stdin pipe. If
    this Python backend is killed, the pipe closes and the helper exits, so a
    long-lived daemon can never inherit an immortal lease.
    """
    client_mod = _sibling_module("_soldr_client")
    with client_mod.hold_build_lease_sync(
        _env.child_env(environment),
        client=make_soldr_client(),
    ):
        yield


# The answer when a delegate has no attribute for a hook. A delegate may define
# a hook as None, which must stay distinct from "missing" (it used to be called).
_NO_HOOK: object = object()


def _delegate_callable(backend: object, hook: _HookName) -> object:
    """The delegate's attribute for `hook`, or `_NO_HOOK` when it has none.

    A missing attribute is the only signal, so it is read as an attribute and
    the `AttributeError` is the answer; no string names an attribute here.
    """
    delegate = cast("_DelegateBackend", backend)
    try:
        match hook:
            case _HookName.GET_REQUIRES_WHEEL:
                return delegate.get_requires_for_build_wheel
            case _HookName.GET_REQUIRES_SDIST:
                return delegate.get_requires_for_build_sdist
            case _HookName.GET_REQUIRES_EDITABLE:
                return delegate.get_requires_for_build_editable
            case _HookName.PREPARE_WHEEL:
                return delegate.prepare_metadata_for_build_wheel
            case _HookName.PREPARE_EDITABLE:
                return delegate.prepare_metadata_for_build_editable
            case _HookName.BUILD_WHEEL:
                return delegate.build_wheel
            case _HookName.BUILD_EDITABLE:
                return delegate.build_editable
            case _HookName.BUILD_SDIST:
                return delegate.build_sdist
    except AttributeError:
        return _NO_HOOK


def _delegate_hook(
    hook: _HookName,
    *args: object,
    fallback: Optional[_HookName] = None,
    _config_settings: _ConfigSettings = None,
    deps: "_deps_types.Pep517Deps",
    **kwargs: object,
) -> Any:
    backend = _delegate_backend()
    if backend is None:
        return None
    target = _delegate_callable(backend, hook)
    if target is _NO_HOOK and fallback is not None:
        target = _delegate_callable(backend, fallback)
    if target is _NO_HOOK:
        return [] if hook.is_requires else None
    with _managed_pep517_environment(
        _config_settings,
        editable=hook.is_editable,
        deps=deps,
    ):
        with deps.hold_build_lease(_env.snapshot()):
            return cast("Callable[..., object]", target)(*args, **kwargs)


def _delegate_str_hook(
    hook: _HookName,
    *args: object,
    fallback: Optional[_HookName] = None,
    _config_settings: _ConfigSettings = None,
    deps: "_deps_types.Pep517Deps",
    **kwargs: object,
) -> Optional[str]:
    result = _delegate_hook(
        hook,
        *args,
        fallback=fallback,
        _config_settings=_config_settings,
        deps=deps,
        **kwargs,
    )
    if result is None:
        return None
    return str(result)


def _hash_identity_field(hasher: _Hasher, name: str, value: bytes) -> None:
    name_bytes = name.encode("utf-8")
    hasher.update(len(name_bytes).to_bytes(8, "little"))
    hasher.update(name_bytes)
    hasher.update(len(value).to_bytes(8, "little"))
    hasher.update(value)


def _project_build_identity(environment: Optional[dict[str, str]] = None) -> str:
    """Return a path-independent identity for the PEP build configuration.

    This selects a stable target namespace; it is not a replacement for
    Cargo's fingerprints. Rust source changes intentionally keep the same
    namespace so Cargo can reuse valid artifacts and decide what is stale.
    """
    root = _project_root()
    hasher = hashlib.sha256()
    _hash_identity_field(hasher, "schema", _PEP517_TARGET_SCHEMA)
    configuration_files = [
        "pyproject.toml",
        "Cargo.toml",
        "Cargo.lock",
        "rust-toolchain.toml",
        "rust-toolchain",
        ".cargo/config.toml",
        ".cargo/config",
    ]
    configuration_files.extend(
        str(path.relative_to(root)).replace("\\", "/")
        for path in sorted(root.glob("crates/**/Cargo.toml"))
    )
    for relative in configuration_files:
        path = root / relative
        try:
            contents = path.read_bytes()
        except OSError:
            continue
        _hash_identity_field(hasher, relative, contents)
    values = _env.snapshot() if environment is None else environment
    for name in (
        "CARGO_BUILD_TARGET",
        "CARGO_ENCODED_RUSTFLAGS",
        "RUSTFLAGS",
        "SOLDR_PEP517_PROFILE",
        "SOLDR_PEP517_LINKER",
        "SOLDR_LINKER",
        "CARGO_PROFILE_DEV_OPT_LEVEL",
        "CARGO_PROFILE_DEV_CODEGEN_UNITS",
        "CARGO_PROFILE_DEV_DEBUG",
        "CARGO_PROFILE_DEV_LTO",
        "CARGO_PROFILE_DEV_INCREMENTAL",
    ):
        _hash_identity_field(hasher, name, values.get(name, "").encode())
    return hasher.hexdigest()[:24]


def _pep517_target_dir(
    project_id: Optional[str] = None,
    environment: Optional[dict[str, str]] = None,
    *,
    query_soldr_root: "_deps_types.QuerySoldrRoot",
) -> Path:
    if project_id is None:
        project_id = _project_build_identity()
    values = _env.snapshot() if environment is None else environment
    cache_root = _wheel_cache_root(values, query_soldr_root=query_soldr_root)
    return cache_root / "cargo-target" / "pep517" / project_id


def _setting_value(config_settings: _ConfigSettings, *keys: str) -> Optional[str]:
    if not config_settings:
        return None
    for key in keys:
        value: object = config_settings.get(key)
        if isinstance(value, (list, tuple)):
            seq = cast("list[object] | tuple[object, ...]", value)
            value = seq[-1] if seq else None
        if value is not None and str(value).strip():
            return str(value).strip()
    return None


def _explicit_profile(
    config_settings: _ConfigSettings, *, editable: bool = False
) -> Optional[str]:
    keys: tuple[str, ...] = ("--profile", "profile")
    if editable:
        keys += ("editable-profile",)
    return _setting_value(config_settings, *keys)


def _profile_args(
    config_settings: _ConfigSettings, *, editable: bool = False
) -> "list[str]":
    """Select the fast local profile without overriding explicit settings."""
    explicit = _setting_value(
        config_settings,
        "--profile",
        "profile",
        "editable-profile" if editable else "profile",
    )
    if explicit:
        return ["--profile", explicit]

    selected = _env.get(EnvKey.SOLDR_PEP517_PROFILE)
    if selected is not None:
        selected = selected.strip()
        if selected.lower() in _DISABLE_PROFILE_VALUES:
            return []
        return ["--profile", selected]

    options = _project_maturin_options()
    configured = options.get(
        "editable-profile" if editable else "profile"
    ) or options.get("profile")
    if configured:
        return []

    return ["--profile", "dev"]


def _prep_env(
    config_settings: _ConfigSettings = None,
    *,
    editable: bool = False,
    query_soldr_root: "_deps_types.QuerySoldrRoot",
) -> "EnvMap":
    env = _env.snapshot()
    if not env.get("SOLDR_CACHE_DIR", "").strip():
        env["SOLDR_CACHE_DIR"] = str(
            _selected_soldr_root(env, query_soldr_root=query_soldr_root)
        )
    explicit_profile = _explicit_profile(config_settings, editable=editable)
    if explicit_profile:
        # Match _profile_args precedence for delegated backends: an explicit
        # PEP setting wins over SOLDR_PEP517_PROFILE from the caller. This
        # value is also included in the project identity below so dev/release
        # delegated builds never share an ambiguous target namespace.
        env[_FAST_PROFILE_ENV] = explicit_profile
    identity_environment = _env.snapshot()
    if explicit_profile:
        identity_environment[_FAST_PROFILE_ENV] = explicit_profile
    env.setdefault("RUSTC_WRAPPER", "soldr")
    env.setdefault("ZCCACHE_PATH_REMAP", "auto")
    # soldr#1867: a wheel build is cold and one-shot, so staged-artifact reuse
    # buys almost nothing here — but a building soldr that predates zccache
    # b81b8131 can serve a stale generation for a key it has already proven
    # non-deterministic. That surfaces as "could not compile <trivial crate>",
    # naming a different crate each run, with nothing pointing at the cache.
    # A caller-set value still wins.
    env.setdefault("ZCCACHE_STAGED_ARTIFACTS", "off")
    # Ask soldr's maturin dispatch to use the automatic fast-linker policy.
    # An explicit SOLDR_LINKER value still wins in the Rust child.
    env.setdefault("SOLDR_PEP517_LINKER", "auto")
    # These are defaults for the backend-selected local `dev` profile. A
    # project-level Cargo setting wins per field, and a caller-set environment
    # value always wins through setdefault. Release/custom profiles are not
    # affected.
    project_dev_options = _project_dev_profile_options()
    for environment_key, (cargo_key, default) in _FAST_DEV_PROFILE_DEFAULTS.items():
        if cargo_key not in project_dev_options:
            env.setdefault(environment_key, default)
    # Pin a stable, content-namespaced CARGO_TARGET_DIR for isolated PEP 517
    # builds so throwaway sdist temp dirs reuse incremental artifacts without
    # invalidating dev `<repo>/target/`. Caller `CARGO_TARGET_DIR` always wins;
    # `SOLDR_PEP517_STABLE_TARGET_DIR=0/false/no/off` disables the pin.
    project_id = _project_build_identity(identity_environment)
    env.setdefault("SOLDR_PEP517_PROJECT_ID", project_id)
    knob = env.get("SOLDR_PEP517_STABLE_TARGET_DIR", "")
    if not _env.is_off_value(knob):
        env.setdefault(
            "CARGO_TARGET_DIR",
            str(_pep517_target_dir(project_id, env, query_soldr_root=query_soldr_root)),
        )
    return env


def _frontend_is_verbose(env: "dict[str, str]") -> bool:
    """Best-effort verbosity detection for common PEP 517 frontends."""
    for key in ("PIP_VERBOSE", "UV_VERBOSE"):
        value = env.get(key, "").strip().lower()
        if value and value not in _DISABLE_PROFILE_VALUES:
            return True
    return False


class _StatsMode(Enum):
    OFF = "off"
    SHORT = "short"
    FULL = "full"


class _WheelKind(Enum):
    WHEEL = "wheel"
    EDITABLE = "editable"


# stringly: edge
def _wheel_kind_wire(kind: _WheelKind) -> str:
    return kind.value


def _wheel_kind_label(kind: _WheelKind) -> str:
    return "editable wheel" if kind is _WheelKind.EDITABLE else "wheel"


# stringly: edge
def _stats_mode(env: "dict[str, str]") -> _StatsMode:
    raw = env.get(_STATS_ENV)
    if raw is None:
        return _StatsMode.FULL if _frontend_is_verbose(env) else _StatsMode.SHORT
    value = raw.strip().lower()
    if value in _DISABLE_PROFILE_VALUES:
        return _StatsMode.OFF
    if value == "full":
        return _StatsMode.FULL
    return _StatsMode.SHORT


def _cli_schemas_module() -> "_CliSchemasModule":
    return cast("_CliSchemasModule", _sibling_module("_cli_schemas"))


def _session_start(
    env: "dict[str, str]", *, deps: "_deps_types.Pep517Deps"
) -> "str | None":
    """Run a best-effort ``soldr session-start --json`` without perturbing a wheel build."""
    import asyncio  # pylint: disable=import-outside-toplevel

    info = asyncio.run(deps.make_soldr_client().session_start(env=_env.child_env(env)))
    return info.session_id if info is not None else None


def _session_end_stats(
    env: "dict[str, str]",
    session_id: str,
    *,
    deps: "_deps_types.Pep517Deps",
) -> "Optional[_cli_schemas_types.SessionStatsPayload]":
    """Run a best-effort ``soldr session-end --id <id> --json`` without perturbing a build."""
    import asyncio  # pylint: disable=import-outside-toplevel

    info = asyncio.run(
        deps.make_soldr_client().session_end(session_id, env=_env.child_env(env))
    )
    if info is None or info.stats_json is None:
        return None
    schemas = _cli_schemas_module()
    try:
        payload = schemas.decode_session_end_json(
            f'{{"command":"session-end","stats":{info.stats_json}}}',
            strict=False,
        )
    except (TypeError, ValueError, schemas.CliSchemaError):
        return None
    return payload.stats


def _emit_build_stats(
    env: "dict[str, str]",
    session_id: "str | None",
    elapsed_seconds: float,
    label: str,
    *,
    deps: "_deps_types.Pep517Deps",
) -> None:
    mode = _stats_mode(env)
    if mode is _StatsMode.OFF:
        return

    stats = (
        _session_end_stats(env, session_id, deps=deps)
        if session_id is not None
        else None
    )
    elapsed = f"{elapsed_seconds:.1f}s"
    if stats is None:
        print(
            f"soldr PEP 517: built {label} in {elapsed} | cache stats unavailable",
            file=sys.stderr,
        )
        return

    rate = stats.hit_rate * 100.0
    saved = stats.time_saved_ms / 1000.0
    print(
        f"soldr PEP 517: built {label} in {elapsed} | "
        f"cache {stats.hits} hits / {stats.misses} misses ({rate:.1f}%) | "
        f"saved {saved:.1f}s",
        file=sys.stderr,
    )
    if mode is _StatsMode.FULL:
        print(
            "soldr PEP 517 details: "
            + json.dumps(
                {"build_seconds": round(elapsed_seconds, 3), "cache": stats.raw_fields},
                sort_keys=True,
            ),
            file=sys.stderr,
        )


# Idle watchdog for the maturin child (soldr#1803). The old fixed 600s
# wall-clock cap killed legitimate cold Rust release builds (observed:
# 15m22s) and misdiagnosed them as daemon wedges. The invariant now: as
# long as the build is producing output it is never killed; only sustained
# SILENCE trips the watchdog, because a wedged daemon/toolchain goes quiet
# while a big compile keeps printing "Compiling ..." lines.
_PEP517_IDLE_TIMEOUT_ENV = "SOLDR_PEP517_IDLE_TIMEOUT_SECS"
# 30 min, not lower: a large LTO link is the longest legitimately-SILENT
# phase a build has. Piped (non-TTY) cargo prints nothing between the last
# "Compiling" line and "Finished", so the watchdog must outlast the worst
# realistic link. Normal Cargo "Compiling ..." events provide first-line
# liveness without forcing TTY progress redraws into pip's captured log.
_PEP517_IDLE_TIMEOUT_DEFAULT = 1800.0
_PEP517_FAILURE_TAIL_CHARS = 64 * 1024
_PEP517_TIMEOUT_RELAY_DRAIN_SECONDS = 5.0
_ANSI_ESCAPE_RE = re.compile(r"\x1b\[[0-?]*[ -/]*[@-~]")


def _pep517_idle_timeout(env: "dict[str, str]") -> "float | None":
    """Resolve the idle timeout: env override, 0 or negative disables."""
    raw = env.get(_PEP517_IDLE_TIMEOUT_ENV)
    if raw is None:
        return _PEP517_IDLE_TIMEOUT_DEFAULT
    try:
        value = float(raw)
    except ValueError:
        return _PEP517_IDLE_TIMEOUT_DEFAULT
    return None if value <= 0 else value


def _describe_pep517_exit(returncode: int) -> str:
    """Render an exit code, naming termination when that is what it is.

    soldr#2742: a build killed by an external harness surfaced through uv as
    ``Call to `soldr.build_editable` failed (exit code: 0xffffffff)`` with
    nothing to say the process had been *terminated* rather than having
    failed to compile. A reader cannot act on that: "killed by my hook's
    timeout" and "your code does not compile" need opposite responses.

    Two spellings, because the platforms disagree. POSIX reports a signalled
    child as a negative return code carrying the signal number. Windows has
    no signals here; ``TerminateProcess`` exit codes surface as large
    unsigned values, of which ``0xffffffff`` is the one this issue observed.
    Neither is distinguishable from a compiler exit code by magnitude alone,
    so both are named explicitly.
    """
    if returncode < 0:
        name = _signal_name(-returncode)
        return f"terminated by {name} (exit code {returncode})"
    if returncode >= 0xC0000000 or returncode == 0xFFFFFFFF:
        return (
            f"terminated (exit code {returncode} / 0x{returncode:08x}) -- "
            "an exit code in this range is a Windows termination or fault "
            "status, not a compiler exit code"
        )
    return f"exit code {returncode}"


def _signal_name(signum: int) -> str:
    try:
        return signal.Signals(signum).name
    except (ValueError, AttributeError):
        return f"signal {signum}"


_COMPILE_REPLY_TIMEOUT_ENV = "SOLDR_COMPILE_REPLY_TIMEOUT_SECS"

# Mirrors the Rust-side backstop documented in docs/DAEMON_TIMEOUTS.md. Only
# used to render advice; soldr-cli owns the real default.
_COMPILE_REPLY_TIMEOUT_DEFAULT_SECS = 1800

_PEP517_TERMINATED_HINT = (
    "soldr: the build process was terminated rather than failing on its own."
    " Something outside soldr stopped it -- a harness or hook timeout, a"
    " Ctrl-C, or the OOM killer. Diagnostics above (if any) are from before"
    " that point, so a queued-daemon warning there is the last known state,"
    " not the cause of this exit. To make soldr give up first and explain"
    " itself, set SOLDR_COMPILE_REPLY_TIMEOUT_SECS below the caller's"
    " timeout.\n"
)


def _effective_compile_reply_timeout(env: "dict[str, str]") -> "int | None":
    """The compile-reply backstop this build ran under, for advice only.

    ``None`` when the caller set something unparseable -- soldr-cli falls
    back to its documented default there, but saying so from here would be
    asserting behaviour this module does not own.
    """
    raw = env.get(_COMPILE_REPLY_TIMEOUT_ENV, "").strip()
    if not raw:
        return _COMPILE_REPLY_TIMEOUT_DEFAULT_SECS
    try:
        parsed = int(raw)
    except ValueError:
        return None
    return parsed if parsed > 0 else None


def _pep517_terminated_hint(env: "dict[str, str]") -> str:
    """The termination hint, naming the deadline the reader has to beat.

    soldr#2742: the advice was "set SOLDR_COMPILE_REPLY_TIMEOUT_SECS below
    the caller's timeout", which is only actionable if you know what it is
    now. The surprising part is that the default is thirty minutes, so a
    caller with any shorter budget is guaranteed to lose the race and see a
    bare kill instead of soldr's own diagnosis.
    """
    effective = _effective_compile_reply_timeout(env)
    if effective is None:
        return _PEP517_TERMINATED_HINT
    return _PEP517_TERMINATED_HINT.replace(
        "set SOLDR_COMPILE_REPLY_TIMEOUT_SECS below the caller's timeout.",
        f"set SOLDR_COMPILE_REPLY_TIMEOUT_SECS (currently {effective}s) below"
        " the caller's timeout.",
    )


def _pep517_exit_was_termination(returncode: int) -> bool:
    """True when the child was killed rather than exiting on its own."""
    return returncode < 0 or returncode >= 0xC0000000 or returncode == 0xFFFFFFFF


# stringly: edge
def _backend_termination_signals() -> "list[int]":
    """Signals a harness sends before resorting to an uncatchable kill.

    SIGTERM is the POSIX convention. SIGBREAK is its Windows counterpart --
    Ctrl-Break, which is what a Windows harness typically sends first.
    SIGINT covers a Ctrl-C delivered to us rather than to the child.
    """
    found: list[int] = [signal.SIGTERM]
    if sys.platform == "win32":
        found.append(signal.SIGBREAK)
    found.append(signal.SIGINT)
    return found


def _backend_termination_message(
    signum: int, cmd: "list[str]", env: "dict[str, str]", elapsed: float
) -> str:
    """What we print when the backend itself is signalled.

    Split out from the handler so it can be asserted on directly: the
    handler's last act is to re-raise the signal, so a test cannot call it
    and live to inspect the result.
    """
    return (
        f"\nsoldr: terminated by {_signal_name(signum)} after "
        f"{elapsed:.0f}s while running `{' '.join(cmd)}`.\n"
        + _pep517_terminated_hint(env)
    )


@contextmanager
def _explain_backend_termination(
    cmd: "list[str]",
    env: "dict[str, str]",
    started_at: float,
    *,
    install_signal: "_deps_types.InstallSignal",
) -> Generator[None, None, None]:
    """Say why we died when *we* are signalled, not just when the child is.

    soldr#2744 named a terminated **child**. This is the other half of
    soldr#2742: the backend process itself being killed by whatever invoked
    it, which is what produced the reported bare ``exit code: 0xffffffff``.
    uv only ever sees our exit status, so a silent death is a number, and a
    number is not a diagnosis.

    This deliberately does **not** pre-empt the kill by shortening any
    deadline -- shortening the per-unit compile budget would fail builds that
    are merely large. It only makes the kill self-describing.

    Its limit is worth stating plainly: a hard ``TerminateProcess`` on
    Windows, or ``SIGKILL``, cannot be caught by anyone, so this helps only
    when the harness signals first. Harnesses that escalate straight to an
    uncatchable kill are unchanged, and for those the hint's advice to lower
    ``SOLDR_COMPILE_REPLY_TIMEOUT_SECS`` remains the only route.
    """
    previous: "list[tuple[int, Any]]" = []
    reported = threading.Event()

    def _report(signum: int, _frame: Optional[FrameType]) -> None:
        # Signals coalesce badly: a harness often sends SIGTERM then SIGKILL,
        # and re-entering here would interleave two copies of the message.
        if not reported.is_set():
            reported.set()
            _write_pep517_text(
                sys.stderr,
                _backend_termination_message(
                    signum, cmd, env, time.perf_counter() - started_at
                ),
            )
            try:
                sys.stderr.flush()
            except (ValueError, OSError):
                pass
        # Restore the default disposition and re-raise, so our exit status
        # still reports the signal. Reporting must not change what the
        # caller observes -- only explain it.
        try:
            install_signal(signum, signal.SIG_DFL)
            os.kill(os.getpid(), signum)
        except (OSError, ValueError, RuntimeError):
            os._exit(1)  # pylint: disable=protected-access

    for number in _backend_termination_signals():
        try:
            previous.append((number, install_signal(number, _report)))
        except (ValueError, OSError, RuntimeError):
            # Not the main thread, or the platform refuses this signal.
            # A missing diagnostic must never break a working build.
            continue
    try:
        yield
    finally:
        for number, handler in previous:
            try:
                install_signal(number, handler)
            except (ValueError, OSError, RuntimeError):
                pass


class _EncodingStream(Protocol):
    """Static shape of a stream that names its text encoding (``None``: none)."""

    @property
    def encoding(self) -> "str | None": ...


class _TerminalStream(Protocol):
    """Static shape of a stream that can say whether it is a terminal."""

    def isatty(self) -> bool: ...


def _declared_encoding(stream: "_EncodingStream | None") -> "str | None":
    """The stream's encoding; None when it names none, or has no such attribute.

    A wrapper that forwards attributes reaches ``encoding`` through
    ``__getattr__``, so the attribute is read, not looked up by type.
    """
    if stream is None:
        return None
    try:
        return stream.encoding
    except AttributeError:
        return None


def _stream_is_tty(stream: "_TerminalStream | None") -> bool:
    """Whether ``stream`` is a terminal.

    ``sys.stdout`` and ``sys.stderr`` are None under pythonw.exe, and a host may
    replace them with a stream that has no ``isatty``; neither is a terminal.
    An AttributeError raised inside a real ``isatty()`` still propagates.
    """
    if stream is None:
        return False
    try:
        isatty = stream.isatty
    except AttributeError:
        return False
    return isatty()


def _write_pep517_text(sink: TextIO, text: str) -> None:
    """Write decoded child text using the parent stream's encoding."""
    if not text:
        return
    try:
        sink.write(text)
    except UnicodeEncodeError:
        encoding = _declared_encoding(sink) or "ascii"
        safe = text.encode(encoding, errors="backslashreplace").decode(encoding)
        sink.write(safe)
    sink.flush()


# soldr#1802 §4: the Python half of per-line elapsed-second stamping. The Rust
# front door (`cargo_front_door/timestamp_tee.rs`) already stamps cargo's
# output; this mirrors it exactly for the PEP 517 relay so pip/uv build logs
# carry the same `  12.34 ` prefixes. The env var, the default (on for non-TTY,
# off for a terminal), the CRLF-stamps-once rule, and the `{:>8.2}` format are
# all kept identical to the Rust side on purpose — two formats would defeat the
# "same format" acceptance criterion.
_TIMESTAMP_LINES_ENV_VAR = "SOLDR_TIMESTAMP_LINES"


def _should_timestamp_pep517(env_value: "str | None", is_terminal: bool) -> bool:
    """Mirror of Rust ``timestamp_tee::should_timestamp``.

    Default is on for a non-TTY sink (a CI/pip log read after the fact, where
    "which line cost 40s" is the whole question) and off for an interactive
    terminal (which already shows progress live). ``SOLDR_TIMESTAMP_LINES``
    overrides both directions.
    """
    if env_value is not None:
        if _env.flag_value(env_value):
            return True
        if _env.is_off_value(env_value):
            return False
    return not is_terminal


def _pep517_epoch_anchor_wanted(github_actions: str | None) -> bool:
    """Mirror of the Rust ``epoch_anchor_wanted``: skip the ``# t0=`` anchor
    where the runner already stamps every line."""
    return not (github_actions or "").strip()


def _pep517_epoch_anchor_line(now_unix_ms: int) -> str:
    """One `# t0=<epoch-seconds>` line so absolute times are derivable.

    Byte-identical to Rust ``timestamp_tee::epoch_anchor_line``.
    """
    return f"# t0={now_unix_ms // 1000}.{now_unix_ms % 1000:03d}\n"


class _LineStamper:
    """Insert an elapsed-seconds prefix at each line start, color-preserving.

    Port of Rust ``TimestampedTee``: the prefix is plain text inserted only at
    column 0, so ANSI escapes inside a line pass through untouched. Both ``\\n``
    and ``\\r`` start a new line, so cargo's ``\\r`` progress redraws are stamped;
    a CRLF pair stamps once, not twice. State is per-stream (one instance per
    relay thread), matching the Rust design where stdout and stderr each own a
    tee.
    """

    def __init__(self, t0: float) -> None:
        self._t0 = t0
        self._at_line_start = True
        self._last_was_cr = False

    def _prefix(self) -> str:
        return f"{time.monotonic() - self._t0:>8.2f} "

    def stamp(self, text: str) -> str:
        if not text:
            return text
        out: list[str] = []
        for ch in text:
            is_lf = ch == "\n"
            is_cr = ch == "\r"
            # A CRLF pair is one terminator: the CR already set the flag, and
            # the newline must not draw a second prefix on the way to the same
            # new line.
            if self._at_line_start and not (is_lf and self._last_was_cr):
                out.append(self._prefix())
            out.append(ch)
            self._at_line_start = is_lf or is_cr
            self._last_was_cr = is_cr
        return "".join(out)


# Cargo prints the *entire* compiler invocation on its "process didn't exit
# successfully" line. That is thousands of characters (soldr#1878): it buries
# the real error and, when the byte-bounded failure tail slices through it,
# leaves a fragment starting mid-flag (`--crate-type lib --emit=dep-inf`). We
# keep the program + crate name and elide the flags.
_PROCESS_FAILED_RE = re.compile(
    r"^(?P<prefix>.*process didn't exit successfully:\s*)`(?P<cmd>.*)`(?P<suffix>.*)$"
)
# A single non-diagnostic line longer than this is truncated so no one line
# (e.g. a tail fragment of a compiler command) can dominate the excerpt.
_EXCERPT_LINE_CAP = 400


def _collapse_process_command(line: str) -> str:
    """Shorten Cargo's ``process didn't exit successfully: `<huge cmd>``` line.

    Keeps the program and ``--crate-name`` so the invocation is still
    identifiable, replaces the flag list with an ``(N args elided)`` note, and
    preserves the trailing ``(exit code: N)``. Returns the line unchanged when
    it does not match or the command is already short.
    """
    match = _PROCESS_FAILED_RE.match(line)
    if match is None:
        return line
    cmd = match.group("cmd")
    if len(cmd) <= 200:
        return line
    tokens = cmd.split()
    program = tokens[0] if tokens else "?"
    crate = ""
    for index, token in enumerate(tokens):
        if token == "--crate-name" and index + 1 < len(tokens):
            crate = f" --crate-name {tokens[index + 1]}"
            break
        if token.startswith("--crate-name="):
            crate = f" {token}"
            break
    elided = max(len(tokens) - 1, 0)
    return f"{match.group('prefix')}`{program}{crate} … ({elided} args elided)`{match.group('suffix')}"


def _cap_excerpt_line(line: str) -> str:
    """Bound one non-diagnostic line so a stray long fragment cannot swamp
    the excerpt. Compiler diagnostics are rendered separately and never
    reach here, so this only trims Cargo's own bookkeeping lines."""
    if len(line) <= _EXCERPT_LINE_CAP:
        return line
    return f"{line[:_EXCERPT_LINE_CAP].rstrip()} … (line truncated)"


# stringly: edge
def _rendered_compiler_message(compact: str) -> Optional[str]:
    """Return rendered rustc text from a Cargo JSON compiler-message line."""
    try:
        cargo_message: object = json.loads(compact)
    except json.JSONDecodeError:
        return None
    if not isinstance(cargo_message, dict):
        return None
    msg_map = cast("dict[str, object]", cargo_message)
    if msg_map.get("reason") != "compiler-message":
        return None
    message = msg_map.get("message")
    rendered = (
        cast("dict[str, object]", message).get("rendered")
        if isinstance(message, dict)
        else None
    )
    return rendered if isinstance(rendered, str) else None


def _pep517_failure_excerpt(stdout_tail: str, stderr_tail: str) -> str:
    """Return a bounded error-focused excerpt without Cargo progress redraws."""
    raw = f"{stderr_tail}\n{stdout_tail}"
    lines: list[str] = []
    for line in raw.replace("\r", "\n").splitlines():
        stripped = _ANSI_ESCAPE_RE.sub("", line).rstrip()
        compact = stripped.lstrip()
        if not compact or compact.startswith("Building ["):
            continue
        if compact.startswith("{"):
            rendered = _rendered_compiler_message(compact)
            if rendered is not None:
                lines.extend(
                    _ANSI_ESCAPE_RE.sub("", item).rstrip()
                    for item in rendered.replace("\r", "\n").splitlines()
                    if item.strip()
                )
            continue
        # Not a rendered compiler diagnostic -- Cargo's own bookkeeping. Elide
        # the giant invocation on the "process didn't exit successfully" line
        # and cap any other over-long line so the real error stays visible
        # (soldr#1878).
        lines.append(_cap_excerpt_line(_collapse_process_command(stripped)))

    if not lines:
        return ""

    markers = (
        "error",
        "fatal:",
        "caused by:",
        "failed",
        "could not compile",
        "linking with",
    )
    window = lines[-80:]
    marker_indexes = [
        index
        for index, line in enumerate(window)
        if line.lstrip().lower().startswith(markers)
    ]
    if marker_indexes:
        window = window[marker_indexes[0] :]
    else:
        window = window[-20:]
    return "\n".join(window)


def _pep517_failure_payload(
    excerpt: str, log_path: "Path | None", relays_complete: bool
) -> str:
    """What travels *with* the exception, not just to our stderr.

    soldr#1999 rule 2. The diagnostics were being written to stderr and then
    dropped at the exception boundary, so a consumer rendering from the
    exception saw an exit code and nothing else. Everything a reader needs to
    start in the right place goes here too.
    """
    parts: list[str] = []
    if excerpt:
        parts.append(excerpt)
    else:
        parts.append(
            "soldr: the PEP 517 build produced no diagnostics before failing (soldr#1878)."
        )
    if log_path is not None:
        qualifier = "full" if relays_complete else "possibly incomplete"
        parts.append(f"soldr: {qualifier} PEP 517 build log: {log_path}")
    return "\n".join(parts)


def _pep517_failure_message(exc: "subprocess.CalledProcessError") -> str:
    """The text a failing PEP 517 hook ends with (soldr#3401): the payload the
    streaming layer built (named cause, log path) plus the child's exit status."""
    payload = exc.output if isinstance(exc.output, str) and exc.output else ""
    header = f"soldr: the PEP 517 build failed (exit status {exc.returncode})."
    return f"{header}\n{payload}" if payload else header


def _open_pep517_log(
    cmd: "list[str]", env: "dict[str, str]"
) -> "tuple[Path | None, BinaryIO | None]":
    """Open a unique full-output log without making logging build-critical."""
    root = env.get("SOLDR_CACHE_DIR", "").strip()
    if not root:
        return None, None
    directory = Path(root).expanduser() / "logs" / "pep517"
    filename = f"build-{time.strftime('%Y%m%d-%H%M%S', time.gmtime())}-{os.getpid()}-{time.time_ns()}.log"
    path = directory / filename
    try:
        directory.mkdir(parents=True, exist_ok=True)
        log = path.open("xb")
        log.write(
            (f"command: {json.dumps(cmd, ensure_ascii=False)}\n\n").encode("utf-8")
        )
    except OSError:
        return None, None
    return path, log


def _close_pep517_log(log: "BinaryIO | None") -> None:
    if log is None:
        return
    try:
        log.close()
    except OSError:
        pass


def _discard_pep517_log(path: "Path | None") -> None:
    if path is None:
        return
    try:
        path.unlink()
    except OSError:
        pass


def _run_pep517_streaming(cmd: "list[str]", env: "dict[str, str]") -> None:  # noqa: C901
    """Run the maturin child, relaying output live, killing only on silence.

    Both child streams are piped unbuffered and relayed chunk-by-chunk to
    our own stdout/stderr with an immediate flush, so pip/uv users watch
    the build stream in real time (no collect-then-dump). Every chunk
    resets the idle deadline. Raises ``subprocess.TimeoutExpired`` only
    after ``_pep517_idle_timeout`` seconds with zero output, and
    ``subprocess.CalledProcessError`` on a nonzero exit, matching the
    contract callers relied on from ``check_call``.
    """
    idle_timeout = _pep517_idle_timeout(env)
    # TTY progress redraws become hundreds of near-identical lines after pip
    # captures them. Cargo's normal "Compiling ..." events still reset the
    # watchdog, whose 30-minute default also covers a legitimately silent
    # link. Respect explicit caller overrides.
    defaults = {
        EnvKey.CARGO_TERM_PROGRESS_WHEN: "never",
        EnvKey.CARGO_TERM_COLOR: "never",
        EnvKey.NO_COLOR: "1",
    }
    # soldr#1802: the child is soldr, whose Rust front door also stamps. We
    # stamp the relay here, so the child must not — force its stamping off to
    # avoid a doubled `  0.12   1.34 ` prefix. A caller who set it explicitly
    # still wins for their own shell; this only governs the child we spawn.
    child_env = _env.child_env(
        env,
        values={
            **{key: value for key, value in defaults.items() if key.value not in env},
            EnvKey.SOLDR_TIMESTAMP_LINES: "0",
        },
    )
    tails = {"stdout": "", "stderr": ""}
    stdout_sink = sys.stdout
    stderr_sink = sys.stderr
    log_path, log = _open_pep517_log(cmd, child_env)

    # soldr#1802 §4: anchor once at relay start so every prefix is elapsed
    # seconds from the same t0, and stamp each stream independently (per-stream
    # line state, exactly like the Rust tees). Gate per sink so a redirected
    # stderr still gets stamps even when stdout is an interactive terminal. The
    # env override read here is the *caller's* value, captured before we forced
    # the child's to "0" above.
    stamp_t0 = time.monotonic()
    ts_override = env.get(_TIMESTAMP_LINES_ENV_VAR)

    def _stamper_for(sink: TextIO) -> "_LineStamper | None":
        is_tty = _stream_is_tty(sink)
        if not _should_timestamp_pep517(ts_override, is_tty):
            return None
        return _LineStamper(stamp_t0)

    stampers = {
        "stdout": _stamper_for(stdout_sink),
        "stderr": _stamper_for(stderr_sink),
    }
    if stampers["stderr"] is not None and _pep517_epoch_anchor_wanted(
        _env.get(EnvKey.GITHUB_ACTIONS)
    ):
        try:
            _write_pep517_text(
                stderr_sink, _pep517_epoch_anchor_line(int(time.time() * 1000))
            )
        except OSError:
            pass

    stdout_decoder = codecs.getincrementaldecoder("utf-8")(errors="replace")
    stderr_decoder = codecs.getincrementaldecoder("utf-8")(errors="replace")

    def emit(is_stdout: bool, text: str, raw: bytes = b"") -> None:
        # The log and failure tails must see UNSTAMPED bytes: they feed
        # the diagnostic scanner and the archived build log, which must
        # not gain prefixes (soldr#1802 acceptance: parsers see raw).
        if log is not None and raw:
            try:
                log.write(raw)
            except OSError:
                pass
        tail_name = "stdout" if is_stdout else "stderr"
        tails[tail_name] = (tails[tail_name] + text)[-_PEP517_FAILURE_TAIL_CHARS:]
        stamper = stampers[tail_name]
        sink = stdout_sink if is_stdout else stderr_sink
        _write_pep517_text(sink, stamper.stamp(text) if stamper else text)

    def on_stdout(raw: bytes) -> None:
        emit(True, stdout_decoder.decode(raw), raw)

    def on_stderr(raw: bytes) -> None:
        emit(False, stderr_decoder.decode(raw), raw)

    client_mod = _sibling_module("_soldr_client")
    import asyncio  # pylint: disable=import-outside-toplevel

    try:
        relay_result = asyncio.run(
            client_mod.stream_command_relay_async(
                cmd,
                env=child_env,
                idle_timeout=idle_timeout,
                on_stdout=on_stdout,
                on_stderr=on_stderr,
            )
        )
        if not relay_result.timed_out and relay_result.relay_error is None:
            for is_stdout, decoder in (
                (True, stdout_decoder),
                (False, stderr_decoder),
            ):
                flushed = decoder.decode(b"", final=True)
                if flushed:
                    emit(is_stdout, flushed)
    finally:
        _close_pep517_log(log)

    timed_out: bool = relay_result.timed_out
    relay_error: "Exception | None" = relay_result.relay_error
    relays_complete: bool = relay_result.relays_complete
    returncode: "int | None" = relay_result.returncode
    if timed_out:
        assert idle_timeout is not None
        qualifier = "full " if relays_complete else "possibly incomplete "
        detail = (
            f"\nsoldr: {qualifier}PEP 517 build log: {log_path}\n" if log_path else ""
        )
        _write_pep517_text(stderr_sink, detail)
        raise subprocess.TimeoutExpired(cmd, idle_timeout)
    if relay_error is not None:
        detail = (
            f"; possibly incomplete PEP 517 build log: {log_path}" if log_path else ""
        )
        raise RuntimeError(
            f"soldr PEP 517 output relay failed{detail}"
        ) from relay_error
    assert returncode is not None
    if returncode != 0:
        excerpt = _pep517_failure_excerpt(tails["stdout"], tails["stderr"])
        summary = f"\nsoldr: PEP 517 build failed ({_describe_pep517_exit(returncode)})"
        if excerpt:
            summary += f"; relevant diagnostics:\n{excerpt}\n"
        else:
            # soldr#1878's exact signature: a non-zero exit with nothing to
            # show. Saying "no diagnostics" out loud is the difference between
            # a reader concluding their code is broken and knowing the build
            # died before it could explain itself.
            summary += (
                " and produced no diagnostics at all -- the build failed before"
                " it could explain why (soldr#1878).\n"
            )
        # Applies whether or not there were diagnostics: a build killed
        # mid-compile usually HAS output, and that output is the last
        # known state rather than the cause (soldr#2742).
        if _pep517_exit_was_termination(returncode):
            summary += _pep517_terminated_hint(env)
        if log_path is not None:
            qualifier = "full " if relays_complete else "possibly incomplete "
            summary += f"soldr: {qualifier}PEP 517 build log: {log_path}\n"
        _write_pep517_text(stderr_sink, summary)
        # soldr#1999 rule 2: no layer may replace a specific error with a
        # generic one. `CalledProcessError` was raised bare, so its `.output`
        # and `.stderr` were None -- everything above went to our stderr and
        # nothing travelled with the exception. A caller that renders from the
        # exception (pip and uv both do) therefore reported the build as
        # having produced nothing, discarding a diagnosis soldr already held.
        raise subprocess.CalledProcessError(
            returncode,
            cmd,
            output=_pep517_failure_payload(excerpt, log_path, relays_complete),
            stderr=excerpt or None,
        )
    _discard_pep517_log(log_path)


def _default_pep517_deps() -> "_deps_types.Pep517Deps":
    """The real collaborators. Built per hook call, so nothing is module state."""
    deps_cls = cast(
        "type[_deps_types.Pep517Deps]", _sibling_module("_pep517_deps").Pep517Deps
    )
    bundle_bins = _sibling_module("_bundle_bins")
    return deps_cls(
        prep_env=_prep_env,
        query_soldr_root=_query_soldr_root,
        make_soldr_client=_make_soldr_client,
        hold_build_lease=_hold_build_lease,
        run_streaming=_run_pep517_streaming,
        quiet_tty_echo=_sibling_module("_tty_quiet").quiet_tty_echo,
        install_signal=signal.signal,
        clock=time.perf_counter,
        build_bundle_bin=bundle_bins.build_bundle_bin,
        host_platform=bundle_bins.HostPlatform.current,
    )


def _maturin_pep517(
    subcommand: str,
    *args: str,
    build_label: "str | None" = None,
    config_settings: _ConfigSettings = None,
    editable: bool = False,
    deps: "_deps_types.Pep517Deps",
) -> None:
    env = deps.prep_env(
        config_settings,
        editable=editable,
        query_soldr_root=deps.query_soldr_root,
    )
    mode = _stats_mode(env)
    started_at = deps.clock()
    session_id = (
        _session_start(env, deps=deps)
        if build_label and mode is not _StatsMode.OFF
        else None
    )
    if session_id is not None:
        env["ZCCACHE_SESSION_ID"] = session_id
    manifest_mod = _sibling_module("_soldr_manifest")
    request = manifest_mod.MaturinPep517Request.from_hook_args(subcommand, args)
    cmd = list(manifest_mod.SoldrManifest().render(request).argv)
    try:
        # soldr#2742: names a terminated *backend* (uv's bare 0xffffffff).
        with _explain_backend_termination(
            cmd, env, started_at, install_signal=deps.install_signal
        ):
            with deps.quiet_tty_echo():
                deps.run_streaming(cmd, env=_env.child_env(env))
    except subprocess.TimeoutExpired as exc:
        if session_id is not None:
            _session_end_stats(env, session_id, deps=deps)
        idle = _pep517_idle_timeout(env)
        raise RuntimeError(
            f"soldr maturin pep517 produced no output for {idle:.0f}s and was "
            "killed. A build that is still printing is never killed, so this "
            "usually means the toolchain is genuinely wedged - try "
            "`soldr status` to inspect the zccache daemon. Set "
            f"{_PEP517_IDLE_TIMEOUT_ENV}=<secs> to adjust (0 disables)."
        ) from exc
    except subprocess.CalledProcessError as exc:
        if session_id is not None:
            _session_end_stats(env, session_id, deps=deps)
        # soldr#3401: the build already relayed its diagnosis to stderr. Ending
        # the hook with a bare exception makes the frontend print a Python
        # traceback that buries the one line that matters. `SystemExit` with a
        # message prints just the message and exits 1; pyproject-hooks does not
        # catch it, and pip and uv show the hook's stderr. The payload keeps the
        # named cause and the full-log path (soldr#1999 rule 2).
        raise SystemExit(_pep517_failure_message(exc)) from None
    except Exception:
        if session_id is not None:
            _session_end_stats(env, session_id, deps=deps)
        raise
    if build_label:
        _emit_build_stats(
            env,
            session_id,
            deps.clock() - started_at,
            build_label,
            deps=deps,
        )


def _selected_soldr_root(
    environment: "Mapping[str, str]",
    *,
    query_soldr_root: "_deps_types.QuerySoldrRoot",
) -> Path:
    """Ask the selected soldr binary for its root.

    Every build defaults to ``~/.soldr`` (daemon generations are isolated by
    image hash); querying the executable on PATH keeps the Python backend
    aligned with the exact binary it will invoke, including any
    ``SOLDR_CACHE_DIR`` it honours, without duplicating Rust's root policy.
    """
    explicit = environment.get("SOLDR_CACHE_DIR", "").strip()
    if explicit:
        return Path(explicit).expanduser()
    queried = query_soldr_root(environment)
    if queried is not None:
        return queried
    # Compatibility fallback for an older soldr binary whose version payload
    # predates `root_dir`. Such released binaries use the production root.
    return Path.home() / ".soldr"


def _query_soldr_root(
    environment: "Mapping[str, str]",
    *,
    make_soldr_client: "_deps_types.MakeSoldrClient" = _make_soldr_client,
) -> "Path | None":
    # `status --json` has carried root_dir longer than `version --json`, so it
    # is a compatibility fallback for older development binaries. Neither
    # command starts a daemon.
    # One build hook prepares the environment several times while checking,
    # restoring, and storing the wheel cache. On Windows each CLI probe costs
    # hundreds of milliseconds even when Cargo has no work, so cache successful
    # answers for the lifetime of this short-lived backend process.
    key = (
        environment.get("PATH", ""),
        environment.get("PATHEXT", ""),
        environment.get("HOME", ""),
        environment.get("USERPROFILE", ""),
        environment.get("SOLDR_CACHE_DIR", ""),
        os.getcwd(),
    )
    with _SOLDR_ROOT_CACHE_LOCK:
        cached = _SOLDR_ROOT_CACHE.get(key)
        if cached is not None:
            return cached
        import asyncio  # pylint: disable=import-outside-toplevel

        selected = asyncio.run(
            make_soldr_client().query_root_dir(env=_env.child_env(environment))
        )
        if selected is not None:
            _SOLDR_ROOT_CACHE[key] = selected
            return selected
    return None


def _wheel_cache_root(
    environment: "Mapping[str, str]",
    *,
    query_soldr_root: "_deps_types.QuerySoldrRoot",
) -> Path:
    return _selected_soldr_root(environment, query_soldr_root=query_soldr_root)


def _hash_metadata_tree(
    hasher: _Hasher,
    root: Path,
    label: str,
    ignored_directories: "set[str] | None" = None,
) -> None:
    """Hash paths plus metadata without reading staged native artifacts."""
    try:
        root = root.resolve()
    except OSError:
        return
    if not root.is_dir():
        _hash_identity_field(hasher, label, b"missing")
        return
    ignored = _WHEEL_CACHE_IGNORED_DIRECTORIES | (ignored_directories or set())

    for directory, directories, files in os.walk(root):
        current = Path(directory)
        try:
            current_relative = current.relative_to(root)
        except ValueError:
            current_relative = Path()
        directories[:] = sorted(
            item
            for item in directories
            if item not in ignored
            and not item.endswith(_WHEEL_CACHE_IGNORED_DIRECTORY_SUFFIXES)
            and (current_relative / item).as_posix()
            not in _WHEEL_CACHE_IGNORED_RELATIVE_DIRECTORIES
        )
        for filename in sorted(files):
            path = current / filename
            try:
                relative = path.relative_to(root).as_posix()
                stat = path.stat()
            except OSError:
                continue
            if not path.is_file():
                continue
            _hash_identity_field(
                hasher,
                f"{label}/{relative}",
                f"{stat.st_size}:{stat.st_mtime_ns}".encode(),
            )


def _hash_metadata_directory(
    hasher: _Hasher, metadata_directory: Optional[str]
) -> None:
    """Hash PEP 517 prepared metadata by content, not its temporary path."""
    if not metadata_directory:
        _hash_identity_field(hasher, "metadata", b"none")
        return
    root = Path(metadata_directory)
    if not root.is_dir():
        _hash_identity_field(hasher, "metadata", b"missing")
        return
    for directory, directories, files in os.walk(root):
        # setuptools leaves a regenerated ``*.egg-info`` tree beside the
        # PEP 517 ``*.dist-info`` result.  It is build bookkeeping rather
        # than hook metadata, and its SOURCES.txt changes after a first build.
        directories[:] = sorted(
            item for item in directories if not item.endswith(".egg-info")
        )
        current = Path(directory)
        for filename in sorted(files):
            path = current / filename
            try:
                relative = path.relative_to(root).as_posix()
                contents = path.read_bytes()
            except OSError:
                continue
            _hash_identity_field(hasher, f"metadata/{relative}", contents)


def _delegate_backend_stamp() -> str:
    """Return a version marker without baking an isolated-env path into a key."""
    name = _delegate_backend_name()
    if not name:
        return "maturin"
    module_name = name.partition(":")[0]
    package = module_name.split(".", 1)[0]
    try:
        # pylint: disable=import-outside-toplevel  # guarded by the except
        from importlib import metadata
    except ImportError:
        return name

    try:
        versions = metadata.packages_distributions().get(package, [])
        return (
            ";".join(
                f"{distribution}={metadata.version(distribution)}"
                for distribution in sorted(versions)
            )
            or name
        )
    except metadata.PackageNotFoundError:
        return name


def _wheel_cache_context(
    kind: _WheelKind,
    config_settings: _ConfigSettings,
    metadata_directory: Optional[str],
    *,
    deps: "_deps_types.Pep517Deps",
) -> "tuple[Path, str] | None":
    environment = deps.prep_env(
        config_settings,
        editable=kind is _WheelKind.EDITABLE,
        query_soldr_root=deps.query_soldr_root,
    )
    cache_knob = environment.get(_WHEEL_CACHE_ENV)
    if cache_knob is not None and cache_knob.strip().lower() in _DISABLE_PROFILE_VALUES:
        return None

    kind_wire = _wheel_kind_wire(kind)
    hasher = hashlib.sha256()
    _hash_identity_field(hasher, "schema", _WHEEL_CACHE_SCHEMA)
    _hash_identity_field(hasher, "kind", kind_wire.encode())
    _hash_identity_field(
        hasher,
        "config-settings",
        json.dumps(config_settings or {}, sort_keys=True, default=str).encode(),
    )
    _hash_identity_field(hasher, "backend", _delegate_backend_stamp().encode())
    _hash_identity_field(
        hasher,
        "python",
        f"{sys.implementation.name}:{sys.version_info[:2]}:{sysconfig.get_platform()}".encode(),
    )
    for name, value in sorted(environment.items()):
        if name.startswith(
            ("CARGO_", "MATURIN_", "PYO3_", "RUST", "SOLDR_")
        ) or name in {
            "AR",
            "CC",
            "CXX",
            "MACOSX_DEPLOYMENT_TARGET",
            "SDKROOT",
            "SOURCE_DATE_EPOCH",
        }:
            _hash_identity_field(hasher, f"environment/{name}", value.encode())
    root = _project_root()
    ignored_directories: set[str] = set()
    try:
        relative_cache_root = (
            (
                _wheel_cache_root(environment, query_soldr_root=deps.query_soldr_root)
                / "pep517"
            )
            .resolve()
            .relative_to(root.resolve())
        )
        if relative_cache_root.parts:
            ignored_directories.add(relative_cache_root.parts[0])
    except (OSError, ValueError):
        pass
    _hash_metadata_tree(hasher, root, "source", ignored_directories)
    _hash_metadata_directory(hasher, metadata_directory)
    return (
        _wheel_cache_root(environment, query_soldr_root=deps.query_soldr_root)
        / "pep517"
        / "wheels"
        / _project_build_identity(environment)
        / kind_wire,
        hasher.hexdigest(),
    )


def _wheel_cache_restore(
    context: "tuple[Path, str] | None", wheel_directory: str
) -> Optional[str]:
    if context is None:
        return None
    directory, fingerprint = context
    try:
        manifest = json.loads((directory / "manifest.json").read_text(encoding="utf-8"))
        filename = manifest["filename"]
        artifact_name = manifest["artifact"]
        artifact = directory / artifact_name
    except (KeyError, OSError, TypeError, ValueError):
        return None
    if (
        manifest.get("schema") != 1
        or manifest.get("fingerprint") != fingerprint
        or not isinstance(filename, str)
        or Path(filename).name != filename
        or not filename.endswith(".whl")
        or not isinstance(artifact_name, str)
        or Path(artifact_name).name != artifact_name
        or not artifact.is_file()
    ):
        return None
    destination = Path(wheel_directory) / filename
    try:
        destination.unlink(missing_ok=True)
        os.link(artifact, destination)
    except OSError:
        try:
            shutil.copy2(artifact, destination)
        except OSError:
            return None
    return filename


def _wheel_cache_store(
    context: "tuple[Path, str] | None", wheel_directory: str, filename: str
) -> None:
    if (
        context is None
        or Path(filename).name != filename
        or not filename.endswith(".whl")
    ):
        return
    source = Path(wheel_directory) / filename
    if not source.is_file():
        return
    directory, fingerprint = context
    artifact_name = f"{fingerprint}.whl"
    artifact = directory / artifact_name
    temporary = directory / f".{artifact_name}.{os.getpid()}.tmp"
    manifest = directory / "manifest.json"
    previous_artifact: Optional[str] = None
    try:
        directory.mkdir(parents=True, exist_ok=True)
        try:
            previous = json.loads(manifest.read_text(encoding="utf-8"))
            candidate = previous.get("artifact")
            if isinstance(candidate, str) and Path(candidate).name == candidate:
                previous_artifact = candidate
        except (OSError, TypeError, ValueError):
            pass
        temporary.unlink(missing_ok=True)
        try:
            os.link(source, temporary)
        except OSError:
            shutil.copy2(source, temporary)
        os.replace(temporary, artifact)
        manifest.write_text(
            json.dumps(
                {
                    "schema": 1,
                    "fingerprint": fingerprint,
                    "filename": filename,
                    "artifact": artifact_name,
                },
                sort_keys=True,
            ),
            encoding="utf-8",
        )
        if previous_artifact and previous_artifact != artifact_name:
            (directory / previous_artifact).unlink(missing_ok=True)
    except OSError:
        temporary.unlink(missing_ok=True)


def _wheel_cache_finish(
    kind: _WheelKind,
    wheel_directory: str,
    config_settings: _ConfigSettings,
    metadata_directory: Optional[str],
    filename: str,
    *,
    deps: "_deps_types.Pep517Deps",
) -> str:
    # Re-scan after a successful build: setuptools/fbuild can create or update
    # staged files during packaging, and the next invocation must observe them.
    context = _wheel_cache_context(kind, config_settings, metadata_directory, deps=deps)
    _wheel_cache_store(context, wheel_directory, filename)
    _emit_wheel_cache_event(kind, config_settings, "stored", context, deps=deps)
    return filename


def _emit_wheel_cache_event(
    kind: _WheelKind,
    config_settings: _ConfigSettings,
    state: str,
    context: "tuple[Path, str] | None",
    *,
    deps: "_deps_types.Pep517Deps",
) -> None:
    """Write cache-key diagnostics only when callers requested full stats."""
    env = deps.prep_env(
        config_settings,
        editable=kind is _WheelKind.EDITABLE,
        query_soldr_root=deps.query_soldr_root,
    )
    if _stats_mode(env) is not _StatsMode.FULL:
        return
    payload: dict[str, str] = {
        "wheel_cache": state,
        "kind": _wheel_kind_wire(kind),
    }
    if context is not None:
        payload["fingerprint"] = context[1]
    print(
        f"soldr PEP 517 detail: {json.dumps(payload, sort_keys=True)}", file=sys.stderr
    )


def _emit_wheel_cache_hit(
    kind: _WheelKind,
    config_settings: _ConfigSettings,
    elapsed_seconds: float,
    *,
    deps: "_deps_types.Pep517Deps",
) -> None:
    env = deps.prep_env(
        config_settings,
        editable=kind is _WheelKind.EDITABLE,
        query_soldr_root=deps.query_soldr_root,
    )
    mode = _stats_mode(env)
    if mode is _StatsMode.OFF:
        return
    label = _wheel_kind_label(kind)
    print(
        f"soldr PEP 517: reused cached {label} in {elapsed_seconds:.1f}s | wheel cache hit",
        file=sys.stderr,
    )
    if mode is _StatsMode.FULL:
        print(
            "soldr PEP 517 details: "
            + json.dumps(
                {"build_seconds": round(elapsed_seconds, 3), "wheel_cache": "hit"},
                sort_keys=True,
            ),
            file=sys.stderr,
        )


def _target_args(config_settings: _ConfigSettings) -> "list[str]":
    """Translate the highest-precedence PEP 517 target into maturin's flag."""
    if not config_settings:
        return []
    for key in ("--target", "target", "build-target"):
        value: object = config_settings.get(key)
        if isinstance(value, (list, tuple)):
            seq = cast("list[object] | tuple[object, ...]", value)
            value = seq[-1] if seq else None
        if value is not None and str(value).strip():
            return ["--target", str(value).strip()]
    return []


def _sibling_module(stem: str) -> Any:
    """Load a sibling helper such as ``_bundle_bins`` (soldr#3239). Tests load
    this file standalone, outside the ``soldr`` package, where a relative
    import cannot resolve, so fall back to loading it by path."""
    if __package__:
        return importlib.import_module(f"{__package__}.{stem}")
    name = f"_soldr{stem}"
    module = sys.modules.get(name)
    if module is None:
        spec = importlib.util.spec_from_file_location(
            name, Path(__file__).with_name(f"{stem}.py")
        )
        if spec is None or spec.loader is None:
            raise ImportError(f"cannot load soldr's {stem} helper")
        module = importlib.util.module_from_spec(spec)
        sys.modules[name] = module
        spec.loader.exec_module(module)
    return module


def _project_bundle_bins() -> "list[Any]":
    return _sibling_module("_bundle_bins").read_bundle_bins(
        _project_root() / "pyproject.toml"
    )


def _bundle_bin_profile_args(
    config_settings: _ConfigSettings, *, editable: bool
) -> "list[str]":
    """Pick the Cargo profile maturin used, so the bin matches the extension."""
    selected = _profile_args(config_settings, editable=editable)
    if selected:
        return selected
    options = _project_maturin_options()
    configured = options.get(
        "editable-profile" if editable else "profile"
    ) or options.get("profile")
    if configured:
        return ["--profile", configured]
    # maturin's own default: release wheels, dev editables.
    return [] if editable else ["--release"]


def _stage_bundle_bins(
    wheel_directory: str,
    filename: str,
    config_settings: _ConfigSettings,
    *,
    editable: bool,
    deps: "_deps_types.Pep517Deps",
) -> str:
    """Build `[tool.soldr.pep517] bundle-bins` and stage them into the wheel."""
    helper = _sibling_module("_bundle_bins")
    entries = _project_bundle_bins()
    if not entries:
        return filename
    env = deps.prep_env(
        config_settings,
        editable=editable,
        query_soldr_root=deps.query_soldr_root,
    )
    target_args = _target_args(config_settings)
    injected_pyo3_python = not target_args and "PYO3_PYTHON" not in env
    if injected_pyo3_python:
        # Same interpreter maturin was given, so PyO3's build script resolves
        # an identical configuration and Cargo reuses the extension's units.
        env["PYO3_PYTHON"] = sys.executable
    manifest = _project_maturin_options().get("manifest-path")
    manifest_path = _project_root() / manifest if manifest else None
    profile_args = _bundle_bin_profile_args(config_settings, editable=editable)

    def build(entry: Any) -> Path:
        command = helper.cargo_build_command(
            entry,
            manifest_path=manifest_path,
            profile_args=profile_args,
            target_args=target_args,
        )
        entry_env = env
        if injected_pyo3_python and helper.entry_target_args(
            entry, target_args, deps.host_platform()
        ):
            # A bin retargeted to musl is a cross build: the host interpreter
            # would make soldr treat PyO3 as caller-configured instead of
            # planning the abi3 no-Python build.
            entry_env = _env.child_env(env, remove=(EnvKey.PYO3_PYTHON,))
        with deps.hold_build_lease(entry_env):
            return deps.build_bundle_bin(entry, command, entry_env)

    added = helper.bundle_into_wheel(Path(wheel_directory, filename), entries, build)
    print(f"soldr PEP 517: bundled {', '.join(added)}", file=sys.stderr)
    return filename


def _newest_entry(directory: str, suffix: str, *, want_dir: bool) -> str:
    best_mtime = float("-inf")
    best_name: Optional[str] = None
    for name in os.listdir(directory):
        if not name.endswith(suffix):
            continue
        path = Path(directory, name)
        if (want_dir and not path.is_dir()) or (not want_dir and not path.is_file()):
            continue
        mtime = path.stat().st_mtime
        if best_name is None or (mtime, name) > (best_mtime, best_name):
            best_mtime = mtime
            best_name = name
    if best_name is None:
        kind = "directory" if want_dir else "file"
        raise RuntimeError(
            f"soldr build backend: no {suffix} {kind} produced in {directory}"
        )
    return best_name


# PEP 517 parameter names are API; frontends may call them by keyword.
# Each public hook builds the real collaborators and hands them to a `_hook_*`
# function, which is the one tests call with fakes.


def get_requires_for_build_wheel(config_settings: _ConfigSettings = None) -> list[str]:
    return _hook_get_requires(
        _default_pep517_deps(), _HookName.GET_REQUIRES_WHEEL, config_settings
    )


def get_requires_for_build_sdist(config_settings: _ConfigSettings = None) -> list[str]:
    return _hook_get_requires(
        _default_pep517_deps(), _HookName.GET_REQUIRES_SDIST, config_settings
    )


def get_requires_for_build_editable(
    config_settings: _ConfigSettings = None,
) -> list[str]:
    return _hook_get_requires(
        _default_pep517_deps(), _HookName.GET_REQUIRES_EDITABLE, config_settings
    )


def _hook_get_requires(
    deps: "_deps_types.Pep517Deps",
    hook: _HookName,
    config_settings: _ConfigSettings,
) -> list[str]:
    delegated = _delegate_hook(
        hook,
        config_settings=config_settings,
        _config_settings=config_settings,
        deps=deps,
    )
    if delegated is not None:
        return cast("list[str]", delegated)
    return []


def prepare_metadata_for_build_wheel(
    metadata_directory: str,
    config_settings: _ConfigSettings = None,
) -> str:
    return _hook_prepare_wheel(
        _default_pep517_deps(), metadata_directory, config_settings
    )


def _hook_prepare_wheel(
    deps: "_deps_types.Pep517Deps",
    metadata_directory: str,
    config_settings: _ConfigSettings,
) -> str:
    delegated = _delegate_str_hook(
        _HookName.PREPARE_WHEEL,
        metadata_directory,
        config_settings=config_settings,
        _config_settings=config_settings,
        deps=deps,
    )
    if delegated is not None:
        return delegated
    target_args = _target_args(config_settings)
    _maturin_pep517(
        "write-dist-info",
        "--metadata-directory",
        metadata_directory,
        "--interpreter",
        sys.executable,
        *target_args,
        config_settings=config_settings,
        deps=deps,
    )
    return _newest_entry(metadata_directory, ".dist-info", want_dir=True)


def prepare_metadata_for_build_editable(
    metadata_directory: str,
    config_settings: _ConfigSettings = None,
) -> str:
    return _hook_prepare_editable(
        _default_pep517_deps(), metadata_directory, config_settings
    )


def _hook_prepare_editable(
    deps: "_deps_types.Pep517Deps",
    metadata_directory: str,
    config_settings: _ConfigSettings,
) -> str:
    delegated = _delegate_str_hook(
        _HookName.PREPARE_EDITABLE,
        metadata_directory,
        fallback=_HookName.PREPARE_WHEEL,
        config_settings=config_settings,
        _config_settings=config_settings,
        deps=deps,
    )
    if delegated is not None:
        return delegated
    return _hook_prepare_wheel(deps, metadata_directory, config_settings)


def build_wheel(
    wheel_directory: str,
    config_settings: _ConfigSettings = None,
    metadata_directory: Optional[str] = None,
) -> str:
    return _hook_build_wheel(
        _default_pep517_deps(), wheel_directory, config_settings, metadata_directory
    )


def _hook_build_wheel(
    deps: "_deps_types.Pep517Deps",
    wheel_directory: str,
    config_settings: _ConfigSettings,
    metadata_directory: Optional[str],
) -> str:
    started_at = deps.clock()
    context = _wheel_cache_context(
        _WheelKind.WHEEL, config_settings, metadata_directory, deps=deps
    )
    cached = _wheel_cache_restore(context, wheel_directory)
    if cached is not None:
        _emit_wheel_cache_event(
            _WheelKind.WHEEL, config_settings, "hit", context, deps=deps
        )
        _emit_wheel_cache_hit(
            _WheelKind.WHEEL,
            config_settings,
            deps.clock() - started_at,
            deps=deps,
        )
        return cached
    _emit_wheel_cache_event(
        _WheelKind.WHEEL, config_settings, "miss", context, deps=deps
    )
    delegated = _delegate_str_hook(
        _HookName.BUILD_WHEEL,
        wheel_directory,
        config_settings=config_settings,
        metadata_directory=metadata_directory,
        _config_settings=config_settings,
        deps=deps,
    )
    if delegated is not None:
        return _wheel_cache_finish(
            _WheelKind.WHEEL,
            wheel_directory,
            config_settings,
            metadata_directory,
            delegated,
            deps=deps,
        )
    # maturin pep517 build-wheel does not accept --metadata-directory;
    # the dist-info is regenerated, which PEP 517 explicitly permits.
    target_args = _target_args(config_settings)
    _maturin_pep517(
        "build-wheel",
        "--interpreter",
        sys.executable,
        "--out",
        wheel_directory,
        *_profile_args(config_settings),
        *target_args,
        build_label="wheel",
        config_settings=config_settings,
        deps=deps,
    )
    return _wheel_cache_finish(
        _WheelKind.WHEEL,
        wheel_directory,
        config_settings,
        metadata_directory,
        _stage_bundle_bins(
            wheel_directory,
            _newest_entry(wheel_directory, ".whl", want_dir=False),
            config_settings,
            editable=False,
            deps=deps,
        ),
        deps=deps,
    )


def build_editable(
    wheel_directory: str,
    config_settings: _ConfigSettings = None,
    metadata_directory: Optional[str] = None,
) -> str:
    return _hook_build_editable(
        _default_pep517_deps(), wheel_directory, config_settings, metadata_directory
    )


def _hook_build_editable(
    deps: "_deps_types.Pep517Deps",
    wheel_directory: str,
    config_settings: _ConfigSettings,
    metadata_directory: Optional[str],
) -> str:
    started_at = deps.clock()
    context = _wheel_cache_context(
        _WheelKind.EDITABLE, config_settings, metadata_directory, deps=deps
    )
    cached = _wheel_cache_restore(context, wheel_directory)
    if cached is not None:
        _emit_wheel_cache_event(
            _WheelKind.EDITABLE, config_settings, "hit", context, deps=deps
        )
        _emit_wheel_cache_hit(
            _WheelKind.EDITABLE,
            config_settings,
            deps.clock() - started_at,
            deps=deps,
        )
        return cached
    _emit_wheel_cache_event(
        _WheelKind.EDITABLE, config_settings, "miss", context, deps=deps
    )
    delegated = _delegate_str_hook(
        _HookName.BUILD_EDITABLE,
        wheel_directory,
        config_settings=config_settings,
        metadata_directory=metadata_directory,
        _config_settings=config_settings,
        deps=deps,
    )
    if delegated is not None:
        return _wheel_cache_finish(
            _WheelKind.EDITABLE,
            wheel_directory,
            config_settings,
            metadata_directory,
            delegated,
            deps=deps,
        )
    target_args = _target_args(config_settings)
    _maturin_pep517(
        "build-wheel",
        "--interpreter",
        sys.executable,
        "--out",
        wheel_directory,
        "--editable",
        *_profile_args(config_settings, editable=True),
        *target_args,
        build_label="editable wheel",
        config_settings=config_settings,
        editable=True,
        deps=deps,
    )
    return _wheel_cache_finish(
        _WheelKind.EDITABLE,
        wheel_directory,
        config_settings,
        metadata_directory,
        _stage_bundle_bins(
            wheel_directory,
            _newest_entry(wheel_directory, ".whl", want_dir=False),
            config_settings,
            editable=True,
            deps=deps,
        ),
        deps=deps,
    )


def build_sdist(
    sdist_directory: str,
    config_settings: _ConfigSettings = None,
) -> str:
    return _hook_build_sdist(_default_pep517_deps(), sdist_directory, config_settings)


def _hook_build_sdist(
    deps: "_deps_types.Pep517Deps",
    sdist_directory: str,
    config_settings: _ConfigSettings,
) -> str:
    delegated = _delegate_str_hook(
        _HookName.BUILD_SDIST,
        sdist_directory,
        config_settings=config_settings,
        _config_settings=config_settings,
        deps=deps,
    )
    if delegated is not None:
        return delegated
    _maturin_pep517(
        "write-sdist",
        "--sdist-directory",
        sdist_directory,
        config_settings=config_settings,
        deps=deps,
    )
    filename = _newest_entry(sdist_directory, ".tar.gz", want_dir=False)
    entries = _project_bundle_bins()
    if entries:
        # soldr#3239 / zackees/soldr#3444: maturin's sdist trims the root
        # workspace Cargo.toml to the Cargo dependency graph reachable from
        # `manifest-path`, which drops a `bundle-bins` package that has no
        # dependency edge to the extension crate even though its files are
        # still copied in. Patch the trimmed `members` array back so a
        # later `soldr build --package <it>` against the extracted sdist
        # can resolve the workspace.
        helper = _sibling_module("_bundle_bins")
        helper.patch_sdist_workspace_members(Path(sdist_directory, filename), entries)
    return filename
