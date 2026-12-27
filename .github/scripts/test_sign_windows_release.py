"""Tests for the Azure Artifact Signing release step.

Signing itself needs Azure credentials and only runs in the release workflow;
these tests cover everything around it: the pinned jsign command line, the
structural signature check that fails the step on an unsigned PE, and the
wheel RECORD rewrite that keeps a re-signed wheel installable. PE images are
assembled with ``struct.pack`` so no binary fixture ships.
"""

from __future__ import annotations

import struct
import zipfile
from pathlib import Path

import pytest
from _script_loader import load_script_module

SCRIPT = Path(__file__).resolve().parent / "sign_windows_release.py"
sign = load_script_module(SCRIPT)

PUBLISHER = "Zachary Vorhies"


def make_pe(cert: bytes | None = None, *, pe32_plus: bool = True) -> bytes:
    """A minimal PE whose security directory points at ``cert`` (if any)."""
    pe_offset = 0x40
    image = bytearray(0x200)
    image[0:2] = b"MZ"
    struct.pack_into("<I", image, 0x3C, pe_offset)
    image[pe_offset : pe_offset + 4] = b"PE\0\0"
    optional = pe_offset + 24
    struct.pack_into("<H", image, optional, 0x20B if pe32_plus else 0x10B)
    if cert is not None:
        directories = optional + (112 if pe32_plus else 96)
        struct.pack_into("<II", image, directories + 4 * 8, len(image), len(cert))
        image += cert
    return bytes(image)


def win_certificate(payload: bytes) -> bytes:
    return struct.pack("<IHH", 8 + len(payload), 0x0200, 0x0002) + payload


SIGNED_PAYLOAD = b"\x30\x82" + PUBLISHER.encode() + sign.RFC3161_TIMESTAMP_OID


def test_unsigned_pe_is_rejected() -> None:
    assert "no Authenticode signature" in sign.signature_problem(make_pe(), PUBLISHER)


@pytest.mark.parametrize("pe32_plus", [True, False])
def test_timestamped_signature_by_publisher_passes(pe32_plus: bool) -> None:
    image = make_pe(win_certificate(SIGNED_PAYLOAD), pe32_plus=pe32_plus)
    assert sign.signature_problem(image, PUBLISHER) is None


def test_wrong_publisher_and_missing_timestamp_are_rejected() -> None:
    other = make_pe(win_certificate(b"CN=Someone Else" + sign.RFC3161_TIMESTAMP_OID))
    assert "publisher" in sign.signature_problem(other, PUBLISHER)
    untimed = make_pe(win_certificate(PUBLISHER.encode()))
    assert "timestamp" in sign.signature_problem(untimed, PUBLISHER)


def test_verify_package_dir_fails_on_any_unsigned_exe(tmp_path: Path) -> None:
    (tmp_path / "soldr.exe").write_bytes(make_pe(win_certificate(SIGNED_PAYLOAD)))
    (tmp_path / "crgx.exe").write_bytes(make_pe())
    (tmp_path / "soldr.pdb").write_bytes(b"not a PE")
    with pytest.raises(sign.SigningError, match="crgx.exe"):
        sign.verify_package_dir(tmp_path, PUBLISHER)


def test_verify_requires_at_least_one_pe(tmp_path: Path) -> None:
    with pytest.raises(sign.SigningError, match="no Windows PE"):
        sign.verify_package_dir(tmp_path, PUBLISHER)


def test_endpoint_and_publisher_normalisation() -> None:
    host = sign.endpoint_host("https://eus.codesigning.azure.net/")
    assert host == "eus.codesigning.azure.net"
    with pytest.raises(sign.SigningError):
        sign.endpoint_host("https://example.com/")
    dn = "CN=Zachary Vorhies, O=Zachary Vorhies, L=Berkeley, C=US"
    assert sign.publisher_common_name(dn) == PUBLISHER
    assert sign.publisher_common_name(PUBLISHER) == PUBLISHER


def test_jsign_command_keeps_the_token_off_argv() -> None:
    config = sign.SigningConfig("eus.codesigning.azure.net", "acct", "prof", PUBLISHER)
    command = sign.jsign_command(Path("jsign.jar"), config, [Path("a.exe")])
    assert command[command.index("--storetype") + 1] == "TRUSTEDSIGNING"
    assert command[command.index("--alias") + 1] == "acct/prof"
    assert command[command.index("--storepass") + 1] == f"env:{sign.TOKEN_ENV}"
    assert (
        command[command.index("--tsaurl") + 1] == "http://timestamp.acs.microsoft.com"
    )
    assert command[command.index("--alg") + 1] == "SHA-256"
    assert command[-1] == "a.exe"


