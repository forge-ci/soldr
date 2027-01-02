"""Unit & adversarial HTTP tests for .github/scripts/forge_artifact_transfer.py (gh-runner#568)."""

from __future__ import annotations

import hashlib
import http.server
import importlib.util
import io
import json
import re
import stat
import sys
import tarfile
import threading
import time
import urllib.error
import urllib.request
from dataclasses import asdict, dataclass
from pathlib import Path
from typing import Any, NoReturn

import pytest
import yaml


@dataclass(frozen=True)
class DaemonHandoffRecord:
    key: str
    content_type: str | None
    ttl_secs: str | None
    priority: str | None


SCRIPT_PATH = (
    Path(__file__).resolve().parent.parent
    / ".github"
    / "scripts"
    / "forge_artifact_transfer.py"
)
SPEC = importlib.util.spec_from_file_location("forge_artifact_transfer", SCRIPT_PATH)
assert SPEC and SPEC.loader
MOD = importlib.util.module_from_spec(SPEC)
sys.modules["forge_artifact_transfer"] = MOD
SPEC.loader.exec_module(MOD)


# Typed stand-in for the `--help` flag probe: no native flag is advertised.
def _no_native_flags(_native: str, _subcmd: str, _flag: str) -> bool:
    return False


# The CLI entry points read declared fields, so tests build the typed
# argument tuples with the same defaults the argparse parser would supply.
def make_handoff_args(**fields: Any) -> Any:
    defaults = MOD._HandoffArgs(
        key="",
        paths=[],
        base_dir=None,
        daemon_url=None,
        cache_url="https://artifacts.forge-ci.com",
        token=None,
        oidc=False,
        ttl_secs=None,
        priority="normal",
        compress="auto",
        force_python=False,
    )
    return defaults._replace(**fields)


def make_fetch_args(**fields: Any) -> Any:
    defaults = MOD._FetchArgs(
        key="",
        out="",
        extract=False,
        daemon_url=None,
        cache_url="https://artifacts.forge-ci.com",
        token=None,
        oidc=False,
        wait_secs=90,
        force_python=False,
        prior_attempts=False,
    )
    return defaults._replace(**fields)


def make_purge_args(**fields: Any) -> Any:
    defaults = MOD._PurgeArgs(
        cache_url="https://artifacts.forge-ci.com",
        prefix="",
        token=None,
        oidc=False,
        best_effort=False,
    )
    return defaults._replace(**fields)


def test_default_daemon_url_env_precedence(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.delenv("FORGE_ARTIFACT_UPLOADER_URL", raising=False)
    monkeypatch.delenv("FORGE_ARTIFACT_DAEMON_URL", raising=False)
    assert MOD._default_daemon_url() is None

    monkeypatch.setenv("FORGE_ARTIFACT_DAEMON_URL", "http://127.0.0.1:7891")
    assert MOD._default_daemon_url() == "http://127.0.0.1:7891"

    monkeypatch.setenv("FORGE_ARTIFACT_UPLOADER_URL", "http://172.17.0.1:7891")
    assert MOD._default_daemon_url() == "http://172.17.0.1:7891"


def test_pack_and_safe_extract_preserves_exec_bit_and_blocks_traversal(
    tmp_path: Path,
) -> None:
    dist = tmp_path / "dist"
    pkg = dist / "package"
    pkg.mkdir(parents=True)
    bin_path = pkg / "soldr"
    bin_path.write_bytes(b"#!/bin/sh\necho hi\n")
    bin_path.chmod(0o755)
    archive_path = dist / "macos-arm64-tests.tar.zst"
    archive_path.write_bytes(b"zstd-payload" * 100)

    out_tar = tmp_path / "bundle.tar"
    MOD.pack_tar(dist, [pkg, archive_path], out_tar)

    extracted = tmp_path / "extracted"
    MOD.safe_extract_tar(out_tar, extracted)
    assert (extracted / "package" / "soldr").read_bytes() == bin_path.read_bytes()
    assert (
        extracted / "macos-arm64-tests.tar.zst"
    ).read_bytes() == archive_path.read_bytes()
    if bin_path.stat().st_mode & stat.S_IXUSR:
        assert (extracted / "package" / "soldr").stat().st_mode & stat.S_IXUSR

    # Adversarial tar with path traversal MUST be rejected!
    evil_tar = tmp_path / "evil.tar"
    with tarfile.open(evil_tar, "w") as tf:
        info = tarfile.TarInfo(name="../../escape.txt")
        data = b"pwned"
        info.size = len(data)
        tf.addfile(info, io.BytesIO(data))
    with pytest.raises(ValueError, match="traversal"):
        MOD.safe_extract_tar(evil_tar, tmp_path / "safe_dst")


def test_direct_upload_and_daemon_handoff_and_stalled_stream_and_r2_redirect_fetch(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    stored: dict[str, bytes] = {}
    digests: dict[str, str] = {}
    daemon_requests: list[DaemonHandoffRecord] = []
    serve_stream_first = {"active": True}

    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, format: str, *args: object) -> None:
            return

        def do_PUT(self) -> None:
            length = int(self.headers.get("Content-Length", "0"))
            body = self.rfile.read(length)
            sha = hashlib.sha256(body).hexdigest()

            if self.path.startswith("/v1/handoff/"):
                key = self.path.removeprefix("/v1/handoff/")
                daemon_requests.append(
                    DaemonHandoffRecord(
                        key=key,
                        content_type=self.headers.get("Content-Type"),
                        ttl_secs=self.headers.get("X-Artifact-Ttl-Secs"),
                        priority=self.headers.get("X-Artifact-Priority"),
                    )
                )
                assert self.headers.get("Content-Type") == "application/x-tar"
                assert self.headers.get("X-Artifact-Sha256") == sha
                stored[key] = body
                digests[key] = sha
                resp = json.dumps(
                    {
                        "key": key,
                        "size_bytes": len(body),
                        "sha256": sha,
                        "state": "queued",
                    }
                ).encode()
                self.send_response(202)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(resp)))
                self.end_headers()
                self.wfile.write(resp)
                return

            key = self.path.removeprefix("/v1/upload/")
            assert self.headers.get("X-Artifact-Sha256") == sha
            stored[key] = body
            digests[key] = sha
            resp = json.dumps(
                {
                    "key": key,
                    "size_bytes": len(body),
                    "sha256": sha,
                    "state": "ready",
                }
            ).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(resp)))
            self.end_headers()
            self.wfile.write(resp)

        def do_POST(self) -> None:
            key = self.path.removeprefix("/v1/lease/")
            if serve_stream_first["active"]:
                serve_stream_first["active"] = False
                resp = json.dumps(
                    {
                        "mode": "stream_lease",
                        "key": key,
                        "lease_id": "lease-1",
                        "stream_url": f"/v1/stream/{key}?lease=lease-1",
                        "sha256": digests[key],
                    }
                ).encode()
            else:
                assert isinstance(self.server, http.server.HTTPServer)
                resp = json.dumps(
                    {
                        "mode": "redirect_r2",
                        "key": key,
                        "url": (f"http://127.0.0.1:{self.server.server_port}/r2/{key}"),
                        "size_bytes": len(stored[key]),
                        "sha256": digests[key],
                    }
                ).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(resp)))
            self.end_headers()
            self.wfile.write(resp)

        def do_GET(self) -> None:
            if self.path.startswith("/v1/stream/"):
                key = self.path.removeprefix("/v1/stream/").split("?")[0]
                data = stored[key]
                self.send_response(200)
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                # Simulate stalled streaming chunks!
                mid = len(data) // 2
                self.wfile.write(data[:mid])
                self.wfile.flush()
                time.sleep(0.05)
                self.wfile.write(data[mid:])
                self.wfile.flush()
            elif self.path.startswith("/r2/"):
                key = self.path.removeprefix("/r2/")
                data = stored[key]
                self.send_response(200)
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)
            else:
                self.send_response(404)
                self.end_headers()

    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    port = srv.server_address[1]
    t = threading.Thread(target=srv.serve_forever, daemon=True)
    t.start()
    try:
        dist = tmp_path / "dist"
        dist.mkdir()
        (dist / "bin.dat").write_bytes(b"cross-compiled-payload" * 500)
        key = "soldr/999/1/test.tar"
        base_url = f"http://127.0.0.1:{port}"

        # Handoff 1: direct upload
        ho_direct = make_handoff_args(
            key=key,
            paths=[str(dist / "bin.dat")],
            base_dir=str(dist),
            daemon_url=None,
            cache_url=base_url,
            token="up-tok",
            ttl_secs=3600,
            force_python=True,
        )
        assert MOD.cmd_handoff(ho_direct) == 0
        out_direct = capsys.readouterr().out.strip()
        assert re.fullmatch(
            rf"\[forge-artifact\] action=handoff mode=direct "
            rf"key={re.escape(key)} handoff_ms=\d+ bytes={len(stored[key])} "
            rf"sha256_ok=true",
            out_direct,
        ), f"unexpected direct handoff telemetry: {out_direct!r}"

        # Handoff 2: streaming PUT /v1/handoff/{key} to host daemon with high priority
        daemon_key = "soldr/999/1/daemon.tar"
        ho_daemon = make_handoff_args(
            key=daemon_key,
            paths=[str(dist / "bin.dat")],
            base_dir=str(dist),
            daemon_url=base_url,
            cache_url=base_url,
            token="up-tok",
            ttl_secs=3600,
            priority="high",
            force_python=True,
        )
        assert MOD.cmd_handoff(ho_daemon) == 0
        assert daemon_requests == [
            DaemonHandoffRecord(
                key=daemon_key,
                content_type="application/x-tar",
                ttl_secs="3600",
                priority="high",
            )
        ]
        out_daemon = capsys.readouterr().out.strip()
        assert re.fullmatch(
            rf"\[forge-artifact\] action=handoff mode=daemon "
            rf"key={re.escape(daemon_key)} handoff_ms=\d+ "
            rf"bytes={len(stored[daemon_key])} sha256_ok=true",
            out_daemon,
        ), f"unexpected daemon handoff telemetry: {out_daemon!r}"

        # Fetch 1: stalled live stream lease
        out1 = tmp_path / "out1"
        fe1 = make_fetch_args(
            key=key,
            out=str(out1),
            extract=True,
            daemon_url=None,
            cache_url=base_url,
            token="dl-tok",
            wait_secs=5,
            force_python=True,
        )
        assert MOD.cmd_fetch(fe1) == 0
        assert (out1 / "bin.dat").read_bytes() == (dist / "bin.dat").read_bytes()
        out_stream = capsys.readouterr().out.strip()
        assert re.fullmatch(
            rf"\[forge-artifact\] action=fetch mode=stream-spool "
            rf"key={re.escape(key)} fetch_ms=\d+ bytes={len(stored[key])} "
            rf"sha256_ok=true",
            out_stream,
        ), f"unexpected stream fetch telemetry: {out_stream!r}"

        # Fetch 2: direct R2 redirect
        out2 = tmp_path / "out2"
        fe2 = make_fetch_args(
            key=key,
            out=str(out2),
            extract=True,
            daemon_url=None,
            cache_url=base_url,
            token="dl-tok",
            wait_secs=5,
            force_python=True,
        )
        assert MOD.cmd_fetch(fe2) == 0
        assert (out2 / "bin.dat").read_bytes() == (dist / "bin.dat").read_bytes()
        out_r2 = capsys.readouterr().out.strip()
        assert re.fullmatch(
            rf"\[forge-artifact\] action=fetch mode=redirect-r2 "
            rf"key={re.escape(key)} fetch_ms=\d+ bytes={len(stored[key])} "
            rf"sha256_ok=true",
            out_r2,
        ), f"unexpected redirect-r2 fetch telemetry: {out_r2!r}"
    finally:
        srv.shutdown()
        srv.server_close()


