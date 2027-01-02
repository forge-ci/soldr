"""Stage auxiliary Cargo ``[[bin]]`` targets into a soldr-built wheel.

soldr#3239. maturin builds one artifact kind per wheel: a PyO3 extension *or*
a ``bindings = "bin"`` executable. A project that ships both used to wrap
maturin in a bespoke ``delegate-backend`` whose only job was to build the bin
and copy it into maturin's data directory. ``bundle-bins`` moves that job into
the native backend::

    [tool.soldr.pep517]
    bundle-bins = [
      { bin = "bosn", package = "bosn" },                # -> <dist>.data/scripts/
      { bin = "helper", dest = "platlib/bosn/_bin" },    # -> site-packages/bosn/_bin/
    ]

After maturin writes the extension wheel, each entry is built through
``soldr build`` with the same prepared environment, target, and profile, and
the executable is added to the wheel with a regenerated ``RECORD``.

``dest`` is ``<scheme>[/<subdir>]`` using the wheel install schemes that
maturin's ``data`` directory also uses: ``scripts`` (the default, installed
onto ``PATH``), ``platlib``, ``purelib``, ``data``, and ``headers``.

This module has no dependency on the backend in ``__init__.py`` so it can be
unit-tested in isolation; the backend supplies the command environment.

It is also the one implementation behind ``soldr wheel`` (zackees/soldr#3468):
the native verb embeds this file and, after maturin writes the wheel, runs
``python _bundle_bins.py stage --wheel <whl> --pyproject <file> --soldr <exe>
[--manifest-path <p>] [--target <triple>] [--profile-arg=<arg>]...``, so the
wheel verb and the PEP 517 backend cannot drift apart.
"""

# pyright: strict

import argparse
import asyncio
import base64
import csv
import hashlib
import importlib
import io
import json
import os
import re
import shlex
import stat
import struct
import sys
import tarfile
import zipfile
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import (
    TYPE_CHECKING,
    Any,
    Callable,
    NamedTuple,
    Optional,
    Protocol,
    Sequence,
    cast,
)

# The native wheel verb extracts `_bundle_bins.py` beside a `soldr/` package
# directory (`_env.py`, `_env_keys.py`, `_async_process.py`, `_soldr_manifest.py`,
# `_soldr_client.py`). Tests also load this file directly from `src/soldr/`.
_THIS_DIR = Path(__file__).resolve().parent
_SRC_CANDIDATE = _THIS_DIR.parent
for _candidate in (_THIS_DIR, _SRC_CANDIDATE):
    if (_candidate / "soldr").is_dir() and str(_candidate) not in sys.path:
        sys.path.insert(0, str(_candidate))  # pyright: ignore[reportSysPathMutation]
import soldr._env as _env  # noqa: E402  # pylint: disable=wrong-import-position


# stringly: edge
def _is_soldr_package() -> bool:
    return __package__ == "soldr"


if TYPE_CHECKING:
    # The runtime names below are variables in the standalone-script branch, so
    # annotations name the classes through these imports.
    from ._async_process import TerminationReason
    from ._soldr_client import AsyncSoldrClient

if _is_soldr_package():
    from ._async_process import TerminationReason as _TerminationReason
    from ._soldr_client import AsyncSoldrClient as _AsyncSoldrClient
    from ._soldr_manifest import (
        BundleBinBuildRequest as _BundleBinBuildRequest,
    )
    from ._soldr_manifest import (
        SoldrManifest as _SoldrManifest,
    )
    from ._toml import available as _toml_available
    from ._toml import loads_optional as _toml_loads_optional
else:
    _TerminationReason = importlib.import_module(
        "soldr._async_process"
    ).TerminationReason
    _AsyncSoldrClient = importlib.import_module("soldr._soldr_client").AsyncSoldrClient
    _manifest_mod = importlib.import_module("soldr._soldr_manifest")
    _BundleBinBuildRequest = _manifest_mod.BundleBinBuildRequest
    _SoldrManifest = _manifest_mod.SoldrManifest
    try:
        _toml_mod = importlib.import_module("soldr._toml")
        _toml_available = _toml_mod.available
        _toml_loads_optional = _toml_mod.loads_optional
    except ImportError:
        # Standalone extraction by `soldr wheel` (`wheel_bundle.rs`) ships only
        # `_bundle_bins.py` plus `soldr/{_env,_env_keys,_async_process,_soldr_manifest,_soldr_client}.py`.
        class _FallbackToml(Protocol):
            def loads(self, s: str, /) -> "dict[str, object]": ...

        def _load_fallback_tomllib() -> "Optional[_FallbackToml]":
            try:
                return cast(_FallbackToml, importlib.import_module("tomllib"))
            except ImportError:
                return None

        _FALLBACK_TOMLLIB = _load_fallback_tomllib()

        def _toml_available() -> bool:
            return _FALLBACK_TOMLLIB is not None

        def _toml_loads_optional(text: str) -> "Optional[dict[str, object]]":
            if _FALLBACK_TOMLLIB is None:
                return None
            try:
                return _FALLBACK_TOMLLIB.loads(text)
            except ValueError:
                return None


