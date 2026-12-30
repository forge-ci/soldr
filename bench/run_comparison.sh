#!/usr/bin/env bash
# Runs the README-facing bare cargo vs sccache vs soldr comparison
# benchmarks and emits benchmark-output/comparison.json.

set -euo pipefail

HERE="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd -- "${HERE}/.." && pwd)"
# shellcheck source=../perf/lib/common.sh
. "${REPO_ROOT}/perf/lib/common.sh"

OUT_DIR="${REPO_ROOT}/benchmark-output"
WORK_DIR="$(mktemp -d)"
WORKTREES_TO_REMOVE=()
CREATED_PROJECT=""
COMPARISON_BUILD_TIMEOUT_SECONDS="${COMPARISON_BUILD_TIMEOUT_SECONDS:-60}"
# soldr#4632: timed samples per warm and worktree-share cell (median published).
# Cold stays one sample by default: each cold sample is a full uncached build
# for every tool, and five of those do not fit the job's time budget.
COMPARISON_SAMPLES="${COMPARISON_SAMPLES:-5}"
COMPARISON_COLD_SAMPLES="${COMPARISON_COLD_SAMPLES:-1}"
BENCH_PYTHON="${BENCH_PYTHON:-python3}"
# When set, measure_command also writes the build's output to this file so
# bench/hit_counts.py can read the soldr cache summary (soldr#4632).
CELL_LOG=""
trap 'for wt in "${WORKTREES_TO_REMOVE[@]:-}"; do git -C "${REPO_ROOT}" worktree remove --force "$wt" >&2 || true; done; measure::teardown_work_dir "${WORK_DIR}"' EXIT

mkdir -p "${OUT_DIR}"

# Keep setup-soldr's toolchain/PATH benefits, but remove wrapper and cache
# state so each comparison cell owns its cache and target dirs.
measure::clear_inherited_cache_env

now_ms() { date +%s%3N; }

elapsed_ms() {
    local start="$1"
    local end
    end="$(now_ms)"
    echo "$(( end - start ))"
}

dir_size_bytes() {
    local path="$1"
    if [[ ! -d "${path}" ]]; then
        echo 0
        return
    fi
    if du -sb "${path}" >/dev/null 2>&1; then
        du -sb "${path}" | awk '{print $1}'
    else
        find "${path}" -type f -printf '%s\n' 2>/dev/null | awk '{sum += $1} END {print sum + 0}'
    fi
}

json_escape() {
    jq -Rn --arg v "$1" '$v'
}

append_result() {
    local benchmark="$1"
    local fixture="$2"
    local scenario_key="$3"
    local scenario="$4"
    local mode="$5"
    local tool="$6"
    local tool_label="$7"
    local command_text="$8"
    local wall_ms="$9"
    local cache_bytes="${10}"
    local project_path="${11}"
    # soldr#3802: one-time tool provisioning, timed outside wall_ms. JSON null
    # for bare cargo / sccache and for every non-cold scenario.
    local provision_ms="${12:-null}"
    local provision_bytes="${13:-null}"
    # soldr#4632: cache hit counts from bench/hit_counts.py parse (null for
    # bare cargo / sccache), and every timed sample behind the median wall_ms.
    local counts_json="${14:-}"
    local samples_json="${15:-[${wall_ms}]}"
    if [[ -z "${counts_json}" ]]; then
        counts_json='{"hits":null,"misses":null,"missed_crates":null}'
    fi

    jq -c --argjson counts "${counts_json}" --argjson samples "${samples_json}" \
        --argjson runner "${RUNNER_JSON:-null}" \
        '. + $counts + {samples: ($samples | length), samples_ms: $samples, runner: $runner}' \
        >>"${RESULTS_JSONL}" <<EOF
{"benchmark":$(json_escape "$benchmark"),"fixture":$(json_escape "$fixture"),"scenario_key":$(json_escape "$scenario_key"),"scenario":$(json_escape "$scenario"),"mode":$(json_escape "$mode"),"tool":$(json_escape "$tool"),"tool_label":$(json_escape "$tool_label"),"command":$(json_escape "$command_text"),"wall_ms":${wall_ms},"cache_bytes":${cache_bytes},"provision_ms":${provision_ms},"provision_bytes":${provision_bytes},"cache_scope":$(json_escape "tool-isolated-after-measured-run"),"project_path":$(json_escape "$project_path")}
EOF
}

