#!/usr/bin/env python3
"""Optional S3-compatible remote cache for setup-soldr (stdlib only).

Off unless the caller sets the ``s3-bucket`` input *and* supplies
``SOLDR_S3_CACHE_ACCESS_KEY`` / ``SOLDR_S3_CACHE_SECRET_KEY`` from workflow
secrets. Without them ``restore`` reports ``enabled=false`` and the action
keeps using actions/cache exactly as before.

Layout: ``<family>/<key>.tar.zst`` for families ``setup`` (toolchain),
``build`` (build cache) and ``cook`` (``soldr cook`` dependency layers), where ``key`` is the cache key
``resolve_setup.py`` already computed, so its restore prefixes become S3
``ListObjectsV2`` prefixes (newest ``LastModified`` wins, as with
actions/cache).

Eviction is owned by the merge-queue singleton: only a ``merge_group`` run
sweeps the bucket down to ``s3-cache-limit``. Pull-request and push runs
only read and write their own keys, so concurrent runs never race a sweep.

When restore finds a family completely empty the remote was wiped; the save
step then *seeds* the runner-local L2 directory with its archive (and
re-uploads) instead of dropping the work.

Usage: ``s3_cache.py restore`` / ``s3_cache.py save`` (env-driven).
"""

# pyright: strict

from __future__ import annotations

import asyncio
import hashlib
import hmac
import json
import os
import re
import shutil
import sys
import tempfile
import urllib.error
import urllib.request
import xml.etree.ElementTree as ET
from collections.abc import Callable, Iterable, Mapping
from dataclasses import dataclass, field
from datetime import datetime, timedelta, timezone
from enum import Enum
from pathlib import Path
from typing import BinaryIO, NamedTuple, Protocol, TypedDict, Union, cast
from urllib.parse import quote

sys.path.insert(0, str(Path(__file__).resolve().parents[3] / "src"))
sys.path.insert(0, str(Path(__file__).resolve().parent))  # pyright: ignore[reportSysPathMutation]
import _network  # noqa: E402  # pylint: disable=wrong-import-position
from _bootstrap_manifest import (  # noqa: E402  # pylint: disable=wrong-import-position
    TarZstdMode,
)
from _bootstrap_tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncBootstrapToolsClient,
    BootstrapToolError,
)

import soldr._env as _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position

ACCESS_KEY_ENV = EnvKey.SOLDR_S3_CACHE_ACCESS_KEY.value
SECRET_KEY_ENV = EnvKey.SOLDR_S3_CACHE_SECRET_KEY.value
STATE_ENV = EnvKey.SOLDR_S3_CACHE_STATE.value
DEFAULT_LIMIT = "50G"
# Level-1 (Actions cache) budget. Distinct from DEFAULT_LIMIT, which is the
# level-2 bucket ceiling: leaving these shared meant an empty
# `gh-cache-budget` resolved to 50 GiB and placement always chose GitHub,
# so the second tier was unreachable by construction.
GH_CACHE_BUDGET_DEFAULT = "9G"
MIN_EVICT_AGE = timedelta(minutes=30)
FAMILIES = ("setup", "build", "cook")
SINGLETON_EVENT = "merge_group"
UNSIGNED_PAYLOAD = "UNSIGNED-PAYLOAD"

# (status, headers, body); body is bytes, a readable binary file or None.
RequestBody = Union[bytes, BinaryIO, None]


class HeaderMap(dict[str, str]):
    """HTTP header map at the S3/GitHub transport boundary (PY-002)."""


class FamilyStateMap(dict[str, object]):
    """Serialized family restore state record for JSON persistence (PY-002)."""


class HttpResponse(NamedTuple):
    """Typed HTTP transport response tuple (status, headers, body)."""

    status: int
    headers: HeaderMap
    body: bytes


class Transport(Protocol):
    def __call__(
        self,
        method: str,
        url: str,
        headers: HeaderMap,
        body: RequestBody,
        /,
    ) -> HttpResponse: ...


Archive = Union[bytes, Path]


# --- size parsing ----------------------------------------------------------

_SIZE_RE = re.compile(r"^\s*(\d+(?:\.\d+)?)\s*([KMGT]?)(I?B?)\s*$", re.IGNORECASE)
_EXP = {"": 0, "K": 1, "M": 2, "G": 3, "T": 4}


def parse_size(text: str) -> int:
    """``50G``/``50GiB`` are binary, ``50GB`` decimal, bare digits are bytes."""
    match = _SIZE_RE.match(text or "")
    if not match:
        raise ValueError(f"invalid size {text!r}; expected e.g. 50G, 512MiB, 1TB")
    number, unit, tail = match.group(1), match.group(2).upper(), match.group(3).upper()
    if not unit and tail not in ("", "B"):
        raise ValueError(f"invalid size {text!r}")
    base = 1000 if tail == "B" and unit else 1024
    return int(float(number) * base ** _EXP[unit])


def resolve_limit(text: str) -> int:
    return parse_size(text.strip() or DEFAULT_LIMIT)


# --- SigV4 -------------------------------------------------------------------


def _hmac(key: bytes, msg: str) -> bytes:
    return hmac.new(key, msg.encode("utf-8"), hashlib.sha256).digest()


