//! Guard ensuring the CLI entry point (`soldr_main.rs`) never uses
//! `std::env::args()`, which panics on non-UTF-8 OS arguments (soldr#2658).
//!
//! `soldr_main.rs` must collect `std::env::args_os()` and emit a clean exit-1
//! diagnostic on invalid UTF-8. Enforced as a portable source guard because
//! synthesizing non-UTF-8 `OsString`s requires `std::os::*` APIs banned outside
//! `crates/soldr-platform` by `platform_cfg_boundary_ratchet`. Scoped to the
//! entry point, which receives raw OS argv before dispatch.

use crate::common;

/// The one file that must never reintroduce the panicking form.
const ENTRY_POINT: &str = "crates/soldr-cli/src/soldr_main.rs";

#[test]
fn the_cli_entry_point_does_not_use_env_args() {
    // `common::workspace_root()` resolves at *runtime*. `CARGO_MANIFEST_DIR`
    // would bake this machine's path into the binary, which breaks the
    // nextest-archive replay on the target-run lanes (they remap the workspace
    // on a different host). `test_archived_source_tests_use_only_runtime_
    // workspace_resolution` enforces that, and caught this file.
    let path = common::workspace_root().join(ENTRY_POINT);
    let source = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));

    // Comments quote `std::env::args` while explaining the fix, so only
    // non-comment lines count. A crude strip is enough: this file has no
    // block comments containing the token.
    let code: String = source
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n");

    assert!(
        !code.contains("env::args()"),
        "{ENTRY_POINT} must collect argv with `env::args_os()` and reject \
         non-UTF-8 explicitly. `std::env::args()` panics mid-iteration on a \
         non-Unicode argument, which on Unix is reachable with an ordinary \
         non-UTF-8 path (soldr#2658)."
    );
    assert!(
        code.contains("env::args_os()"),
        "{ENTRY_POINT} should collect argv via `env::args_os()`; if the entry \
         point moved, move this guard with it rather than deleting it."
    );
}
