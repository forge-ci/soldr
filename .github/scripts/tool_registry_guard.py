#!/usr/bin/env python3
"""Central Tool Registry loader, schema/workspace validator, and 5-root
PlatformManifest/ToolManifest helper for CI Pre (soldr#5716, meta soldr#5511).

Consumes the single machine-readable source of truth at
`crates/soldr-core/src/core/tools/registry.json` so Rust guards, Passthrough
validation, and fast CI Pre Python checks share one registry and cannot drift.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import json
import re
from collections.abc import Callable
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import TypeAlias, TypedDict, cast

_WireText: TypeAlias = str

REGISTRY_REL = Path("crates/soldr-core/src/core/tools/registry.json")
PASSTHROUGH_MOD_REL = Path("crates/soldr-core/src/core/tools/passthrough/mod.rs")
PLATFORM_CARGO_REL = Path("crates/soldr-platform/Cargo.toml")
EXPECTED_SCHEMA_VERSION = 1

WINDOWS_EXE_SUFFIXES: tuple[str, ...] = (".exe", ".cmd", ".bat")
PLATFORM_OPS_NON_TOOL_FILES: frozenset[str] = frozenset(
    {"mod.rs", "exec.rs", "host_parsers.rs"}
)
FORBIDDEN_PLATFORM_LEAF_DEPS: frozenset[str] = frozenset(
    {
        "soldr-core",
        "soldr-cache",
        "soldr-fetch",
        "soldr-cli",
        "soldr-cli-build",
        "soldr-cli-diagnostics",
        "soldr-cli-remote",
        "soldr-daemon",
        "soldr-agent",
        "soldr-ui",
        "soldr-nextest-wrapper",
        "zccache",
    }
)
_KEBAB_ID_RE = re.compile(r"^[a-z0-9]+(?:-[a-z0-9]+)*$")
_FORBIDDEN_SLICE_RE = re.compile(
    r"pub const FORBIDDEN_FIXED_TOOLS:\s*&\[&str\]\s*=\s*&\[(?P<body>.*?)\];",
    re.DOTALL,
)
_QUOTED_STR_RE = re.compile(r'"([^"]+)"')
_CARGO_SECTION_RE = re.compile(r"^\s*\[([^\]]+)\]\s*$")
_CARGO_DEP_KEY_RE = re.compile(r"^\s*([A-Za-z0-9_-]+)\s*=")
_DEP_SECTION_SUFFIXES: tuple[str, ...] = (
    "dependencies",
    "build-dependencies",
    "dev-dependencies",
)
_PY_MANIFEST_SUFFIX = "manifest.py"
_RUST_TEST_SUFFIX = "_tests.rs"
_RUST_TESTS_NAME = "tests.rs"
_RS_EXT = ".rs"

PLATFORM_OPS_MOD_FILE = "mod.rs"
PLATFORM_OPS_TEST_SUFFIX = "_tests.rs"
PLATFORM_OPS_TESTS_FILE = "tests.rs"
PLATFORM_OPS_PLAN_TOKENS: tuple[str, ...] = (".args()", ".program()")
GOLDEN_TEST_ATTR = "#[test]"
MANIFEST_EXACT_NAMES: frozenset[str] = frozenset(
    {"manifest.rs", "manifest_tests.rs", "manifest_conformance_tests.rs"}
)
FIXTURE_EXACT_NAMES: frozenset[str] = frozenset({"fixture.rs"})
_CLIENT_ARGV = re.compile(
    r"\b(?:ManagedCommand|CommandSpec|Command)\s*::\s*new\s*\(|(?:\.|::)\s*args?\s*\("
)
_RAW_PROTOCOL = re.compile(
    r"\bfn\s+\w+\s*\([^)]*?\b(?:argv|args|flags)\s*:\s*&\s*\[\s*&\s*(?:str|OsStr)\s*\]"
)


RUST_ESCAPE_IDENTS: tuple[str, ...] = ("extra_args", "raw_args")
MANIFEST_IMPL_TOKEN = "ToolManifest for "
MANIFEST_RENDER_TOKEN = "fn render("
GOLDEN_RENDER_TOKENS: tuple[str, ...] = (".render(", "render_")
GOLDEN_ASSERT_TOKENS: tuple[str, ...] = ("get_args", "args_of", "get_program")
_MOD_DECL_RE = re.compile(
    r"^\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+([A-Za-z_][A-Za-z0-9_]*)\s*;"
)


class ResolutionPolicy(Enum):
    AMBIENT_PATH = "ambient_path"
    AMBIENT_OR_EXPLICIT_PATH = "ambient_or_explicit_path"
    EXPLICIT_PATH_ONLY = "explicit_path_only"
    TOOLCHAIN_HOME = "toolchain_home"
    FETCHED_OR_AMBIENT = "fetched_or_ambient"


class EnvPolicyKind(Enum):
    PROBE = "probe"
    CHILD_CARGO = "child_cargo"
    NESTED_SOLDR = "nested_soldr"
    PASSTHROUGH = "passthrough"
    GLOBAL_DELEGATION = "global_delegation"
    PLATFORM_OPS_ENV = "platform_ops_env"
    PYTHON_ASYNC_ENV = "python_async_env"


class PrivilegeClassKind(Enum):
    READ_ONLY_PROBE = "read_only_probe"
    LOCAL_MUTATION = "local_mutation"
    PRIVILEGED_ELEVATION = "privileged_elevation"


class TransportKind(Enum):
    ASYNC_COMMAND = "async_command"
    ASYNC_COMMAND_AND_DUPLEX = "async_command_and_duplex"
    ASYNC_STREAMING = "async_streaming"
    PLATFORM_INVOCATION_PLAN = "platform_invocation_plan"
    PYTHON_BOOTSTRAP = "python_bootstrap"
    PYTHON_ASYNC_TRANSPORT = "python_async_transport"


class PassthroughPolicy(Enum):
    FORBIDDEN_FIXED_TOOL = "forbidden_fixed_tool"
    DYNAMIC_PASSTHROUGH_ALLOWED = "dynamic_passthrough_allowed"


class PlatformKind(Enum):
    LINUX = "linux"
    MACOS = "macos"
    WINDOWS = "windows"


@dataclass(frozen=True)
class ExecutionPolicy:
    env_policy: EnvPolicyKind
    privilege_class: PrivilegeClassKind
    transport: TransportKind


@dataclass(frozen=True)
class ToolEntry:
    id: str
    aliases: tuple[str, ...]
    owner_module: str
    additional_owners: tuple[str, ...]
    operations: tuple[str, ...]
    resolution_policy: ResolutionPolicy
    execution_policy: ExecutionPolicy
    passthrough_policy: PassthroughPolicy
    passthrough_rationale: str
    platforms: tuple[PlatformKind, ...]
    test_fixtures: tuple[str, ...]

    def all_owners(self) -> tuple[str, ...]:
        return (self.owner_module, *self.additional_owners)

    def owns_source_path(self, rel_path: str) -> bool:
        return any(
            owner_matches_source_path(owner, rel_path) for owner in self.all_owners()
        )


@dataclass(frozen=True)
class ToolRegistry:
    schema_version: int
    rust_tool_manifest_roots: tuple[str, ...]
    rust_platform_ops_root: str
    python_manifest_roots: tuple[str, ...]
    python_manifest_files: tuple[str, ...]
    tools: tuple[ToolEntry, ...]


@dataclass(frozen=True)
class ForbiddenAliasIndex:
    """Typed lookup index mapping lowercase aliases/stems to forbidden ToolEntries."""

    by_name: dict[str, ToolEntry]

    def lookup(self, basename_lower: str) -> ToolEntry | None:
        return self.by_name.get(basename_lower) or self.by_name.get(
            canonical_stem(basename_lower)
        )


def canonical_stem(alias: str) -> str:
    """Strip Windows executable suffix (`.exe`/`.cmd`/`.bat`) from lowercase alias."""
    for suffix in WINDOWS_EXE_SUFFIXES:
        if alias.endswith(suffix):
            return alias[: -len(suffix)]
    return alias


def owner_matches_source_path(owner: str, rel_path: str) -> bool:
    """Whether `owner` authorizes `rel_path` to invoke this tool directly."""
    return rel_path == owner


# stringly: edge
def _expect_str(val: object, key: str) -> str:
    if not isinstance(val, str):
        raise ValueError(f"{key} must be a string")
    return val


# stringly: edge
def _expect_int(val: object, key: str) -> int:
    if not isinstance(val, int) or isinstance(val, bool):
        raise ValueError(f"{key} must be an integer")
    return val


# stringly: edge
def _parse_str_tuple(raw: object, field_name: str) -> tuple[str, ...]:
    if not isinstance(raw, list):
        raise ValueError(f"{field_name} must be a list of strings")
    items = cast(list[object], raw)
    out: list[str] = []
    for item in items:
        if not isinstance(item, str):
            raise ValueError(f"{field_name} entries must be strings")
        out.append(item)
    return tuple(out)


# stringly: edge
def parse_registry_json(raw_json: str) -> ToolRegistry:
    """Parse canonical `registry.json` text into a typed `ToolRegistry`."""

    class _ExecutionPolicyWire(TypedDict):
        env_policy: _WireText
        privilege_class: _WireText
        transport: _WireText

    class _ToolEntryWire(TypedDict, total=False):
        id: str
        aliases: list[str]
        owner_module: str
        additional_owners: list[str]
        operations: list[str]
        resolution_policy: _WireText
        execution_policy: _ExecutionPolicyWire
        passthrough_policy: _WireText
        passthrough_rationale: str
        platforms: list[str]
        test_fixtures: list[str]

    class _ToolRegistryWire(TypedDict, total=False):
        schema_version: int
        rust_tool_manifest_roots: list[str]
        rust_platform_ops_root: str
        python_manifest_roots: list[str]
        python_manifest_files: list[str]
        tools: list[_ToolEntryWire]

    def _parse_entry(raw: object) -> ToolEntry:
        if not isinstance(raw, dict):
            raise ValueError("tool entry must be a JSON object")
        obj = cast(_ToolEntryWire, raw)
        exec_obj = obj.get("execution_policy")
        if exec_obj is None:
            raise ValueError("execution_policy must be a JSON object")
        platforms_raw = _parse_str_tuple(obj.get("platforms"), "platforms")
        additional_raw: object = obj.get("additional_owners")
        additional = (
            _parse_str_tuple(additional_raw, "additional_owners")
            if additional_raw is not None
            else ()
        )
        return ToolEntry(
            id=_expect_str(obj.get("id"), "id"),
            aliases=_parse_str_tuple(obj.get("aliases"), "aliases"),
            owner_module=_expect_str(obj.get("owner_module"), "owner_module"),
            additional_owners=additional,
            operations=_parse_str_tuple(obj.get("operations"), "operations"),
            resolution_policy=ResolutionPolicy(
                _expect_str(obj.get("resolution_policy"), "resolution_policy")
            ),
            execution_policy=ExecutionPolicy(
                env_policy=EnvPolicyKind(
                    _expect_str(exec_obj.get("env_policy"), "env_policy")
                ),
                privilege_class=PrivilegeClassKind(
                    _expect_str(exec_obj.get("privilege_class"), "privilege_class")
                ),
                transport=TransportKind(
                    _expect_str(exec_obj.get("transport"), "transport")
                ),
            ),
            passthrough_policy=PassthroughPolicy(
                _expect_str(obj.get("passthrough_policy"), "passthrough_policy")
            ),
            passthrough_rationale=_expect_str(
                obj.get("passthrough_rationale"), "passthrough_rationale"
            ),
            platforms=tuple(PlatformKind(p) for p in platforms_raw),
            test_fixtures=_parse_str_tuple(obj.get("test_fixtures"), "test_fixtures"),
        )

    loaded: object = json.loads(raw_json)
    if not isinstance(loaded, dict):
        raise ValueError("tool registry root must be a JSON object")
    data = cast(_ToolRegistryWire, loaded)
    tools_raw = data.get("tools")
    if tools_raw is None:
        raise ValueError("tools must be a JSON array")
    return ToolRegistry(
        schema_version=_expect_int(data.get("schema_version"), "schema_version"),
        rust_tool_manifest_roots=_parse_str_tuple(
            data.get("rust_tool_manifest_roots"), "rust_tool_manifest_roots"
        ),
        rust_platform_ops_root=_expect_str(
            data.get("rust_platform_ops_root"), "rust_platform_ops_root"
        ),
        python_manifest_roots=_parse_str_tuple(
            data.get("python_manifest_roots"), "python_manifest_roots"
        ),
        python_manifest_files=_parse_str_tuple(
            data.get("python_manifest_files"), "python_manifest_files"
        ),
        tools=tuple(_parse_entry(item) for item in tools_raw),
    )


def load_registry(repo_root: Path) -> ToolRegistry:
    """Load `crates/soldr-core/src/core/tools/registry.json` from `repo_root`."""
    reg_path = repo_root / REGISTRY_REL
    return parse_registry_json(reg_path.read_text(encoding="utf-8"))


def forbidden_fixed_tool_stems(reg: ToolRegistry) -> frozenset[str]:
    """Return every canonical stem marked `forbidden_fixed_tool`."""
    stems: set[str] = set()
    for entry in reg.tools:
        if entry.passthrough_policy is PassthroughPolicy.FORBIDDEN_FIXED_TOOL:
            for alias in entry.aliases:
                stems.add(canonical_stem(alias))
    return frozenset(stems)


def build_fixed_alias_index(reg: ToolRegistry) -> ForbiddenAliasIndex:
    """Fixed spellings require ownership even for tools supporting user passthrough."""
    index: dict[str, ToolEntry] = {}
    for entry in reg.tools:
        for alias in entry.aliases:
            index[alias] = entry
            index[canonical_stem(alias)] = entry
    return ForbiddenAliasIndex(by_name=index)


def build_forbidden_alias_index(reg: ToolRegistry) -> ForbiddenAliasIndex:
    """Build a typed lookup index for every forbidden fixed tool alias and stem."""
    index: dict[str, ToolEntry] = {}
    for entry in reg.tools:
        if entry.passthrough_policy is not PassthroughPolicy.FORBIDDEN_FIXED_TOOL:
            continue
        for alias in entry.aliases:
            index[alias] = entry
            index[canonical_stem(alias)] = entry
    return ForbiddenAliasIndex(by_name=index)


def _is_valid_alias(alias: str) -> bool:
    if not alias or alias != alias.lower():
        return False
    if "/" in alias or "\\" in alias or "\x00" in alias:
        return False
    return not any(ch.isspace() for ch in alias)


def _has_windows_spelling(aliases: tuple[str, ...]) -> bool:
    return any(alias.endswith(WINDOWS_EXE_SUFFIXES) for alias in aliases)


def _validate_entry_fields(
    entry: ToolEntry, seen_ids: set[str], errors: list[str]
) -> None:
    if not _KEBAB_ID_RE.fullmatch(entry.id):
        errors.append(f"tool `{entry.id}`: id must be lowercase kebab-case")
    if entry.id in seen_ids:
        errors.append(f"duplicate canonical tool id `{entry.id}`")
    else:
        seen_ids.add(entry.id)
    if not entry.owner_module.strip():
        errors.append(f"tool `{entry.id}`: owner_module must not be empty")
    if not entry.operations:
        errors.append(f"tool `{entry.id}`: operations list must not be empty")
    if not entry.passthrough_rationale.strip():
        errors.append(f"tool `{entry.id}`: passthrough_rationale must not be empty")
    if not entry.platforms:
        errors.append(f"tool `{entry.id}`: platforms list must not be empty")
    if not entry.test_fixtures:
        errors.append(f"tool `{entry.id}`: test_fixtures list must not be empty")
    if (
        entry.passthrough_policy is PassthroughPolicy.FORBIDDEN_FIXED_TOOL
        and not entry.aliases
    ):
        errors.append(
            f"tool `{entry.id}`: forbidden_fixed_tool must declare at least one executable alias"
        )
    if (
        PlatformKind.WINDOWS in entry.platforms
        and entry.aliases
        and not _has_windows_spelling(entry.aliases)
    ):
        errors.append(
            f"tool `{entry.id}`: supports windows but declares no `.exe`/`.cmd`/`.bat` alias"
        )


def _validate_entry_aliases(
    entry: ToolEntry,
    alias_owners: dict[str, str],
    stem_owners: dict[str, str],
    errors: list[str],
) -> None:
    local_aliases: set[str] = set()
    for alias in entry.aliases:
        if not _is_valid_alias(alias):
            errors.append(
                f"tool `{entry.id}`: invalid alias `{alias}` (must be lowercase executable name)"
            )
            continue
        if alias in local_aliases:
            errors.append(
                f"tool `{entry.id}`: duplicate alias `{alias}` within same tool"
            )
        else:
            local_aliases.add(alias)
        prev_alias = alias_owners.get(alias)
        if prev_alias is not None and prev_alias != entry.id:
            errors.append(
                f"alias collision for `{alias}` between tools `{prev_alias}` and `{entry.id}`"
            )
        else:
            alias_owners[alias] = entry.id
        stem = canonical_stem(alias)
        prev_stem = stem_owners.get(stem)
        if prev_stem is not None and prev_stem != entry.id:
            errors.append(
                f"stem collision for `{stem}` (from `{alias}`) between tools `{prev_stem}` and `{entry.id}`"
            )
        else:
            stem_owners[stem] = entry.id


def validate_registry_schema(reg: ToolRegistry) -> list[str]:
    """Validate pure schema invariants of a `ToolRegistry`."""
    errors: list[str] = []
    if reg.schema_version != EXPECTED_SCHEMA_VERSION:
        errors.append(
            f"unsupported schema_version {reg.schema_version} (expected {EXPECTED_SCHEMA_VERSION})"
        )
    if not reg.tools:
        errors.append("tool registry must contain at least one tool entry")

    seen_ids: set[str] = set()
    alias_owners: dict[str, str] = {}
    stem_owners: dict[str, str] = {}
    for entry in reg.tools:
        _validate_entry_fields(entry, seen_ids, errors)
        _validate_entry_aliases(entry, alias_owners, stem_owners, errors)
    return errors


def parse_forbidden_fixed_tools_from_rust(
    passthrough_mod_source: str,
) -> tuple[str, ...]:
    """Extract string literals from `FORBIDDEN_FIXED_TOOLS` in `passthrough/mod.rs`."""
    match = _FORBIDDEN_SLICE_RE.search(passthrough_mod_source)
    if match is None:
        return ()
    return tuple(_QUOTED_STR_RE.findall(match.group("body")))


def check_passthrough_forbidden_parity(
    reg: ToolRegistry, passthrough_mod_source: str
) -> list[str]:
    """Assert 1:1 set parity between `registry.json` and `FORBIDDEN_FIXED_TOOLS`."""
    parsed = parse_forbidden_fixed_tools_from_rust(passthrough_mod_source)
    if not parsed:
        return [
            "could not parse FORBIDDEN_FIXED_TOOLS from crates/soldr-core/src/core/tools/passthrough/mod.rs"
        ]
    errors: list[str] = []
    actual: set[str] = set()
    for stem in parsed:
        if stem in actual:
            errors.append(f"duplicate stem `{stem}` in FORBIDDEN_FIXED_TOOLS")
        actual.add(stem)
    expected = forbidden_fixed_tool_stems(reg)
    for missing in sorted(expected - actual):
        errors.append(
            f"registered forbidden_fixed_tool stem `{missing}` is missing from FORBIDDEN_FIXED_TOOLS"
        )
    for extra in sorted(actual - expected):
        errors.append(
            f"FORBIDDEN_FIXED_TOOLS stem `{extra}` is not registered as forbidden_fixed_tool in tools/registry.json"
        )
    return errors


def validate_platform_leaf_cargo_toml(cargo_toml_text: str) -> list[str]:
    """Verify `crates/soldr-platform/Cargo.toml` never depends on internal `soldr-*` crates."""
    errors: list[str] = []
    in_dep_section = False
    current_section = ""
    for raw_line in cargo_toml_text.splitlines():
        line = raw_line.split("#", 1)[0].strip()
        if not line:
            continue
        sec_match = _CARGO_SECTION_RE.match(line)
        if sec_match is not None:
            current_section = sec_match.group(1).strip()
            in_dep_section = current_section.endswith(_DEP_SECTION_SUFFIXES)
            continue
        if not in_dep_section:
            continue
        dep_match = _CARGO_DEP_KEY_RE.match(line)
        if dep_match is not None:
            dep_name = dep_match.group(1)
            if dep_name in FORBIDDEN_PLATFORM_LEAF_DEPS:
                errors.append(
                    f"crates/soldr-platform/Cargo.toml [{current_section}]: "
                    f"leaf crate must never depend on `{dep_name}`"
                )
    return errors


def _collect_and_verify_declared_paths(
    reg: ToolRegistry, repo_root: Path, errors: list[str]
) -> set[str]:
    registered_owners: set[str] = set()
    for entry in reg.tools:
        for owner in entry.all_owners():
            registered_owners.add(owner)
            if not (repo_root / owner).is_file():
                errors.append(
                    f"tool `{entry.id}`: declared owner `{owner}` does not exist on disk"
                )
        for fixture in entry.test_fixtures:
            if not (repo_root / fixture).is_file():
                errors.append(
                    f"tool `{entry.id}`: declared test_fixture `{fixture}` does not exist on disk"
                )
    return registered_owners


def _verify_rust_manifest_completeness(
    reg: ToolRegistry,
    repo_root: Path,
    registered_owners: set[str],
    errors: list[str],
) -> None:
    for root_rel in reg.rust_tool_manifest_roots:
        root_dir = repo_root / root_rel
        if not root_dir.is_dir():
            errors.append(f"rust_tool_manifest_roots entry `{root_rel}` does not exist")
            continue
        for child in sorted(root_dir.iterdir()):
            if not child.is_dir():
                continue
            for renderer in sorted(child.rglob("*manifest.rs")):
                if renderer == child / "manifest.rs":
                    continue
                if renderer.name != "manifest.rs" and not renderer.name.endswith(
                    "_manifest.rs"
                ):
                    continue
                rel = renderer.relative_to(repo_root).as_posix()
                if rel not in registered_owners:
                    errors.append(f"unregistered Rust renderer `{rel}` (soldr#5524)")
            manifest_rel = f"{root_rel}/{child.name}/manifest.rs"
            if manifest_rel not in registered_owners:
                errors.append(
                    f"unregistered Rust tool manifest directory `{manifest_rel}` "
                    "(add to crates/soldr-core/src/core/tools/registry.json)"
                )


def _verify_platform_ops_completeness(
    reg: ToolRegistry,
    repo_root: Path,
    registered_owners: set[str],
    errors: list[str],
) -> None:
    ops_dir = repo_root / reg.rust_platform_ops_root
    if not ops_dir.is_dir():
        errors.append(
            f"rust_platform_ops_root `{reg.rust_platform_ops_root}` does not exist"
        )
        return
    for child in sorted(ops_dir.iterdir()):
        if not child.is_file() or child.suffix != _RS_EXT:
            continue
        if (
            child.name in PLATFORM_OPS_NON_TOOL_FILES
            or child.name.endswith(_RUST_TEST_SUFFIX)
            or child.name == _RUST_TESTS_NAME
        ):
            continue
        rel = f"{reg.rust_platform_ops_root}/{child.name}"
        if rel not in registered_owners:
            errors.append(
                f"unregistered soldr-platform ops manifest `{rel}` "
                "(add to crates/soldr-core/src/core/tools/registry.json)"
            )


def _verify_python_manifest_completeness(
    reg: ToolRegistry,
    repo_root: Path,
    registered_owners: set[str],
    errors: list[str],
) -> None:
    for py_root_rel in reg.python_manifest_roots:
        py_dir = repo_root / py_root_rel
        if not py_dir.is_dir():
            errors.append(f"python_manifest_roots entry `{py_root_rel}` does not exist")
            continue
        for child in sorted(py_dir.iterdir()):
            if child.is_file() and child.name.endswith(_PY_MANIFEST_SUFFIX):
                rel = f"{py_root_rel}/{child.name}"
                if rel not in registered_owners:
                    errors.append(
                        f"unregistered Python tool manifest `{rel}` "
                        "(add to crates/soldr-core/src/core/tools/registry.json)"
                    )
    for py_file_rel in reg.python_manifest_files:
        if not (repo_root / py_file_rel).is_file():
            errors.append(f"python_manifest_files entry `{py_file_rel}` does not exist")
        elif py_file_rel not in registered_owners:
            errors.append(
                f"unregistered Python manifest file `{py_file_rel}` "
                "(add to crates/soldr-core/src/core/tools/registry.json)"
            )


def validate_registry_against_workspace(
    reg: ToolRegistry, repo_root: Path
) -> list[str]:
    """Validate schema, on-disk paths, 1:1 completeness across all 5 roots + Python,
    `FORBIDDEN_FIXED_TOOLS` parity, and `soldr-platform` leaf dependency direction."""
    errors = validate_registry_schema(reg)
    registered_owners = _collect_and_verify_declared_paths(reg, repo_root, errors)
    _verify_rust_manifest_completeness(reg, repo_root, registered_owners, errors)
    _verify_platform_ops_completeness(reg, repo_root, registered_owners, errors)
    _verify_python_manifest_completeness(reg, repo_root, registered_owners, errors)

    passthrough_path = repo_root / PASSTHROUGH_MOD_REL
    if passthrough_path.is_file():
        errors.extend(
            check_passthrough_forbidden_parity(
                reg, passthrough_path.read_text(encoding="utf-8")
            )
        )
    else:
        errors.append(f"missing {PASSTHROUGH_MOD_REL.as_posix()} for parity check")

    platform_cargo_path = repo_root / PLATFORM_CARGO_REL
    if platform_cargo_path.is_file():
        errors.extend(
            validate_platform_leaf_cargo_toml(
                platform_cargo_path.read_text(encoding="utf-8")
            )
        )
    else:
        errors.append(f"missing {PLATFORM_CARGO_REL.as_posix()} for leaf check")

    return errors


def _is_ident_char(ch: str) -> bool:
    return ch.isalnum() or ord(ch) == 95


def _is_manifest_filename(name: str) -> bool:
    return (
        name in MANIFEST_EXACT_NAMES
        or name.endswith("_manifest.rs")
        or name.endswith("_manifest_tests.rs")
        or name.endswith("_manifest_conformance_tests.rs")
    )


def _contains_ident(line: str, ident: str) -> bool:
    start = 0
    while True:
        pos = line.find(ident, start)
        if pos < 0:
            return False
        left_ok = pos == 0 or not _is_ident_char(line[pos - 1])
        end = pos + len(ident)
        right_ok = end == len(line) or not _is_ident_char(line[end])
        if left_ok and right_ok:
            return True
        start = end


def _audit_tool_manifest_file(
    tool_name: str, tool_dir: Path, mask_fn: Callable[[str], str]
) -> list[str]:
    manifest_path = tool_dir / "manifest.rs"
    if not manifest_path.is_file():
        return [
            f"tools/{tool_name}: missing required manifest.rs implementing ToolManifest (soldr#5524)"
        ]
    violations: list[str] = []
    manifest_text = manifest_path.read_text(encoding="utf-8")
    masked = mask_fn(manifest_text)
    if MANIFEST_IMPL_TOKEN not in masked or MANIFEST_RENDER_TOKEN not in masked:
        violations.append(
            f"tools/{tool_name}/manifest.rs: must implement ToolManifest with fn render(...) (soldr#5524)"
        )
    test_corpus = manifest_text
    for sibling in sorted(tool_dir.glob("*manifest_tests.rs")):
        test_corpus += "\n" + sibling.read_text(encoding="utf-8")
    has_golden = (
        GOLDEN_TEST_ATTR in test_corpus
        and any(tok in test_corpus for tok in GOLDEN_RENDER_TOKENS)
        and any(tok in test_corpus for tok in GOLDEN_ASSERT_TOKENS)
    )
    if not has_golden:
        violations.append(
            f"tools/{tool_name}/manifest.rs: missing golden argv unit tests (soldr#5524)"
        )
    return violations


def audit_tool_client_file(
    tools_root: Path,
    rs_file: Path,
    strip_cfg_test_fn: Callable[[str], str],
    mask_fn: Callable[[str], str],
) -> list[str]:
    rel = f"tools/{rs_file.relative_to(tools_root).as_posix()}"
    raw = rs_file.read_text(encoding="utf-8")
    is_fixture = rs_file.name in FIXTURE_EXACT_NAMES or rs_file.name.endswith(
        "_fixture.rs"
    )
    scoped = raw if is_fixture else strip_cfg_test_fn(raw)
    masked_client = mask_fn(scoped)
    violations: list[str] = []
    for match in _CLIENT_ARGV.finditer(masked_client):
        line_no = masked_client.count("\n", 0, match.start()) + 1
        violations.append(
            f"{rel}:{line_no}: `{match[0]}` forbidden outside manifest.rs / *_manifest.rs (soldr#5524)"
        )
    for match in _RAW_PROTOCOL.finditer(masked_client):
        line_no = masked_client.count("\n", 0, match.start()) + 1
        violations.append(
            f"{rel}:{line_no}: raw argv wrapper; accept a typed operation instead (soldr#5524)"
        )
    for lineno, line in enumerate(masked_client.splitlines(), 1):
        for escape in RUST_ESCAPE_IDENTS:
            if _contains_ident(line, escape):
                violations.append(
                    f"{rel}:{lineno}: raw argv escape hatch `{escape}` forbidden in tool clients (soldr#5524)"
                )
    return violations


def audit_tool_manifest_boundary(
    tools_root: Path,
    strip_cfg_test_fn: Callable[[str], str],
    mask_fn: Callable[[str], str],
) -> list[str]:
    """Verify #5524 ToolManifest boundary under one Rust tool root."""
    mod_rs = tools_root / "mod.rs"
    if not mod_rs.is_file():
        return [f"{tools_root}: missing tools/mod.rs"]
    masked_mod = mask_fn(mod_rs.read_text(encoding="utf-8"))
    declared_mods = {
        match.group(1)
        for line in masked_mod.splitlines()
        if (match := _MOD_DECL_RE.match(line)) is not None
    }
    actual_dirs = sorted(entry.name for entry in tools_root.iterdir() if entry.is_dir())
    violations: list[str] = []
    for name in actual_dirs:
        if name not in declared_mods:
            violations.append(
                f"tools/{name}: orphaned tool directory not declared in tools/mod.rs (soldr#5521, #5524)"
            )
    for mod_name in sorted(declared_mods):
        if (
            not (tools_root / mod_name).is_dir()
            and not (tools_root / f"{mod_name}.rs").is_file()
        ):
            violations.append(
                f"tools/mod.rs: declares `mod {mod_name};` but no matching module exists (soldr#5521)"
            )
    for tool_name in actual_dirs:
        tool_dir = tools_root / tool_name
        violations.extend(_audit_tool_manifest_file(tool_name, tool_dir, mask_fn))
        for rs_file in sorted(tool_dir.rglob("*.rs")):
            if not _is_manifest_filename(rs_file.name):
                violations.extend(
                    audit_tool_client_file(
                        tools_root, rs_file, strip_cfg_test_fn, mask_fn
                    )
                )
    return violations


