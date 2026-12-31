#!/usr/bin/env python3
"""Run the real cargo-dylint 6.0.3 cache acceptance matrix in Docker/Linux."""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import asyncio
import json
import runpy
import shutil
import subprocess
import sys
import tempfile
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import Protocol, cast

# Use regular-file capture without an installed Python dependency.
_BOOT_ROOT = Path(__file__).resolve().parents[2]
for _p in (_BOOT_ROOT / "src", _BOOT_ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))
from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncDockerClient,
    AsyncDockerError,
    AsyncDockerOptions,
    AsyncGitClient,
    AsyncGitOptions,
    ContainerCopyPath,
    ContainerName,
    ContainerPath,
    DockerEnvVar,
    DockerExecRequest,
    HostCopyPath,
    OptionalLocks,
    OutputLimits,
)

from soldr._env import (  # noqa: E402  # pylint: disable=wrong-import-position
    EnvKey,
)
from soldr._env import (  # noqa: E402  # pylint: disable=wrong-import-position
    get as env_get,
)

ROOT = Path(__file__).resolve().parents[2]

BASH = r"""
set -euo pipefail
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE
export CARGO_HOME=/root/.cargo
export CARGO_INCREMENTAL=0
export SOLDR_CACHE_DIR=/tmp/dylint-acceptance/cache
export SOLDR_DAEMON_SPAWN_RETRY_BUDGET_MS=120000
export SOLDR_FORCE_MANAGED_CARGO_SUBCOMMANDS=1
# This acceptance matrix verifies zccache object-cache hits across clean
# targets and sibling worktrees; keep Dylint verdict replay disabled so the
# verdict layer does not short-circuit sibling_worktree before zccache runs.
export SOLDR_VERDICTS=off
# Shared 32 GiB runner Docker tmpfs can dip below the 5 GiB default threshold;
# match _ci-target-run.yml's 1 GiB floor and reclaim bootstrap intermediates.
export SOLDR_TARGET_BLOCK_FREE_GB=1
rm -rf /tmp/dylint-acceptance
mkdir -p /tmp/dylint-acceptance/diagnostics
SOLDR=/target/debug/soldr
rm -rf /target/debug/deps /target/debug/build /target/debug/incremental /target/debug/.fingerprint
REPO="$(pwd)"
WATCHDOG_IDLE_SECS=180
WATCHDOG_ABSOLUTE_SECS=1800
WATCHDOG_POLL_SECS=10
WATCHDOG_INACTIVE_GRACE_SECS=60
WATCHDOG_POST_CAPTURE_SECS=300
# The external watchdog below is progress-aware. Keep soldr's wall-clock
# timeout disabled: a legitimate first catalogue fetch plus per-nightly driver
# build can exceed 15 minutes. The watchdog still captures and
# terminates a semantic stall, including a continuously busy-spin process.
export SOLDR_CARGO_WAIT_TIMEOUT_SECS=0
export SOLDR_DAEMON_TOKIO_CONSOLE=1
export SOLDR_DAEMON_TOKIO_CONSOLE_PUBLISH_INTERVAL_MS=20
export ZCCACHE_INNER_TRACE=/tmp/dylint-acceptance/diagnostics/context-registration-trace.jsonl
MODE="${SOLDR_DYLINT_ACCEPTANCE_MODE:-full}"

cp -a "$REPO/ci/fixtures/dylint-cache" /tmp/dylint-acceptance/a
git init -q /tmp/dylint-acceptance/a
git config --global --add safe.directory /tmp/dylint-acceptance/a
git -C /tmp/dylint-acceptance/a rev-parse --git-dir >/dev/null
git -C /tmp/dylint-acceptance/a config user.email fixture@soldr.invalid
git -C /tmp/dylint-acceptance/a config user.name "Soldr Fixture"
git -C /tmp/dylint-acceptance/a add .
git -C /tmp/dylint-acceptance/a commit -qm fixture
git -C /tmp/dylint-acceptance/a worktree add -q /tmp/dylint-acceptance/b HEAD

snapshot_zccache_logs() {
  name="$1"
  cache_root="$SOLDR_CACHE_DIR/cache/zccache"
  snapshot_dir="/tmp/dylint-acceptance/diagnostics/$name-zccache"
  mkdir -p "$snapshot_dir"
  test -d "$cache_root" || return 0
  (
    cd "$cache_root"
    find . -type f \
      \( -name 'compile_journal.jsonl*' \
         -o -name 'last-session*.json*' \
         -o -name 'last-session*.log*' \
         -o -name 'daemon.log*' \
         -o -name 'depgraph.bin' \) \
      -exec cp --parents -p '{}' "$snapshot_dir/" ';'
  )
}

snapshot_soldr_daemon_logs() {
  name="$1"
  snapshot_dir="/tmp/dylint-acceptance/diagnostics/$name-soldr-daemon"
  mkdir -p "$snapshot_dir"
  for source in \
    "$SOLDR_CACHE_DIR/daemon-spawn.log" \
    "$SOLDR_CACHE_DIR/cache/soldr-daemon/lifecycle.jsonl" \
    "$SOLDR_CACHE_DIR/cache/soldr-daemon/daemon.log" \
    "$SOLDR_CACHE_DIR/cache/soldr-daemon/daemon.pid"; do
    test -f "$source" || continue
    cp -p "$source" "$snapshot_dir/$(basename "$source")"
  done
}

run_case() {
  name="$1"; work="$2"; target="$3"
  emit_stats="${4:-1}"
  verdicts="${5:-off}"
  live_log="/tmp/dylint-acceptance/diagnostics/$name-live.log"
  : >"$live_log"
  start="$(date +%s%3N)"
  (
    cd "$work"
    CARGO_TARGET_DIR="$target" \
      SOLDR_VERDICTS="$verdicts" \
      SOLDR_DAEMON_TOKIO_CONSOLE_RECORD_PATH="/tmp/dylint-acceptance/diagnostics/$name.tokio" \
      "$SOLDR" cargo dylint --all 2>&1 | tee -a "$live_log"  # ci-lint: allow GEN-039 acceptance harness validating dylint cache and watchdog recovery
  ) &
  command_pid="$!"
  (
    last_progress="$(meaningful_output_size "$live_log")"
    read -r last_cpu last_io last_target last_pids \
      < <(process_activity_counters "$command_pid" "$target")
    idle_secs=0
    elapsed_secs=0
    inactive_secs=0
    post_capture_secs=0
    captured=0
    while kill -0 "$command_pid" 2>/dev/null; do
      sleep "$WATCHDOG_POLL_SECS"
      elapsed_secs="$((elapsed_secs + WATCHDOG_POLL_SECS))"
      current_progress="$(meaningful_output_size "$live_log")"
      read -r current_cpu current_io current_target current_pids \
        < <(process_activity_counters "$command_pid" "$target")
      cpu_delta="$((current_cpu - last_cpu))"
      io_delta="$((current_io - last_io))"
      semantic_progress=0
      # CPU/I/O is deliberately not semantic progress: a busy-spin hang
      # must still trigger a stack/Tokio snapshot. Output, artifacts, and
      # process-phase changes are the signals that postpone capture.
      [[ "$current_progress" == "$last_progress" &&
         "$current_target" == "$last_target" &&
         "$current_pids" == "$last_pids" ]] || semantic_progress=1
      process_active=0
      [[ "$cpu_delta" -lt 1000000000 &&
         "$io_delta" -lt 8388608 ]] || process_active=1
      last_progress="$current_progress"
      last_cpu="$current_cpu"
      last_io="$current_io"
      last_target="$current_target"
      last_pids="$current_pids"

      if [[ "$semantic_progress" -eq 1 ]]; then
        idle_secs=0
        inactive_secs=0
        post_capture_secs=0
        captured=0
      else
        idle_secs="$((idle_secs + WATCHDOG_POLL_SECS))"
      fi

      if [[ "$captured" -eq 1 ]]; then
        # Activity protects a healthy, quiet compiler from immediate
        # termination, but only for a bounded post-capture grace period.
        post_capture_secs="$((post_capture_secs + WATCHDOG_POLL_SECS))"
        if [[ "$process_active" -eq 1 ]]; then
          inactive_secs=0
        else
          inactive_secs="$((inactive_secs + WATCHDOG_POLL_SECS))"
        fi
        if [[ "$inactive_secs" -ge "$WATCHDOG_INACTIVE_GRACE_SECS" ||
              "$post_capture_secs" -ge "$WATCHDOG_POST_CAPTURE_SECS" ]]; then
          terminate_scope "$command_pid"
          break
        fi
        continue
      fi
      absolute_deadline=0
      if [[ "$elapsed_secs" -ge "$WATCHDOG_ABSOLUTE_SECS" ]]; then
        absolute_deadline=1
        trigger="exceeded the ${WATCHDOG_ABSOLUTE_SECS}s absolute case deadline"
      elif [[ "$idle_secs" -ge "$WATCHDOG_IDLE_SECS" ]]; then
        trigger="produced no meaningful output for ${WATCHDOG_IDLE_SECS}s"
      else
        continue
      fi

      dump="/tmp/dylint-acceptance/diagnostics/$name-stacks.txt"
      fired="/tmp/dylint-acceptance/diagnostics/$name-watchdog-fired"
      : >"$fired"
      {
        echo "WATCHDOG: $name $trigger"
        date -u
        echo "=== process tree ==="
        ps -eo pid,ppid,pgid,stat,etimes,wchan:32,args --forest
        echo "=== native stacks ==="
        pids=()
        mapfile -t descendants < <(descendant_pids "$command_pid")
        daemon_pid="$(verified_daemon_pid || true)"
        candidates=("$command_pid" "${descendants[@]}")
        [[ -z "$daemon_pid" ]] || candidates+=("$daemon_pid")
        for pid in "${candidates[@]}"; do
          test -r "/proc/$pid/cmdline" || continue
          command_line="$(tr '\0' ' ' <"/proc/$pid/cmdline" 2>/dev/null || true)"
          case "$command_line" in
            *"/target/debug/soldr"*|*"cargo build"*|*"cargo-dylint"*|*"dylint-driver"*|*"rustc"*|*"zccache"*)
              pids+=("$pid")
              ;;
          esac
        done
        printf 'scoped pids: %s\n' "${pids[*]:-(none)}"
        export -f dump_one_pid
        timeout 120s bash -c '
          for pid in "$@"; do
            dump_one_pid "$pid"
          done
        ' bash "${pids[@]}" || echo "WATCHDOG: native stack collection hit its 120s global budget"
      } >"$dump" 2>&1
      cat "$dump" >&2
      if [[ "$absolute_deadline" -eq 1 ]]; then
        terminate_scope "$command_pid"
        break
      fi
      captured=1
      inactive_secs=0
      post_capture_secs=0
    done
  ) &
  watchdog_pid="$!"
  set +e
  wait "$command_pid"
  status="$?"
  set -e
  fired="/tmp/dylint-acceptance/diagnostics/$name-watchdog-fired"
  if [[ -e "$fired" ]]; then
    wait "$watchdog_pid" 2>/dev/null || true
  else
    kill "$watchdog_pid" 2>/dev/null || true
    wait "$watchdog_pid" 2>/dev/null || true
  fi
  snapshot_zccache_logs "$name"
  snapshot_soldr_daemon_logs "$name"
  if [[ "$status" -ne 0 ]]; then
    echo "Dylint library target contents after failure:" >&2
    find "$target/dylint/libraries" -maxdepth 5 -type f -print 2>/dev/null | sort >&2 || true
    return "$status"
  fi
  if [[ "$emit_stats" != 1 ]]; then
    return 0
  fi
  end="$(date +%s%3N)"
  verdict_replayed=false
  if grep -Fq "soldr: dylint skipped: inputs match a passing run (verdict " "$live_log"; then
    verdict_replayed=true
  fi
  # The Cargo front door finalizes session stats before returning. Its
  # command-lifetime daemon may already be stopped here, so an additional
  # `cache flush` would turn the valid NotRunning state into a harness error.
  (cd "$work" && "$SOLDR" cache report --json) > "/tmp/dylint-acceptance/$name.json"
  jq -cn --arg name "$name" --argjson wall_ms "$((end-start))" \
    --argjson verdict_replayed "$verdict_replayed" \
    --slurpfile report "/tmp/dylint-acceptance/$name.json" \
    '{name:$name,wall_ms:$wall_ms,
      stats_present:($report[0].session_stats_present == true and
        ($report[0].last_session | type) == "object"),
      hits:($report[0].last_session.stats.hits // $report[0].last_session.hits // 0),
      misses:($report[0].last_session.stats.misses // $report[0].last_session.misses // 0),
      verdict_replayed:$verdict_replayed}'
}

meaningful_output_size() {
  # soldr's once-per-minute heartbeat proves that its parent wait loop is
  # alive, but it must not mask a child that has stopped making progress.
  awk '
    !index($0, "soldr: cargo diagnostic capture still running") {
      bytes += length($0) + 1
    }
    END { print bytes + 0 }
  ' "$1"
}

descendant_pids() {
  parent="$1"
  while read -r child; do
    [[ -n "$child" ]] || continue
    printf '%s\n' "$child"
    descendant_pids "$child"
  done < <(pgrep -P "$parent" 2>/dev/null || true)
}

verified_daemon_pid() {
  pid_file="$SOLDR_CACHE_DIR/cache/soldr-daemon/daemon.pid"
  [[ -r "$pid_file" ]] || return 1
  read -r pid <"$pid_file"
  [[ "$pid" =~ ^[0-9]+$ && -r "/proc/$pid/environ" ]] || return 1
  exe="$(readlink -f "/proc/$pid/exe" 2>/dev/null || true)"
  stem="$(basename "$exe")"
  case "$stem" in
    soldr|soldr-daemon) ;;
    *) return 1 ;;
  esac
  tr '\0' '\n' <"/proc/$pid/environ" 2>/dev/null |
    grep -Fxq "SOLDR_CACHE_DIR=$SOLDR_CACHE_DIR" || return 1
  printf '%s\n' "$pid"
}

scoped_pids() {
  root="$1"
  kill -0 "$root" 2>/dev/null && printf '%s\n' "$root"
  descendant_pids "$root"
  verified_daemon_pid || true
}

process_activity_counters() {
  root="$1"
  target="$2"
  cpu=0
  io=0
  pid_list=""
  while read -r pid; do
    [[ -n "$pid" && -r "/proc/$pid/schedstat" ]] || continue
    read -r runtime _ <"/proc/$pid/schedstat" || continue
    bytes="$(awk '/^(read_bytes|write_bytes):/ { bytes += $2 } END { print bytes + 0 }' \
      "/proc/$pid/io" 2>/dev/null || printf '0\n')"
    cpu="$((cpu + runtime))"
    io="$((io + bytes))"
    pid_list="${pid_list},${pid}"
  done < <(scoped_pids "$root" | sort -n -u)
  target_state="-"
  if [[ -d "$target" ]]; then
    target_state="$(
      find "$target" -type f -printf '%T@:%s\n' 2>/dev/null |
        sort -n | tail -n 1
    )"
  fi
  printf '%s %s %s %s\n' \
    "$cpu" "$io" "${target_state:--}" "${pid_list:--}"
}

terminate_scope() {
  root="$1"
  mapfile -t scoped < <(scoped_pids "$root" | sort -rn -u)
  ((${#scoped[@]} == 0)) || kill -TERM "${scoped[@]}" 2>/dev/null || true
  for _ in {1..5}; do
    sleep 1
    mapfile -t survivors < <(scoped_pids "$root" | sort -rn -u)
    ((${#survivors[@]} == 0)) && return 0
  done
  # Re-scan after the grace period so children created during TERM cannot
  # escape. Every PID is either rooted at this command or is the daemon
  # verified against this acceptance cache and executable identity.
  mapfile -t survivors < <(scoped_pids "$root" | sort -rn -u)
  ((${#survivors[@]} == 0)) || kill -KILL "${survivors[@]}" 2>/dev/null || true
}

dump_one_pid() {
  pid="$1"
  test -r "/proc/$pid/status" || return 0
  echo "--- pid=$pid exe=$(readlink -f "/proc/$pid/exe" 2>/dev/null || true) ---"
  timeout 12s gdb -q -n -batch \
    -ex "set pagination off" \
    -ex "set print thread-events off" \
    -ex "info threads" \
    -ex "thread apply all bt 64" \
    -p "$pid" 2>&1 || true
}

run_symbolized_watchdog_smoke() {
  fake_cargo="/tmp/dylint-acceptance/hanging-cargo"
  dump="/tmp/dylint-acceptance/diagnostics/watchdog-symbol-smoke-stacks.txt"
  cat >"$fake_cargo" <<'EOF'
#!/bin/sh
echo "watchdog symbol smoke: deliberately waiting" >&2
exec sleep 120
EOF
  chmod +x "$fake_cargo"

  (
    cd /tmp/dylint-acceptance/a
    exec env \
      SOLDR_TEST_CARGO_BIN="$fake_cargo" \
      SOLDR_CARGO_WAIT_TIMEOUT_SECS=0 \
      "$SOLDR" cargo metadata >/dev/null 2>&1
  ) &
  command_pid="$!"
  (
    # This is a deliberately short watchdog deadline for the symbol smoke.
    # The real acceptance cases retain the three-minute semantic-idle bound.
    sleep 5
    {
      echo "WATCHDOG SYMBOL SMOKE: pid=$command_pid"
      dump_one_pid "$command_pid"
    } >"$dump" 2>&1
    terminate_scope "$command_pid"
  ) &
  smoke_watchdog_pid="$!"
  set +e
  wait "$command_pid"
  set -e
  wait "$smoke_watchdog_pid"

  # Prove that ptrace worked and the deliberately unstripped Soldr binary
  # resolved both Rust function names and source line information.
  grep -Fq 'exe=/target/debug/soldr' "$dump"
  grep -Eq 'soldr_(cli|daemon|core)::' "$dump"
  grep -Eq 'crates/soldr-(cli|daemon|core)/src/[^ ]*\.rs:[0-9]+' "$dump"
  touch /tmp/dylint-acceptance/diagnostics/watchdog-symbol-smoke-passed
}

hash_libraries() {
  name="$1"
  target="$2"
  find "$target/dylint/libraries" -type f \
    \( -name '*.so' -o -name '*.dylib' -o -name '*.dll' \) \
    -print0 2>/dev/null |
    sort -z |
    while IFS= read -r -d '' library; do
      printf 'DYLINT_LIBRARY_HASH %s %s\n' \
        "$name" "$(sha256sum "$library")"
    done
}

# The cold case intentionally owns first-time cargo-dylint and driver
# preparation so the same watchdog covers tool bootstrap as well as linting.
# Keep target directories beneath their worktree roots. zccache deliberately
# normalizes paths inside each root; arbitrary external target directories
# are distinct user-selected paths and therefore are not cross-worktree keys.
run_case cold /tmp/dylint-acceptance/a /tmp/dylint-acceptance/a/target
# The symbol smoke is killed after a few seconds by design. Run it only once
# the cold case has fully acquired the pinned toolchain: killing the first
# soldr invocation interrupted `rustup toolchain install`, leaving a nightly
# with no channel manifest that every later case then failed on.
if [[ "$MODE" == "full" ]]; then
  run_symbolized_watchdog_smoke
fi
hash_libraries cold /tmp/dylint-acceptance/a/target
if [[ "$MODE" == "sibling-diagnostic" ]]; then
  run_case sibling_worktree /tmp/dylint-acceptance/b /tmp/dylint-acceptance/b/target
  hash_libraries sibling_worktree /tmp/dylint-acceptance/b/target
else
  run_case warm_same_target /tmp/dylint-acceptance/a /tmp/dylint-acceptance/a/target
  rm -rf /tmp/dylint-acceptance/a/target
  run_case warm_clean_target /tmp/dylint-acceptance/a /tmp/dylint-acceptance/a/target
  hash_libraries warm_clean_target /tmp/dylint-acceptance/a/target
  run_case sibling_worktree /tmp/dylint-acceptance/b /tmp/dylint-acceptance/b/target
  hash_libraries sibling_worktree /tmp/dylint-acceptance/b/target
  printf '\npub fn changed_source() -> usize { 7 }\n' >> /tmp/dylint-acceptance/b/src/lib.rs
  run_case changed_source /tmp/dylint-acceptance/b /tmp/dylint-acceptance/b/target

  # Explicitly verify the verdict-cache fast-path layer (SOLDR_VERDICTS=on)
  # separately from the zccache object-cache scenarios above so both cache
  # layers are proven without fighting each other (soldr#5798).
  run_case verdict_record /tmp/dylint-acceptance/a /tmp/dylint-acceptance/a/target 0 on
  rm -rf /tmp/dylint-acceptance/a/target
  run_case verdict_replay /tmp/dylint-acceptance/a /tmp/dylint-acceptance/a/target 1 on
  test ! -e /tmp/dylint-acceptance/a/target

  rm -rf /tmp/dylint-acceptance/target-diagnostic
  printf '\npub fn dylint_fixture_violation() {}\n' \
    >> /tmp/dylint-acceptance/a/src/lib.rs
  for pass in cold replay; do
    name="diagnostic-$pass"
    output="/tmp/dylint-acceptance/diagnostics/$name-live.log"
    run_case "$name" /tmp/dylint-acceptance/a \
      /tmp/dylint-acceptance/target-diagnostic 0
    grep -F "soldr Dylint fixture diagnostic" "$output" >/dev/null
    rm -rf /tmp/dylint-acceptance/target-diagnostic
  done

  # `soldr lint` starts Clippy and Dylint together, with and without the cache
  # (soldr#5950). The cases above only run `cargo dylint` on its own.
  bash "$REPO/tests/lint_dylint_acceptance.sh" \
    "$SOLDR" /tmp/dylint-acceptance/lint
fi
"""


