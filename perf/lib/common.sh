# shellcheck shell=bash
# Common helpers for perf matrix workers. Source this file with
# `. "${LIB_DIR}/common.sh"` from a scenario script.
#
# Conventions
# -----------
# * Every function lives under a `measure::` namespace.
# * State (timestamps, PIDs, CSV paths) is kept in process-local
#   globals named `_MEASURE_*` so two callers in the same shell can
#   round-trip cleanly. Scenarios that fan out should source this
#   file in each subshell rather than share state.
# * Output for `$GITHUB_STEP_SUMMARY` is markdown; output for the
#   master aggregator is JSON on stdout.

# --- RSS sidecar ---------------------------------------------------

# measure::start_rss_poller <csv-path>
#
# Backgrounds a 1Hz `ps` loop that appends `epoch,pid,rss,vsz,comm`
# rows for every running zccache-daemon / rustc / cargo process. The
# poller PID is stashed so `measure::stop_rss_poller` can kill it.
measure::start_rss_poller() {
    local csv="$1"
    _MEASURE_RSS_CSV="${csv}"
    echo "epoch,pid,rss_kb,vsz_kb,comm" > "${csv}"
    (
        while true; do
            # `ps -A -o pid,rss,vsz,comm --no-headers` is GNU-flavoured;
            # ubuntu runners have it. macOS workers (v2+) will need a
            # different code path.
            local now
            now="$(date +%s)"
            ps -A -o pid=,rss=,vsz=,comm= 2>/dev/null \
                | awk -v t="${now}" '
                    $4 == "soldr-daemon" {
                        printf "%s,%s,%s,%s,%s\n", t, $1, $2, $3, $4
                    }
                    $4 ~ /^(zccache-daemon|zccache|rustc|cargo|soldr)$/ {
                        printf "%s,%s,%s,%s,%s\n", t, $1, $2, $3, $4
                    }' \
                >> "${csv}" || true
            sleep 1
        done
    ) &
    _MEASURE_RSS_PID="$!"
    # Detach so the poller survives `set -e` traps in the parent.
    disown "${_MEASURE_RSS_PID}" 2>/dev/null || true
}

# measure::stop_rss_poller
#
# Kills the background poller started by `start_rss_poller`. Safe to
# call when no poller is running.
measure::stop_rss_poller() {
    if [[ -n "${_MEASURE_RSS_PID:-}" ]]; then
        kill "${_MEASURE_RSS_PID}" 2>/dev/null || true
        wait "${_MEASURE_RSS_PID}" 2>/dev/null || true
        _MEASURE_RSS_PID=""
    fi
}

# measure::peak_daemon_rss_bytes <csv-path>
#
# Prints the largest zccache-daemon RSS observed in the CSV (in
# bytes). Prints `0` if no daemon rows are present.
measure::peak_daemon_rss_bytes() {
    local csv="$1"
    awk -F, '
        NR == 1 { next }
        $5 == "soldr-daemon" || $5 == "zccache-daemon" || $5 == "zccache" {
            by_epoch[$1] += $3 + 0
        }
        END {
            for (epoch in by_epoch) if (by_epoch[epoch] > peak) peak = by_epoch[epoch]
            print (peak ? peak : 0) * 1024
        }
    ' "${csv}"
}

# Peak aggregate RSS for every matching process at a sample instant. CI jobs
# are isolated; shared local hosts can contaminate this diagnostic.
measure::peak_process_tree_rss_bytes() {
    local csv="$1"
    awk -F, '
        NR == 1 { next }
        { by_epoch[$1] += $3 + 0 }
        END {
            for (epoch in by_epoch) if (by_epoch[epoch] > peak) peak = by_epoch[epoch]
            print (peak ? peak : 0) * 1024
        }
    ' "${csv}"
}

# measure::peak_compile_rss_bytes <csv-path>
#
# Peak rustc + cargo RSS seen across the whole CSV.
measure::peak_compile_rss_bytes() {
    local csv="$1"
    awk -F, '
        NR == 1 { next }
        $5 == "rustc" || $5 == "cargo" {
            kb = $3 + 0
            if (kb > peak) peak = kb
        }
        END { print (peak ? peak : 0) * 1024 }
    ' "${csv}"
}