BUNDLE_BINS_KEY = "bundle-bins"
DEFAULT_DEST = "scripts"
WHEEL_SCHEMES = ("scripts", "platlib", "purelib", "data", "headers")
_SECTION = "tool.soldr.pep517"
_ENTRY_KEYS = {"bin", "package", "dest", "features", "linux-libc", "rename"}
# `linux-libc = "musl"`: on a Linux wheel, build the bin for the same
# architecture's `-unknown-linux-musl` triple and require a static executable,
# so the CLI runs on any Linux while the PyO3 extension keeps the
# interpreter's glibc. Darwin and Windows wheels are unaffected.
LINUX_LIBCS = ("musl",)
_FEATURE_NAME = re.compile(r"[A-Za-z0-9_][A-Za-z0-9_+./-]*")
_BIN_NAME = re.compile(r"[A-Za-z0-9_][A-Za-z0-9_.-]*")


class LinuxLibc(Enum):
    MUSL = "musl"


class WheelScheme(Enum):
    SCRIPTS = "scripts"
    PLATLIB = "platlib"
    PURELIB = "purelib"
    DATA = "data"
    HEADERS = "headers"


def parse_linux_libc(raw: str) -> Optional[LinuxLibc]:
    if raw == "musl":
        return LinuxLibc.MUSL
    return None


def parse_wheel_scheme(raw: str) -> Optional[WheelScheme]:
    for member in WheelScheme:
        if member.value == raw:
            return member
    return None


class BundleBinsError(RuntimeError):
    """A ``bundle-bins`` configuration or staging failure."""


@dataclass(frozen=True)
class BundleBin:
    """One Cargo bin target to stage into the wheel."""

    bin: str
    package: Optional[str] = None
    dest: str = DEFAULT_DEST
    features: "tuple[str, ...]" = ()
    linux_libc: Optional[LinuxLibc] = None
    rename: Optional[str] = None

    def staged_name(self, executable: Path) -> str:
        """The file name inside the wheel: ``rename`` plus the executable's
        own suffix (``.exe`` on Windows), else Cargo's file name."""
        if not self.rename:
            return executable.name
        return self.rename + (".exe" if executable.suffix.lower() == ".exe" else "")


def read_bundle_bins(pyproject: Path) -> "list[BundleBin]":
    """Return the validated ``bundle-bins`` entries, or ``[]`` when absent."""
    try:
        text = pyproject.read_text(encoding="utf-8")
    except OSError:
        return []
    return [_parse_entry(index, raw) for index, raw in enumerate(_raw_entries(text))]


def _raw_entries(text: str) -> "list[object]":
    if not _toml_available():
        return _fallback_entries(text)
    parsed = _toml_loads_optional(text)
    if parsed is None:
        # maturin reports the authoritative TOML error during the build.
        return []
    table = parsed
    for component in _SECTION.split("."):
        nested = table.get(component)
        if not isinstance(nested, dict):
            return []
        table = cast("dict[str, object]", nested)
    value = table.get(BUNDLE_BINS_KEY)
    if value is None:
        return []
    if not isinstance(value, list):
        raise BundleBinsError(
            f"[{_SECTION}] {BUNDLE_BINS_KEY} must be an array of tables"
        )
    return cast("list[object]", value)


def _strip_comment(line: str) -> str:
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


def _bracket_depth(text: str) -> int:
    depth = 0
    quote = None
    for char in text:
        if quote:
            if char == quote:
                quote = None
        elif char in "\"'":
            quote = char
        elif char == "[":
            depth += 1
        elif char == "]":
            depth -= 1
    return depth