class AcceptanceMode(Enum):
    """Acceptance execution scope selected by SOLDR_DYLINT_ACCEPTANCE_MODE."""

    FULL = "full"
    SIBLING_DIAGNOSTIC = "sibling-diagnostic"


class ScenarioName(Enum):
    """Typed identifier for each acceptance scenario row."""

    COLD = "cold"
    WARM_SAME_TARGET = "warm_same_target"
    WARM_CLEAN_TARGET = "warm_clean_target"
    SIBLING_WORKTREE = "sibling_worktree"
    CHANGED_SOURCE = "changed_source"
    VERDICT_REPLAY = "verdict_replay"


COMPILE_LAYER_SCENARIOS: frozenset[ScenarioName] = frozenset(
    {
        ScenarioName.COLD,
        ScenarioName.WARM_SAME_TARGET,
        ScenarioName.WARM_CLEAN_TARGET,
        ScenarioName.SIBLING_WORKTREE,
        ScenarioName.CHANGED_SOURCE,
    }
)


@dataclass(frozen=True)
class ScenarioRow:
    """Parsed JSON telemetry emitted by one `run_case` invocation."""

    name: ScenarioName
    wall_ms: int
    stats_present: bool
    hits: int
    misses: int
    verdict_replayed: bool = False


@dataclass(frozen=True)
class AcceptanceEvaluation:
    """Pure evaluation verdict for a sequence of acceptance scenario rows."""

    ok: bool
    exit_code: int
    error: str | None = None