def sigv4_authorization(
    *,
    method: str,
    host: str,
    path: str,
    query: Mapping[str, str],
    headers: Mapping[str, str],
    payload_sha256: str,
    amz_date: str,
    region: str,
    access_key: str,
    secret_key: str,
    service: str = "s3",
) -> str:
    signed: dict[str, str] = {k.lower(): str(v).strip() for k, v in headers.items()}
    signed["host"] = host
    signed["x-amz-content-sha256"] = payload_sha256
    signed["x-amz-date"] = amz_date
    names = sorted(signed)
    canonical_query = "&".join(
        f"{quote(str(k), safe='-_.~')}={quote(str(v), safe='-_.~')}"
        for k, v in sorted(query.items())
    )
    canonical = "\n".join(
        [
            method,
            quote(path, safe="/-_.~"),
            canonical_query,
            "".join(f"{n}:{signed[n]}\n" for n in names),
            ";".join(names),
            payload_sha256,
        ]
    )
    day = amz_date[:8]
    scope = f"{day}/{region}/{service}/aws4_request"
    to_sign = "\n".join(
        [
            "AWS4-HMAC-SHA256",
            amz_date,
            scope,
            hashlib.sha256(canonical.encode("utf-8")).hexdigest(),
        ]
    )
    key = _hmac(("AWS4" + secret_key).encode("utf-8"), day)
    for part in (region, service, "aws4_request"):
        key = _hmac(key, part)
    signature = hmac.new(key, to_sign.encode("utf-8"), hashlib.sha256).hexdigest()
    return (
        f"AWS4-HMAC-SHA256 Credential={access_key}/{scope},"
        f"SignedHeaders={';'.join(names)},Signature={signature}"
    )


# --- client ------------------------------------------------------------------


@dataclass(frozen=True)
class S3Object:
    name: str
    size: int
    last_modified: datetime


TRANSFER_TIMEOUT_SECS = 300


def _error_response(err: urllib.error.HTTPError) -> HttpResponse:
    err_headers = HeaderMap(err.headers.items()) if err.headers else HeaderMap()
    return HttpResponse(int(err.code), err_headers, bytes(err.read() or b""))


def urllib_transport(
    method: str,
    url: str,
    headers: HeaderMap,
    body: RequestBody,
    *,
    network: _network.Network = _network.NETWORK,
) -> HttpResponse:
    """Send one request; an HTTP error status is returned, not raised.

    Reads are repeated after a network failure. Writes are sent once.
    """
    request = urllib.request.Request(url, data=body, method=method, headers=headers)
    is_read = method in ("GET", "HEAD")

    def attempt_once() -> HttpResponse:
        try:
            with network.urlopen(request, timeout=TRANSFER_TIMEOUT_SECS) as resp:
                return HttpResponse(
                    int(resp.status),
                    HeaderMap(resp.headers.items()),
                    bytes(resp.read()),
                )
        except urllib.error.HTTPError as err:
            if is_read and _network.is_repeatable(err):
                raise
            return _error_response(err)

    if not is_read:
        return attempt_once()
    try:
        return _network.read(
            url, attempt_once, window_secs=TRANSFER_TIMEOUT_SECS, network=network
        )
    except _network.NetworkError as failure:
        if isinstance(failure.cause, urllib.error.HTTPError):
            return _error_response(failure.cause)
        raise


class HttpTransport(Protocol):
    """`urllib_transport`: one HTTP request; an error status comes back, not raised."""

    def __call__(
        self, method: str, url: str, headers: HeaderMap, body: RequestBody, /
    ) -> HttpResponse: ...


class S3Error(RuntimeError):
    pass


