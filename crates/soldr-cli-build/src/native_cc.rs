//! Native C/C++ compiler caching via the `zccache-soldr` wrapper shim.
//!
//! Prepends the `zccache-soldr` shim to `CC`/`CXX` and target-specific
//! `CC_<triple>`/`CXX_<triple>` env vars so `cc-rs` build scripts share the
//! managed compile cache alongside `rustc`.
//!
//! ## Policy
//!
//! - **Default-on** whenever zccache is the active `RUSTC_WRAPPER`, global
//!   caching is enabled, and `SOLDR_NATIVE_CACHE` is unset or truthy. Setting
//!   `SOLDR_NATIVE_CACHE=0` (`false`/`off`/`no`) disables only native wrapping.
//! - **No double-wrap**: values already starting with a recognized wrapper
//!   (`KNOWN_WRAPPERS`) are left untouched.
//! - **Target compilers** (`CC_<triple>`, as `soldr build --target` exports):
//!   wrapped when set; only Darwin synthesizes a missing one. A launcher
//!   script whose bytes do not identify its compiler stays unwrapped.
//! - **Windows**: wraps user-explicit `CC`/`CXX` values only and never
//!   synthesizes a default `cc`/`c++`, preserving `cc-rs`'s `vcvars`
//!   autodetection for `cl.exe`. Unix synthesizes bare `cc`/`c++` when unset.

use crate::core::SoldrError;
use soldr_core::core::{CommandEnvExt as _, CommandTargetEnvExt as _, EnvFamily, EnvKey, EnvName};
use std::ffi::{OsStr, OsString};
use std::io::Read as _;
use std::path::Path;

/// Env-var that disables only the native-cache injection. `SOLDR_NATIVE_CACHE=0`
/// (or `false` / `off` / `no`) skips this module; rustc-side zccache caching
/// stays on. Truthy values (`1`, `true`, `yes`, any other non-empty string)
/// keep the default-on behaviour.
pub const NATIVE_CACHE_ENV_VAR: &str = "SOLDR_NATIVE_CACHE";

/// Basenames of compiler-cache wrappers we recognize. Used to avoid
/// double-wrapping a `CC="<wrapper> <real-compiler>"` value that the
/// user (or another tool) already set.
const KNOWN_WRAPPERS: &[&str] = &["zccache", "zccache-soldr", "sccache", "ccache", "cachepot"];

/// Outcome of evaluating the opt-outs. The variants drive what the
/// caller does: `Inject` runs the full wrapping pass, including the
/// synthesised default for unset `CC` / `CXX`; `InjectExistingOnly`
/// wraps user-set values but leaves unset vars alone (Windows
/// default); `UserDisabled` skips everything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeCacheDecision {
    /// Inject wrapping for set + unset compiler env vars.
    Inject,
    /// Inject wrapping only when the user already set the env var —
    /// don't synthesize a default. Windows: cc-rs's vcvars autodetection
    /// must keep working when CC is unset, so we never inject a default.
    InjectExistingOnly,
    /// User opted out via `SOLDR_NATIVE_CACHE`. Don't inject.
    UserDisabled,
}

/// Compute the decision for the current process. Pure: only inspects
/// the env var and the compile-time host platform.
pub fn native_cache_decision() -> NativeCacheDecision {
    if env_is_falsy(
        soldr_core::core::EnvKey::SoldrNativeCache
            .get_os()
            .as_deref(),
    ) {
        return NativeCacheDecision::UserDisabled;
    }
    // The host decides the injection policy: Windows only reuses an
    // existing shim, other hosts inject one.
    if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
        return NativeCacheDecision::InjectExistingOnly;
    }
    NativeCacheDecision::Inject
}

/// True when the shim binary is reachable — either as an existing file
/// at the resolved path, or as a bare basename that can plausibly be
/// found via PATH lookup. Production callers materialize
/// `zccache-soldr` from the main `soldr` binary first; the bare-basename
/// branch keeps unit tests and unusual external callers defensive.
fn shim_is_available(shim: &Path) -> bool {
    if shim.is_file() {
        return true;
    }
    let is_bare_basename = shim
        .file_name()
        .map(|n| Path::new(n) == shim)
        .unwrap_or(false);
    if !is_bare_basename {
        return false;
    }
    let Some(basename) = shim.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let Some(path_env) = soldr_core::core::EnvKey::Path.get_os() else {
        return false;
    };
    std::env::split_paths(&path_env).any(|dir| {
        let candidate = dir.join(basename);
        candidate.is_file()
    })
}