run_logged() {
    local label="$1"
    shift
    echo "+ $label" >&2
    "$@" >&2
}

measure_command() {
    local label="$1"
    shift
    local t0 rc elapsed
    echo "::group::comparison ${label}" >&2
    echo "+ $*" >&2
    t0="$(now_ms)"
    set +e
    if [[ -n "${CELL_LOG}" ]]; then
        mkdir -p "$(dirname -- "${CELL_LOG}")"
        "$@" 2>&1 | tee "${CELL_LOG}" >&2
        rc=${PIPESTATUS[0]}
    else
        "$@" >&2
        rc=$?
    fi
    set -e
    elapsed="$(elapsed_ms "${t0}")"
    if (( rc == 0 )); then
        echo "comparison ${label}: ok (${elapsed} ms)" >&2
        echo "::endgroup::" >&2
        echo "${elapsed}"
    else
        echo "comparison ${label}: FAILED (rc=${rc}, ${elapsed} ms) - recording 0" >&2
        echo "::endgroup::" >&2
        echo "0"
    fi
}

median_ms() {
    printf '%s\n' "$@" | sort -n | awk 'NF { values[NR] = $1 } END { if (NR == 0) print 0; else print values[int((NR + 1) / 2)] }'
}

# JSON array of the timed samples, in run order.
samples_json() {
    printf '%s\n' "$@" | jq -cs '.'
}

# Compact one-line hit counts for a soldr cell's sample logs; empty for the
# other tools, which append_result turns into nulls (soldr#4632).
cell_counts() {
    local tool="$1"
    shift
    if [[ "${tool}" == "soldr" ]]; then
        "${BENCH_PYTHON}" "${HERE}/hit_counts.py" parse "$@"
    fi
}

# Directory that holds one canonical extraction of each tarball
# fixture. Populated lazily by make_fixture_project on first hit; every
# subsequent cell for the same fixture cp -a's from here. See #1158.
FIXTURE_SEED_ROOT="${WORK_DIR}/fixture-seeds"

make_fixture_project() {
    local fixture="$1"
    local dest="$2"
    mkdir -p "${dest}"
    if [[ "${fixture}" == "soldr" ]]; then
        git -C "${REPO_ROOT}" worktree add --detach "${dest}/soldr" HEAD >/dev/null
        WORKTREES_TO_REMOVE+=("${dest}/soldr")
        CREATED_PROJECT="${dest}/soldr"
    else
        # #1158: extract the tarball once per fixture into a seed dir,
        # then copy into each cell instead of re-decompressing every
        # time. 24 calls per Benchmark Stats run -> 22 cp -a's instead
        # of 22 tar extracts on the hot path.
        local seed="${FIXTURE_SEED_ROOT}/${fixture}"
        if [[ ! -d "${seed}/${fixture}" ]]; then
            mkdir -p "${seed}"
            bash "${REPO_ROOT}/perf/lib/extract.sh" "${fixture}" "${seed}" >/dev/null
        fi
        cp -a "${seed}/${fixture}" "${dest}/"
        CREATED_PROJECT="${dest}/${fixture}"
    fi
}

tool_label() {
    case "$1" in
        bare) echo "Bare cargo" ;;
        sccache) echo "sccache" ;;
        soldr) echo "soldr" ;;
        *) echo "$1" ;;
    esac
}

command_text() {
    case "$1" in
        bare) echo "cargo build --release" ;;
        sccache) echo "RUSTC_WRAPPER=sccache cargo build --release" ;;
        soldr) echo "soldr cargo build --release" ;;
        *) echo "$1" ;;
    esac
}

run_with_timeout() {
    local seconds="$1"
    shift
    if command -v timeout >/dev/null 2>&1; then
        timeout --kill-after=15s --preserve-status "${seconds}s" "$@"
    else
        "$@"
    fi
}

