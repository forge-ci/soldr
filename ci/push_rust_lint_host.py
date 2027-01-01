"""Host readings for `ci/push_rust_lint.py`: CPU and memory limits from /proc and cgroup v2.

This module holds readings only. It reports what the machine allows and never decides
what gets linted. Anything that selects or skips a check belongs in the attested
`ci/push_rust_lint.py`. It must not import `push_rust_lint`.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

from pathlib import Path

_CGROUP_ROOT = Path("/sys/fs/cgroup")
_PROC_SELF_CGROUP = Path("/proc/self/cgroup")
_PROC_SELF_MOUNTINFO = Path("/proc/self/mountinfo")


# stringly: edge
def _parse_cgroup_v2_rel_path(membership: str) -> str | None:
    for line in membership.splitlines():
        parts = line.split(":", 2)
        if len(parts) == 3 and parts[0] == "0" and parts[1] == "":
            return parts[2].strip()
    return None


def _controlling_cgroup_v2_dir() -> Path | None:
    """Resolve this process's controlling cgroup-v2 directory on Linux."""
    try:
        membership = _PROC_SELF_CGROUP.read_text(encoding="utf-8", errors="ignore")
        mountinfo = _PROC_SELF_MOUNTINFO.read_text(encoding="utf-8", errors="ignore")
    except OSError:
        return _CGROUP_ROOT if _CGROUP_ROOT.is_dir() else None
    rel_path = _parse_cgroup_v2_rel_path(membership)
    mount_point: Path | None = None
    mount_root = "/"
    for line in mountinfo.splitlines():
        before, sep, after = line.partition(" - ")
        if not sep:
            continue
        after_parts = after.split()
        before_parts = before.split()
        if after_parts[:1] == ["cgroup2"] and len(before_parts) >= 5:
            mount_root = before_parts[3]
            mount_point = Path(before_parts[4])
            break
    if mount_point is None:
        return _CGROUP_ROOT if _CGROUP_ROOT.is_dir() else None
    if not rel_path or rel_path == "/":
        return mount_point
    trimmed = rel_path
    if mount_root != "/" and trimmed.startswith(mount_root):
        trimmed = trimmed[len(mount_root) :]
    candidate = mount_point / trimmed.lstrip("/")
    return candidate if candidate.is_dir() else mount_point


# stringly: edge
def parse_cgroup_cpu_max(raw: str) -> int | None:
    """Parse Linux cgroup v2 `cpu.max` (`<quota> <period>`) into whole CPUs."""
    parts = raw.strip().split()
    if len(parts) < 2 or parts[0] == "max":
        return None
    if not parts[0].isdigit() or not parts[1].isdigit():
        return None
    quota = int(parts[0])
    period = int(parts[1])
    if quota <= 0 or period <= 0:
        return None
    return max(1, quota // period)


def cgroup_cpu_quota_cpus(cgroup_dir: Path | None = None) -> int | None:
    root = cgroup_dir if cgroup_dir is not None else _controlling_cgroup_v2_dir()
    if root is None:
        return None
    cpu_max = root / "cpu.max"
    try:
        return parse_cgroup_cpu_max(cpu_max.read_text(encoding="utf-8"))
    except OSError:
        return None


# stringly: edge
def _parse_cgroup_limit_bytes(raw: str) -> int | None:
    cleaned = raw.strip()
    if not cleaned or cleaned == "max" or not cleaned.isdigit():
        return None
    return int(cleaned)


def cgroup_available_memory_bytes(cgroup_dir: Path | None = None) -> int | None:
    """Return remaining cgroup v2 memory headroom, or None when unbounded."""
    root = cgroup_dir if cgroup_dir is not None else _controlling_cgroup_v2_dir()
    if root is None:
        return None
    try:
        limit = _parse_cgroup_limit_bytes(
            (root / "memory.max").read_text(encoding="utf-8")
        )
        if limit is None:
            return None
        raw_cur = (root / "memory.current").read_text(encoding="utf-8").strip()
        if not raw_cur.isdigit():
            return None
        return max(0, limit - int(raw_cur))
    except OSError:
        return None


def available_memory_bytes() -> int | None:
    """Read Linux MemAvailable clamped by cgroup v2 memory headroom (soldr#4778, #5798)."""
    host_avail: int | None = None
    meminfo = Path("/proc/meminfo")
    if meminfo.is_file():
        for line in meminfo.read_text(encoding="utf-8", errors="ignore").splitlines():
            if line.startswith("MemAvailable:"):
                parts = line.split()
                if len(parts) >= 2 and parts[1].isdigit():
                    host_avail = int(parts[1]) * 1024
                    break
    cgroup_avail = cgroup_available_memory_bytes()
    if host_avail is not None and cgroup_avail is not None:
        return min(host_avail, cgroup_avail)
    return cgroup_avail if cgroup_avail is not None else host_avail