class S3Client:
    """Path-style S3 client: ``https://<endpoint>/<bucket>/<key>``."""

    def __init__(
        self,
        *,
        bucket: str,
        endpoint: str,
        region: str,
        access_key: str,
        secret_key: str,
        transport: Transport = urllib_transport,
        clock: Callable[[], datetime] = lambda: datetime.now(timezone.utc),
    ) -> None:
        host = re.sub(r"^https?://", "", endpoint).rstrip("/")
        self._host = host
        self._bucket = bucket
        self._region = region
        self._access_key = access_key
        self._secret_key = secret_key
        self._transport = transport
        self._clock = clock

    def __repr__(self) -> str:  # never expose credentials
        return f"S3Client(bucket={self._bucket!r}, endpoint={self._host!r})"

    def _request(
        self,
        method: str,
        key: str = "",
        query: Mapping[str, str] | None = None,
        body: RequestBody = None,
        payload: str | None = None,
    ) -> HttpResponse:
        query_map: Mapping[str, str] = query or {}
        path = f"/{self._bucket}" + (f"/{key}" if key else "")
        if payload is None:
            payload = hashlib.sha256(
                body if isinstance(body, bytes) else b""
            ).hexdigest()
        amz_date = self._clock().strftime("%Y%m%dT%H%M%SZ")
        headers = HeaderMap()
        if body is not None and not isinstance(body, bytes):
            headers["content-length"] = str(os.fstat(body.fileno()).st_size)
        auth = sigv4_authorization(
            method=method,
            host=self._host,
            path=path,
            query=query_map,
            headers=headers,
            payload_sha256=payload,
            amz_date=amz_date,
            region=self._region,
            access_key=self._access_key,
            secret_key=self._secret_key,
        )
        headers.update(
            {
                "x-amz-date": amz_date,
                "x-amz-content-sha256": payload,
                "Authorization": auth,
            }
        )
        url = f"https://{self._host}{quote(path, safe='/-_.~')}"
        if query_map:
            url += "?" + "&".join(
                f"{quote(str(k), safe='-_.~')}={quote(str(v), safe='-_.~')}"
                for k, v in sorted(query_map.items())
            )
        return self._transport(method, url, headers, body)

    def put(self, name: str, data: Archive) -> None:
        if isinstance(data, Path):
            with data.open("rb") as fh:
                status, _, body = self._request(
                    "PUT", name, body=fh, payload=UNSIGNED_PAYLOAD
                )
        else:
            status, _, body = self._request("PUT", name, body=data)
        if status >= 300:
            raise S3Error(f"PUT {name} -> HTTP {status}: {body[:200]!r}")

    def get(self, name: str) -> bytes | None:
        status, _, body = self._request("GET", name)
        if status == 404:
            return None
        if status >= 300:
            raise S3Error(f"GET {name} -> HTTP {status}")
        return body

    def head(self, name: str) -> bool:
        status, _, _ = self._request("HEAD", name)
        if status == 404:
            return False
        if status >= 300:
            raise S3Error(f"HEAD {name} -> HTTP {status}")
        return True

    def delete(self, name: str) -> None:
        status, _, _ = self._request("DELETE", name)
        if status >= 300 and status != 404:
            raise S3Error(f"DELETE {name} -> HTTP {status}")

    def list(self, prefix: str = "") -> list[S3Object]:
        out: list[S3Object] = []
        token = ""
        while True:
            query = {"list-type": "2", "prefix": prefix}
            if token:
                query["continuation-token"] = token
            status, _, body = self._request("GET", query=query)
            if status >= 300:
                raise S3Error(f"LIST {prefix!r} -> HTTP {status}")
            root = ET.fromstring(body)
            for el in root.iter():
                if _local(el.tag) != "Contents":
                    continue
                vals = {_local(c.tag): (c.text or "") for c in el}
                out.append(
                    S3Object(
                        name=vals["Key"],
                        size=int(vals.get("Size", "0")),
                        last_modified=_parse_time(vals["LastModified"]),
                    )
                )
            truncated = parse_xml_bool(_find_text(root, "IsTruncated"))
            token = _find_text(root, "NextContinuationToken")
            if not truncated or not token:
                return out


def parse_xml_bool(text: str) -> bool:
    return text.strip().lower() == "true"


class CacheFamily(Enum):
    SETUP = "setup"
    COOK = "cook"
    BUILD = "build"


def parse_cache_family(raw: str) -> CacheFamily | None:
    for member in CacheFamily:
        if member.value == raw:
            return member
    return None


def _local(tag: str) -> str:
    return tag.rsplit("}", 1)[-1]


def _find_text(root: ET.Element, name: str) -> str:
    for el in root:
        if _local(el.tag) == name:
            return el.text or ""
    return ""


def _parse_time(text: str) -> datetime:
    return datetime.strptime(text[:19], "%Y-%m-%dT%H:%M:%S").replace(
        tzinfo=timezone.utc
    )


# --- key layout / restore ----------------------------------------------------


def object_name(family: str, key: str) -> str:
    return f"{family}/{key}.tar.zst"


@dataclass(frozen=True)
class RestoreHit:
    name: str
    exact: bool


@dataclass(frozen=True)
class RestoreState:
    hit: bool
    wipe_detected: bool
    exact: bool = False
    name: str = ""


def find_restore_object(
    client: S3Client, family: str, key: str, restore_prefixes: Iterable[str]
) -> RestoreHit | None:
    exact = object_name(family, key)
    if client.head(exact):
        return RestoreHit(exact, True)
    for prefix in restore_prefixes:
        if not prefix:
            continue
        found = [
            o for o in client.list(f"{family}/{prefix}") if o.name.endswith(".tar.zst")
        ]
        if found:
            newest = max(found, key=lambda o: (o.last_modified, o.name))
            return RestoreHit(newest.name, False)
    return None


def restore_state(
    client: S3Client, family: str, key: str, restore_prefixes: Iterable[str]
) -> RestoreState:
    hit = find_restore_object(client, family, key, restore_prefixes)
    if hit:
        return RestoreState(
            hit=True, wipe_detected=False, exact=hit.exact, name=hit.name
        )
    # A miss in a family that still holds other objects is an ordinary cold
    # key; a family with *nothing* in it means the remote was wiped.
    return RestoreState(hit=False, wipe_detected=not client.list(f"{family}/"))


# --- janitor -----------------------------------------------------------------


def sweep_allowed(event_name: str) -> bool:
    """Only the serialized merge-queue run may evict (decentralized safety)."""
    return event_name == SINGLETON_EVENT


@dataclass
class EvictionPlan:
    before: int
    after: int
    to_delete: list[S3Object] = field(default_factory=list)


def plan_eviction(
    objects: list[S3Object], *, limit: int, now: datetime, protected: set[str]
) -> EvictionPlan:
    total = sum(o.size for o in objects)
    plan = EvictionPlan(before=total, after=total)
    if total < limit:
        return plan
    candidates = sorted(
        (
            o
            for o in objects
            if o.name not in protected and now - o.last_modified >= MIN_EVICT_AGE
        ),
        key=lambda o: (o.last_modified, o.name),
    )
    for obj in candidates:
        if plan.after < limit:
            break
        plan.to_delete.append(obj)
        plan.after -= obj.size
    return plan


