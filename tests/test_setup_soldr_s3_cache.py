"""Unit tests for setup-soldr's optional S3-compatible remote cache.

No network: every test drives `s3_cache` through an in-memory fake transport.
"""

from __future__ import annotations

import hashlib
from dataclasses import dataclass
from datetime import datetime, timedelta, timezone
from pathlib import Path

import pytest
from conftest import load_script_module

REPO_ROOT = Path(__file__).resolve().parents[1]
SCRIPT_PATH = REPO_ROOT / ".github" / "actions" / "setup-soldr" / "s3_cache.py"

NOW = datetime(2026, 10, 30, 12, 0, 0, tzinfo=timezone.utc)
EMPTY_SHA = hashlib.sha256(b"").hexdigest()


@dataclass(frozen=True)
class StoredObject:
    body: bytes
    last_modified: datetime


@dataclass(frozen=True)
class ClientCall:
    method: str
    key: str


@pytest.fixture(name="s3")
def _s3():
    return load_script_module(SCRIPT_PATH, "s3_cache")


class FakeTransport:  # pylint: disable=too-few-public-methods
    """In-memory S3: objects keyed by name -> StoredObject."""

    def __init__(self, s3, objects=None):
        self.s3 = s3
        self.objects: dict[str, StoredObject] = dict(objects or {})
        self.deleted: list[str] = []
        self.calls: list[ClientCall] = []

    def __call__(self, method, url, headers, body):
        from urllib.parse import parse_qs, unquote, urlsplit

        parts = urlsplit(url)
        assert "Authorization" in headers
        key = unquote(parts.path.split("/", 2)[2]) if parts.path.count("/") >= 2 else ""
        query = {k: v[0] for k, v in parse_qs(parts.query).items()}
        self.calls.append(ClientCall(method, key))
        if method == "GET" and "list-type" in query:
            prefix = query.get("prefix", "")
            items = sorted(
                (k, v) for k, v in self.objects.items() if k.startswith(prefix)
            )
            xml = ["<ListBucketResult>", "<IsTruncated>false</IsTruncated>"]
            for name, obj in items:
                xml.append(
                    f"<Contents><Key>{name}</Key><Size>{len(obj.body)}</Size>"
                    f"<LastModified>{obj.last_modified.strftime('%Y-%m-%dT%H:%M:%S.000Z')}"
                    "</LastModified></Contents>"
                )
            xml.append("</ListBucketResult>")
            return 200, {}, "".join(xml).encode()
        if method == "PUT":
            data = body if isinstance(body, bytes) else body.read()
            self.objects[key] = StoredObject(data, NOW)
            return 200, {}, b""
        if method == "DELETE":
            self.objects.pop(key, None)
            self.deleted.append(key)
            return 204, {}, b""
        if method in ("GET", "HEAD"):
            if key not in self.objects:
                return 404, {}, b""
            return 200, {}, b"" if method == "HEAD" else self.objects[key].body
        raise AssertionError(method)


def _client(s3, transport):
    return s3.S3Client(
        bucket="bkt",
        endpoint="nyc3.digitaloceanspaces.com",
        region="nyc3",
        access_key="AK",
        secret_key="SK",
        transport=transport,
    )


# --- SigV4 ---------------------------------------------------------------


def test_sigv4_matches_aws_documented_get_object_vector(s3) -> None:
    # AWS S3 docs, "Signature Calculations ... Example: GET Object".
    auth = s3.sigv4_authorization(
        method="GET",
        host="examplebucket.s3.amazonaws.com",
        path="/test.txt",
        query={},
        headers={"range": "bytes=0-9"},
        payload_sha256=EMPTY_SHA,
        amz_date="20130524T000000Z",
        region="us-east-1",
        access_key="AKIAIOSFODNN7EXAMPLE",
        secret_key="wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
    )
    assert auth == (
        "AWS4-HMAC-SHA256 "
        "Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request,"
        "SignedHeaders=host;range;x-amz-content-sha256;x-amz-date,"
        "Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
    )


# --- size parsing ---------------------------------------------------------


