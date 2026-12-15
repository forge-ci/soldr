#!/usr/bin/env bash
# Run inside the cook image. Use one private root per layout.
set -euo pipefail
cd /repo
# Remove the image's smoke-test profile overrides and two-job defaults.
unset CARGO_BUILD_JOBS SOLDR_JOBS
for name in "${!CARGO_PROFILE_@}"; do unset "$name"; done
root=$(mktemp -d /target/partition.XXXXXXXX)
export SOLDR_CACHE_DIR="$root/cache" SOLDR_COOK_AUTO_HYDRATE=0 CARGO_INCREMENTAL=0
revision=$(cat partition.sha)
output="/repo/partition-results/$(basename "$root")"
mkdir -p "$output"
sample() {
    local name=$1
    shift
    python3 ci/cli_partition.py --target-root "$root/target" --managed --empty-target "$@" \
        "$revision" "$output/$name" build -p soldr-cli || {
            tail -20 "$output/$name/build.log" | cut -c1-240
            return 1
        }
}
sample cold --cold-cache
mv "$root/target" "$root/first-target"
sample replay
jq -e '.report.hits > 0' "$output/replay/sample.json"