/// True when the env value resolves to "the user opted out". Empty /
/// missing returns false (default-on). The set of opt-out strings
/// mirrors the soldr convention used by `SOLDR_NO_GC_TARGET` etc.
fn env_is_falsy(value: Option<&OsStr>) -> bool {
    let Some(raw) = value else { return false };
    let Some(s) = raw.to_str() else { return false };
    let t = s.trim();
    crate::core::is_off_value(t)
}

/// Inject `CC` / `CXX` (and matching target-specific variants if the
/// user has set them) so cc-rs invocations run `<zccache> <real-cc>`
/// instead of `<real-cc>` directly. Idempotent: re-running with already-
/// wrapped values is a no-op.
///
/// `wrapper_shim` must be the path to the `zccache-soldr` shim
/// (soldr#1368) — the stable RUSTC_WRAPPER/CC shim that forwards a
/// compile to the soldr-daemon embedded zccache service over the
/// broker SESSION route. cc-rs will spawn
/// `zccache-soldr <abs-compiler> <args>`; the shim strips its own argv[0]
/// and dispatches `[<abs-compiler>, ...args]` to the daemon, which detects
/// the C/C++ compiler family by basename.
///
/// The underlying compiler is resolved to an ABSOLUTE path here because
/// the daemon invokes it with `Command::new(compiler)` under an
/// env_clear + replay, so a bare `cc` on the child's PATH is not reliably
/// found.
///
/// `target` is the active cargo build target (`x86_64-unknown-linux-gnu`,
/// etc.) when known; passed through to discover target-specific
/// `CC_<triple>` / `CXX_<triple>` values cc-rs honors.
pub fn inject_native_cache_env(
    cargo: &mut std::process::Command,
    wrapper_shim: &Path,
    target: Option<&str>,
) -> Result<(), SoldrError> {
    let decision = native_cache_decision();
    let synthesize_default = match decision {
        NativeCacheDecision::Inject => true,
        NativeCacheDecision::InjectExistingOnly => false,
        NativeCacheDecision::UserDisabled => return Ok(()),
    };

    // soldr#1374 / #1368 followup: skip injection when the wrapper path
    // is not actually spawnable. Native-C caching is a perf enhancement,
    // not a correctness requirement.
    if !shim_is_available(wrapper_shim) {
        return Ok(());
    }

    let wrapper = wrapper_shim.as_os_str().to_os_string();

    // Generic CC / CXX.
    for (var, default_compiler) in [(EnvKey::Cc, "cc"), (EnvKey::Cxx, "c++")] {
        if let Some(wrapped) =
            wrap_compiler_env(var, default_compiler, &wrapper, synthesize_default)
        {
            cargo.env_key(var, wrapped);
        }
    }

    // Target-specific variants. cc-rs 1.2.x reads these in order:
    //   1. `<TOOL>_<target-with-hyphens>`
    //   2. `<TOOL>_<target-as-snake>`
    //   3. `TARGET_<TOOL>` / `HOST_<TOOL>`
    //   4. `<TOOL>` (fallback)
    //
    // Most shells cannot conveniently export names with hyphens, so soldr's
    // own prep layers historically set only the snake form. Mirror the same
    // wrapped compiler into both spellings so cc-rs's first lookup key does
    // not fall through to generic `CC`.
    if let Some(triple) = target {
        // Elsewhere a synthesized `cc` would be the host's compiler.
        let darwin = soldr_core::core::TargetTriple::from_triple(triple)
            .is_ok_and(soldr_core::core::TargetTriple::is_darwin);
        for (prefix, default_compiler) in [
            (EnvFamily::Cc, default_c_compiler_for_target(triple)),
            (EnvFamily::Cxx, default_cxx_compiler_for_target(triple)),
        ] {
            wrap_target_compiler_envs(
                cargo,
                prefix,
                triple,
                default_compiler,
                &wrapper,
                if darwin {
                    TargetCompilerPolicy::WrapOrSynthesize { synthesize_default }
                } else {
                    TargetCompilerPolicy::WrapIdentified
                },
            );
        }
    }

    // Let cc-rs strip the wrapper when classifying the real compiler
    // beneath it. Without this, cc-rs may decide that
    // `CC="zccache-soldr cc"` names a compiler called `zccache-soldr`,
    // not a wrapper. The value must be the wrapper's file stem. Honor an
    // existing user value — they may already have CC_KNOWN_WRAPPER_CUSTOM
    // set to a different wrapper (sccache, etc.) and we don't want to
    // clobber it.
    if soldr_core::core::EnvKey::CcKnownWrapperCustom
        .get_os()
        .is_none()
    {
        let stem = wrapper_shim
            .file_stem()
            .and_then(OsStr::to_str)
            .unwrap_or("zccache-soldr");
        cargo.env_key(soldr_core::core::EnvKey::CcKnownWrapperCustom, stem);
    }

    Ok(())
}