def run_janitor(
    client: S3Client, *, limit: int, now: datetime, protected: set[str]
) -> EvictionPlan:
    objects = [o for fam in FAMILIES for o in client.list(f"{fam}/")]
    plan = plan_eviction(objects, limit=limit, now=now, protected=protected)
    print(f"s3-cache janitor: limit={limit} before={plan.before} after={plan.after}")
    for obj in plan.to_delete:
        print(
            f"s3-cache janitor: evict {obj.name} size={obj.size} "
            f"last_modified={obj.last_modified.isoformat()}"
        )
        client.delete(obj.name)
    if not plan.to_delete:
        print("s3-cache janitor: nothing to evict")
    return plan


# --- level-1 (GitHub) deletion plan and placement -----------------------------


@dataclass(frozen=True)
class GhCacheEntry:
    """One actions/cache entry, as the REST API describes it.

    There is no download/restore endpoint in the REST API -- restoring is the
    cache *service*, reachable only from inside a job -- so this type carries
    what the plan needs and nothing that implies we can fetch it over REST.
    """

    id: int
    key: str
    size: int
    last_accessed: datetime


@dataclass
class DeletionPlan:
    before: int
    after: int
    to_delete: list["GhCacheEntry"] = field(default_factory=list)


def plan_deletion(
    entries: list[GhCacheEntry],
    *,
    budget: int,
    now: datetime,
    protected: set[str],
    max_bytes: int,
    min_age: timedelta = MIN_EVICT_AGE,
) -> DeletionPlan:
    """Which GitHub entries to delete, oldest access first.

    ``max_bytes`` bounds one sweep. Nothing is transferred: a layer is placed in
    exactly one store when it is saved, so the janitor's only job on the GitHub
    side is deletion (the Actions cache service matches on key *and* a path-hash
    version no REST endpoint exposes, which is why a later transfer cannot be
    made reliable).
    """
    total = sum(e.size for e in entries)
    plan = DeletionPlan(before=total, after=total)
    if total <= budget:
        return plan
    moved = 0
    candidates = sorted(
        (
            e
            for e in entries
            if e.key not in protected and now - e.last_accessed >= min_age
        ),
        key=lambda e: (e.last_accessed, e.key),
    )
    for entry in candidates:
        if plan.after <= budget:
            break
        # Never exceed the sweep cap: the point is to bound one run's upload,
        # so an entry that would cross it waits for the next merge-queue run.
        if max_bytes and moved + entry.size > max_bytes:
            break
        plan.to_delete.append(entry)
        plan.after -= entry.size
        moved += entry.size
    return plan


# --- placement ---------------------------------------------------------------


class CacheStore(Enum):
    GITHUB = "github"
    S3 = "s3"


def parse_cache_store(raw: CacheStore | str) -> CacheStore:
    if isinstance(raw, CacheStore):
        return raw
    if raw.strip().lower() == "s3":
        return CacheStore.S3
    return CacheStore.GITHUB


# stringly: edge
def _cache_store_wire(store: CacheStore) -> str:
    return store.value


@dataclass(frozen=True)
class Placement:
    """Where one artifact is written. Exactly one store, decided once."""

    store: CacheStore
    detail: str


def choose_placement(
    *,
    size: int,
    gh_used: int,
    gh_budget: int,
    prefer: CacheStore | str = CacheStore.GITHUB,
) -> Placement:
    """Pick the single home for an artifact of ``size`` bytes.

    XOR by construction: the caller writes to exactly this store and nowhere
    else, so no layer is ever uploaded twice and the janitor never has to move
    anything between stores.

    ``prefer=CacheStore.S3`` forces the second tier -- used for layers whose size makes a
    GitHub slot expensive (the release cook layers are 0.7--1.4 GB each, while
    the dev ones are ~20 MB). A forced preference is still reported with the
    budget arithmetic so the log explains itself.
    """
    if parse_cache_store(prefer) is CacheStore.S3:
        return Placement(CacheStore.S3, "preferred tier for this artifact class")
    if gh_used + size <= gh_budget:
        return Placement(CacheStore.GITHUB, "fits the GitHub budget")
    return Placement(CacheStore.S3, "GitHub budget would be exceeded")


# --- save --------------------------------------------------------------------


def seed_l2(l2_root: Path, family: str, key: str, archive: Archive) -> Path:
    dest = l2_root / object_name(family, key)
    dest.parent.mkdir(parents=True, exist_ok=True)
    if isinstance(archive, Path):
        shutil.copyfile(archive, dest)
    else:
        dest.write_bytes(archive)
    return dest


def save_phase(
    client: S3Client,
    *,
    family: str,
    key: str,
    archive: Archive,
    event_name: str,
    limit: int,
    now: datetime,
    state: RestoreState,
    l2_root: Path,
    protected: set[str] | None = None,
) -> str:
    """Returns ``skip`` (exact hit), ``seed`` (wipe detected) or ``save``."""
    name = object_name(family, key)
    protected = set(protected or ()) | {name}
    if state.exact:
        action = "skip"
        print(f"s3-cache: exact hit for {name}; not re-uploading")
    else:
        if state.wipe_detected:
            action = "seed"
            dest = seed_l2(l2_root, family, key, archive)
            print(f"s3-cache: remote wipe detected; seeded L2 cache at {dest}")
        else:
            action = "save"
        client.put(name, archive)
        print(f"s3-cache: uploaded {name}")
    if sweep_allowed(event_name):
        run_janitor(client, limit=limit, now=now, protected=protected)
    else:
        print(
            f"s3-cache: eviction skipped on {event_name or 'unknown'} (merge_group only)"
        )
    return action