@pytest.mark.parametrize(
    ("text", "expected"),
    [
        ("50G", 50 * 1024**3),
        ("50GiB", 50 * 1024**3),
        ("50GB", 50 * 1000**3),
        ("1.5T", int(1.5 * 1024**4)),
        ("1TB", 1000**4),
        ("512M", 512 * 1024**2),
        ("10k", 10 * 1024),
        ("10KB", 10_000),
        ("123", 123),
        ("7 MiB", 7 * 1024**2),
    ],
)
def test_parse_size_accepts_decimal_and_binary_suffixes(s3, text, expected) -> None:
    assert s3.parse_size(text) == expected


@pytest.mark.parametrize("text", ["", "G", "-1G", "5X", "abc", "1.2.3G"])
def test_parse_size_rejects_garbage(s3, text) -> None:
    with pytest.raises(ValueError):
        s3.parse_size(text)


def test_default_limit_is_50g_when_empty(s3) -> None:
    assert s3.resolve_limit("") == 50 * 1024**3


# --- key layout + prefix fallback ----------------------------------------


def test_object_layout_is_family_slash_key(s3) -> None:
    assert (
        s3.object_name("setup", "setup-soldr-v0-linux-x64-abc")
        == "setup/setup-soldr-v0-linux-x64-abc.tar.zst"
    )


def test_restore_prefers_exact_key_then_newest_prefix_match(s3) -> None:
    old = NOW - timedelta(days=2)
    new = NOW - timedelta(days=1)
    t = FakeTransport(
        s3,
        {
            "build/setup-soldr-buildcache-v1-linux-x64-d1-sha1.tar.zst": StoredObject(
                b"a", old
            ),
            "build/setup-soldr-buildcache-v1-linux-x64-d1-sha2.tar.zst": StoredObject(
                b"b", new
            ),
            "build/setup-soldr-buildcache-v1-linux-x64-d0-sha9.tar.zst": StoredObject(
                b"c", NOW
            ),
        },
    )
    c = _client(s3, t)
    hit = s3.find_restore_object(
        c,
        "build",
        "setup-soldr-buildcache-v1-linux-x64-d1-sha3",
        [
            "setup-soldr-buildcache-v1-linux-x64-d1-",
            "setup-soldr-buildcache-v1-linux-x64-",
        ],
    )
    assert hit.name == "build/setup-soldr-buildcache-v1-linux-x64-d1-sha2.tar.zst"
    assert hit.exact is False

    exact = s3.find_restore_object(
        c, "build", "setup-soldr-buildcache-v1-linux-x64-d1-sha1", []
    )
    assert exact.exact is True


def test_restore_falls_through_to_broader_prefix(s3) -> None:
    t = FakeTransport(
        s3,
        {
            "build/setup-soldr-buildcache-v1-linux-x64-d0-x.tar.zst": StoredObject(
                b"c", NOW
            )
        },
    )
    hit = s3.find_restore_object(
        _client(s3, t),
        "build",
        "setup-soldr-buildcache-v1-linux-x64-d1-sha3",
        [
            "setup-soldr-buildcache-v1-linux-x64-d1-",
            "setup-soldr-buildcache-v1-linux-x64-",
        ],
    )
    assert hit.name.endswith("-d0-x.tar.zst")


def test_client_roundtrips_put_get_head_delete(s3) -> None:
    t = FakeTransport(s3)
    c = _client(s3, t)
    c.put("setup/k.tar.zst", b"payload")
    assert c.head("setup/k.tar.zst") is True
    assert c.get("setup/k.tar.zst") == b"payload"
    c.delete("setup/k.tar.zst")
    assert c.head("setup/k.tar.zst") is False


# --- janitor --------------------------------------------------------------


def _objs(s3, specs):
    return [
        s3.S3Object(name=n, size=sz, last_modified=NOW - age) for n, sz, age in specs
    ]


def test_janitor_noop_under_watermark(s3) -> None:
    objs = _objs(s3, [("a", 10, timedelta(days=3)), ("b", 10, timedelta(days=2))])
    plan = s3.plan_eviction(objs, limit=100, now=NOW, protected=set())
    assert plan.to_delete == []
    assert plan.before == 20 and plan.after == 20


