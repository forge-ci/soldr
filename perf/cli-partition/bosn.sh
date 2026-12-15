#!/usr/bin/env bash
# Compare cold and replay with a private compiler cache in the repository's cook image.
set -euo pipefail
dest=${1:?provide a new scratch directory}
revision=$(git rev-parse --verify "${2:-HEAD}^{commit}")
mkdir -- "$dest"
git archive "$revision" | tar -xf - -C "$dest"
cp ci/cli_partition.py "$dest/ci/"
cp perf/cli-partition/isolated.sh "$dest/partition.sh"
printf '%s\n' "$revision" >"$dest/partition.sha"
cat >>"$dest/bosn.toml" <<'TOML'

[task.partition]
stack = "cook"
cmd = "cd /repo && bash partition.sh"
TOML
(cd "$dest" && bosn run --task partition --deadline-ms 3600000 --output-limit 131072)
