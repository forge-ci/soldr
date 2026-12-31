#!/usr/bin/env python3
"""Install exact target-native tools from the hash-pinned toolchain catalogue."""

# pyright: strict

from __future__ import annotations

import argparse
import hashlib
import http.client
import json
import shutil
import sys
import tarfile
import tempfile
import time
import urllib.error
import urllib.request
import zipfile
from collections.abc import Callable, Iterator, Mapping, Sequence
from dataclasses import dataclass
from enum import Enum
from pathlib import Path, PurePosixPath
from typing import Any, NamedTuple, TypeAlias, TypedDict, TypeGuard, TypeVar, cast
from urllib.parse import urlsplit

# Ensure sibling and source-relative imports resolve under `python -I` too.
_BOOT_ROOT = Path(__file__).resolve().parents[2]
for _p in (
    Path(__file__).resolve().parent,
    _BOOT_ROOT / "src",
    _BOOT_ROOT / "ci",
):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))

# pylint: disable-next=wrong-import-position,wrong-import-order
from _ci_domain import is_windows_host  # noqa: E402
from _tools.targets import (  # noqa: E402  # pylint: disable=wrong-import-position
    load_release_included_triples,
    try_parse_target_triple,
)
from catalogue_http import (  # noqa: E402  # pylint: disable=wrong-import-position
    OriginFetchError,
    display_url,
    is_failover_error,
    open_url,
    toolchain_origins,
    validate_https_url,
    with_origin_failover,
)

import soldr._env as _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._process import (  # noqa: E402  # pylint: disable=wrong-import-position
    run_captured,
)

CATALOGUE_V2_DOC_NAME = "catalogue.v2.json"
CATALOGUE_V2_URL_ENV_VAR = "SOLDR_TOOLCHAIN_CATALOGUE_V2_URL"


class _CataloguedTool(Enum):
    CARGO_DYLINT = "cargo-dylint"
    DYLINT_LINK = "dylint-link"
    OTHER = "other"


def parse_catalogued_tool(raw: str) -> _CataloguedTool:
    if raw == "cargo-dylint":
        return _CataloguedTool.CARGO_DYLINT
    if raw == "dylint-link":
        return _CataloguedTool.DYLINT_LINK
    return _CataloguedTool.OTHER


_ASSETS_BRANCH = "assets"
_PUBLIC_SLOTS = frozenset({"public-a", "public-b"})
_DRIVE_COLON = ":"


def _valid_publication_source(source: JsonObject) -> bool:
    return (
        source.get("branch") == _ASSETS_BRANCH
        and valid_git_object(source.get("commit"))
        and valid_git_object(source.get("tree"))
    )


def _valid_publication_slot(slot: JsonObject) -> bool:
    return (
        slot.get("slot") in _PUBLIC_SLOTS
        and valid_git_object(slot.get("commit"))
        and valid_git_object(slot.get("tree"))
    )


SUPPORTED_TARGETS: set[str] = {t.as_str() for t in load_release_included_triples()}


@dataclass(frozen=True)
class InstallSettings:
    download_timeout_secs: int = 120
    smoke_timeout_secs: int = 30
    download_attempts: int = 3
    retry_base_delay_secs: float = 0.5


INSTALL = InstallSettings()


@dataclass(frozen=True)
class CatalogueLimits:
    max_part_bytes: int = 95 * 1024 * 1024
    max_parts: int = 4096
    max_asset_bytes: int = 8 * 1024 * 1024 * 1024 * 1024


CATALOGUE = CatalogueLimits()
CATALOGUE_CAPABILITY = 2

T = TypeVar("T")

JsonValue: TypeAlias = (
    str | int | float | bool | None | list["JsonValue"] | dict[str, "JsonValue"]
)


class JsonDict(dict[str, Any]):
    """Typed JSON object boundary (PY-002)."""


@dataclass(frozen=True)
class JsonObject:
    """A strictly parsed JSON object whose schema is validated field by field."""

    fields: Mapping[str, JsonValue]

    def get(self, key: str, default: Any = None) -> Any:
        return self.fields.get(key, default)

    def __getitem__(self, key: str) -> Any:
        return self.fields[key]

    def __iter__(self) -> Iterator[str]:
        return iter(self.fields)

    def __contains__(self, key: object) -> bool:
        return key in self.fields


@dataclass(frozen=True)
class CataloguePart:
    """One verified multipart segment of a catalogued release asset."""

    number: int
    size_bytes: int
    sha256: str
    urls: tuple[str, ...]


@dataclass(frozen=True)
class CatalogueEntry:
    """One validated catalogue-v2 entry with typed transport metadata."""

    owner: str
    repo: str
    tag: str
    asset: str
    size_bytes: int
    sha256: str
    urls: tuple[str, ...] = ()
    parts: tuple[CataloguePart, ...] = ()
    min_client_version: int | None = None
    source_path: str | None = None


class InstalledToolPayload(TypedDict):
    """JSON wire payload for one installed tool."""

    tool: str
    asset: str
    sha256: str
    version_output: str


@dataclass(frozen=True)
class PartIdentity:
    """Size and content identity of one published or catalogued part."""

    size_bytes: int
    ident: str