# --- config / CLI ------------------------------------------------------------


@dataclass(frozen=True)
class Config:
    bucket: str
    endpoint: str
    region: str
    limit: int
    access_key: str = field(repr=False)
    secret_key: str = field(repr=False)

    def client(self) -> S3Client:
        return S3Client(
            bucket=self.bucket,
            endpoint=self.endpoint,
            region=self.region,
            access_key=self.access_key,
            secret_key=self.secret_key,
        )


class MakeClient(Protocol):
    """`Config.client`: the S3 client for a configuration."""

    def __call__(self, cfg: Config, /) -> S3Client: ...


def config_from_env(env: Mapping[str, str]) -> Config | None:
    bucket = env.get(EnvKey.INPUT_S3_BUCKET.value, "").strip()
    endpoint = env.get(EnvKey.INPUT_S3_ENDPOINT.value, "").strip()
    access = env.get(ACCESS_KEY_ENV, "").strip()
    secret = env.get(SECRET_KEY_ENV, "").strip()
    if not (bucket and endpoint and access and secret):
        return None
    region = env.get(EnvKey.INPUT_S3_REGION.value, "").strip()
    if not region:
        host = re.sub(r"^https?://", "", endpoint)
        match = re.match(r"^([a-z0-9-]+)\.digitaloceanspaces\.com", host)
        region = match.group(1) if match else "us-east-1"
    return Config(
        bucket=bucket,
        endpoint=endpoint,
        region=region,
        limit=resolve_limit(env.get(EnvKey.INPUT_S3_CACHE_LIMIT.value, "")),
        access_key=access,
        secret_key=secret,
    )


class _FamilySpec(TypedDict):
    family: str
    path: str
    key: str
    prefixes: list[str]


def _families_from_env(env: Mapping[str, str]) -> list[_FamilySpec]:
    out: list[_FamilySpec] = []
    if _env.flag(EnvKey.INPUT_CACHE, env):
        out.append(
            {
                "family": "setup",
                "path": env[EnvKey.SETUP_CACHE_ROOT.value],
                "key": env[EnvKey.SETUP_CACHE_KEY.value],
                "prefixes": [env.get(EnvKey.SETUP_CACHE_RESTORE_PREFIX.value, "")],
            }
        )
    if _env.flag(EnvKey.INPUT_COOK_CACHE, env):
        # `soldr cook`'s dependency layers. Same restore-prefix semantics as the
        # other families: the consumer computes the key, we only need its prefix
        # so a newer archive of the same platform/profile can satisfy the miss.
        out.append(
            {
                "family": "cook",
                "path": env[EnvKey.SETUP_COOK_CACHE_ROOT.value],
                "key": env[EnvKey.SETUP_COOK_CACHE_KEY.value],
                "prefixes": [env.get(EnvKey.SETUP_COOK_CACHE_RESTORE_PREFIX.value, "")],
            }
        )
    if _env.flag(EnvKey.INPUT_BUILD_CACHE, env):
        out.append(
            {
                "family": "build",
                "path": env[EnvKey.SETUP_BUILD_CACHE_PATH.value],
                "key": env[EnvKey.SETUP_BUILD_CACHE_KEY.value],
                "prefixes": [
                    env.get(EnvKey.SETUP_BUILD_CACHE_RESTORE_TOOLCHAIN.value, ""),
                    env.get(EnvKey.SETUP_BUILD_CACHE_RESTORE_OS_ARCH.value, ""),
                ],
            }
        )
    return out


def _l2_root(env: Mapping[str, str]) -> Path:
    explicit = env.get(EnvKey.SOLDR_S3_L2_DIR.value, "").strip()
    if explicit:
        return Path(explicit)
    # Sibling of the action cache root, so the setup archive never nests it.
    return Path(env[EnvKey.SETUP_CACHE_ROOT.value]).parent / "setup-soldr-l2"


def _write_kv(var: EnvKey, values: Mapping[str, str]) -> None:
    target = _env.get(var)
    if not target:
        return
    with open(target, "a", encoding="utf-8") as fh:
        for k, v in values.items():
            fh.write(f"{k}={v}\n")


async def _extract_zstd_tar_async(
    archive: Path,
    dest: Path,
    client: AsyncBootstrapToolsClient,
) -> None:
    if not shutil.which("zstd"):
        raise S3Error("zstd is not on PATH; cannot (un)pack .tar.zst")
    await client.extract_tar_zstd(
        archive,
        dest,
        mode=TarZstdMode.ZSTD_T0_PROGRAM,
        deadline_secs=600.0,
    )


async def _create_zstd_tar_async(
    archive: Path,
    source_dir: Path,
    client: AsyncBootstrapToolsClient,
) -> None:
    if not shutil.which("zstd"):
        raise S3Error("zstd is not on PATH; cannot (un)pack .tar.zst")
    await client.create_tar_zstd(archive, source_dir, deadline_secs=600.0)


