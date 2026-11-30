"""Verify the CI bootstrap's actual embedded zccache against Cargo.toml."""

import json
import sys
import tomllib
from pathlib import Path


def main() -> int:
    with Path(sys.argv[1]).open("rb") as manifest:
        requirement = tomllib.load(manifest)["workspace"]["dependencies"]["zccache"][
            "version"
        ]
    status = json.load(sys.stdin)
    actual = status.get("managed_zccache_version")
    backend = status.get("zccache", {}).get("binary_source")
    if backend not in {"embedded", "in-process"} or requirement != f"={actual}":
        print(
            f"Bootstrap embeds zccache {actual}, workspace requires {requirement}. "
            "Pin the bootstrap to a Soldr release that embeds the workspace version.",
            file=sys.stderr,
        )
        return 1
    print(f"Bootstrap and workspace both use zccache {actual}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
