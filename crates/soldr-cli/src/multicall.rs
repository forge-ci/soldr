//! Busybox-style argv[0] dispatch for multicall shim identities.
//!
//! Shim installers hardlink, symlink, or copy the single `soldr` binary under
//! each shim name (`cargo`, `rustc`, `soldr-daemon`, `zccache-soldr`, etc.),
//! and this module selects the fast path before clap/tokio startup.

use std::borrow::Cow;
use std::env;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

const TOOLCHAIN_TOOLS: &[&str] = &[
    "cargo",
    "rustc",
    "rustfmt",
    "clippy-driver",
    "rustdoc",
    "rustup",
];
const ZCCACHE_SOLDR: &str = "zccache-soldr";
const SOLDR_DAEMON: &str = "soldr-daemon";
const SOLDR_AGENT: &str = "soldr-agent";
const SOLDR_UI: &str = "soldr-ui";
const SOLDR_DYLINT: &str = "soldr-dylint";

#[derive(Debug, PartialEq)]
pub(crate) enum MulticallDispatch {
    SoldrArgs(Vec<String>),
    Exit(i32),
    ExitCode(ExitCode),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShimIdentity {
    Toolchain(&'static str),
    Clang(ClangTool),
    ZccacheSoldr,
    SoldrDaemon,
    SoldrDylint,
    SoldrAgent,
    SoldrUi,
    TestCapacityRunner,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClangTool {
    Clang,
    ClangPP,
}

impl ClangTool {
    fn msvc_downstream(self) -> &'static str {
        "clang-cl"
    }

    fn passthrough_downstream(self) -> &'static str {
        match self {
            ClangTool::Clang => "clang",
            ClangTool::ClangPP => "clang++",
        }
    }
}

/// Out-of-band carrier for a shim's argv[0] identity (soldr#1934).
///
/// Set by the `sh` trampoline that wheel-repaired installs use in place of a
/// hardlinked shim (see [`crate::shim_dir::trampoline_shim_body`]). A
/// trampoline cannot set argv[0] portably — `exec -a` is a bashism and
/// `/bin/sh` is `dash` on most Linux distributions — so it hands the shim path
/// over in the environment instead.
pub(crate) const SHIM_ARGV0_ENV: &str = "SOLDR_ARGV0_SHIM";

/// Rewrite argv[0] from [`SHIM_ARGV0_ENV`] so a trampoline invocation is
/// indistinguishable from a hardlinked one.
///
/// This must run before *any* argv inspection. The whole point is that
/// `toolchain_shim_should_defer_to_rustc_wrapper`, `classify_argv0`, the
/// `RUSTC_WRAPPER` positional contract, and `strip_self_from_path` all keep
/// reading the same argv they were written against — a shape-specific branch
/// in each of them is what 0.8.26 got wrong, one caller at a time.
///
/// The variable is removed on the way through: it describes *this* process's
/// invocation, and a child that inherited it would misidentify itself.
pub(crate) fn apply_shim_argv0_override(raw_args: Vec<String>) -> Vec<String> {
    let Some(shim_path) = crate::core::EnvKey::SoldrArgv0Shim.get_os() else {
        return raw_args;
    };
    crate::core::EnvKey::SoldrArgv0Shim.remove_var();
    let Some(shim_path) = shim_path.to_str().filter(|value| !value.is_empty()) else {
        return raw_args;
    };
    // Only argv[0] moves. `"$@"` reached us untouched, so every remaining
    // index already matches the hardlink shape.
    let mut rebuilt = Vec::with_capacity(raw_args.len().max(1));
    rebuilt.push(shim_path.to_string());
    rebuilt.extend(raw_args.into_iter().skip(1));
    rebuilt
}

/// Whether argv0 selects a multicall shim identity (rustc/cargo/clang/...)
/// rather than the plain `soldr` front door. Shim entries are by definition
/// sanctioned re-entrancy (soldr#2547).
pub(crate) fn is_shim_identity(argv0: &str) -> bool {
    classify_argv0(argv0).is_some()
}

pub(crate) fn maybe_dispatch(raw_args: &[String]) -> Option<MulticallDispatch> {
    let argv0 = raw_args.first().map(String::as_str).unwrap_or("");
    match classify_argv0(argv0)? {
        ShimIdentity::Toolchain(tool) => {
            strip_self_from_path(argv0);
            let forwarded = &raw_args[1..];
            if tool == "cargo"
                && is_dylint_package_metadata_probe(forwarded)
                && crate::core::EnvKey::SoldrPorcelain.get_os().is_none()
                && crate::dylint_toolchain::prepared_scope_is_inherited()
            {
                // Dylint asks each lint package for its metadata before building.
                // The parent has prepared the nightly and this probe cannot compile.
                // Forward the probe before the CLI runtime starts.
                crate::core::EnvKey::Makeflags.remove_var();
                crate::core::EnvKey::CargoMakeflags.remove_var();
                let code = crate::toolchain::run_toolchain_passthrough(tool, forwarded)
                    .unwrap_or_else(|error| {
                        eprintln!("soldr: {error}");
                        1
                    });
                return Some(MulticallDispatch::Exit(code));
            }
            let mut args = Vec::with_capacity(raw_args.len());
            args.push(tool.to_string());
            args.extend(raw_args.iter().skip(1).cloned());
            Some(MulticallDispatch::SoldrArgs(args))
        }
        ShimIdentity::SoldrUi => {
            let mut args = vec!["ui".to_string()];
            args.extend(raw_args.iter().skip(1).cloned());
            Some(MulticallDispatch::SoldrArgs(args))
        }
        ShimIdentity::Clang(tool) => Some(MulticallDispatch::Exit(run_clang_shim(tool, argv0))),
        ShimIdentity::ZccacheSoldr => Some(MulticallDispatch::Exit(run_zccache_soldr())),
        ShimIdentity::SoldrDaemon => Some(MulticallDispatch::Exit(crate::daemon_entry::run())),
        ShimIdentity::SoldrAgent => {
            let mut args = vec!["agent".into(), "run".into()];
            args.extend(raw_args.iter().skip(1).cloned());
            Some(MulticallDispatch::SoldrArgs(args))
        }
        ShimIdentity::SoldrDylint => Some(MulticallDispatch::Exit(run_soldr_dylint(raw_args))),
        ShimIdentity::TestCapacityRunner => {
            let mut args = vec![crate::test_capacity_runner::SHIM_NAME.to_string()];
            args.extend(raw_args.iter().skip(1).cloned());
            Some(MulticallDispatch::SoldrArgs(args))
        }
    }
}

fn is_dylint_package_metadata_probe(args: &[String]) -> bool {
    args.iter()
        .map(String::as_str)
        .eq(["metadata", "--format-version", "1", "--no-deps"])
}

pub(crate) fn toolchain_shim_should_defer_to_rustc_wrapper(raw_args: &[String]) -> bool {
    let Some(rustc_path) = raw_args.get(1) else {
        return false;
    };
    if !is_rustc_wrapper_passthrough_tool(rustc_path) {
        return false;
    }
    let argv0 = raw_args.first().map(String::as_str).unwrap_or("");
    matches!(
        classify_argv0(argv0),
        Some(ShimIdentity::Toolchain("rustc")) | Some(ShimIdentity::Toolchain("clippy-driver"))
    )
}

fn is_rustc_wrapper_passthrough_tool(arg: &str) -> bool {
    // soldr#4965: delegate to `wrapper::is_wrapper_invocation` so compiler-named
    // shims and wrapper dispatch share one list (`rustc`, `clippy-driver`,
    // `dylint-driver`) and cannot drift again.
    crate::wrapper::is_wrapper_invocation(arg)
}

fn classify_argv0(argv0: &str) -> Option<ShimIdentity> {
    let stem = argv0_stem(argv0)?;
    for &tool in TOOLCHAIN_TOOLS {
        if stem == tool {
            return Some(ShimIdentity::Toolchain(tool));
        }
    }
    match stem.as_str() {
        "clang" => Some(ShimIdentity::Clang(ClangTool::Clang)),
        "clang++" => Some(ShimIdentity::Clang(ClangTool::ClangPP)),
        ZCCACHE_SOLDR => Some(ShimIdentity::ZccacheSoldr),
        SOLDR_DAEMON => Some(ShimIdentity::SoldrDaemon),
        SOLDR_AGENT => Some(ShimIdentity::SoldrAgent),
        SOLDR_UI => Some(ShimIdentity::SoldrUi),
        SOLDR_DYLINT => Some(ShimIdentity::SoldrDylint),
        crate::test_capacity_runner::SHIM_NAME => Some(ShimIdentity::TestCapacityRunner),
        _ => None,
    }
}

fn run_soldr_dylint(raw_args: &[String]) -> i32 {
    match crate::wrapper::run_rustc_wrapper(raw_args, crate::startup_profile::WrapperProfile::new())
    {
        Ok(code) => {
            let code = normalize_exit_code(code);
            if code == 0 {
                // soldr#3989: cargo-dylint reads the suffixed copy from the
                // profile dir, not the build-dir out-dir it lands in.
                crate::dylint_library_uplift::uplift_suffixed_library(raw_args);
            }
            code
        }
        Err(err) => {
            eprintln!("soldr-dylint: wrapper dispatch failed: {err}");
            // This line IS the explanation for the non-zero exit; without
            // the mark, the soldr#2024 exit annotation would follow it
            // claiming "soldr emitted no diagnostic" — actively misleading
            // right under a printed diagnostic (soldr#2634 finding 3).
            crate::exit_guard::mark_spoke();
            101
        }
    }
}

fn argv0_stem(argv0: &str) -> Option<String> {
    let file_name = Path::new(argv0).file_name()?.to_string_lossy();
    let file_name = file_name.as_ref();
    let suffix_start = file_name.len().saturating_sub(4);
    let stem = if file_name
        .get(suffix_start..)
        .is_some_and(|suffix| suffix.eq_ignore_ascii_case(".exe"))
    {
        file_name.get(..suffix_start).unwrap_or(file_name)
    } else {
        file_name
    };
    if stem.is_empty() {
        None
    } else {
        Some(stem.to_string())
    }
}

fn strip_self_from_path(argv0: &str) {
    let Some(shim_dir) = current_shim_dir(argv0) else {
        return;
    };
    let Some(existing) = crate::core::EnvKey::Path.get_os() else {
        return;
    };
    let separator =
        if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
            ';'
        } else {
            ':'
        };
    let existing = existing.to_string_lossy();
    let new_path = filter_path(&existing, &shim_dir, separator);
    crate::core::EnvKey::Path.set_var(new_path);
}