@dataclass(frozen=True)
class _AcceptanceCheck:
    """One boolean invariant and its diagnostic message."""

    passed: bool
    message: str


class _PerfRunnerLike(Protocol):  # pylint: disable=too-few-public-methods
    container: str


# stringly: edge
def _scenario_label(name: ScenarioName) -> str:
    return name.value


# stringly: edge
def parse_acceptance_mode(raw: str) -> AcceptanceMode | None:
    for member in AcceptanceMode:
        if member.value == raw:
            return member
    return None


# stringly: edge
def parse_scenario_name(raw: object) -> ScenarioName | None:
    if not isinstance(raw, str):
        return None
    for member in ScenarioName:
        if member.value == raw:
            return member
    return None


def _is_strict_int(value: object) -> bool:
    return isinstance(value, int) and not isinstance(value, bool)


# stringly: edge
def _parse_scenario_row(line: str) -> ScenarioRow | None:
    try:
        decoded: object = json.loads(line)
    except json.JSONDecodeError:
        return None
    if not isinstance(decoded, Mapping):
        return None
    mapping = cast(Mapping[str, object], decoded)
    name = parse_scenario_name(mapping.get("name"))
    wall_ms = mapping.get("wall_ms")
    stats_present = mapping.get("stats_present")
    hits = mapping.get("hits")
    misses = mapping.get("misses")
    verdict_raw = mapping.get("verdict_replayed", False)
    if (
        name is None
        or not _is_strict_int(wall_ms)
        or not isinstance(stats_present, bool)
        or not _is_strict_int(hits)
        or not _is_strict_int(misses)
        or not isinstance(verdict_raw, bool)
    ):
        return None
    return ScenarioRow(
        name=name,
        wall_ms=cast(int, wall_ms),
        stats_present=stats_present,
        hits=cast(int, hits),
        misses=cast(int, misses),
        verdict_replayed=verdict_raw,
    )