def test_janitor_deletes_lru_until_below_watermark(s3) -> None:
    objs = _objs(
        s3,
        [
            ("newest", 40, timedelta(hours=2)),
            ("oldest", 40, timedelta(days=5)),
            ("middle", 40, timedelta(days=1)),
        ],
    )
    plan = s3.plan_eviction(objs, limit=100, now=NOW, protected=set())
    assert [o.name for o in plan.to_delete] == ["oldest"]
    assert plan.before == 120 and plan.after == 80
    plan = s3.plan_eviction(objs, limit=50, now=NOW, protected=set())
    assert [o.name for o in plan.to_delete] == ["oldest", "middle"]


def test_janitor_never_deletes_current_run_or_young_objects(s3) -> None:
    objs = _objs(
        s3,
        [
            ("mine", 100, timedelta(days=9)),
            ("young", 100, timedelta(minutes=29)),
            ("old", 100, timedelta(days=1)),
        ],
    )
    plan = s3.plan_eviction(objs, limit=1, now=NOW, protected={"mine"})
    assert [o.name for o in plan.to_delete] == ["old"]
    assert plan.after == 200  # cannot reach watermark safely; stops


def test_janitor_run_is_idempotent_and_logs(s3, capsys) -> None:
    t = FakeTransport(
        s3,
        {
            "setup/a.tar.zst": StoredObject(b"x" * 60, NOW - timedelta(days=3)),
            "setup/b.tar.zst": StoredObject(b"x" * 60, NOW - timedelta(days=1)),
        },
    )
    c = _client(s3, t)
    s3.run_janitor(c, limit=100, now=NOW, protected=set())
    assert t.deleted == ["setup/a.tar.zst"]
    s3.run_janitor(c, limit=100, now=NOW, protected=set())
    assert t.deleted == ["setup/a.tar.zst"]
    out = capsys.readouterr().out
    assert "before=120" in out and "after=60" in out
    assert "evict setup/a.tar.zst" in out
    assert "SK" not in out


# --- merge-queue singleton gating -----------------------------------------


def test_sweep_runs_only_on_merge_group(s3) -> None:
    assert s3.sweep_allowed("merge_group") is True


@pytest.mark.parametrize(
    "event", ["pull_request", "push", "pull_request_target", "workflow_dispatch", ""]
)
def test_sweep_skipped_off_merge_group(s3, event) -> None:
    assert s3.sweep_allowed(event) is False


def test_save_on_pull_request_never_deletes(s3, tmp_path) -> None:
    t = FakeTransport(
        s3, {"setup/old.tar.zst": StoredObject(b"x" * 500, NOW - timedelta(days=30))}
    )
    s3.save_phase(
        _client(s3, t),
        family="setup",
        key="k1",
        archive=b"y" * 10,
        event_name="pull_request",
        limit=1,
        now=NOW,
        state=s3.RestoreState(hit=True, wipe_detected=False),
        l2_root=tmp_path,
    )
    assert not t.deleted
    assert "setup/k1.tar.zst" in t.objects


def test_save_on_merge_group_sweeps_but_spares_own_object(s3, tmp_path) -> None:
    t = FakeTransport(
        s3, {"setup/old.tar.zst": StoredObject(b"x" * 500, NOW - timedelta(days=30))}
    )
    s3.save_phase(
        _client(s3, t),
        family="setup",
        key="k1",
        archive=b"y" * 10,
        event_name="merge_group",
        limit=1,
        now=NOW,
        state=s3.RestoreState(hit=True, wipe_detected=False),
        l2_root=tmp_path,
    )
    assert t.deleted == ["setup/old.tar.zst"]
    assert "setup/k1.tar.zst" in t.objects


# --- wipe -> seed ----------------------------------------------------------


def test_restore_detects_wipe_when_family_is_empty(s3) -> None:
    state = s3.restore_state(_client(s3, FakeTransport(s3)), "setup", "k1", ["k"])
    assert state.hit is False and state.wipe_detected is True


def test_restore_miss_without_wipe_when_family_has_other_objects(s3) -> None:
    t = FakeTransport(s3, {"setup/other.tar.zst": StoredObject(b"z", NOW)})
    state = s3.restore_state(_client(s3, t), "setup", "k1", ["k1-"])
    assert state.hit is False and state.wipe_detected is False