def _fallback_entries(text: str) -> "list[object]":  # noqa: C901
    """Parse the one supported ``bundle-bins`` shape without tomllib.

    Python 3.10 has no tomllib and the backend must stay dependency-free, so
    this accepts exactly the documented form: an array of inline tables whose
    values are strings, optionally spread over several lines.
    """
    active = False
    collected: "list[str] | None" = None
    for line in text.splitlines():
        stripped = _strip_comment(line).strip()
        if collected is not None:
            collected.append(stripped)
            if _bracket_depth(" ".join(collected)) <= 0:
                break
            continue
        if stripped.startswith("["):
            active = re.sub(r"\s+", "", stripped) == f"[{_SECTION}]"
            continue
        key, separator, rest = stripped.partition("=")
        if active and separator and key.strip() == BUNDLE_BINS_KEY:
            collected = [rest.strip()]
            if _bracket_depth(rest) <= 0:
                break
    if collected is None:
        return []
    body = " ".join(collected).strip()
    if not (body.startswith("[") and body.endswith("]")):
        raise BundleBinsError(
            f"[{_SECTION}] {BUNDLE_BINS_KEY} must be an array of tables"
        )
    entries: "list[object]" = []
    for table in re.findall(r"\{([^{}]*)\}", body):
        entry: "dict[str, object]" = {}
        for match in re.finditer(
            r"([A-Za-z0-9_-]+)\s*=\s*(?:\"([^\"]*)\"|'([^']*)'|\[([^\]]*)\])", table
        ):
            if match.group(4) is not None:
                entry[match.group(1)] = [
                    a if a is not None else b
                    for a, b in re.findall(r"\"([^\"]*)\"|'([^']*)'", match.group(4))
                ]
                continue
            value = match.group(2) if match.group(2) is not None else match.group(3)
            entry[match.group(1)] = value
        entries.append(entry)
    return entries


def _parse_linux_libc_field(
    where: str, raw_map: "dict[str, object]"
) -> Optional[LinuxLibc]:
    linux_libc_raw = raw_map.get("linux-libc")
    if linux_libc_raw is None:
        return None
    if not isinstance(linux_libc_raw, str):
        raise BundleBinsError(
            f"{where} `linux-libc` must be one of {', '.join(LINUX_LIBCS)}; got {linux_libc_raw!r}"
        )
    linux_libc = parse_linux_libc(linux_libc_raw)
    if linux_libc is None:
        raise BundleBinsError(
            f"{where} `linux-libc` must be one of {', '.join(LINUX_LIBCS)}; got {linux_libc_raw!r}"
        )
    return linux_libc


def _parse_entry(index: int, raw: object) -> BundleBin:
    where = f"[{_SECTION}] {BUNDLE_BINS_KEY}[{index}]"
    if not isinstance(raw, dict):
        raise BundleBinsError(f'{where} must be a table such as {{ bin = "name" }}')
    raw_map = cast("dict[str, object]", raw)
    unknown = sorted(set(raw_map) - _ENTRY_KEYS)
    if unknown:
        raise BundleBinsError(
            f"{where} has unknown key(s) {', '.join(unknown)}; "
            f"supported keys are {', '.join(sorted(_ENTRY_KEYS))}"
        )
    name = raw_map.get("bin")
    if not isinstance(name, str) or not _BIN_NAME.fullmatch(name):
        raise BundleBinsError(f"{where} needs `bin`, the Cargo [[bin]] target name")
    package = raw_map.get("package")
    if package is not None and (not isinstance(package, str) or not package.strip()):
        raise BundleBinsError(f"{where} `package` must be a non-empty string")
    dest = raw_map.get("dest", DEFAULT_DEST)
    if not isinstance(dest, str):
        raise BundleBinsError(f"{where} `dest` must be a string")
    features = raw_map.get("features", [])
    if not isinstance(features, list) or not all(
        isinstance(feature, str) and _FEATURE_NAME.fullmatch(feature)
        for feature in cast("list[object]", features)
    ):
        raise BundleBinsError(
            f"{where} `features` must be an array of Cargo feature names"
        )
    feature_names = tuple(
        feature
        for feature in cast("list[object]", features)
        if isinstance(feature, str)
    )
    linux_libc = _parse_linux_libc_field(where, raw_map)
    rename = raw_map.get("rename")
    if rename is not None and (
        not isinstance(rename, str) or not _BIN_NAME.fullmatch(rename)
    ):
        raise BundleBinsError(f"{where} `rename` must be a plain executable name")
    return BundleBin(
        bin=name,
        rename=rename,
        package=package.strip() if package else None,
        dest=_normalize_dest(where, dest),
        features=feature_names,
        linux_libc=linux_libc,
    )