def parse_scenario_rows(output_lines: Sequence[str]) -> tuple[ScenarioRow, ...]:
    """Extract typed ScenarioRow entries from raw acceptance stdout lines."""
    rows: list[ScenarioRow] = []
    for line in output_lines:
        row = _parse_scenario_row(line)
        if row is not None:
            rows.append(row)
    return tuple(rows)


def expected_scenarios(mode: AcceptanceMode) -> tuple[ScenarioName, ...]:
    """Return the ordered scenario names required for an acceptance mode."""
    match mode:
        case AcceptanceMode.SIBLING_DIAGNOSTIC:
            return (ScenarioName.COLD, ScenarioName.SIBLING_WORKTREE)
        case AcceptanceMode.FULL:
            return (
                ScenarioName.COLD,
                ScenarioName.WARM_SAME_TARGET,
                ScenarioName.WARM_CLEAN_TARGET,
                ScenarioName.SIBLING_WORKTREE,
                ScenarioName.CHANGED_SOURCE,
                ScenarioName.VERDICT_REPLAY,
            )


def evaluate_acceptance_rows(
    rows: Sequence[ScenarioRow],
    mode: AcceptanceMode,
) -> AcceptanceEvaluation:
    """Validate zccache compile-layer and verdict-cache assertions."""
    expected = expected_scenarios(mode)
    if tuple(row.name for row in rows) != expected:
        return AcceptanceEvaluation(
            ok=False,
            exit_code=2,
            error=f"incomplete scenario output: {list(rows)}",
        )
    by_name: dict[ScenarioName, ScenarioRow] = {row.name: row for row in rows}
    if not all(row.stats_present and row.hits >= 0 and row.misses >= 0 for row in rows):
        return AcceptanceEvaluation(
            ok=False,
            exit_code=3,
            error=f"every scenario must have integer session stats: {list(rows)}",
        )
    for row in rows:
        if row.name in COMPILE_LAYER_SCENARIOS and row.verdict_replayed:
            return AcceptanceEvaluation(
                ok=False,
                exit_code=3,
                error=(
                    f"{_scenario_label(row.name)} was short-circuited by verdict replay "
                    "instead of exercising zccache; keep SOLDR_VERDICTS=off "
                    f"for compile-layer scenarios: {list(rows)}"
                ),
            )
    checks: list[_AcceptanceCheck] = [
        _AcceptanceCheck(
            by_name[ScenarioName.COLD].misses > 0, "cold run must report misses"
        ),
        _AcceptanceCheck(
            by_name[ScenarioName.SIBLING_WORKTREE].hits > 0,
            "sibling worktree must hit",
        ),
    ]
    if mode is AcceptanceMode.FULL:
        checks.extend(
            [
                _AcceptanceCheck(
                    by_name[ScenarioName.WARM_CLEAN_TARGET].hits > 0,
                    "clean-target rebuild must hit",
                ),
                _AcceptanceCheck(
                    by_name[ScenarioName.CHANGED_SOURCE].misses > 0,
                    "changed source must miss changed units",
                ),
                # A5 gate (soldr#2436 phase 6 / soldr#2645): a second
                # identical run must compile under 20% of what the cold
                # run compiled — the #2435 pathology was exactly a warm
                # run recompiling the world. A fully-fresh second run
                # (zero wrapper invocations) passes trivially, which is
                # correct: no compiles is the best possible warm result;
                # the warm-clean-target hits>0 check above is what
                # proves the cache actually serves.
                _AcceptanceCheck(
                    by_name[ScenarioName.WARM_SAME_TARGET].misses * 5
                    < by_name[ScenarioName.COLD].misses,
                    "second identical run must compile <20% of the cold run",
                ),
                _AcceptanceCheck(
                    by_name[ScenarioName.VERDICT_REPLAY].verdict_replayed,
                    "verdict replay scenario must short-circuit via verdict cache",
                ),
                _AcceptanceCheck(
                    by_name[ScenarioName.VERDICT_REPLAY].hits == 0
                    and by_name[ScenarioName.VERDICT_REPLAY].misses == 0,
                    "verdict replay must not invoke zccache compiles",
                ),
            ]
        )
    for check in checks:
        if not check.passed:
            return AcceptanceEvaluation(
                ok=False,
                exit_code=3,
                error=f"{check.message}: {list(rows)}",
            )
    return AcceptanceEvaluation(ok=True, exit_code=0)