def audit_platform_ops_root(
    ops_root: Path,
    strip_cfg_test_fn: Callable[[str], str],
    mask_fn: Callable[[str], str],
) -> list[str]:
    """Verify #5660 PlatformManifest boundary under `crates/soldr-platform/src/platform/ops/`."""
    mod_rs = ops_root / PLATFORM_OPS_MOD_FILE
    if not mod_rs.is_file():
        return [f"{ops_root}: missing ops/mod.rs"]
    masked_mod = mask_fn(mod_rs.read_text(encoding="utf-8"))
    declared_mods = {
        match.group(1)
        for line in masked_mod.splitlines()
        if (match := _MOD_DECL_RE.match(line)) is not None
    }
    violations: list[str] = []
    has_golden_plan_tests = False
    for rs_file in sorted(ops_root.rglob("*.rs")):
        if rs_file.name == PLATFORM_OPS_MOD_FILE:
            continue
        if (
            rs_file.name.endswith(PLATFORM_OPS_TEST_SUFFIX)
            or rs_file.name == PLATFORM_OPS_TESTS_FILE
        ):
            text = rs_file.read_text(encoding="utf-8")
            if GOLDEN_TEST_ATTR in text and any(
                tok in text for tok in PLATFORM_OPS_PLAN_TOKENS
            ):
                has_golden_plan_tests = True
            continue
        if rs_file.parent == ops_root and rs_file.stem not in declared_mods:
            violations.append(
                f"platform/ops/{rs_file.name}: orphaned ops module not declared in platform/ops/mod.rs (soldr#5660)"
            )
        violations.extend(
            audit_tool_client_file(ops_root, rs_file, strip_cfg_test_fn, mask_fn)
        )
    if not has_golden_plan_tests:
        violations.append(
            "platform/ops: missing golden InvocationPlan unit tests (`#[test]` asserting `.program()`/`.args()`) (soldr#5660)"
        )
    return violations


def audit_all_tool_roots(
    repo_root: Path,
    tool_manifest_roots: tuple[Path, ...],
    platform_ops_root: Path,
    strip_cfg_test_fn: Callable[[str], str],
    mask_fn: Callable[[str], str],
) -> list[str]:
    """Verify ToolManifest / PlatformManifest boundaries across all 5 Rust tool roots (soldr#5716)."""
    violations: list[str] = []
    for root_rel in tool_manifest_roots:
        root_dir = repo_root / root_rel
        if not root_dir.is_dir():
            violations.append(
                f"{root_rel.as_posix()}: expected typed tool root directory does not exist (soldr#5660)"
            )
            continue
        for item in audit_tool_manifest_boundary(root_dir, strip_cfg_test_fn, mask_fn):
            violations.append(f"[{root_rel.as_posix()}] {item}")
    ops_dir = repo_root / platform_ops_root
    if not ops_dir.is_dir():
        violations.append(
            f"{platform_ops_root.as_posix()}: expected platform ops root directory does not exist (soldr#5660)"
        )
    else:
        for item in audit_platform_ops_root(ops_dir, strip_cfg_test_fn, mask_fn):
            violations.append(f"[{platform_ops_root.as_posix()}] {item}")
    return violations