@dataclass(frozen=True)
class AssetIdentity:
    """Logical catalogue identity of one release asset."""

    owner: str
    repo: str
    tag: str
    asset: str


@dataclass(frozen=True)
class InstalledTool:
    """One verified and smoke-tested installed tool."""

    tool: str
    asset: str
    sha256: str
    version_output: str

    def to_payload(self) -> InstalledToolPayload:
        return {
            "tool": self.tool,
            "asset": self.asset,
            "sha256": self.sha256,
            "version_output": self.version_output,
        }


def retry_network(action: Callable[[], T], *, label: str) -> T:
    """Retry bounded transient I/O failures without weakening verification."""
    for attempt in range(1, INSTALL.download_attempts + 1):
        try:
            return action()
        except (
            urllib.error.URLError,
            TimeoutError,
            ConnectionError,
            http.client.IncompleteRead,
        ) as error:
            if attempt == INSTALL.download_attempts:
                raise OriginFetchError(
                    f"{label} failed after {INSTALL.download_attempts} attempts: {type(error).__name__}",
                    failover=is_failover_error(error),
                ) from None
            time.sleep(INSTALL.retry_base_delay_secs * (2 ** (attempt - 1)))
    raise AssertionError("retry loop exhausted without returning or raising")


def asset_name(tool: str, version: str, target: str) -> str:
    if target not in SUPPORTED_TARGETS:
        raise SystemExit(f"unsupported catalogue target: {target}")
    bare_version = version.removeprefix("v")
    return f"{tool}-{bare_version}-{target}.tar.gz"


def valid_sha256(value: object) -> bool:
    return (
        isinstance(value, str)
        and len(value) == 64
        and all(char in "0123456789abcdef" for char in value)
    )


def positive_int(value: object) -> TypeGuard[int]:
    return isinstance(value, int) and not isinstance(value, bool) and value > 0


def valid_git_object(value: object) -> bool:
    return (
        isinstance(value, str)
        and len(value) == 40
        and all(char in "0123456789abcdef" for char in value)
    )


def valid_generation(value: object) -> bool:
    return (
        isinstance(value, str)
        and bool(value)
        and len(value) <= 256
        and all(char.isascii() and (char.isalnum() or char in "._:-") for char in value)
    )


def strict_json_document(raw: bytes, *, label: str) -> JsonObject:
    def reject_duplicate_keys(
        pairs: Sequence[Sequence[JsonValue]],
    ) -> dict[str, JsonValue]:
        document: dict[str, JsonValue] = {}
        for pair in pairs:
            if len(pair) != 2 or not isinstance(pair[0], str):
                raise ValueError(f"invalid JSON object pair {pair!r}")
            key, value = pair[0], pair[1]
            if key in document:
                raise ValueError(f"duplicate JSON key {key!r}")
            document[key] = value
        return document

    def reject_nonfinite_number(value: str) -> None:
        raise ValueError(f"non-finite JSON number {value}")

    try:
        payload: object = json.loads(
            raw.decode("utf-8"),
            object_pairs_hook=reject_duplicate_keys,
            parse_constant=reject_nonfinite_number,
        )
    except (UnicodeDecodeError, ValueError) as error:
        raise SystemExit(f"{label} is not strict UTF-8 JSON: {error}") from error
    if not isinstance(payload, dict):
        raise SystemExit(f"{label} is not a JSON object")
    return JsonObject(cast(JsonDict, payload))


def canonical_json_sha256(value: object) -> str:
    encoded = json.dumps(
        value, ensure_ascii=False, separators=(",", ":"), sort_keys=True
    ).encode("utf-8")
    return hashlib.sha256(encoded).hexdigest()


def require_exact_keys(
    value: object, *, required: set[str], optional: set[str] | None = None, label: str
) -> JsonObject:
    if isinstance(value, JsonObject):
        value = value.fields
    if not isinstance(value, dict):
        raise SystemExit(f"{label} is not an object")
    mapping = cast(JsonDict, value)
    keys = set(mapping)
    allowed = required | (optional or set())
    if not required <= keys or not keys <= allowed:
        raise SystemExit(f"{label} has missing or unknown fields")
    return JsonObject(mapping)


def safe_source_path(value: object) -> bool:
    if not isinstance(value, str) or not value or value.startswith("/"):
        return False
    return not any(part in {"", ".", ".."} for part in value.split("/"))