def _normalize_dest(where: str, dest: str) -> str:
    parts = dest.strip().split("/")
    if (
        "\\" in dest
        or any(part in ("", ".", "..") for part in parts)
        or parts[0] not in WHEEL_SCHEMES
    ):
        raise BundleBinsError(
            f"{where} `dest` must be <scheme>[/<subdir>] with scheme one of "
            f"{', '.join(WHEEL_SCHEMES)} and no empty, `.`, or `..` components; "
            f"got {dest!r}"
        )
    return "/".join(parts)


def _make_soldr_client() -> Any:
    """Construct the package-internal async ``soldr`` client."""
    return _AsyncSoldrClient()


def _target_from_args(target_args: Sequence[str]) -> Optional[str]:
    if not target_args:
        return None
    if len(target_args) == 2 and target_args[0] == "--target":
        return target_args[1]
    raise BundleBinsError(f"unsupported target args: {list(target_args)!r}")


def bundle_bin_build_request(
    entry: BundleBin,
    *,
    manifest_path: Optional[Path],
    profile_args: Sequence[str],
    target_args: Sequence[str],
    soldr: str = "soldr",
) -> Any:
    """Build a typed ``BundleBinBuildRequest`` for one bundled bin target."""
    resolved_target_args = entry_target_args(entry, target_args)
    return _BundleBinBuildRequest(
        bin_name=entry.bin,
        package=entry.package,
        features=entry.features,
        manifest_path=manifest_path,
        profile_args=tuple(profile_args),
        target=_target_from_args(resolved_target_args),
        soldr=soldr,
    )


def cargo_build_command(
    entry: BundleBin,
    *,
    manifest_path: Optional[Path],
    profile_args: Sequence[str],
    target_args: Sequence[str],
    soldr: str = "soldr",
) -> "list[str]":
    """Build one bin through soldr's blessed typed manifest surface."""
    request = bundle_bin_build_request(
        entry,
        manifest_path=manifest_path,
        profile_args=profile_args,
        target_args=target_args,
        soldr=soldr,
    )
    return list(_SoldrManifest().render(request).argv)


@dataclass(frozen=True)
class HostPlatform:
    """The machine a bin is built on: its ``sys.platform`` and machine name."""

    platform: str
    machine: str

    @classmethod
    def current(cls) -> "HostPlatform":
        if not sys.platform.startswith("linux"):
            return cls(platform=sys.platform, machine="")
        return cls(platform=sys.platform, machine=os.uname().machine)


def _host_linux_triple(host: HostPlatform) -> Optional[str]:
    if not host.platform.startswith("linux"):
        return None
    machine = {"arm64": "aarch64", "amd64": "x86_64"}.get(host.machine, host.machine)
    return f"{machine}-unknown-linux-gnu"


def entry_target_args(
    entry: BundleBin,
    target_args: Sequence[str],
    host: "Optional[HostPlatform]" = None,
) -> "list[str]":
    """The ``--target`` for one bin: the wheel's, retargeted to musl for a
    ``linux-libc = "musl"`` entry on a Linux wheel. ``host`` defaults to the
    machine running this process."""
    if entry.linux_libc is not LinuxLibc.MUSL:
        return list(target_args)
    wheel_target: Optional[str]
    if len(target_args) == 2 and target_args[0] == "--target":
        wheel_target = target_args[1]
    elif not target_args:
        wheel_target = _host_linux_triple(
            host if host is not None else HostPlatform.current()
        )
    else:
        wheel_target = None
    if wheel_target is None:
        return list(target_args)
    for gnu in ("-linux-gnu", "-linux-musl"):
        if wheel_target.endswith(gnu):
            return ["--target", wheel_target[: -len(gnu)] + "-linux-musl"]
    # A Darwin or Windows wheel: the bin keeps the wheel's own target.
    return list(target_args)


class ElfSegment(Enum):
    DYNAMIC = 2
    INTERP = 3


class ElfDynamicTag(Enum):
    NEEDED = 1