run_build() {
    local tool="$1"
    local project="$2"
    local cache_dir="$3"
    local target_dir="$4"
    case "${tool}" in
        bare)
            (cd "${project}" && CARGO_TARGET_DIR="${target_dir}" run_with_timeout "${COMPARISON_BUILD_TIMEOUT_SECONDS}" cargo build --release)
            ;;
        sccache)
            mkdir -p "${cache_dir}"
            # soldr-lint-ci: allow managed-build-defaults -- explicit sccache comparison against Soldr
            (cd "${project}" && SCCACHE_DIR="${cache_dir}" RUSTC_WRAPPER=sccache CARGO_TARGET_DIR="${target_dir}" run_with_timeout "${COMPARISON_BUILD_TIMEOUT_SECONDS}" cargo build --release)
            ;;
        soldr)
            mkdir -p "${cache_dir}"
            # soldr#3607: the build auto-starts a daemon owning this root; the
            # EXIT trap must stop it before deleting WORK_DIR.
            measure::register_soldr_root "${WORK_DIR}" "${cache_dir}"
            (cd "${project}" && SOLDR_CACHE_DIR="${cache_dir}" CARGO_TARGET_DIR="${target_dir}" run_with_timeout "${COMPARISON_BUILD_TIMEOUT_SECONDS}" soldr cargo build --release)
            ;;
        *)
            echo "unknown tool: ${tool}" >&2
            return 2
            ;;
    esac
}

# soldr#3802: pay soldr's one-time tool provisioning (linker-driver LLVM, shims,
# cmake/ninja) before the timed build, under the IDENTICAL env run_build uses
# (same SOLDR_CACHE_DIR, CARGO_TARGET_DIR and PATH) so the build finds exactly
# what prepare put there. The compile cache stays empty: prepare starts no daemon.
run_prepare() {
    local project="$1"
    local cache_dir="$2"
    local target_dir="$3"
    local unpinned=()
    if [[ ! -f "${project}/rust-toolchain.toml" && ! -f "${project}/rust-toolchain" ]]; then
        unpinned=(--allow-unpinned)
    fi
    mkdir -p "${cache_dir}"
    measure::register_soldr_root "${WORK_DIR}" "${cache_dir}"
    (cd "${project}" && SOLDR_CACHE_DIR="${cache_dir}" CARGO_TARGET_DIR="${target_dir}" run_with_timeout "${COMPARISON_BUILD_TIMEOUT_SECONDS}" soldr ${unpinned[@]+"${unpinned[@]}"} toolchain prepare)
}

clean_project() {
    local project="$1"
    local target_dir="$2"
    (cd "${project}" && CARGO_TARGET_DIR="${target_dir}" cargo clean >/dev/null 2>&1 || true)
    rm -rf "${target_dir}"
}

# Prints "<wall_ms> <cache_bytes> <provision_ms> <provision_bytes>"; the last
# two are "null" except for soldr, whose tools are pre-provisioned (soldr#3802).
measure_cold() {
    local benchmark="$1"
    local fixture="$2"
    local tool="$3"
    local samples=()
    local cache_bytes=0
    local provision_ms=null
    local provision_bytes=null
    local logs=()
    for idx in $(seq 1 "${COMPARISON_COLD_SAMPLES}"); do
        local cell="${WORK_DIR}/${benchmark}/cold/${tool}/${idx}"
        local project cache target ms
        make_fixture_project "${fixture}" "${cell}/src"
        project="${CREATED_PROJECT}"
        cache="${cell}/cache"
        target="${cell}/target"
        if [[ "${tool}" == "soldr" ]]; then
            provision_ms="$(measure_command "${benchmark} cold ${tool} provision ${idx}" run_prepare "${project}" "${cache}" "${target}")"
            provision_bytes="$(dir_size_bytes "${cache}")"
        fi
        CELL_LOG="${cell}/build.log"
        ms="$(measure_command "${benchmark} cold ${tool} sample ${idx}" run_build "${tool}" "${project}" "${cache}" "${target}")"
        CELL_LOG=""
        logs+=("${cell}/build.log")
        samples+=("${ms}")
        cache_bytes="$(dir_size_bytes "${cache}")"
        if [[ "${provision_bytes}" != "null" ]]; then
            # The root after the build still holds the provisioned tools; report
            # only what the build itself added so cache_bytes is not inflated.
            cache_bytes=$(( cache_bytes > provision_bytes ? cache_bytes - provision_bytes : 0 ))
        fi
    done
    printf '%s %s %s %s %s %s\n' "$(median_ms "${samples[@]}")" "${cache_bytes}" "${provision_ms}" "${provision_bytes}" "$(samples_json "${samples[@]}")" "$(cell_counts "${tool}" "${logs[@]}")"
}

