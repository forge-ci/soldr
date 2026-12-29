"""RED -> GREEN contract tests for typed Python Git & GitHub clients (#5513, #5524)."""

from __future__ import annotations

import ast
import json
import subprocess
import sys
from dataclasses import dataclass
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[1]
for _p in (ROOT / "src", ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))

from _tools import (  # noqa: E402
    TOOL_REGISTRY,
    CommitId,
    DiffFilter,
    DiffHead,
    DiffRevision,
    DiffStatusKind,
    DiffWorktree,
    GhOptions,
    GitClient,
    GitError,
    GitErrorKind,
    GitHubError,
    GitHubErrorKind,
    GitHubManifest,
    GitHubMutationClient,
    GitHubReadClient,
    GitManifest,
    GitMutationClient,
    GitOptions,
    GitRef,
    GitRemoteClient,
    HeadState,
    InvocationPlan,
    IssueNumber,
    IssueStateFilter,
    LsFilesScope,
    OptionalLocks,
    PathGlob,
    ProbeDeadline,
    ProcessOutput,
    RefSpec,
    ReleaseJsonField,
    RemoteName,
    RepoRelPath,
    RepositoryTrust,
    RepoSlug,
    Revision,
    RunAttempt,
    RunConclusion,
    RunId,
    RunStatus,
    TagName,
    ToolId,
    WorkflowEventFilter,
    WorkflowFile,
    WorkflowInput,
    WorktreeState,
    from_completed_process_runner,
    redact_sensitive,
)
from _tools._path_utils import format_git_safe_directory_path  # noqa: E402
from _tools.git_manifest import (  # noqa: E402
    AmendCommitMessageRequest,
    CatFileBatchRequest,
    CommitMetadataRequest,
    DiffNamesRequest,
    DiffNameStatusRequest,
    FetchRefRequest,
    GitConfigKey,
    GrepFilesWithMatchesRequest,
    IsAncestorRequest,
    LsFilesRequest,
    LsRemoteTagRequest,
    MergeBaseRequest,
    RevParseGitDirRequest,
    RevParseRequest,
    RevParseVerifyCommitRequest,
    RevParseVerifyRequest,
    SetConfigRequest,
    ShowBlobRequest,
    StagePathsRequest,
    SymbolicRefRequest,
    WorktreeStatusRequest,
)
from _tools.github_manifest import (  # noqa: E402
    ApiGetFileContentsRequest,
    ApiGetRunRequest,
    ApiGetTagRefRequest,
    ApiListRepoRunsRequest,
    ApiListRunAttemptJobsRequest,
    CloseIssueRequest,
    CommentIssueRequest,
    CreateIssueRequest,
    CreateReleaseRequest,
    CreateTagRefRequest,
    DispatchWorkflowRequest,
    ListIssuesRequest,
    ListWorkflowRunsRequest,
    PublishReleaseRequest,
    UploadReleaseAssetsRequest,
    ViewReleaseRequest,
    ViewRunJobsRequest,
)

from soldr._process import run_captured  # noqa: E402

SHA_A = "a" * 40
SHA_B = "b" * 40


# ---------------------------------------------------------------------------
# Validated value types (parse at the edge)
# ---------------------------------------------------------------------------


def test_git_value_types_reject_flag_injection_and_malformed_inputs() -> None:
    for bad in ("", "--help", "-n", "a b", "bad\x00ref", "line\nbreak"):
        with pytest.raises(ValueError):
            Revision(bad)
        with pytest.raises(ValueError):
            RemoteName(bad)
        with pytest.raises(ValueError):
            TagName(bad)
        with pytest.raises(ValueError):
            RefSpec(bad)
    for bad_oid in ("", "abc", "g" * 40, "a" * 39, "a" * 41):
        with pytest.raises(ValueError):
            CommitId(bad_oid)
    assert CommitId("A" * 40).value == SHA_A
    with pytest.raises(ValueError):
        RepoRelPath("-file")
    with pytest.raises(ValueError):
        RepoRelPath("bad\x00path")
    with pytest.raises(ValueError):
        PathGlob("--all")