def test_rebuilt_wheel_records_signed_bytes(tmp_path: Path) -> None:
    wheel = tmp_path / "soldr-1.0.0-py3-none-win_amd64.whl"
    exe = "soldr-1.0.0.data/scripts/soldr.exe"
    record = "soldr-1.0.0.dist-info/RECORD"
    unsigned = make_pe()
    with zipfile.ZipFile(wheel, "w", zipfile.ZIP_DEFLATED) as out:
        out.writestr(exe, unsigned)
        out.writestr("soldr/__init__.py", b"")
        out.writestr(
            record,
            f"{exe},{sign.record_hash(unsigned)},{len(unsigned)}\n"
            "soldr/__init__.py,sha256=47DEQpj8HBSa-_TImW-5JCeuQeRkm5NMpJWZG3hSuFU,0\n"
            f"{record},,\n",
        )
    signed = make_pe(win_certificate(SIGNED_PAYLOAD))

    sign.rebuild_wheel(wheel, {exe: signed})

    with zipfile.ZipFile(wheel) as archive:
        assert archive.read(exe) == signed
        assert archive.getinfo(exe).compress_type == zipfile.ZIP_DEFLATED
        rows = archive.read(record).decode().splitlines()
    assert rows[0] == f"{exe},{sign.record_hash(signed)},{len(signed)}"
    assert rows[1].startswith("soldr/__init__.py,sha256=47DEQ")
    assert rows[2] == f"{record},,"
    sign.verify_wheel(wheel, PUBLISHER)


def _truncated_optional_header_pe() -> bytes:
    """Valid MZ + PE\\0\\0 + PE32+ magic, but truncated before security directory."""
    pe_offset = 0x40
    optional = pe_offset + 24
    # Truncate right after the 2-byte optional-header magic (0x20B), before the
    # security data directory at optional + 112 + 4 * 8.
    image = bytearray(optional + 4)
    image[0:2] = b"MZ"
    struct.pack_into("<I", image, 0x3C, pe_offset)
    image[pe_offset : pe_offset + 4] = b"PE\0\0"
    struct.pack_into("<H", image, optional, 0x20B)
    return bytes(image)


def _truncated_before_optional_magic_pe() -> bytes:
    """Valid MZ + PE\\0\\0, truncated before the optional header magic."""
    pe_offset = 0x40
    image = bytearray(pe_offset + 12)
    image[0:2] = b"MZ"
    struct.pack_into("<I", image, 0x3C, pe_offset)
    image[pe_offset : pe_offset + 4] = b"PE\0\0"
    return bytes(image)


def test_malformed_pe_inputs_aggregate_all_bad_images_in_package_dir(
    tmp_path: Path,
) -> None:
    """RED -> GREEN (forge-ci/soldr#5459 Finding 2): missing MZ, truncated
    optional headers, and missing signatures must ALL be named in one report
    without raising raw struct.error or aborting on the first malformed file."""
    (tmp_path / "a_missing_mz.exe").write_bytes(b"NOT_A_PE_IMAGE_AT_ALL" * 8)
    (tmp_path / "b_trunc_opt.exe").write_bytes(_truncated_optional_header_pe())
    (tmp_path / "c_trunc_magic.dll").write_bytes(_truncated_before_optional_magic_pe())
    (tmp_path / "d_unsigned.exe").write_bytes(make_pe())
    (tmp_path / "e_good.exe").write_bytes(make_pe(win_certificate(SIGNED_PAYLOAD)))

    with pytest.raises(sign.SigningError) as exc_info:
        sign.verify_package_dir(tmp_path, PUBLISHER)

    message = str(exc_info.value)
    assert "a_missing_mz.exe" in message
    assert "b_trunc_opt.exe" in message
    assert "c_trunc_magic.dll" in message
    assert "d_unsigned.exe" in message
    assert "e_good.exe" not in message
    assert "missing-mz-header" in message
    assert "truncated-security-directory" in message
    assert "truncated-optional-header" in message
    assert "empty-security-directory" in message
    assert "rebuild" in message.lower()


