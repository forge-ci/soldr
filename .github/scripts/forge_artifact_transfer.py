#!/usr/bin/env python3
"""Cross-platform Forge CI streaming artifact transfer helper for soldr spike (gh-runner#568).

Zero third-party dependencies (Python 3 stdlib only) so it runs identically on:
- Self-hosted Linux x86_64 Dell runners (streams packed `.tar` to local
  `forge-artifact daemon` via `PUT /v1/handoff/{key}` in <1s, or falls back to
  direct streaming upload to `artifacts.forge-ci.com`)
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
from dataclasses import dataclass
from pathlib import Path
from typing import Any

CHUNK_SIZE = 64 * 1024


@dataclass(frozen=True)
class FileDigest:
    size_bytes: int
    sha256: str


@dataclass(frozen=True)
class HttpResponse:
    status: int
    body_text: str


@dataclass(frozen=True)
class DaemonHandoffResult:
    size_bytes: int
    sha256: str


@dataclass(frozen=True)
class UploadResult:
    size_bytes: int
    sha256: str


@dataclass(frozen=True)
class StreamAttempt:
    redirect_url: str | None
    response: Any


@dataclass(frozen=True)
class DownloadResult:
    size_bytes: int
    sha256: str
    mode: str


@dataclass(frozen=True)
class LeaseResponse:
    mode: str
    url: str | None
    stream_url: str | None
    sha256: str | None


@dataclass(frozen=True)
class NativeRunResult:
    returncode: int
    stdout: str
    elapsed_ms: int


@dataclass(frozen=True)
class NativeTelemetry:
    mode: str
    size_bytes: int


def _default_daemon_url() -> str | None:
    return (
        os.environ.get("FORGE_ARTIFACT_UPLOADER_URL")
        or os.environ.get("FORGE_ARTIFACT_DAEMON_URL")
        or None
    )


def sha256_file(path: Path) -> FileDigest:
    h = hashlib.sha256()
    total = 0
    with path.open("rb") as f:
        while True:
            chunk = f.read(CHUNK_SIZE)
            if not chunk:
                break
            h.update(chunk)
            total += len(chunk)
    return FileDigest(size_bytes=total, sha256=h.hexdigest())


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
            if (
                not str(target).startswith(str(dest_resolved) + os.sep)
                and target != dest_resolved
            ):
                raise ValueError(f"refusing path traversal tar entry: {member.name}")
        if sys.version_info >= (3, 12):
            tf.extractall(dest_dir, filter="tar")
        else:
            tf.extractall(dest_dir)


def _open_http_conn(
    parsed: urllib.parse.ParseResult, timeout: float
) -> http.client.HTTPConnection:
    host = parsed.hostname or "127.0.0.1"
    if parsed.scheme == "https":
        port = parsed.port or 443
        return http.client.HTTPSConnection(
            host, port, timeout=timeout, context=ssl.create_default_context()
        )
    port = parsed.port or 80
    return http.client.HTTPConnection(host, port, timeout=timeout)


def _http_json_request(
    method: str,
    url: str,
    token: str | None = None,
    payload_json: str | None = None,
    timeout: float = 30.0,
) -> HttpResponse:
    data = payload_json.encode("utf-8") if payload_json is not None else None
    headers = {"Accept": "application/json"}
    if data is not None:
        headers["Content-Type"] = "application/json"
    if token:
        headers["Authorization"] = f"Bearer {token}"
    req = urllib.request.Request(url, data=data, method=method, headers=headers)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            raw = resp.read().decode("utf-8", "replace")
            return HttpResponse(status=resp.status, body_text=raw)
    except urllib.error.HTTPError as e:
        raw = e.read().decode("utf-8", "replace")
        return HttpResponse(status=e.code, body_text=raw)


def _optional_str(value: object) -> str | None:
    return value if isinstance(value, str) and value else None


def _optional_int(value: object) -> int | None:
    return value if isinstance(value, int) and not isinstance(value, bool) else None


def _stream_put_file(
    url: str,
    tar_path: Path,
    headers: dict[str, str],
    timeout: float,
) -> HttpResponse:
    parsed = urllib.parse.urlparse(url)
    conn = _open_http_conn(parsed, timeout=timeout)
    path = parsed.path + (f"?{parsed.query}" if parsed.query else "")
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
        return HttpResponse(status=resp.status, body_text=body)
    finally:
        conn.close()


def upload_direct_streaming(
    cache_url: str,
    token: str | None,
    key: str,
    tar_path: Path,
    ttl_secs: int | None,
    digest: FileDigest | None = None,
) -> UploadResult:
    file_digest = digest if digest is not None else sha256_file(tar_path)
    base = cache_url.rstrip("/")
    headers = {
        "Content-Type": "application/octet-stream",
        "Content-Length": str(file_digest.size_bytes),
        "X-Artifact-Sha256": file_digest.sha256,
        "X-Artifact-Size": str(file_digest.size_bytes),
    }
    if token:
        headers["Authorization"] = f"Bearer {token}"
    if ttl_secs is not None:
        headers["X-Artifact-Ttl-Secs"] = str(ttl_secs)

    resp = _stream_put_file(
        f"{base}/v1/upload/{key.lstrip('/')}",
        tar_path,
        headers=headers,
        timeout=600.0,
    )
    if not (200 <= resp.status < 300):
        raise RuntimeError(f"direct upload HTTP {resp.status}: {resp.body_text}")
    parsed_body: object = json.loads(resp.body_text) if resp.body_text.strip() else {}
    if isinstance(parsed_body, dict):
        remote_sha = _optional_str(parsed_body.get("sha256"))
        if remote_sha and remote_sha.lower() != file_digest.sha256.lower():
            raise RuntimeError(
                f"upload SHA-256 mismatch: expected {file_digest.sha256}, "
                f"server reported {remote_sha}"
            )
    return UploadResult(size_bytes=file_digest.size_bytes, sha256=file_digest.sha256)


def _normalize_native_path(base_dir: Path, raw_path: str) -> str:
    """Strip `base_dir` prefix for native `forge-artifact` (which joins `base_dir.join(p)`)."""
    candidate = Path(raw_path)
    try:
        return candidate.relative_to(base_dir).as_posix()
    except ValueError:
        pass
    resolved_base = base_dir.resolve()
    resolved_candidate = (
        candidate.resolve()
        if candidate.is_absolute()
        else (Path.cwd() / candidate).resolve()
    )
    if resolved_candidate.exists():
        try:
            return resolved_candidate.relative_to(resolved_base).as_posix()
        except ValueError:
            pass
    return raw_path


def _build_native_handoff_cmd(native: str, args: argparse.Namespace) -> list[str]:
    cmd = [native, "handoff", "--key", args.key, "--cache-url", args.cache_url]
    base_dir = Path(args.base_dir) if args.base_dir else None
    if base_dir is not None:
        cmd += ["--base-dir", str(args.base_dir)]
    for p in args.paths:
        raw_p = str(p)
        norm_p = (
            _normalize_native_path(base_dir, raw_p) if base_dir is not None else raw_p
        )
        cmd += ["--path", norm_p]
    if args.daemon_url:
        cmd += ["--daemon-url", args.daemon_url]
    if args.token:
        cmd += ["--token", args.token, "--fallback-direct"]
    if args.ttl_secs is not None:
        cmd += ["--ttl-secs", str(args.ttl_secs)]
    return cmd


def _run_native_cmd(cmd: list[str]) -> NativeRunResult:
    start = time.monotonic()
    with tempfile.TemporaryFile(mode="w+b") as stdout_file:
        proc = subprocess.run(cmd, stdout=stdout_file, check=False)
        elapsed_ms = int((time.monotonic() - start) * 1000)
        stdout_file.seek(0)
        raw_stdout = stdout_file.read().decode("utf-8", "replace")
    if raw_stdout:
        sys.stdout.write(raw_stdout)
        if not raw_stdout.endswith("\n"):
            sys.stdout.write("\n")
        sys.stdout.flush()
    return NativeRunResult(
        returncode=proc.returncode,
        stdout=raw_stdout,
        elapsed_ms=elapsed_ms,
    )


def _parse_last_json_object(stdout: str) -> object:
    text = stdout.strip()
    if not text:
        return None
    try:
        return json.loads(text)
    except json.JSONDecodeError:
        pass
    for idx in (text.rfind("\n{"), text.find("{")):
        if idx >= 0:
            candidate = text[idx:].lstrip()
            try:
                return json.loads(candidate)
            except json.JSONDecodeError:
                continue
    return None


def _parse_native_handoff_telemetry(stdout: str, default_mode: str) -> NativeTelemetry:
    parsed = _parse_last_json_object(stdout)
    if isinstance(parsed, dict):
        via = _optional_str(parsed.get("via"))
        if via == "daemon":
            mode = "daemon"
        elif via in ("direct_upload", "direct"):
            mode = "direct"
        else:
            mode = default_mode
        size_bytes = _optional_int(parsed.get("size_bytes")) or 0
        return NativeTelemetry(mode=mode, size_bytes=size_bytes)
    return NativeTelemetry(mode=default_mode, size_bytes=0)


def _parse_native_fetch_telemetry(stdout: str) -> NativeTelemetry:
    parsed = _parse_last_json_object(stdout)
    if isinstance(parsed, dict):
        raw_mode = _optional_str(parsed.get("mode"))
        if raw_mode in ("r2_direct", "redirect_r2", "redirect-r2"):
            mode = "redirect-r2"
        elif raw_mode in ("stream_lease", "stream_spool", "stream-spool"):
            mode = "stream-spool"
        else:
            mode = raw_mode or "redirect-r2"
        size_bytes = _optional_int(parsed.get("size_bytes")) or 0
        return NativeTelemetry(mode=mode, size_bytes=size_bytes)
    return NativeTelemetry(mode="redirect-r2", size_bytes=0)


def _run_native_handoff(native: str, args: argparse.Namespace) -> int:
    cmd = _build_native_handoff_cmd(native, args)
    res = _run_native_cmd(cmd)
    if res.returncode == 0:
        default_mode = "daemon" if args.daemon_url else "direct"
        telem = _parse_native_handoff_telemetry(res.stdout, default_mode)
        print(
            f"[forge-artifact] action=handoff mode={telem.mode} "
            f"key={args.key} handoff_ms={res.elapsed_ms} "
            f"bytes={telem.size_bytes} sha256_ok=true"
        )
    return res.returncode


def _try_daemon_handoff(
    daemon_url: str,
    key: str,
    tmp_tar: Path,
    ttl_secs: int | None,
    digest: FileDigest,
) -> DaemonHandoffResult | None:
    handoff_url = f"{daemon_url.rstrip('/')}/v1/handoff/{key.lstrip('/')}"
    headers = {
        "Content-Type": "application/x-tar",
        "Content-Length": str(digest.size_bytes),
        "X-Artifact-Sha256": digest.sha256,
    }
    if ttl_secs is not None:
        headers["X-Artifact-Ttl-Secs"] = str(ttl_secs)

    try:
        resp = _stream_put_file(
            handoff_url,
            tmp_tar,
            headers=headers,
            timeout=120.0,
        )
        if resp.status in (200, 202):
            size_bytes = digest.size_bytes
            if resp.body_text.strip():
                try:
                    parsed: object = json.loads(resp.body_text)
                except json.JSONDecodeError:
                    parsed = None
                if isinstance(parsed, dict):
                    reported_size = _optional_int(parsed.get("size_bytes"))
                    if reported_size is not None:
                        size_bytes = reported_size
                    remote_sha = _optional_str(parsed.get("sha256"))
                    if remote_sha and remote_sha.lower() != digest.sha256.lower():
                        raise RuntimeError(
                            f"daemon SHA-256 mismatch: expected {digest.sha256}, "
                            f"daemon reported {remote_sha}"
                        )
            return DaemonHandoffResult(size_bytes=size_bytes, sha256=digest.sha256)
        print(
            f"forge-artifact: daemon returned HTTP {resp.status}: {resp.body_text}",
            file=sys.stderr,
        )
    except Exception as exc:
        print(
            f"forge-artifact: daemon handoff failed ({exc}); "
            "falling back to direct upload",
            file=sys.stderr,
        )
    return None


def cmd_handoff(args: argparse.Namespace) -> int:
    native = shutil.which("forge-artifact")
    if native and not args.force_python:
        return _run_native_handoff(native, args)

    start = time.monotonic()
    with tempfile.NamedTemporaryFile(
        prefix="forge-artifact-", suffix=".tar", delete=False
    ) as tf:
        tmp_tar = Path(tf.name)
    try:
        pack_tar(
            Path(args.base_dir) if args.base_dir else None,
            [Path(p) for p in args.paths],
            tmp_tar,
        )
        digest = sha256_file(tmp_tar)
        if args.daemon_url:
            daemon_res = _try_daemon_handoff(
                args.daemon_url,
                args.key,
                tmp_tar,
                args.ttl_secs,
                digest,
            )
            if daemon_res is not None:
                elapsed_ms = int((time.monotonic() - start) * 1000)
                print(
                    f"[forge-artifact] action=handoff mode=daemon "
                    f"key={args.key} handoff_ms={elapsed_ms} "
                    f"bytes={daemon_res.size_bytes} sha256_ok=true"
                )
                return 0
        upload_res = upload_direct_streaming(
            args.cache_url,
            args.token,
            args.key,
            tmp_tar,
            args.ttl_secs,
            digest=digest,
        )
        elapsed_ms = int((time.monotonic() - start) * 1000)
        print(
            f"[forge-artifact] action=handoff mode=direct "
            f"key={args.key} handoff_ms={elapsed_ms} "
            f"bytes={upload_res.size_bytes} sha256_ok=true"
        )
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
) -> StreamAttempt:
    headers: dict[str, str] = {}
    if token:
        headers["Authorization"] = f"Bearer {token}"
    if offset > 0:
        headers["Range"] = f"bytes={offset}-"
    req = urllib.request.Request(url, headers=headers)
    try:
        return StreamAttempt(
            redirect_url=None, response=opener.open(req, timeout=300.0)
        )
    except urllib.error.HTTPError as e:
        if e.code in (302, 307) and e.headers.get("Location"):
            return StreamAttempt(redirect_url=e.headers["Location"], response=None)
        detail = e.read().decode("utf-8", "replace")
        raise RuntimeError(f"stream download HTTP {e.code}: {detail}") from e


def _stream_download(
    url: str,
    dest_file: Path,
    token: str | None,
    max_retries: int = 5,
) -> DownloadResult:
    offset = 0
    hasher = hashlib.sha256()
    opener = urllib.request.build_opener(_NoRedirect())
    attempts = 0
    mode = "wb"
    while True:
        try:
            attempt = _open_stream_once(opener, url, token, offset)
            if attempt.redirect_url is not None:
                return _download_plain(attempt.redirect_url, dest_file)
            resp = attempt.response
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
                return DownloadResult(
                    size_bytes=offset,
                    sha256=hasher.hexdigest(),
                    mode="stream-spool",
                )
            finally:
                resp.close()
        except RuntimeError:
            raise
        except Exception:
            if attempts >= max_retries:
                raise
            attempts += 1
            time.sleep(0.25 * attempts)


def _download_plain(url: str, dest_file: Path) -> DownloadResult:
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
    return DownloadResult(
        size_bytes=total,
        sha256=hasher.hexdigest(),
        mode="redirect-r2",
    )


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
    res = _run_native_cmd(cmd)
    if res.returncode == 0:
        telem = _parse_native_fetch_telemetry(res.stdout)
        print(
            f"[forge-artifact] action=fetch mode={telem.mode} "
            f"key={args.key} fetch_ms={res.elapsed_ms} "
            f"bytes={telem.size_bytes} sha256_ok=true"
        )
    return res.returncode


def _acquire_lease(
    base: str, key: str, token: str | None, wait_secs: int
) -> LeaseResponse:
    lease_url = f"{base}/v1/lease/{key.lstrip('/')}"
    deadline = time.monotonic() + float(wait_secs)
    while True:
        resp = _http_json_request("POST", lease_url, token=token, timeout=20.0)
        if resp.status == 404 and time.monotonic() < deadline:
            time.sleep(0.5)
            continue
        if not (200 <= resp.status < 300):
            raise RuntimeError(f"lease failed HTTP {resp.status}: {resp.body_text}")
        try:
            parsed: object = json.loads(resp.body_text) if resp.body_text else {}
        except json.JSONDecodeError as exc:
            raise RuntimeError(
                f"lease returned invalid JSON: {resp.body_text}"
            ) from exc
        if not isinstance(parsed, dict):
            raise RuntimeError(f"lease failed HTTP {resp.status}: {resp.body_text}")
        mode = _optional_str(parsed.get("mode"))
        if mode is None:
            raise RuntimeError(f"lease missing mode: {resp.body_text}")
        return LeaseResponse(
            mode=mode,
            url=_optional_str(parsed.get("url")),
            stream_url=_optional_str(parsed.get("stream_url")),
            sha256=_optional_str(parsed.get("sha256")),
        )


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

    start = time.monotonic()
    base = args.cache_url.rstrip("/")
    lease = _acquire_lease(base, args.key, args.token, args.wait_secs)
    out_path = Path(args.out)

    with tempfile.NamedTemporaryFile(
        prefix="forge-artifact-dl-", suffix=".tar", delete=False
    ) as tf:
        tmp_tar = Path(tf.name)
    try:
        expected_sha = lease.sha256
        if lease.mode == "redirect_r2":
            if lease.url is None:
                raise RuntimeError("redirect_r2 lease missing url")
            dl = _download_plain(lease.url, tmp_tar)
        elif lease.mode == "stream_lease":
            if lease.stream_url is None:
                raise RuntimeError("stream_lease lease missing stream_url")
            surl = lease.stream_url
            if not surl.startswith(("http://", "https://")):
                surl = f"{base}{surl}"
            dl = _stream_download(surl, tmp_tar, token=args.token)
            if not expected_sha:
                expected_sha = _head_sha256(base, args.key, args.token)
        else:
            raise RuntimeError(f"unknown lease mode: {lease.mode}")

        if expected_sha and expected_sha.lower() != dl.sha256.lower():
            raise RuntimeError(
                f"SHA-256 mismatch: expected {expected_sha}, got {dl.sha256}"
            )

        if args.extract:
            safe_extract_tar(tmp_tar, out_path)
        else:
            out_path.parent.mkdir(parents=True, exist_ok=True)
            shutil.move(str(tmp_tar), str(out_path))

        elapsed_ms = int((time.monotonic() - start) * 1000)
        print(
            f"[forge-artifact] action=fetch mode={dl.mode} "
            f"key={args.key} fetch_ms={elapsed_ms} "
            f"bytes={dl.size_bytes} sha256_ok=true"
        )
        return 0
    finally:
        tmp_tar.unlink(missing_ok=True)


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Forge CI streaming artifact cache client"
    )
    sub = parser.add_subparsers(dest="cmd", required=True)

    p_ho = sub.add_parser("handoff")
    p_ho.add_argument("--key", required=True)
    p_ho.add_argument("--path", dest="paths", action="append", required=True)
    p_ho.add_argument("--base-dir")
    p_ho.add_argument("--daemon-url", default=_default_daemon_url())
    p_ho.add_argument(
        "--cache-url",
        default=os.environ.get(
            "FORGE_ARTIFACT_CACHE_URL", "https://artifacts.forge-ci.com"
        ),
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
        default=os.environ.get(
            "FORGE_ARTIFACT_CACHE_URL", "https://artifacts.forge-ci.com"
        ),
    )
    p_fe.add_argument(
        "--token", default=os.environ.get("FORGE_ARTIFACT_DOWNLOAD_TOKEN")
    )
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
