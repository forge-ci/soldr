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
builds, Clippy and Dylint use nightly-2026-11-13. The lint library uses
Dylint 6.8.0 with its matching driver.

The [published catalogue](https://github.com/zackees/soldr-toolchain/issues/243)
provides Forge v0.3.0 for Rust 1.99.1, 1.100.1, 1.101.0 and nightly-2026-11-13
on x86-64 and ARM64 GNU Linux, ARM64 macOS and x86-64 Windows MSVC.
v0.2.3 and later compile `staticlib` and `cdylib` crates with `-C lto` natively
(0xtlt/forge#1450), so a release profile with `lto = "thin"` needs no
LLVM pin (soldr#5174).
On ARM64 macOS, select it explicitly with `SOLDR_CODEGEN_BACKEND=forge`;
`auto` keeps LLVM there. In the native evaluation, optimized Forge builds
had no variable debug info, so `lldb` could not show arguments or locals
(soldr#5165). Upstream marks the Windows target experimental
(`FORGE_EXPERIMENTAL_WINDOWS`), so Soldr does not select Forge on Windows
yet, even explicitly. Soldr checks the compiler's full commit
and host. The archive and extracted plugin have independent SHA-256 pins.
A matching installation in the toolchain lower can serve multiple jobs.
When neither an installed plugin nor a catalogue entry is available,
`auto` logs the reason and uses LLVM. Explicit Forge fails in that case.
A digest mismatch stops the build in both modes.

The published Linux plugins need glibc 2.34. On a host with an older glibc,
such as a manylinux_2_28 container, rustc cannot load them, so `auto` logs
that and uses LLVM, and explicit Forge fails.

Forge v0.2.3 wrote line tables and function names but no variables in
optimized builds (checked on x86-64 GNU Linux and ARM64 macOS). Breakpoints
and backtraces work on macOS; the Linux check was of the DWARF only. This has not been re-checked on v0.3.0. To inspect
arguments and locals in a release build with `debug = true`, set
`SOLDR_CODEGEN_BACKEND=llvm` (soldr#5253).

Soldr does not change Cargo's flags to select Forge. Its compiler wrapper
adds the plugin to code-generating units for the host only. Build scripts
and procedural macros use the compiler's standard backend, so their Cargo
metadata and cache keys are the same under Forge and LLVM, and Forge and
LLVM builds share them; a plugin upgrade does not rebuild them
(soldr#5173). Each code-generating unit's dep-info records the backend as
an `env-dep` on `SOLDR_CODEGEN_IDENTITY` (`forge:<plugin sha256>`, unset
for LLVM), which Cargo fingerprints for that unit alone: switching backends
or plugins rebuilds those units and nothing else, and Cargo never treats a
unit built by one backend as fresh for the other. The cache keys a plugin
by its content, not its install path (soldr#5172). `soldr cook` selects the
backend the same way as the build after it. On stable, only the compiler
process for a selected crate gets the crate-specific bootstrap setting
needed to load a plugin. The wrapper restricts unstable language features.

## Linux jemalloc THP tuning

On Linux hosts with at least 32 GiB of effective available memory and kernel
Transparent Huge Pages enabled (`always` or `madvise`), `soldr-daemon` injects
`MALLOC_CONF=thp:always,metadata_thp:always` and
`_RJEM_MALLOC_CONF=thp:always,metadata_thp:always` for `rustc`/`clippy-driver`/
`dylint-driver` children unless the caller already set either variable or opted
out with `SOLDR_DISABLE_JEMALLOC_THP=1` (soldr#4780).