def parse_catalogue_entry(entry: JsonObject, *, asset: str) -> CatalogueEntry:  # noqa: C901
    """Validate the catalogue-v2 direct/multipart transport union into a typed record."""
    size_bytes = entry.get("size_bytes")
    if not positive_int(size_bytes) or size_bytes > CATALOGUE.max_asset_bytes:
        raise SystemExit(f"catalogue row {asset} has invalid size_bytes")
    sha = entry.get("sha256")
    if not valid_sha256(sha) or not isinstance(sha, str):
        raise SystemExit(f"catalogue row {asset} has no valid sha256")
    owner = entry.get("owner")
    repo = entry.get("repo")
    tag = entry.get("tag")
    entry_asset = entry.get("asset")
    if any(
        not isinstance(val, str) or not val for val in (owner, repo, tag, entry_asset)
    ):
        raise SystemExit(f"catalogue row {asset} has invalid identity fields")
    assert (
        isinstance(owner, str)
        and isinstance(repo, str)
        and isinstance(tag, str)
        and isinstance(entry_asset, str)
    )

    urls_obj: object = entry.get("urls")
    parts_obj: object = entry.get("parts")
    urls: list[object] = (
        cast(list[object], urls_obj) if isinstance(urls_obj, list) else []
    )
    parts: list[object] = (
        cast(list[object], parts_obj) if isinstance(parts_obj, list) else []
    )
    if (urls_obj not in (None, []) and not isinstance(urls_obj, list)) or (
        parts_obj not in (None, []) and not isinstance(parts_obj, list)
    ):
        raise SystemExit(f"catalogue row {asset} has invalid transport data")
    if bool(urls) == bool(parts):
        raise SystemExit(
            f"catalogue row {asset} must contain exactly one transport shape"
        )
    if urls:
        if any(not isinstance(url, str) or not url for url in urls):
            raise SystemExit(f"catalogue row {asset} has invalid download URLs")
        if entry.get("source_path") is not None:
            raise SystemExit(f"catalogue row {asset} direct transport has source_path")
        validated_urls: list[str] = []
        for url in urls:
            validated_urls.append(
                validate_https_url(url, label=f"catalogue row {asset}")
            )
        return CatalogueEntry(
            owner=owner,
            repo=repo,
            tag=tag,
            asset=entry_asset,
            size_bytes=size_bytes,
            sha256=sha,
            urls=tuple(validated_urls),
        )

    if len(parts) > CATALOGUE.max_parts:
        raise SystemExit(f"catalogue row {asset} has too many parts")
    min_client_version = entry.get("min_client_version")
    if min_client_version != CATALOGUE_CAPABILITY:
        raise SystemExit(
            f"catalogue row {asset} requires min_client_version {CATALOGUE_CAPABILITY}"
        )
    source_path = entry.get("source_path")
    if not safe_source_path(source_path) or not isinstance(source_path, str):
        raise SystemExit(f"catalogue row {asset} has invalid source_path")
    total_size = 0
    parsed_parts: list[CataloguePart] = []
    for expected_number, raw_part in enumerate(parts, start=1):
        if not isinstance(raw_part, dict):
            raise SystemExit(f"catalogue row {asset} has invalid multipart data")
        part = cast(JsonDict, raw_part)
        require_exact_keys(
            part,
            required={"number", "size_bytes", "sha256", "urls"},
            label=f"catalogue row {asset} part {expected_number}",
        )
        part_number: object = part.get("number")
        if (
            not isinstance(part_number, int)
            or isinstance(part_number, bool)
            or part_number != expected_number
        ):
            raise SystemExit(f"catalogue row {asset} has non-contiguous parts")
        part_size: object = part.get("size_bytes")
        if not positive_int(part_size) or part_size > CATALOGUE.max_part_bytes:
            raise SystemExit(
                f"catalogue row {asset} part {expected_number} has invalid size_bytes"
            )
        part_sha = part.get("sha256")
        if not valid_sha256(part_sha) or not isinstance(part_sha, str):
            raise SystemExit(
                f"catalogue row {asset} part {expected_number} has no valid sha256"
            )
        part_urls_obj: object = part.get("urls")
        if (
            not isinstance(part_urls_obj, list)
            or not part_urls_obj
            or any(
                not isinstance(url, str) or not url
                for url in cast(list[object], part_urls_obj)
            )
        ):
            raise SystemExit(
                f"catalogue row {asset} part {expected_number} has invalid URLs"
            )
        validated_part_urls: list[str] = []
        for url in cast(list[object], part_urls_obj):
            validated_part_urls.append(
                validate_https_url(
                    url, label=f"catalogue row {asset} part {expected_number}"
                )
            )
        parsed_parts.append(
            CataloguePart(
                number=part_number,
                size_bytes=part_size,
                sha256=part_sha,
                urls=tuple(validated_part_urls),
            )
        )
        total_size += part_size
    if total_size != size_bytes:
        raise SystemExit(
            f"catalogue row {asset} multipart size mismatch: "
            f"expected {size_bytes}, got {total_size}"
        )
    return CatalogueEntry(
        owner=owner,
        repo=repo,
        tag=tag,
        asset=entry_asset,
        size_bytes=size_bytes,
        sha256=sha,
        parts=tuple(parsed_parts),
        min_client_version=CATALOGUE_CAPABILITY,
        source_path=source_path,
    )


def validate_transport(entry: JsonObject, *, asset: str) -> None:
    """Validate the catalogue-v2 direct/multipart transport union."""
    parse_catalogue_entry(entry, asset=asset)