/// How a target-scoped `CC_<triple>` / `CXX_<triple>` is wrapped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TargetCompilerPolicy {
    /// Wrap any value; an unset one becomes the default when asked to.
    WrapOrSynthesize { synthesize_default: bool },
    /// Wrap only a value that is set and names an identifiable compiler.
    WrapIdentified,
}

fn wrap_target_compiler_envs(
    cargo: &mut std::process::Command,
    prefix: EnvFamily,
    triple: &str,
    default_compiler: &str,
    wrapper: &OsStr,
    policy: TargetCompilerPolicy,
) {
    let dashed = prefix.target(triple);
    let snake = prefix.with_segment(&triple.replace(['-', '.'], "_"));
    let existing = command_env_value(cargo, dashed.name())
        .or_else(|| command_env_value(cargo, snake.name()))
        .or_else(|| dashed.get_os())
        .or_else(|| snake.get_os());
    let synthesize_default = match policy {
        TargetCompilerPolicy::WrapOrSynthesize { synthesize_default } => synthesize_default,
        TargetCompilerPolicy::WrapIdentified => {
            if !existing.as_deref().is_some_and(names_identifiable_compiler) {
                return;
            }
            false
        }
    };

    if let Some(wrapped) =
        wrap_compiler_value(existing, default_compiler, wrapper, synthesize_default)
    {
        cargo.env_target(&snake, &wrapped);
        if dashed != snake {
            cargo.env_target(&dashed, wrapped);
        }
    }
}

/// Whether the bytes of the compiler in `value` identify the compiler.
///
/// The cache keys a C compile on the bytes and the `--version` text of the
/// executable it is given, and remembers both until that file changes. A
/// launcher script (`exec real-gcc "$@"`) does not change when `real-gcc` is
/// upgraded, and a hit would return an object of the old compiler. Binaries are fine, and so are two kinds of script: Soldr's
/// content-addressed cc drivers and anything in the immutable Nix store.
fn names_identifiable_compiler(value: &OsStr) -> bool {
    let Some(value) = value.to_str() else {
        return false;
    };
    let resolved = resolve_compiler_to_abs(value);
    let Some(resolved) = resolved.to_str() else {
        return false;
    };
    let whole = Path::new(resolved);
    let executable = if whole.is_file() {
        whole
    } else {
        Path::new(split_leading_executable(resolved).0)
    };
    // `/usr/lib/ccache/gcc` and the like: the real path names the wrapper.
    let Ok(real) = executable.canonicalize() else {
        return false;
    };
    if real.to_str().is_none_or(path_is_known_wrapper) {
        return false;
    }
    if real.starts_with("/nix/store") {
        return true;
    }
    let mut head = Vec::new();
    let read = std::fs::File::open(&real)
        .and_then(|file| file.take(SCRIPT_HEAD_BYTES).read_to_end(&mut head));
    if read.is_err() {
        return false;
    }
    !head.starts_with(b"#!")
        || head
            .windows(CC_DRIVER_MARKER.len())
            .any(|window| window == CC_DRIVER_MARKER)
}

/// The comment in every cc driver script Soldr generates
/// (`cc_clang_cross.rs`); the script names its compiler by versioned path.
const CC_DRIVER_MARKER: &[u8] = b"generated by soldr; content-addressed cc driver";

