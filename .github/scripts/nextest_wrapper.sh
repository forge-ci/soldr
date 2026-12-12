#!/bin/sh
# Nextest run-wrapper entry point (soldr#3453, soldr#3454).
#
# Every Unix test runs through the native `soldr-nextest-wrapper`
# (crates/soldr-nextest-wrapper), the one implementation of the wrapper
# contract. This shim only finds it, by one rule:
#
#   1. $SOLDR_NEXTEST_NATIVE_WRAPPER, when set and trusted (an explicit
#      override, see the isolation note below; the black-box suites use their
#      own SOLDR_NEXTEST_WRAPPER_UNDER_TEST);
#   2. otherwise beside the test binary's Cargo profile directory:
#      `<target>/[<triple>/]<profile>/deps/<test>` ->
#      `<target>/[<triple>/]<profile>/soldr-nextest-wrapper`. The first
#      argument under a `deps/` directory is the test binary, even when a
#      target runner precedes it. A `--workspace` build puts the wrapper
#      there, and `nextest archive` ships it at the same relative path as a
#      non-test binary, so ci-test and extracted archives (target-run lanes,
#      the macOS Recovery replay) need nothing more;
#   3. a scoped run (`nextest run -p soldr-cli ...`) never builds the
#      wrapper's package, so on a miss the first test builds it, once, into
#      exactly that directory: profile and triple come from the same path
#      (`debug` is Cargo's `test` profile; a triple-shaped directory under a
#      visible Cargo target root is a `--target` triple), and the build uses
#      the run's own Cargo (`$CARGO`, never a bare `cargo`; soldr#2878) under
#      a kernel lock when available and an atomic mkdir lock for compatibility.
#      Nextest setup scripts cannot do this: they are given no target dir,
#      Cargo profile or triple (nextest 0.9.140), which only this path names;
#   4. otherwise -- no `deps/` path, no `$CARGO` (an archive host, where
#      Cargo is absent and a build must not be attempted), or a failed build
#      -- refuse, loudly: a test never runs unwrapped.
#
# The hot path needs only POSIX sh. The cold path uses flock when available;
# the macOS Recovery guest can still use the directory lock alone.
#
# zackees/ci.yml#168 (GATE-005), soldr#3516: soldr's tests start soldr
# brokers and daemons, and a leaked fixture daemon once claimed the real
# ~/.soldr root and wedged every soldr build on the machine. The native
# wrapper this shim execs is what makes that impossible: it points HOME,
# SOLDR_CACHE_DIR, the XDG directories and XDG_RUNTIME_DIR of every test into
# a private per-test root, refuses (exit 97) when it cannot, and exports
# SOLDR_TEST_ISOLATED=1 to the test (crates/soldr-nextest-wrapper/src/
# isolate.rs). So the suite is safe to run on a developer host, and the local
# gate's tests lane runs it there (ci/workspace_test.py --host).
#
# The one way around that is to replace the native wrapper. An explicit
# SOLDR_NEXTEST_NATIVE_WRAPPER is therefore honoured only where a replacement
# cannot reach a developer's state: under CI=true (a disposable runner or act
# job), or with SOLDR_TEST_ISOLATED=1 (inside a test the native wrapper has
# already isolated, or a disposable guest that sets it: the macOS Recovery
# VM). Anywhere else it is refused rather than allowed to run tests unwrapped.
if [ -n "${SOLDR_NEXTEST_NATIVE_WRAPPER:-}" ]; then
    if [ "${CI:-}" != "true" ] && [ "${SOLDR_TEST_ISOLATED:-}" != "1" ]; then
        echo "nextest_wrapper.sh: refusing SOLDR_NEXTEST_NATIVE_WRAPPER=$SOLDR_NEXTEST_NATIVE_WRAPPER on a developer host (zackees/ci.yml#168, soldr#3516):" >&2
        echo "  only soldr-nextest-wrapper isolates a test's soldr state; unset it, or run the suite through ci/workspace_test.py --host" >&2
        exit 97
    fi
    exec "$SOLDR_NEXTEST_NATIVE_WRAPPER" "$@"
fi
NAME=soldr-nextest-wrapper

refuse() {
    echo "nextest_wrapper.sh: $NAME unavailable (soldr#3454): $1" >&2
    echo "  test command: $*" >&2
    echo "  build it with the tests (select the $NAME package, or" >&2
    echo "  soldr cargo build -p $NAME with the same --target/--profile)," >&2
    echo "  or name it in SOLDR_NEXTEST_NATIVE_WRAPPER. Tests never run unwrapped." >&2
    exit 98
}

