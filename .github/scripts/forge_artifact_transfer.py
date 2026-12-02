#!/usr/bin/env python3
"""Cross-platform Forge CI streaming artifact transfer helper for soldr spike (gh-runner#568).

Zero third-party dependencies (Python 3 stdlib only) so it runs identically on:
- Self-hosted Linux x86_64 Dell runners (hands off to local `forge-artifact daemon`
  in <1s, or falls back to direct streaming upload to `artifacts.forge-ci.com`)
- GitHub-hosted macOS, Windows, and ARM64 target runners (acquires a lease on
  `artifacts.forge-ci.com`, either direct-downloading from presigned Cloudflare R2 URL
  or joining the live cut-through stalled HTTP stream, verifying SHA-256, and extracting).
"""

from __future__ import annotations

import argparse
import hashlib
import http.client
import json
import os
import shutil
import ssl
import subprocess
import sys
import tarfile
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path
from typing import Any

CHUNK_SIZE = 64 * 1024


def sha256_file(path: Path) -> tuple[int, str]:
    h = hashlib.sha256()
    total = 0
    with path.open("rb") as f:
        while True:
            chunk = f.read(CHUNK_SIZE)
            if not chunk:
                break
            h.update(chunk)
            total += len(chunk)
    return total, h.hexdigest()


def pack_tar(base_dir: Path | None, paths: list[Path], out_tar: Path) -> None:
    with tarfile.open(out_tar, "w") as tf:
        for p in paths:
            abs_p = p if p.is_absolute() else ((base_dir / p) if base_dir else p)
            if not abs_p.exists():
                raise FileNotFoundError(f"artifact path does not exist: {abs_p}")
            if base_dir is not None:
                try:
                    arcname = abs_p.relative_to(base_dir).as_posix()
                except ValueError:
                    arcname = abs_p.name
            else:
                arcname = abs_p.name
            tf.add(abs_p, arcname=arcname, recursive=True)


def safe_extract_tar(tar_path: Path, dest_dir: Path) -> None:
    dest_dir.mkdir(parents=True, exist_ok=True)
    dest_resolved = dest_dir.resolve()
    with tarfile.open(tar_path, "r") as tf:
        for member in tf.getmembers():
            target = (dest_dir / member.name).resolve()
            if not str(target).startswith(str(dest_resolved) + os.sep) and target != dest_resolved:
                raise ValueError(f"refusing path traversal tar entry: {member.name}")
        if sys.version_info >= (3, 12):
            tf.extractall(dest_dir, filter="tar")
        else:
            tf.extractall(dest_dir)


def _open_http_conn(parsed: urllib.parse.ParseResult, timeout: float) -> http.client.HTTPConnection:
    host = parsed.hostname or "127.0.0.1"
    if parsed.scheme == "https":
        port = parsed.port or 443
        return http.client.HTTPSConnection(
            host, port, timeout=timeout, context=ssl.create_default_context()
        )
    port = parsed.port or 80
    return http.client.HTTPConnection(host, port, timeout=timeout)


def _json_request(
    method: str,
    url: str,
    token: str | None = None,
    payload: dict[str, Any] | None = None,
    timeout: float = 30.0,
) -> tuple[int, dict[str, Any] | str]:
    data = json.dumps(payload).encode("utf-8") if payload is not None else None
    headers = {"Accept": "application/json"}
    if data is not None:
        headers["Content-Type"] = "application/json"
    if token:
        headers["Authorization"] = f"Bearer {token}"
    req = urllib.request.Request(url, data=data, method=method, headers=headers)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            raw = resp.read().decode("utf-8", "replace")
            return resp.status, _try_parse_json(raw)
    except urllib.error.HTTPError as e:
        raw = e.read().decode("utf-8", "replace")
        return e.code, _try_parse_json(raw)


def _try_parse_json(raw: str) -> dict[str, Any] | str:
    if not raw:
        return {}
    try:
        return json.loads(raw)
    except json.JSONDecodeError:
        return raw


def upload_direct_streaming(
    cache_url: str,
    token: str | None,
    key: str,
    tar_path: Path,
    ttl_secs: int | None,
) -> dict[str, Any]:
    size, digest = sha256_file(tar_path)
    base = cache_url.rstrip("/")
    parsed = urllib.parse.urlparse(f"{base}/v1/upload/{key.lstrip('/')}")
    conn = _open_http_conn(parsed, timeout=600.0)
    path = parsed.path + (f"?{parsed.query}" if parsed.query else "")
    headers = {
        "Content-Type": "application/octet-stream",
        "Content-Length": str(size),
        "X-Artifact-Sha256": digest,
        "X-Artifact-Size": str(size),
    }
    if token:
        headers["Authorization"] = f"Bearer {token}"
    if ttl_secs is not None:
        headers["X-Artifact-Ttl-Secs"] = str(ttl_secs)

    try:
        conn.putrequest("PUT", path)
        for k, v in headers.items():
            conn.putheader(k, v)
        conn.endheaders()
        with tar_path.open("rb") as f:
            while True:
                chunk = f.read(CHUNK_SIZE)
                if not chunk:
                    break
                conn.send(chunk)
        resp = conn.getresponse()
        body = resp.read().decode("utf-8", "replace")
        if not (200 <= resp.status < 300):
            raise RuntimeError(f"direct upload HTTP {resp.status}: {body}")
        return json.loads(body)
    finally:
        conn.close()