def test_native_handoff_normalizes_base_dir_paths_and_emits_telemetry(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
) -> None:
    dist = tmp_path / "dist"
    (dist / "package").mkdir(parents=True)
    (dist / "package" / "soldr").write_bytes(b"bin")
    (dist / "foo-tests.tar.zst").write_bytes(b"zst")
    monkeypatch.chdir(tmp_path)
    # Deterministic regardless of whether the host has forge-artifact v0.3/v0.4.

    args = make_handoff_args(
        key="soldr/1/1/foo.tar",
        base_dir="dist",
        paths=[
            "dist/package",
            "dist/foo-tests.tar.zst",
            str(dist / "package"),
            "already-relative.bin",
        ],
        daemon_url="http://172.17.0.1:7891",
        cache_url="https://artifacts.forge-ci.com",
        token="up-tok",
        ttl_secs=86400,
        force_python=False,
    )
    cmd = MOD._build_native_handoff_cmd(
        "/usr/local/bin/forge-artifact", args, supports_flag=_no_native_flags
    )
    assert cmd == [
        "/usr/local/bin/forge-artifact",
        "handoff",
        "--key",
        "soldr/1/1/foo.tar",
        "--cache-url",
        "https://artifacts.forge-ci.com",
        "--base-dir",
        "dist",
        "--path",
        "package",
        "--path",
        "foo-tests.tar.zst",
        "--path",
        "package",
        "--path",
        "already-relative.bin",
        "--daemon-url",
        "http://172.17.0.1:7891",
        "--token",
        "up-tok",
        "--fallback-direct",
        "--ttl-secs",
        "86400",
    ]

    recorded_cmds: list[list[str]] = []

    def fake_run_daemon(run_cmd: list[str]) -> object:
        recorded_cmds.append(run_cmd)
        payload = json.dumps(
            {
                "via": "daemon",
                "job_id": "j1",
                "key": "soldr/1/1/foo.tar",
                "size_bytes": 12345,
                "sha256": "abc",
                "registered": True,
                "status": "queued",
            }
        )
        print(payload)
        return MOD.NativeRunResult(returncode=0, stdout=payload, elapsed_ms=42)

    assert (
        MOD._run_native_handoff(
            "/usr/local/bin/forge-artifact", args, run_native=fake_run_daemon
        )
        == 0
    )
    assert len(recorded_cmds) == 1
    out = capsys.readouterr().out
    assert (
        "[forge-artifact] action=handoff mode=daemon "
        "key=soldr/1/1/foo.tar handoff_ms=42 bytes=12345 sha256_ok=true"
    ) in out

    def fake_run_direct(run_cmd: list[str]) -> object:
        recorded_cmds.append(run_cmd)
        payload = json.dumps(
            {
                "via": "direct_upload",
                "key": "soldr/1/1/foo.tar",
                "size_bytes": 6789,
                "sha256": "def",
            }
        )
        print(payload)
        return MOD.NativeRunResult(returncode=0, stdout=payload, elapsed_ms=99)

    assert (
        MOD._run_native_handoff(
            "/usr/local/bin/forge-artifact", args, run_native=fake_run_direct
        )
        == 0
    )
    out_direct = capsys.readouterr().out
    assert (
        "[forge-artifact] action=handoff mode=direct "
        "key=soldr/1/1/foo.tar handoff_ms=99 bytes=6789 sha256_ok=true"
    ) in out_direct


def test_native_fetch_emits_structured_telemetry(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
) -> None:
    args = make_fetch_args(
        key="soldr/1/1/foo.tar",
        out=str(tmp_path / "artifact"),
        extract=True,
        cache_url="https://artifacts.forge-ci.com",
        token="dl-tok",
        wait_secs=90,
        force_python=False,
    )

    def fake_stream(run_cmd: list[str]) -> object:
        assert run_cmd[:3] == ["/usr/local/bin/forge-artifact", "fetch", "--key"]
        payload = json.dumps(
            {
                "key": "soldr/1/1/foo.tar",
                "mode": "stream_lease",
                "size_bytes": 54321,
                "sha256": "abc",
                "output_path": str(tmp_path / "artifact"),
            }
        )
        print(payload)
        return MOD.NativeRunResult(returncode=0, stdout=payload, elapsed_ms=150)

    assert (
        MOD._run_native_fetch(
            "/usr/local/bin/forge-artifact", args, run_native=fake_stream
        )
        == 0
    )
    out_stream = capsys.readouterr().out
    assert (
        "[forge-artifact] action=fetch mode=stream-spool "
        "key=soldr/1/1/foo.tar fetch_ms=150 bytes=54321 sha256_ok=true"
    ) in out_stream

    def fake_r2(run_cmd: list[str]) -> object:
        payload = json.dumps(
            {
                "key": "soldr/1/1/foo.tar",
                "mode": "r2_direct",
                "size_bytes": 98765,
                "sha256": "def",
                "output_path": str(tmp_path / "artifact"),
            }
        )
        print(payload)
        return MOD.NativeRunResult(returncode=0, stdout=payload, elapsed_ms=210)

    assert (
        MOD._run_native_fetch("/usr/local/bin/forge-artifact", args, run_native=fake_r2)
        == 0
    )
    out_r2 = capsys.readouterr().out
    assert (
        "[forge-artifact] action=fetch mode=redirect-r2 "
        "key=soldr/1/1/foo.tar fetch_ms=210 bytes=98765 sha256_ok=true"
    ) in out_r2

    def fake_lan(run_cmd: list[str]) -> object:
        payload = json.dumps(
            {
                "key": "soldr/1/1/foo.tar",
                "mode": "local_lan",
                "size_bytes": 77777,
                "sha256": "ghi",
                "output_path": str(tmp_path / "artifact"),
            }
        )
        print(payload)
        return MOD.NativeRunResult(returncode=0, stdout=payload, elapsed_ms=12)

    assert (
        MOD._run_native_fetch(
            "/usr/local/bin/forge-artifact", args, run_native=fake_lan
        )
        == 0
    )
    out_lan = capsys.readouterr().out
    assert (
        "[forge-artifact] action=fetch mode=local-lan "
        "key=soldr/1/1/foo.tar fetch_ms=12 bytes=77777 sha256_ok=true"
    ) in out_lan


def test_native_priority_and_daemon_url_forwarding_probes_help(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    dist = tmp_path / "dist"
    dist.mkdir()
    (dist / "package.tar.zst").write_bytes(b"pkg")
    monkeypatch.chdir(tmp_path)

    ho_args = make_handoff_args(
        key="soldr/1/1/foo.tar",
        base_dir="dist",
        paths=["dist/package.tar.zst"],
        daemon_url="http://172.17.0.1:7891",
        cache_url="https://artifacts.forge-ci.com",
        token="up-tok",
        ttl_secs=86400,
        priority="high",
        force_python=False,
    )
    # v0.3.0 binary: --priority absent -> omitted cleanly
    cmd_v03 = MOD._build_native_handoff_cmd(
        "/usr/local/bin/forge-artifact",
        ho_args,
        supports_priority=False,
        supports_compress=False,
    )
    assert "--priority" not in cmd_v03

    # v0.4.0 binary: --priority supported, --compress absent -> only --priority forwarded
    cmd_v04 = MOD._build_native_handoff_cmd(
        "/usr/local/bin/forge-artifact",
        ho_args,
        supports_priority=True,
        supports_compress=False,
    )
    assert cmd_v04[-2:] == ["--priority", "high"]
    assert "--compress" not in cmd_v04

    # Fetch --daemon-url forwarding follows the same v0.3 vs v0.4 probe
    fe_args = make_fetch_args(
        key="soldr/1/1/foo.tar",
        out=str(tmp_path / "artifact"),
        extract=True,
        daemon_url="http://172.17.0.1:7891",
        cache_url="https://artifacts.forge-ci.com",
        token="dl-tok",
        wait_secs=90,
        force_python=False,
    )
    fe_v03 = MOD._build_native_fetch_cmd(
        "/usr/local/bin/forge-artifact", fe_args, supports_daemon_url=False
    )
    assert "--daemon-url" not in fe_v03
    fe_v04 = MOD._build_native_fetch_cmd(
        "/usr/local/bin/forge-artifact", fe_args, supports_daemon_url=True
    )
    assert fe_v04[-2:] == ["--daemon-url", "http://172.17.0.1:7891"]

    # Exercise real subprocess --help probe via a tiny shell stub (PY-003 safe)
    stub_v04 = tmp_path / "forge-artifact-v04"
    stub_v04.write_text(
        "#!/bin/sh\necho '  --priority <PRIORITY>'\necho '  --daemon-url <URL>'\n",
        encoding="utf-8",
    )
    stub_v04.chmod(0o755)
    assert MOD._native_subcommand_supports_flag(str(stub_v04), "handoff", "--priority")
    assert MOD._native_subcommand_supports_flag(str(stub_v04), "fetch", "--daemon-url")

    stub_v03 = tmp_path / "forge-artifact-v03"
    stub_v03.write_text("#!/bin/sh\necho '  --key <KEY>'\n", encoding="utf-8")
    stub_v03.chmod(0o755)
    assert not MOD._native_subcommand_supports_flag(
        str(stub_v03), "handoff", "--priority"
    )
    assert not MOD._native_subcommand_supports_flag(
        str(stub_v03), "fetch", "--daemon-url"
    )


def test_local_lan_fetch_fast_path_hit_and_fallbacks(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
) -> None:
    dist = tmp_path / "dist"
    dist.mkdir()
    payload_file = dist / "bin.dat"
    payload_file.write_bytes(b"lan-fast-path-payload" * 400)
    tar_path = tmp_path / "packed.tar"
    MOD.pack_tar(dist, [payload_file], tar_path)
    tar_bytes = tar_path.read_bytes()
    tar_sha = hashlib.sha256(tar_bytes).hexdigest()

    key = "soldr/42/1/soldr-ci-e2e-linux-x64-musl.tar"
    local_hits: list[str] = []
    lease_hits: list[str] = []
    lan_mode = {"state": "hit"}

    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, format: str, *args: object) -> None:
            return

        def do_GET(self) -> None:
            if self.path.startswith("/v1/local/"):
                req_key = self.path.removeprefix("/v1/local/")
                local_hits.append(req_key)
                if lan_mode["state"] == "hit":
                    self.send_response(200)
                    self.send_header("Content-Length", str(len(tar_bytes)))
                    self.send_header("X-Artifact-Sha256", tar_sha)
                    self.end_headers()
                    self.wfile.write(tar_bytes)
                elif lan_mode["state"] == "bad_sha":
                    self.send_response(200)
                    self.send_header("Content-Length", str(len(tar_bytes)))
                    self.send_header("X-Artifact-Sha256", "0" * 64)
                    self.end_headers()
                    self.wfile.write(tar_bytes)
                else:
                    self.send_response(404)
                    self.end_headers()
                return
            if self.path.startswith("/r2/"):
                self.send_response(200)
                self.send_header("Content-Length", str(len(tar_bytes)))
                self.end_headers()
                self.wfile.write(tar_bytes)
                return
            self.send_response(404)
            self.end_headers()

        def do_POST(self) -> None:
            req_key = self.path.removeprefix("/v1/lease/")
            lease_hits.append(req_key)
            assert isinstance(self.server, http.server.HTTPServer)
            resp = json.dumps(
                {
                    "mode": "redirect_r2",
                    "key": req_key,
                    "url": f"http://127.0.0.1:{self.server.server_port}/r2/{req_key}",
                    "size_bytes": len(tar_bytes),
                    "sha256": tar_sha,
                }
            ).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(resp)))
            self.end_headers()
            self.wfile.write(resp)

    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    port = srv.server_address[1]
    t = threading.Thread(target=srv.serve_forever, daemon=True)
    t.start()
    try:
        base_url = f"http://127.0.0.1:{port}"

        # Case 1: 200 OK local-lan hit via daemon_url; never touches /v1/lease/
        out_hit = tmp_path / "out_hit"
        fe_hit = make_fetch_args(
            key=key,
            out=str(out_hit),
            extract=True,
            daemon_url=base_url,
            cache_url=base_url,
            token="dl-tok",
            wait_secs=5,
            force_python=True,
        )
        assert MOD.cmd_fetch(fe_hit) == 0
        assert (out_hit / "bin.dat").read_bytes() == payload_file.read_bytes()
        assert local_hits == [key]
        assert lease_hits == []
        out_line = capsys.readouterr().out.strip()
        assert re.fullmatch(
            rf"\[forge-artifact\] action=fetch mode=local-lan "
            rf"key={re.escape(key)} fetch_ms=\d+ bytes={len(tar_bytes)} "
            rf"sha256_ok=true",
            out_line,
        ), f"unexpected local-lan fetch telemetry: {out_line!r}"

        # Case 2: 404 miss on /v1/local/{key} falls through seamlessly to cache
        lan_mode["state"] = "miss"
        out_miss = tmp_path / "out_miss"
        fe_miss = make_fetch_args(
            key=key,
            out=str(out_miss),
            extract=True,
            daemon_url=base_url,
            cache_url=base_url,
            token="dl-tok",
            wait_secs=5,
            force_python=True,
        )
        assert MOD.cmd_fetch(fe_miss) == 0
        assert (out_miss / "bin.dat").read_bytes() == payload_file.read_bytes()
        assert lease_hits == [key]
        out_miss_line = capsys.readouterr().out.strip()
        assert "mode=redirect-r2" in out_miss_line

        # Case 3: SHA-256 mismatch on /v1/local/{key} falls back cleanly to cache
        lan_mode["state"] = "bad_sha"
        out_bad = tmp_path / "out_bad"
        fe_bad = make_fetch_args(
            key=key,
            out=str(out_bad),
            extract=True,
            daemon_url=base_url,
            cache_url=base_url,
            token="dl-tok",
            wait_secs=5,
            force_python=True,
        )
        assert MOD.cmd_fetch(fe_bad) == 0
        assert (out_bad / "bin.dat").read_bytes() == payload_file.read_bytes()
        assert len(lease_hits) == 2
        captured = capsys.readouterr()
        assert "local-lan SHA-256 mismatch" in captured.err
        assert "mode=redirect-r2" in captured.out
    finally:
        srv.shutdown()
        srv.server_close()