def _l2_lookup(
    l2_root: Path, family: str, key: str, prefixes: Iterable[str]
) -> Path | None:
    exact = l2_root / object_name(family, key)
    if exact.is_file():
        return exact
    for prefix in prefixes:
        if prefix:
            found = sorted(
                (l2_root / family).glob(f"{prefix}*.tar.zst"),
                key=lambda p: p.stat().st_mtime,
            )
            if found:
                return found[-1]
    return None


async def _restore_family_async(
    client: S3Client,
    bucket: str,
    l2: Path,
    fam: _FamilySpec,
    tools: AsyncBootstrapToolsClient,
) -> RestoreState:
    """Restore one family from S3, else from the L2 seed; never raises."""
    name = fam["family"]
    try:
        state = restore_state(client, name, fam["key"], fam["prefixes"])
    except (S3Error, OSError, ET.ParseError) as err:
        print(f"::warning::s3-cache: restore {name} failed: {err}")
        state = RestoreState(hit=False, wipe_detected=False)
    with tempfile.TemporaryDirectory() as tmp:
        source: Path | None = None
        try:
            data = client.get(state.name) if state.hit else None
            if data is not None:
                source = Path(tmp) / "restore.tar.zst"
                source.write_bytes(data)
                print(f"s3-cache: restoring {name} from s3://{bucket}/{state.name}")
            if source is None:
                source = _l2_lookup(l2, name, fam["key"], fam["prefixes"])
                if source:
                    print(f"s3-cache: restoring {name} from L2 seed {source}")
            if source is not None:
                dest = Path(fam["path"])
                dest.mkdir(parents=True, exist_ok=True)
                await _extract_zstd_tar_async(source, dest, tools)
        except (S3Error, OSError, BootstrapToolError) as err:
            print(f"::warning::s3-cache: restore {name} failed: {err}")
    return state


async def cmd_restore_async(
    env: Mapping[str, str],
    *,
    tools: AsyncBootstrapToolsClient | None = None,
    make_client: MakeClient = Config.client,
) -> int:
    cfg = config_from_env(env)
    if cfg is None:
        print("s3-cache: not configured (bucket/endpoint/credentials absent); disabled")
        _write_kv(EnvKey.GITHUB_OUTPUT, {"enabled": "false"})
        return 0
    active_tools = tools or AsyncBootstrapToolsClient()
    client = make_client(cfg)
    l2 = _l2_root(env)
    states: dict[str, FamilyStateMap] = {}
    outputs = {"enabled": "true", "cache_hit": "false", "build_cache_hit": "false"}
    for fam in _families_from_env(env):
        name = fam["family"]
        state = await _restore_family_async(client, cfg.bucket, l2, fam, active_tools)
        states[name] = FamilyStateMap(
            {
                "family": fam["family"],
                "path": fam["path"],
                "key": fam["key"],
                "prefixes": list(fam["prefixes"]),
                "hit": state.hit,
                "wipe_detected": state.wipe_detected,
                "exact": state.exact,
            }
        )
        if state.exact:
            family = parse_cache_family(name)
            outputs[
                "cache_hit" if family is CacheFamily.SETUP else "build_cache_hit"
            ] = "true"
        if state.wipe_detected:
            print(
                f"s3-cache: {name} family is empty remotely (wipe detected); save will seed L2"
            )
    state_path = (
        Path(env.get(EnvKey.RUNNER_TEMP.value, tempfile.gettempdir()))
        / "setup-soldr-s3-state.json"
    )
    state_path.write_text(
        json.dumps({"l2_root": str(l2), "families": states}), encoding="utf-8"
    )
    _write_kv(EnvKey.GITHUB_ENV, {STATE_ENV: str(state_path)})
    _write_kv(EnvKey.GITHUB_OUTPUT, outputs)
    return 0


def cmd_restore(
    env: Mapping[str, str],
    *,
    tools: AsyncBootstrapToolsClient | None = None,
    make_client: MakeClient = Config.client,
) -> int:
    return asyncio.run(cmd_restore_async(env, tools=tools, make_client=make_client))


async def cmd_save_async(
    env: Mapping[str, str],
    *,
    tools: AsyncBootstrapToolsClient | None = None,
    make_client: MakeClient = Config.client,
) -> int:
    cfg = config_from_env(env)
    state_file = env.get(STATE_ENV, "").strip()
    if cfg is None or not state_file:
        print("s3-cache: not enabled; nothing to save")
        return 0
    active_tools = tools or AsyncBootstrapToolsClient()
    raw_saved: object = json.loads(Path(state_file).read_text(encoding="utf-8"))
    if not isinstance(raw_saved, Mapping):
        print("::warning::s3-cache: invalid state file; nothing to save")
        return 0
    saved = cast(Mapping[str, object], raw_saved)
    raw_families = saved.get("families")
    l2_root_raw = saved.get("l2_root")
    if not isinstance(raw_families, Mapping) or not isinstance(l2_root_raw, str):
        print("::warning::s3-cache: incomplete state file; nothing to save")
        return 0
    client = make_client(cfg)
    event = env.get(EnvKey.SOLDR_S3_EVENT_NAME.value, "").strip()
    protected: set[str] = set()
    for name, raw_fam in cast(Mapping[str, object], raw_families).items():
        if not isinstance(raw_fam, Mapping):
            continue
        fam = cast(Mapping[str, object], raw_fam)
        fam_key = fam.get("key")
        fam_path = fam.get("path")
        if not isinstance(fam_key, str) or not isinstance(fam_path, str):
            continue
        state = RestoreState(
            hit=bool(fam.get("hit")),
            wipe_detected=bool(fam.get("wipe_detected")),
            exact=bool(fam.get("exact")),
        )
        protected.add(object_name(name, fam_key))
        with tempfile.TemporaryDirectory() as tmp:
            archive = Path(tmp) / "save.tar.zst"
            try:
                if not state.exact:
                    await _create_zstd_tar_async(archive, Path(fam_path), active_tools)
                save_phase(
                    client,
                    family=name,
                    key=fam_key,
                    archive=archive,
                    event_name=event,
                    limit=cfg.limit,
                    now=datetime.now(timezone.utc),
                    state=state,
                    l2_root=Path(l2_root_raw),
                    protected=protected,
                )
            except (S3Error, OSError, BootstrapToolError) as err:
                print(f"::warning::s3-cache: save {name} failed: {err}")
    return 0


