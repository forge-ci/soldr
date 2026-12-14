#!/usr/bin/env bash
# Run from the repository root. Only mutate a new disposable archive.
set -euo pipefail
dest=${1:?provide a new scratch directory}
revision=$(git rev-parse --verify "${2:-HEAD}^{commit}")
runner=$(git rev-parse --show-toplevel)/ci/cli_partition.py
mkdir -- "$dest"
git archive "$revision" | tar -xf - -C "$dest"
(
    cd "$dest"
    export CARGO_TARGET_DIR="$PWD/target" CARGO_INCREMENTAL=0
    sample() {
        local name=$1
        shift
        uv run --no-project --python 3.13 python "$runner" "$revision" "results/$name" "$@"
    }
    packages=()
    for package in crates/*/Cargo.toml; do
        packages+=(-p "$(basename "$(dirname "$package")")")
    done
    uv run --no-project --python 3.13 python "$runner" --empty-target "$revision" results/cold build -p soldr-cli
    sample tests test --workspace --no-run
    # Edits accumulate in this archive only. Each change has unique bytes.
    for n in 1 2 3; do
        soldr --no-cache cargo clean "${packages[@]}"
        sample "warm$n" build -p soldr-cli
        sed -i "s/CRITICAL_FREE_PERCENT: f64 = .*;/CRITICAL_FREE_PERCENT: f64 = 5.$n;/" crates/soldr-cli/src/gc/pressure.rs
        sample "gc$n" build -p soldr-cli
        sed -i "s/LOW_DISK_WARNING_THRESHOLD_BYTES: u64 = .*;/LOW_DISK_WARNING_THRESHOLD_BYTES: u64 = 214748364$n;/" crates/soldr-cli/src/soldr_main.rs
        sample "dispatch$n" build -p soldr-cli
        printf '\npub const PARTITION_PROBE_%s: usize = %s;\n' "$n" "$n" >> crates/soldr-core/src/cargo_args.rs
        sample "core$n" build -p soldr-cli
    done
    export SOLDR_CACHE_DIR="$PWD/managed-cache"
    for n in 1 2; do
        soldr --no-cache cargo clean "${packages[@]}"
        uv run --no-project --python 3.13 python "$runner" --managed "$revision" "results/managed$n" build -p soldr-cli
    done
)