def select_entry(
    catalogue: JsonObject, *, tool: str, version: str, target: str
) -> JsonObject:
    expected = asset_name(tool, version, target)
    entries_obj: object = catalogue.get("entries")
    if not isinstance(entries_obj, list):
        raise SystemExit("catalogue has no entries list")
    entries = cast(list[JsonDict], entries_obj)
    matches = [entry for entry in entries if entry.get("asset") == expected]
    if len(matches) != 1:
        raise SystemExit(
            f"catalogue must contain exactly one {expected} row; found {len(matches)}"
        )
    entry = matches[0]
    if not valid_sha256(entry.get("sha256")):
        raise SystemExit(f"catalogue row {expected} has no valid sha256")
    selected = JsonObject(entry)
    validate_transport(selected, asset=expected)
    return selected


def fetch_bytes(url: str, *, label: str) -> bytes:
    def read() -> bytes:
        request = urllib.request.Request(url, headers={"Accept-Encoding": "identity"})
        with open_url(request, timeout=INSTALL.download_timeout_secs) as response:
            return cast(bytes, response.read())

    return retry_network(read, label=label)


def validate_publication_state_url(value: object, generation: str) -> str:
    url = validate_https_url(value, label="catalogue publication_state")
    parsed = urlsplit(url)
    expected = f"/generations/{generation}/publish-state.v1.json"
    if (
        parsed.query
        or parsed.fragment
        or not parsed.path.endswith(expected)
        or any(part in {".", ".."} for part in parsed.path.split("/"))
    ):
        raise SystemExit(
            "catalogue publication_state URL is not immutable and generation-qualified"
        )
    return url


