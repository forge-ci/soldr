"""ATTR-001: attribute access through a string is illegal (soldr#6018)."""

from __future__ import annotations

import asyncio
import json
from pathlib import Path

import pytest
from conftest import commit_all, git, load_script_module

ROOT = Path(__file__).resolve().parents[1]
lint = load_script_module(
    ROOT / ".github" / "scripts" / "dynamic_attribute_lint.py", "dynamic_attribute_lint"
)
Access, Entry, Site = lint.Access, lint.Entry, lint.Site
SAMPLES = json.loads(
    (ROOT / "tests/fixtures/dynamic_attribute_samples.json").read_text("utf-8")
)


@pytest.mark.parametrize("sample", SAMPLES["bad"], ids=lambda s: s["source"])
def test_each_bad_sample_is_one_use(sample: dict[str, str]) -> None:
    found = [site.access for site in lint.find_sites(sample["source"])]
    assert found == [Access(sample["form"])]


@pytest.mark.parametrize("sample", SAMPLES["good"], ids=lambda s: s["source"])
def test_good_samples_are_allowed(sample: dict[str, str]) -> None:
    assert lint.find_sites(sample["source"]) == []


def test_each_form_has_a_sample_and_an_alias() -> None:
    forms = [sample["form"] for sample in SAMPLES["bad"]]
    assert all(forms.count(access.value) >= 2 for access in Access)


def test_a_new_use_fails_and_names_the_fix() -> None:
    [problem] = lint.check({"a.py": [Site(3, Access.GETATTR)]}, ())
    assert problem.startswith("a.py:3: ATTR-001 `getattr` is illegal. Fix: ")


def test_a_frozen_count_must_match_exactly() -> None:
    sites = {"a.py": [Site(1, Access.GETATTR), Site(2, Access.GETATTR)]}
    assert len(lint.check(sites, [Entry("a.py", Access.GETATTR, 1)])) == 2
    assert lint.check(sites, [Entry("a.py", Access.GETATTR, 2)]) == []
    assert len(lint.check(sites, [Entry("a.py", Access.GETATTR, 3)])) == 1
    assert len(lint.check({}, [Entry("gone.py", Access.GETATTR, 1)])) == 1


def test_shrink_never_raises_a_count() -> None:
    frozen = [Entry("a.py", Access.GETATTR, 2), Entry("b.py", Access.SETATTR, 1)]
    found = [Entry("a.py", Access.GETATTR, 5), Entry("c.py", Access.GETATTR, 1)]
    assert lint.shrink(frozen, found) == (Entry("a.py", Access.GETATTR, 2),)


def test_the_baseline_survives_a_round_trip() -> None:
    text = (ROOT / lint.BASELINE).read_text("utf-8")
    assert lint.render_baseline(lint.parse_baseline(text)) == text


def test_a_file_that_cannot_be_parsed_is_named() -> None:
    with pytest.raises(SyntaxError) as caught:
        lint.find_sites("getattr(", "broken.py")
    assert caught.value.filename == "broken.py"


# --- The whole check in a real repository -----------------------------------


class Repo:
    """A repository whose `a.py` uses `getattr`, with that use frozen."""

    def __init__(self, root: Path) -> None:
        self.root = root
        self.write(lint.LINT, "")
        self.use_getattr(1)
        self.freeze(1)
        self.commit()
        git(root, "checkout", "-q", "-b", "topic")

    def write(self, rel: str, text: str) -> None:
        path = self.root / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text, encoding="utf-8")

    def use_getattr(self, times: int, rel: str = "a.py") -> None:
        self.write(rel, "getattr(x, 'a')\n" * times)

    def freeze(self, times: int, rel: str = "a.py") -> None:
        entries = [Entry(rel, Access.GETATTR, times)]
        self.write(lint.BASELINE, lint.render_baseline(entries))

    def commit(self) -> None:
        commit_all(self.root, "change")

    def problems(self, base: str = "main", *, shrink: bool = False) -> tuple[str, ...]:
        options = lint.Options(shrink=shrink, base_ref=base, paths=())
        return asyncio.run(lint.check_tree(self.root, options)).problems


