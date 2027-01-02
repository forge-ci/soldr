"""Tests for the extracted GitHub Release asset gate (soldr#2469)."""

from __future__ import annotations

from pathlib import Path
from typing import TYPE_CHECKING

from conftest import load_script_module

if TYPE_CHECKING:
    # Static names for annotations only; the runtime copy is `verify` below.
    import verify_github_release_assets as verify_types

ROOT = Path(__file__).parents[1]
verify = load_script_module(
    ROOT / ".github" / "scripts" / "verify_github_release_assets.py",
    "verify_github_release_assets",
)


def complete_release(
    tag: str = "v0.9.2", *, draft: bool = False, first_asset_size: int = 1
) -> verify_types.ReleaseData:
    """A `gh release view --json` document, in the shape `fetch_release` returns."""
    names = list(
        verify.RELEASE_COMPLETENESS.expected_github_assets(
            tag, verify.RELEASE_COMPLETENESS.included_triples()
        )
    )
    return {
        "isDraft": draft,
        "assets": [
            {"name": name, "size": first_asset_size if index == 0 else 1}
            for index, name in enumerate(names)
        ],
    }


def test_complete_published_release_passes() -> None:
    assert verify.verify_release_assets("v0.9.2", complete_release()) == []


def test_draft_and_missing_assets_are_named() -> None:
    failures = verify.verify_release_assets("v0.9.2", {"isDraft": True, "assets": []})
    assert failures[0] == "GitHub release v0.9.2 is still a draft"
    assert len(failures) == 20
    assert any("x86_64-unknown-linux-gnu.tar.zst" in item for item in failures)


def test_zero_sized_asset_is_rejected() -> None:
    release = complete_release(first_asset_size=0)
    failures = verify.verify_release_assets("v0.9.2", release)
    assert failures == [
        "GitHub release asset soldr-v0.9.2-x86_64-pc-windows-msvc.tar.zst "
        "has invalid size 0"
    ]


def test_main_reports_fixture_result(capsys) -> None:
    async def fake_fetch(_tag: str, _repo: str, /) -> verify_types.ReleaseData:
        return complete_release()

    assert (
        verify.main(["--version", "0.9.2", "--repo", "example/soldr"], fetch=fake_fetch)
        == 0
    )
    assert "v0.9.2 has 19 expected assets" in capsys.readouterr().out


def test_draft_mode_requires_a_complete_draft() -> None:
    """soldr#2469 4.2: verify the draft before it becomes immutable."""
    draft = complete_release(draft=True)
    assert verify.verify_release_assets("v0.9.2", draft, draft=True) == []
    published = complete_release()
    assert verify.verify_release_assets("v0.9.2", published, draft=True) == [
        "GitHub release v0.9.2 is not a draft"
    ]
    incomplete = {"isDraft": True, "assets": []}
    assert len(verify.verify_release_assets("v0.9.2", incomplete, draft=True)) == 19