# stringly: edge
def assert_static_elf(entry: BundleBin, executable: Path) -> None:
    """Refuse a ``linux-libc = "musl"`` bin that needs an interpreter or a
    shared library. static-pie keeps PT_DYNAMIC for its own relocations, so
    the test is the absence of PT_INTERP and of every DT_NEEDED entry."""
    data = executable.read_bytes()
    if len(data) < 64 or data[:4] != b"\x7fELF" or data[4] != 2 or data[5] != 1:
        raise BundleBinsError(
            f"bundled bin `{entry.bin}` is not a little-endian ELF64 executable"
        )
    (phoff,) = struct.unpack_from("<Q", data, 0x20)
    phentsize, phnum = struct.unpack_from("<HH", data, 0x36)
    for index in range(phnum):
        kind, _flags, offset, _vaddr, _paddr, size = struct.unpack_from(
            "<IIQQQQ", data, phoff + index * phentsize
        )
        if kind == ElfSegment.INTERP.value:
            raise BundleBinsError(
                f"bundled bin `{entry.bin}` (linux-libc = musl) is dynamically linked"
            )
        if kind == ElfSegment.DYNAMIC.value:
            for cursor in range(offset, offset + size - 15, 16):
                tag, _value = struct.unpack_from("<qQ", data, cursor)
                if tag == 0:
                    break
                if tag == ElfDynamicTag.NEEDED.value:
                    raise BundleBinsError(
                        f"bundled bin `{entry.bin}` (linux-libc = musl) needs a shared library"
                    )


# stringly: edge
def _artifact_executable(line: str, bin_name: str) -> Optional[Path]:
    """Extract the executable path if ``line`` is a matching Cargo artifact."""
    try:
        raw_message: object = json.loads(line)
    except ValueError:
        return None
    if not isinstance(raw_message, dict):
        return None
    message = cast("dict[str, object]", raw_message)
    if message.get("reason") != "compiler-artifact":
        return None
    raw_target = message.get("target")
    if not isinstance(raw_target, dict):
        return None
    target = cast("dict[str, object]", raw_target)
    raw_kind = target.get("kind")
    if target.get("name") != bin_name or not isinstance(raw_kind, list):
        return None
    if "bin" not in cast("list[object]", raw_kind):
        return None
    executable = message.get("executable")
    return Path(executable) if isinstance(executable, str) and executable else None


def executable_from_messages(stdout: str, bin_name: str) -> Path:
    """Find the bin's executable in Cargo's JSON message stream."""
    found: Optional[Path] = None
    for line in stdout.splitlines():
        line = line.strip()
        if not line.startswith("{"):
            continue
        candidate = _artifact_executable(line, bin_name)
        if candidate is not None:
            found = candidate
    if found is None:
        raise BundleBinsError(
            f"cargo reported no executable for bundled bin `{bin_name}`"
        )
    return found


@dataclass(frozen=True)
class _BundleBinExecResult:
    returncode: int
    stdout: str


# stringly: edge
def _failure_detail(spawn_error: "str | None", reason: "TerminationReason") -> str:
    """The human text for a bin build that the soldr client did not complete."""
    return spawn_error or str(reason.value)


def _execute_bundle_bin(
    entry: BundleBin,
    command: Sequence[str],
    env: "dict[str, str]",
    run: "Optional[Callable[..., Any]]",
    client: "Optional[AsyncSoldrClient]",
) -> _BundleBinExecResult:
    child_env = _env.child_env(env)
    if run is not None:
        result = run(
            list(command),
            env=child_env,
            capture_stdout=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            check=False,
        )
        return _BundleBinExecResult(
            returncode=int(result.returncode),
            stdout=str(result.stdout or ""),
        )

    soldr_client = client if client is not None else _make_soldr_client()
    outcome = asyncio.run(soldr_client.run_bundle_bin_argv(command, env=child_env))
    stderr_text = outcome.stderr.decode("utf-8", errors="replace")
    if stderr_text:
        print(stderr_text, end="", file=sys.stderr)
    if outcome.reason is not _TerminationReason.COMPLETED:
        detail = _failure_detail(outcome.spawn_error, outcome.reason)
        raise BundleBinsError(
            f"`{shlex.join(command)}` failed ({detail}) while building "
            f"bundled bin `{entry.bin}`"
        )
    returncode = 1 if outcome.returncode is None else int(outcome.returncode)
    return _BundleBinExecResult(
        returncode=returncode,
        stdout=outcome.stdout.decode("utf-8", errors="replace"),
    )


