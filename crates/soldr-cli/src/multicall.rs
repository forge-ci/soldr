//! Busybox-style argv[0] dispatch for multicall shim identities.
//!
//! Shim installers hardlink, symlink, or copy the single `soldr` binary under
//! each shim name (`cargo`, `rustc`, `soldr-daemon`, `zccache-soldr`, etc.),
//! and this module selects the fast path before clap/tokio startup.

use std::borrow::Cow;
use std::env;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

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

#[cfg(test)]
pub(crate) fn maybe_dispatch(raw_args: &[String]) -> Option<MulticallDispatch> {
    let argv0 = raw_args.first().map(String::as_str).unwrap_or("");
    classify_argv0(argv0)?;
    match crate::soldr_main::ValidatedProcessEnv::capture() {
        Ok(validated) => maybe_dispatch_validated(raw_args, &validated),
        Err(error) => {
            eprintln!("soldr: {error}");
            crate::exit_guard::mark_spoke();
            Some(MulticallDispatch::Exit(1))
        }
    }
}

pub(crate) fn maybe_dispatch_validated(
    raw_args: &[String],
    validated_env: &crate::soldr_main::ValidatedProcessEnv,
) -> Option<MulticallDispatch> {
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
        ShimIdentity::SoldrDylint => Some(MulticallDispatch::Exit(run_soldr_dylint(
            raw_args,
            validated_env,
        ))),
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

fn run_soldr_dylint(
    raw_args: &[String],
    validated_env: &crate::soldr_main::ValidatedProcessEnv,
) -> i32 {
    match crate::wrapper::run_rustc_wrapper_validated(
        raw_args,
        crate::startup_profile::WrapperProfile::new(),
        validated_env,
    ) {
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
    let Some(existing) = crate::core::EnvKey::Path.get_os() else {
        return;
    };
    if let Some(new_path) = path_without_shim(argv0, &existing) {
        crate::core::EnvKey::Path.set_var(new_path);
    }
}

/// `search` without the shim's directory; `None` when there is none to drop.
fn path_without_shim(argv0: &str, search: &std::ffi::OsStr) -> Option<String> {
    let shim_dir = current_shim_dir(argv0, Some(search))?;
    let separator =
        if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
            ';'
        } else {
            ':'
        };
    let existing = search.to_string_lossy();
    Some(filter_path(&existing, &shim_dir, separator))
}

/// Which directory to drop from `PATH` — the one the *shim* lives in.
///
/// argv[0] leads (soldr#1934). Without a directory there, the shim was found on
/// `PATH`. A hard link or copy is its own `current_exe()`. A symlink is not
/// (soldr#5287): `current_exe()` is the real soldr, whose directory belongs on
/// `PATH`, so look for the entry that led to it. `None` scrubs nothing.
/// Keep the invoked spelling for matching entries in `PATH`.
fn current_shim_dir(argv0: &str, search: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    let invoked = Path::new(argv0);
    if let Some(dir) = invoked.parent().filter(|p| !p.as_os_str().is_empty()) {
        return Some(dir.to_path_buf());
    }
    let exe = env::current_exe().ok()?;
    let stem = argv0_stem(argv0)?;
    if exe.file_stem().is_some_and(|name| name == stem.as_str()) {
        return exe.parent().map(Path::to_path_buf);
    }
    let file = exe_filename(&stem);
    let found = env::split_paths(search?)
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

    let search = crate::core::EnvKey::Path.get_os();
    match locate_in_path(downstream, Some(argv0), search.as_deref()) {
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
            if crate::core::TargetTriple::from_triple(triple)
                .is_ok_and(crate::core::TargetTriple::is_windows_msvc)
            {
                return true;
            }
        }
        if arg == "--target" {
            if let Some(next) = iter.peek() {
                if crate::core::TargetTriple::from_triple(&next.to_string_lossy())
                    .is_ok_and(crate::core::TargetTriple::is_windows_msvc)
                {
                    return true;
                }
            }
        }
    }
    false
}

fn locate_in_path(
    binary: &str,
    strip_argv0: Option<&str>,
    search: Option<&std::ffi::OsStr>,
) -> Option<PathBuf> {
    let strip_dir = strip_argv0
        .and_then(|argv0| current_shim_dir(argv0, search))
        .map(|dir| canonicalize_or_self(&dir));

    for dir in env::split_paths(search?) {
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
    let mut command = match crate::core::tools::passthrough::PassthroughCommand::from_program(
        crate::core::tools::passthrough::PassthroughKind::MulticallDispatch,
        binary,
    ) {
        Ok(passthrough) => {
            passthrough.render_os_strings(crate::core::ChildEnvPolicy::Passthrough, args)
        }
        Err(err) => {
            eprintln!("clang shim: {err}");
            crate::exit_guard::mark_spoke();
            return 126;
        }
    };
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
#[path = "multicall_tests.rs"]
mod tests;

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

#[cfg(test)]
#[test]
fn adv_7_02_multicall_shims_and_rustc_wrapper_reject_banned_zccache_disable() {
    let _lock = crate::TEST_PROCESS_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _guard = crate::EnvVarGuard::set(crate::core::EnvKey::ZccacheDisable, "1");

    for argv in [
        vec![
            "zccache-soldr".to_string(),
            "clang".to_string(),
            "-c".to_string(),
        ],
        vec![
            "soldr-dylint".to_string(),
            "rustc".to_string(),
            "--version".to_string(),
        ],
        vec!["clang".to_string(), "--version".to_string()],
        vec![
            "cargo".to_string(),
            "metadata".to_string(),
            "--format-version".to_string(),
            "1".to_string(),
            "--no-deps".to_string(),
        ],
    ] {
        assert_eq!(
            maybe_dispatch(&argv),
            Some(MulticallDispatch::Exit(1)),
            "ADV-7-02: shim {argv:?} must hard-reject ZCCACHE_DISABLE=1"
        );
    }

    let wrapper_err = crate::wrapper::run_rustc_wrapper(
        &[
            "soldr".to_string(),
            "rustc".to_string(),
            "--version".to_string(),
        ],
        crate::startup_profile::WrapperProfile::new(),
    )
    .expect_err("ADV-7-02: RUSTC_WRAPPER callback must hard-reject ZCCACHE_DISABLE=1");
    assert!(
        matches!(
            wrapper_err,
            crate::core::SoldrError::InvalidConfiguration { .. }
        ),
        "expected InvalidConfiguration, got {wrapper_err:?}"
    );
}

#[cfg(test)]
#[test]
fn adv_7_03_empty_soldr_cache_enabled_does_not_disable_cache() {
    use std::ffi::OsStr;
    assert!(crate::soldr_main::cache_enabled_for_dispatch(false, None));
    assert!(crate::soldr_main::cache_enabled_for_dispatch(
        false,
        Some(OsStr::new(""))
    ));
    assert!(crate::soldr_main::cache_enabled_for_dispatch(
        false,
        Some(OsStr::new("   "))
    ));
    assert!(!crate::soldr_main::cache_enabled_for_dispatch(
        false,
        Some(OsStr::new("0"))
    ));
    assert!(!crate::soldr_main::cache_enabled_for_dispatch(
        true,
        Some(OsStr::new("1"))
    ));
}