measure_warm() {
    local benchmark="$1"
    local fixture="$2"
    local tool="$3"
    local cell="${WORK_DIR}/${benchmark}/warm/${tool}"
    local project cache target
    make_fixture_project "${fixture}" "${cell}/src"
    project="${CREATED_PROJECT}"
    cache="${cell}/cache"
    target="${cell}/target"
    run_logged "${benchmark} warm ${tool} populate" run_build "${tool}" "${project}" "${cache}" "${target}"
    local samples=() logs=() idx
    for idx in $(seq 1 "${COMPARISON_SAMPLES}"); do
        clean_project "${project}" "${target}"
        CELL_LOG="${cell}/logs/sample-${idx}.log"
        samples+=("$(measure_command "${benchmark} warm ${tool} sample ${idx}" run_build "${tool}" "${project}" "${cache}" "${target}")")
        CELL_LOG=""
        logs+=("${cell}/logs/sample-${idx}.log")
    done
    printf '%s %s %s %s\n' "$(median_ms "${samples[@]}")" "$(dir_size_bytes "${cache}")" "$(samples_json "${samples[@]}")" "$(cell_counts "${tool}" "${logs[@]}")"
}

# Target dir for a sibling project. "external" puts it beside the project, as
# bosn, Docker and ci/perf_local.py do; "intree" uses <project>/target, where
# OUT_DIR lies under the remapped worktree root (soldr#4632, #4627).
sibling_target() {
    local layout="$1" project="$2" outside="$3"
    if [[ "${layout}" == "intree" ]]; then
        echo "${project}/target"
    else
        echo "${outside}"
    fi
}

measure_worktree_share() {
    local benchmark="$1"
    local fixture="$2"
    local tool="$3"
    local layout="${4:-external}"
    local scenario="worktree-share"
    if [[ "${layout}" == "intree" ]]; then
        scenario="worktree-share-intree"
    fi
    local cell="${WORK_DIR}/${benchmark}/${scenario}/${tool}"
    local project_a project_b cache target_a target_b
    make_fixture_project "${fixture}" "${cell}/src-a"
    project_a="${CREATED_PROJECT}"
    cache="${cell}/cache"
    target_a="$(sibling_target "${layout}" "${project_a}" "${cell}/target-a")"
    run_logged "${benchmark} ${scenario} ${tool} populate A" run_build "${tool}" "${project_a}" "${cache}" "${target_a}"
    # Every sample is a fresh sibling at a new path with a fresh target dir:
    # reusing B would let later samples hit B's own entries instead of A's.
    local samples=() logs=() idx
    for idx in $(seq 1 "${COMPARISON_SAMPLES}"); do
        make_fixture_project "${fixture}" "${cell}/src-b-${idx}"
        project_b="${CREATED_PROJECT}"
        target_b="$(sibling_target "${layout}" "${project_b}" "${cell}/target-b-${idx}")"
        CELL_LOG="${cell}/logs/sample-${idx}.log"
        samples+=("$(measure_command "${benchmark} ${scenario} ${tool} build B sample ${idx}" run_build "${tool}" "${project_b}" "${cache}" "${target_b}")")
        CELL_LOG=""
        logs+=("${cell}/logs/sample-${idx}.log")
    done
    printf '%s %s %s %s\n' "$(median_ms "${samples[@]}")" "$(dir_size_bytes "${cache}")" "$(samples_json "${samples[@]}")" "$(cell_counts "${tool}" "${logs[@]}")"
}

RESULTS_JSONL="${WORK_DIR}/comparison-results.jsonl"
: >"${RESULTS_JSONL}"

# soldr#4632: which machine produced the numbers, on every published cell.
RUNNER_CPUS="$(getconf _NPROCESSORS_ONLN || echo 0)"
RUNNER_JSON="$(jq -cn \
    --arg environment "${RUNNER_ENVIRONMENT:-local}" \
    --arg name "${RUNNER_NAME:-local}" \
    --arg os "${ImageOS:-$(uname -s)}" \
    --arg arch "$(uname -m)" \
    --arg cpus "${RUNNER_CPUS}" \
    '{environment: $environment, name: $name, os: $os, arch: $arch, cpus: ($cpus | tonumber)}')"