def _run_native_handoff(native: str, args: argparse.Namespace) -> int:
    cmd = [native, "handoff", "--key", args.key, "--cache-url", args.cache_url]
    if args.base_dir:
        cmd += ["--base-dir", str(args.base_dir)]
    for p in args.paths:
        cmd += ["--path", str(p)]
    if args.daemon_url:
        cmd += ["--daemon-url", args.daemon_url]
    if args.token:
        cmd += ["--token", args.token]
    if args.ttl_secs is not None:
        cmd += ["--ttl-secs", str(args.ttl_secs)]
    return subprocess.run(cmd, check=False).returncode


def _try_daemon_handoff(
    daemon_url: str, key: str, tmp_tar: Path, ttl_secs: int | None
) -> dict[str, Any] | str | None:
    handoff_url = f"{daemon_url.rstrip('/')}/handoff"
    try:
        status, body = _json_request(
            "POST",
            handoff_url,
            payload={
                "key": key,
                "src_path": str(tmp_tar),
                "ttl_secs": ttl_secs,
                "content_type": "application/octet-stream",
                "move_source": True,
            },
            timeout=20.0,
        )
        if 200 <= status < 300:
            return body
        print(f"forge-artifact: daemon returned HTTP {status}: {body}", file=sys.stderr)
    except Exception as exc:
        print(
            f"forge-artifact: daemon unreachable ({exc}); falling back to direct upload",
            file=sys.stderr,
        )
    return None


def cmd_handoff(args: argparse.Namespace) -> int:
    native = shutil.which("forge-artifact")
    if native and not args.force_python:
        return _run_native_handoff(native, args)

    with tempfile.NamedTemporaryFile(prefix="forge-artifact-", suffix=".tar", delete=False) as tf:
        tmp_tar = Path(tf.name)
    try:
        pack_tar(
            Path(args.base_dir) if args.base_dir else None,
            [Path(p) for p in args.paths],
            tmp_tar,
        )
        if args.daemon_url:
            body = _try_daemon_handoff(args.daemon_url, args.key, tmp_tar, args.ttl_secs)
            if body is not None:
                print(json.dumps({"via": "daemon", "result": body}))
                return 0
        res = upload_direct_streaming(args.cache_url, args.token, args.key, tmp_tar, args.ttl_secs)
        print(json.dumps({"via": "direct_upload", "result": res}))
        return 0
    finally:
        tmp_tar.unlink(missing_ok=True)


class _NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):  # type: ignore[override]
        return None


def _open_stream_once(
    opener: urllib.request.OpenerDirector,
    url: str,
    token: str | None,
    offset: int,
) -> tuple[str | None, Any]:
    headers: dict[str, str] = {}
    if token:
        headers["Authorization"] = f"Bearer {token}"
    if offset > 0:
        headers["Range"] = f"bytes={offset}-"
    req = urllib.request.Request(url, headers=headers)
    try:
        return None, opener.open(req, timeout=300.0)
    except urllib.error.HTTPError as e:
        if e.code in (302, 307) and e.headers.get("Location"):
            return e.headers["Location"], None
        detail = e.read().decode("utf-8", "replace")
        raise RuntimeError(f"stream download HTTP {e.code}: {detail}") from e


def _stream_download(
    url: str,
    dest_file: Path,
    token: str | None,
    max_retries: int = 5,
) -> tuple[int, str]:
    offset = 0
    hasher = hashlib.sha256()
    opener = urllib.request.build_opener(_NoRedirect())
    attempts = 0
    mode = "wb"
    while True:
        try:
            redirect_loc, resp = _open_stream_once(opener, url, token, offset)
            if redirect_loc is not None:
                return _download_plain(redirect_loc, dest_file)
            try:
                with dest_file.open(mode) as f:
                    mode = "ab"
                    while True:
                        chunk = resp.read(CHUNK_SIZE)
                        if not chunk:
                            break
                        f.write(chunk)
                        hasher.update(chunk)
                        offset += len(chunk)
                return offset, hasher.hexdigest()
            finally:
                resp.close()
        except RuntimeError:
            raise
        except Exception:
            if attempts >= max_retries:
                raise
            attempts += 1
            time.sleep(0.25 * attempts)


def _download_plain(url: str, dest_file: Path) -> tuple[int, str]:
    hasher = hashlib.sha256()
    total = 0
    with urllib.request.urlopen(url, timeout=600.0) as resp, dest_file.open("wb") as f:
        while True:
            chunk = resp.read(CHUNK_SIZE)
            if not chunk:
                break
            f.write(chunk)
            hasher.update(chunk)
            total += len(chunk)
    return total, hasher.hexdigest()


