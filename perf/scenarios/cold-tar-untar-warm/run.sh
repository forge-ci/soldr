#!/usr/bin/env bash
# Scenario: cold build, snapshot the cache via tar, untar into a
# fresh cache root, warm build against the restored state.
#
# Isolates pure archive fidelity from any GitHub Actions cache layer:
# if this row is green and `cold-teardown-warm` (a future cross-job
# scenario) is red, the problem is GHA's cache key/scope, not soldr.
#
# Usage: run.sh <fixture-workdir>
set -euo pipefail

if (( $# != 1 )); then
    echo "usage: run.sh <fixture-workdir>" >&2
    exit 2
fi

FIXTURE_DIR="$1"
SCENARIO="cold-tar-untar-warm"

HERE="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=../../lib/common.sh
. "${HERE}/../../lib/common.sh"
measure::clear_inherited_cache_env

WORKDIR="$(cd -- "${FIXTURE_DIR}/.." && pwd)"
CACHE_COLD="${WORKDIR}/cache-cold"
CACHE_WARM="${WORKDIR}/cache-warm"
# Round 2a: swap raw tar for `soldr save`/`soldr load`. Output is
# zstd-compressed (`.tar.zst`) and bundles both the cache tree and a
# content-verified source-mtime snapshot — so warm cargo fingerprints
# don't blow up on the first stat after `cargo clean`.
SNAPSHOT="${WORKDIR}/cache-snapshot.tar.zst"
RSS_CSV="${WORKDIR}/rss-${SCENARIO}.csv"

echo "scenario: using soldr cache save/load (round 2a)" >&2

mkdir -p "${CACHE_COLD}" "${CACHE_WARM}"
measure::prefetch_locked "${FIXTURE_DIR}"

measure::start_rss_poller "${RSS_CSV}"
trap 'measure::stop_rss_poller' EXIT

# --- Cold build ----------------------------------------------------

cold_start_ms="$(measure::now_ms)"
(
    cd "${FIXTURE_DIR}"
    SOLDR_CACHE_DIR="${CACHE_COLD}" soldr cargo build --release --offline
)
cold_elapsed_ms="$(measure::elapsed_ms "${cold_start_ms}")"

# Capture zccache's own cache report for cold side (symmetric with
# warm) so round 2 can compare entry counts / sizes before flush.
measure::write_cache_report "${CACHE_COLD}" "${WORKDIR}/cold-cache-report.json"

# Flush + shutdown so the depgraph snapshot is durable before tar.
SOLDR_CACHE_DIR="${CACHE_COLD}" soldr cache flush --json >/dev/null 2>&1 || true
SOLDR_CACHE_DIR="${CACHE_COLD}" soldr cache shutdown \
    --no-wait --json >"${WORKDIR}/cold-shutdown.json" || true

# Copy zccache's per-session logs out of the cache tree (daemon is
# now gone) so the upload-artifact glob picks them up.
measure::copy_zccache_logs_from_report \
    "${WORKDIR}/cold-cache-report.json" \
    "${WORKDIR}/cold-zccache-logs"

cold_cache_bytes="$(measure::cache_bytes "${CACHE_COLD}")"

# --- Snapshot ------------------------------------------------------

# `soldr save` bundles the contents of --cache-dir into <out> under
# the archive's top-level `cache/` prefix. Pointing it at
# ${CACHE_COLD}/cache preserves the exact on-disk layout the raw
# `tar -C ${CACHE_COLD} -czf snap cache` round 1 used, so the warm
# side sees ${CACHE_WARM}/cache/... after load, matching what
# SOLDR_CACHE_DIR=${CACHE_WARM} expects.
soldr save \
    --cache-dir "${CACHE_COLD}/cache" \
    --workspace "${FIXTURE_DIR}" \
    --out "${SNAPSHOT}" \
    --json >"${WORKDIR}/save-report.json"
tar_bytes="$(wc -c <"${SNAPSHOT}")"

# --- Restore into a clean cache dir --------------------------------

# Symmetric: --cache-dir ${CACHE_WARM}/cache makes `soldr load`
# strip the archive's `cache/` prefix and lay everything back under
# ${CACHE_WARM}/cache/... `soldr load` creates the dir if missing,
# so the earlier `mkdir -p ${CACHE_WARM}` (kept for clarity) is
# redundant but harmless.
soldr load \
    --archive "${SNAPSHOT}" \
    --cache-dir "${CACHE_WARM}/cache" \
    --workspace "${FIXTURE_DIR}" \
    --json >"${WORKDIR}/load-report.json"

# Force cargo to think every unit needs to be recompiled. soldr will
# then ask zccache for each unit; hit rate measures restore fidelity.
(cd "${FIXTURE_DIR}" && cargo clean >/dev/null 2>&1)

# --- Warm build ----------------------------------------------------

warm_start_ms="$(measure::now_ms)"
(
    cd "${FIXTURE_DIR}"
    SOLDR_CACHE_DIR="${CACHE_WARM}" soldr cargo build --release --offline
)
warm_elapsed_ms="$(measure::elapsed_ms "${warm_start_ms}")"

# Copy zccache's per-session logs out of the cache tree so the
# upload-artifact glob picks them up. We do this for both cold (after
# cold flush+shutdown above) and warm (here) — round 1 wants ground-
# truth fingerprint data to drive round 2's hypothesis.
measure::write_cache_report "${CACHE_WARM}" "${WORKDIR}/warm-cache-report.json"
measure::copy_zccache_logs_from_report \
    "${WORKDIR}/warm-cache-report.json" \
    "${WORKDIR}/warm-zccache-logs"

# Pull stats from the cache report instead of `session-end`: the parent shell
# does not inherit the child build's ZCCACHE_SESSION_ID.
warm_hits="$(measure::cache_report_stat "${WORKDIR}/warm-cache-report.json" hits)"
warm_misses="$(measure::cache_report_stat "${WORKDIR}/warm-cache-report.json" misses)"
warm_hit_rate="$(measure::cache_report_stat "${WORKDIR}/warm-cache-report.json" hit_rate)"
warm_stats_source="cache-report"

SOLDR_CACHE_DIR="${CACHE_WARM}" soldr cache shutdown \
    --no-wait --json >"${WORKDIR}/warm-shutdown.json" || true

warm_cache_bytes="$(measure::cache_bytes "${CACHE_WARM}")"

# --- Measurement teardown ------------------------------------------

measure::stop_rss_poller
trap - EXIT

peak_daemon_rss="$(measure::peak_daemon_rss_bytes "${RSS_CSV}")"
peak_compile_rss="$(measure::peak_compile_rss_bytes "${RSS_CSV}")"

# Speedup = cold / warm (Nx). 0 warm_ms means a measurement bug, not a
# win — emit 0 instead of inf so the evaluate gate can flag it.
if (( warm_elapsed_ms > 0 )); then
    speedup="$(awk -v c="${cold_elapsed_ms}" -v w="${warm_elapsed_ms}" 'BEGIN { printf "%.2f", c / w }')"
else
    speedup="0.00"
fi

# --- Emit -----------------------------------------------------------

measure::emit_summary_json "${SCENARIO}" \
    "cold_ms=${cold_elapsed_ms}" \
    "warm_ms=${warm_elapsed_ms}" \
    "speedup=${speedup}" \
    "warm_hits=${warm_hits}" \
    "warm_misses=${warm_misses}" \
    "warm_hit_rate=${warm_hit_rate}" \
    "warm_stats_source=${warm_stats_source}" \
    "cold_cache_bytes=${cold_cache_bytes}" \
    "warm_cache_bytes=${warm_cache_bytes}" \
    "tarball_bytes=${tar_bytes}" \
    "archive_mode=soldr-save-load" \
    "peak_daemon_rss_bytes=${peak_daemon_rss}" \
    "peak_compile_rss_bytes=${peak_compile_rss}"

measure::append_summary_md "| ${SCENARIO} | ${cold_elapsed_ms} ms | ${warm_elapsed_ms} ms | ${speedup}x | ${warm_hits}/${warm_misses} | ${warm_hit_rate} | $(( peak_daemon_rss / 1024 / 1024 )) MiB |"