def build_bundle_bin(
    entry: BundleBin,
    command: Sequence[str],
    env: "dict[str, str]",
    run: "Optional[Callable[..., Any]]" = None,
    *,
    client: "Optional[AsyncSoldrClient]" = None,
) -> Path:
    """Run ``command`` and return the built executable for ``entry``."""
    exec_result = _execute_bundle_bin(entry, command, env, run, client)
    returncode = exec_result.returncode
    stdout = exec_result.stdout
    # Cargo's rendered diagnostics and progress already go to stderr; relay
    # any non-JSON stdout too so the frontend shows the whole build.
    for line in stdout.splitlines():
        if line.strip() and not line.lstrip().startswith("{"):
            print(line, file=sys.stderr)
    if returncode != 0:
        raise BundleBinsError(
            f"`{shlex.join(command)}` exited with {returncode} while building "
            f"bundled bin `{entry.bin}`"
        )
    executable = executable_from_messages(stdout, entry.bin)
    if not executable.is_file():
        raise BundleBinsError(
            f"bundled bin `{entry.bin}` was reported at {executable}, which is not a file"
        )
    if entry.linux_libc is LinuxLibc.MUSL and any(
        "-linux-musl" in arg for arg in command
    ):
        assert_static_elf(entry, executable)
    return executable


def wheel_arcname(prefix: str, dest: str, filename: str, root_is_purelib: bool) -> str:
    """Map an install scheme destination to its path inside the wheel."""
    scheme_raw, _, subdir = dest.partition("/")
    scheme = parse_wheel_scheme(scheme_raw)
    parts = [part for part in (subdir, filename) if part]
    if (scheme is WheelScheme.PLATLIB and not root_is_purelib) or (
        scheme is WheelScheme.PURELIB and root_is_purelib
    ):
        return "/".join(parts)
    return "/".join([f"{prefix}.data", scheme_raw, *parts])


def _record_row(name: str, data: bytes) -> "list[str]":
    digest = base64.urlsafe_b64encode(hashlib.sha256(data).digest()).rstrip(b"=")
    return [name, f"sha256={digest.decode('ascii')}", str(len(data))]


def _dist_info_directory(names: "Sequence[str]") -> str:
    candidates = sorted(
        {
            name.split("/", 1)[0]
            for name in names
            if name.count("/") == 1
            and name.split("/", 1)[0].endswith(".dist-info")
            and name.endswith("/RECORD")
        }
    )
    if len(candidates) != 1:
        raise BundleBinsError(
            f"expected exactly one top-level *.dist-info/RECORD in the wheel, found {candidates}"
        )
    return candidates[0]


# stringly: edge
def _root_is_purelib(wheel_metadata: str) -> bool:
    for line in wheel_metadata.splitlines():
        key, separator, value = line.partition(":")
        if separator and key.strip().lower() == "root-is-purelib":
            return value.strip().lower() == "true"
    return False


def add_files_to_wheel(
    wheel: Path, files: "Sequence[tuple[BundleBin, Path]]"
) -> "list[str]":
    """Add executables to ``wheel`` in place and regenerate its ``RECORD``.

    Returns the wheel paths that were added.
    """
    with zipfile.ZipFile(wheel) as source:
        infos = source.infolist()
        names = [info.filename for info in infos]
        dist_info = _dist_info_directory(names)
        record_name = f"{dist_info}/RECORD"
        record_info = source.getinfo(record_name)
        root_is_purelib = _root_is_purelib(
            source.read(f"{dist_info}/WHEEL").decode("utf-8", errors="replace")
        )
        prefix = dist_info[: -len(".dist-info")]
        additions: "list[tuple[str, Path]]" = []
        taken = set(names)
        for entry, executable in files:
            arcname = wheel_arcname(
                prefix, entry.dest, entry.staged_name(executable), root_is_purelib
            )
            if arcname in taken:
                raise BundleBinsError(
                    f"bundled bin `{entry.bin}` would overwrite `{arcname}` already in the wheel"
                )
            taken.add(arcname)
            additions.append((arcname, executable))

        temporary = wheel.with_name(f".{wheel.name}.{os.getpid()}.tmp")
        rows: "list[list[str]]" = []
        try:
            with zipfile.ZipFile(
                temporary, "w", compression=zipfile.ZIP_DEFLATED
            ) as out:
                for info in infos:
                    if info.filename == record_name:
                        continue
                    data = source.read(info)
                    out.writestr(info, data)
                    if not info.is_dir():
                        rows.append(_record_row(info.filename, data))
                for arcname, executable in additions:
                    data = executable.read_bytes()
                    # Reuse RECORD's timestamp so the added entries are as
                    # reproducible as the wheel maturin produced.
                    info = zipfile.ZipInfo(arcname, date_time=record_info.date_time)
                    info.external_attr = (stat.S_IFREG | 0o755) << 16
                    info.compress_type = zipfile.ZIP_DEFLATED
                    out.writestr(info, data)
                    rows.append(_record_row(arcname, data))
                rows.append([record_name, "", ""])
                buffer = io.StringIO()
                csv.writer(buffer, lineterminator="\n").writerows(rows)
                out.writestr(record_info, buffer.getvalue())
        except BaseException:
            temporary.unlink(missing_ok=True)
            raise
    os.replace(temporary, wheel)
    return [arcname for arcname, _ in additions]