def validate_publication_state(  # noqa: C901
    state: JsonObject, *, generation: str, catalogue_sha256: str
) -> None:
    require_exact_keys(
        state,
        required={
            "schema_version",
            "generation",
            "source",
            "active",
            "previous",
            "catalogue_sha256",
            "assets_by_sha256",
            "logical_assets",
            "partitioner_default",
            "published_at",
            "retained_generations",
            "parts_by_sha256",
        },
        label="publication state",
    )
    if (
        state.get("schema_version") != 1
        or state.get("generation") != generation
        or state.get("catalogue_sha256") != catalogue_sha256
    ):
        raise SystemExit("publication state does not bind this catalogue generation")

    source = require_exact_keys(
        state["source"],
        required={"branch", "commit", "tree"},
        label="publication state source",
    )
    if not _valid_publication_source(source):
        raise SystemExit("publication state has invalid source identity")

    slots: list[JsonObject] = []
    for slot_name in ("active", "previous"):
        slot = require_exact_keys(
            state[slot_name],
            required={"slot", "commit", "tree"},
            label=f"publication state {slot_name}",
        )
        if not _valid_publication_slot(slot):
            raise SystemExit(f"publication state has invalid {slot_name} slot")
        slots.append(slot)
    if slots[0]["slot"] == slots[1]["slot"]:
        raise SystemExit("publication state active and previous slots are identical")

    partitioner = require_exact_keys(
        state["partitioner_default"],
        required={"version", "target_bytes", "max_bytes"},
        label="publication state partitioner_default",
    )
    if (
        partitioner.get("version") != 1
        or not positive_int(partitioner.get("target_bytes"))
        or partitioner["target_bytes"] > CATALOGUE.max_part_bytes
        or partitioner.get("max_bytes") != CATALOGUE.max_part_bytes
    ):
        raise SystemExit("publication state has invalid default partitioner")

    if not positive_int(state.get("published_at")):
        raise SystemExit("publication state has invalid published_at")
    retained_obj: object = state["retained_generations"]
    if not isinstance(retained_obj, list) or not retained_obj:
        raise SystemExit("publication state has no retained generations")
    retained = cast(list[object], retained_obj)
    retained_names: set[str] = set()
    for row in retained:
        retained_row = require_exact_keys(
            row,
            required={"generation", "published_at"},
            label="publication state retained generation",
        )
        name = retained_row.get("generation")
        if (
            not valid_generation(name)
            or not positive_int(retained_row.get("published_at"))
            or name in retained_names
        ):
            raise SystemExit("publication state has invalid retained generation")
        retained_names.add(str(name))
    if generation not in retained_names:
        raise SystemExit("publication state does not retain its current generation")

    assets_obj: object = state["assets_by_sha256"]
    logical_assets_obj: object = state["logical_assets"]
    part_index_obj: object = state["parts_by_sha256"]
    if not (
        isinstance(assets_obj, dict)
        and isinstance(logical_assets_obj, dict)
        and isinstance(part_index_obj, dict)
    ):
        raise SystemExit("publication state identity tables are invalid")
    assets = cast(JsonDict, assets_obj)
    logical_assets = cast(JsonDict, logical_assets_obj)
    part_index = cast(JsonDict, part_index_obj)

    expected_part_index: dict[str, PartIdentity] = {}
    for asset_sha, raw_asset in assets.items():
        published = require_exact_keys(
            raw_asset,
            required={"size_bytes", "partitioner", "parts"},
            label=f"publication asset {asset_sha}",
        )
        published_partitioner = require_exact_keys(
            published["partitioner"],
            required={"version", "target_bytes"},
            label=f"publication asset {asset_sha} partitioner",
        )
        asset_size = published.get("size_bytes")
        target_bytes = published_partitioner.get("target_bytes")
        parts_list_obj: object = published.get("parts")
        if (
            not valid_sha256(asset_sha)
            or not positive_int(asset_size)
            or asset_size > CATALOGUE.max_asset_bytes
            or published_partitioner.get("version") != 1
            or not positive_int(target_bytes)
            or target_bytes > CATALOGUE.max_part_bytes
            or not isinstance(parts_list_obj, list)
            or not parts_list_obj
            or len(cast(list[object], parts_list_obj)) > CATALOGUE.max_parts
        ):
            raise SystemExit(f"publication asset {asset_sha} is invalid")
        parts_list = cast(list[object], parts_list_obj)
        total_size = 0
        for expected_number, raw_part in enumerate(parts_list, start=1):
            part = require_exact_keys(
                raw_part,
                required={"number", "sha256", "size_bytes", "path", "git_blob"},
                label=f"publication asset {asset_sha} part {expected_number}",
            )
            part_size = part.get("size_bytes")
            part_sha = part.get("sha256")
            expected_path = f"sha256/{asset_sha}/{expected_number:04d}-{part_sha}.part"
            if (
                part.get("number") != expected_number
                or not valid_sha256(part_sha)
                or not positive_int(part_size)
                or part_size > CATALOGUE.max_part_bytes
                or (expected_number < len(parts_list) and part_size != target_bytes)
                or (expected_number == len(parts_list) and part_size > target_bytes)
                or part.get("path") != expected_path
                or not valid_git_object(part.get("git_blob"))
            ):
                raise SystemExit(
                    f"publication asset {asset_sha} part {expected_number} is invalid"
                )
            identity = PartIdentity(part_size, str(part["git_blob"]))
            previous = expected_part_index.setdefault(str(part_sha), identity)
            if previous != identity:
                raise SystemExit("publication state has conflicting part identities")
            total_size += part_size
        if total_size != asset_size:
            raise SystemExit(f"publication asset {asset_sha} has invalid total size")

    if set(part_index) != set(expected_part_index):
        raise SystemExit("publication state part index is incomplete")
    for part_sha, identity in expected_part_index.items():
        row = require_exact_keys(
            part_index[part_sha],
            required={"size_bytes", "git_blob"},
            label=f"publication part index {part_sha}",
        )
        if (row.get("size_bytes"), row.get("git_blob")) != (
            identity.size_bytes,
            identity.ident,
        ):
            raise SystemExit(f"publication part index {part_sha} is invalid")

    logical_oids: set[str] = set()
    for logical_key, raw_logical in logical_assets.items():
        logical = require_exact_keys(
            raw_logical,
            required={
                "source_path",
                "asset",
                "source_oid_sha256",
                "source_size_bytes",
                "metadata_fingerprint",
                "provenance",
            },
            label=f"publication logical asset {logical_key!r}",
        )
        oid = logical.get("source_oid_sha256")
        size = logical.get("source_size_bytes")
        provenance_obj: object = logical.get("provenance")
        published_obj: object = assets.get(str(oid)) if isinstance(oid, str) else None
        if (
            not logical_key
            or not safe_source_path(logical.get("source_path"))
            or not isinstance(logical.get("asset"), str)
            or not logical["asset"]
            or not valid_sha256(oid)
            or not valid_sha256(logical.get("metadata_fingerprint"))
            or not positive_int(size)
            or size > CATALOGUE.max_asset_bytes
            or not isinstance(provenance_obj, dict)
            or not provenance_obj
            or any(
                not isinstance(key, str) or not key
                for key in cast(dict[object, object], provenance_obj)
            )
            or not isinstance(published_obj, dict)
            or cast(JsonDict, published_obj).get("size_bytes") != size
        ):
            raise SystemExit(f"publication logical asset {logical_key!r} is invalid")
        logical_oids.add(str(oid))
    if logical_oids != set(assets):
        raise SystemExit("publication state logical and payload identities differ")