def test_malformed_pe_inputs_inside_wheels_name_wheel_and_member_and_aggregate(
    tmp_path: Path,
) -> None:
    """Wheel verification must name both wheel and member for every bad PE
    across multiple wheels and never abort on the first malformed input."""
    wheel_a = tmp_path / "soldr-1.0.0-py3-none-win_amd64.whl"
    wheel_b = tmp_path / "soldr-1.0.0-py3-none-win_arm64.whl"
    with zipfile.ZipFile(wheel_a, "w") as zf:
        zf.writestr("soldr-1.0.0.data/scripts/missing_mz.exe", b"BAD_BYTES")
        zf.writestr(
            "soldr-1.0.0.data/scripts/truncated_opt.exe",
            _truncated_optional_header_pe(),
        )
        zf.writestr(
            "soldr-1.0.0.data/scripts/good.exe",
            make_pe(win_certificate(SIGNED_PAYLOAD)),
        )
    with zipfile.ZipFile(wheel_b, "w") as zf:
        zf.writestr("soldr-1.0.0.data/scripts/unsigned.exe", make_pe())

    with pytest.raises(sign.SigningError) as exc_info:
        sign.verify_wheels([wheel_a, wheel_b], PUBLISHER)

    message = str(exc_info.value)
    assert "soldr-1.0.0-py3-none-win_amd64.whl" in message
    assert "soldr-1.0.0.data/scripts/missing_mz.exe" in message
    assert "soldr-1.0.0.data/scripts/truncated_opt.exe" in message
    assert "soldr-1.0.0-py3-none-win_arm64.whl" in message
    assert "soldr-1.0.0.data/scripts/unsigned.exe" in message
    assert "good.exe" not in message
    assert "rebuild" in message.lower()


def test_cli_verify_never_logs_credentials_and_handles_truncated_pe(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, capsys
) -> None:
    """CLI verify must exit 1 with per-image diagnostics on malformed PEs and
    never leak signing credentials/tokens."""
    secret_token = "SUPER_SECRET_AZURE_TOKEN_DO_NOT_LOG_987654"
    monkeypatch.setenv("AZURE_SIGNING_ENDPOINT", "https://eus.codesigning.azure.net/")
    monkeypatch.setenv("AZURE_SIGNING_ACCOUNT", "acct")
    monkeypatch.setenv("AZURE_SIGNING_PROFILE", "prof")
    monkeypatch.setenv("AZURE_SIGN_PUBLISHER", PUBLISHER)
    monkeypatch.setenv(sign.TOKEN_ENV, secret_token)

    (tmp_path / "broken_mz.exe").write_bytes(b"NO_MZ")
    (tmp_path / "broken_hdr.exe").write_bytes(_truncated_optional_header_pe())
    (tmp_path / "unsigned.exe").write_bytes(make_pe())

    rc = sign.main(["verify", "--package-dir", str(tmp_path)])
    assert rc == 1
    captured = capsys.readouterr()
    combined = captured.out + captured.err
    assert "broken_mz.exe" in combined
    assert "broken_hdr.exe" in combined
    assert "unsigned.exe" in combined
    assert "rebuild" in combined.lower()
    assert secret_token not in combined


def _truncated_win_certificate_pe() -> bytes:
    """PE whose security directory points past EOF (truncated WIN_CERTIFICATE)."""
    pe_offset = 0x40
    image = bytearray(0x200)
    image[0:2] = b"MZ"
    struct.pack_into("<I", image, 0x3C, pe_offset)
    image[pe_offset : pe_offset + 4] = b"PE\0\0"
    optional = pe_offset + 24
    struct.pack_into("<H", image, optional, 0x20B)
    directories = optional + 112
    # Claim a 256-byte certificate starting at offset 0x1F0 (past 0x200 EOF).
    struct.pack_into("<II", image, directories + 4 * 8, 0x1F0, 256)
    return bytes(image)


def test_cli_verify_multiple_wheels_aggregates_bad_zip_and_truncated_cert(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, capsys
) -> None:
    monkeypatch.setenv("AZURE_SIGNING_ENDPOINT", "https://eus.codesigning.azure.net/")
    monkeypatch.setenv("AZURE_SIGNING_ACCOUNT", "acct")
    monkeypatch.setenv("AZURE_SIGNING_PROFILE", "prof")
    monkeypatch.setenv("AZURE_SIGN_PUBLISHER", PUBLISHER)

    wheel_good_zip_bad_pe = tmp_path / "soldr-1.0.0-py3-none-win_amd64.whl"
    with zipfile.ZipFile(wheel_good_zip_bad_pe, "w") as zf:
        zf.writestr(
            "soldr-1.0.0.data/scripts/trunc_cert.exe",
            _truncated_win_certificate_pe(),
        )
    wheel_bad_zip = tmp_path / "soldr-1.0.0-py3-none-win_arm64.whl"
    wheel_bad_zip.write_bytes(b"NOT_A_ZIP_ARCHIVE")

    rc = sign.main(
        [
            "verify",
            "--wheel",
            str(wheel_good_zip_bad_pe),
            str(wheel_bad_zip),
        ]
    )
    assert rc == 1
    err = capsys.readouterr().err
    assert "soldr-1.0.0-py3-none-win_amd64.whl" in err
    assert "soldr-1.0.0.data/scripts/trunc_cert.exe" in err
    assert "truncated-win-certificate" in err
    assert "soldr-1.0.0-py3-none-win_arm64.whl" in err
    assert "bad-wheel-archive" in err
    assert "rebuild" in err.lower()
