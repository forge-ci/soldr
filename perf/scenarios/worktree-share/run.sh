#!/usr/bin/env bash
# Scenario: build the same git repo from two distinct on-disk paths
# (one via the original checkout, one via `git worktree add`), with a
# single shared zccache daemon. Path-remap must rewrite absolute
# source paths inside compiled artifacts so the second build hits.
#
# Pinned by issue #352 (ZCCACHE_PATH_REMAP=auto, Tier L1.x).
#
# Usage: run.sh <fixture-workdir>
set -euo pipefail

if (( $# != 1 )); then
    echo "usage: run.sh <fixture-workdir>" >&2
    exit 2
fi

FIXTURE_DIR="$1"
SCENARIO="worktree-share"

HERE="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=../../lib/common.sh
. "${HERE}/../../lib/common.sh"
measure::clear_inherited_cache_env

WORKDIR="$(cd -- "${FIXTURE_DIR}/.." && pwd)"
CACHE="${WORKDIR}/cache-worktree"
RSS_CSV="${WORKDIR}/rss-${SCENARIO}.csv"
WORKTREE_B="${WORKDIR}/medium-worktree-b"

mkdir -p "${CACHE}"
measure::prefetch_locked "${FIXTURE_DIR}"

# soldr's path-remap (#352) prefers a real `.git/` checkout for root
# discovery (since zccache#353 a no-git checkout falls back to the cwd
# as the remap root). `git init` + one commit turns the fixture into a
# valid source for `git worktree add`.
(
    cd "${FIXTURE_DIR}"
    git init -q
    git -c user.email=perf@soldr.invalid -c user.name=perf \
        add . >/dev/null
    git -c user.email=perf@soldr.invalid -c user.name=perf \
        commit -q -m "perf fixture initial commit" >/dev/null
    git worktree add -q "${WORKTREE_B}" HEAD
)

measure::start_rss_poller "${RSS_CSV}"
trap 'measure::stop_rss_poller' EXIT

# --- Build worktree A (cold, populates cache) -----------------------

a_start_ms="$(measure::now_ms)"
(
    cd "${FIXTURE_DIR}"
    SOLDR_CACHE_DIR="${CACHE}" soldr cargo build --release --offline
)
a_elapsed_ms="$(measure::elapsed_ms "${a_start_ms}")"

# No `soldr cache flush` between A and B — the daemon stays alive for
# the very next `soldr cargo build` in WORKTREE_B (same SOLDR_CACHE_DIR),
# so its in-memory depgraph serves the hits directly. On-disk
# durability is not required for the next command in the same session.
# See soldr#1156 (and the equivalent #1154 fix for build-then-check).

cache_after_a_bytes="$(measure::cache_bytes "${CACHE}")"

# --- Build worktree B (should hit because path-remap rewrites src paths) ---

b_start_ms="$(measure::now_ms)"
(
    cd "${WORKTREE_B}"
    SOLDR_CACHE_DIR="${CACHE}" soldr cargo build --release --offline
)
b_elapsed_ms="$(measure::elapsed_ms "${b_start_ms}")"

measure::write_cache_report "${CACHE}" "${WORKDIR}/warm-cache-report.json"
measure::copy_zccache_logs_from_report \
    "${WORKDIR}/warm-cache-report.json" \
    "${WORKDIR}/warm-zccache-logs"
b_hits="$(measure::cache_report_stat "${WORKDIR}/warm-cache-report.json" hits)"
b_misses="$(measure::cache_report_stat "${WORKDIR}/warm-cache-report.json" misses)"
b_hit_rate="$(measure::cache_report_stat "${WORKDIR}/warm-cache-report.json" hit_rate)"

SOLDR_CACHE_DIR="${CACHE}" soldr cache shutdown \
    --no-wait --json >"${WORKDIR}/worktree-shutdown.json" || true

cache_after_b_bytes="$(measure::cache_bytes "${CACHE}")"

# --- Measurement teardown ------------------------------------------

measure::stop_rss_poller
trap - EXIT

peak_daemon_rss="$(measure::peak_daemon_rss_bytes "${RSS_CSV}")"
peak_compile_rss="$(measure::peak_compile_rss_bytes "${RSS_CSV}")"

# A passing worktree-share row: cache_after_b_bytes ~= cache_after_a_bytes
# (no duplication) AND b_hit_rate close to 1.0. Bloat is the silent
# failure mode here, hence the explicit growth ratio.
if (( cache_after_a_bytes > 0 )); then
    growth_ratio="$(awk -v a="${cache_after_a_bytes}" -v b="${cache_after_b_bytes}" 'BEGIN{printf "%.4f", b/a}')"
else
    growth_ratio="0"
fi

# Speedup = a (cold) / b (warm-equivalent) (Nx). Guard against 0ms b.
if (( b_elapsed_ms > 0 )); then
    speedup="$(awk -v a="${a_elapsed_ms}" -v b="${b_elapsed_ms}" 'BEGIN { printf "%.2f", a / b }')"
else
    speedup="0.00"
fi

measure::emit_summary_json "${SCENARIO}" \
    "a_ms=${a_elapsed_ms}" \
    "b_ms=${b_elapsed_ms}" \
    "speedup=${speedup}" \
    "b_hits=${b_hits}" \
    "b_misses=${b_misses}" \
    "b_hit_rate=${b_hit_rate}" \
    "cache_after_a_bytes=${cache_after_a_bytes}" \
    "cache_after_b_bytes=${cache_after_b_bytes}" \
    "growth_ratio=${growth_ratio}" \
    "peak_daemon_rss_bytes=${peak_daemon_rss}" \
    "peak_compile_rss_bytes=${peak_compile_rss}"

measure::append_summary_md "| ${SCENARIO} | ${a_elapsed_ms} ms | ${b_elapsed_ms} ms | ${speedup}x | ${b_hits}/${b_misses} | ${b_hit_rate} | $(( peak_daemon_rss / 1024 / 1024 )) MiB |"