def bind_catalogue_entries(catalogue: JsonObject, state: JsonObject) -> None:  # noqa: C901
    entries_obj: object = catalogue.get("entries")
    logical_assets = cast(JsonDict, state["logical_assets"])
    if not isinstance(entries_obj, list):
        raise SystemExit("catalogue has no entries list")
    entries = cast(list[object], entries_obj)
    source_paths: set[str] = set()
    logical_keys: set[str] = set()
    logical_rows: set[AssetIdentity] = set()
    direct_urls: set[str] = {str(catalogue["publication_state"]["url"])}
    part_urls: dict[str, PartIdentity] = {}

    for offset, raw_entry in enumerate(entries):
        entry = require_exact_keys(
            raw_entry,
            required={"owner", "repo", "tag", "asset", "size_bytes", "sha256"},
            optional={"urls", "parts", "min_client_version", "source_path"},
            label=f"catalogue entry {offset}",
        )
        asset = str(entry.get("asset") or f"entry {offset}")
        min_client_version = entry.get("min_client_version")
        if min_client_version is not None and (
            not isinstance(min_client_version, int)
            or isinstance(min_client_version, bool)
            or min_client_version != CATALOGUE_CAPABILITY
        ):
            raise SystemExit(f"catalogue row {asset} has invalid min_client_version")
        validate_transport(entry, asset=asset)

        identity = AssetIdentity(
            str(entry["owner"]),
            str(entry["repo"]),
            str(entry["tag"]),
            str(entry["asset"]),
        )
        if identity in logical_rows:
            raise SystemExit(f"catalogue row {asset} duplicates a logical identity")
        logical_rows.add(identity)

        urls: list[str] = cast(list[str], entry.get("urls") or [])
        if urls:
            for url in urls:
                if url in direct_urls or url in part_urls:
                    raise SystemExit(
                        f"catalogue row {asset} duplicates a transport URL"
                    )
                direct_urls.add(url)
            continue

        for part in cast(list[JsonDict], entry["parts"]):
            part_identity = PartIdentity(int(part["size_bytes"]), str(part["sha256"]))
            local_urls: set[str] = set()
            for url in cast(list[str], part["urls"]):
                if url in local_urls or url in direct_urls:
                    raise SystemExit(
                        f"catalogue row {asset} duplicates a transport URL"
                    )
                local_urls.add(url)
                previous = part_urls.setdefault(url, part_identity)
                if previous != part_identity:
                    raise SystemExit(
                        f"catalogue row {asset} reuses a URL for different bytes"
                    )

        source_path = str(entry["source_path"])
        if source_path in source_paths:
            raise SystemExit(f"catalogue row {asset} duplicates source_path")
        source_paths.add(source_path)
        logical_key = "\0".join(
            (identity.owner, identity.repo, identity.tag, identity.asset)
        )
        logical_obj: object = logical_assets.get(logical_key)
        if not isinstance(logical_obj, dict):
            raise SystemExit(f"publication state does not bind catalogue row {asset}")
        logical = cast(JsonDict, logical_obj)
        logical_asset = logical.get("asset")
        provenance = logical.get("provenance")
        identity_matches = asset == logical_asset or (
            asset == source_path and PurePosixPath(source_path).name == logical_asset
        )
        if (
            logical.get("source_path") != source_path
            or not identity_matches
            or logical.get("source_oid_sha256") != entry["sha256"]
            or logical.get("source_size_bytes") != entry["size_bytes"]
            or not isinstance(provenance, dict)
            or provenance
            != {
                "owner": entry["owner"],
                "repo": entry["repo"],
                "tag": entry["tag"],
                "asset": logical_asset,
            }
        ):
            raise SystemExit(f"publication state does not bind catalogue row {asset}")
        logical_keys.add(logical_key)

    if logical_keys != set(logical_assets):
        raise SystemExit("publication state has catalogue-orphan logical assets")


def fetch_catalogue(url: str) -> JsonObject:
    validate_https_url(url, label="toolchain catalogue")
    shown_url = display_url(url)
    raw = fetch_bytes(url, label=f"fetch toolchain catalogue {shown_url}")
    payload = strict_json_document(raw, label=f"toolchain catalogue {shown_url}")
    require_exact_keys(
        payload,
        required={"schema_version", "generation", "publication_state", "entries"},
        optional={"generated_at", "origin"},
        label="toolchain catalogue",
    )
    generation = payload.get("generation")
    if payload.get("schema_version") != 2 or not valid_generation(generation):
        raise SystemExit(
            "toolchain catalogue is not a canonical schema_version 2 object"
        )
    binding = require_exact_keys(
        payload["publication_state"],
        required={"generation", "url"},
        label="catalogue publication_state",
    )
    if binding.get("generation") != generation:
        raise SystemExit("catalogue publication_state generation does not match")
    state_url = validate_publication_state_url(binding.get("url"), str(generation))
    if payload.get("origin") is not None:
        validate_https_url(payload["origin"], label="catalogue origin")

    digest = canonical_json_sha256(payload.fields)
    shown_state_url = display_url(state_url)
    state_raw = fetch_bytes(
        state_url, label=f"fetch toolchain publication state {shown_state_url}"
    )
    state = strict_json_document(
        state_raw, label=f"toolchain publication state {shown_state_url}"
    )
    validate_publication_state(
        state, generation=str(generation), catalogue_sha256=digest
    )
    bind_catalogue_entries(payload, state)
    return payload


def sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def download_one_of(urls: Sequence[object], expected: str, output: Path) -> str:
    """Download one verified object, retrying availability failures by mirror."""
    last_error: SystemExit | None = None
    for raw_url in urls:
        url = str(raw_url)

        def transfer(source_url: str = url) -> None:
            output.unlink(missing_ok=True)
            request = urllib.request.Request(
                source_url, headers={"Accept-Encoding": "identity"}
            )
            with (
                open_url(request, timeout=INSTALL.download_timeout_secs) as response,
                output.open("wb") as handle,
            ):
                shutil.copyfileobj(response, handle)

        try:
            retry_network(transfer, label=f"download {display_url(url)}")
        except SystemExit as error:
            last_error = error
            continue
        actual = sha256(output)
        if actual != expected:
            raise SystemExit(
                f"catalogued asset sha256 mismatch: expected {expected}, got {actual}"
            )
        return url
    if last_error is not None:
        raise last_error
    raise SystemExit("catalogued asset has no download URL")