/// Which directory to drop from `PATH` — the one the *shim* lives in.
///
/// argv[0] leads (soldr#1934). Without a directory there, the shim was found on
/// `PATH`. A hard link or copy is its own `current_exe()`. A symlink is not
/// (soldr#5287): `current_exe()` is the real soldr, whose directory belongs on
/// `PATH`, so look for the entry that led to it. `None` scrubs nothing.
/// Keep the invoked spelling for matching entries in `PATH`.
fn current_shim_dir(argv0: &str) -> Option<PathBuf> {
    let invoked = Path::new(argv0);
    if let Some(dir) = invoked.parent().filter(|p| !p.as_os_str().is_empty()) {
        return Some(dir.to_path_buf());
    }
    let exe = env::current_exe().ok()?;
    let stem = argv0_stem(argv0)?;
    if exe.file_stem().is_some_and(|name| name == stem.as_str()) {
        return exe.parent().map(Path::to_path_buf);
    }
    let path = crate::core::EnvKey::Path.get_os()?;
    let file = exe_filename(&stem);
    let found = env::split_paths(&path)
        .find(|dir| crate::platform::fs::identity::same_file(&dir.join(&file), &exe));
    found
}

fn canonicalize_or_self(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

fn filter_path(existing: &str, shim_dir: &Path, separator: char) -> String {
    // PATH may contain the symlink spelling that invoked the shim.
    let canonical = canonicalize_or_self(shim_dir);
    let shim_str = shim_dir.to_string_lossy();
    let canonical_str = canonical.to_string_lossy();
    let windows =
        crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows;
    let same_path = |first: &str, second: &str| {
        if windows {
            first.eq_ignore_ascii_case(second)
        } else {
            first == second
        }
    };
    let mut out = String::with_capacity(existing.len());
    let mut first = true;
    for entry in existing.split(separator) {
        if entry.is_empty() {
            continue;
        }
        if same_path(entry, &shim_str)
            || same_path(entry, &canonical_str)
            || (shim_dir != canonical
                && Path::new(entry)
                    .canonicalize()
                    .is_ok_and(|path| same_path(&path.to_string_lossy(), &canonical_str)))
        {
            continue;
        }
        if !first {
            out.push(separator);
        }
        out.push_str(entry);
        first = false;
    }
    out
}

fn run_zccache_soldr() -> i32 {
    let mut rustc_argv: Vec<String> = env::args().skip(1).collect();
    if rustc_argv.is_empty() {
        eprintln!(
            "zccache-soldr: missing compiler-path argument (wrapper contract is \
             `[wrapper_path, compiler_path, ...compiler_args]`)"
        );
        crate::exit_guard::mark_spoke();
        return 2;
    }
    // Resolve bare compiler names (e.g. `clang` from cross-compile `CC_*`
    // values like `CC_x86_64_apple_darwin="clang --target=..."`) against the
    // client's PATH before IPC, matching standalone `zccache` (soldr#5026).
    rustc_argv[0] = resolve_zccache_soldr_compiler(
        &rustc_argv[0],
        crate::core::EnvKey::Path.get_os().as_deref(),
    );

    match crate::compile_dispatch::dispatch_compile(
        &rustc_argv,
        std::io::stdout(),
        std::io::stderr(),
    ) {
        Ok(code) => normalize_exit_code(code),
        Err(failure) => {
            eprintln!("zccache-soldr: dispatch failed: {failure}");
            crate::exit_guard::mark_spoke();
            101
        }
    }
}

/// Resolve a bare compiler executable name (no path separators) against `PATH`
/// before forwarding `zccache-soldr <compiler> <args...>` over IPC.
/// Explicit paths and unresolved names are returned unchanged.
fn resolve_zccache_soldr_compiler(compiler: &str, path_value: Option<&std::ffi::OsStr>) -> String {
    if compiler.is_empty() || compiler.contains('/') || compiler.contains('\\') {
        return compiler.to_string();
    }
    path_value
        .and_then(|path| crate::exec_cmd::find_on_path(compiler, path))
        .map(|resolved| resolved.to_string_lossy().into_owned())
        .unwrap_or_else(|| compiler.to_string())
}

fn run_clang_shim(tool: ClangTool, argv0: &str) -> i32 {
    let argv: Vec<OsString> = env::args_os().collect();
    let args = argv.get(1..).unwrap_or(&[]);
    let downstream = if argv_has_msvc_target(args) {
        tool.msvc_downstream()
    } else {
        tool.passthrough_downstream()
    };

    match locate_in_path(downstream, Some(argv0)) {
        Some(path) if downstream == "clang-cl" => exec_with_argv(&path, &clang_cl_argv(args)),
        Some(path) => exec_with_argv(&path, args),
        None => {
            if downstream == "clang-cl" {
                eprintln!(
                    "clang shim: detected --target=*-pc-windows-msvc \
                     in argv but `clang-cl` is not on PATH"
                );
            } else {
                eprintln!(
                    "clang shim: passthrough mode but `{downstream}` \
                     is not on PATH after stripping the shim's own directory"
                );
            }
            crate::exit_guard::mark_spoke();
            127
        }
    }
}

fn clang_cl_argv(args: &[OsString]) -> Cow<'_, [OsString]> {
    let [.., compile, input] = args else {
        return Cow::Borrowed(args);
    };
    // cc-rs emits a trailing `-c <source>` for ring's literal clang call.
    // clang-cl can interpret an absolute Unix path such as /opt/... as a
    // slash option. End option processing before that single input.
    if (compile != "-c" && compile != "/c")
        || !input.as_encoded_bytes().starts_with(b"/")
        || args.iter().any(|arg| arg == "--")
    {
        return Cow::Borrowed(args);
    }
    let mut adjusted = args[..args.len() - 1].to_vec();
    adjusted.push("--".into());
    adjusted.push(input.clone());
    Cow::Owned(adjusted)
}

