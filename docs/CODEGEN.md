# Rust code generation

Use `SOLDR_CODEGEN_BACKEND` to select the Rust code generator for managed
Soldr Cargo builds. The choice applies to dev, test and release profiles.

| Value | Behavior |
| --- | --- |
| `auto` (default) | Select Forge for supported native GNU Linux builds. Log the reason when using LLVM elsewhere, including macOS arm64, where Forge is opt-in. |
| `llvm` | Use the standard Rust backend without downloading Forge. |
| `forge` | Require a matching plugin. Fail if Soldr cannot select one. |

For example, run `SOLDR_CODEGEN_BACKEND=llvm soldr cargo test` to reproduce
a failure with LLVM. Cargo keeps the project's toolchain pin. Soldr's own
builds use Rust 1.100.1. The lint library declares nightly-2026-11-13 and
uses Dylint 6.6.0 with its matching driver.

The [published catalogue](https://github.com/zackees/soldr-toolchain/issues/243)
provides Forge v0.2.3 for Rust 1.99.1, 1.100.1 and nightly-2026-11-13
on x86-64 and ARM64 GNU Linux, ARM64 macOS and x86-64 Windows MSVC.
v0.2.3 compiles `staticlib` and `cdylib` crates with `-C lto` natively
(0xtlt/forge#1450), so a release profile with `lto = "thin"` needs no
LLVM pin (soldr#5174).
On ARM64 macOS, select it explicitly with `SOLDR_CODEGEN_BACKEND=forge`;
`auto` keeps LLVM there until a native evaluation supports changing the
default (soldr#5161). Upstream marks the Windows target experimental
(`FORGE_EXPERIMENTAL_WINDOWS`), so Soldr does not select Forge on Windows
yet, even explicitly. Soldr checks the compiler's full commit
and host. The archive and extracted plugin have independent SHA-256 pins.
A matching installation in the toolchain lower can serve multiple jobs.
When neither an installed plugin nor a catalogue entry is available,
`auto` logs the reason and uses LLVM. Explicit Forge fails in that case.
A digest mismatch stops the build in both modes.

Cargo fingerprints include the plugin digest. Soldr keeps its existing
compiler wrapper and cache admission path. Build scripts and procedural
macros use the compiler's standard backend. On stable, only the compiler
process for a selected crate gets the crate-specific bootstrap setting
needed to load a plugin. The wrapper restricts unstable language features.

## Linux jemalloc THP tuning

On Linux hosts with at least 32 GiB of effective available memory and kernel
Transparent Huge Pages enabled (`always` or `madvise`), `soldr-daemon` injects
`MALLOC_CONF=thp:always,metadata_thp:always` and
`_RJEM_MALLOC_CONF=thp:always,metadata_thp:always` for `rustc`/`clippy-driver`/
`dylint-driver` children unless the caller already set either variable or opted
out with `SOLDR_DISABLE_JEMALLOC_THP=1` (soldr#4780).