def _sdist_top_level(names: "Sequence[str]") -> str:
    tops = {name.split("/", 1)[0] for name in names if "/" in name}
    if len(tops) != 1:
        raise BundleBinsError(
            f"expected exactly one top-level directory in the sdist, found {sorted(tops)}"
        )
    return next(iter(tops))


def _cargo_package_name(text: str) -> Optional[str]:
    parsed = _toml_loads_optional(text)
    if parsed is None:
        return None
    package = parsed.get("package")
    if isinstance(package, dict):
        name = cast("dict[str, object]", package).get("name")
        if isinstance(name, str):
            return name
    return None


def _append_workspace_members(text: str, additions: "Sequence[str]") -> str:
    """Insert ``additions`` into a ``[workspace] members = [...]`` array.

    Text-level, not a TOML writer, so the file's existing formatting and
    comments survive untouched apart from the appended entries.
    """
    if not additions:
        return text
    match = re.search(r"members\s*=\s*\[(.*?)\]", text, re.DOTALL)
    if not match:
        raise BundleBinsError(
            "sdist root Cargo.toml has a [workspace] table but no `members` array to patch"
        )
    existing = match.group(1).rstrip()
    if existing and not existing.endswith(","):
        existing += ","
    new_items = "".join(f'\n    "{member}",' for member in additions)
    replacement = f"members = [{existing}{new_items}\n]"
    return text[: match.start()] + replacement + text[match.end() :]


def patch_sdist_workspace_members(  # noqa: C901
    sdist: Path, entries: "Sequence[BundleBin]"
) -> "list[str]":
    """Keep every ``bundle-bins`` package as an sdist workspace member.

    maturin's sdist builder regenerates the root ``Cargo.toml``'s
    ``[workspace] members`` array, trimmed to the Cargo dependency graph
    reachable from ``[tool.maturin] manifest-path``. A ``bundle-bins``
    package with no Cargo dependency edge to the extension crate is dropped
    from that array even though its files are still copied into the sdist
    (soldr#3239 / zackees/soldr#3444), so a later
    ``soldr build --package <it> --manifest-path <the trimmed Cargo.toml>``
    fails with "package ID specification did not match any packages".

    This patches the trimmed array back in place, in the sdist tarball
    itself, right after maturin writes it. Returns the workspace-relative
    directories that were added (empty if nothing needed patching).
    """
    wanted = sorted({entry.package for entry in entries if entry.package})
    if not wanted:
        return []

    with tarfile.open(sdist, "r:gz") as archive:
        members = archive.getmembers()
        names = [member.name for member in members]
        top = _sdist_top_level(names)
        root_cargo_name = f"{top}/Cargo.toml"
        package_dirs: "dict[str, str]" = {}
        root_text: Optional[str] = None
        for member in members:
            if not member.isfile() or not member.name.endswith("/Cargo.toml"):
                continue
            extracted = archive.extractfile(member)
            if extracted is None:
                continue
            text = extracted.read().decode("utf-8", errors="replace")
            if member.name == root_cargo_name:
                root_text = text
                continue
            name = _cargo_package_name(text)
            if name is not None:
                package_dirs[name] = member.name[len(top) + 1 : -len("/Cargo.toml")]

        if root_text is None:
            raise BundleBinsError(f"sdist {sdist} has no root {root_cargo_name}")
        workspace_name = _cargo_package_name(root_text)
        # The root manifest may itself be a package (a virtual manifest has
        # no [package] table); either way, a [workspace] table is what we
        # need to check for.
        del workspace_name
        parsed_root = _toml_loads_optional(root_text)
        workspace = parsed_root.get("workspace") if parsed_root is not None else None
        if not isinstance(workspace, dict):
            return []
        workspace_map = cast("dict[str, object]", workspace)
        raw_members = workspace_map.get("members")
        existing_members: "set[object]" = (
            set(cast("list[object]", raw_members))
            if isinstance(raw_members, list)
            else set()
        )
        additions = [
            package_dirs[name]
            for name in wanted
            if name in package_dirs and package_dirs[name] not in existing_members
        ]
        if not additions:
            return []
        patched_root = _append_workspace_members(root_text, additions).encode("utf-8")

    temporary = sdist.with_name(f".{sdist.name}.{os.getpid()}.tmp")
    try:
        with (
            tarfile.open(sdist, "r:gz") as source,
            tarfile.open(temporary, "w:gz") as out,
        ):
            for member in source.getmembers():
                if member.name == root_cargo_name and member.isfile():
                    info = tarfile.TarInfo(member.name)
                    info.size = len(patched_root)
                    info.mode = member.mode
                    info.mtime = member.mtime
                    info.uid = member.uid
                    info.gid = member.gid
                    info.uname = member.uname
                    info.gname = member.gname
                    out.addfile(info, io.BytesIO(patched_root))
                elif member.isfile():
                    data = source.extractfile(member)
                    out.addfile(member, data)
                else:
                    out.addfile(member)
    except BaseException:
        temporary.unlink(missing_ok=True)
        raise
    os.replace(temporary, sdist)
    return additions


