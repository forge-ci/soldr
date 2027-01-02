#!/usr/bin/env python3
"""Prove the PyPI ``soldr`` Dylint path works on a fresh Windows host.

The source tree can be correct while the last released wheel is still broken
(soldr#2972).  This deliberately installs PyPI's exact binary distribution
into a fresh virtualenv and gives Soldr, Cargo, and Rustup private homes before
asking the published executable to prepare and run one Dylint library against
a disposable one-crate package.  The nightly comes from the same lint-library
helper that validates published driver assets; it is not derived from the
stable compiler.

Without ``--expected-version`` the script monitors PyPI's latest release.
Release automation supplies its just-published exact version instead.
"""

from __future__ import annotations

import argparse
import asyncio
import importlib
import json
import os
import subprocess
import sys
import tempfile
import time
from collections.abc import Callable, Mapping
from pathlib import Path
from types import MappingProxyType
from typing import NamedTuple, Protocol, cast

# Use regular-file capture without an installed Python dependency.
REPO_ROOT = Path(__file__).resolve().parents[1]
SCRIPTS = REPO_ROOT / ".github" / "scripts"
for _p in (REPO_ROOT / "src", REPO_ROOT / "ci", SCRIPTS):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))  # pyright: ignore[reportSysPathMutation]
from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncSoldrClient,
    AsyncSoldrError,
    AsyncSoldrErrorKind,
    AsyncSoldrManifest,
    AsyncSoldrOptions,
    AsyncUvClient,
    AsyncUvError,
    AsyncUvManifest,
    IndexUrl,
    OnlyBinarySpec,
    RequirementSpec,
    SoldrBrokerAction,
    SoldrBrokerActionRequest,
    SoldrDaemonAction,
    SoldrDaemonActionRequest,
    SoldrDylintRunRequest,
    SoldrTestCapacityRunnerRequest,
    UvPipInstallRequest,
    UvVenvRequest,
)
from network_client import (  # noqa: E402  # pylint: disable=wrong-import-position
    HttpClient,
)

from soldr import _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._process import (  # noqa: E402  # pylint: disable=wrong-import-position
    run_captured,
)


class DriverAssetHelpers(Protocol):
    """The narrow, shared driver-asset API this smoke is allowed to use."""

    def dylint_library_manifests(self, repo_root: Path) -> list[Path]: ...

    def library_nightly(self, manifests: dict[str, str]) -> str: ...


driver_assets = cast(
    DriverAssetHelpers, importlib.import_module("check_dylint_driver_assets")
)

HTTP = HttpClient()
PYPI_PROJECT = "soldr"
PYPI_JSON = f"https://pypi.org/pypi/{PYPI_PROJECT}/json"
PRESERVED_SOLDR_ENV = {"SOLDR_GITHUB_TOKEN"}
SCRUB_PREFIXES = ("CARGO_", "DYLINT_", "RUSTUP_", "RUSTC_", "ZCCACHE_")
SCRUB_EXACT = {"CARGO", "RUSTC", "RUSTDOC", "RUSTFLAGS", "RUSTDOCFLAGS"}
PROBE_LIBRARY = "soldr_dylints"


class PublishedDylintSmokeError(RuntimeError):
    """The installed PyPI package failed its released-Dylint contract."""


def normalized_version(version: str) -> str:
    return version.strip().removeprefix("v")


def fetch_pypi_bytes(url: str, *, http: HttpClient = HTTP) -> bytes:
    """Fetch one PyPI JSON document."""

    return http.fetch(url).body


