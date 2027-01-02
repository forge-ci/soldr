#!/usr/bin/env python3
"""Authenticode-sign the Windows release binaries through Azure Artifact Signing.

Both ``*-pc-windows-msvc`` release lanes cross-build on Linux runners, so the
signer is jsign (https://github.com/ebourg/jsign), a pure-Java Authenticode
implementation with a ``TRUSTEDSIGNING`` keystore for Azure Artifact Signing.
The jar is pinned by version and SHA-256 and refused on mismatch.

The workflow runs ``azure/login`` (OIDC, no client secret) first; this script
then asks the Azure CLI for a short-lived code-signing access token and hands
it to jsign through the environment, never on argv.

Two surfaces ship Windows executables and both are signed:

* ``--package-dir``: the staged archive contents. This must run before
  ``release_manifest.py`` so the manifest digests describe the signed bytes.
* ``--wheel``: the maturin wheel, which links its own ``soldr.exe``. Each PE
  member is signed in place and the wheel's ``RECORD`` is rewritten with the
  new digests and sizes.

Every signed file is then checked structurally (PE security directory holds a
PKCS#7 ``WIN_CERTIFICATE`` naming the expected publisher and carrying an
RFC 3161 timestamp); any unsigned PE fails the step. Native Windows smoke
(``ci/smoke_release_artifacts.py``) re-verifies the chain with
``Get-AuthenticodeSignature``.

Usage (CI):
    python3 .github/scripts/sign_windows_release.py sign --package-dir dist/package
    python3 .github/scripts/sign_windows_release.py sign --wheel dist/soldr-*.whl
    python3 .github/scripts/sign_windows_release.py verify --package-dir dist/package
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import argparse
import asyncio
import base64
import hashlib
import struct
import sys
import tempfile
import zipfile
from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import NamedTuple, NoReturn

# Ensure source-relative imports resolve under `python -I`.
_REPO_ROOT = Path(__file__).resolve().parents[2]
for _p in (Path(__file__).resolve().parent, _REPO_ROOT / "src", _REPO_ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))  # pyright: ignore[reportSysPathMutation]

from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncSigningClient,
    AsyncSigningError,
    AsyncSigningManifest,
    JsignSignRequest,
    SigningAccount,
    SigningEndpointHost,
    SigningProfile,
    SigningResourceUrl,
    SigningTokenEnvVar,
    TimestampUrl,
)
from network_client import (  # noqa: E402  # pylint: disable=wrong-import-position
    HttpClient,
    NetworkFailure,
    RetryPolicy,
)

import soldr._env as _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position

JSIGN_VERSION = "7.6"
JSIGN_URL = f"https://github.com/ebourg/jsign/releases/download/{JSIGN_VERSION}/jsign-{JSIGN_VERSION}.jar"
JSIGN_SHA256 = "6cf58aa080e7ff82656f320cff8d4a3bff30408df8766806dcba3740dd839fa5"
JSIGN_POLICY = RetryPolicy(timeout_secs=120, budget_secs=300)
HTTP = HttpClient()
DEFAULT_JSIGN_DIR = Path("target/jsign")

TIMESTAMP_URL = "http://timestamp.acs.microsoft.com"
CODESIGNING_RESOURCE = "https://codesigning.azure.net"
TOKEN_ENV = "SOLDR_AZURE_SIGNING_TOKEN"

PE_SUFFIXES = (".exe", ".dll", ".pyd")

# WIN_CERTIFICATE: wRevision 0x0200, wCertificateType WIN_CERT_TYPE_PKCS_SIGNED_DATA.
WIN_CERT_REVISION_2 = 0x0200
WIN_CERT_TYPE_PKCS_SIGNED_DATA = 0x0002
# DER of OID 1.3.6.1.4.1.311.3.3.1 (Microsoft RFC 3161 timestamp countersignature).
RFC3161_TIMESTAMP_OID = bytes.fromhex("060a2b060104018237030301")
SECURITY_DIRECTORY_INDEX = 4


class SigningError(RuntimeError):
    """A signing precondition or post-signing check failed."""


class CliMode(Enum):
    """CLI operation mode for `sign_windows_release.py`."""

    SIGN = "sign"
    VERIFY = "verify"


class PeFailureKind(Enum):
    """Typed category of Windows PE signing or parse verification failure."""

    MALFORMED_PE = "malformed-pe"
    MISSING_SIGNATURE = "missing-signature"
    INVALID_SIGNATURE = "invalid-signature"


class PeInvariant(Enum):
    """Specific PE structure or Authenticode invariant that failed (#5459)."""

    BAD_WHEEL_ARCHIVE = "bad-wheel-archive"
    MISSING_MZ_HEADER = "missing-mz-header"
    TRUNCATED_DOS_HEADER = "truncated-dos-header"
    TRUNCATED_PE_HEADER = "truncated-pe-header"
    MISSING_PE_SIGNATURE = "missing-pe-signature"
    TRUNCATED_OPTIONAL_HEADER = "truncated-optional-header"
    UNKNOWN_OPTIONAL_MAGIC = "unknown-optional-header-magic"
    TRUNCATED_SECURITY_DIRECTORY = "truncated-security-directory"
    TRUNCATED_WIN_CERTIFICATE = "truncated-win-certificate"
    EMPTY_SECURITY_DIRECTORY = "empty-security-directory"
    INVALID_WIN_CERTIFICATE_HEADER = "invalid-win-certificate-header"
    WRONG_PUBLISHER = "wrong-publisher"
    MISSING_RFC3161_TIMESTAMP = "missing-rfc3161-timestamp"


def _assert_never(value: NoReturn) -> NoReturn:
    raise AssertionError(f"unexpected value: {value!r}")


# stringly: edge
def parse_cli_mode(raw: str) -> CliMode:
    cleaned = raw.strip().lower()
    for member in CliMode:
        if member.value == cleaned:
            return member
    raise SigningError(f"unknown signing mode: {raw!r}")


# stringly: edge
def _invariant_wire(invariant: PeInvariant) -> str:
    return invariant.value


@dataclass(frozen=True)
class PeImage:
    """One Windows PE to verify: display name, bytes, and optional container/member."""

    name: str
    data: bytes
    artifact: str = ""
    member: str = ""


@dataclass(frozen=True)
class _PeParseResult:
    """Internal result of parsing a PE image's security directory."""

    blob: bytes | None
    failure_invariant: PeInvariant | None = None
    failure_detail: str = ""


@dataclass(frozen=True)
class ImageDiagnostic:
    """Typed per-image verification failure diagnostic (#5459)."""

    image_name: str
    artifact: str
    member: str
    kind: PeFailureKind
    invariant: PeInvariant
    detail: str
    remediation: str

    def format_line(self) -> str:
        if self.artifact and self.member and self.artifact != self.member:
            location = (
                f"{self.image_name} (artifact={self.artifact}, member={self.member})"
            )
        else:
            location = (
                f"{self.image_name} (executable={self.artifact or self.image_name})"
            )
        return (
            f"  {location}: [{_invariant_wire(self.invariant)}] "
            f"{self.detail}. Next: {self.remediation}"
        )


REBUILD_MALFORMED_REMEDIATION = (
    "Rebuild the malformed Windows artifact before retrying signing."
)


@dataclass(frozen=True)
class SigningConfig:
    """Azure Artifact Signing coordinates, read from the job environment."""

    endpoint_host: str
    account: str
    profile: str
    publisher: str


def endpoint_host(endpoint: str) -> str:
    """``https://eus.codesigning.azure.net/`` -> ``eus.codesigning.azure.net``."""
    host = endpoint.strip().removeprefix("https://").removeprefix("http://")
    host = host.split("/", 1)[0]
    if not host.endswith(".codesigning.azure.net"):
        raise SigningError(f"unexpected Artifact Signing endpoint: {endpoint!r}")
    return host


def _required_env(env: Mapping[str, str], name: str) -> str:
    value = env.get(name, "").strip()
    if not value:
        raise SigningError(f"{name} is not set (expected an org Actions secret)")
    return value


def config_from_env(env: Mapping[str, str]) -> SigningConfig:
    return SigningConfig(
        endpoint_host=endpoint_host(_required_env(env, "AZURE_SIGNING_ENDPOINT")),
        account=_required_env(env, "AZURE_SIGNING_ACCOUNT"),
        profile=_required_env(env, "AZURE_SIGNING_PROFILE"),
        publisher=publisher_common_name(_required_env(env, "AZURE_SIGN_PUBLISHER")),
    )


def publisher_common_name(publisher: str) -> str:
    """Accept either a bare name or a full subject DN (``CN=..., O=...``)."""
    for part in publisher.split(","):
        key, _, value = part.strip().partition("=")
        if key.strip().upper() == "CN" and value.strip():
            return value.strip().strip('"')
    return publisher.strip()


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def fetch_jsign(
    dest_dir: Path, *, expected_sha256: str = JSIGN_SHA256, http: HttpClient = HTTP
) -> Path:
    """Download the pinned jsign jar once and verify its SHA-256."""
    jar = dest_dir / f"jsign-{JSIGN_VERSION}.jar"
    if jar.is_file() and sha256_file(jar) == expected_sha256:
        return jar
    dest_dir.mkdir(parents=True, exist_ok=True)
    try:
        content = http.fetch(JSIGN_URL, policy=JSIGN_POLICY).body
    except NetworkFailure as exc:
        raise SigningError(f"cannot download jsign {JSIGN_VERSION}: {exc}") from exc
    actual = hashlib.sha256(content).hexdigest()
    if actual != expected_sha256:
        raise SigningError(
            f"jsign {JSIGN_VERSION} sha256 mismatch: got {actual}, pinned {expected_sha256}"
        )
    partial = jar.with_suffix(".partial")
    partial.write_bytes(content)
    partial.replace(jar)
    print(f"jsign {JSIGN_VERSION}: sha256 verified ({expected_sha256})")
    return jar


async def access_token_async(*, client: AsyncSigningClient | None = None) -> str:
    """Mint an Artifact Signing token from the ``azure/login`` session."""
    active = client or AsyncSigningClient()
    try:
        token_obj = await active.get_access_token(
            resource=SigningResourceUrl(CODESIGNING_RESOURCE)
        )
    except AsyncSigningError as exc:
        raise SigningError(str(exc)) from exc
    token = token_obj.secret_value()
    if _env.flag(EnvKey.GITHUB_ACTIONS):
        print(f"::add-mask::{token}", flush=True)
    return token


def access_token() -> str:
    """Synchronous wrapper for ``access_token_async``."""
    return asyncio.run(access_token_async())


def _jsign_request(
    jar: Path, config: SigningConfig, files: list[Path]
) -> JsignSignRequest:
    return JsignSignRequest(
        jar=jar,
        endpoint_host=SigningEndpointHost(config.endpoint_host),
        account=SigningAccount(config.account),
        profile=SigningProfile(config.profile),
        files=tuple(files),
        token_env=SigningTokenEnvVar(TOKEN_ENV),
        tsa_url=TimestampUrl(TIMESTAMP_URL),
    )


def jsign_command(jar: Path, config: SigningConfig, files: list[Path]) -> list[str]:
    return list(AsyncSigningManifest().render(_jsign_request(jar, config, files)).argv)


def is_pe_name(name: str) -> bool:
    return name.lower().endswith(PE_SUFFIXES)


def pe_files(directory: Path) -> list[Path]:
    return sorted(p for p in directory.rglob("*") if p.is_file() and is_pe_name(p.name))


def _parse_authenticode_blob(data: bytes) -> _PeParseResult:
    """Parse the PE's WIN_CERTIFICATE table without raising ``struct.error``."""
    if len(data) < 2 or data[:2] != b"MZ":
        return _PeParseResult(
            blob=None,
            failure_invariant=PeInvariant.MISSING_MZ_HEADER,
            failure_detail="not a PE image (missing MZ header)",
        )
    if len(data) < 0x40:
        return _PeParseResult(
            blob=None,
            failure_invariant=PeInvariant.TRUNCATED_DOS_HEADER,
            failure_detail=(
                f"truncated PE DOS header (need at least 64 bytes for e_lfanew, "
                f"got {len(data)})"
            ),
        )
    (pe_offset,) = struct.unpack_from("<I", data, 0x3C)
    if pe_offset + 4 > len(data):
        return _PeParseResult(
            blob=None,
            failure_invariant=PeInvariant.TRUNCATED_PE_HEADER,
            failure_detail=(
                f"truncated PE header (e_lfanew={pe_offset:#x} exceeds image "
                f"length {len(data)})"
            ),
        )
    if data[pe_offset : pe_offset + 4] != b"PE\0\0":
        return _PeParseResult(
            blob=None,
            failure_invariant=PeInvariant.MISSING_PE_SIGNATURE,
            failure_detail=(
                f"not a PE image (missing PE\\0\\0 signature at offset {pe_offset:#x})"
            ),
        )
    optional = pe_offset + 24
    if optional + 2 > len(data):
        return _PeParseResult(
            blob=None,
            failure_invariant=PeInvariant.TRUNCATED_OPTIONAL_HEADER,
            failure_detail=(
                f"truncated PE optional header (need magic at offset "
                f"{optional:#x}, image length {len(data)})"
            ),
        )
    (magic,) = struct.unpack_from("<H", data, optional)
    directories = {0x10B: optional + 96, 0x20B: optional + 112}.get(magic)
    if directories is None:
        return _PeParseResult(
            blob=None,
            failure_invariant=PeInvariant.UNKNOWN_OPTIONAL_MAGIC,
            failure_detail=f"unknown PE optional-header magic {magic:#x}",
        )
    entry = directories + SECURITY_DIRECTORY_INDEX * 8
    if entry + 8 > len(data):
        return _PeParseResult(
            blob=None,
            failure_invariant=PeInvariant.TRUNCATED_SECURITY_DIRECTORY,
            failure_detail=(
                f"truncated PE optional header security directory (need bytes "
                f"{entry:#x}..{entry + 8:#x}, image length {len(data)})"
            ),
        )
    offset, size = struct.unpack_from("<II", data, entry)
    if offset == 0 or size == 0:
        return _PeParseResult(blob=None)
    if offset + size > len(data):
        return _PeParseResult(
            blob=None,
            failure_invariant=PeInvariant.TRUNCATED_WIN_CERTIFICATE,
            failure_detail=(
                f"truncated WIN_CERTIFICATE table (offset={offset:#x}, "
                f"size={size}, image length {len(data)})"
            ),
        )
    return _PeParseResult(blob=data[offset : offset + size])


def authenticode_blob(data: bytes) -> bytes | None:
    """Return the PE's WIN_CERTIFICATE table, or None when it has none."""
    parsed = _parse_authenticode_blob(data)
    if parsed.failure_invariant is not None:
        raise SigningError(parsed.failure_detail)
    return parsed.blob


@dataclass(frozen=True)
class _ImageLocation:
    """Resolved artifact/container name and member path for one PE image."""

    artifact: str
    member: str


def _resolve_image_location(image: PeImage) -> _ImageLocation:
    if image.artifact or image.member:
        return _ImageLocation(
            artifact=image.artifact or image.name, member=image.member
        )
    if "!" in image.name:
        artifact, _, member = image.name.partition("!")
        return _ImageLocation(artifact=artifact, member=member)
    return _ImageLocation(artifact=image.name, member="")


def diagnose_image(image: PeImage, publisher: str) -> ImageDiagnostic | None:
    """Inspect one Windows PE and return a typed diagnostic on any failure (#5459)."""
    location = _resolve_image_location(image)
    artifact = location.artifact
    member = location.member
    parsed = _parse_authenticode_blob(image.data)
    if parsed.failure_invariant is not None:
        return ImageDiagnostic(
            image_name=image.name,
            artifact=artifact,
            member=member,
            kind=PeFailureKind.MALFORMED_PE,
            invariant=parsed.failure_invariant,
            detail=parsed.failure_detail,
            remediation=REBUILD_MALFORMED_REMEDIATION,
        )
    blob = parsed.blob
    if blob is None or len(blob) < 8:
        return ImageDiagnostic(
            image_name=image.name,
            artifact=artifact,
            member=member,
            kind=PeFailureKind.MISSING_SIGNATURE,
            invariant=PeInvariant.EMPTY_SECURITY_DIRECTORY,
            detail="no Authenticode signature (empty PE security directory)",
            remediation=(
                "Sign the Windows artifact with Azure Artifact Signing and "
                "re-verify before publishing."
            ),
        )
    _length, revision, cert_type = struct.unpack_from("<IHH", blob, 0)
    if revision != WIN_CERT_REVISION_2 or cert_type != WIN_CERT_TYPE_PKCS_SIGNED_DATA:
        return ImageDiagnostic(
            image_name=image.name,
            artifact=artifact,
            member=member,
            kind=PeFailureKind.INVALID_SIGNATURE,
            invariant=PeInvariant.INVALID_WIN_CERTIFICATE_HEADER,
            detail=(
                f"unexpected WIN_CERTIFICATE revision/type {revision:#x}/{cert_type:#x}"
            ),
            remediation=REBUILD_MALFORMED_REMEDIATION,
        )
    if publisher.encode("utf-8") not in blob:
        return ImageDiagnostic(
            image_name=image.name,
            artifact=artifact,
            member=member,
            kind=PeFailureKind.INVALID_SIGNATURE,
            invariant=PeInvariant.WRONG_PUBLISHER,
            detail=f"signature does not name publisher {publisher!r}",
            remediation=(
                "Re-sign the Windows artifact with the expected Azure Artifact "
                "Signing publisher profile."
            ),
        )
    if RFC3161_TIMESTAMP_OID not in blob:
        return ImageDiagnostic(
            image_name=image.name,
            artifact=artifact,
            member=member,
            kind=PeFailureKind.INVALID_SIGNATURE,
            invariant=PeInvariant.MISSING_RFC3161_TIMESTAMP,
            detail="signature carries no RFC 3161 timestamp",
            remediation=(
                "Re-sign the Windows artifact with RFC 3161 timestamping enabled."
            ),
        )
    return None


def signature_problem(data: bytes, publisher: str) -> str | None:
    """Describe why ``data`` is malformed or lacks a timestamped signature by ``publisher``."""
    diag = diagnose_image(PeImage(name="<bytes>", data=data), publisher)
    if diag is None:
        return None
    return (
        f"[{_invariant_wire(diag.invariant)}] {diag.detail}. Next: {diag.remediation}"
    )


def collect_diagnostics(
    named: Sequence[PeImage], publisher: str
) -> tuple[ImageDiagnostic, ...]:
    """Verify every PE image and return all diagnostics without early abort."""
    diagnostics: list[ImageDiagnostic] = []
    for image in named:
        diag = diagnose_image(image, publisher)
        if diag is not None:
            diagnostics.append(diag)
    return tuple(diagnostics)


def verify_paths(named: Sequence[PeImage], publisher: str) -> None:
    if not named:
        raise SigningError("no Windows PE files found to verify")
    diagnostics: list[ImageDiagnostic] = []
    for image in named:
        diag = diagnose_image(image, publisher)
        if diag is not None:
            diagnostics.append(diag)
        else:
            print(f"signed: {image.name}")
    if diagnostics:
        lines = "\n".join(diag.format_line() for diag in diagnostics)
        raise SigningError(
            f"Windows release binary verification failed "
            f"({len(diagnostics)}/{len(named)} image(s) failed):\n{lines}"
        )


def verify_package_dir(package_dir: Path, publisher: str) -> None:
    verify_paths(
        [
            PeImage(
                name=str(p),
                data=p.read_bytes(),
                artifact=str(p),
                member=p.relative_to(package_dir).as_posix(),
            )
            for p in pe_files(package_dir)
        ],
        publisher,
    )


def verify_wheels(wheels: Sequence[Path], publisher: str) -> None:
    """Verify all PE members across one or more wheels, aggregating every failure."""
    named: list[PeImage] = []
    archive_diagnostics: list[ImageDiagnostic] = []
    for wheel in wheels:
        try:
            with zipfile.ZipFile(wheel) as archive:
                for info in archive.infolist():
                    if is_pe_name(info.filename):
                        named.append(
                            PeImage(
                                name=f"{wheel.name}!{info.filename}",
                                data=archive.read(info),
                                artifact=wheel.name,
                                member=info.filename,
                            )
                        )
        except zipfile.BadZipFile as exc:
            archive_diagnostics.append(
                ImageDiagnostic(
                    image_name=wheel.name,
                    artifact=wheel.name,
                    member="",
                    kind=PeFailureKind.MALFORMED_PE,
                    invariant=PeInvariant.BAD_WHEEL_ARCHIVE,
                    detail=f"malformed wheel zip archive ({exc})",
                    remediation=REBUILD_MALFORMED_REMEDIATION,
                )
            )
    if not named and not archive_diagnostics:
        raise SigningError("no Windows PE files found to verify")
    diagnostics: list[ImageDiagnostic] = list(archive_diagnostics)
    for image in named:
        diag = diagnose_image(image, publisher)
        if diag is not None:
            diagnostics.append(diag)
        else:
            print(f"signed: {image.name}")
    if diagnostics:
        total = len(named) + len(archive_diagnostics)
        lines = "\n".join(diag.format_line() for diag in diagnostics)
        raise SigningError(
            f"Windows release binary verification failed "
            f"({len(diagnostics)}/{total} image(s) failed):\n{lines}"
        )


def verify_wheel(wheel: Path, publisher: str) -> None:
    verify_wheels((wheel,), publisher)


def record_hash(data: bytes) -> str:
    digest = base64.urlsafe_b64encode(hashlib.sha256(data).digest()).rstrip(b"=")
    return "sha256=" + digest.decode("ascii")


def rewrite_record(record: str, replaced: Mapping[str, bytes]) -> str:
    """Update RECORD rows for every member whose bytes changed."""
    lines: list[str] = []
    for line in record.splitlines():
        path = line.rsplit(",", 2)[0] if line.count(",") >= 2 else line
        if path in replaced:
            data = replaced[path]
            line = f"{path},{record_hash(data)},{len(data)}"
        lines.append(line)
    return "\n".join(lines) + "\n"


def rebuild_wheel(wheel: Path, replaced: Mapping[str, bytes]) -> None:
    """Rewrite ``wheel`` with ``replaced`` member bytes and a matching RECORD."""
    rebuilt = wheel.with_suffix(".signing")
    with zipfile.ZipFile(wheel) as source, zipfile.ZipFile(rebuilt, "w") as out:
        for info in source.infolist():
            data = replaced.get(info.filename)
            if data is None:
                data = source.read(info)
                if info.filename.endswith(".dist-info/RECORD"):
                    data = rewrite_record(data.decode("utf-8"), replaced).encode()
            out.writestr(info, data, compress_type=info.compress_type)
    rebuilt.replace(wheel)


async def run_jsign_async(
    jar: Path,
    config: SigningConfig,
    files: list[Path],
    token: str,
    *,
    client: AsyncSigningClient | None = None,
) -> None:
    if not files:
        raise SigningError("no Windows PE files found to sign")
    active = client or AsyncSigningClient()
    print(f"jsign: signing {len(files)} file(s) with {config.account}/{config.profile}")
    try:
        await active.sign_files(
            _jsign_request(jar, config, files),
            token=token,
            env=_env.snapshot(),
        )
    except AsyncSigningError as exc:
        raise SigningError(str(exc)) from exc


def run_jsign(jar: Path, config: SigningConfig, files: list[Path], token: str) -> None:
    asyncio.run(run_jsign_async(jar, config, files, token))


async def sign_wheel_async(
    jar: Path,
    config: SigningConfig,
    wheel: Path,
    token: str,
    *,
    client: AsyncSigningClient | None = None,
) -> None:
    with tempfile.TemporaryDirectory(prefix="soldr-wheel-sign-") as tmp:
        staging = Path(tmp)
        members: dict[str, Path] = {}
        with zipfile.ZipFile(wheel) as archive:
            for index, info in enumerate(archive.infolist()):
                if is_pe_name(info.filename):
                    local = staging / f"{index}-{Path(info.filename).name}"
                    local.write_bytes(archive.read(info))
                    members[info.filename] = local
        await run_jsign_async(jar, config, list(members.values()), token, client=client)
        rebuild_wheel(wheel, {name: p.read_bytes() for name, p in members.items()})


def sign_wheel(jar: Path, config: SigningConfig, wheel: Path, token: str) -> None:
    asyncio.run(sign_wheel_async(jar, config, wheel, token))


async def _sign_surface_async(
    jar: Path,
    config: SigningConfig,
    package_dir: Path | None,
    wheels: Sequence[Path] | None,
) -> None:
    client = AsyncSigningClient()
    token = await access_token_async(client=client)
    if package_dir is not None:
        await run_jsign_async(jar, config, pe_files(package_dir), token, client=client)
    elif wheels is not None:
        for wheel in wheels:
            await sign_wheel_async(jar, config, wheel, token, client=client)


class _CliArgs(NamedTuple):
    mode: CliMode
    package_dir: Path | None
    wheel: list[Path] | None
    jsign_dir: Path


def parse_cli_args(parser: argparse.ArgumentParser, argv: list[str] | None) -> _CliArgs:
    raw = parser.parse_args(argv)
    return _CliArgs(
        mode=parse_cli_mode(raw.mode),
        package_dir=raw.package_dir,
        wheel=raw.wheel,
        jsign_dir=raw.jsign_dir,
    )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=(__doc__ or "").splitlines()[0])
    parser.add_argument("mode", choices=("sign", "verify"))
    surface = parser.add_mutually_exclusive_group(required=True)
    surface.add_argument("--package-dir", type=Path)
    surface.add_argument("--wheel", type=Path, nargs="+")
    parser.add_argument("--jsign-dir", type=Path, default=DEFAULT_JSIGN_DIR)
    args = parse_cli_args(parser, argv)

    try:
        mode = args.mode
        config = config_from_env(_env.snapshot())
        match mode:
            case CliMode.SIGN:
                jar = fetch_jsign(args.jsign_dir)
                asyncio.run(
                    _sign_surface_async(jar, config, args.package_dir, args.wheel)
                )
            case CliMode.VERIFY:
                pass
            case _:
                _assert_never(mode)
        if args.package_dir is not None:
            verify_package_dir(args.package_dir, config.publisher)
        else:
            assert args.wheel is not None
            verify_wheels(args.wheel, config.publisher)
    except SigningError as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