fn argv_has_msvc_target(args: &[OsString]) -> bool {
    let mut iter = args.iter().peekable();
    while let Some(arg) = iter.next() {
        let arg = arg.to_string_lossy();
        if let Some(triple) = arg.strip_prefix("--target=") {
            if triple.ends_with("-pc-windows-msvc") {
                return true;
            }
        }
        if arg == "--target" {
            if let Some(next) = iter.peek() {
                if next.to_string_lossy().ends_with("-pc-windows-msvc") {
                    return true;
                }
            }
        }
    }
    false
}

fn locate_in_path(binary: &str, strip_argv0: Option<&str>) -> Option<PathBuf> {
    let original_path = crate::core::EnvKey::Path.get_os().unwrap_or_default();
    let strip_dir = strip_argv0
        .and_then(current_shim_dir)
        .map(|dir| canonicalize_or_self(&dir));

    for dir in env::split_paths(&original_path) {
        if let Some(strip) = strip_dir.as_ref() {
            if canonicalize_or_self(&dir) == *strip {
                continue;
            }
        }
        let candidate = dir.join(exe_filename(binary));
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn exe_filename(binary: &str) -> String {
    crate::platform::executable::name::native(binary)
}

/// Run `binary` as the current process: Unix execs (replacing this image),
/// Windows spawns and waits. Only the failure path returns here on Unix.
fn exec_with_argv(binary: &Path, args: &[OsString]) -> i32 {
    let mut command = std::process::Command::new(binary);
    command.args(args);
    match crate::platform::process::spawn::exec_or_status(&mut command) {
        Ok(status) => status.code().map(normalize_exit_code).unwrap_or(1),
        Err(err) => {
            eprintln!("clang shim: exec({binary:?}) failed: {err}");
            crate::exit_guard::mark_spoke();
            126
        }
    }
}

fn normalize_exit_code(code: i32) -> i32 {
    if (0..=255).contains(&code) {
        code
    } else {
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RAII snapshot/restore of `PATH`, held for the duration of a test that
    /// calls into code which mutates it (#1663).
    ///
    /// Restoring in a `Drop` rather than inline is the whole point: the
    /// previous hand-rolled restore in
    /// `cargo_rustc_multicall_preserves_every_argument` ran only if
    /// `maybe_dispatch` returned normally, so a panic there permanently
    /// rewrote `PATH` for every subsequent test in the binary. Holding
    /// `TEST_PROCESS_ENV_LOCK` additionally stops a parallel test in this
    /// binary from observing the mutated value.
    struct PathEnvGuard {
        _lock: std::sync::MutexGuard<'static, ()>,
        original: Option<std::ffi::OsString>,
    }

    impl PathEnvGuard {
        fn capture() -> Self {
            // A poisoned lock means some other test panicked while holding it;
            // the env is still ours to restore, so recover rather than cascade.
            let lock = crate::TEST_PROCESS_ENV_LOCK
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            Self {
                _lock: lock,
                original: crate::core::EnvKey::Path.get_os(),
            }
        }
    }

    impl Drop for PathEnvGuard {
        fn drop(&mut self) {
            match self.original.take() {
                Some(path) => crate::core::EnvKey::Path.set_var(path),
                None => crate::core::EnvKey::Path.remove_var(),
            }
        }
    }

    fn os_args(parts: &[&str]) -> Vec<OsString> {
        parts.iter().map(OsString::from).collect()
    }

    /// RAII guard for [`SHIM_ARGV0_ENV`], sharing the process-wide env lock so
    /// a parallel test in this binary cannot observe the mutation.
    struct ShimEnvGuard {
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl ShimEnvGuard {
        fn set(value: &str) -> Self {
            let lock = crate::TEST_PROCESS_ENV_LOCK
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            crate::core::EnvKey::SoldrArgv0Shim.set_var(value);
            Self { _lock: lock }
        }
    }

    impl Drop for ShimEnvGuard {
        fn drop(&mut self) {
            crate::core::EnvKey::SoldrArgv0Shim.remove_var();
        }
    }

    fn args(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| s.to_string()).collect()
    }

    // soldr#1934. This is the regression the 0.8.26 trampoline caused, and it
    // is asserted on the argv the wrapper *receives* -- not on "the shim ran",
    // which was true throughout the outage.
    #[test]
    fn a_trampoline_rustc_wrapper_invocation_matches_the_hardlink_shape() {
        // What cargo hands a hardlinked shim: the tool identity is argv[0] and
        // argv[1] is the real compiler.
        let hardlink = args(&[
            "/wheel/shims/rustc",
            "/toolchains/1.94.1/bin/rustc",
            "-",
            "--crate-name",
            "___",
        ]);
        // What the trampoline forwards: identical, minus argv[0], which the
        // script could not set and passed in the environment instead.
        let trampoline = args(&[
            "/wheel/lib/soldr",
            "/toolchains/1.94.1/bin/rustc",
            "-",
            "--crate-name",
            "___",
        ]);

        let _guard = ShimEnvGuard::set("/wheel/shims/rustc");
        let restored = apply_shim_argv0_override(trampoline);

        assert_eq!(
            restored, hardlink,
            "the trampoline shape must be byte-identical to the hardlink shape"
        );
        // The consequence that actually broke builds: without the override the
        // deferral gate never fires, `wrapper.rs` reads a tool name out of
        // argv[1] instead of the compiler path, and the real rustc path stays
        // in the compile args as a second source file.
        assert!(toolchain_shim_should_defer_to_rustc_wrapper(&restored));
        assert_eq!(restored[1], "/toolchains/1.94.1/bin/rustc");

        // And the variable does not survive into any child process.
        assert!(crate::core::EnvKey::SoldrArgv0Shim.get_os().is_none());
    }

    #[test]
    fn shim_argv0_override_is_inert_without_the_env_var() {
        let _lock = crate::TEST_PROCESS_ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::core::EnvKey::SoldrArgv0Shim.remove_var();
        // A hardlinked shim -- the overwhelmingly common case -- must be
        // untouched, including argv[0].
        let hardlink = args(&["/wheel/shims/cargo", "build", "--release"]);
        assert_eq!(apply_shim_argv0_override(hardlink.clone()), hardlink);
    }

    #[test]
    fn an_empty_shim_override_is_ignored_rather_than_trusted() {
        // A truncated or hand-edited trampoline must not be able to blank
        // argv[0] and send dispatch somewhere unintended.
        let original = args(&["/wheel/lib/soldr", "--version"]);
        let _guard = ShimEnvGuard::set("");
        assert_eq!(apply_shim_argv0_override(original.clone()), original);
    }

    #[test]
    fn the_scrubbed_path_entry_is_the_shim_dir_not_the_soldr_dir() {
        // A trampoline's `current_exe()` is the real soldr binary, which lives
        // somewhere else entirely; argv[0] is the only source that names the
        // directory actually on PATH (soldr#1934).
        let guard = PathEnvGuard::capture();
        let shim_dir = if crate::platform::host::facts::os()
            == crate::platform::host::facts::HostOs::Windows
        {
            "C:\\wheel\\shims"
        } else {
            "/wheel/shims"
        };
        let other = if crate::platform::host::facts::os()
            == crate::platform::host::facts::HostOs::Windows
        {
            "C:\\usr\\bin"
        } else {
            "/usr/bin"
        };
        let separator = if crate::platform::host::facts::os()
            == crate::platform::host::facts::HostOs::Windows
        {
            ';'
        } else {
            ':'
        };
        crate::core::EnvKey::Path.set_var(format!("{shim_dir}{separator}{other}"));

        strip_self_from_path(&format!("{shim_dir}{}rustc", std::path::MAIN_SEPARATOR));

        let path = crate::core::EnvKey::Path.var().unwrap();
        assert!(
            !path.split(separator).any(|entry| entry == shim_dir),
            "{path}"
        );
        assert!(path.split(separator).any(|entry| entry == other), "{path}");
        drop(guard);
    }

    #[test]
    fn classify_argv0_recognizes_toolchain_shims() {
        assert_eq!(
            classify_argv0("/tmp/shims/cargo"),
            Some(ShimIdentity::Toolchain("cargo"))
        );
        assert_eq!(
            classify_argv0("clippy-driver.exe"),
            Some(ShimIdentity::Toolchain("clippy-driver"))
        );
        assert_eq!(classify_argv0("soldr"), None);
    }

    #[test]
    fn classify_argv0_recognizes_clang_and_zccache_shims() {
        assert_eq!(
            classify_argv0("/tmp/clang-shim/clang"),
            Some(ShimIdentity::Clang(ClangTool::Clang))
        );
        assert_eq!(
            classify_argv0("clang++"),
            Some(ShimIdentity::Clang(ClangTool::ClangPP))
        );
        assert_eq!(
            classify_argv0("zccache-soldr"),
            Some(ShimIdentity::ZccacheSoldr)
        );
    }

    #[test]
    fn classify_argv0_recognizes_runtime_aliases() {
        assert_eq!(
            classify_argv0("/opt/soldr/soldr-daemon"),
            Some(ShimIdentity::SoldrDaemon)
        );
        assert_eq!(
            classify_argv0("soldr-daemon.exe"),
            Some(ShimIdentity::SoldrDaemon)
        );
        assert_eq!(
            classify_argv0("/opt/soldr/shims/soldr-dylint"),
            Some(ShimIdentity::SoldrDylint)
        );
        assert_eq!(
            classify_argv0("soldr-dylint.exe"),
            Some(ShimIdentity::SoldrDylint)
        );
        assert_eq!(classify_argv0("zccache"), None);
        assert_eq!(classify_argv0("zccache.exe"), None);
    }

    #[test]
    fn filter_path_drops_self_dir() {
        let shim = PathBuf::from("/opt/.soldr/v0.8/shims");
        let path = "/usr/bin:/opt/.soldr/v0.8/shims:/usr/local/bin";
        assert_eq!(filter_path(path, &shim, ':'), "/usr/bin:/usr/local/bin");
    }

    #[test]
    fn filter_path_removes_aliases_of_a_symlinked_shim_directory() {
        use crate::platform::host::facts::{os, HostOs};

        let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let real = root.path().join("real-shims");
        let alias = root.path().join("alias");
        let alternate = root.path().join("alternate");
        std::fs::create_dir_all(&real).unwrap();
        for link in [&alias, &alternate] {
            if let Err(error) =
                crate::platform::fs::links::create(&real.to_string_lossy(), link, true)
            {
                if os() == HostOs::Windows {
                    return;
                }
                panic!("failed to create fixture symlink: {error}");
            }
        }

        let shim_dir = current_shim_dir(alias.join("rustup").to_str().unwrap()).unwrap();
        let canonical = real.canonicalize().unwrap();
        let separator = if os() == HostOs::Windows { ';' } else { ':' };
        let path = format!(
            "{}{separator}keep-one{separator}{}/{separator}{}{separator}keep-two",
            alias.display(),
            alternate.display(),
            canonical.display(),
        );
        assert_eq!(
            filter_path(&path, &shim_dir, separator),
            format!("keep-one{separator}keep-two"),
        );
    }

    #[test]
    fn argv_has_msvc_target_detects_single_and_split_forms() {
        assert!(argv_has_msvc_target(&os_args(&[
            "-O2",
            "--target=aarch64-pc-windows-msvc",
        ])));
        assert!(argv_has_msvc_target(&os_args(&[
            "--target",
            "x86_64-pc-windows-msvc",
        ])));
        assert!(!argv_has_msvc_target(&os_args(&[
            "--target=aarch64-unknown-linux-gnu",
        ])));
    }

    #[test]
    fn clang_cl_separates_absolute_compile_input_from_options() {
        let input = "/opt/forge/registry/ring/pregenerated/chacha-armv8-win64.S";
        for compile in ["-c", "/c"] {
            let args = os_args(&["-o", "/opt/out/ring.o", compile, input]);
            assert_eq!(
                clang_cl_argv(&args).as_ref(),
                os_args(&["-o", "/opt/out/ring.o", compile, "--", input])
            );
        }
    }

    #[test]
    fn clang_cl_keeps_delimited_and_relative_inputs() {
        for args in [
            os_args(&["-c", "--", "/opt/forge/input.S"]),
            os_args(&["-c", "input.S"]),
            os_args(&["input.c", "-o", "/opt/out.o"]),
        ] {
            assert!(matches!(clang_cl_argv(&args), Cow::Borrowed(_)));
        }
    }

    #[test]
    fn normalize_exit_code_collapses_out_of_range_values() {
        assert_eq!(normalize_exit_code(0), 0);
        assert_eq!(normalize_exit_code(255), 255);
        assert_eq!(normalize_exit_code(256), 1);
        assert_eq!(normalize_exit_code(-1), 1);
    }

    #[test]
    fn only_compiler_shims_defer_rustc_wrapper_contract() {
        for argv in [
            ["rustc", "/opt/rust/bin/rustc", "-vV"],
            ["clippy-driver.exe", "/opt/rust/bin/rustc", "-vV"],
        ] {
            assert!(
                toolchain_shim_should_defer_to_rustc_wrapper(&argv.map(str::to_string)),
                "compiler shim should preserve the wrapper contract: {argv:?}"
            );
        }

        for argv in [
            ["cargo", "rustc", "--profile"],
            ["cargo.exe", "clippy-driver.exe", "-vV"],
            ["rustfmt", "/opt/rust/bin/rustc", "-vV"],
            ["rustdoc", "/opt/rust/bin/rustc", "-vV"],
            ["clang", "/opt/rust/bin/rustc", "-vV"],
            ["zccache-soldr", "/opt/rust/bin/rustc", "-vV"],
        ] {
            assert!(
                !toolchain_shim_should_defer_to_rustc_wrapper(&argv.map(str::to_string)),
                "non-compiler shim must use normal multicall dispatch: {argv:?}"
            );
        }
    }

    #[test]
    fn compiler_shims_defer_nested_dylint_driver_probes_to_rustc_wrapper() {
        // soldr#4965: Cargo invokes `<rustc-shim> <dylint-driver> <real-rustc> ...`
        // for nested Dylint driver probes (including `--print=file-names`). The
        // compiler shim must defer to `wrapper::run_rustc_wrapper` rather than
        // dispatching `rustc` with `dylint-driver` and `rustc` as two inputs.
        let probe = args(&[
            "/shims/rustc",
            "/drivers/dylint-driver",
            "/toolchain/rustc",
            "-",
            "--crate-name",
            "___",
            "--print=file-names",
        ]);
        assert!(
            toolchain_shim_should_defer_to_rustc_wrapper(&probe),
            "rustc shim must defer nested dylint-driver probe to rustc wrapper"
        );
        assert!(toolchain_shim_should_defer_to_rustc_wrapper(&args(&[
            "rustc.exe",
            "dylint-driver.exe",
            "rustc.exe",
            "-vV",
        ])));
        assert!(toolchain_shim_should_defer_to_rustc_wrapper(&args(&[
            "/shims/clippy-driver",
            "/drivers/dylint-driver",
            "/toolchain/rustc",
            "-vV",
        ])));
        // Non-compiler shims stay on normal multicall dispatch.
        assert!(!toolchain_shim_should_defer_to_rustc_wrapper(&args(&[
            "/shims/cargo",
            "/drivers/dylint-driver",
            "/toolchain/rustc",
            "-vV",
        ])));
    }

    #[test]
    fn cargo_rustc_multicall_preserves_every_argument() {
        let raw_args = [
            "/tmp/soldr-shims/cargo",
            "rustc",
            "--profile",
            "release",
            "--message-format",
            "json-render-diagnostics",
        ]
        .map(str::to_string);
        // RAII, not a manual restore (#1663). `maybe_dispatch` mutates PATH,
        // and the previous hand-rolled snapshot/restore only ran on the success
        // path — a panic inside `maybe_dispatch` left this process's PATH
        // rewritten for every later test in the binary. The guard also holds
        // `TEST_PROCESS_ENV_LOCK`, so a concurrently-running test cannot
        // observe the mutated PATH mid-flight.
        let _path_guard = PathEnvGuard::capture();

        let dispatch = maybe_dispatch(&raw_args);

        assert_eq!(
            dispatch,
            Some(MulticallDispatch::SoldrArgs(
                [
                    "cargo",
                    "rustc",
                    "--profile",
                    "release",
                    "--message-format",
                    "json-render-diagnostics",
                ]
                .map(str::to_string)
                .into()
            ))
        );
    }

    #[test]
    fn locate_in_path_strips_trampoline_shim_dir_not_current_exe() {
        let _guard = PathEnvGuard::capture();
        let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let shim_dir = temp.path().join("bin/clang-shim");
        let llvm_dir = temp.path().join("bin/llvm/bin");
        std::fs::create_dir_all(&shim_dir).expect("shim dir");
        std::fs::create_dir_all(&llvm_dir).expect("llvm dir");
        let clang_name = exe_filename("clang");
        let shim_clang = shim_dir.join(&clang_name);
        let real_clang = llvm_dir.join(&clang_name);
        std::fs::write(&shim_clang, b"trampoline").expect("shim");
        std::fs::write(&real_clang, b"real-clang").expect("real");

        let joined = std::env::join_paths([&shim_dir, &llvm_dir]).expect("PATH");
        crate::core::EnvKey::Path.set_var(&joined);
        let resolved = locate_in_path("clang", Some(&shim_clang.to_string_lossy()));
        assert_eq!(resolved, Some(real_clang));
    }

    /// soldr#5287: a shim symlink started by bare name has no directory in
    /// argv[0], and `current_exe()` is the real soldr. The shim directory must
    /// still be the one found on `PATH`, or soldr scrubs its own directory and
    /// a clang shim finds itself again.
    #[test]
    fn a_symlinked_shim_started_by_bare_name_finds_its_own_directory() {
        if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
            return;
        }
        let _guard = PathEnvGuard::capture();
        let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let [shims, real] = ["shims", "real"].map(|name| {
            let dir = tmp.path().join(name);
            std::fs::create_dir_all(&dir).unwrap();
            dir
        });
        let exe = env::current_exe().unwrap();
        for tool in ["rustc", "clang"] {
            crate::platform::fs::links::create(exe.to_str().unwrap(), &shims.join(tool), false)
                .unwrap();
        }
        std::fs::write(real.join("clang"), b"").unwrap();
        // soldr's own directory is on PATH too and must stay there.
        let own = exe.parent().unwrap().to_path_buf();
        crate::core::EnvKey::Path.set_var(env::join_paths([&shims, &real, &own]).unwrap());

        assert_eq!(current_shim_dir("rustc"), Some(shims.clone()));
        assert_eq!(
            locate_in_path("clang", Some("clang")),
            Some(real.join("clang")),
            "a clang shim must never resolve to itself"
        );
        strip_self_from_path("rustc");
        let path = crate::core::EnvKey::Path.get_os().unwrap();
        assert_eq!(env::split_paths(&path).collect::<Vec<_>>(), [real, own]);
    }
}

#[cfg(test)]
mod host_agent_tests {
    use super::*;
    #[test]
    fn soldr_agent_alias_maps_to_run_and_preserves_arguments() {
        for argv0 in ["/opt/soldr/soldr-agent", "soldr-agent.exe"] {
            assert_eq!(
                maybe_dispatch(&[argv0.into(), "--config".into(), "host.toml".into()]),
                Some(MulticallDispatch::SoldrArgs(vec![
                    "agent".into(),
                    "run".into(),
                    "--config".into(),
                    "host.toml".into()
                ]))
            );
            assert!(is_shim_identity(argv0));
        }
    }
}

#[cfg(test)]
#[test]
fn dylint_probe_fast_path_matches_only_the_read_only_package_query() {
    assert!(is_dylint_package_metadata_probe(&[
        "metadata".into(),
        "--format-version".into(),
        "1".into(),
        "--no-deps".into(),
    ]));
    assert!(!is_dylint_package_metadata_probe(&[
        "metadata".into(),
        "--format-version".into(),
        "1".into(),
    ]));
}

#[cfg(test)]
#[test]
fn zccache_soldr_resolves_bare_compiler_on_path_and_preserves_explicit_paths() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let managed_bin = temp.path().join("managed-llvm-bin");
    std::fs::create_dir_all(&managed_bin).expect("mkdir");
    let clang_name = crate::platform::executable::name::native("fake-clang-5026");
    let fake_clang = managed_bin.join(&clang_name);
    std::fs::write(&fake_clang, b"#!/bin/sh\nexit 0\n").expect("write fake clang");
    let path_value = std::env::join_paths([&managed_bin]).expect("join PATH");

    assert_eq!(
        resolve_zccache_soldr_compiler("fake-clang-5026", Some(path_value.as_os_str())),
        fake_clang.to_string_lossy()
    );
    assert_eq!(
        resolve_zccache_soldr_compiler("missing-compiler-5026", Some(path_value.as_os_str())),
        "missing-compiler-5026"
    );
    assert_eq!(
        resolve_zccache_soldr_compiler("/explicit/bin/clang", Some(path_value.as_os_str())),
        "/explicit/bin/clang"
    );
    assert_eq!(
        resolve_zccache_soldr_compiler("./clang", Some(path_value.as_os_str())),
        "./clang"
    );
}