def _run_native_fetch(native: str, args: argparse.Namespace) -> int:
    cmd = [
        native,
        "fetch",
        "--key",
        args.key,
        "--out",
        str(args.out),
        "--cache-url",
        args.cache_url,
        "--wait-secs",
        str(args.wait_secs),
    ]
    if args.extract:
        cmd.append("--extract")
    if args.token:
        cmd += ["--token", args.token]
    return subprocess.run(cmd, check=False).returncode


def _acquire_lease(base: str, key: str, token: str | None, wait_secs: int) -> dict[str, Any]:
    lease_url = f"{base}/v1/lease/{key.lstrip('/')}"
    deadline = time.monotonic() + float(wait_secs)
    while True:
        status, body = _json_request("POST", lease_url, token=token, timeout=20.0)
        if status == 404 and time.monotonic() < deadline:
            time.sleep(0.5)
            continue
        if not (200 <= status < 300) or not isinstance(body, dict):
            raise RuntimeError(f"lease failed HTTP {status}: {body}")
        return body


def _head_sha256(base: str, key: str, token: str | None) -> str | None:
    req = urllib.request.Request(
        f"{base}/v1/artifacts/{key.lstrip('/')}",
        method="HEAD",
        headers={"Authorization": f"Bearer {token}"} if token else {},
    )
    try:
        with urllib.request.urlopen(req, timeout=15.0) as resp:
            return resp.headers.get("X-Artifact-Sha256")
    except Exception:
        return None


def cmd_fetch(args: argparse.Namespace) -> int:
    native = shutil.which("forge-artifact")
    if native and not args.force_python:
        return _run_native_fetch(native, args)

    base = args.cache_url.rstrip("/")
    lease = _acquire_lease(base, args.key, args.token, args.wait_secs)
    out_path = Path(args.out)

    with tempfile.NamedTemporaryFile(prefix="forge-artifact-dl-", suffix=".tar", delete=False) as tf:
        tmp_tar = Path(tf.name)
    try:
        mode = lease.get("mode")
        expected_sha = lease.get("sha256")
        if mode == "redirect_r2":
            written, actual_sha = _download_plain(lease["url"], tmp_tar)
        elif mode == "stream_lease":
            surl = lease["stream_url"]
            if not surl.startswith(("http://", "https://")):
                surl = f"{base}{surl}"
            written, actual_sha = _stream_download(surl, tmp_tar, token=args.token)
            if not expected_sha:
                expected_sha = _head_sha256(base, args.key, args.token)
        else:
            raise RuntimeError(f"unknown lease mode: {lease}")

        if expected_sha and expected_sha.lower() != actual_sha.lower():
            raise RuntimeError(f"SHA-256 mismatch: expected {expected_sha}, got {actual_sha}")

        if args.extract:
            safe_extract_tar(tmp_tar, out_path)
        else:
            out_path.parent.mkdir(parents=True, exist_ok=True)
            shutil.move(str(tmp_tar), str(out_path))

        print(json.dumps({"key": args.key, "mode": mode, "size_bytes": written, "sha256": actual_sha}))
        return 0
    finally:
        tmp_tar.unlink(missing_ok=True)


def main() -> int:
    parser = argparse.ArgumentParser(description="Forge CI streaming artifact cache client")
    sub = parser.add_subparsers(dest="cmd", required=True)

    p_ho = sub.add_parser("handoff")
    p_ho.add_argument("--key", required=True)
    p_ho.add_argument("--path", dest="paths", action="append", required=True)
    p_ho.add_argument("--base-dir")
    p_ho.add_argument("--daemon-url", default=os.environ.get("FORGE_ARTIFACT_UPLOADER_URL"))
    p_ho.add_argument(
        "--cache-url",
        default=os.environ.get("FORGE_ARTIFACT_CACHE_URL", "https://artifacts.forge-ci.com"),
    )
    p_ho.add_argument("--token", default=os.environ.get("FORGE_ARTIFACT_UPLOAD_TOKEN"))
    p_ho.add_argument("--ttl-secs", type=int, default=86400)
    p_ho.add_argument("--force-python", action="store_true")

    p_fe = sub.add_parser("fetch")
    p_fe.add_argument("--key", required=True)
    p_fe.add_argument("--out", required=True)
    p_fe.add_argument("--extract", action="store_true")
    p_fe.add_argument(
        "--cache-url",
        default=os.environ.get("FORGE_ARTIFACT_CACHE_URL", "https://artifacts.forge-ci.com"),
    )
    p_fe.add_argument("--token", default=os.environ.get("FORGE_ARTIFACT_DOWNLOAD_TOKEN"))
    p_fe.add_argument("--wait-secs", type=int, default=90)
    p_fe.add_argument("--force-python", action="store_true")

    args = parser.parse_args()
    if args.cmd == "handoff":
        return cmd_handoff(args)
    if args.cmd == "fetch":
        return cmd_fetch(args)
    return 2


if __name__ == "__main__":
    raise SystemExit(main())