# stringly: edge
def _runner_for(source_root: Path) -> _PerfRunnerLike:
    perf_local = runpy.run_path(str(ROOT / "ci" / "perf_local.py"))
    runner_for = cast(Callable[[Path], _PerfRunnerLike], perf_local["runner_for"])
    return runner_for(source_root)


def _write_step_summary(rows: Sequence[ScenarioRow]) -> None:
    summary = env_get(EnvKey.GITHUB_STEP_SUMMARY)
    if not summary:
        return
    with open(summary, "a", encoding="utf-8") as output:
        output.write("## Dylint 6.0.3 cache acceptance\n\n")
        output.write(
            "| Scenario | Wall ms | Hits | Misses | Verdict |\n"
            "|---|---:|---:|---:|---|\n"
        )
        for row in rows:
            verdict_cell = "replayed" if row.verdict_replayed else "-"
            output.write(
                f"| {_scenario_label(row.name)} | {row.wall_ms} | {row.hits} | "
                f"{row.misses} | {verdict_cell} |\n"
            )


@dataclass(frozen=True)
class _AcceptanceRun:
    returncode: int
    output_lines: list[str]


async def _run_acceptance_docker_async(
    runner_container: str,
    workdir: str,
    mode: str,
    diagnostics: Path,
) -> _AcceptanceRun:
    docker = AsyncDockerClient(
        AsyncDockerOptions(
            deadline_secs=7200.0,
            output_limits=OutputLimits(
                max_stdout_bytes=512 * 1024 * 1024,
                max_stderr_bytes=64 * 1024 * 1024,
            ),
        )
    )
    container = ContainerName(runner_container)
    # Preserve Unix LF bytes on Windows callers so bash inside the Linux runner
    # never sees CRLF.
    payload = BASH.replace("\r\n", "\n").replace("\r", "\n").encode("utf-8")
    output_lines: list[str] = []
    try:
        stream = await docker.stream_exec(
            DockerExecRequest(
                container=container,
                command=("bash", "-s"),
                interactive=True,
                env_vars=(DockerEnvVar("SOLDR_DYLINT_ACCEPTANCE_MODE", mode),),
                workdir=ContainerPath(workdir),
                stdin_bytes=payload,
            ),
            deadline_secs=7200.0,
            merge_stderr=True,
        )
        async with stream:
            async for line in stream:
                output_lines.append(line)
                print(line, end="", flush=True)
            summary = await stream.finish(check=False)
        return _AcceptanceRun(returncode=summary.returncode, output_lines=output_lines)
    finally:
        copied = await docker.cp(
            ContainerCopyPath(
                container, ContainerPath("/tmp/dylint-acceptance/diagnostics/.")
            ),
            HostCopyPath(str(diagnostics)),
            deadline_secs=120.0,
            check=False,
        )
        if copied.returncode != 0 and "No such container" not in copied.stderr:
            print(
                f"warning: failed to copy watchdog diagnostics: {copied.stderr.strip()}",
                file=sys.stderr,
            )
        await docker.exec_cmd(
            DockerExecRequest(
                container=container,
                command=("rm", "-rf", "/tmp/dylint-acceptance"),
            ),
            deadline_secs=60.0,
            check=False,
        )


