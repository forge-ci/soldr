r"""Exercise the released Actions bundles against a subprocess running Soldr.

With Python 3.10+, Node 20+, nginx and tar on PATH, run from the workspace:

    nice -n 19 ionice -c3 soldr cargo nextest run -p soldr-fetch --lib \
        --run-ignored ignored-only -E 'test(/actions_cache_v4_process_compatibility/)'

The bundle downloads are pinned and hash-checked. All Results and blob
requests run against loopback fixtures.
"""

import base64
import json
import select
import socket
import subprocess
import sys
import time
from contextlib import ExitStack, contextmanager
from hashlib import sha256
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from io import BytesIO
from itertools import pairwise
from pathlib import Path
from tempfile import TemporaryDirectory, TemporaryFile
from threading import Thread
from urllib.request import urlopen
from zipfile import ZipFile

sys.path.insert(0, str(Path(__file__).resolve().parents[4] / "src"))
from soldr import _env  # noqa: E402
from soldr._env import EnvKey  # noqa: E402

CACHE = "/twirp/github.actions.results.api.v1.CacheService/"
ARTIFACT = "/twirp/github.actions.results.api.v1.ArtifactService/"
LOOKUP = CACHE + "GetCacheEntryDownloadURL"
MAIN = "refs/heads/main"
PR1 = "refs/pull/1/merge"
PR2 = "refs/pull/2/merge"
CACHE_REV = "0057852bfaa89a56745cba8c7296529d2fc39830"
BUNDLES = {
    "save-only": (
        "cache",
        CACHE_REV,
        "7f64677407a4befe523854fb28794faa4e2d344dfed5d6cd4887fa9ae5428b3f",
    ),
    "restore-only": (
        "cache",
        CACHE_REV,
        "f740b8f77a9eeb0223d54b55e14df240e7ad6338e9648730d8e4551cf78ae172",
    ),
    "upload": (
        "upload-artifact",
        "ea165f8d65b6e75b540449e92b4886f43607fa02",
        "0165b8a75330f3228f2c7a234b4ff8a107b9139c2b519147f4c8e9fe99b262d8",
    ),
}


def fetch_bundles(root):
    for action, (repo, revision, digest) in BUNDLES.items():
        url = f"https://raw.githubusercontent.com/actions/{repo}/{revision}/dist/{action}/index.js"
        with urlopen(url, timeout=20) as response:
            bundle = response.read()
        assert sha256(bundle).hexdigest() == digest, url
        (root / f"{action}.js").write_bytes(bundle)


@contextmanager
def process(*args, **kwargs):
    with subprocess.Popen(args, **kwargs) as child:
        try:
            yield child
        finally:
            if child.poll() is None:
                child.terminate()
            try:
                child.wait(timeout=5)
            except subprocess.TimeoutExpired:
                child.kill()
                child.wait(timeout=5)


def startup_line(child, stream, marker):
    deadline = time.monotonic() + 10
    while time.monotonic() < deadline:
        ready, _, _ = select.select(
            [stream], [], [], max(0, deadline - time.monotonic())
        )
        if not ready:
            break
        line = stream.readline()
        if not line:
            break
        if marker in line:
            return line.strip()
    raise AssertionError(f"Missing {marker!r} from child (exit {child.poll()})")


def token(reference):
    claims = base64.urlsafe_b64encode(
        json.dumps({"scp": "Actions.Results:1:2"}).encode()
    )
    return f"e30.{claims.decode().rstrip('=')}.{sha256(reference.encode()).hexdigest()}"