def test_wipe_detected_takes_seed_path_and_writes_l2(s3, tmp_path) -> None:
    t = FakeTransport(s3)
    action = s3.save_phase(
        _client(s3, t),
        family="setup",
        key="k1",
        archive=b"warm",
        event_name="pull_request",
        limit=10**9,
        now=NOW,
        state=s3.RestoreState(hit=False, wipe_detected=True),
        l2_root=tmp_path,
    )
    assert action == "seed"
    seeded = tmp_path / "setup" / "k1.tar.zst"
    assert seeded.read_bytes() == b"warm"
    assert "setup/k1.tar.zst" in t.objects  # remote re-seeded too


def test_no_wipe_takes_normal_save_path(s3, tmp_path) -> None:
    t = FakeTransport(s3)
    action = s3.save_phase(
        _client(s3, t),
        family="setup",
        key="k1",
        archive=b"warm",
        event_name="pull_request",
        limit=10**9,
        now=NOW,
        state=s3.RestoreState(hit=False, wipe_detected=False),
        l2_root=tmp_path,
    )
    assert action == "save"
    assert not (tmp_path / "setup").exists()
    assert "setup/k1.tar.zst" in t.objects


def test_exact_hit_skips_upload(s3, tmp_path) -> None:
    t = FakeTransport(s3, {"setup/k1.tar.zst": StoredObject(b"old", NOW)})
    action = s3.save_phase(
        _client(s3, t),
        family="setup",
        key="k1",
        archive=b"new",
        event_name="pull_request",
        limit=10**9,
        now=NOW,
        state=s3.RestoreState(hit=True, wipe_detected=False, exact=True),
        l2_root=tmp_path,
    )
    assert action == "skip"
    assert t.objects["setup/k1.tar.zst"].body == b"old"


# --- enablement -------------------------------------------------------------


def test_disabled_without_bucket_or_credentials(s3) -> None:
    assert s3.config_from_env({}) is None
    assert s3.config_from_env({"INPUT_S3_BUCKET": "b"}) is None
    cfg = s3.config_from_env(
        {
            "INPUT_S3_BUCKET": "b",
            "INPUT_S3_ENDPOINT": "nyc3.digitaloceanspaces.com",
            "SOLDR_S3_CACHE_ACCESS_KEY": "a",
            "SOLDR_S3_CACHE_SECRET_KEY": "s",
        }
    )
    assert cfg is not None
    assert cfg.region == "nyc3"  # derived from the DO endpoint
    assert cfg.limit == 50 * 1024**3
    assert "secret_key='s'" not in repr(cfg)
    assert "access_key='a'" not in repr(cfg)


# --- cook family -------------------------------------------------------------


def test_cook_is_a_janitor_family(s3) -> None:
    # The janitor sweeps `FAMILIES`; a cook layer that is not listed there is
    # never evicted and silently grows the bucket past its limit.
    assert "cook" in s3.FAMILIES


def test_cook_family_is_opt_in_and_carries_its_prefix(s3) -> None:
    env = {
        "INPUT_CACHE": "false",
        "INPUT_BUILD_CACHE": "false",
        "INPUT_COOK_CACHE": "true",
        "SETUP_COOK_CACHE_ROOT": "/tmp/cook",
        "SETUP_COOK_CACHE_KEY": "cook-cache-f9e7e4902-linux-host-release-v1",
        "SETUP_COOK_CACHE_RESTORE_PREFIX": "cook-cache-f9e7e4902-linux-host-",
    }
    families = s3._families_from_env(env)
    assert [f["family"] for f in families] == ["cook"]
    assert families[0]["key"].startswith("cook-cache-f9e7e4902-")
    assert families[0]["prefixes"] == ["cook-cache-f9e7e4902-linux-host-"]


def test_cook_family_is_absent_when_not_requested(s3) -> None:
    env = {
        "INPUT_CACHE": "false",
        "INPUT_BUILD_CACHE": "false",
        "INPUT_COOK_CACHE": "false",
    }
    assert s3._families_from_env(env) == []


def test_janitor_evicts_a_stale_cook_layer(s3) -> None:
    now = NOW
    stale = s3.S3Object(
        name="cook/cook-cache-f1c7475cf-macos-arm64-dev-v1.tar.zst",
        size=900 * 1024**2,
        last_modified=now - timedelta(days=3),
    )
    fresh = s3.S3Object(
        name="cook/cook-cache-f9e7e4902-linux-host-release-v1.tar.zst",
        size=900 * 1024**2,
        last_modified=now,
    )
    plan = s3.plan_eviction([stale, fresh], limit=1024**3, now=now, protected=set())
    assert [o.name for o in plan.to_delete] == [stale.name], (
        "only the aged cook layer should be evicted; the fresh one is inside "
        "MIN_EVICT_AGE and must survive"
    )
    assert plan.after == 900 * 1024**2


