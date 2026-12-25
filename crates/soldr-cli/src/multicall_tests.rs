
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
    let shim_dir =
        if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
            "C:\\wheel\\shims"
        } else {
            "/wheel/shims"
        };
    let other =
        if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
            "C:\\usr\\bin"
        } else {
            "/usr/bin"
        };
    let separator =
        if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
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
        if let Err(error) = crate::platform::fs::links::create(&real.to_string_lossy(), link, true)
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