# --- Disk footprint -------------------------------------------------

# measure::cache_bytes <cache-root>
#
# Total bytes under <cache-root>/cache/zccache. The standard soldr
# layout puts everything cache-related there; the scenario points
# $SOLDR_CACHE_DIR at the parent so the same path resolves on disk.
measure::cache_bytes() {
    local cache_root="$1"
    local zccache_dir="${cache_root}/cache/zccache"
    if [[ -d "${zccache_dir}" ]]; then
        # soldr#1942: the daemon writes metadata atomically -- create
        # `.metadata.bin.tmp-<pid>`, then rename it into place. When that
        # rename lands between du's readdir and its stat, du reports the
        # vanished path and exits non-zero, and under `pipefail` that fails
        # the whole scenario *after* a successful build.
        #
        # The file is supposed to disappear and its size is noise against a
        # cache-size metric, so tolerate it: du's total over what it did see
        # is the answer we want. `2>/dev/null` alone would not fix this --
        # the failure is the exit status crossing the pipe, not the message.
        local bytes
        bytes="$(du -sb "${zccache_dir}" 2>/dev/null | awk '{print $1}')" || true
        echo "${bytes:-0}"
    else
        echo 0
    fi
}

# --- Soldr stats wrappers -------------------------------------------

# measure::session_end_json <session-id-or-empty>
#
# Run `soldr session-end --json` and print the parsed JSON on stdout.
# When no session id is given soldr uses $ZCCACHE_SESSION_ID.
# Returns an empty object if the call fails (the scenario is still
# useful when, e.g., the daemon never started a session).
measure::session_end_json() {
    local id="${1:-}"
    local cmd=("soldr" "session-end" "--json")
    if [[ -n "${id}" ]]; then
        cmd+=("--id" "${id}")
    fi
    # soldr#3386: keep stderr instead of discarding it; forward it and, on
    # the {} fallback, say why.
    local err_file
    err_file="$(mktemp)"
    local out
    if out="$("${cmd[@]}" 2>"${err_file}")"; then
        measure::forward_stderr "soldr session-end" "${err_file}"
        echo "${out}"
    else
        local rc=$?
        measure::forward_stderr "soldr session-end" "${err_file}"
        echo "warning: soldr session-end --json failed (exit ${rc}); using {}: $(measure::excerpt "${err_file}")" >&2
        echo "{}"
    fi
    rm -f "${err_file}"
}

# measure::excerpt <file> — first 500 bytes of <file>, one line.
measure::excerpt() {
    local text
    text="$(head -c 500 "$1" 2>&1 | tr '\n' ' ' | sed 's/  */ /g; s/^ //; s/ $//')"
    printf '%s' "${text:-<empty>}"
}

# measure::forward_stderr <prefix> <file> — echo each non-empty line of
# <file> to stderr, prefixed (soldr#3389 always-forward contract).
measure::forward_stderr() {
    local prefix="$1" file="$2" line
    [[ -s "${file}" ]] || return 0
    while IFS= read -r line || [[ -n "${line}" ]]; do
        [[ -n "${line}" ]] && printf '%s: %s\n' "${prefix}" "${line}" >&2
    done < "${file}"
    return 0
}

# measure::write_cache_report <cache-root> <json-path>
#
# Persist `soldr cache report --json` for <cache-root>. On failure, write
# an empty object so callers still emit a result.json and the evaluator can
# fail with BAD-STATS instead of losing the scenario output.
measure::write_cache_report() {
    local cache_root="$1"
    local out="$2"
    # soldr#3386: stderr is kept in the scenario log beside the report.
    if SOLDR_CACHE_DIR="${cache_root}" soldr cache report --json > "${out}" 2>"${out}.stderr"; then
        measure::forward_stderr "soldr cache report" "${out}.stderr"
    else
        local rc=$?
        measure::forward_stderr "soldr cache report" "${out}.stderr"
        echo "warning: soldr cache report --json failed (exit ${rc}); wrote {} to ${out}: $(measure::excerpt "${out}.stderr")" >&2
        printf '{}\n' > "${out}"
    fi
}

