#!/usr/bin/env bash
# Run `soldr lint` on a workspace with a real Dylint library (soldr#5950).
#
#   lint_dylint_acceptance.sh <soldr-binary> <new-work-dir>
#
# Both cases use default lint parallelism and real cargo-dylint and
# dylint-link downloads:
#   cached:   zccache must accept the `lib<name>@<toolchain>` copy that
#             dylint-link 6.6.0 writes next to the library.
#   uncached: Dylint must start while Clippy holds its build lock in the same
#             target root. Releases after 0.9.70 ignore SOLDR_CACHE_ENABLED=0
#             outside a test harness, so SOLDR_RUSTC_WRAPPER=none turns the
#             cache off there.
# In both, the fixture's build script makes Clippy keep that lock until Dylint
# has built its library and begun checking. A run that serialises the two
# steps fails, so a pass proves that they overlapped.
set -euo pipefail

if [[ $# -ne 2 ]]; then
  echo "usage: $0 <soldr-binary> <new-work-dir>" >&2
  exit 64
fi
soldr="$1"
work="$2"
repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
if [[ -e "$work" ]]; then
  echo "error: $work already exists" >&2
  exit 64
fi

cp -R "$repo/ci/fixtures/dylint-cache" "$work"
cat >"$work/build.rs" <<'EOF'
use std::{env, path::Path, thread::sleep, time::Duration};

fn main() {
    let root = env::var("LINT_ACCEPTANCE_TARGET").expect("LINT_ACCEPTANCE_TARGET");
    let checking = Path::new(&root).join("dylint/target");
    for _ in 0..1800 {
        if checking.is_dir() {
            return;
        }
        sleep(Duration::from_millis(100));
    }
    panic!("Dylint did not start its check while Clippy held the build lock");
}
EOF

# A replayed verdict proves nothing, and either variable would hide the bug.
export SOLDR_VERDICTS=off
unset SOLDR_CACHE_ENABLED SOLDR_LINT_PARALLELISM SOLDR_RUSTC_WRAPPER

run_lint() {
  local name="$1"
  local expect_cached="$2"
  shift 2
  local target="$work/target-$name"
  local log="$work/$name.log"
  local status=0
  (
    cd "$work"
    env "$@" CARGO_TARGET_DIR="$target" LINT_ACCEPTANCE_TARGET="$target" \
      "$soldr" lint rust --check --host-only
  ) >"$log" 2>&1 || status=$?
  if [[ $status -ne 0 ]]; then
    cat "$log" >&2
    echo "LINT_ACCEPTANCE $name FAILED (exit $status)" >&2
    return 1
  fi
  local copies
  copies="$(find -L "$target/dylint/libraries" -name '*soldr_dylint_fixture_lint@*')"
  if [[ -z "$copies" ]]; then
    cat "$log" >&2
    echo "LINT_ACCEPTANCE $name FAILED: no @toolchain library copy" >&2
    return 1
  fi
  local cached=no
  if grep -F 'soldr[cache]' "$log" >"$work/$name.cache-lines"; then
    cached=yes
  fi
  if [[ "$cached" != "$expect_cached" ]]; then
    echo "LINT_ACCEPTANCE $name FAILED: cached=$cached, expected $expect_cached" >&2
    return 1
  fi
  echo "LINT_ACCEPTANCE $name passed"
}

failed=0
run_lint cached yes || failed=1
run_lint uncached no SOLDR_CACHE_ENABLED=0 SOLDR_RUSTC_WRAPPER=none || failed=1
exit "$failed"