def download_verified(entry: CatalogueEntry | JsonObject, output: Path) -> None:
    if isinstance(entry, JsonObject):
        asset = str(entry.get("asset") or output.name)
        typed_entry = parse_catalogue_entry(entry, asset=asset)
    else:
        typed_entry = entry
    expected = typed_entry.sha256.lower()
    if not valid_sha256(expected):
        raise SystemExit(f"catalogue row {typed_entry.asset} has no valid sha256")
    expected_size = typed_entry.size_bytes
    temporary = output.with_suffix(output.suffix + ".part")
    part_paths: list[Path] = []

    try:
        if typed_entry.urls:
            download_one_of(typed_entry.urls, expected, temporary)
        else:
            with temporary.open("wb") as assembled:
                for part in typed_entry.parts:
                    part_path = output.with_name(
                        f"{output.name}.part-{part.number:04d}"
                    )
                    part_paths.append(part_path)
                    download_one_of(part.urls, part.sha256.lower(), part_path)
                    actual_size = part_path.stat().st_size
                    if actual_size != part.size_bytes:
                        raise SystemExit(
                            f"catalogued part {part.number} size mismatch: expected "
                            f"{part.size_bytes}, got {actual_size}"
                        )
                    with part_path.open("rb") as part_input:
                        shutil.copyfileobj(part_input, assembled)

        actual_size = temporary.stat().st_size
        if actual_size != expected_size:
            raise SystemExit(
                f"catalogued asset size mismatch: expected {expected_size}, got {actual_size}"
            )
        actual = sha256(temporary)
        if actual != expected:
            raise SystemExit(
                f"catalogued asset sha256 mismatch: expected {expected}, got {actual}"
            )
        temporary.replace(output)
    finally:
        temporary.unlink(missing_ok=True)
        for part_path in part_paths:
            part_path.unlink(missing_ok=True)


def safe_member(name: str) -> bool:
    normalized = name.replace("\\", "/")
    if normalized.startswith("/") or (
        len(normalized) >= 2 and normalized[1] == _DRIVE_COLON
    ):
        return False
    return ".." not in PurePosixPath(normalized).parts


def executable_name(tool: str, target: str) -> str:
    parsed = try_parse_target_triple(target)
    if parsed is not None:
        return f"{tool}{parsed.exe_suffix}"
    return f"{tool}.exe" if "-windows-" in target else tool


def extract_binary(archive: Path, *, tool: str, target: str, output_dir: Path) -> Path:
    expected = executable_name(tool, target)
    payload: bytes
    mode = 0o755

    if archive.name.endswith((".tar.gz", ".tgz")):
        with tarfile.open(archive, "r:gz") as handle:
            tar_members = handle.getmembers()
            if any(
                not safe_member(member.name) or member.issym() or member.islnk()
                for member in tar_members
            ):
                raise SystemExit(f"{archive.name} contains an unsafe path")
            tar_candidates = [
                member
                for member in tar_members
                if member.isfile() and PurePosixPath(member.name).name == expected
            ]
            if len(tar_candidates) != 1:
                raise SystemExit(
                    f"{archive.name} must contain exactly one {expected}; "
                    f"found {len(tar_candidates)}"
                )
            source = handle.extractfile(tar_candidates[0])
            if source is None:
                raise SystemExit(f"failed to read {expected} from {archive.name}")
            payload = source.read()
            mode = tar_candidates[0].mode
    elif archive.name.endswith(".zip"):
        with zipfile.ZipFile(archive) as handle:
            zip_members = handle.infolist()
            if any(not safe_member(member.filename) for member in zip_members):
                raise SystemExit(f"{archive.name} contains an unsafe path")
            zip_candidates = [
                member
                for member in zip_members
                if not member.is_dir()
                and PurePosixPath(member.filename.replace("\\", "/")).name == expected
            ]
            if len(zip_candidates) != 1:
                raise SystemExit(
                    f"{archive.name} must contain exactly one {expected}; "
                    f"found {len(zip_candidates)}"
                )
            payload = handle.read(zip_candidates[0])
    else:
        raise SystemExit(f"unsupported catalogue archive format: {archive.name}")

    output_dir.mkdir(parents=True, exist_ok=True)
    output = output_dir / expected
    temporary = output.with_suffix(output.suffix + ".part")
    temporary.write_bytes(payload)
    if not is_windows_host():
        temporary.chmod(mode | 0o111)
    temporary.replace(output)
    return output


# `link.exe` prints this banner before doing anything else, including before
# rejecting an option it does not understand.
MSVC_LINKER_BANNER = "Microsoft (R) Incremental Linker"