def bundle_into_wheel(
    wheel: Path,
    entries: "Sequence[BundleBin]",
    build: Callable[[BundleBin], Path],
) -> "list[str]":
    """Build every entry, then stage all of them into ``wheel`` at once."""
    built = [(entry, build(entry)) for entry in entries]
    return add_files_to_wheel(wheel, built)


class _CliArgs(NamedTuple):
    wheel: Path
    pyproject: Path
    soldr: str
    manifest_path: Path | None
    target: str | None
    profile_arg: list[str]


def _parse_cli_args(
    parser: argparse.ArgumentParser, argv: list[str] | None
) -> _CliArgs:
    raw = parser.parse_args(argv)
    if (
        not isinstance(raw.wheel, Path)
        or not isinstance(raw.pyproject, Path)
        or not isinstance(raw.soldr, str)
        or not isinstance(raw.manifest_path, Path | None)
        or not isinstance(raw.target, str | None)
        or not all(isinstance(item, str) for item in raw.profile_arg)
    ):
        raise ValueError("Invalid parsed command-line arguments")
    return _CliArgs(
        wheel=raw.wheel,
        pyproject=raw.pyproject,
        soldr=raw.soldr,
        manifest_path=raw.manifest_path,
        target=raw.target,
        profile_arg=raw.profile_arg,
    )


def _parse_stage_args(argv: "Sequence[str]") -> _CliArgs:
    parser = argparse.ArgumentParser(
        prog="_bundle_bins.py",
        description="Stage [tool.soldr.pep517] bundle-bins into a built wheel.",
    )
    commands = parser.add_subparsers(dest="command", required=True)
    stage = commands.add_parser("stage", help="build the bins and add them")
    stage.add_argument("--wheel", required=True, type=Path)
    stage.add_argument("--pyproject", required=True, type=Path)
    stage.add_argument("--soldr", default="soldr")
    stage.add_argument("--manifest-path", type=Path, default=None)
    stage.add_argument("--target", default=None)
    stage.add_argument("--profile-arg", action="append", default=[])
    return _parse_cli_args(parser, list(argv))


def main(
    argv: "Optional[Sequence[str]]" = None,
    *,
    client: "Optional[AsyncSoldrClient]" = None,
) -> int:
    """``soldr wheel``'s entry point (zackees/soldr#3468). ``client`` defaults to
    the package's async soldr client."""
    args = _parse_stage_args(sys.argv[1:] if argv is None else argv)
    try:
        entries = read_bundle_bins(args.pyproject)
        if not entries:
            return 0
        target_args = ["--target", args.target] if args.target else []
        env = _env.snapshot()

        def build(entry: BundleBin) -> Path:
            command = cargo_build_command(
                entry,
                manifest_path=args.manifest_path,
                profile_args=args.profile_arg,
                target_args=target_args,
                soldr=args.soldr,
            )
            return build_bundle_bin(entry, command, env, client=client)

        added = bundle_into_wheel(args.wheel, entries, build)
    except BundleBinsError as error:
        print(f"soldr wheel: bundle-bins: {error}", file=sys.stderr)
        return 1
    print(f"soldr wheel: bundled {', '.join(added)}", file=sys.stderr)
    return 0


if __name__ == "__main__":
    sys.exit(main())