# bash 3.2 has no associative arrays. A case statement is the portable
# lookup and reads no worse for two entries.
fixture_for() {
    case "$1" in
        rust-only) printf '%s
' 'demo-small' ;;
        rust-c)    printf '%s
' 'rust-native' ;;
        *) echo "unknown benchmark: $1" >&2; return 1 ;;
    esac
}

for benchmark in rust-only rust-c; do
    fixture="$(fixture_for "${benchmark}")"
    for tool in bare sccache soldr; do
        label="$(tool_label "${tool}")"
        command="$(command_text "${tool}")"

        read -r ms cache_bytes provision_ms provision_bytes samples counts < <(measure_cold "${benchmark}" "${fixture}" "${tool}")
        append_result "${benchmark}" "${fixture}" "cold" "Cold build (tools pre-provisioned)" "cold" "${tool}" "${label}" "${command}" "${ms}" "${cache_bytes}" "median" "${provision_ms}" "${provision_bytes}" "${counts}" "${samples}"

        read -r ms cache_bytes samples counts < <(measure_warm "${benchmark}" "${fixture}" "${tool}")
        append_result "${benchmark}" "${fixture}" "warm" "Clean-target rebuild (same workspace; warm compiler cache)" "warm" "${tool}" "${label}" "${command}" "${ms}" "${cache_bytes}" "median" null null "${counts}" "${samples}"

        read -r ms cache_bytes samples counts < <(measure_worktree_share "${benchmark}" "${fixture}" "${tool}" external)
        append_result "${benchmark}" "${fixture}" "worktree-share" "Agent worktree / parent-child share" "worktree-share" "${tool}" "${label}" "${command}" "${ms}" "${cache_bytes}" "median" null null "${counts}" "${samples}"
    done

    # soldr#4632: the same sibling with an in-tree target/. soldr only: the
    # layout question is about soldr's OUT_DIR handling, and the README bars
    # read only the external-target cell above.
    read -r ms cache_bytes samples counts < <(measure_worktree_share "${benchmark}" "${fixture}" soldr intree)
    append_result "${benchmark}" "${fixture}" "worktree-share-intree" "Sibling checkout, in-tree target dir" "worktree-share" soldr "$(tool_label soldr)" "$(command_text soldr)" "${ms}" "${cache_bytes}" "median" null null "${counts}" "${samples}"
done

ran_at="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
soldr_version="$(soldr --version 2>/dev/null || echo unknown)"
rustc_version="$(rustc --version 2>/dev/null || echo unknown)"
sccache_version="$(sccache --version 2>/dev/null || echo unknown)"

jq -s \
    --arg ran_at "${ran_at}" \
    --arg soldr_version "${soldr_version}" \
    --arg rustc_version "${rustc_version}" \
    --arg sccache_version "${sccache_version}" \
    --argjson samples "${COMPARISON_SAMPLES}" \
    --argjson cold_samples "${COMPARISON_COLD_SAMPLES}" \
    --argjson runner "${RUNNER_JSON}" \
    '{
        ran_at: $ran_at,
        soldr_version: $soldr_version,
        rustc_version: $rustc_version,
        sccache_version: $sccache_version,
        schema_version: 3,
        runner: $runner,
        scenarios: [
            {key: "cold", label: "Cold build (tools pre-provisioned)", samples: $cold_samples},
            {key: "warm", label: "Clean-target rebuild (same workspace; warm compiler cache)", samples: $samples},
            {key: "worktree-share", label: "Agent worktree / parent-child share", samples: $samples},
            {key: "worktree-share-intree", label: "Sibling checkout, in-tree target dir", samples: $samples, tools: ["soldr"]}
        ],
        tools: [
            {key: "bare", label: "Bare cargo"},
            {key: "sccache", label: "sccache"},
            {key: "soldr", label: "soldr"}
        ],
        results: .
    }' "${RESULTS_JSONL}" >"${OUT_DIR}/comparison.json"

echo "comparison.json written to ${OUT_DIR}/comparison.json" >&2
cat "${OUT_DIR}/comparison.json" >&2