def latest_pypi_version(fetch: Callable[[str], bytes] = fetch_pypi_bytes) -> str:
    """Return PyPI's authoritative current version, not a local package pin."""

    try:
        payload = json.loads(fetch(PYPI_JSON).decode("utf-8"))
    except (OSError, UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise PublishedDylintSmokeError(
            f"could not query latest {PYPI_PROJECT} on PyPI: {exc}"
        ) from exc
    version = (
        (payload.get("info") or {}).get("version")
        if isinstance(payload, dict)
        else None
    )
    if not isinstance(version, str) or not normalized_version(version):
        raise PublishedDylintSmokeError(
            f"PyPI response has no latest {PYPI_PROJECT} version"
        )
    return normalized_version(version)


def selected_version(
    expected_version: str | None, fetch: Callable[[str], bytes] = fetch_pypi_bytes
) -> str:
    """Use an explicit release version, or intentionally monitor PyPI latest."""

    if expected_version and expected_version.strip():
        return normalized_version(expected_version)
    return latest_pypi_version(fetch)


def authoritative_channel(repo_root: Path) -> str:
    """Read the one Dylint nightly from the established driver-asset helper."""

    manifests = driver_assets.dylint_library_manifests(repo_root)
    return driver_assets.library_nightly(
        {
            path.relative_to(repo_root).as_posix(): path.read_text(encoding="utf-8")
            for path in manifests
        }
    )


def published_console_script(venv: Path) -> Path:
    """The smoke must execute the entry point installed in its own venv."""

    candidates = [venv / "Scripts" / "soldr.exe", venv / "bin" / "soldr"]
    found = next((candidate for candidate in candidates if candidate.is_file()), None)
    if found is None:
        raise PublishedDylintSmokeError(f"PyPI install did not create soldr in {venv}")
    return found


def isolated_environment(root: Path) -> MappingProxyType[str, str]:
    """Fresh, inspectable state for this one published-binary proof."""

    home = root / "home"
    inherited_cargo_home = Path(
        _env.get(EnvKey.CARGO_HOME, str(Path.home() / ".cargo"))
    ).resolve()
    inherited_cargo_bin = str(inherited_cargo_home / "bin").casefold()
    environment = _env.snapshot()
    # This must inspect the *published* binary's own resolution. Scrub every
    # Soldr setting except its authentication token, every Dylint override and
    # prepared marker, and every cargo/rustup/wrapper steering variable before
    # assigning this probe's private roots below. In particular, an inherited
    # `SOLDR_DYLINT_PREPARED_IDENTITY` or `DYLINT_DRIVER_PATH` could otherwise
    # convert this fresh-host test into a false green.
    for name in list(environment):
        if (
            (name.startswith("SOLDR_") and name not in PRESERVED_SOLDR_ENV)
            or name.startswith(SCRUB_PREFIXES)
            or name in SCRUB_EXACT
        ):
            environment.pop(name, None)
    environment.update(
        {
            "HOME": str(home),
            "USERPROFILE": str(home),
            "CARGO_HOME": str(root / "cargo-home"),
            "RUSTUP_HOME": str(root / "rustup-home"),
            "SOLDR_CACHE_DIR": str(root / "soldr-cache"),
            "UV_CACHE_DIR": str(root / "uv-cache"),
        }
    )
    # CARGO_HOME controls where cargo looks, but PATH wins for fetched tools.
    # Keep the runner's ordinary system paths (including a rustup bootstrap if
    # it is installed there) while removing its *old* cargo bin. Otherwise an
    # ambient dylint-link.exe can turn this supposed fresh-wheel proof into a
    # probe of a stale developer install.
    environment["PATH"] = os.pathsep.join(
        entry
        for entry in environment.get("PATH", "").split(os.pathsep)
        if str(Path(entry).resolve()).casefold() != inherited_cargo_bin
    )
    return MappingProxyType(environment)


# stringly: edge
def run(
    command: list[str],
    *,
    env: Mapping[str, str],
    cwd: Path,
    timeout: float | None = None,
) -> subprocess.CompletedProcess[str]:
    """Run a probe with output retained in the failure explaining it.

    ``timeout`` bounds the command so a stall surfaces as a named failure
    instead of a silent job-level timeout. The job cap (60 min) minus the
    healthy baseline (~23 min on a cold Windows host) is the budget the
    per-phase bounds below are sized from.
    """

    # Captured output only reaches the log when the child exits. If the hosted
    # runner is lost mid-probe (run 41511076191: "The hosted runner lost
    # communication with the server"), nothing is printed at all, so name each
    # phase as it starts and ends, flushed, so the live log shows where it died.
    label = " ".join(command)
    started = time.monotonic()
    print(f"[smoke] start: {label} (timeout {timeout}s)", flush=True)
    creationflags = 0
    if sys.platform == "win32":
        # A cold Dylint build saturates every core of the 4-vCPU hosted
        # Windows runner; below-normal priority keeps the runner agent able to
        # heartbeat instead of being starved into a lost-communication failure.
        creationflags = subprocess.BELOW_NORMAL_PRIORITY_CLASS
    try:
        completed = run_captured(
            command,
            cwd=cwd,
            env=_env.child_env(env),
            text=True,
            capture_output=True,
            check=False,
            timeout=timeout,
            creationflags=creationflags,
        )
    except subprocess.TimeoutExpired as exc:
        output = "\n".join(
            part
            for part in (
                (
                    exc.stdout.decode(errors="replace").strip()
                    if isinstance(exc.stdout, bytes)
                    else (exc.stdout or "").strip()
                ),
                (
                    exc.stderr.decode(errors="replace").strip()
                    if isinstance(exc.stderr, bytes)
                    else (exc.stderr or "").strip()
                ),
            )
            if part
        )
        raise PublishedDylintSmokeError(
            f"published Dylint probe timed out after {timeout}s "
            f"({' '.join(command)}):\n{output or 'no output'}"
        ) from exc
    print(
        f"[smoke] end: {label} exit={completed.returncode} "
        f"after {time.monotonic() - started:.0f}s",
        flush=True,
    )
    if completed.returncode:
        output = "\n".join(
            part
            for part in (completed.stdout.strip(), completed.stderr.strip())
            if part
        )
        raise PublishedDylintSmokeError(
            f"published Dylint probe failed ({' '.join(command)}):\n{output or 'no output'}"
        )
    return completed


def installed_version(soldr: Path, *, env: Mapping[str, str], cwd: Path) -> str:
    client = AsyncSoldrClient(AsyncSoldrOptions(program=str(soldr), cwd=cwd))
    try:
        payload = asyncio.run(
            client.version_json(env=_env.child_env(env), cwd=cwd, deadline_secs=120.0)
        )
    except AsyncSoldrError as exc:
        raise PublishedDylintSmokeError(
            f"published soldr version --json failed: {exc}"
        ) from exc
    if payload.soldr_version is None:
        raise PublishedDylintSmokeError(
            "published soldr version --json omitted soldr_version"
        )
    return normalized_version(payload.soldr_version)


def minimal_probe_manifest(state_root: Path) -> Path:
    """Create the tiny checked crate so the smoke never builds Soldr itself."""

    probe = state_root / "driver-probe"
    source = probe / "src"
    source.mkdir(parents=True, exist_ok=True)
    manifest = probe / "Cargo.toml"
    manifest.write_text(
        "[package]\n"
        'name = "soldr_published_dylint_probe"\n'
        'version = "0.0.0"\n'
        'edition = "2021"\n'
        "\n[workspace]\n",
        encoding="utf-8",
    )
    (source / "lib.rs").write_text("pub fn probe() {}\n", encoding="utf-8")
    return manifest


def _driver_probe_request(*, repo_root: Path, manifest: Path) -> SoldrDylintRunRequest:
    return SoldrDylintRunRequest(
        manifest_path=manifest,
        path=repo_root / "dylints",
        pattern=PROBE_LIBRARY,
        deadline_secs=1500.0,
    )


def driver_probe_command(soldr: Path, *, repo_root: Path, manifest: Path) -> list[str]:
    """Run the lint library on the disposable crate through the published front door."""
    return list(
        AsyncSoldrManifest(AsyncSoldrOptions(program=str(soldr)))
        .render(_driver_probe_request(repo_root=repo_root, manifest=manifest))
        .argv
    )


PYPI_SIMPLE_INDEX = "https://pypi.org/simple"

# soldr#3834: how long to keep asking PyPI for a version that was uploaded
# moments ago before calling the release broken. The smoke starts seconds
# after the upload job, and the simple index can lag the upload.
INSTALL_ATTEMPTS = 6
INSTALL_RETRY_SECONDS = 30.0

# uv's wording for "this exact version is not (yet) resolvable".
_NOT_YET_RESOLVABLE = ("No solution found", "there is no version of")


def _published_install_request(venv: Path, version: str) -> UvPipInstallRequest:
    return UvPipInstallRequest(
        python=venv,
        requirements=(RequirementSpec(f"soldr=={version}"),),
        no_config=True,
        refresh=True,
        index_url=IndexUrl(PYPI_SIMPLE_INDEX),
        only_binary=OnlyBinarySpec(":all:"),
        deadline_secs=600.0,
    )


def published_install_command(venv: Path, version: str) -> list[str]:
    """The exact ``uv pip install`` of one published PyPI version."""
    return list(
        AsyncUvManifest().render(_published_install_request(venv, version)).argv
    )


def install_published(
    *,
    venv: Path,
    version: str,
    env: Mapping[str, str],
    cwd: Path,
    sleep: Callable[[float], None] = time.sleep,
) -> None:
    """Install ``soldr==version`` from PyPI, waiting out index propagation."""
    uv = AsyncUvClient()
    req = _published_install_request(venv, version)
    for attempt in range(1, INSTALL_ATTEMPTS + 1):
        try:
            asyncio.run(uv.pip_install(req, cwd=cwd, env=_env.child_env(env)))
            return
        except AsyncUvError as error:
            message = str(error)
            if attempt == INSTALL_ATTEMPTS or not any(
                marker in message for marker in _NOT_YET_RESOLVABLE
            ):
                raise PublishedDylintSmokeError(message) from error
            print(
                f"soldr=={version} not resolvable from PyPI yet "
                f"(attempt {attempt}/{INSTALL_ATTEMPTS}); retrying in "
                f"{INSTALL_RETRY_SECONDS:.0f}s",
                file=sys.stderr,
            )
            sleep(INSTALL_RETRY_SECONDS)


# What ``soldr`` prints when it runs a test without the daemon. The command
# still exits 0 then, so the text is the only evidence.
NO_ADMISSION_MARKER = "could not reserve ordinary test capacity"


def prove_first_command_starts_daemon(soldr: Path) -> None:
    """Require the FIRST command in a fresh home to bring up broker and daemon.

    soldr#5951: 0.9.71 shipped commands that needed the daemon but only worked
    after another command had started the broker. Every check that ran before
    publishing started one first, so this must run nothing before its probe.
    """
    binary = soldr.resolve()
    with tempfile.TemporaryDirectory(
        prefix="soldr-first-", ignore_cleanup_errors=True
    ) as root:
        state = Path(root).resolve()
        env = _env.child_env(isolated_environment(state))
        client = AsyncSoldrClient(AsyncSoldrOptions(program=str(binary), cwd=state))
        request = SoldrTestCapacityRunnerRequest(program=binary, args=("--version",))
        try:
            result = asyncio.run(client.execute(request, env=env, cwd=state))
        except AsyncSoldrError as error:
            raise PublishedDylintSmokeError(
                f"first command in a fresh home failed: {error}"
            ) from error
        finally:
            stop_private_services(binary, env=env, cwd=state)
    if NO_ADMISSION_MARKER in result.stderr:
        raise PublishedDylintSmokeError(
            "first command in a fresh home could not start the daemon "
            f"(soldr#5951):\n{result.stderr.strip()}"
        )
    print("first command in a fresh home started the broker and daemon")


def smoke(*, version: str, repo_root: Path, venv: Path, state_root: Path) -> None:
    """Install exactly one PyPI version and exercise its real Dylint boundary."""

    expected_channel = authoritative_channel(repo_root)
    env = isolated_environment(state_root)
    try:
        asyncio.run(
            AsyncUvClient().venv(
                UvVenvRequest(venv_dir=venv, clear=True, deadline_secs=300.0),
                cwd=repo_root,
                env=_env.child_env(env),
            )
        )
    except AsyncUvError as error:
        raise PublishedDylintSmokeError(str(error)) from error
    install_published(
        venv=venv, version=version, env=_env.child_env(env), cwd=repo_root
    )
    soldr = published_console_script(venv)
    try:
        _exercise(
            soldr,
            version=version,
            expected_channel=expected_channel,
            env=_env.child_env(env),
            repo_root=repo_root,
            state_root=state_root,
        )
    finally:
        stop_private_services(soldr, env=_env.child_env(env), cwd=repo_root)


def teardown_commands(soldr: Path) -> list[list[str]]:
    """Stop the daemon route, then the broker, the smoke started (soldr#3868)."""
    manifest = AsyncSoldrManifest(AsyncSoldrOptions(program=str(soldr)))
    return [
        list(manifest.render(SoldrDaemonActionRequest(SoldrDaemonAction.STOP)).argv),
        list(manifest.render(SoldrBrokerActionRequest(SoldrBrokerAction.STOP)).argv),
    ]


def stop_private_services(soldr: Path, *, env: Mapping[str, str], cwd: Path) -> None:
    """Best-effort: never leave this probe's private broker/daemon running."""
    client = AsyncSoldrClient(AsyncSoldrOptions(program=str(soldr), cwd=cwd))

    async def _stop() -> None:
        child = _env.child_env(env)
        for label, coro in (
            (
                "daemon stop",
                client.daemon(
                    SoldrDaemonAction.STOP,
                    cwd=cwd,
                    env=child,
                    deadline_secs=120.0,
                    check=False,
                ),
            ),
            (
                "broker stop",
                client.broker(
                    SoldrBrokerAction.STOP,
                    cwd=cwd,
                    env=child,
                    deadline_secs=120.0,
                    check=False,
                ),
            ),
        ):
            try:
                completed = await coro
            except (OSError, AsyncSoldrError) as exc:
                print(f"teardown {label} failed: {exc}", file=sys.stderr)
                continue
            if completed.returncode:
                print(
                    f"teardown {label} exited {completed.returncode}: "
                    f"{(completed.stderr or completed.stdout).strip()}",
                    file=sys.stderr,
                )

    asyncio.run(_stop())


def _exercise(
    soldr: Path,
    *,
    version: str,
    expected_channel: str,
    env: Mapping[str, str],
    repo_root: Path,
    state_root: Path,
) -> None:
    """Version, prepare and probe checks against the installed binary."""

    observed_version = installed_version(soldr, env=_env.child_env(env), cwd=repo_root)
    if observed_version != version:
        raise PublishedDylintSmokeError(
            f"published binary provenance mismatch: requested soldr=={version}, got {observed_version} at {soldr}"
        )

    client = AsyncSoldrClient(AsyncSoldrOptions(program=str(soldr), cwd=repo_root))
    child = _env.child_env(env)
    try:
        prepared = asyncio.run(
            client.dylint_prepare(cwd=repo_root, env=child, deadline_secs=900.0)
        )
    except AsyncSoldrError as exc:
        raise PublishedDylintSmokeError(str(exc)) from exc
    prepared_output = prepared.stdout + prepared.stderr
    if expected_channel not in prepared_output:
        raise PublishedDylintSmokeError(
            f"published soldr dylint prepare did not report authoritative channel {expected_channel}:\n{prepared_output}"
        )
    manifest = minimal_probe_manifest(state_root)
    request = _driver_probe_request(repo_root=repo_root, manifest=manifest)
    try:
        asyncio.run(
            client.dylint_run(
                request,
                cwd=repo_root,
                env=child,
            )
        )
    except AsyncSoldrError as exc:
        if exc.kind is AsyncSoldrErrorKind.TIMEOUT:
            raise PublishedDylintSmokeError(
                f"published Dylint probe timed out after {request.deadline_secs:g}s: {soldr} dylint"
            ) from exc
        raise PublishedDylintSmokeError(str(exc)) from exc
    print(
        f"published Dylint smoke passed: soldr {version}, channel {expected_channel}, binary {soldr}"
    )


class _CliArgs(NamedTuple):
    expected_version: str
    repo_root: Path
    venv: Path
    state_root: Path


def _parse_cli_args(
    parser: argparse.ArgumentParser, argv: list[str] | None
) -> _CliArgs:
    raw = parser.parse_args(argv)
    if (
        not isinstance(raw.expected_version, str)
        or not isinstance(raw.repo_root, Path)
        or not isinstance(raw.venv, Path)
        or not isinstance(raw.state_root, Path)
    ):
        raise ValueError("Invalid parsed command-line arguments")
    return _CliArgs(
        expected_version=raw.expected_version,
        repo_root=raw.repo_root,
        venv=raw.venv,
        state_root=raw.state_root,
    )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--expected-version",
        default="",
        help="exact PyPI version; empty monitors latest",
    )
    parser.add_argument("--repo-root", type=Path, default=REPO_ROOT)
    parser.add_argument("--venv", type=Path, default=Path(".published-dylint-venv"))
    parser.add_argument(
        "--state-root", type=Path, default=Path(".published-dylint-state")
    )
    args = _parse_cli_args(parser, argv)
    try:
        smoke(
            version=selected_version(args.expected_version),
            repo_root=args.repo_root.resolve(),
            venv=args.venv.resolve(),
            state_root=args.state_root.resolve(),
        )
    except (
        OSError,
        subprocess.SubprocessError,
        PublishedDylintSmokeError,
        RuntimeError,
    ) as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
