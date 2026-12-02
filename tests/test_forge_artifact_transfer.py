"""Unit & adversarial HTTP tests for .github/scripts/forge_artifact_transfer.py (gh-runner#568)."""
from __future__ import annotations

import hashlib
import http.server
import importlib.util
import json
import stat
import sys
import tarfile
import threading
import time
from pathlib import Path

import pytest

SCRIPT_PATH = Path(__file__).resolve().parent.parent / ".github" / "scripts" / "forge_artifact_transfer.py"
SPEC = importlib.util.spec_from_file_location("forge_artifact_transfer", SCRIPT_PATH)
assert SPEC and SPEC.loader
MOD = importlib.util.module_from_spec(SPEC)
sys.modules["forge_artifact_transfer"] = MOD
SPEC.loader.exec_module(MOD)


def test_pack_and_safe_extract_preserves_exec_bit_and_blocks_traversal(tmp_path: Path) -> None:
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
    assert (extracted / "macos-arm64-tests.tar.zst").read_bytes() == archive_path.read_bytes()
    if bin_path.stat().st_mode & stat.S_IXUSR:
        assert (extracted / "package" / "soldr").stat().st_mode & stat.S_IXUSR

    # Adversarial tar with path traversal MUST be rejected!
    evil_tar = tmp_path / "evil.tar"
    with tarfile.open(evil_tar, "w") as tf:
        info = tarfile.TarInfo(name="../../escape.txt")
        data = b"pwned"
        info.size = len(data)
        import io
        tf.addfile(info, io.BytesIO(data))
    with pytest.raises(ValueError, match="traversal"):
        MOD.safe_extract_tar(evil_tar, tmp_path / "safe_dst")


def test_direct_upload_and_stalled_stream_and_r2_redirect_fetch(tmp_path: Path) -> None:
    stored: dict[str, bytes] = {}
    digests: dict[str, str] = {}
    serve_stream_first = {"active": True}

    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, format: str, *args: object) -> None:
            return

        def do_PUT(self) -> None:
            key = self.path.removeprefix("/v1/upload/")
            length = int(self.headers.get("Content-Length", "0"))
            body = self.rfile.read(length)
            sha = hashlib.sha256(body).hexdigest()
            assert self.headers.get("X-Artifact-Sha256") == sha
            stored[key] = body
            digests[key] = sha
            resp = json.dumps({"key": key, "size_bytes": len(body), "sha256": sha, "state": "ready"}).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(resp)))
            self.end_headers()
            self.wfile.write(resp)

        def do_POST(self) -> None:
            key = self.path.removeprefix("/v1/lease/")
            if serve_stream_first["active"]:
                serve_stream_first["active"] = False
                resp = json.dumps({
                    "mode": "stream_lease",
                    "key": key,
                    "lease_id": "lease-1",
                    "stream_url": f"/v1/stream/{key}?lease=lease-1",
                    "sha256": digests[key],
                }).encode()
            else:
                resp = json.dumps({
                    "mode": "redirect_r2",
                    "key": key,
                    "url": f"http://127.0.0.1:{self.server.server_port}/r2/{key}",
                    "size_bytes": len(stored[key]),
                    "sha256": digests[key],
                }).encode()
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

        class Args:
            pass

        ho = Args()
        ho.key = key
        ho.paths = [str(dist / "bin.dat")]
        ho.base_dir = str(dist)
        ho.daemon_url = None
        ho.cache_url = base_url
        ho.token = "up-tok"
        ho.ttl_secs = 3600
        ho.force_python = True
        assert MOD.cmd_handoff(ho) == 0

        # Fetch 1: stalled live stream lease
        out1 = tmp_path / "out1"
        fe1 = Args()
        fe1.key = key
        fe1.out = str(out1)
        fe1.extract = True
        fe1.cache_url = base_url
        fe1.token = "dl-tok"
        fe1.wait_secs = 5
        fe1.force_python = True
        assert MOD.cmd_fetch(fe1) == 0
        assert (out1 / "bin.dat").read_bytes() == (dist / "bin.dat").read_bytes()

        # Fetch 2: direct R2 redirect
        out2 = tmp_path / "out2"
        fe2 = Args()
        fe2.key = key
        fe2.out = str(out2)
        fe2.extract = True
        fe2.cache_url = base_url
        fe2.token = "dl-tok"
        fe2.wait_secs = 5
        fe2.force_python = True
        assert MOD.cmd_fetch(fe2) == 0
        assert (out2 / "bin.dat").read_bytes() == (dist / "bin.dat").read_bytes()
    finally:
        srv.shutdown()
