# soldr-cli source

The `soldr` binary. The CLI itself, plus the trampoline that lets `soldr cargo …`, `soldr cook`, `soldr cache …`, and the daemon helpers share one entrypoint.

See the crate-level [`Cargo.toml`](../Cargo.toml) for the dependency graph and `lib.rs` for the public re-exports.

## Major modules

- `main.rs` + `soldr_main.rs` — thin binary shim (`main.rs`) calling the library CLI entry (`soldr_main.rs`) for mode detection, argv parsing, and dispatch.
- `cargo_front_door/` — `soldr cargo …` subcommand setup, env injection (`RUSTC_WRAPPER`, `CC`/`CXX`, target dir, jobserver).
- `cache/` — cache CLI subcommands and session coordination (`cache_lib/` lives in `crates/soldr-cache`).
- `daemon_entry.rs` + `daemon_status_render.rs` — CLI entry and rendering for the `soldr-daemon` multicall identity (`daemon/` runtime lives in `crates/soldr-daemon`).
- `wrapper.rs`, `wrapper_target.rs` — `RUSTC_WRAPPER` hot-path.
- `verdict/` — verdict ledger (soldr#3894): per-tool adapters over one key/record/store core; the cargo front door replays a recorded pass. See `docs/VERDICT_LEDGER.md`.
- `trampoline.rs`, `trampoline_layout.rs`, `trampoline_config.rs`, `trampoline_dep_info.rs` — `soldr cargo run` direct-exec trampoline.
- `multicall.rs` — argv[0] dispatch for shipped multicall identities (`soldr-daemon`, `zccache-soldr`, toolchain and compiler/linker shims).
- `*_tests.rs` — `#[path]`-included `#[cfg(test)] mod tests` files for the adjacent source module.