profile_dir=""
for arg in "$@"; do
    parent="${arg%/*}"
    case "$parent" in
    */deps)
        profile_dir="${parent%/*}"
        break
        ;;
    */build/*/*/out)
        # Nightly build-dir layout (soldr#4777): the test binary lives in
        # <profile>/build/<pkg>/<hash>/out, not <profile>/deps.
        profile_dir="${parent%/build/*/*/out}"
        break
        ;;
    esac
done
[ -n "$profile_dir" ] || refuse "no test binary under a deps/ directory in the argv" "$@"
wrapper="$profile_dir/$NAME"
[ -x "$wrapper" ] && exec "$wrapper" "$@"

# soldr#4211: when the front door already ran the prebuild step outside test
# budgets, fail fast instead of compiling inside a test's slow-timeout window.
if [ "${SOLDR_NEXTEST_WRAPPER_NO_LAZY_BUILD:-}" = "1" ]; then
    refuse "not at $wrapper, and lazy in-test build is disabled (SOLDR_NEXTEST_WRAPPER_NO_LAZY_BUILD=1, soldr#4211)" "$@"
fi

# Step 3: build it once into $profile_dir.
[ -n "${CARGO:-}" ] || refuse "not at $wrapper, and no \$CARGO to build it with" "$@"
profile="${profile_dir##*/}"
[ "$profile" = debug ] && profile=test
above="${profile_dir%/*}"
target_root="$above"
triple=""
# `<root>/<triple>/<profile>` vs `<root>/<profile>`: a triple-shaped parent
# counts only when the directory above it is visibly a Cargo target root --
# its rustc info cache, its CACHEDIR.TAG, or the host-side `<profile>` dir a
# `--target` build puts build scripts and proc-macros in.
case "${above##*/}" in
*-*-*)
    root_candidate="${above%/*}"
    if [ -f "$root_candidate/.rustc_info.json" ] || [ -f "$root_candidate/CACHEDIR.TAG" ] ||
        [ -d "$root_candidate/${profile_dir##*/}" ]; then
        target_root="$root_candidate"
        triple="${above##*/}"
    fi
    ;;
esac
lock="$profile_dir/.$NAME.build-lock"
guard_open=0
if command -v flock >/dev/null 2>&1; then
    # Keep the guard inode even after unlocking: a waiter may already have
    # opened it. The directory protocol below also honors older wrappers.
    exec 9>>"$lock.guard" || refuse "could not open the build lock ($lock.guard)" "$@"
    flock -w 1800 9 || refuse "timed out waiting for the build lock ($lock.guard)" "$@"
    guard_open=1
fi
close_guard() {
    if [ "$guard_open" -eq 1 ]; then
        exec 9>&-
    fi
}
exec_built_wrapper() {
    close_guard
    exec "$wrapper" "$@"
}
build_wrapper() (
    # The waiting shell keeps the lock; Cargo and its broker must not inherit it.
    close_guard
    exec "$CARGO" "$@"
)
[ -x "$wrapper" ] && exec_built_wrapper "$@"
waited=0
until mkdir "$lock" 2>/dev/null; do # stdio-ok: "exists" is the expected answer while another test holds the lock
    [ -x "$wrapper" ] && exec_built_wrapper "$@"
    for marker in "$lock"/*; do
        owner="${marker##*/}"
        # Older shims wrote their PID inside a file named "pid".
        if [ "$owner" = pid ]; then
            read -r owner 2>/dev/null <"$marker" || continue # stdio-ok: another waiter may have removed it
        fi
        case "$owner" in
        *[!0-9]*|0|'') continue ;;
        esac
        # Only the waiter that removes this owner's marker can release the
        # lock. A delayed waiter must not remove a replacement builder's lock.
        if ! kill -0 "$owner" 2>/dev/null && rm "$marker" 2>/dev/null; then # stdio-ok: another waiter may have reclaimed it
            rmdir "$lock"
            continue 2
        fi
    done
    waited=$((waited + 1))
    [ "$waited" -le 1800 ] || refuse "timed out waiting for another test's build ($lock)" "$@"
    sleep 1
done
: >"$lock/$$" || refuse "could not record the build lock owner ($lock)" "$@"
if [ ! -x "$wrapper" ]; then
    echo "nextest_wrapper.sh: building $NAME into $profile_dir (soldr#3454)" >&2
    if [ -n "$triple" ]; then
        build_wrapper build -p "$NAME" --bin "$NAME" --profile "$profile" \
            --target "$triple" --target-dir "$target_root" 1>&2
    else
        build_wrapper build -p "$NAME" --bin "$NAME" --profile "$profile" \
            --target-dir "$target_root" 1>&2
    fi
fi
rm "$lock/$$"
rmdir "$lock"
[ -x "$wrapper" ] || refuse "building it with $CARGO did not produce $wrapper" "$@"
exec_built_wrapper "$@"