# --- level-1 deletion plan and placement -------------------------------------


def _gh(s3, entries):
    return [
        s3.GhCacheEntry(id=i, key=k, size=sz, last_accessed=ts)
        for i, k, sz, ts in entries
    ]


def test_du_bytes_sums_files_and_tolerates_a_missing_root(s3, tmp_path) -> None:
    root = tmp_path / "layer"
    (root / "a").mkdir(parents=True)
    (root / "a" / "one").write_bytes(b"x" * 100)
    (root / "two").write_bytes(b"y" * 50)
    assert s3.du_bytes(root) == 150
    assert s3.du_bytes(tmp_path / "absent") == 0


def test_placement_cli_writes_the_decision_to_github_output(
    s3, tmp_path, monkeypatch
) -> None:
    root = tmp_path / "layer"
    root.mkdir()
    (root / "blob").write_bytes(b"z" * 2048)
    out = tmp_path / "out"
    env = {
        "INPUT_PLACEMENT_PATH": str(root),
        "INPUT_GH_CACHE_BUDGET": "4096",
        "SOLDR_GH_CACHE_USED_BYTES": "1024",
        "GITHUB_OUTPUT": str(out),
    }
    assert s3.cmd_placement(env) == 0
    written = (out).read_text()
    assert "placement=github" in written
    assert "placement_size_bytes=2048" in written


def test_placement_cli_stays_on_github_when_usage_is_unknown(
    s3, tmp_path, monkeypatch, capsys
) -> None:
    # A failed usage lookup must not demote a hot artifact to the paid tier:
    # measured on obs-rust/obs-studio a warm Linux restore (41 s) is slower than
    # a cold cook (26 s), so GitHub's own LRU is the cheaper failure mode.
    root = tmp_path / "layer"
    root.mkdir()
    (root / "blob").write_bytes(b"z" * 1024)
    out = tmp_path / "out"
    env = {
        "INPUT_PLACEMENT_PATH": str(root),
        "INPUT_GH_CACHE_BUDGET": "4096",
        "GITHUB_OUTPUT": str(out),
    }
    monkeypatch.delenv("SOLDR_GITHUB_TOKEN", raising=False)
    monkeypatch.delenv("SOLDR_GITHUB_REPOSITORY", raising=False)
    assert s3.cmd_placement(env) == 0
    assert "placement=github" in out.read_text()
    # The reason is logged, not exported, and it must say the lookup failed.
    assert "usage unavailable" in capsys.readouterr().out


def test_placement_cli_honours_a_forced_tier(s3, tmp_path) -> None:
    root = tmp_path / "layer"
    root.mkdir()
    (root / "blob").write_bytes(b"z" * 10)
    out = tmp_path / "out"
    env = {
        "INPUT_PLACEMENT_PATH": str(root),
        "INPUT_GH_CACHE_BUDGET": "4096",
        "INPUT_PLACEMENT_PREFER": "s3",
        "SOLDR_GH_CACHE_USED_BYTES": "0",
        "GITHUB_OUTPUT": str(out),
    }
    assert s3.cmd_placement(env) == 0
    assert "placement=s3" in out.read_text()


def test_gh_budget_default_is_the_level_one_budget_not_the_bucket_ceiling(
    s3, tmp_path
) -> None:
    """An empty gh-cache-budget must not resolve to the 50 GiB S3 ceiling.

    Shared with DEFAULT_LIMIT it did exactly that, so placement could never
    choose the second tier no matter how full GitHub was.
    """
    assert s3.GH_CACHE_BUDGET_DEFAULT == "9G"
    assert s3.resolve_limit("") == s3.parse_size("50G")
    assert s3.resolve_limit(s3.GH_CACHE_BUDGET_DEFAULT) == 9 * 1024**3

    root = tmp_path / "layer"
    root.mkdir()
    (root / "blob").write_bytes(b"z" * (1024 * 1024))
    out = tmp_path / "out"
    env = {
        "INPUT_PLACEMENT_PATH": str(root),
        "SOLDR_GH_CACHE_USED_BYTES": str(9 * 1024**3 - 512 * 1024),
        "GITHUB_OUTPUT": str(out),
    }
    assert s3.cmd_placement(env) == 0
    assert "placement=s3" in out.read_text()