def cmd_save(
    env: Mapping[str, str],
    *,
    tools: AsyncBootstrapToolsClient | None = None,
    make_client: MakeClient = Config.client,
) -> int:
    return asyncio.run(cmd_save_async(env, tools=tools, make_client=make_client))


# --- placement CLI -----------------------------------------------------------


def du_bytes(root: Path) -> int:
    """Total size of the files under ``root`` (a missing path is 0 bytes)."""
    if not root.exists():
        return 0
    if root.is_file():
        return root.stat().st_size
    return sum(f.stat().st_size for f in root.rglob("*") if f.is_file())


def gh_cache_used_bytes(
    env: Mapping[str, str], *, transport: HttpTransport = urllib_transport
) -> int | None:
    """Repository GitHub cache usage, or None when it cannot be read.

    ``SOLDR_GH_CACHE_USED_BYTES`` overrides the lookup so the placement decision
    is unit-testable without network. A failed lookup returns None and the
    caller falls back to the conservative choice rather than guessing zero.
    """
    override = env.get(EnvKey.SOLDR_GH_CACHE_USED_BYTES.value, "").strip()
    if override:
        return int(override)
    repository = env.get(EnvKey.SOLDR_GITHUB_REPOSITORY.value, "").strip()
    token = env.get(EnvKey.SOLDR_GITHUB_TOKEN.value, "").strip()
    if not (repository and token):
        return None
    url = f"https://api.github.com/repos/{repository}/actions/cache/usage"
    headers = HeaderMap(
        {
            "authorization": f"Bearer {token}",
            "accept": "application/vnd.github+json",
            "x-github-api-version": "2022-11-28",
            "user-agent": "soldr-setup-s3-cache",
        }
    )
    try:
        status, _hdrs, body = transport("GET", url, headers, None)
    except Exception as error:  # pylint: disable=broad-exception-caught
        # A usage lookup that fails must not fail the job: the caller turns
        # "unknown" into the conservative S3 placement.
        del error
        return None
    if status != 200:
        return None
    try:
        raw_data: object = json.loads(body)
    except ValueError:
        return None
    if not isinstance(raw_data, Mapping):
        return None
    used = cast(Mapping[str, object], raw_data).get("active_caches_size_in_bytes")
    return (
        int(used)
        if isinstance(used, (int, float)) and not isinstance(used, bool)
        else None
    )


def cmd_placement(
    env: Mapping[str, str], *, transport: HttpTransport = urllib_transport
) -> int:
    """Decide, and report, which single store an artifact belongs in."""
    root = Path(env.get(EnvKey.INPUT_PLACEMENT_PATH.value, "") or "")
    size = du_bytes(root)
    budget = resolve_limit(
        env.get(EnvKey.INPUT_GH_CACHE_BUDGET.value, "") or GH_CACHE_BUDGET_DEFAULT
    )
    prefer = parse_cache_store(env.get(EnvKey.INPUT_PLACEMENT_PREFER.value, "auto"))
    used = gh_cache_used_bytes(env, transport=transport)
    if used is None:
        # Unknown usage: stay on GitHub. Measured on obs-rust/obs-studio, a
        # level-2 restore is never faster than the level-1 one and a cold cook
        # ties a warm restore on Linux (26 s vs 41 s for 1.39 GB), so pushing a
        # hot artifact to the paid tier because a usage lookup failed trades a
        # benign LRU eviction for a permanent slowdown. Say so in the log.
        placement = Placement(
            CacheStore.GITHUB,
            "GitHub cache usage unavailable; assume level 1 is fine",
        )
    else:
        placement = choose_placement(
            size=size,
            gh_used=used,
            gh_budget=budget,
            prefer=prefer,
        )
        placement = Placement(
            placement.store,
            f"{placement.detail} (size={size} used={used} budget={budget})",
        )
    store_name = _cache_store_wire(placement.store)
    print(f"s3-cache placement: {store_name} -- {placement.detail}")
    target = env.get(EnvKey.GITHUB_OUTPUT.value, "").strip()
    if target:
        # Write through the env the caller passed, not os.environ: cmd_placement
        # is unit-tested with a dict and must not depend on the process env.
        with open(target, "a", encoding="utf-8") as fh:
            fh.write(f"placement={store_name}\n")
            fh.write(f"placement_size_bytes={size}\n")
    return 0