/// Enough of a script to find [`CC_DRIVER_MARKER`].
const SCRIPT_HEAD_BYTES: u64 = 4096;

fn command_env_value(command: &std::process::Command, key: &str) -> Option<OsString> {
    command
        .get_envs()
        .find(|(candidate, _)| *candidate == OsStr::new(key))
        .and_then(|(_, value)| value.map(OsString::from))
}

/// Resolve a bare compiler name (`cc`, `c++`, `musl-gcc`, …) — including the
/// leading executable of a multi-word `CC_<t>` command like
/// `"clang --target=... -isysroot ..."` — to an absolute path via a PATH
/// lookup in the current process (soldr#1368, soldr#5753).
/// The daemon spawns the compiler with `Command::new(compiler)` under an
/// env_clear + replay, so bare names are not reliably resolved on the
/// child side — resolve here where soldr's own PATH still holds. Returns
/// the input unchanged when the leading executable is already absolute,
/// names an existing file (including space-bearing paths), or cannot be
/// found on PATH.
fn resolve_compiler_to_abs(name: &str) -> OsString {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return OsString::from(name);
    }
    let candidate = Path::new(trimmed);
    if candidate.is_absolute() || candidate.is_file() {
        return OsString::from(trimmed);
    }
    let (exe, rest) = split_leading_executable(trimmed);
    let resolved = resolve_executable_on_path(exe);
    if rest.is_empty() {
        resolved
    } else {
        let mut out = resolved;
        out.push(" ");
        out.push(rest);
        out
    }
}

fn split_leading_executable(command: &str) -> (&str, &str) {
    match command.find(char::is_whitespace) {
        Some(idx) => (&command[..idx], command[idx..].trim_start()),
        None => (command, ""),
    }
}

fn resolve_executable_on_path(exe: &str) -> OsString {
    let candidate = Path::new(exe);
    if candidate.is_absolute() || candidate.is_file() {
        return OsString::from(exe);
    }
    let exts: &[&str] =
        if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
            &["", ".exe", ".bat", ".cmd"]
        } else {
            &[""]
        };
    if let Some(path) = soldr_core::core::EnvKey::Path.get_os() {
        for dir in std::env::split_paths(&path) {
            for ext in exts {
                let file = if ext.is_empty() {
                    dir.join(exe)
                } else {
                    dir.join(format!("{exe}{ext}"))
                };
                if file.is_file() {
                    return file.into_os_string();
                }
            }
        }
    }
    OsString::from(exe)
}

fn default_c_compiler_for_target(triple: &str) -> &'static str {
    if soldr_core::core::TargetTriple::from_triple(triple)
        .is_ok_and(soldr_core::core::TargetTriple::is_linux_musl)
    {
        "musl-gcc"
    } else {
        "cc"
    }
}

fn default_cxx_compiler_for_target(triple: &str) -> &'static str {
    if soldr_core::core::TargetTriple::from_triple(triple)
        .is_ok_and(soldr_core::core::TargetTriple::is_linux_musl)
    {
        "musl-g++"
    } else {
        "c++"
    }
}

/// Compute the wrapped value for one compiler env var. Returns `None`
/// when no change is needed (already wrapped by a known wrapper, or
/// already wrapped by us). Returns `Some(value)` otherwise — including
/// the synthesized default when the env var was unset.
///
/// `default_compiler` is the bare compiler basename to use when the
/// env var is unset (e.g. `cc`, `c++`). Resolution of those bare names
/// to absolute paths is cc-rs's job at compile time; we deliberately
/// don't pin them here so the user's PATH still wins.
fn wrap_compiler_env(
    var: impl Into<EnvName>,
    default_compiler: &str,
    wrapper: &OsStr,
    synthesize_default: bool,
) -> Option<OsString> {
    wrap_compiler_value(
        var.into().get_os(),
        default_compiler,
        wrapper,
        synthesize_default,
    )
}

