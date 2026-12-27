"""Typed Python tool adapters with sealed invocation manifests (#5511, #5513, #5524)."""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

from dataclasses import dataclass

from ._transport import (
    CommandTransport,
    InvocationPlan,
    ProcessOutput,
    ToolId,
    default_transport,
    from_completed_process_runner,
    from_timed_runner,
    redact_sensitive,
)
from .git import (
    ChangedFileStatus,
    CommitId,
    CommitMetadata,
    DiffFilter,
    DiffHead,
    DiffRevision,
    DiffStatusKind,
    DiffTarget,
    DiffWorktree,
    GitClient,
    GitError,
    GitErrorKind,
    GitManifest,
    GitMutationClient,
    GitOptions,
    GitRemoteClient,
    HeadState,
    LsFilesScope,
    OptionalLocks,
    PathGlob,
    ProbeDeadline,
    RefSpec,
    RemoteName,
    RepoRelPath,
    RepositoryTrust,
    Revision,
    TagName,
    TreeEntry,
    WorktreeState,
)
from .github import (
    ActionRunRecord,
    GhOptions,
    GitHubError,
    GitHubErrorKind,
    GitHubManifest,
    GitHubMutationClient,
    GitHubReadClient,
    GitRef,
    IssueNumber,
    IssueStateFilter,
    IssueSummary,
    JobRecord,
    MutationOutcome,
    ReleaseJsonField,
    RepoSlug,
    RunAttempt,
    RunConclusion,
    RunId,
    RunStatus,
    WorkflowEventFilter,
    WorkflowFile,
    WorkflowInput,
    WorkflowRunSummary,
)


@dataclass(frozen=True)
class RegisteredTool:
    """Machine-readable registry entry for a Python-owned external tool (#5511)."""

    tool_id: ToolId
    manifest_module: str
    client_module: str
    client_classes: tuple[str, ...]


TOOL_REGISTRY: tuple[RegisteredTool, ...] = (
    RegisteredTool(
        tool_id=ToolId.GIT,
        manifest_module="ci/_tools/git_manifest.py",
        client_module="ci/_tools/git.py",
        client_classes=("GitClient", "GitRemoteClient", "GitMutationClient"),
    ),
    RegisteredTool(
        tool_id=ToolId.GH,
        manifest_module="ci/_tools/github_manifest.py",
        client_module="ci/_tools/github.py",
        client_classes=("GitHubReadClient", "GitHubMutationClient"),
    ),
)

__all__ = [
    "TOOL_REGISTRY",
    "ActionRunRecord",
    "ChangedFileStatus",
    "CommandTransport",
    "CommitId",
    "CommitMetadata",
    "DiffFilter",
    "DiffHead",
    "DiffRevision",
    "DiffStatusKind",
    "DiffTarget",
    "DiffWorktree",
    "GhOptions",
    "GitClient",
    "GitError",
    "GitErrorKind",
    "GitHubError",
    "GitHubErrorKind",
    "GitHubManifest",
    "GitHubMutationClient",
    "GitHubReadClient",
    "GitManifest",
    "GitMutationClient",
    "GitOptions",
    "GitRef",
    "GitRemoteClient",
    "HeadState",
    "InvocationPlan",
    "IssueNumber",
    "IssueStateFilter",
    "IssueSummary",
    "JobRecord",
    "LsFilesScope",
    "MutationOutcome",
    "OptionalLocks",
    "PathGlob",
    "ProbeDeadline",
    "ProcessOutput",
    "RefSpec",
    "RegisteredTool",
    "ReleaseJsonField",
    "RemoteName",
    "RepoRelPath",
    "RepoSlug",
    "RepositoryTrust",
    "Revision",
    "RunAttempt",
    "RunConclusion",
    "RunId",
    "RunStatus",
    "TagName",
    "ToolId",
    "TreeEntry",
    "WorkflowEventFilter",
    "WorkflowFile",
    "WorkflowInput",
    "WorkflowRunSummary",
    "WorktreeState",
    "default_transport",
    "from_completed_process_runner",
    "from_timed_runner",
    "redact_sensitive",
]