async def _acceptance() -> int:
    mode_raw = env_get(EnvKey.SOLDR_DYLINT_ACCEPTANCE_MODE, "full")
    mode = parse_acceptance_mode(mode_raw)
    if mode is None:
        print(f"error: unsupported Dylint acceptance mode: {mode_raw}", file=sys.stderr)
        return 5
    common = await AsyncGitClient(
        ROOT, AsyncGitOptions(locks=OptionalLocks.GIT_DEFAULT)
    ).git_common_dir(absolute=True)
    source_root = (
        common.parent if common is not None and common.name == ".git" else ROOT
    )
    runner = _runner_for(source_root)
    runner_container = runner.container
    relative = ROOT.resolve().relative_to(source_root.resolve())
    workdir = "/repo" if relative == Path(".") else f"/repo/{relative.as_posix()}"
    bootstrap = subprocess.run(
        [
            sys.executable,
            str(ROOT / "ci" / "perf_local.py"),
            "cargo",
            "--config",
            'build.rustflags=["--cfg","tokio_unstable"]',
            "--config",
            'profile.dev.debug="line-tables-only"',
            "build",
            "-p",
            "soldr-cli",
            "--bin",
            "soldr",
            "--locked",
            "--no-default-features",
            "--features",
            "tokio-console",
        ],
        cwd=ROOT,
        check=False,
    )
    if bootstrap.returncode != 0:
        return bootstrap.returncode
    diagnostics = (
        Path(env_get(EnvKey.RUNNER_TEMP, tempfile.gettempdir()))
        / "soldr-dylint-diagnostics"
    )
    shutil.rmtree(diagnostics, ignore_errors=True)
    diagnostics.mkdir(parents=True, exist_ok=True)
    try:
        run_result = await _run_acceptance_docker_async(
            runner_container, workdir, mode_raw, diagnostics
        )
        if run_result.returncode != 0:
            return run_result.returncode
        rows = parse_scenario_rows(run_result.output_lines)
        evaluation = evaluate_acceptance_rows(rows, mode)
        if not evaluation.ok:
            print(f"error: {evaluation.error}", file=sys.stderr)
            return evaluation.exit_code
        _write_step_summary(rows)
        return 0
    except (OSError, AsyncDockerError) as error:
        print(f"error: failed to execute Docker acceptance: {error}", file=sys.stderr)
        return 4


def main() -> int:
    """Run the acceptance, then remove its perf_local harness (soldr#4995).

    The job Docker daemon outlives the job and the idle runner keeps its volumes
    mounted, so nothing else would reclaim them.
    """
    try:
        return asyncio.run(_acceptance())
    finally:
        subprocess.run(
            [sys.executable, str(ROOT / "ci" / "perf_local.py"), "--job-end"],
            check=False,
        )


if __name__ == "__main__":
    sys.exit(main())