@pytest.fixture
def tree(repo: Path) -> Repo:
    return Repo(repo)


def test_an_unchanged_branch_passes(tree: Repo) -> None:
    assert tree.problems() == ()


def test_raising_the_baseline_by_hand_fails(tree: Repo) -> None:
    tree.use_getattr(2)
    tree.freeze(2)
    assert tree.problems(base="") == ()
    [problem] = tree.problems()
    assert "allows 2 `getattr` in a.py, the base allows 1" in problem


def test_a_rename_may_move_its_count(tree: Repo) -> None:
    (tree.root / "a.py").rename(tree.root / "b.py")
    tree.freeze(1, "b.py")
    tree.commit()
    assert tree.problems() == ()


def test_a_rename_may_not_add_to_its_count(tree: Repo) -> None:
    tree.write("a.py", "x = 1\n" * 20 + "getattr(x, 'a')\n")
    tree.commit()
    git(tree.root, "branch", "-q", "long")
    git(tree.root, "mv", "a.py", "b.py")
    tree.write("b.py", "x = 1\n" * 20 + "getattr(x, 'a')\n" * 2)
    tree.freeze(2, "b.py")
    [problem] = tree.problems("long")
    assert "allows 2 `getattr` in b.py, the base allows 1" in problem


@pytest.mark.parametrize("commit", [True, False])
def test_a_count_may_not_move_to_another_file(tree: Repo, commit: bool) -> None:
    """The total stays the same, and both files match the baseline exactly."""
    tree.write("a.py", "x = 1\n")
    tree.use_getattr(1, "b.py")
    tree.freeze(1, "b.py")
    git(tree.root, "add", ".")
    if commit:
        tree.commit()
    assert tree.problems(base="") == ()
    [problem] = tree.problems()
    assert "allows 1 `getattr` in b.py, the base allows 0" in problem


def test_a_split_file_does_not_take_its_count_along(tree: Repo) -> None:
    body = "".join(f"x{n} = {n}\n" for n in range(40))
    tree.write("a.py", body + "getattr(x, 'a')\n")
    tree.commit()
    git(tree.root, "branch", "-q", "whole")
    tree.write("a.py", body)
    tree.write("part.py", body[: len(body) // 2] + "\ngetattr(x, 'a')\n")
    tree.freeze(1, "part.py")
    tree.commit()
    [problem] = tree.problems("whole")
    assert "in part.py, the base allows 0" in problem


def test_shrink_lowers_the_file_on_disk(tree: Repo) -> None:
    tree.use_getattr(0)
    assert len(tree.problems()) == 1
    assert tree.problems(shrink=True) == ()
    assert json.loads((tree.root / lint.BASELINE).read_text("utf-8")) == {}


def test_uses_removed_on_main_do_not_fail_an_older_branch(tree: Repo) -> None:
    tree.write("other.txt", "work")
    tree.commit()
    git(tree.root, "checkout", "-q", "main")
    tree.use_getattr(0)
    tree.write(lint.BASELINE, "{}\n")
    tree.commit()
    git(tree.root, "checkout", "-q", "topic")
    assert tree.problems() == ()


def test_the_branch_that_adds_the_lint_has_nothing_to_compare_with(tree: Repo) -> None:
    git(tree.root, "rm", "-q", lint.LINT, lint.BASELINE)
    tree.commit()
    git(tree.root, "branch", "-q", "before")
    tree.write(lint.LINT, "")
    tree.freeze(1)
    tree.commit()
    assert tree.problems("before") == ()


def test_a_deleted_baseline_cannot_come_back(tree: Repo) -> None:
    tree.use_getattr(0)
    (tree.root / lint.BASELINE).unlink()
    tree.commit()
    git(tree.root, "branch", "-q", "zero")
    assert tree.problems("zero") == ()
    tree.use_getattr(1)
    tree.freeze(1)
    tree.commit()
    assert len(tree.problems("zero")) == 1


def test_a_base_that_cannot_be_read_is_not_a_pass(tree: Repo) -> None:
    with pytest.raises(lint.BaseRefError, match="no-such-branch"):
        tree.problems("no-such-branch")