def test_github_value_types_validate_repo_ids_and_workflow_names() -> None:
    slug = RepoSlug.parse("forge-ci/soldr")
    assert (slug.owner, slug.name, slug.full_name()) == (
        "forge-ci",
        "soldr",
        "forge-ci/soldr",
    )
    for bad_slug in ("", "no-slash", "a/b/c", "-bad/repo", "owner/bad repo", "../evil"):
        with pytest.raises(ValueError):
            RepoSlug.parse(bad_slug)
    for bad_num in (0, -1, True, False):
        with pytest.raises(ValueError):
            RunId(bad_num)  # type: ignore[arg-type]
        with pytest.raises(ValueError):
            RunAttempt(bad_num)  # type: ignore[arg-type]
        with pytest.raises(ValueError):
            IssueNumber(bad_num)  # type: ignore[arg-type]
    with pytest.raises(ValueError):
        WorkflowFile("../evil.yml")
    with pytest.raises(ValueError):
        WorkflowInput("bad-key=1", "x")
    with pytest.raises(ValueError):
        GitRef("--ref")
    with pytest.raises(ValueError):
        GhOptions(repo=slug, timeout=0.0)


# ---------------------------------------------------------------------------
# Git manifest rendering snapshots (pure request -> InvocationPlan)
# ---------------------------------------------------------------------------