# measure::cache_report_stat <json-path> <stat-key>
#
# Read a hit/miss/rate field from `soldr cache report --json`. Supports both
# direct zccache stats and older nested `{ "stats": ... }` shapes.
measure::cache_report_stat() {
    local report="$1"
    local key="$2"
    jq -r --arg k "${key}" \
        '.last_session.stats[$k] // .last_session[$k] // 0' \
        "${report}" 2>/dev/null || echo 0
}

# measure::copy_zccache_logs_from_report <json-path> <dest-dir>
#
# Copy the authoritative zccache logs directory referenced by a cache report.
# This follows private-daemon paths such as
# cache/zccache/private/<daemon>/logs instead of assuming cache/zccache/logs.
measure::copy_zccache_logs_from_report() {
    local report="$1"
    local dest="$2"
    local stats_path
    stats_path="$(jq -r '.session_stats_path // empty' "${report}" 2>/dev/null || true)"
    if [[ -z "${stats_path}" ]]; then
        return 0
    fi
    local logs_dir
    logs_dir="$(dirname -- "${stats_path}")"
    if [[ -d "${logs_dir}" ]]; then
        rm -rf "${dest}"
        cp -R "${logs_dir}" "${dest}"
    fi
}

# --- Wall-time --------------------------------------------------------

# measure::now_ms
measure::now_ms() {
    if [[ -r /proc/uptime ]]; then
        awk '{ printf "%d\n", $1 * 1000 }' /proc/uptime
    else
        python3 -c 'import time; print(time.monotonic_ns() // 1000000)'
    fi
}

# measure::elapsed_ms <start-ms>
measure::elapsed_ms() {
    local start="$1"
    local now
    now="$(measure::now_ms)"
    echo $(( now - start ))
}