def run_action(root, action, gateway, reference, key, *, expect_hit=None):
    output = root / "output"
    output.write_text("")
    env = _env.child_env(
        values={
            EnvKey.NO_PROXY: "127.0.0.1",
            EnvKey.ACTIONS_RESULTS_URL: gateway + "/",
            EnvKey.ACTIONS_RUNTIME_TOKEN: token(reference),
            EnvKey.ACTIONS_CACHE_SERVICE_V2: "true",
            EnvKey.GITHUB_EVENT_NAME: "push",
            EnvKey.GITHUB_REF: reference,
            EnvKey.GITHUB_WORKSPACE: str(root),
            EnvKey.GITHUB_OUTPUT: str(output),
            EnvKey.GITHUB_REPOSITORY: "forge-ci/soldr",
            EnvKey.GITHUB_RUN_ID: "1",
            EnvKey.RUNNER_TEMP: str(root),
            EnvKey.INPUT_KEY: key,
            EnvKey.INPUT_NAME: key,
            EnvKey.INPUT_PATH: "payload",
            EnvKey.INPUT_COMPRESSION_LEVEL: "0",
            EnvKey.INPUT_OVERWRITE: "false",
            EnvKey.INPUT_INCLUDE_HIDDEN_FILES: "false",
            EnvKey.INPUT_IF_NO_FILES_FOUND: "error",
        }
    )
    with TemporaryFile(mode="w+t") as log:
        result = subprocess.run(
            ["node", str(root / f"{action}.js")],
            cwd=root,
            env=env,
            stdout=log,
            stderr=subprocess.STDOUT,
            timeout=35,
            check=False,
        )
        log.seek(0)
        action_log = log.read()
    assert result.returncode == 0 and "::error::" not in action_log, action_log
    if expect_hit is not None:
        lines = output.read_text().splitlines()
        assert (
            any(
                line.startswith("cache-hit<<") and value == "true"
                for line, value in pairwise(lines)
            )
        ) == expect_hit, action_log
    if action == "save-only":
        assert f"Cache saved with key: {key}" in action_log, action_log
    return action_log


def register(store, gateway):
    jobs = store / "actions-jobs"
    jobs.mkdir(parents=True)
    (store / "actions-policy.json").write_text(
        json.dumps({"enabled": True, "org_class": {"forge-ci": "house"}})
    )
    for ref in (MAIN, PR1, PR2):
        identity = sha256(token(ref).encode()).hexdigest()
        (jobs / identity).write_text(
            json.dumps(
                {
                    "repository": "forge-ci/soldr",
                    "write_ref": ref,
                    "read_refs": [MAIN] if ref != MAIN else [],
                    "allow_write": True,
                    "expires_at": int(time.time()) + 600,
                    "public_url": gateway,
                    "results_url": "https://results-receiver.actions.githubusercontent.com",
                    "blob_secret": sha256(f"secret-{ref}".encode()).hexdigest(),
                }
            )
        )


class Origin(BaseHTTPRequestHandler):
    def log_message(self, *_args):
        pass

    def reply(self, status, body=b"", **headers):
        self.send_response(status)
        self.send_header("Content-Length", str(len(body)))
        for name, value in headers.items():
            self.send_header(name.replace("_", "-"), value)
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(body)

    def do_POST(self):
        raw_body = self.rfile.read(int(self.headers["Content-Length"]))
        body = json.loads(raw_body)
        self.server.requests.append(
            (self.path, body, self.headers.get("Authorization"))
        )
        response = {"ok": False}
        if self.path == LOOKUP and body["key"] == "outage":
            proxy = self.server.proxy
            if proxy.poll() is None:
                # Soldr reached GitHub for this miss. Close its in-flight
                # lookup by killing the process before we send any reply.
                proxy.kill()
                proxy.wait(timeout=5)
                return
            response = {
                "ok": True,
                "matchedKey": "outage",
                "signedDownloadUrl": self.server.url + "/container/fallback",
            }
        elif self.path == ARTIFACT + "CreateArtifact":
            response = {
                "ok": True,
                "signedUploadUrl": self.server.url + "/container/artifact",
            }
        elif self.path == ARTIFACT + "FinalizeArtifact":
            response = {"ok": True, "artifactId": "17"}
        self.reply(200, json.dumps(response).encode(), Content_Type="application/json")

    def do_GET(self):
        data = self.server.fallback.read_bytes()
        byte_range = self.headers.get("x-ms-range") or self.headers.get("range")
        if byte_range:
            start, end = byte_range.removeprefix("bytes=").split("-")
            start, end = (
                int(start),
                min(int(end) if end else len(data) - 1, len(data) - 1),
            )
            self.reply(
                206,
                data[start : end + 1],
                ETag='"fixture"',
                Content_Range=f"bytes {start}-{end}/{len(data)}",
            )
        else:
            self.reply(200, data, ETag='"fixture"')

    do_HEAD = do_GET

    def do_PUT(self):
        assert self.path.startswith("/container/artifact"), self.path
        self.server.uploads.append(self.rfile.read(int(self.headers["Content-Length"])))
        self.reply(201, ETag='"artifact"')