def test_git_manifest_workspace_trust_uses_exact_canonical_path_never_wildcard(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    spaced = tmp_path / "repo with spaces"
    spaced.mkdir()

    def _boom(self: Path, strict: bool = False) -> Path:
        del self, strict
        raise AssertionError("Path.resolve() must be deferred out of GitManifest")

    monkeypatch.setattr(Path, "resolve", _boom)
    manifest = GitManifest(
        spaced,
        GitOptions(
            trust=RepositoryTrust.WORKSPACE,
            locks=OptionalLocks.DISABLED,
            deadline=ProbeDeadline.ATTESTATION,
        ),
    )
    plan = manifest.render(WorktreeStatusRequest())
    assert plan.tool is ToolId.GIT
    assert plan.cwd == spaced
    assert plan.timeout == 10.0
    assert plan.deferred_trust_root == spaced
    assert plan.trust_arg_index == 2
    assert plan.argv == (
        "git",
        "-c",
        f"safe.directory={format_git_safe_directory_path(spaced)}",
        "--no-optional-locks",
        "status",
        "--porcelain",
    )
    assert "safe.directory=*" not in plan.argv

    # Windows verbatim / UNC / drive paths normalize to forward slashes while POSIX `\` is preserved.
    assert (
        format_git_safe_directory_path(r"\\?\C:\Users\runner\repo")
        == "C:/Users/runner/repo"
    )
    assert (
        format_git_safe_directory_path(r"\\?\UNC\server\share\repo")
        == "//server/share/repo"
    )
    assert (
        format_git_safe_directory_path(r"C:\Users\runner\repo")
        == "C:/Users/runner/repo"
    )
    assert (
        format_git_safe_directory_path(r"\\server\share\repo") == "//server/share/repo"
    )
    assert (
        format_git_safe_directory_path(r"/home/runner/dir\with\backslash")
        == r"/home/runner/dir\with\backslash"
    )


def test_git_manifest_default_trust_and_requests_render_exact_argv(
    tmp_path: Path,
) -> None:
    manifest = GitManifest(
        tmp_path,
        GitOptions(
            trust=RepositoryTrust.GIT_DEFAULT,
            locks=OptionalLocks.GIT_DEFAULT,
            deadline=ProbeDeadline.STANDARD,
        ),
    )
    assert manifest.render(RevParseGitDirRequest()).argv == (
        "git",
        "rev-parse",
        "--git-dir",
    )
    assert manifest.render(RevParseRequest(Revision("HEAD"))).argv == (
        "git",
        "rev-parse",
        "--verify",
        "--end-of-options",
        "HEAD",
    )
    assert manifest.render(RevParseVerifyRequest(Revision("HEAD"))).argv == (
        "git",
        "rev-parse",
        "--verify",
        "--end-of-options",
        "HEAD",
    )
    assert manifest.render(
        RevParseVerifyCommitRequest(Revision(SHA_A), quiet=True)
    ).argv == (
        "git",
        "rev-parse",
        "--verify",
        "--quiet",
        "--end-of-options",
        f"{SHA_A}^{{commit}}",
    )
    assert manifest.render(SymbolicRefRequest(Revision("HEAD"))).argv == (
        "git",
        "symbolic-ref",
        "--quiet",
        "HEAD",
    )
    assert manifest.render(
        MergeBaseRequest(Revision("origin/main"), Revision("HEAD"))
    ).argv == ("git", "merge-base", "origin/main", "HEAD")
    assert manifest.render(
        IsAncestorRequest(Revision(SHA_A), Revision("origin/main"))
    ).argv == ("git", "merge-base", "--is-ancestor", SHA_A, "origin/main")
    assert (
        manifest.render(
            ShowBlobRequest(Revision(SHA_A), RepoRelPath("Cargo.toml"), binary=True)
        ).binary_stdout
        is True
    )
    assert manifest.render(CommitMetadataRequest(Revision(SHA_A))).argv == (
        "git",
        "show",
        "-s",
        "--format=%T%n%P%n%B",
        SHA_A,
        "--",
    )
    assert manifest.render(
        DiffNamesRequest(
            Revision(SHA_A),
            DiffHead(),
            triple_dot=True,
            nul_terminated=True,
            no_renames=True,
            diff_filter=DiffFilter.ADDED_MODIFIED,
        )
    ).argv == (
        "git",
        "diff",
        "--name-only",
        "-z",
        "--no-renames",
        "--diff-filter=AM",
        f"{SHA_A}...HEAD",
        "--",
    )
    assert manifest.render(
        DiffNamesRequest(Revision(SHA_A), DiffWorktree(), nul_terminated=True)
    ).argv == ("git", "diff", "--name-only", "-z", "--no-renames", SHA_A, "--")
    assert manifest.render(
        DiffNamesRequest(Revision(SHA_A), DiffWorktree(), nul_terminated=False)
    ).argv == ("git", "diff", "--name-only", "--no-renames", SHA_A, "--")
    assert manifest.render(
        DiffNameStatusRequest(Revision(SHA_A), DiffRevision(Revision(SHA_B)))
    ).argv == (
        "git",
        "diff",
        "--name-status",
        "-M",
        "--diff-filter=AMR",
        SHA_A,
        SHA_B,
        "--",
    )
    assert manifest.render(
        LsFilesRequest(
            scope=LsFilesScope.TRACKED_AND_UNTRACKED,
            nul_terminated=True,
            pathspec=RepoRelPath("src"),
        )
    ).argv == (
        "git",
        "ls-files",
        "-z",
        "--cached",
        "--others",
        "--exclude-standard",
        "--",
        "src",
    )
    assert manifest.render(
        GrepFilesWithMatchesRequest(
            "--open-files-in-pager=evil", Revision(SHA_A), PathGlob("*.rs")
        )
    ).argv == (
        "git",
        "grep",
        "-l",
        "-z",
        "-E",
        "-e",
        "--open-files-in-pager=evil",
        SHA_A,
        "--",
        "*.rs",
    )
    assert manifest.render(
        StagePathsRequest((RepoRelPath("Cargo.toml"), RepoRelPath("src/lib.rs")))
    ).argv == ("git", "add", "--", "Cargo.toml", "src/lib.rs")
    assert manifest.render(
        SetConfigRequest(GitConfigKey.USER_NAME, "-leading-dash-name")
    ).argv == ("git", "config", "--", "user.name", "-leading-dash-name")
    batch_plan = manifest.render(
        CatFileBatchRequest((CommitId(SHA_A), CommitId(SHA_B)))
    )
    assert batch_plan.argv == ("git", "cat-file", "--batch")
    assert batch_plan.stdin_data == f"{SHA_A}\n{SHA_B}\n".encode("ascii")
    assert manifest.render(
        LsRemoteTagRequest(RemoteName("origin"), TagName("v1.0.0"))
    ).argv == (
        "git",
        "ls-remote",
        "--tags",
        "origin",
        "refs/tags/v1.0.0^{}",
        "refs/tags/v1.0.0",
    )
    assert manifest.render(
        FetchRefRequest(RemoteName("origin"), RefSpec("main"))
    ).argv == ("git", "fetch", "--no-tags", "--quiet", "origin", "main")
    amend_plan = manifest.render(AmendCommitMessageRequest("new message\n"))
    assert amend_plan.argv == ("git", "commit", "--amend", "--quiet", "-F", "-")
    assert amend_plan.stdin_data == "new message\n"


# ---------------------------------------------------------------------------
# GitHub manifest rendering snapshots (read vs mutation)
# ---------------------------------------------------------------------------


def test_github_manifest_renders_exact_read_and_mutation_argv() -> None:
    manifest = GitHubManifest(GhOptions(repo=RepoSlug.parse("forge-ci/soldr")))
    assert manifest.render_read(
        ListWorkflowRunsRequest(
            WorkflowFile("ci.yml"),
            event=WorkflowEventFilter.WORKFLOW_DISPATCH,
            limit=25,
        )
    ).argv == (
        "gh",
        "run",
        "list",
        "--repo",
        "forge-ci/soldr",
        "--workflow",
        "ci.yml",
        "--event",
        "workflow_dispatch",
        "--limit",
        "25",
        "--json",
        "databaseId,displayTitle,status,conclusion,createdAt",
    )
    assert manifest.render_read(ViewRunJobsRequest(RunId(99))).argv == (
        "gh",
        "run",
        "view",
        "99",
        "--repo",
        "forge-ci/soldr",
        "--json",
        "jobs",
    )
    assert manifest.render_read(ApiGetRunRequest(RunId(99))).argv == (
        "gh",
        "api",
        "--method",
        "GET",
        "repos/forge-ci/soldr/actions/runs/99",
    )
    assert manifest.render_read(
        ApiListRepoRunsRequest(
            head_sha=SHA_A,
            event=WorkflowEventFilter.WORKFLOW_RUN,
            created=">=2026-01-01T00:00:00Z",
            per_page=100,
            page=2,
        )
    ).argv == (
        "gh",
        "api",
        "--method",
        "GET",
        "repos/forge-ci/soldr/actions/runs",
        "-f",
        f"head_sha={SHA_A}",
        "-f",
        "event=workflow_run",
        "-f",
        "created=>=2026-01-01T00:00:00Z",
        "-f",
        "per_page=100",
        "-f",
        "page=2",
    )
    assert manifest.render_read(
        ApiListRunAttemptJobsRequest(RunId(99), RunAttempt(2), per_page=50, page=1)
    ).argv == (
        "gh",
        "api",
        "--method",
        "GET",
        "repos/forge-ci/soldr/actions/runs/99/attempts/2/jobs",
        "-f",
        "per_page=50",
        "-f",
        "page=1",
    )
    assert manifest.render_read(
        ListIssuesRequest(
            state=IssueStateFilter.OPEN, limit=None, search='"x" in:title'
        )
    ).argv == (
        "gh",
        "issue",
        "list",
        "--repo",
        "forge-ci/soldr",
        "--state",
        "open",
        "--search",
        '"x" in:title',
        "--json",
        "number,title",
    )
    assert manifest.render_read(ApiGetTagRefRequest(TagName("v1.0.0"))).argv == (
        "gh",
        "api",
        "repos/forge-ci/soldr/git/ref/tags/v1.0.0",
    )
    assert manifest.render_read(
        ViewReleaseRequest(
            TagName("v1.0.0"),
            json_fields=(ReleaseJsonField.ASSETS, ReleaseJsonField.IS_DRAFT),
        )
    ).argv == (
        "gh",
        "release",
        "view",
        "v1.0.0",
        "--repo",
        "forge-ci/soldr",
        "--json",
        "assets,isDraft",
    )

    assert manifest.render_mutation(
        DispatchWorkflowRequest(
            WorkflowFile("auto-release.yml"),
            GitRef("main"),
            inputs=(WorkflowInput("candidate_sha", SHA_A),),
        )
    ).argv == (
        "gh",
        "workflow",
        "run",
        "auto-release.yml",
        "--repo",
        "forge-ci/soldr",
        "--ref",
        "main",
        "-f",
        f"candidate_sha={SHA_A}",
    )
    assert manifest.render_mutation(CreateIssueRequest("t", "b")).argv == (
        "gh",
        "issue",
        "create",
        "--repo",
        "forge-ci/soldr",
        "--title",
        "t",
        "--body",
        "b",
    )
    assert manifest.render_mutation(
        CommentIssueRequest(IssueNumber(7), "msg")
    ).argv == (
        "gh",
        "issue",
        "comment",
        "7",
        "--repo",
        "forge-ci/soldr",
        "--body",
        "msg",
    )
    assert manifest.render_mutation(
        CloseIssueRequest(IssueNumber(7), comment="resolved")
    ).argv == (
        "gh",
        "issue",
        "close",
        "7",
        "--repo",
        "forge-ci/soldr",
        "--comment",
        "resolved",
    )
    assert manifest.render_mutation(
        CreateTagRefRequest(TagName("v1.0.0"), CommitId(SHA_A))
    ).argv == (
        "gh",
        "api",
        "repos/forge-ci/soldr/git/refs",
        "-X",
        "POST",
        "-f",
        "ref=refs/tags/v1.0.0",
        "-f",
        f"sha={SHA_A}",
    )
    assert manifest.render_mutation(
        CreateReleaseRequest(
            TagName("v1.0.0"),
            title="v1.0.0",
            target_sha=CommitId(SHA_A),
            assets=(Path("dist/a.whl"), Path("-leading-dash.whl")),
        )
    ).argv == (
        "gh",
        "release",
        "create",
        "--repo",
        "forge-ci/soldr",
        "--draft",
        "--generate-notes",
        "--target",
        SHA_A,
        "--title",
        "v1.0.0",
        "--",
        "v1.0.0",
        "dist/a.whl",
        "-leading-dash.whl",
    )
    assert manifest.render_mutation(
        UploadReleaseAssetsRequest(
            TagName("v1.0.0"), (Path("dist/a.whl"), Path("-leading-dash.whl"))
        )
    ).argv == (
        "gh",
        "release",
        "upload",
        "--repo",
        "forge-ci/soldr",
        "--clobber",
        "--",
        "v1.0.0",
        "dist/a.whl",
        "-leading-dash.whl",
    )

    # REST API URL validation & percent-encoding reject `?`/`#`/`&`/`..` smuggling.
    for bad_tag in ("v1.0?foo=1", "v1.0#frag", "v1.0&bar=2", "../etc/passwd"):
        with pytest.raises(ValueError):
            TagName(bad_tag)
    for bad_ref in ("main?foo=1", "main#frag", "main&bar=2", "a..b"):
        with pytest.raises(ValueError):
            GitRef(bad_ref)
    for bad_path in (
        "../secret",
        "a/../b",
        "/abs/path",
        "a?ref=evil",
        "a#frag",
        "a&b",
    ):
        with pytest.raises(ValueError):
            ApiGetFileContentsRequest(RepoRelPath(bad_path), GitRef("main"))

    assert manifest.render_read(
        ApiGetFileContentsRequest(
            RepoRelPath("dir with spaces/file+1.txt"), GitRef("release/v1+2")
        )
    ).argv == (
        "gh",
        "api",
        "repos/forge-ci/soldr/contents/dir%20with%20spaces/file%2B1.txt?ref=release%2Fv1%2B2",
    )
    assert manifest.render_read(
        ApiGetTagRefRequest(TagName("v1.0.0+build.1"))
    ).argv == (
        "gh",
        "api",
        "repos/forge-ci/soldr/git/ref/tags/v1.0.0%2Bbuild.1",
    )
    assert manifest.render_mutation(PublishReleaseRequest(TagName("v1.0.0"))).argv == (
        "gh",
        "release",
        "edit",
        "v1.0.0",
        "--repo",
        "forge-ci/soldr",
        "--draft=false",
    )


# ---------------------------------------------------------------------------
# GitClient response decoding, exit classification, live repo with spaces
# ---------------------------------------------------------------------------


def test_git_client_distinguishes_empty_absent_failed_timeout_and_unavailable(
    tmp_path: Path,
) -> None:
    def missing_transport(_plan: InvocationPlan) -> ProcessOutput:
        return ProcessOutput(
            returncode=127,
            stdout="",
            stderr="git: not found",
            missing_executable=True,
        )

    def timeout_transport(_plan: InvocationPlan) -> ProcessOutput:
        return ProcessOutput(
            returncode=124, stdout="", stderr="timed out", timed_out=True
        )

    git_missing = GitClient(tmp_path, transport=missing_transport)
    with pytest.raises(GitError) as exc_missing:
        git_missing.worktree_state()
    assert exc_missing.value.kind is GitErrorKind.UNAVAILABLE
    assert git_missing.git_dir() is None

    git_timeout = GitClient(tmp_path, transport=timeout_transport)
    with pytest.raises(GitError) as exc_timeout:
        git_timeout.show_text(Revision("HEAD"), RepoRelPath("Cargo.toml"))
    assert exc_timeout.value.kind is GitErrorKind.TIMEOUT

    # is_ancestor: 0 -> True, 1 -> False, 128 -> GitError(EXIT_ERROR)
    for code, expected in ((0, True), (1, False)):
        client = GitClient(
            tmp_path,
            transport=lambda _p, c=code: ProcessOutput(
                returncode=c, stdout="", stderr=""
            ),
        )
        assert client.is_ancestor(Revision(SHA_A), Revision(SHA_B)) is expected

    git_bad = GitClient(
        tmp_path,
        transport=lambda _p: ProcessOutput(
            returncode=128, stdout="", stderr="fatal: Not a valid object name"
        ),
    )
    with pytest.raises(GitError) as exc_bad:
        git_bad.is_ancestor(Revision(SHA_A), Revision(SHA_B))
    assert exc_bad.value.kind is GitErrorKind.EXIT_ERROR
    assert exc_bad.value.returncode == 128

    # ls_remote_tag prefers peeled ^{} over direct tag OID; empty -> None
    remote_peeled = GitRemoteClient(
        tmp_path,
        transport=lambda _p: ProcessOutput(
            returncode=0,
            stdout=f"{SHA_A}\trefs/tags/v1.0.0\n{SHA_B}\trefs/tags/v1.0.0^{{}}\n",
            stderr="",
        ),
    )
    assert remote_peeled.ls_remote_tag(
        RemoteName("origin"), TagName("v1.0.0")
    ) == CommitId(SHA_B)
    remote_empty = GitRemoteClient(
        tmp_path,
        transport=lambda _p: ProcessOutput(returncode=0, stdout="", stderr=""),
    )
    assert remote_empty.ls_remote_tag(RemoteName("origin"), TagName("v1.0.0")) is None


def test_git_client_live_repo_with_spaces_in_path(tmp_path: Path) -> None:
    repo = tmp_path / "worktree with spaces"
    repo.mkdir()
    run_captured(["git", "init", "-b", "main"], cwd=repo, check=True)
    run_captured(
        ["git", "config", "user.email", "ci@example.test"], cwd=repo, check=True
    )
    run_captured(["git", "config", "user.name", "CI Bot"], cwd=repo, check=True)
    (repo / "a.txt").write_text("one\n", encoding="utf-8")
    run_captured(["git", "add", "a.txt"], cwd=repo, check=True)
    run_captured(["git", "commit", "-m", "initial commit"], cwd=repo, check=True)
    first = GitClient.for_attestation(repo).resolve_commit(Revision("HEAD"))

    (repo / "b.txt").write_text("two\n", encoding="utf-8")
    run_captured(["git", "add", "b.txt"], cwd=repo, check=True)
    run_captured(["git", "commit", "-m", "second commit"], cwd=repo, check=True)

    git = GitClient.for_attestation(repo)
    second = git.resolve_commit(Revision("HEAD"))
    assert git.head_state() is HeadState.ATTACHED
    assert git.current_branch() == "main"
    assert git.worktree_state() is WorktreeState.CLEAN
    assert git.is_ancestor(Revision(first.value), Revision(second.value)) is True
    assert git.is_ancestor(Revision(second.value), Revision(first.value)) is False
    assert git.show_text(Revision(first.value), RepoRelPath("a.txt")) == "one\n"
    assert git.show_text(Revision(first.value), RepoRelPath("missing.txt")) is None
    assert git.diff_paths(Revision(first.value), DiffHead()) == ("b.txt",)
    statuses = git.diff_name_status(Revision(first.value), DiffHead())
    assert len(statuses) == 1
    assert statuses[0].status is DiffStatusKind.ADDED
    assert statuses[0].path == "b.txt"

    # Amend commit message via GitMutationClient while preserving tree
    before_tree = git.commit_metadata(Revision("HEAD")).tree
    GitMutationClient(repo).amend_commit_message("amended subject\n\nTrailer: ok\n")
    meta = git.commit_metadata(Revision("HEAD"))
    assert meta.tree == before_tree
    assert "Trailer: ok" in meta.message


# ---------------------------------------------------------------------------
# GitHubReadClient / GitHubMutationClient RED -> GREEN edge & security cases
# ---------------------------------------------------------------------------


def test_github_client_malformed_access_denied_unavailable_and_secret_redaction() -> (
    None
):
    opts = GhOptions(repo=RepoSlug.parse("forge-ci/soldr"))

    # Malformed JSON -> MALFORMED_RESPONSE
    bad_json = GitHubReadClient(
        opts,
        transport=lambda _p: ProcessOutput(returncode=0, stdout="{not-json", stderr=""),
    )
    with pytest.raises(GitHubError) as exc_json:
        bad_json.list_workflow_runs(WorkflowFile("ci.yml"))
    assert exc_json.value.kind is GitHubErrorKind.MALFORMED_RESPONSE

    # 403 with leaked token in stderr -> ACCESS_DENIED AND token redacted!
    leaked_secret = "ghp_SuperSecretToken1234567890"
    denied = GitHubReadClient(
        opts,
        transport=lambda _p: ProcessOutput(
            returncode=1,
            stdout="",
            stderr=f"HTTP 403 Forbidden Authorization: Bearer {leaked_secret}",
        ),
    )
    with pytest.raises(GitHubError) as exc_denied:
        denied.view_run_jobs(RunId(123))
    assert exc_denied.value.kind is GitHubErrorKind.ACCESS_DENIED
    assert leaked_secret not in str(exc_denied.value)
    assert leaked_secret not in exc_denied.value.detail
    assert "[REDACTED]" in exc_denied.value.detail

    # Missing gh binary -> UNAVAILABLE
    missing = GitHubReadClient(
        opts,
        transport=lambda _p: ProcessOutput(
            returncode=127, stdout="", stderr="gh: not found", missing_executable=True
        ),
    )
    with pytest.raises(GitHubError) as exc_missing:
        missing.list_issues()
    assert exc_missing.value.kind is GitHubErrorKind.UNAVAILABLE

    # MutationOutcome also redacts secrets in stderr/stdout
    pat = "github_pat_11ABCDEFGH_9876543210SECRET"
    mut = GitHubMutationClient(
        opts,
        transport=lambda _p: ProcessOutput(
            returncode=1, stdout="", stderr=f"failed with token={pat}"
        ),
    )
    outcome = mut.publish_release(TagName("v1.0.0"))
    assert outcome.ok is False
    assert pat not in outcome.stderr
    assert "[REDACTED]" in outcome.stderr

    # redact_sensitive strips JWTs and bearer headers directly
    jwt = "eyJhbGciOiJSUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3OCJ9.sigValue1234567890"
    cleaned = redact_sensitive(f"Authorization: Bearer {jwt} password=topsecret")
    assert jwt not in cleaned
    assert "topsecret" not in cleaned


def test_github_client_pagination_invariants_and_failure_modes() -> None:
    opts = GhOptions(repo=RepoSlug.parse("forge-ci/soldr"))

    # Happy multi-page pagination (page 1 full with 2 items, page 2 has 1 item)
    pages = {
        1: {
            "total_count": 3,
            "workflow_runs": [
                {"id": 10, "status": "completed", "conclusion": "success"},
                {"id": 11, "status": "completed", "conclusion": "failure"},
            ],
        },
        2: {
            "total_count": 3,
            "workflow_runs": [
                {"id": 12, "status": "in_progress", "conclusion": None},
            ],
        },
    }

    def multi_page_transport(plan: InvocationPlan) -> ProcessOutput:
        page_arg = next(a for a in plan.argv if a.startswith("page="))
        page_num = int(page_arg.split("=", 1)[1])
        return ProcessOutput(
            returncode=0, stdout=json.dumps(pages[page_num]), stderr=""
        )

    runs = GitHubReadClient(opts, transport=multi_page_transport).paginate_repo_runs(
        per_page=2
    )
    assert [r.run_id for r in runs] == [10, 11, 12]
    assert runs[0].status is RunStatus.COMPLETED
    assert runs[1].conclusion is RunConclusion.FAILURE
    assert runs[2].conclusion is RunConclusion.EMPTY

    # 1000-run search cap -> PAGINATION_ERROR
    cap_client = GitHubReadClient(
        opts,
        transport=lambda _p: ProcessOutput(
            returncode=0,
            stdout=json.dumps({"total_count": 1000, "workflow_runs": []}),
            stderr="",
        ),
    )
    with pytest.raises(GitHubError) as exc_cap:
        cap_client.paginate_repo_runs()
    assert exc_cap.value.kind is GitHubErrorKind.PAGINATION_ERROR

    # Duplicate ID across pages -> PAGINATION_ERROR
    dup_pages = {
        1: {"total_count": 2, "workflow_runs": [{"id": 10}, {"id": 10}]},
    }
    dup_client = GitHubReadClient(
        opts,
        transport=lambda _p: ProcessOutput(
            returncode=0, stdout=json.dumps(dup_pages[1]), stderr=""
        ),
    )
    with pytest.raises(GitHubError) as exc_dup:
        dup_client.paginate_repo_runs(per_page=10)
    assert exc_dup.value.kind is GitHubErrorKind.PAGINATION_ERROR

    # Incomplete inventory -> PAGINATION_ERROR
    short_client = GitHubReadClient(
        opts,
        transport=lambda _p: ProcessOutput(
            returncode=0,
            stdout=json.dumps({"total_count": 5, "workflow_runs": [{"id": 1}]}),
            stderr="",
        ),
    )
    with pytest.raises(GitHubError) as exc_short:
        short_client.paginate_repo_runs(per_page=10)
    assert exc_short.value.kind is GitHubErrorKind.PAGINATION_ERROR


def test_completed_process_runner_adapter_handles_text_and_missing_tool() -> None:
    def ok_runner(argv: object) -> subprocess.CompletedProcess[str]:
        return subprocess.CompletedProcess(list(argv), 0, "ok\n", "")  # type: ignore[arg-type]

    transport = from_completed_process_runner(ok_runner)
    plan = GitManifest(ROOT).render(RevParseGitDirRequest())
    out = transport(plan)
    assert out.returncode == 0
    assert out.stdout == "ok\n"

    def missing_runner(_argv: object) -> subprocess.CompletedProcess[str]:
        raise FileNotFoundError("git")

    missing_out = from_completed_process_runner(missing_runner)(plan)
    assert missing_out.missing_executable is True


# ---------------------------------------------------------------------------
# Sealed manifest boundary & registry contract (#5524)
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class _RawToolHit:
    lineno: int
    tool: str


def _raw_tool_literals(path: Path) -> list[_RawToolHit]:
    tree = ast.parse(path.read_text(encoding="utf-8"))
    found: list[_RawToolHit] = []
    for node in ast.walk(tree):
        if isinstance(node, (ast.List, ast.Tuple)) and node.elts:
            first = node.elts[0]
            if isinstance(first, ast.Constant) and first.value in ("git", "gh"):
                found.append(_RawToolHit(lineno=node.lineno, tool=str(first.value)))
    return found


def test_tool_registry_and_sealed_manifest_boundary() -> None:
    assert {entry.tool_id for entry in TOOL_REGISTRY} == {
        ToolId.GIT,
        ToolId.GH,
        ToolId.RELEASE_PROBE,
    }
    for entry in TOOL_REGISTRY:
        assert (ROOT / entry.manifest_module).is_file()
        assert (ROOT / entry.client_module).is_file()
        # Client modules themselves must NEVER assemble raw ["git", ...] or ["gh", ...] argv!
        assert _raw_tool_literals(ROOT / entry.client_module) == []

    # Migrated callers must have ZERO raw ["git", ...] or ["gh", ...] argv literals.
    migrated = (
        "ci/release.py",
        "ci/push_prooft.py",
        "ci/push_preflight.py",
        "ci/push_pipeline_guard.py",
        "ci/local_gate.py",
        "ci/proof_v3_pilot.py",
        ".github/scripts/audit_policy.py",
        ".github/scripts/loc_ratchet.py",
        ".github/scripts/env_access_ratchet.py",
        ".github/scripts/swallowed_stdio_ratchet.py",
        ".github/scripts/env_flag_boundary.py",
        ".github/scripts/lint_stringly.py",
        ".github/scripts/check_base_sha_script_compat.py",
        ".github/scripts/release_publish.py",
        ".github/scripts/ci_cost_report.py",
    )
    for rel in migrated:
        assert _raw_tool_literals(ROOT / rel) == [], f"raw git/gh literal left in {rel}"

    # Zero wildcard safe.directory string literals anywhere in ci/_tools/ or ci/proof_v3_pilot.py
    for path in (
        *(ROOT / "ci" / "_tools").glob("*.py"),
        ROOT / "ci" / "proof_v3_pilot.py",
    ):
        text = path.read_text(encoding="utf-8")
        tree = ast.parse(text)
        str_literals = [
            node.value
            for node in ast.walk(tree)
            if isinstance(node, ast.Constant) and isinstance(node.value, str)
        ]
        assert not any("safe.directory=*" in lit for lit in str_literals), (
            f"wildcard safe.directory literal in {path}"
        )
        assert "subprocess.PIPE" not in text
        assert "capture_output=True" not in text


def test_tag_ref_exists_requires_exact_ref_match_not_prefix_array() -> None:
    """P0 regression: prefix-matching array for v0.9.70+patch.* must not match v0.9.70."""
    opts = GhOptions(repo=RepoSlug.parse("forge-ci/soldr"))

    def _transport(stdout: str, returncode: int = 0):
        def _run(plan: object) -> ProcessOutput:
            del plan
            return ProcessOutput(returncode=returncode, stdout=stdout, stderr="")

        return _run

    exact_client = GitHubReadClient(
        opts, transport=_transport('{"ref": "refs/tags/v0.9.70"}')
    )
    assert exact_client.tag_ref_exists(TagName("v0.9.70")) is True

    prefix_array_client = GitHubReadClient(
        opts,
        transport=_transport('[{"ref": "refs/tags/v0.9.70+patch.5db2398b2225"}]'),
    )
    assert prefix_array_client.tag_ref_exists(TagName("v0.9.70")) is False

    wrong_ref_client = GitHubReadClient(
        opts,
        transport=_transport('{"ref": "refs/tags/v0.9.70+patch.5db2398b2225"}'),
    )
    assert wrong_ref_client.tag_ref_exists(TagName("v0.9.70")) is False

    missing_client = GitHubReadClient(
        opts, transport=_transport("Not Found", returncode=1)
    )
    assert missing_client.tag_ref_exists(TagName("v0.9.70")) is False

    malformed_client = GitHubReadClient(opts, transport=_transport(""))
    assert malformed_client.tag_ref_exists(TagName("v0.9.70")) is False