def test_ci_workflows_wire_artifact_priority_and_windows_gnu_strip() -> None:
    repo_root = Path(__file__).resolve().parent.parent
    cross = (
        repo_root / ".github" / "workflows" / "_ci-cross-build-linux.yml"
    ).read_text(encoding="utf-8")
    ci = (repo_root / ".github" / "workflows" / "ci.yml").read_text(encoding="utf-8")

    assert "artifact_priority:" in cross
    assert '--priority "${{ inputs.artifact_priority }}"' in cross
    assert "CARGO_PROFILE_CI_NEXTEST_STRIP=symbols" in cross

    for high_job in (
        "e2e-macos-x64-build",
        "e2e-macos-arm64-build",
        "e2e-windows-x64-build",
        "e2e-windows-x64-gnu-build",
        "e2e-windows-arm64-build",
    ):
        start = ci.index(f"  {high_job}:\n")
        next_job = re.search(r"\n  [a-z0-9-]+:\n", ci[start + 1 :])
        end = start + 1 + next_job.start() if next_job else len(ci)
        assert "artifact_priority: high" in ci[start:end], high_job

    gnu_start = ci.index("  e2e-linux-x64-gnu-build:\n")
    gnu_end = ci.index("  e2e-linux-arm64-build:\n", gnu_start)
    assert "artifact_priority: low" in ci[gnu_start:gnu_end]


