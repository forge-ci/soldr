"""Quarantine interrupted Dylint restores before node attachment or lint."""

# pyright: strict

import sys
import tempfile
from pathlib import Path


def direct(path: Path) -> bool:
    return path.resolve() == path.absolute()


def discard(workspace: Path) -> None:
    root = workspace / "target/dylint"
    if not direct(root):
        raise ValueError("redirected Dylint restore root")
    for name in ("target", "libraries"):
        path = root / name
        if path.is_symlink() or path.exists():
            # Move the directory entry itself, never its linked slot contents.
            quarantine = Path(tempfile.mkdtemp(prefix=".rejected-", dir=root))
            path.rename(quarantine / name)


if __name__ == "__main__":
    if sys.argv[1:] != ["true"]:
        discard(Path.cwd())
