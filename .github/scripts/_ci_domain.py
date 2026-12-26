#!/usr/bin/env python3
"""Shared stdlib-only CI domain enums and edge parsers (soldr#5419).

Centralizes closed-set CI domain types (GitHub Actions events, job statuses,
conclusions, author permissions, host OS/arch) so CI scripts parse once at the
edge and compare typed Enum members internally instead of raw string literals.
"""

# pyright: strict

from __future__ import annotations

import os
import sys
from enum import Enum


class GitHubEvent(Enum):
    PULL_REQUEST = "pull_request"
    PUSH = "push"
    WORKFLOW_DISPATCH = "workflow_dispatch"
    MERGE_GROUP = "merge_group"
    SCHEDULE = "schedule"
    WORKFLOW_RUN = "workflow_run"
    PULL_REQUEST_TARGET = "pull_request_target"
    OTHER = "other"


class JobStatus(Enum):
    QUEUED = "queued"
    IN_PROGRESS = "in_progress"
    COMPLETED = "completed"
    WAITING = "waiting"
    PENDING = "pending"
    OTHER = "other"


class JobConclusion(Enum):
    SUCCESS = "success"
    FAILURE = "failure"
    CANCELLED = "cancelled"
    SKIPPED = "skipped"
    TIMED_OUT = "timed_out"
    STARTUP_FAILURE = "startup_failure"
    NEUTRAL = "neutral"
    ACTION_REQUIRED = "action_required"
    STALE = "stale"
    NONE = ""
    OTHER = "other"


class AuthorPermission(Enum):
    ADMIN = "admin"
    MAINTAIN = "maintain"
    WRITE = "write"
    READ = "read"
    NONE = "none"
    UNKNOWN = "unknown"


class TargetOs(Enum):
    LINUX = "linux"
    DARWIN = "darwin"
    WINDOWS = "windows"
    OTHER = "other"


class TargetArch(Enum):
    X86_64 = "x86_64"
    AARCH64 = "aarch64"
    X86 = "x86"
    UNIVERSAL2 = "universal2"
    OTHER = "other"


WRITER_PERMISSIONS: frozenset[AuthorPermission] = frozenset(
    {
        AuthorPermission.WRITE,
        AuthorPermission.MAINTAIN,
        AuthorPermission.ADMIN,
    }
)


# stringly: edge
def is_windows_host() -> bool:
    """True when running on a native Windows Python interpreter."""
    return os.name == "nt" or sys.platform == "win32"


def parse_github_event(raw: object) -> GitHubEvent:
    if isinstance(raw, GitHubEvent):
        return raw
    if isinstance(raw, str):
        for member in GitHubEvent:
            if member is not GitHubEvent.OTHER and member.value == raw:
                return member
    return GitHubEvent.OTHER


def parse_job_status(raw: object) -> JobStatus:
    if isinstance(raw, JobStatus):
        return raw
    if isinstance(raw, str):
        for member in JobStatus:
            if member is not JobStatus.OTHER and member.value == raw:
                return member
    return JobStatus.OTHER


def parse_job_conclusion(raw: object) -> JobConclusion:
    if isinstance(raw, JobConclusion):
        return raw
    if raw is None or raw == "":
        return JobConclusion.NONE
    if isinstance(raw, str):
        for member in JobConclusion:
            if member is not JobConclusion.OTHER and member.value == raw:
                return member
    return JobConclusion.OTHER


def parse_author_permission(raw: object) -> AuthorPermission:
    if isinstance(raw, AuthorPermission):
        return raw
    if isinstance(raw, str):
        for member in AuthorPermission:
            if member is not AuthorPermission.UNKNOWN and member.value == raw:
                return member
    return AuthorPermission.UNKNOWN


def parse_target_os(raw: object) -> TargetOs:
    if isinstance(raw, TargetOs):
        return raw
    if isinstance(raw, str):
        lowered = raw.strip().lower()
        if lowered in ("linux",):
            return TargetOs.LINUX
        if lowered in ("darwin", "macos"):
            return TargetOs.DARWIN
        if lowered in ("windows", "win32"):
            return TargetOs.WINDOWS
    return TargetOs.OTHER


def parse_target_arch(raw: object) -> TargetArch:
    if isinstance(raw, TargetArch):
        return raw
    if isinstance(raw, str):
        lowered = raw.strip().lower()
        if lowered in ("x86_64", "amd64", "x64"):
            return TargetArch.X86_64
        if lowered in ("aarch64", "arm64"):
            return TargetArch.AARCH64
        if lowered in ("x86", "i386", "i686"):
            return TargetArch.X86
        if lowered == "universal2":
            return TargetArch.UNIVERSAL2
    return TargetArch.OTHER