def _gh_headers(env: Mapping[str, str]) -> HeaderMap:
    token = env.get(EnvKey.SOLDR_GITHUB_TOKEN.value, "").strip()
    return HeaderMap(
        {
            "authorization": f"Bearer {token}",
            "accept": "application/vnd.github+json",
            "x-github-api-version": "2022-11-28",
            "user-agent": "soldr-setup-s3-cache",
        }
    )


def _parse_gh_cache_entry(item: object) -> GhCacheEntry | None:
    if not isinstance(item, Mapping):
        return None
    raw = cast(Mapping[str, object], item)
    accessed = raw.get("last_accessed_at") or raw.get("created_at")
    raw_id = raw.get("id")
    raw_size = raw.get("size_in_bytes")
    if (
        not isinstance(accessed, str)
        or not isinstance(raw_id, int)
        or isinstance(raw_id, bool)
        or not isinstance(raw_size, int)
        or isinstance(raw_size, bool)
    ):
        return None
    stamp = datetime.fromisoformat(accessed.replace("Z", "+00:00"))
    return GhCacheEntry(
        id=raw_id,
        key=str(raw.get("key", "")),
        size=raw_size,
        last_accessed=stamp,
    )


def gh_cache_entries(
    env: Mapping[str, str], *, transport: HttpTransport = urllib_transport
) -> list[GhCacheEntry] | None:
    """Every actions/cache entry the REST API reports, or None if unreadable."""
    repository = env.get(EnvKey.SOLDR_GITHUB_REPOSITORY.value, "").strip()
    token = env.get(EnvKey.SOLDR_GITHUB_TOKEN.value, "").strip()
    if not (repository and token):
        return None
    entries: list[GhCacheEntry] = []
    page = 1
    while True:
        url = (
            f"https://api.github.com/repos/{repository}/actions/caches"
            f"?per_page=100&page={page}"
        )
        status, _hdrs, body = transport("GET", url, _gh_headers(env), None)
        if status != 200:
            return None
        try:
            raw_payload: object = json.loads(body)
        except ValueError:
            return None
        if not isinstance(raw_payload, Mapping):
            return None
        raw_batch = cast(Mapping[str, object], raw_payload).get("actions_caches", [])
        if not isinstance(raw_batch, list):
            return None
        batch = cast(list[object], raw_batch)
        for item in batch:
            entry = _parse_gh_cache_entry(item)
            if entry is not None:
                entries.append(entry)
        if len(batch) < 100:
            return entries
        page += 1


def gh_delete_cache(
    env: Mapping[str, str],
    cache_id: int,
    *,
    transport: HttpTransport = urllib_transport,
) -> int:
    repository = env.get(EnvKey.SOLDR_GITHUB_REPOSITORY.value, "").strip()
    url = f"https://api.github.com/repos/{repository}/actions/caches/{cache_id}"
    status, _hdrs, _body = transport("DELETE", url, _gh_headers(env), None)
    return status


def cmd_prune(
    env: Mapping[str, str], *, transport: HttpTransport = urllib_transport
) -> int:
    """Delete level-1 entries down to the budget. Deletion only, never a move."""
    entries = gh_cache_entries(env, transport=transport)
    if entries is None:
        print(
            "s3-cache prune: skipped (no repository/token, or the cache listing "
            "could not be read)"
        )
        return 0
    budget = resolve_limit(
        env.get(EnvKey.INPUT_GH_CACHE_BUDGET.value, "") or GH_CACHE_BUDGET_DEFAULT
    )
    raw_max = env.get(EnvKey.INPUT_GH_CACHE_PRUNE_MAX_BYTES.value, "").strip()
    max_bytes = parse_size(raw_max) if raw_max else sum(e.size for e in entries)
    protected = {
        key.strip()
        for key in env.get(EnvKey.INPUT_GH_CACHE_PROTECT.value, "").split(",")
        if key.strip()
    }
    plan = plan_deletion(
        entries,
        budget=budget,
        now=datetime.now(timezone.utc),
        protected=protected,
        max_bytes=max_bytes,
    )
    print(
        f"s3-cache prune: before={plan.before} after={plan.after} budget={budget} "
        f"delete={len(plan.to_delete)}"
    )
    if not plan.to_delete:
        return 0
    failed = 0
    for entry in plan.to_delete:
        status = gh_delete_cache(env, entry.id, transport=transport)
        if status in (200, 204):
            print(
                f"s3-cache prune: deleted id={entry.id} size={entry.size} key={entry.key}"
            )
        else:
            failed += 1
            print(
                f"s3-cache prune: delete failed id={entry.id} status={status} "
                f"key={entry.key}"
            )
    if failed:
        print(f"s3-cache prune: {failed} deletion(s) failed", file=sys.stderr)
        return 1
    return 0


def main(argv: list[str]) -> int:
    verbs = ("restore", "save", "placement", "prune")
    if len(argv) != 2 or argv[1] not in verbs:
        print("usage: s3_cache.py restore|save|placement|prune", file=sys.stderr)
        return 2
    env = _env.snapshot()
    if argv[1] == "restore":
        return cmd_restore(env)
    if argv[1] == "placement":
        return cmd_placement(env)
    if argv[1] == "prune":
        return cmd_prune(env)
    return cmd_save(env)


if __name__ == "__main__":
    sys.exit(main(sys.argv))
