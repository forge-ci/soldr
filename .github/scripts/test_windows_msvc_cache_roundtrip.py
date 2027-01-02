from __future__ import annotations

from pathlib import Path

from _script_loader import load_script_module

SCRIPT = Path(__file__).with_name("windows_msvc_cache_roundtrip.py")
roundtrip = load_script_module(SCRIPT, "windows_msvc_cache_roundtrip")


def test_build_roundtrip_requires_missing_pe_to_be_restored(
    tmp_path: Path, monkeypatch
) -> None:
    monkeypatch.chdir(tmp_path)
    target = "x86_64-pc-windows-msvc"
    profile = "ci-nextest"
    artifact = tmp_path / "target" / target / profile / "soldr.exe"
    artifact.parent.mkdir(parents=True)
    artifact.write_bytes(b"MZcold")
    commands: list[list[str]] = []

    def fake_clean(*, target: str, profile: str) -> None:
        artifact.unlink()

    def fake_run(command: list[str]) -> None:
        commands.append(command)
        assert "--no-cache" not in command
        artifact.write_bytes(b"MZwarm")

    from _tools import AsyncSoldrManifest, SoldrCliRequest

    def fake_soldr(request: SoldrCliRequest) -> None:
        fake_run(list(AsyncSoldrManifest().render(request).argv))

    roundtrip.build_roundtrip(
        target=target, profile=profile, clean=fake_clean, run=fake_soldr
    )

    assert artifact.read_bytes() == b"MZwarm"
    assert commands == [
        [
            "soldr",
            "build",
            "--profile",
            profile,
            "--target",
            target,
            "--package",
            "soldr-cli",
            "--bin",
            "soldr",
        ]
    ]


def test_archive_roundtrip_rebuilds_without_bypass_and_preserves_cli(
    tmp_path: Path, monkeypatch
) -> None:
    monkeypatch.chdir(tmp_path)
    target = "aarch64-pc-windows-msvc"
    profile = "ci-nextest"
    artifact = tmp_path / "target" / target / profile / "soldr.exe"
    artifact.parent.mkdir(parents=True)
    artifact.write_bytes(b"MZvalidated-cli")
    archive = tmp_path / "dist" / "windows-tests.tar.zst"
    archive.parent.mkdir()
    archive.write_bytes(b"cold archive")
    commands: list[list[str]] = []

    def fake_clean(*, target: str, profile: str) -> None:
        artifact.unlink()

    def fake_run(command: list[str]) -> None:
        commands.append(command)
        assert "--no-cache" not in command
        archive.write_bytes(b"warm archive")

    from _tools import AsyncSoldrManifest, SoldrCliRequest

    def fake_soldr(request: SoldrCliRequest) -> None:
        fake_run(list(AsyncSoldrManifest().render(request).argv))

    roundtrip.archive_roundtrip(
        target=target,
        profile=profile,
        archive=archive.relative_to(tmp_path),
        clean=fake_clean,
        run=fake_soldr,
        list_members=lambda path: ["test.exe"],
    )

    assert artifact.read_bytes() == b"MZvalidated-cli"
    assert len(commands) == 1
    # soldr-lint-ci: allow canonical-cargo-invocation -- asserts the argv prefix of a faked call; runs no cargo
    assert commands[0][:4] == ["soldr", "cargo", "nextest", "archive"]
    assert "-E" not in commands[0]
    assert "--filter-expr" not in commands[0]
