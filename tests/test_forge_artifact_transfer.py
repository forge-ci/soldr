"""Unit & adversarial HTTP tests for .github/scripts/forge_artifact_transfer.py (gh-runner#568)."""

from __future__ import annotations

import argparse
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
from dataclasses import dataclass
from pathlib import Path

import pytest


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
        ho_direct = argparse.Namespace(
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
        ho_daemon = argparse.Namespace(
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
        fe1 = argparse.Namespace(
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
        fe2 = argparse.Namespace(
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
    monkeypatch.setattr(
        MOD, "_native_subcommand_supports_flag", lambda _n, _s, _f: False
    )

    args = argparse.Namespace(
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
    cmd = MOD._build_native_handoff_cmd("/usr/local/bin/forge-artifact", args)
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

    monkeypatch.setattr(MOD, "_run_native_cmd", fake_run_daemon)
    assert MOD._run_native_handoff("/usr/local/bin/forge-artifact", args) == 0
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

    monkeypatch.setattr(MOD, "_run_native_cmd", fake_run_direct)
    assert MOD._run_native_handoff("/usr/local/bin/forge-artifact", args) == 0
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
    args = argparse.Namespace(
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

    monkeypatch.setattr(MOD, "_run_native_cmd", fake_stream)
    assert MOD._run_native_fetch("/usr/local/bin/forge-artifact", args) == 0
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

    monkeypatch.setattr(MOD, "_run_native_cmd", fake_r2)
    assert MOD._run_native_fetch("/usr/local/bin/forge-artifact", args) == 0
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

    monkeypatch.setattr(MOD, "_run_native_cmd", fake_lan)
    assert MOD._run_native_fetch("/usr/local/bin/forge-artifact", args) == 0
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

    ho_args = argparse.Namespace(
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
        "/usr/local/bin/forge-artifact", ho_args, supports_priority=False
    )
    assert "--priority" not in cmd_v03

    # v0.4.0+ binary: --priority supported -> forwarded
    cmd_v04 = MOD._build_native_handoff_cmd(
        "/usr/local/bin/forge-artifact", ho_args, supports_priority=True
    )
    assert cmd_v04[-2:] == ["--priority", "high"]

    # Fetch --daemon-url forwarding follows the same v0.3 vs v0.4 probe
    fe_args = argparse.Namespace(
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
        monkeypatch.setenv("FORGE_ARTIFACT_UPLOADER_URL", base_url)

        # Case 1: 200 OK local-lan hit via env var; never touches /v1/lease/
        out_hit = tmp_path / "out_hit"
        fe_hit = argparse.Namespace(
            key=key,
            out=str(out_hit),
            extract=True,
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
        fe_miss = argparse.Namespace(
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
        fe_bad = argparse.Namespace(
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