# Prints `<median> <median-absolute-deviation>` for integer samples.
measure::median_and_mad() {
    local -a sorted deviations
    # bash 3.2 has no `mapfile`; perf-matrix.yml notes the mac rows land
    # here once this file is cross-platform, so it must not need bash 4.
    sorted=()
    while IFS= read -r sorted_value; do
        sorted+=("${sorted_value}")
    done < <(printf '%s
' "$@" | sort -n)
    local count="${#sorted[@]}"
    if (( count == 0 )); then
        echo "0 0"
        return
    fi
    local median="${sorted[$((count / 2))]}" value delta
    for value in "${sorted[@]}"; do
        delta=$(( value - median ))
        (( delta < 0 )) && delta=$(( -delta ))
        deviations+=("${delta}")
    done
    # Sorted into a NEW array deliberately: `deviations=()` before the loop
    # would run before the process substitution reads it, sorting nothing.
    local -a sorted_deviations=()
    while IFS= read -r deviation_value; do
        sorted_deviations+=("${deviation_value}")
    done < <(printf '%s
' "${deviations[@]}" | sort -n)
    echo "${median} ${sorted_deviations[$((count / 2))]}"
}

# Acquire dependencies outside measured intervals. Timed commands are offline.
measure::prefetch_locked() {
    local fixture_dir="$1"
    (cd "${fixture_dir}" && soldr cargo metadata \
        --format-version=1 >/dev/null)
}

# --- Summary emission -----------------------------------------------

# measure::emit_summary_json <scenario> <key=value>...
#
# Prints a single JSON object on stdout with the provided key/value
# pairs (all values are emitted as strings unless they match a
# number-only regex, in which case they are emitted as JSON numbers).
# A `scenario` key is always included.
measure::emit_summary_json() {
    local scenario="$1"; shift
    local first=1
    printf '{"scenario":"%s"' "${scenario}"
    for kv in "$@"; do
        local key="${kv%%=*}"
        local value="${kv#*=}"
        printf ','
        if [[ "${value}" =~ ^-?[0-9]+(\.[0-9]+)?$ ]]; then
            printf '"%s":%s' "${key}" "${value}"
        else
            # Naive JSON-string escape: backslash + double quote.
            local escaped="${value//\\/\\\\}"
            escaped="${escaped//\"/\\\"}"
            printf '"%s":"%s"' "${key}" "${escaped}"
        fi
        first=0
    done
    printf '}\n'
}

# measure::append_summary_md <table-row>
#
# Append a single markdown row to $GITHUB_STEP_SUMMARY when running
# inside a GHA worker. No-op locally so scripts stay testable.
measure::append_summary_md() {
    if [[ -n "${GITHUB_STEP_SUMMARY:-}" ]]; then
        echo "$1" >> "${GITHUB_STEP_SUMMARY}"
    fi
}

# measure::shutdown_cache_dir <cache-root>
#
# Stop the soldr-daemon that owns <cache-root> and wait for it to exit.
# Its JSON report goes to stderr with the rest of its output, so the log
# shows every shutdown and callers' stdout stays clean. Best-effort:
# always returns 0 so teardown cannot fail the calling script.
measure::shutdown_cache_dir() {
    local cache_root="$1"
    if command -v soldr >/dev/null 2>&1; then
        SOLDR_CACHE_DIR="${cache_root}" soldr cache shutdown \
            --shutdown-timeout-seconds 15 --json >&2 || true
    fi
    return 0
}

# measure::reset_cache_dir <cache-root>
#
# Wipe a soldr cache root so the next build starts cold. Stops the
# daemon first so we do not race the file system.
measure::reset_cache_dir() {
    local cache_root="$1"
    measure::shutdown_cache_dir "${cache_root}"
    rm -rf "${cache_root}/cache" "${cache_root}/bin" 2>/dev/null || true
    mkdir -p "${cache_root}"
}

# measure::register_soldr_root <work-dir> <cache-root>
#
# Record a soldr cache root that a benchmark cell is about to use, so
# `measure::teardown_work_dir` can stop its daemon before deleting the
# work dir. Persisted in a FILE (<work-dir>/.soldr-roots), not a shell
# array: callers run inside `$(...)` subshells where array appends are
# lost. Duplicates are fine; they are removed on read.
measure::register_soldr_root() {
    local work_dir="$1" cache_root="$2"
    mkdir -p "${work_dir}"
    printf '%s\n' "${cache_root}" >> "${work_dir}/.soldr-roots"
}

# measure::teardown_work_dir <work-dir>
#
# EXIT-trap body for benchmark scripts (soldr#3607). Every soldr cell
# auto-starts a soldr-daemon that owns its SOLDR_CACHE_DIR; deleting the
# work dir under a live daemon raced it (`rm: cannot remove ...:
# Directory not empty`) and leaked the daemon on the runner. Shut down
# each registered root first, then remove the dir, retrying once. The
# results are already produced by now, so this is best-effort and always
# returns 0.
measure::teardown_work_dir() {
    local work_dir="$1" root
    if [[ -f "${work_dir}/.soldr-roots" ]]; then
        while IFS= read -r root; do
            [[ -n "${root}" ]] && measure::shutdown_cache_dir "${root}"
        done < <(sort -u "${work_dir}/.soldr-roots")
    fi
    if ! rm -rf "${work_dir}"; then
        sleep 2
        rm -rf "${work_dir}" \
            || echo "warning: could not remove ${work_dir} (soldr#3607); leaving it behind" >&2
    fi
    return 0
}

# measure::clear_inherited_cache_env
#
# The workflow is bootstrapped by setup-soldr, which exports wrapper and
# cache variables for the checkout build. Managed soldr invocations
# reject those inherited values, so each benchmark script boundary
# starts clean and then chooses its own private cache root.
#
# A Forge runner also exports its persistent store (ZCCACHE_CACHE_DIR with
# FORGE_NODE_CACHE=1), which hosts the embedded store whatever
# SOLDR_CACHE_DIR says. Leaving it set makes a "cold" build warm and
# splits the session stats from the report (soldr#5220). Keep this list in
# step with INHERITED_CACHE_KEYS in bench/parent_cache_bench.py.
measure::clear_inherited_cache_env() {
    unset ZCCACHE_CACHE_DIR \
          ZCCACHE_SHARED_DIR \
          ZCCACHE_SESSION_ID \
          ZCCACHE_SCOPE \
          FORGE_NODE_CACHE \
          SOLDR_FORGE_NODE_CACHE_DIR \
          SOLDR_MANAGED_ZCCACHE_CACHE_DIR \
          SOLDR_ZCCACHE_PRIVATE \
          SOLDR_SCOPE \
          SCCACHE_DIR \
          RUSTC_WRAPPER \
          SOLDR_RUSTC_WRAPPER \
          SOLDR_CACHE_DIR \
          SOLDR_TARGET_CACHE_DIR \
          SOLDR_TARGET_CACHE_BUNDLE_DIR \
          SOLDR_TARGET_CACHE_MODE \
          SOLDR_TARGET_CACHE_PROFILE \
          SOLDR_TARGET_CACHE_BACKEND \
          SOLDR_TARGET_CACHE_COMPRESS \
          SOLDR_TARGET_CACHE_COMPRESS_LEVEL \
          SOLDR_BUILD_CACHE_MODE \
          SETUP_SOLDR_BUILD_CACHE_MODE
}

# --- Benchmark hygiene helpers (soldr#4641) ------------------------

# measure::runner_metadata_json [target-dir]
#
# Emit compact JSON recording the runner identity, CPU count, kernel, and
# filesystem type of the target directory so published cells never mix
# incomparable environments.
measure::runner_metadata_json() {
    local target_dir="${1:-.}"
    local runner="${RUNNER_NAME:-${HOSTNAME:-$(uname -n)}}"
    local runner_os="${RUNNER_OS:-$(uname -s)}"
    local arch
    arch="$(uname -m)"
    local fs_type
    fs_type="$(df -T "${target_dir}" 2>/dev/null | awk 'NR==2 {print $2}')" # stdio-ok: portable fs-type probe
    [[ -n "${fs_type}" ]] || fs_type="unknown"
    local cpus
    cpus="$(nproc 2>/dev/null || sysctl -n hw.ncpu 2>/dev/null || echo 0)" # stdio-ok: portable CPU count probe
    printf '{"runner":"%s","os":"%s","arch":"%s","filesystem":"%s","cpus":%s}\n' \
        "${runner}" "${runner_os}" "${arch}" "${fs_type}" "${cpus}"
}

# measure::assert_clean_target_dir <target-dir>
#
# Guard against a pre-created target dir silently contaminating a "clean
# target" cell (soldr#4641). Fails loudly if <target-dir> already exists.
measure::assert_clean_target_dir() {
    local target_dir="$1"
    if [[ -e "${target_dir}" ]]; then
        echo "error: clean-target cell requires absent target dir, found ${target_dir} (soldr#4641)" >&2
        return 1
    fi
}

# measure::assert_binary_hash_equal <cold-bin> <warm-bin>
#
# Verify that a cached/warm build produced a byte-identical executable to the
# cold reference build (soldr#4641).
measure::assert_binary_hash_equal() {
    local cold_bin="$1" warm_bin="$2"
    local h1 h2
    h1="$(sha256sum "${cold_bin}" | awk '{print $1}')"
    h2="$(sha256sum "${warm_bin}" | awk '{print $1}')"
    if [[ "${h1}" != "${h2}" ]]; then
        echo "error: cached binary hash mismatch (${h1} != ${h2}) between ${cold_bin} and ${warm_bin} (soldr#4641)" >&2
        return 1
    fi
}

# measure::median_and_mad_ms <ms-1> [ms-2 ...]
#
# Print JSON `{"n":N,"median_ms":M,"mad_ms":D}` for a series of millisecond
# timings (soldr#4641).
measure::median_and_mad_ms() {
    python3 - "$@" <<'PY'
import json, statistics, sys
vals = [float(x) for x in sys.argv[1:]]
if not vals:
    print(json.dumps({"n": 0, "median_ms": 0.0, "mad_ms": 0.0}))
else:
    med = statistics.median(vals)
    mad = statistics.median([abs(v - med) for v in vals])
    print(json.dumps({"n": len(vals), "median_ms": round(med, 3), "mad_ms": round(mad, 3)}))
PY
}