def _delegated_to_msvc_linker(tool: str, output: str) -> bool:
    """True when `dylint-link` reached MSVC's linker, whatever it exited with.

    `dylint-link` is a linker *wrapper*: it forwards its arguments to the
    platform linker. On Unix that is `cc`, which accepts `--version`. On MSVC
    it is `link.exe`, which does not -- it warns `LNK4044: unrecognized option
    '/-version'` and then fails `LNK1561: entry point must be defined`,
    because it was asked to link a program with no inputs.

    So requiring exit 0 here can never pass on Windows: the install aborts and
    leaves the tool uninstalled, which is why `dylint-link` could not be
    installed on an MSVC host at all. The banner is the real signal -- it says
    the wrapper resolved and handed off to a genuine linker, which is all this
    smoke can establish for a tool that has no version surface of its own.
    (The version string is already not checked for `dylint-link` below.)
    """
    return (
        parse_catalogued_tool(tool) is _CataloguedTool.DYLINT_LINK
        and MSVC_LINKER_BANNER in output
    )


def smoke_version(binary: Path, *, tool: str, version: str, target: str) -> str:
    parsed_tool = parse_catalogued_tool(tool)
    arguments = [str(binary), "--version"]
    if parsed_tool is _CataloguedTool.CARGO_DYLINT:
        arguments = [str(binary), "dylint", "--version"]
    environment = _env.snapshot()
    if parsed_tool is _CataloguedTool.DYLINT_LINK:
        environment["RUSTUP_TOOLCHAIN"] = f"nightly-{target}"
    result = run_captured(
        arguments,
        check=False,
        capture_output=True,
        env=_env.child_env(environment),
        text=True,
        timeout=INSTALL.smoke_timeout_secs,
    )
    output = "\n".join(part.strip() for part in (result.stdout, result.stderr) if part)
    if _delegated_to_msvc_linker(tool, output):
        return output
    wrong_version = (
        parsed_tool is not _CataloguedTool.DYLINT_LINK
        and version.removeprefix("v") not in output
    )
    if result.returncode != 0 or wrong_version:
        raise SystemExit(
            f"{tool} smoke failed: exit={result.returncode}, output={output!r}"
        )
    return output


def install_tools(
    *,
    catalogue: JsonObject,
    tools: list[str],
    version: str,
    target: str,
    output_dir: Path,
) -> list[InstalledTool]:
    installed: list[InstalledTool] = []
    with tempfile.TemporaryDirectory(prefix="soldr-catalogued-tools-") as temp:
        root = Path(temp)
        stage = root / "bin"
        for tool in tools:
            entry = select_entry(catalogue, tool=tool, version=version, target=target)
            archive = root / str(entry["asset"])
            download_verified(entry, archive)
            binary = extract_binary(archive, tool=tool, target=target, output_dir=stage)
            reported = smoke_version(binary, tool=tool, version=version, target=target)
            installed.append(
                InstalledTool(
                    tool=tool,
                    asset=str(entry["asset"]),
                    sha256=str(entry["sha256"]),
                    version_output=reported,
                )
            )

        output_dir.mkdir(parents=True, exist_ok=True)
        for tool in tools:
            name = executable_name(tool, target)
            destination = output_dir / name
            temporary = destination.with_suffix(destination.suffix + ".part")
            shutil.copy2(stage / name, temporary)
            temporary.replace(destination)
    return installed


def fetch_default_catalogue(catalogue_url: str | None) -> JsonObject:
    """Fetch the canonical catalogue from an explicit URL or the origin list.

    ``--catalogue-url`` or ``SOLDR_TOOLCHAIN_CATALOGUE_V2_URL`` is a single
    explicit endpoint. Otherwise each soldr-toolchain origin is tried in turn
    (redirect manifest, then built-ins), failing over only when an origin is
    unavailable; a catalogue that answers but does not validate stays fatal.
    """
    explicit = (
        catalogue_url
        or _env.get(_env.EnvKey.SOLDR_TOOLCHAIN_CATALOGUE_V2_URL, "").strip()
    )
    if explicit:
        return fetch_catalogue(explicit)
    return with_origin_failover(
        toolchain_origins(),
        lambda origin: fetch_catalogue(f"{origin}/{CATALOGUE_V2_DOC_NAME}"),
        label="soldr-toolchain catalogue",
    )


class _CliArgs(NamedTuple):
    tools: list[str]
    target: str
    version: str
    output_dir: Path
    catalogue_url: str | None


def parse_cli_args(parser: argparse.ArgumentParser) -> _CliArgs:
    raw = parser.parse_args()
    return _CliArgs(
        tools=raw.tools,
        target=raw.target,
        version=raw.version,
        output_dir=raw.output_dir,
        catalogue_url=raw.catalogue_url,
    )


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("tools", nargs="+")
    parser.add_argument("--target", required=True)
    parser.add_argument("--version", required=True)
    parser.add_argument("--output-dir", required=True, type=Path)
    parser.add_argument(
        "--catalogue-url",
        default=None,
        help=(
            "Explicit catalogue.v2.json URL. Default: "
            "SOLDR_TOOLCHAIN_CATALOGUE_V2_URL, else every soldr-toolchain origin "
            "in turn."
        ),
    )
    args = parse_cli_args(parser)

    result = install_tools(
        catalogue=fetch_default_catalogue(args.catalogue_url),
        tools=args.tools,
        version=args.version,
        target=args.target,
        output_dir=args.output_dir,
    )
    print(
        json.dumps(
            {"target": args.target, "tools": [item.to_payload() for item in result]},
            sort_keys=True,
        )
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
