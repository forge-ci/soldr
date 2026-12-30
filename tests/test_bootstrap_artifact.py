"""Exercise the #5897 bootstrap handoff, from durable receipt to verified driver."""

from __future__ import annotations

import hashlib
import http.server
import json
import shutil
import threading
from dataclasses import replace
from pathlib import Path

import pytest
import yaml
from conftest import load_script_module

ROOT = Path(__file__).resolve().parents[1]
SCRIPTS = ROOT / ".github/scripts"
artifact = load_script_module(SCRIPTS / "bootstrap_artifact.py")

BUILD = artifact.Build("forge-ci/soldr", 1234, 2, "a" * 40)


@pytest.fixture
def archive(tmp_path: Path) -> Path:
    if not shutil.which("zstd"):
        pytest.skip("zstd required for Linux bootstrap archive")
    source = tmp_path / "src"
    source.mkdir()
    (source / "soldr").write_bytes(b"driver")
    (source / "source-sha").write_text(BUILD.sha)
    path = tmp_path / artifact.ARCHIVE
    artifact.ci_artifact_archive.pack(stage_dir=source, output=path)
    return path


def test_fallback_and_provenance(
    archive: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setenv("FORGE_ARTIFACT_CACHE_URL", "https://invalid.example")
    monkeypatch.delenv("FORGE_ARTIFACT_DAEMON_URL", raising=False)
    monkeypatch.delenv("FORGE_ARTIFACT_UPLOADER_URL", raising=False)
    trusted = artifact.trusted_producer
    assert trusted(BUILD, "self-hosted", "pull_request", BUILD.repo, "write")
    assert not trusted(BUILD, "self-hosted", "pull_request", "fork/soldr", "write")
    assert not trusted(BUILD, "self-hosted", "pull_request", BUILD.repo, "read")
    assert not trusted(BUILD, "github-hosted", "merge_group", "", "")
    receipt = artifact.publish(BUILD, archive, trusted=True)
    monkeypatch.setenv("FORGE_ARTIFACT_DAEMON_URL", "http://localhost:1")
    assert artifact.publish(BUILD, archive, trusted=False) == receipt
    assert receipt.route is artifact.Route.GITHUB
    parse = artifact.Receipt.parse
    assert parse(receipt.encode(), replace(BUILD, attempt=3)) == receipt
    for wrong in (
        replace(BUILD, run=1),
        replace(BUILD, sha="b" * 40),
        replace(BUILD, repo="fork/soldr"),
        replace(BUILD, attempt=1),
    ):
        with pytest.raises(ValueError):
            parse(receipt.encode(), wrong)
    artifact.consume(receipt, archive.parent)
    assert (archive.parent / "soldr").read_bytes() == b"driver"


@pytest.mark.parametrize("corruption", ["short", "digest", "checkout"])
def test_bad_archive_never_installs(archive: Path, corruption: str) -> None:
    receipt = artifact.publish(BUILD, archive, trusted=False)
    if corruption == "checkout":
        receipt = replace(receipt, build=replace(BUILD, sha="b" * 40))
    else:
        data = archive.read_bytes()
        archive.write_bytes(data[:-1] if corruption == "short" else bytes(len(data)))
    with pytest.raises(ValueError):
        artifact.consume(receipt, archive.parent)
    assert not (archive.parent / "soldr").exists()


@pytest.mark.parametrize("route", ["local", "lan", "hosted", "bad_ack", "failed"])
def test_queue_and_fetch(
    archive: Path, route: str, monkeypatch: pytest.MonkeyPatch
) -> None:
    data = archive.read_bytes()
    digest = hashlib.sha256(data).hexdigest()
    calls: list[str] = []

    class Handler(http.server.BaseHTTPRequestHandler):
        def respond(self, status: int, body: bytes) -> None:
            calls.append(self.path)
            self.send_response(status)
            self.send_header("Content-Length", str(len(body)))
            self.send_header("X-Artifact-Sha256", digest)
            self.end_headers()
            self.wfile.write(body)

        def do_PUT(self) -> None:
            assert self.headers.get("Authorization") is None
            assert self.rfile.read(int(self.headers["Content-Length"])) == data
            self.respond(
                202,
                json.dumps(
                    {
                        "job_id": "queued",
                        "registered": False,
                        "key": BUILD.key,
                        "size_bytes": len(data),
                        "sha256": "0" * 64 if route == "bad_ack" else digest,
                    }
                ).encode(),
            )

        def do_POST(self) -> None:
            assert self.headers.get("Authorization") == "Bearer test-token"
            if route == "failed":
                self.respond(410, b"upload failed")
            elif self.path not in calls:
                self.respond(404, b"not registered")
            else:
                self.respond(
                    200,
                    json.dumps(
                        {
                            "mode": "stream_lease",
                            "stream_url": "/v1/stream/" + BUILD.key,
                            "sha256": digest,
                        }
                    ).encode(),
                )

        def do_GET(self) -> None:
            self.respond(200, data)

    with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        thread = threading.Thread(
            target=server.serve_forever, args=(0.01,), daemon=True
        )
        thread.start()
        try:
            base = f"http://127.0.0.1:{server.server_port}"
            monkeypatch.setenv("FORGE_ARTIFACT_CACHE_URL", base)
            monkeypatch.setenv("FORGE_ARTIFACT_UPLOADER_URL", base)
            monkeypatch.delenv("FORGE_ARTIFACT_DAEMON_URL", raising=False)
            monkeypatch.setattr(
                artifact.forge, "_resolve_auth_token", lambda _: "test-token"
            )
            check_transfer(archive, route, monkeypatch, base, calls)
        finally:
            server.shutdown()
            thread.join()


def test_bootstrap_no_post_save_and_receipts() -> None:
    jobs = yaml.safe_load((ROOT / ".github/workflows/ci.yml").read_text())["jobs"]
    producer = jobs["e2e-cross-bootstrap-soldr"]
    steps = producer["steps"]
    cache = next(s for s in steps if s.get("id") == "bootstrap_cache")
    assert cache["uses"].startswith("actions/cache/restore@")
    upload = next(
        s for s in steps if s.get("name") == "Upload bootstrap soldr artifact"
    )
    assert "github:" in upload["if"]
    consumers = [
        j["with"]
        for j in jobs.values()
        if "bootstrap_artifact_name" in j.get("with", {})
    ]
    assert consumers and all(
        "outputs.bootstrap_receipt" in c["bootstrap_receipt"] for c in consumers
    )


def check_transfer(
    archive: Path,
    route: str,
    monkeypatch: pytest.MonkeyPatch,
    base: str,
    calls: list[str],
) -> None:
    if route == "bad_ack":
        with pytest.raises(RuntimeError):
            artifact.publish(BUILD, archive, trusted=True)
        return
    receipt = artifact.publish(BUILD, archive, trusted=True)
    assert calls == ["/v1/handoff/" + BUILD.key]
    assert receipt.route is artifact.Route.FORGE
    if route != "local":
        monkeypatch.delenv("FORGE_ARTIFACT_UPLOADER_URL")
    if route == "lan":
        monkeypatch.setenv("FORGE_ARTIFACT_DAEMON_URL", base)
    dest = archive.parent / "out"
    if route == "failed":
        with pytest.raises(RuntimeError):
            artifact.consume(receipt, dest)
        assert not (dest / "soldr").exists()
        return
    artifact.consume(receipt, dest)
    assert (dest / "soldr").read_bytes() == b"driver"
    if route == "hosted":
        assert calls.count("/v1/lease/" + BUILD.key) == 2
        assert calls[-1] == "/v1/stream/" + BUILD.key
    else:
        assert calls[1:] == ["/v1/local/" + BUILD.key]