def scenario(root, executable, module):
    store = root / "store"
    fallback = root / "fallback.tar"
    requests = []
    uploads = []

    with ExitStack() as stack:
        origin = stack.enter_context(ThreadingHTTPServer(("127.0.0.1", 0), Origin))
        origin_url = f"http://127.0.0.1:{origin.server_port}"
        origin.url = origin_url
        origin.requests = requests
        origin.uploads = uploads
        origin.fallback = fallback
        thread = Thread(target=origin.serve_forever, daemon=True)
        thread.start()
        stack.callback(thread.join, 5)
        stack.callback(origin.shutdown)
        # Choose a local ephemeral port for the gateway.
        with socket.socket() as port:
            port.bind(("127.0.0.1", 0))
            gateway_address = f"127.0.0.1:{port.getsockname()[1]}"
        gateway = "http://" + gateway_address
        register(store, gateway)
        proxy = stack.enter_context(
            process(
                executable,
                "--ignored",
                "--exact",
                f"{module.split('::', 1)[1]}::actions_cache_v4_proxy_child",
                "--nocapture",
                env=_env.child_env(
                    values={
                        EnvKey.SOLDR_TEST_ACTIONS_STORE: str(store),
                        EnvKey.SOLDR_TEST_ACTIONS_ORIGIN: origin_url,
                    }
                ),
                stdout=subprocess.PIPE,
                bufsize=0,
            )
        )
        origin.proxy = proxy
        backend = (
            startup_line(proxy, proxy.stdout, b"proxy=").split(b"=", 1)[1].decode()
        )
        # The fixture uses the runner gateway's named-location 502/503/504
        # fallback. Route saves locally here to exercise Soldr's save API.
        local = f"proxy_pass http://{backend};"
        config = root / "nginx.conf"
        config.write_text(f"""
            error_log stderr notice;
            pid nginx.pid;
            events {{}}
            http {{
                access_log off;
                server {{
                    listen {gateway_address};
                    location = {LOOKUP} {{
                        {local}
                        proxy_intercept_errors on;
                        error_page 502 503 504 = @origin;
                    }}
                    location /_soldr/actions/ {{ {local} }}
                    location {CACHE} {{ {local} }}
                    location /twirp/ {{ proxy_pass {origin_url}; }}
                    location @origin {{ proxy_pass {origin_url}; }}
                }}
            }}
        """)
        nginx = stack.enter_context(
            process(
                "nginx",
                "-e",
                "stderr",
                "-p",
                str(root),
                "-c",
                str(config),
                "-g",
                "daemon off;",
                stderr=subprocess.PIPE,
                bufsize=0,
            )
        )
        startup_line(nginx, nginx.stderr, b"start worker process ")

        exercise(root, store, fallback, gateway, proxy, requests, uploads)


def exercise(root, store, fallback, gateway, proxy, requests, uploads):
    payload = root / "payload"
    payload.write_text("default archive")
    run_action(root, "save-only", gateway, MAIN, "main-cache")
    (archive,) = (p for p in (store / "actions-blobs").rglob("*") if p.is_file())
    fallback.write_bytes(archive.read_bytes())
    payload.unlink()
    run_action(root, "restore-only", gateway, PR1, "main-cache", expect_hit=True)
    assert payload.read_text() == "default archive"
    assert not requests

    payload.write_text("private PR archive")
    run_action(root, "save-only", gateway, PR1, "pr-cache")
    payload.unlink()
    run_action(root, "restore-only", gateway, PR1, "pr-cache", expect_hit=True)
    assert payload.read_text() == "private PR archive"
    payload.unlink()
    for ref in (PR2, MAIN):
        run_action(root, "restore-only", gateway, ref, "pr-cache", expect_hit=False)
        assert not payload.exists()
    assert [request[2] for request in requests] == [
        f"Bearer {token(PR2)}",
        f"Bearer {token(MAIN)}",
    ]

    run_action(root, "restore-only", gateway, PR1, "outage", expect_hit=True)
    assert proxy.poll() is not None and payload.read_text() == "default archive"
    first, retry = requests[-2:]
    assert first == retry and retry[0] == LOOKUP

    assert "Artifact ID is 17" in run_action(root, "upload", gateway, PR1, "fixture")
    assert [request[0] for request in requests[-2:]] == [
        ARTIFACT + "CreateArtifact",
        ARTIFACT + "FinalizeArtifact",
    ]
    assert all(request[2] == f"Bearer {token(PR1)}" for request in requests[-2:])
    (archive,) = (data for data in uploads if data.startswith(b"PK"))
    with ZipFile(BytesIO(archive)) as artifact:
        assert artifact.read("payload") == b"default archive"


if __name__ == "__main__":
    with TemporaryDirectory(prefix="soldr-actions-cache-v4-") as directory:
        workspace = Path(directory)
        fetch_bundles(workspace)
        scenario(workspace, *sys.argv[1:])