def test_native_compress_forwarding_and_v04_fallback(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    dist = tmp_path / "dist"
    dist.mkdir()
    (dist / "package.tar").write_bytes(b"pkg")
    monkeypatch.chdir(tmp_path)

    parsed_default = MOD._build_parser().parse_args(
        ["handoff", "--key", "soldr/1/1/a.tar", "--path", "dist/package.tar"]
    )
    assert parsed_default.compress == "auto"

    parsed_zstd = MOD._build_parser().parse_args(
        [
            "handoff",
            "--key",
            "soldr/1/1/a.tar",
            "--path",
            "dist/package.tar",
            "--compress",
            "zstd",
        ]
    )
    assert parsed_zstd.compress == "zstd"

    ho_args = make_handoff_args(
        key="soldr/1/1/foo.tar",
        base_dir="dist",
        paths=["dist/package.tar"],
        daemon_url="http://172.17.0.1:7891",
        cache_url="https://artifacts.forge-ci.com",
        token="up-tok",
        ttl_secs=86400,
        priority="normal",
        compress="auto",
        force_python=False,
    )
    # v0.4.0 binary: --compress absent -> omitted cleanly
    cmd_v04 = MOD._build_native_handoff_cmd(
        "/usr/local/bin/forge-artifact",
        ho_args,
        supports_priority=True,
        supports_compress=False,
    )
    assert "--compress" not in cmd_v04

    # v0.5.0+ binary: --compress supported -> forwarded with value
    cmd_v05 = MOD._build_native_handoff_cmd(
        "/usr/local/bin/forge-artifact",
        ho_args,
        supports_priority=True,
        supports_compress=True,
    )
    assert cmd_v05[-2:] == ["--compress", "auto"]

    ho_none = ho_args._replace(compress="none")
    cmd_none = MOD._build_native_handoff_cmd(
        "/usr/local/bin/forge-artifact",
        ho_none,
        supports_priority=True,
        supports_compress=True,
    )
    assert cmd_none[-2:] == ["--compress", "none"]

    # Exercise real subprocess --help probe for v0.4 vs v0.5 stubs
    stub_v04 = tmp_path / "forge-artifact-v04"
    stub_v04.write_text("#!/bin/sh\necho '  --priority <PRIORITY>'\n", encoding="utf-8")
    stub_v04.chmod(0o755)
    assert not MOD._native_subcommand_supports_flag(
        str(stub_v04), "handoff", "--compress"
    )

    stub_v05 = tmp_path / "forge-artifact-v05"
    stub_v05.write_text(
        "#!/bin/sh\necho '  --priority <PRIORITY>'\necho '  --compress <MODE>'\n",
        encoding="utf-8",
    )
    stub_v05.chmod(0o755)
    assert MOD._native_subcommand_supports_flag(str(stub_v05), "handoff", "--compress")


def test_direct_r2_handoff_telemetry_normalization(
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
) -> None:
    cases = [
        {"via": "direct_r2", "size_bytes": 1111},
        {"via": "direct-r2", "size_bytes": 2222},
        {"mode": "direct_r2", "size_bytes": 3333},
        {"mode": "direct-r2", "size_bytes": 4444},
        {"via": "direct_upload", "mode": "direct_r2", "size_bytes": 5555},
    ]
    for payload in cases:
        telem = MOD._parse_native_handoff_telemetry(json.dumps(payload), "direct")
        assert telem.mode is MOD.TransferMode.DIRECT_R2, payload
        assert telem.size_bytes == payload["size_bytes"]

    args = make_handoff_args(
        key="soldr/80/1/r2.tar",
        base_dir=None,
        paths=["a.bin"],
        daemon_url=None,
        cache_url="https://artifacts.forge-ci.com",
        token="up-tok",
        ttl_secs=86400,
        force_python=False,
    )

    def fake_run_r2(_cmd: list[str]) -> object:
        payload = json.dumps(
            {"via": "direct_r2", "key": "soldr/80/1/r2.tar", "size_bytes": 424242}
        )
        print(payload)
        return MOD.NativeRunResult(returncode=0, stdout=payload, elapsed_ms=77)

    assert (
        MOD._run_native_handoff(
            "/usr/local/bin/forge-artifact",
            args,
            run_native=fake_run_r2,
            supports_flag=_no_native_flags,
        )
        == 0
    )
    out = capsys.readouterr().out
    assert (
        "[forge-artifact] action=handoff mode=direct-r2 "
        "key=soldr/80/1/r2.tar handoff_ms=77 bytes=424242 sha256_ok=true"
    ) in out


@dataclass(frozen=True)
class _OidcRequestRecord:
    path: str
    authorization: str | None


@dataclass
class _OidcMockState:
    oidc_requests: list[_OidcRequestRecord]
    exchange_jwts: list[str]
    auth_headers: list[str | None]
    expected_req_token: str = "gh-oidc-req-secret"
    issued_jwt: str = "eyJhbGciOiJSUzI1NiJ9.mock-jwt.sig"
    exchanged_token: str = "fo1.run-scoped-ephemeral-secret"
    fail_oidc: bool = False
    fail_exchange: bool = False
    purge_status: int = 200
    purge_paths: list[str] | None = None


class _OidcMockServer(http.server.ThreadingHTTPServer):
    state: _OidcMockState


@dataclass(frozen=True)
class _RunningOidcServer:
    server: _OidcMockServer
    base_url: str


class _OidcMockHandler(http.server.BaseHTTPRequestHandler):
    def log_message(self, format: str, *args: object) -> None:
        return

    def _state(self) -> _OidcMockState:
        assert isinstance(self.server, _OidcMockServer)
        return self.server.state

    def _send_json(self, status: int, body: object) -> None:
        raw = json.dumps(body).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    def do_GET(self) -> None:
        st = self._state()
        if not self.path.startswith("/gh-oidc"):
            self._send_json(404, {"error": "not found"})
            return
        st.oidc_requests.append(
            _OidcRequestRecord(
                path=self.path, authorization=self.headers.get("Authorization")
            )
        )
        if st.fail_oidc:
            self._send_json(500, {"error": "oidc unavailable"})
            return
        if self.headers.get("Authorization") != f"Bearer {st.expected_req_token}":
            self._send_json(401, {"error": "unauthorized"})
            return
        self._send_json(200, {"value": st.issued_jwt})

    def do_POST(self) -> None:
        st = self._state()
        length = int(self.headers.get("Content-Length", "0"))
        raw = self.rfile.read(length)
        if self.path != "/v1/auth/oidc":
            self._send_json(404, {"error": "not found"})
            return
        if st.fail_exchange:
            self._send_json(403, {"error": "invalid oidc jwt"})
            return
        payload = json.loads(raw.decode("utf-8"))
        st.exchange_jwts.append(payload["token"])
        self._send_json(200, {"token": st.exchanged_token})

    def do_PUT(self) -> None:
        st = self._state()
        length = int(self.headers.get("Content-Length", "0"))
        body = self.rfile.read(length)
        st.auth_headers.append(self.headers.get("Authorization"))
        sha = hashlib.sha256(body).hexdigest()
        self._send_json(200, {"size_bytes": len(body), "sha256": sha})

    def do_DELETE(self) -> None:
        st = self._state()
        st.auth_headers.append(self.headers.get("Authorization"))
        if st.purge_paths is not None:
            st.purge_paths.append(self.path)
        if st.purge_status != 200:
            self._send_json(st.purge_status, {"error": "purge boom"})
            return
        self._send_json(200, {"deleted": 7, "bytes_reclaimed": 1048576})


def _start_oidc_and_cache_server(
    state: _OidcMockState,
) -> _RunningOidcServer:
    srv = _OidcMockServer(("127.0.0.1", 0), _OidcMockHandler)
    srv.state = state
    port = srv.server_address[1]
    thread = threading.Thread(target=srv.serve_forever, daemon=True)
    thread.start()
    return _RunningOidcServer(server=srv, base_url=f"http://127.0.0.1:{port}")


def test_exchange_github_oidc_token_and_resolution_fallback(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
) -> None:
    req_secret = "gh-oidc-req-secret"
    jwt_secret = "eyJhbGciOiJSUzI1NiJ9.mock-jwt.sig"
    fo1_secret = "fo1.run-scoped-ephemeral-secret"
    static_secret = "static-fallback-secret"

    state = _OidcMockState(
        oidc_requests=[],
        exchange_jwts=[],
        auth_headers=[],
        expected_req_token=req_secret,
        issued_jwt=jwt_secret,
        exchanged_token=fo1_secret,
    )
    running = _start_oidc_and_cache_server(state)
    srv, base_url = running.server, running.base_url
    try:
        monkeypatch.setenv(
            "ACTIONS_ID_TOKEN_REQUEST_URL", f"{base_url}/gh-oidc?api-version=2.0"
        )
        monkeypatch.setenv("ACTIONS_ID_TOKEN_REQUEST_TOKEN", req_secret)
        monkeypatch.delenv("FORGE_ARTIFACT_USE_OIDC", raising=False)

        # Direct exchange helper appends &audience=<url_encoded cache_url>
        tok = MOD.exchange_github_oidc_token(f"{base_url}/")
        assert tok == fo1_secret
        assert state.exchange_jwts == [jwt_secret]
        last_oidc = state.oidc_requests[-1]
        assert last_oidc.authorization == f"Bearer {req_secret}"
        assert "api-version=2.0&audience=" in last_oidc.path
        assert "http%3A%2F%2F127.0.0.1%3A" in last_oidc.path

        # URL without query string uses ?audience=...
        monkeypatch.setenv("ACTIONS_ID_TOKEN_REQUEST_URL", f"{base_url}/gh-oidc")
        assert (
            MOD.exchange_github_oidc_token(base_url, audience="custom-aud")
            == fo1_secret
        )
        assert state.oidc_requests[-1].path == "/gh-oidc?audience=custom-aud"

        # Auto-OIDC when --token is omitted and OIDC env vars are present
        dist = tmp_path / "dist"
        dist.mkdir()
        (dist / "a.bin").write_bytes(b"payload")
        ho_auto = make_handoff_args(
            key="soldr/1/1/auto.tar",
            paths=[str(dist / "a.bin")],
            base_dir=str(dist),
            daemon_url=None,
            cache_url=base_url,
            token=None,
            oidc=False,
            ttl_secs=60,
            force_python=True,
        )
        assert MOD.cmd_handoff(ho_auto) == 0
        assert state.auth_headers[-1] == f"Bearer {fo1_secret}"

        # FORGE_ARTIFACT_USE_OIDC=1 prefers OIDC over static token
        monkeypatch.setenv("FORGE_ARTIFACT_USE_OIDC", "1")
        ho_env = ho_auto._replace(token=static_secret)
        assert MOD.cmd_handoff(ho_env) == 0
        assert state.auth_headers[-1] == f"Bearer {fo1_secret}"

        # When OIDC fails and static token is set, gracefully fall back and never leak tokens
        state.fail_exchange = True
        ho_fallback = ho_auto._replace(token=static_secret, oidc=True)
        assert MOD.cmd_handoff(ho_fallback) == 0
        assert state.auth_headers[-1] == f"Bearer {static_secret}"
        captured = capsys.readouterr()
        assert "falling back to static token" in captured.err
        combined = captured.out + captured.err
        for secret in (req_secret, jwt_secret, fo1_secret, static_secret):
            assert secret not in combined
    finally:
        srv.shutdown()
        srv.server_close()


def test_purge_prefix_success_oidc_and_best_effort(
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
) -> None:
    req_secret = "gh-oidc-req-secret"
    fo1_secret = "fo1.purge-scoped-secret"
    state = _OidcMockState(
        oidc_requests=[],
        exchange_jwts=[],
        auth_headers=[],
        expected_req_token=req_secret,
        exchanged_token=fo1_secret,
        purge_paths=[],
    )
    running = _start_oidc_and_cache_server(state)
    srv, base_url = running.server, running.base_url
    try:
        monkeypatch.delenv("ACTIONS_ID_TOKEN_REQUEST_URL", raising=False)
        monkeypatch.delenv("ACTIONS_ID_TOKEN_REQUEST_TOKEN", raising=False)
        monkeypatch.delenv("FORGE_ARTIFACT_USE_OIDC", raising=False)

        # Static token purge-prefix via CLI main()
        rc = MOD.main(
            [
                "purge-prefix",
                "--cache-url",
                base_url,
                "--prefix",
                "soldr/12345/",
                "--token",
                "purge-tok",
            ]
        )
        assert rc == 0
        assert state.purge_paths == ["/v1/artifacts/prefix/soldr/12345/"]
        assert state.auth_headers[-1] == "Bearer purge-tok"
        out = capsys.readouterr().out.strip()
        assert out == (
            "[forge-artifact] action=purge-prefix mode=r2 "
            "prefix=soldr/12345/ deleted=7 bytes_reclaimed=1048576"
        )

        # OIDC purge-prefix via CLI main()
        monkeypatch.setenv("ACTIONS_ID_TOKEN_REQUEST_URL", f"{base_url}/gh-oidc")
        monkeypatch.setenv("ACTIONS_ID_TOKEN_REQUEST_TOKEN", req_secret)
        rc_oidc = MOD.main(
            [
                "purge-prefix",
                "--cache-url",
                base_url,
                "--prefix",
                "soldr/99999/",
                "--oidc",
            ]
        )
        assert rc_oidc == 0
        assert state.auth_headers[-1] == f"Bearer {fo1_secret}"
        assert "prefix=soldr/99999/ deleted=7 bytes_reclaimed=1048576" in (
            capsys.readouterr().out
        )

        # HTTP 500 without --best-effort raises
        state.purge_status = 500
        with pytest.raises(RuntimeError, match="purge-prefix HTTP 500"):
            MOD.main(
                [
                    "purge-prefix",
                    "--cache-url",
                    base_url,
                    "--prefix",
                    "soldr/12345/",
                    "--token",
                    "purge-tok",
                ]
            )

        # HTTP 500 with --best-effort logs warning and exits 0
        rc_be = MOD.main(
            [
                "purge-prefix",
                "--cache-url",
                base_url,
                "--prefix",
                "soldr/12345/",
                "--token",
                "purge-tok",
                "--best-effort",
            ]
        )
        assert rc_be == 0
        captured = capsys.readouterr()
        assert "--best-effort" in captured.err
        assert "purge-tok" not in captured.err

        # OIDC failure with --best-effort also exits 0 without leaking secrets
        state.fail_oidc = True
        rc_oidc_be = MOD.main(
            [
                "purge-prefix",
                "--cache-url",
                base_url,
                "--prefix",
                "soldr/12345/",
                "--oidc",
                "--best-effort",
            ]
        )
        assert rc_oidc_be == 0
        captured_oidc = capsys.readouterr()
        assert "--best-effort" in captured_oidc.err
        assert req_secret not in captured_oidc.err
        assert fo1_secret not in captured_oidc.err
    finally:
        srv.shutdown()
        srv.server_close()

    # After server shutdown, network connection error with --best-effort also exits 0
    rc_net_be = MOD.main(
        [
            "purge-prefix",
            "--cache-url",
            base_url,
            "--prefix",
            "soldr/12345/",
            "--token",
            "purge-tok",
            "--best-effort",
        ]
    )
    assert rc_net_be == 0
    net_err = capsys.readouterr().err
    assert "--best-effort" in net_err
    assert "purge-tok" not in net_err


def test_native_fetch_receives_oidc_resolved_token(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    fo1_secret = "fo1.native-fetch-oidc-token"
    state = _OidcMockState(
        oidc_requests=[],
        exchange_jwts=[],
        auth_headers=[],
        exchanged_token=fo1_secret,
    )
    running = _start_oidc_and_cache_server(state)
    srv, base_url = running.server, running.base_url
    try:
        monkeypatch.setenv("ACTIONS_ID_TOKEN_REQUEST_URL", f"{base_url}/gh-oidc")
        monkeypatch.setenv("ACTIONS_ID_TOKEN_REQUEST_TOKEN", state.expected_req_token)
        monkeypatch.delenv("FORGE_ARTIFACT_USE_OIDC", raising=False)
        probes = MOD.NativeProbes(
            which=lambda _name: "/usr/local/bin/forge-artifact",
            supports_flag=_no_native_flags,
        )
        captured_cmds: list[list[str]] = []

        def fake_native_fetch(cmd: list[str]) -> object:
            captured_cmds.append(cmd)
            payload = json.dumps({"mode": "r2_direct", "size_bytes": 123})
            return MOD.NativeRunResult(returncode=0, stdout=payload, elapsed_ms=10)

        fe_args = make_fetch_args(
            key="soldr/1/1/x.tar",
            out=str(tmp_path / "out"),
            extract=True,
            daemon_url=None,
            cache_url=base_url,
            token=None,
            oidc=True,
            wait_secs=30,
            force_python=False,
        )
        assert MOD.cmd_fetch(fe_args, run_native=fake_native_fetch, probes=probes) == 0
        assert len(captured_cmds) == 1
        tok_idx = captured_cmds[0].index("--token")
        assert captured_cmds[0][tok_idx + 1] == fo1_secret
    finally:
        srv.shutdown()
        srv.server_close()


@dataclass(frozen=True)
class _DirectR2InitRecord:
    key: str
    authorization: str | None
    size_bytes: int
    sha256: str
    content_type: str | None
    ttl_secs: int | None


@dataclass(frozen=True)
class _DirectR2PartPutRecord:
    part_number: int
    authorization: str | None
    body: bytes


@dataclass(frozen=True)
class _DirectR2CompletePartRecord:
    part_number: int
    etag: str


@dataclass(frozen=True)
class _DirectR2CompleteRecord:
    key: str
    authorization: str | None
    upload_id: str
    r2_upload_id: str
    sha256: str
    size_bytes: int
    parts: tuple[_DirectR2CompletePartRecord, ...]


@dataclass(frozen=True)
class _RelayUploadRecord:
    key: str
    authorization: str | None
    body: bytes


@dataclass(frozen=True)
class _DirectR2PartDescriptor:
    part_number: int
    offset: int
    size: int
    url: str


@dataclass
class _DirectR2MockState:
    lock: threading.Lock
    base_url: str
    init_mode: (
        str  # "direct_r2", "relay_chunked", or HTTP status string like "404"/"501"
    )
    part_size: int
    init_requests: list[_DirectR2InitRecord]
    part_puts: list[_DirectR2PartPutRecord]
    complete_requests: list[_DirectR2CompleteRecord]
    relay_uploads: list[_RelayUploadRecord]
    fail_part_once: set[int]


class _DirectR2MockServer(http.server.ThreadingHTTPServer):
    state: _DirectR2MockState


@dataclass(frozen=True)
class _RunningDirectR2Server:
    server: _DirectR2MockServer
    state: _DirectR2MockState


class _DirectR2MockHandler(http.server.BaseHTTPRequestHandler):
    def log_message(self, format: str, *args: object) -> None:
        return

    def _state(self) -> _DirectR2MockState:
        assert isinstance(self.server, _DirectR2MockServer)
        return self.server.state

    def _send_json(self, status: int, body: object) -> None:
        raw = json.dumps(body).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    def _handle_init(self, st: _DirectR2MockState, raw_body: bytes) -> None:
        payload = json.loads(raw_body.decode("utf-8"))
        key = self.path.removeprefix("/v1/direct-r2/init/")
        size_bytes = int(payload["size_bytes"])
        ttl_raw = payload.get("ttl_secs")
        rec = _DirectR2InitRecord(
            key=key,
            authorization=self.headers.get("Authorization"),
            size_bytes=size_bytes,
            sha256=str(payload.get("sha256", "")),
            content_type=payload.get("content_type"),
            ttl_secs=int(ttl_raw) if ttl_raw is not None else None,
        )
        with st.lock:
            st.init_requests.append(rec)
            mode = st.init_mode
        if mode.isdigit():
            self._send_json(int(mode), {"error": f"status {mode}"})
            return
        if mode == "relay_chunked":
            self._send_json(
                200,
                {"mode": "relay_chunked", "key": key, "reason": "waiter_attached"},
            )
            return
        parts: list[_DirectR2PartDescriptor] = []
        offset = 0
        part_num = 1
        while offset < size_bytes:
            chunk_len = min(st.part_size, size_bytes - offset)
            parts.append(
                _DirectR2PartDescriptor(
                    part_number=part_num,
                    offset=offset,
                    size=chunk_len,
                    url=f"{st.base_url}/r2-part/{part_num}?X-Amz-Signature=mock",
                )
            )
            offset += chunk_len
            part_num += 1
        self._send_json(
            200,
            {
                "mode": "direct_r2",
                "key": key,
                "upload_id": "up-direct-1",
                "r2_upload_id": "r2-mp-1",
                "part_size": st.part_size,
                "parts": [asdict(p) for p in parts],
                "expires_at": "2099-01-01T00:00:00Z",
            },
        )

    def _handle_complete(self, st: _DirectR2MockState, raw_body: bytes) -> None:
        payload = json.loads(raw_body.decode("utf-8"))
        key = self.path.removeprefix("/v1/direct-r2/complete/")
        parts = tuple(
            _DirectR2CompletePartRecord(
                part_number=int(p["part_number"]),
                etag=str(p["etag"]),
            )
            for p in payload["parts"]
        )
        rec = _DirectR2CompleteRecord(
            key=key,
            authorization=self.headers.get("Authorization"),
            upload_id=str(payload["upload_id"]),
            r2_upload_id=str(payload.get("r2_upload_id", "")),
            sha256=str(payload.get("sha256", "")),
            size_bytes=int(payload.get("size_bytes", 0)),
            parts=parts,
        )
        with st.lock:
            st.complete_requests.append(rec)
        self._send_json(
            200,
            {
                "key": key,
                "upload_id": rec.upload_id,
                "state": "ready",
                "size_bytes": rec.size_bytes,
                "sha256": rec.sha256,
                "expires_at": "2099-01-01T00:00:00Z",
            },
        )

    def do_POST(self) -> None:
        st = self._state()
        length = int(self.headers.get("Content-Length", "0"))
        raw_body = self.rfile.read(length)
        if self.path.startswith("/v1/direct-r2/init/"):
            self._handle_init(st, raw_body)
            return
        if self.path.startswith("/v1/direct-r2/complete/"):
            self._handle_complete(st, raw_body)
            return
        self._send_json(404, {"error": "not found"})

    def do_PUT(self) -> None:
        st = self._state()
        length = int(self.headers.get("Content-Length", "0"))
        body = self.rfile.read(length)
        if self.path.startswith("/r2-part/"):
            part_str = self.path.removeprefix("/r2-part/").split("?")[0]
            part_num = int(part_str)
            with st.lock:
                st.part_puts.append(
                    _DirectR2PartPutRecord(
                        part_number=part_num,
                        authorization=self.headers.get("Authorization"),
                        body=body,
                    )
                )
                should_fail = part_num in st.fail_part_once
                if should_fail:
                    st.fail_part_once.remove(part_num)
            if should_fail:
                self._send_json(503, {"error": "transient r2 hiccup"})
                return
            etag = f'"{hashlib.md5(body).hexdigest()}"'
            self.send_response(200)
            self.send_header("ETag", etag)
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        if self.path.startswith("/v1/upload/"):
            key = self.path.removeprefix("/v1/upload/")
            with st.lock:
                st.relay_uploads.append(
                    _RelayUploadRecord(
                        key=key,
                        authorization=self.headers.get("Authorization"),
                        body=body,
                    )
                )
            sha = hashlib.sha256(body).hexdigest()
            self._send_json(200, {"size_bytes": len(body), "sha256": sha})
            return
        self._send_json(404, {"error": "not found"})


def _start_direct_r2_server(
    *, init_mode: str = "direct_r2", part_size: int = 4096
) -> _RunningDirectR2Server:
    state = _DirectR2MockState(
        lock=threading.Lock(),
        base_url="",
        init_mode=init_mode,
        part_size=part_size,
        init_requests=[],
        part_puts=[],
        complete_requests=[],
        relay_uploads=[],
        fail_part_once=set(),
    )
    srv = _DirectR2MockServer(("127.0.0.1", 0), _DirectR2MockHandler)
    state.base_url = f"http://127.0.0.1:{srv.server_address[1]}"
    srv.state = state
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    return _RunningDirectR2Server(server=srv, state=state)


def test_python_direct_r2_multipart_upload_no_auth_on_presigned_and_telemetry(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
) -> None:
    running = _start_direct_r2_server(init_mode="direct_r2", part_size=4096)
    srv, state = running.server, running.state
    state.fail_part_once.add(2)  # Force retry + backoff on part 2
    try:
        dist = tmp_path / "dist"
        dist.mkdir()
        (dist / "large.bin").write_bytes(b"direct-r2-multipart-payload!" * 600)

        key = "soldr/90/1/hosted-bundle.tar"
        ho_args = make_handoff_args(
            key=key,
            paths=[str(dist / "large.bin")],
            base_dir=str(dist),
            daemon_url=None,
            cache_url=state.base_url,
            token="upload-secret",
            ttl_secs=7200,
            force_python=True,
        )
        assert (
            MOD.cmd_handoff(
                ho_args, direct_r2_min_bytes=1024, direct_r2_initial_backoff=0.01
            )
            == 0
        )

        # Zero bytes went through Render relay PUT /v1/upload
        assert state.relay_uploads == []
        assert len(state.init_requests) == 1
        init_rec = state.init_requests[0]
        assert init_rec.key == key
        assert init_rec.authorization == "Bearer upload-secret"
        assert init_rec.content_type == "application/octet-stream"
        assert init_rec.ttl_secs == 7200

        # Presigned PUTs MUST carry ZERO Authorization header; part 2 retried once
        assert len(state.part_puts) >= 4
        part_bodies: dict[int, bytes] = {}
        for put_rec in state.part_puts:
            assert put_rec.authorization is None, (
                f"presigned PUT leaked auth header: {put_rec.authorization!r}"
            )
            part_bodies[put_rec.part_number] = put_rec.body

        reassembled = b"".join(part_bodies[n] for n in sorted(part_bodies))
        assert len(reassembled) == init_rec.size_bytes
        assert hashlib.sha256(reassembled).hexdigest() == init_rec.sha256

        # Complete request carries upload_id, r2_upload_id, sorted parts with ETags, sha256
        assert len(state.complete_requests) == 1
        comp_rec = state.complete_requests[0]
        assert comp_rec.key == key
        assert comp_rec.authorization == "Bearer upload-secret"
        assert comp_rec.upload_id == "up-direct-1"
        assert comp_rec.r2_upload_id == "r2-mp-1"
        assert comp_rec.sha256 == init_rec.sha256
        expected_parts = tuple(
            _DirectR2CompletePartRecord(
                part_number=n,
                etag=f'"{hashlib.md5(part_bodies[n]).hexdigest()}"',
            )
            for n in sorted(part_bodies)
        )
        assert comp_rec.parts == expected_parts

        out = capsys.readouterr().out.strip()
        assert re.fullmatch(
            rf"\[forge-artifact\] action=handoff mode=direct-r2 "
            rf"key={re.escape(key)} handoff_ms=\d+ bytes={len(reassembled)} "
            rf"sha256_ok=true",
            out,
        ), f"unexpected direct-r2 telemetry: {out!r}"
    finally:
        srv.shutdown()
        srv.server_close()


def test_python_direct_r2_fallbacks_relay_chunked_and_http_unsupported(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
) -> None:
    running = _start_direct_r2_server(init_mode="relay_chunked", part_size=4096)
    srv, state = running.server, running.state
    try:
        tar_path = tmp_path / "payload.tar"
        payload = b"fallback-payload" * 200
        tar_path.write_bytes(payload)

        for idx, init_mode in enumerate(("relay_chunked", "404", "405", "501")):
            state.init_mode = init_mode
            key = f"soldr/90/{idx}/fb.tar"
            res = MOD.upload_direct_streaming(
                state.base_url,
                "up-tok",
                key,
                tar_path,
                ttl_secs=3600,
                direct_r2_min_bytes=1024,
            )
            assert res.mode is MOD.TransferMode.DIRECT
            assert res.size_bytes == len(payload)
            assert state.relay_uploads[-1] == _RelayUploadRecord(
                key=key, authorization="Bearer up-tok", body=payload
            )
            assert state.part_puts == []
            assert state.complete_requests == []

        # Below DIRECT_R2.min_bytes skips /v1/direct-r2/init completely
        init_count_before = len(state.init_requests)
        res_small = MOD.upload_direct_streaming(
            state.base_url,
            "up-tok",
            "soldr/90/small.tar",
            tar_path,
            ttl_secs=3600,
            direct_r2_min_bytes=len(payload) + 1,
        )
        assert res_small.mode is MOD.TransferMode.DIRECT
        assert len(state.init_requests) == init_count_before

        # End-to-end cmd_handoff with relay_chunked emits mode=direct
        state.init_mode = "relay_chunked"
        ho = make_handoff_args(
            key="soldr/90/relay/ho.tar",
            paths=[str(tar_path)],
            base_dir=str(tmp_path),
            daemon_url=None,
            cache_url=state.base_url,
            token="up-tok",
            ttl_secs=3600,
            force_python=True,
        )
        assert MOD.cmd_handoff(ho, direct_r2_min_bytes=1024) == 0
        out = capsys.readouterr().out.strip()
        assert "action=handoff mode=direct key=soldr/90/relay/ho.tar" in out
    finally:
        srv.shutdown()
        srv.server_close()


@dataclass
class _PlainGetMockState:
    statuses: list[int]
    payload: bytes
    attempts: int = 0


class _PlainGetMockServer(http.server.ThreadingHTTPServer):
    state: _PlainGetMockState


class _PlainGetMockHandler(http.server.BaseHTTPRequestHandler):
    def log_message(self, format: str, *args: object) -> None:
        return

    def do_GET(self) -> None:
        assert isinstance(self.server, _PlainGetMockServer)
        st = self.server.state
        idx = st.attempts
        st.attempts += 1
        status = st.statuses[idx] if idx < len(st.statuses) else 200
        if status == 200:
            self.send_response(200)
            self.send_header("Content-Length", str(len(st.payload)))
            self.end_headers()
            self.wfile.write(st.payload)
            return
        body = f"r2 error {status}".encode()
        self.send_response(status)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


def test_download_plain_retries_transient_500_and_fails_fast_on_403(
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
) -> None:
    payload = b"presigned-r2-download-payload!" * 200
    expected_sha = hashlib.sha256(payload).hexdigest()
    state = _PlainGetMockState(statuses=[500, 500, 200], payload=payload)
    srv = _PlainGetMockServer(("127.0.0.1", 0), _PlainGetMockHandler)
    srv.state = state
    base_url = f"http://127.0.0.1:{srv.server_address[1]}"
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    try:
        dest_ok = tmp_path / "ok.tar"
        res = MOD._download_plain(
            f"{base_url}/r2/artifact.tar?X-Amz-Signature=secret-sig",
            dest_ok,
            max_attempts=5,
            initial_backoff_s=0.01,
        )
        assert state.attempts == 3
        assert res.mode is MOD.TransferMode.REDIRECT_R2
        assert res.size_bytes == len(payload)
        assert res.sha256 == expected_sha
        assert dest_ok.read_bytes() == payload
        err_out = capsys.readouterr().err
        assert "HTTP 500" in err_out
        assert "secret-sig" not in err_out

        # Non-retryable 403 fails fast in 1 attempt without retrying
        state.statuses = [403, 200]
        state.attempts = 0
        dest_403 = tmp_path / "forbidden.tar"
        with pytest.raises(urllib.error.HTTPError) as exc_info:
            MOD._download_plain(
                f"{base_url}/r2/expired.tar?X-Amz-Signature=expired-sig",
                dest_403,
                max_attempts=5,
                initial_backoff_s=0.01,
            )
        assert exc_info.value.code == 403
        assert state.attempts == 1
    finally:
        srv.shutdown()
        srv.server_close()


def _effective_id_token_permission(workflow_data: object, job_data: object) -> object:
    if isinstance(job_data, dict):
        job_perms = job_data.get("permissions")
        if isinstance(job_perms, dict):
            return job_perms.get("id-token")
    if isinstance(workflow_data, dict):
        top_perms = workflow_data.get("permissions")
        if isinstance(top_perms, dict):
            return top_perms.get("id-token")
    return None


def test_ci_workflows_wire_oidc_zstd_ttl_and_purge_prefix() -> None:
    workflows_dir = Path(__file__).resolve().parent.parent / ".github" / "workflows"
    cross_text = (workflows_dir / "_ci-cross-build-linux.yml").read_text(
        encoding="utf-8"
    )
    target_text = (workflows_dir / "_ci-target-run.yml").read_text(encoding="utf-8")
    ci_text = (workflows_dir / "ci.yml").read_text(encoding="utf-8")

    cross = yaml.safe_load(cross_text)
    target = yaml.safe_load(target_text)
    ci = yaml.safe_load(ci_text)

    # 1. _ci-cross-build-linux.yml: job permissions + --oidc --compress auto --ttl-secs 21600
    cross_job = cross["jobs"]["cross-build"]
    assert cross_job["permissions"]["contents"] == "read"
    assert cross_job["permissions"]["id-token"] == "write"
    handoff_step = next(
        s for s in cross_job["steps"] if s.get("id") == "forge_artifact_handoff"
    )
    assert "--oidc" in handoff_step["run"]
    assert "--compress auto" in handoff_step["run"]
    assert "--ttl-secs 21600" in handoff_step["run"]
    assert "FORGE_ARTIFACT_UPLOAD_TOKEN" in handoff_step["env"]

    # 2. _ci-target-run.yml: job permissions + --oidc
    target_job = target["jobs"]["target-run"]
    assert target_job["permissions"]["contents"] == "read"
    assert target_job["permissions"]["id-token"] == "write"
    fetch_step = next(
        s for s in target_job["steps"] if s.get("id") == "forge_artifact_fetch"
    )
    assert "--oidc" in fetch_step["run"]
    assert "FORGE_ARTIFACT_DOWNLOAD_TOKEN" in fetch_step["env"]

    # 3. ci.yml: ci-summary permissions + guarded best-effort purge-prefix step
    summary = ci["jobs"]["ci-summary"]
    assert summary["permissions"]["contents"] == "read"
    assert summary["permissions"]["actions"] == "write"
    assert summary["permissions"]["id-token"] == "write"
    purge_step = next(
        s
        for s in summary["steps"]
        if s.get("name") == "Purge ephemeral run artifacts from Forge artifact cache"
    )
    # Purge only on success so failed runs retain attempt-1 R2 cross-build
    # artifacts for `gh run rerun --failed` (`--prior-attempts`).
    assert "success()" in purge_step["if"]
    assert "always()" not in purge_step["if"]
    assert "vars.FORGE_ARTIFACT_CACHE_URL != ''" in purge_step["if"]
    assert "purge-prefix --help" in purge_step["run"]
    assert "--oidc" in purge_step["run"]
    assert '--prefix "soldr/${GITHUB_RUN_ID}/"' in purge_step["run"]
    assert "--best-effort" in purge_step["run"]


def test_all_reusable_artifact_workflow_callers_grant_id_token_write() -> None:
    workflows_dir = Path(__file__).resolve().parent.parent / ".github" / "workflows"
    reusable_targets = (
        "./.github/workflows/_ci-cross-build-linux.yml",
        "./.github/workflows/_ci-target-run.yml",
    )
    checked_callers = 0
    for wf_path in sorted(workflows_dir.glob("*.yml")):
        data = yaml.safe_load(wf_path.read_text(encoding="utf-8"))
        if not isinstance(data, dict):
            continue
        jobs = data.get("jobs")
        if not isinstance(jobs, dict):
            continue
        for job_name, job in jobs.items():
            if not isinstance(job, dict) or job.get("uses") not in reusable_targets:
                continue
            checked_callers += 1
            assert _effective_id_token_permission(data, job) == "write", (
                f"{wf_path.name}:{job_name} calls {job.get('uses')} without id-token: write"
            )
    assert checked_callers >= 18


def test_acquire_lease_polls_409_direct_r2_until_ready() -> None:
    """HTTP 409 'uploading directly to R2' must poll past wait_secs until ready."""
    calls: list[int] = []
    responses = [
        MOD.HttpResponse(
            status=409,
            body_text=(
                '{"error":"k is uploading directly to R2; retry once ready",'
                '"code":"conflict"}'
            ),
        ),
        MOD.HttpResponse(
            status=409,
            body_text=(
                '{"error":"k is uploading directly to R2; retry once ready",'
                '"code":"conflict"}'
            ),
        ),
        MOD.HttpResponse(
            status=200,
            body_text='{"mode":"r2_direct","url":"https://r2.example/k","sha256":"abc"}',
        ),
    ]

    orig_req = MOD._http_json_request

    def fake_req(
        method: str,
        url: str,
        token: str | None = None,
        payload_json: str | None = None,
        timeout: float = 30.0,
    ) -> object:
        del method, url, token, payload_json, timeout
        idx = len(calls)
        calls.append(idx)
        return responses[min(idx, len(responses) - 1)]

    MOD._http_json_request = fake_req  # type: ignore[assignment]
    try:
        lease = MOD._acquire_lease(
            "https://artifacts.example",
            "soldr/1/bundle.tar",
            "tok",
            wait_secs=0,
            direct_r2_min_wait_secs=5.0,
            poll_interval_secs=0.01,
        )
        assert lease.mode is MOD.TransferMode.LEASE_R2_DIRECT
        assert lease.url == "https://r2.example/k"
        assert len(calls) == 3

        # Unrelated HTTP 409 conflicts fail fast in 1 attempt
        calls.clear()
        responses[:] = [
            MOD.HttpResponse(
                status=409, body_text='{"error":"digest mismatch","code":"conflict"}'
            )
        ]
        with pytest.raises(RuntimeError, match="lease failed HTTP 409"):
            MOD._acquire_lease(
                "https://artifacts.example",
                "soldr/1/bundle.tar",
                "tok",
                wait_secs=0,
                direct_r2_min_wait_secs=5.0,
                poll_interval_secs=0.01,
            )
        assert len(calls) == 1
    finally:
        MOD._http_json_request = orig_req  # type: ignore[assignment]


def test_inflight_direct_r2_upload_wait_outlasts_large_archive_uploads() -> None:
    # soldr#4624: consumers polled an in-flight upload for ~166 s, gave up,
    # and fell back to a GitHub artifact the producer never uploaded.
    assert MOD.DIRECT_R2_READY_MIN_WAIT_SECS >= 1800.0


def test_prior_attempt_keys_walk_back_to_attempt_one() -> None:
    """soldr#4624: rerun --failed consumers must find earlier attempts' uploads."""
    assert MOD.prior_attempt_keys("soldr/47559565632/3/soldr-ci-e2e-x.tar") == [
        "soldr/47559565632/2/soldr-ci-e2e-x.tar",
        "soldr/47559565632/1/soldr-ci-e2e-x.tar",
    ]
    assert MOD.prior_attempt_keys("soldr/47559565632/1/a.tar") == []
    assert MOD.prior_attempt_keys("other/key.tar") == []


def test_fetch_prior_attempts_falls_back_to_earlier_attempt() -> None:
    tried: list[str] = []

    def fake_fetch_one(args: Any, _run_native: object, _probes: object) -> int:
        key = args.key
        tried.append(f"{key}@{args.wait_secs}")
        if key.endswith("/2/a.tar"):
            raise RuntimeError("lease failed HTTP 404: not found")
        return 0 if key.endswith("/1/a.tar") else 1

    args = MOD.parse_cli_args(
        MOD._build_parser(),
        ["fetch", "--key", "soldr/9/3/a.tar", "--out", "o", "--prior-attempts"],
    )
    assert isinstance(args, MOD._FetchArgs)
    assert MOD.cmd_fetch(args, fetch_one=fake_fetch_one) == 0
    assert tried == [
        "soldr/9/3/a.tar@90",
        "soldr/9/2/a.tar@0",
        "soldr/9/1/a.tar@0",
    ]

    # Without the flag only the exact key is tried.
    tried.clear()
    args = args._replace(prior_attempts=False)
    assert MOD.cmd_fetch(args, fetch_one=fake_fetch_one) == 1
    assert tried == ["soldr/9/3/a.tar@90"]

    # All attempts missing: the last error propagates.
    tried.clear()

    def always_missing(_a: Any, _run_native: object, _probes: object) -> int:
        raise RuntimeError("404")

    args = args._replace(prior_attempts=True)
    with pytest.raises(RuntimeError, match="404"):
        MOD.cmd_fetch(args, fetch_one=always_missing)


def test_target_run_fetch_opts_into_prior_attempts() -> None:
    root = Path(__file__).resolve().parent.parent
    wf = (root / ".github" / "workflows" / "_ci-target-run.yml").read_text(
        encoding="utf-8"
    )
    assert "--prior-attempts" in wf


@dataclass
class _ChecksumTestServerState:
    tar_bytes: bytes
    tar_sha: str
    lan_header_sha: str | None = None
    lease_mode: str = "redirect_r2"
    lease_sha: str | None = None
    head_status: int = 200
    head_sha: str | None = None
    signed_query: str = "X-Amz-Signature=SIGSECRET999&X-Amz-Credential=CREDSECRET888"


def _make_sample_tar(tmp_path: Path, content: bytes = b"artifact-bytes" * 400) -> bytes:
    dist = tmp_path / "src_dist"
    dist.mkdir(parents=True, exist_ok=True)
    payload_file = dist / "bin.dat"
    payload_file.write_bytes(content)
    tar_path = tmp_path / "bundle.tar"
    MOD.pack_tar(dist, [payload_file], tar_path)
    return tar_path.read_bytes()


class _ChecksumMockServer(http.server.ThreadingHTTPServer):
    state: _ChecksumTestServerState


class _ChecksumMockHandler(http.server.BaseHTTPRequestHandler):
    def log_message(self, format: str, *args: object) -> None:
        return

    def _state(self) -> _ChecksumTestServerState:
        assert isinstance(self.server, _ChecksumMockServer)
        return self.server.state

    def do_HEAD(self) -> None:
        st = self._state()
        if self.path.startswith("/v1/artifacts/"):
            self.send_response(st.head_status)
            if st.head_status == 200 and st.head_sha is not None:
                self.send_header("X-Artifact-Sha256", st.head_sha)
            self.end_headers()
            return
        self.send_response(404)
        self.end_headers()

    def do_GET(self) -> None:
        st = self._state()
        if self.path.startswith("/v1/local/"):
            self.send_response(200)
            self.send_header("Content-Length", str(len(st.tar_bytes)))
            if st.lan_header_sha is not None:
                self.send_header("X-Artifact-Sha256", st.lan_header_sha)
            self.end_headers()
            self.wfile.write(st.tar_bytes)
            return
        if self.path.startswith("/r2/") or self.path.startswith("/v1/stream/"):
            self.send_response(200)
            self.send_header("Content-Length", str(len(st.tar_bytes)))
            self.end_headers()
            self.wfile.write(st.tar_bytes)
            return
        self.send_response(404)
        self.end_headers()

    def do_POST(self) -> None:
        st = self._state()
        assert isinstance(self.server, http.server.HTTPServer)
        req_key = self.path.removeprefix("/v1/lease/")
        if st.lease_mode == "redirect_r2":
            body_text = json.dumps(
                {
                    "mode": "redirect_r2",
                    "key": req_key,
                    "url": (
                        f"http://127.0.0.1:{self.server.server_port}"
                        f"/r2/{req_key}?{st.signed_query}"
                    ),
                    "size_bytes": len(st.tar_bytes),
                    **({"sha256": st.lease_sha} if st.lease_sha is not None else {}),
                }
            )
        else:
            body_text = json.dumps(
                {
                    "mode": "stream_lease",
                    "key": req_key,
                    "stream_url": (
                        f"/v1/stream/{req_key}?lease=LEASETOK777&{st.signed_query}"
                    ),
                    **({"sha256": st.lease_sha} if st.lease_sha is not None else {}),
                }
            )
        body = body_text.encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


def _start_checksum_server(
    state: _ChecksumTestServerState,
) -> _ChecksumMockServer:
    srv = _ChecksumMockServer(("127.0.0.1", 0), _ChecksumMockHandler)
    srv.state = state
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    return srv


def test_local_lan_missing_checksum_header_never_emits_sha256_ok_true(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    """soldr#5451: missing X-Artifact-Sha256 on LAN fetch must report unavailable_metadata."""
    tar_bytes = _make_sample_tar(tmp_path)
    tar_sha = hashlib.sha256(tar_bytes).hexdigest()
    state = _ChecksumTestServerState(
        tar_bytes=tar_bytes,
        tar_sha=tar_sha,
        lan_header_sha=None,
    )
    srv = _start_checksum_server(state)
    try:
        base_url = f"http://127.0.0.1:{srv.server_address[1]}"
        key = "soldr/5451/1/lan-no-hdr.tar"
        out_dir = tmp_path / "out_lan"
        args = make_fetch_args(
            key=key,
            out=str(out_dir),
            extract=True,
            daemon_url=base_url,
            cache_url=base_url,
            token="fo1.secret_token_lan_123",
            wait_secs=5,
            force_python=True,
        )
        # Trust policy unchanged: download still succeeds and extracts payload.
        assert MOD.cmd_fetch(args) == 0
        assert (out_dir / "bin.dat").read_bytes() == b"artifact-bytes" * 400
        captured = capsys.readouterr()
        assert "sha256_ok=true" not in captured.out
        assert "sha256_status=unavailable_metadata" in captured.out
        assert "metadata_reason=missing_lan_header" in captured.out
        assert "checksum_status=unavailable_metadata" in captured.err
        assert "operation=fetch_local_lan" in captured.err
        assert f"key={key}" in captured.err
        assert "metadata_available=false" in captured.err
        assert "recovery=" in captured.err
        assert "fo1.secret_token_lan_123" not in captured.out + captured.err
    finally:
        srv.shutdown()
        srv.server_close()


def test_redirect_r2_absent_lease_digest_reports_unavailable_and_redacts_signed_url(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    """soldr#5451: absent lease sha256 must not claim sha256_ok=true or leak signed URLs."""
    tar_bytes = _make_sample_tar(tmp_path)
    tar_sha = hashlib.sha256(tar_bytes).hexdigest()
    state = _ChecksumTestServerState(
        tar_bytes=tar_bytes,
        tar_sha=tar_sha,
        lease_mode="redirect_r2",
        lease_sha=None,
    )
    srv = _start_checksum_server(state)
    try:
        base_url = f"http://127.0.0.1:{srv.server_address[1]}"
        key = "soldr/5451/1/r2-no-sha.tar"
        out_dir = tmp_path / "out_r2"
        args = make_fetch_args(
            key=key,
            out=str(out_dir),
            extract=True,
            daemon_url=None,
            cache_url=base_url,
            token="fo1.secret_token_r2_456",
            wait_secs=5,
            force_python=True,
        )
        assert MOD.cmd_fetch(args) == 0
        assert (out_dir / "bin.dat").read_bytes() == b"artifact-bytes" * 400
        captured = capsys.readouterr()
        combined = captured.out + captured.err
        assert "sha256_ok=true" not in captured.out
        assert "sha256_status=unavailable_metadata" in captured.out
        assert "metadata_reason=absent_lease_digest" in captured.out
        assert "operation=fetch_redirect_r2" in captured.err
        assert f"key={key}" in captured.err
        assert "metadata_available=false" in captured.err
        assert "recovery=" in captured.err
        # Never disclose signed URLs, headers, or bearer credentials.
        for secret in (
            "SIGSECRET999",
            "CREDSECRET888",
            "X-Amz-Signature",
            "fo1.secret_token_r2_456",
            "Authorization",
        ):
            assert secret not in combined
    finally:
        srv.shutdown()
        srv.server_close()


def test_stream_lease_head_metadata_verified_missing_header_and_failed_lookup(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
) -> None:
    """soldr#5451: stream fallback HEAD distinguishes verified, missing header, and failed lookup."""
    tar_bytes = _make_sample_tar(tmp_path)
    tar_sha = hashlib.sha256(tar_bytes).hexdigest()
    state = _ChecksumTestServerState(
        tar_bytes=tar_bytes,
        tar_sha=tar_sha,
        lease_mode="stream_lease",
        lease_sha=None,
        head_status=200,
        head_sha=tar_sha,
    )
    srv = _start_checksum_server(state)
    try:
        base_url = f"http://127.0.0.1:{srv.server_address[1]}"
        key = "soldr/5451/1/stream-head.tar"
        token = "fo1.secret_stream_tok_789"

        # Case 1: HEAD returns matching X-Artifact-Sha256 -> VERIFIED (sha256_ok=true)
        out_ok = tmp_path / "out_ok"
        args_ok = make_fetch_args(
            key=key,
            out=str(out_ok),
            extract=True,
            daemon_url=None,
            cache_url=base_url,
            token=token,
            wait_secs=5,
            force_python=True,
        )
        assert MOD.cmd_fetch(args_ok) == 0
        cap_ok = capsys.readouterr()
        assert "sha256_ok=true" in cap_ok.out
        assert "unavailable_metadata" not in cap_ok.out

        # Case 2: HEAD returns 200 without X-Artifact-Sha256 -> UNAVAILABLE_METADATA
        state.head_sha = None
        out_no_hdr = tmp_path / "out_no_hdr"
        args_no_hdr = args_ok._replace(out=str(out_no_hdr))
        assert MOD.cmd_fetch(args_no_hdr) == 0
        cap_no_hdr = capsys.readouterr()
        assert "sha256_ok=true" not in cap_no_hdr.out
        assert "sha256_status=unavailable_metadata" in cap_no_hdr.out
        assert "metadata_reason=head_header_missing" in cap_no_hdr.out
        assert "operation=fetch_stream_spool" in cap_no_hdr.err
        assert f"key={key}" in cap_no_hdr.err

        # Case 3: HEAD fails HTTP 503 -> UNAVAILABLE_METADATA (head_lookup_failed)
        state.head_status = 503
        out_503 = tmp_path / "out_503"
        args_503 = args_ok._replace(out=str(out_503))
        assert MOD.cmd_fetch(args_503) == 0
        cap_503 = capsys.readouterr()
        combined_503 = cap_503.out + cap_503.err
        assert "sha256_ok=true" not in cap_503.out
        assert "sha256_status=unavailable_metadata" in cap_503.out
        assert "metadata_reason=head_lookup_failed" in cap_503.out
        assert "HTTP 503" in cap_503.err
        assert "recovery=" in cap_503.err
        for secret in ("SIGSECRET999", "LEASETOK777", token):
            assert secret not in combined_503

        # Case 4: HEAD raises URLError containing signed URL & bearer token -> redacted!
        def leaky_head_urlopen(
            req: urllib.request.Request, *, timeout: float
        ) -> NoReturn:
            raise urllib.error.URLError(
                "failed https://r2.example.com/obj?X-Amz-Signature=LEAKSIG "
                "Authorization: Bearer fo1.leaked_bearer_999"
            )

        out_err = tmp_path / "out_err"
        args_err = args_ok._replace(out=str(out_err))
        assert (
            MOD.cmd_fetch(
                args_err,
                probes=MOD.NativeProbes(head_open=leaky_head_urlopen),
            )
            == 0
        )
        cap_err = capsys.readouterr()
        combined_err = cap_err.out + cap_err.err
        assert "sha256_ok=true" not in cap_err.out
        assert "metadata_reason=head_lookup_failed" in cap_err.out
        assert "LEAKSIG" not in combined_err
        assert "fo1.leaked_bearer_999" not in combined_err
        assert "X-Amz-Signature" not in combined_err
    finally:
        srv.shutdown()
        srv.server_close()


def test_checksum_mismatch_is_hard_failure_and_not_masked_by_prior_attempts(
    tmp_path: Path,
) -> None:
    """soldr#5451: genuine mismatches stay hard failures and never disclose secrets."""
    tar_bytes = _make_sample_tar(tmp_path)
    tar_sha = hashlib.sha256(tar_bytes).hexdigest()
    bad_sha = "0" * 64
    state = _ChecksumTestServerState(
        tar_bytes=tar_bytes,
        tar_sha=tar_sha,
        lease_mode="redirect_r2",
        lease_sha=bad_sha,
    )
    srv = _start_checksum_server(state)
    try:
        base_url = f"http://127.0.0.1:{srv.server_address[1]}"
        key = "soldr/5451/2/mismatch.tar"
        token = "fo1.secret_mismatch_tok"
        args = make_fetch_args(
            key=key,
            out=str(tmp_path / "out_mismatch"),
            extract=True,
            daemon_url=None,
            cache_url=base_url,
            token=token,
            wait_secs=5,
            force_python=True,
            prior_attempts=True,
        )
        with pytest.raises(MOD.ChecksumMismatchError) as exc_info:
            MOD.cmd_fetch(args)
        msg = str(exc_info.value)
        assert "checksum_status=mismatch" in msg
        assert "operation=fetch_redirect_r2" in msg
        assert f"key={key}" in msg
        assert bad_sha in msg
        assert tar_sha in msg
        assert "recovery=" in msg
        for secret in ("SIGSECRET999", "CREDSECRET888", token):
            assert secret not in msg

        # Also test stream_lease mismatch discovered via fallback HEAD!
        state.lease_mode = "stream_lease"
        state.lease_sha = None
        state.head_status = 200
        state.head_sha = bad_sha
        with pytest.raises(MOD.ChecksumMismatchError) as head_exc:
            MOD.cmd_fetch(args)
        head_msg = str(head_exc.value)
        assert "checksum_status=mismatch" in head_msg
        assert "operation=fetch_stream_spool" in head_msg
        assert "metadata_source=artifact_head" in head_msg
        assert "LEASETOK777" not in head_msg
        assert "SIGSECRET999" not in head_msg
    finally:
        srv.shutdown()
        srv.server_close()


def test_local_lan_mismatch_diagnostic_preserves_fallback_and_redacts_secrets(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    """soldr#5451: LAN mismatch reports structured diagnostics and falls back safely."""
    tar_bytes = _make_sample_tar(tmp_path)
    tar_sha = hashlib.sha256(tar_bytes).hexdigest()
    bad_sha = "f" * 64
    state = _ChecksumTestServerState(
        tar_bytes=tar_bytes,
        tar_sha=tar_sha,
        lan_header_sha=bad_sha,
        lease_mode="redirect_r2",
        lease_sha=tar_sha,
    )
    srv = _start_checksum_server(state)
    try:
        base_url = f"http://127.0.0.1:{srv.server_address[1]}"
        key = "soldr/5451/1/lan-mismatch.tar"
        token = "fo1.secret_lan_mismatch_tok"
        out_dir = tmp_path / "out_lan_fb"
        args = make_fetch_args(
            key=key,
            out=str(out_dir),
            extract=True,
            daemon_url=base_url,
            cache_url=base_url,
            token=token,
            wait_secs=5,
            force_python=True,
        )
        assert MOD.cmd_fetch(args) == 0
        assert (out_dir / "bin.dat").read_bytes() == b"artifact-bytes" * 400
        captured = capsys.readouterr()
        assert "local-lan SHA-256 mismatch" in captured.err
        assert "checksum_status=mismatch" in captured.err
        assert "operation=fetch_local_lan" in captured.err
        assert f"key={key}" in captured.err
        assert bad_sha in captured.err
        assert tar_sha in captured.err
        assert "recovery=" in captured.err
        assert "mode=redirect-r2" in captured.out
        assert "sha256_ok=true" in captured.out
        combined = captured.out + captured.err
        for secret in ("SIGSECRET999", "CREDSECRET888", token):
            assert secret not in combined
    finally:
        srv.shutdown()
        srv.server_close()


def test_native_fetch_missing_sha256_never_emits_sha256_ok_true(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
) -> None:
    """soldr#5451: native fetch telemetry without sha256 reports unavailable_metadata."""
    args = make_fetch_args(
        key="soldr/5451/1/native-no-sha.tar",
        out=str(tmp_path / "artifact"),
        extract=True,
        cache_url="https://artifacts.forge-ci.com",
        token="fo1.native_secret_tok",
        wait_secs=90,
        force_python=False,
    )

    def fake_unverified(run_cmd: list[str]) -> object:
        payload = json.dumps(
            {
                "key": args.key,
                "mode": "local_lan",
                "size_bytes": 4096,
                "output_path": str(tmp_path / "artifact"),
            }
        )
        print(payload)
        return MOD.NativeRunResult(returncode=0, stdout=payload, elapsed_ms=11)

    assert (
        MOD._run_native_fetch(
            "/usr/local/bin/forge-artifact", args, run_native=fake_unverified
        )
        == 0
    )
    captured = capsys.readouterr()
    assert "sha256_ok=true" not in captured.out
    assert "sha256_status=unavailable_metadata" in captured.out
    assert "checksum_status=unavailable_metadata" in captured.err
    assert "fo1.native_secret_tok" not in captured.out + captured.err


def test_stream_download_resets_file_and_sha256_on_http_200_retry(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """RED -> GREEN (#5565): HTTP 200 retry after partial read must truncate and reset SHA-256."""
    full_payload = b"HEADER-BYTES-" + (b"0123456789abcdef" * 2048) + b"-END"
    partial_prefix = full_payload[:8192]
    dest_file = tmp_path / "downloaded.tar"

    class _DroppingResponse:
        status = 200

        def __init__(self) -> None:
            self._sent = False

        def read(self, _size: int = -1) -> bytes:
            if not self._sent:
                self._sent = True
                return partial_prefix
            raise ConnectionResetError("mid-stream disconnect")

        def close(self) -> None:
            pass

    class _Full200Response:
        status = 200

        def __init__(self) -> None:
            self._buf = io.BytesIO(full_payload)

        def read(self, size: int = -1) -> bytes:
            return self._buf.read(size)

        def close(self) -> None:
            self._buf.close()

    seen_offsets: list[int] = []
    responses = iter([_DroppingResponse(), _Full200Response()])

    def fake_open_stream_once(
        _opener: object, _url: str, _token: str | None, offset: int
    ) -> object:
        seen_offsets.append(offset)
        return MOD.StreamAttempt(redirect_url=None, response=next(responses))

    result = MOD._stream_download(
        "https://artifacts.forge-ci.com/v1/stream/test.tar",
        dest_file,
        token="fo1.test",
        max_retries=2,
        open_once=fake_open_stream_once,
        wait=lambda _s: None,
    )
    assert seen_offsets == [0, len(partial_prefix)]
    assert dest_file.read_bytes() == full_payload
    assert result.size_bytes == len(full_payload)
    assert result.sha256 == hashlib.sha256(full_payload).hexdigest()


def test_fallback_and_purge_stderr_logs_redact_secrets(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
) -> None:
    """RED -> GREEN (#5565): OIDC, daemon handoff, and purge-prefix errors must be redacted."""
    secret_tok = "fo1.super_secret_token_value_5565"
    bearer_tok = "eyJhbGciOiJIUzI1NiJ9.secretpayload5565"
    signed_url = "https://r2.example.test/bucket/obj?X-Amz-Signature=SIGSECRET5565"
    leaky_msg = f"failed for {signed_url} Bearer {bearer_tok} {secret_tok}"

    # 1. _resolve_auth_token OIDC fallback
    # OIDC env present so the exchange is attempted; the exchange is injected and fails.
    monkeypatch.setenv("ACTIONS_ID_TOKEN_REQUEST_URL", "https://token.invalid/oidc")
    monkeypatch.setenv("ACTIONS_ID_TOKEN_REQUEST_TOKEN", "oidc-request-token")
    auth_args = make_fetch_args(
        token="fo1.static_fallback_tok",
        oidc=True,
        cache_url="https://artifacts.forge-ci.com",
    )
    assert (
        MOD._resolve_auth_token(
            auth_args,
            exchange=lambda _url: (_ for _ in ()).throw(RuntimeError(leaky_msg)),
        )
        == "fo1.static_fallback_tok"
    )

    # 2. _try_daemon_handoff fallback
    tar_path = tmp_path / "sample.tar"
    tar_path.write_bytes(b"payload")
    digest = MOD.sha256_file(tar_path)
    assert (
        MOD._try_daemon_handoff(
            "http://127.0.0.1:7891",
            "soldr/test.tar",
            tar_path,
            60,
            digest,
            put=lambda *_a, **_kw: (_ for _ in ()).throw(RuntimeError(leaky_msg)),
        )
        is None
    )

    # 3. cmd_purge_prefix --best-effort fallback
    monkeypatch.delenv("ACTIONS_ID_TOKEN_REQUEST_URL", raising=False)
    monkeypatch.delenv("ACTIONS_ID_TOKEN_REQUEST_TOKEN", raising=False)
    purge_args = make_purge_args(
        cache_url="https://artifacts.forge-ci.com",
        prefix="soldr/5565/",
        token="fo1.purge_tok",
        best_effort=True,
    )
    assert (
        MOD.cmd_purge_prefix(
            purge_args,
            purge=lambda *_a, **_kw: (_ for _ in ()).throw(RuntimeError(leaky_msg)),
        )
        == 0
    )

    err = capsys.readouterr().err
    for secret in (secret_tok, bearer_tok, "SIGSECRET5565"):
        assert secret not in err
    assert "[redacted-url:https://r2.example.test]" in err
    assert "<token-redacted>" in err