def test_prune_skips_cleanly_without_credentials(s3, capsys) -> None:
    assert s3.cmd_prune({}) == 0
    assert "skipped" in capsys.readouterr().out


def test_prune_deletes_least_recently_used_until_under_budget(s3, monkeypatch) -> None:
    import json as _json

    now = datetime.now(timezone.utc)
    listing = {
        "actions_caches": [
            {
                "id": 1,
                "key": "cook-old",
                "size_in_bytes": 800,
                "last_accessed_at": (now - timedelta(days=30))
                .isoformat()
                .replace("+00:00", "Z"),
            },
            {
                "id": 2,
                "key": "cook-mid",
                "size_in_bytes": 800,
                "last_accessed_at": (now - timedelta(days=10))
                .isoformat()
                .replace("+00:00", "Z"),
            },
            {
                "id": 3,
                "key": "cook-new",
                "size_in_bytes": 800,
                "last_accessed_at": now.isoformat().replace("+00:00", "Z"),
            },
        ]
    }
    calls = []

    def fake_transport(method, url, headers, body):
        calls.append((method, url.rsplit("/", 1)[-1]))
        if method == "GET":
            return 200, {}, _json.dumps(listing).encode()
        return 204, {}, b""

    monkeypatch.setattr(s3, "urllib_transport", fake_transport)
    env = {
        "SOLDR_GITHUB_REPOSITORY": "o/r",
        "SOLDR_GITHUB_TOKEN": "t",
        "INPUT_GH_CACHE_BUDGET": "1000",
    }
    assert s3.cmd_prune(env) == 0
    deleted = [tail for method, tail in calls if method == "DELETE"]
    # 2400 bytes against a 1000-byte budget: oldest two go, newest stays.
    assert deleted == ["1", "2"]


def test_prune_reports_a_failed_deletion(s3, monkeypatch) -> None:
    import json as _json

    now = datetime.now(timezone.utc)
    listing = {
        "actions_caches": [
            {
                "id": 7,
                "key": "old",
                "size_in_bytes": 2000,
                "last_accessed_at": (now - timedelta(days=40))
                .isoformat()
                .replace("+00:00", "Z"),
            }
        ]
    }

    def fake_transport(method, url, headers, body):
        if method == "GET":
            return 200, {}, _json.dumps(listing).encode()
        return 403, {}, b"{}"

    monkeypatch.setattr(s3, "urllib_transport", fake_transport)
    env = {
        "SOLDR_GITHUB_REPOSITORY": "o/r",
        "SOLDR_GITHUB_TOKEN": "t",
        "INPUT_GH_CACHE_BUDGET": "1000",
    }
    assert s3.cmd_prune(env) == 1


def test_placement_prefers_github_when_it_fits(s3) -> None:
    p = s3.choose_placement(size=400, gh_used=1024, gh_budget=4096)
    assert (p.store, p.detail) == (s3.CacheStore.GITHUB, "fits the GitHub budget")


def test_placement_falls_to_s3_when_github_would_overflow(s3) -> None:
    p = s3.choose_placement(size=4096, gh_used=1024, gh_budget=4096)
    assert p.store is s3.CacheStore.S3
    assert "exceeded" in p.detail


def test_placement_can_be_forced_for_a_large_layer_class(s3) -> None:
    # The measured cook layers: release 0.7-1.4 GB, dev ~20 MB. A release layer
    # is placed on S3 even with room on GitHub, because one slot there is worth
    # several dev layers.
    p = s3.choose_placement(size=1358, gh_used=0, gh_budget=7168, prefer="s3")
    assert p.store is s3.CacheStore.S3
    assert "preferred" in p.detail


def test_deletion_is_a_noop_under_budget(s3) -> None:
    entries = _gh(s3, [(1, "cook-a", 400, NOW - timedelta(days=2))])
    plan = s3.plan_deletion(
        entries, budget=1024, now=NOW, protected=set(), max_bytes=4096
    )
    assert plan.to_delete == []
    assert plan.before == plan.after == 400