fn wrap_compiler_value(
    existing: Option<OsString>,
    default_compiler: &str,
    wrapper: &OsStr,
    synthesize_default: bool,
) -> Option<OsString> {
    // Decide what the underlying compiler is. Two cases:
    //   - var is unset → use the bare default (`cc` / `c++`) when the
    //     caller asked us to synthesize one; otherwise skip and let
    //     cc-rs's own discovery handle it (the Windows path).
    //   - var is set → respect it, unless it's already wrapped.
    let underlying = match existing {
        Some(raw) => {
            // Trim leading whitespace; cc-rs splits on whitespace
            // anyway so any extra is harmless, but we want a clean
            // value to test against.
            let s = raw.to_string_lossy().trim().to_string();
            if s.is_empty() {
                if !synthesize_default {
                    return None;
                }
                default_compiler.to_string()
            } else if value_already_wrapped(&s, wrapper) {
                // Already wrapped by some wrapper we recognize. Don't
                // double-wrap. Caller treats `None` as "no env change".
                return None;
            } else {
                s
            }
        }
        None => {
            if !synthesize_default {
                return None;
            }
            default_compiler.to_string()
        }
    };

    // cc-rs runs a value that is an existing path as it is, but splits
    // `<wrapper> <compiler>` on whitespace: a space in either path would turn
    // a working compile into a failing one. Run such a compiler uncached.
    let has_space = |path: &str| path.contains(char::is_whitespace);
    if wrapper.to_str().is_some_and(has_space)
        || (has_space(&underlying) && Path::new(&underlying).is_file())
    {
        return None;
    }

    // Build `<wrapper> <abs-underlying>`. Use OsString throughout so we
    // don't lose non-UTF8 bytes from the wrapper path on Linux/macOS.
    // The underlying compiler is resolved to an absolute path so the
    // daemon's `Command::new(compiler)` (env_clear + replay) finds it.
    let mut wrapped = OsString::new();
    wrapped.push(wrapper);
    wrapped.push(" ");
    wrapped.push(resolve_compiler_to_abs(&underlying));
    Some(wrapped)
}

fn value_already_wrapped(value: &str, wrapper: &OsStr) -> bool {
    if let Some(wrapper_str) = wrapper.to_str() {
        if !wrapper_str.is_empty()
            && value
                .strip_prefix(wrapper_str)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
        {
            return true;
        }
    }
    value_starts_with_known_wrapper(value)
}

/// True when the leading executable token (including quoted or unquoted
/// space-bearing paths like `/tmp/my tools/zccache-soldr /usr/bin/clang` or
/// `C:\Program Files\soldr\zccache-soldr.exe clang-cl`) names a
/// compiler-cache wrapper we recognize.
///
/// Path splitting is done manually on both `/` and `\` separators
/// regardless of host OS — soldr may see Windows-style paths in `CC`
/// from cross-builds even on Linux runners, and the Rust standard
/// library's `Path` only recognizes the host's native separator.
fn value_starts_with_known_wrapper(value: &str) -> bool {
    let trimmed = value.trim_start();
    if trimmed.is_empty() {
        return false;
    }
    for quote in ['"', '\''] {
        if let Some(rest) = trimmed.strip_prefix(quote) {
            if let Some(end) = rest.find(quote) {
                return path_is_known_wrapper(&rest[..end]);
            }
        }
    }
    let mut words = trimmed.split_whitespace();
    let Some(first) = words.next() else {
        return false;
    };
    if path_is_known_wrapper(first) {
        return true;
    }
    if !looks_like_path_start(first) {
        return false;
    }
    // Unquoted path containing spaces: scan continuation words that do not
    // begin a new flag or absolute path root until we see a component ending
    // in a known wrapper basename.
    for word in words {
        if word.starts_with(['-', '/', '\\']) || starts_with_windows_drive(word) {
            break;
        }
        if word.contains(['/', '\\']) && path_is_known_wrapper(word) {
            return true;
        }
    }
    false
}

fn path_is_known_wrapper(path: &str) -> bool {
    let basename = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let stem = match basename.rsplit_once('.') {
        Some((stem, _ext)) if !stem.is_empty() => stem,
        _ => basename,
    };
    KNOWN_WRAPPERS.iter().any(|w| stem.eq_ignore_ascii_case(w))
}

fn looks_like_path_start(token: &str) -> bool {
    token.contains(['/', '\\']) || starts_with_windows_drive(token)
}

fn starts_with_windows_drive(token: &str) -> bool {
    let bytes = token.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

#[cfg(test)]
#[path = "native_cc_tests.rs"]
mod tests;