def test_deletion_takes_the_least_recently_accessed_first(s3) -> None:
    entries = _gh(
        s3,
        [
            (1, "cook-newest", 300, NOW - timedelta(days=1)),
            (2, "cook-oldest", 300, NOW - timedelta(days=9)),
            (3, "cook-middle", 300, NOW - timedelta(days=5)),
        ],
    )
    plan = s3.plan_deletion(
        entries, budget=600, now=NOW, protected=set(), max_bytes=4096
    )
    # 900 total against a 600 budget: one 300-byte demotion reaches the budget.
    assert [e.key for e in plan.to_delete] == ["cook-oldest"]
    assert plan.after == 600


def test_deletion_respects_max_bytes(s3) -> None:
    entries = _gh(
        s3,
        [
            (1, "cook-a", 400, NOW - timedelta(days=9)),
            (2, "cook-b", 400, NOW - timedelta(days=8)),
        ],
    )
    plan = s3.plan_deletion(entries, budget=0, now=NOW, protected=set(), max_bytes=401)
    assert [e.key for e in plan.to_delete] == ["cook-a"], (
        "one sweep must stop at the byte cap; the rest waits for the next sweep"
    )


def test_deletion_skips_protected_and_recent_entries(s3) -> None:
    entries = _gh(
        s3,
        [
            (1, "cook-protected", 400, NOW - timedelta(days=9)),
            (2, "cook-fresh", 400, NOW - timedelta(minutes=5)),
            (3, "cook-evictable", 400, NOW - timedelta(days=9)),
        ],
    )
    plan = s3.plan_deletion(
        entries,
        budget=0,
        now=NOW,
        protected={"cook-protected"},
        max_bytes=4096,
    )
    assert [e.key for e in plan.to_delete] == ["cook-evictable"]


# --- CLI restore -> save round trip (fake transport, real tar+zstd) ----------


@pytest.mark.skipif(
    __import__("shutil").which("zstd") is None, reason="zstd not on PATH"
)
@pytest.mark.parametrize(
    ("event", "evicts"), [("merge_group", True), ("pull_request", False)]
)
def test_cli_wipe_seeds_l2_and_gates_sweep(
    s3, tmp_path, monkeypatch, event, evicts
) -> None:
    root = tmp_path / "setup-soldr"
    (root / "soldr").mkdir(parents=True)
    (root / "soldr" / "marker").write_text("warm")
    t = FakeTransport(s3)
    monkeypatch.setattr(s3.Config, "client", lambda self: _client(s3, t))
    env = {
        "INPUT_S3_BUCKET": "bkt",
        "INPUT_S3_ENDPOINT": "nyc3.digitaloceanspaces.com",
        "INPUT_S3_CACHE_LIMIT": "1",
        "SOLDR_S3_CACHE_ACCESS_KEY": "AK",
        "SOLDR_S3_CACHE_SECRET_KEY": "SK",
        "INPUT_CACHE": "true",
        "INPUT_BUILD_CACHE": "false",
        "SETUP_CACHE_ROOT": str(root),
        "SETUP_CACHE_KEY": "setup-soldr-v0-linux-x64-d1",
        "SETUP_CACHE_RESTORE_PREFIX": "setup-soldr-v0-linux-x64-",
        "RUNNER_TEMP": str(tmp_path),
    }
    monkeypatch.delenv("GITHUB_OUTPUT", raising=False)
    monkeypatch.delenv("GITHUB_ENV", raising=False)
    assert s3.cmd_restore(env) == 0
    # A stale object from another family member appears after restore (old).
    t.objects["build/stale.tar.zst"] = StoredObject(b"x" * 100, NOW - timedelta(days=9))
    env[s3.STATE_ENV] = str(tmp_path / "setup-soldr-s3-state.json")
    env["SOLDR_S3_EVENT_NAME"] = event
    assert s3.cmd_save(env) == 0
    assert (
        tmp_path / "setup-soldr-l2" / "setup" / "setup-soldr-v0-linux-x64-d1.tar.zst"
    ).is_file()
    assert "setup/setup-soldr-v0-linux-x64-d1.tar.zst" in t.objects
    assert ("build/stale.tar.zst" in t.deleted) is evicts
