//! Regression tests for preserving `--remap-path-prefix` on rustc passthrough
//! compiles (`NonCacheable` crate types like `cdylib` and post-parse bypasses
//! such as incomplete native inputs) while leaving probe invocations untouched
//! (soldr#5402).

use std::path::Path;

use super::super::*;

fn argv(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_string()).collect()
}

fn auto_env(extra: &[(&str, &str)]) -> Vec<(String, String)> {
    let mut env = vec![(PATH_REMAP_ENV.to_string(), "auto".to_string())];
    env.extend(
        extra
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string())),
    );
    env
}

#[test]
fn passthrough_args_injects_remap_for_rustc_and_clippy_compiles() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root_path = tmp.path().join("workspace");
    let root = NormalizedPath::new(&root_path);
    let env = auto_env(&[]);
    let raw = argv(&[
        "--crate-name",
        "iroh",
        "--edition=2021",
        "--crate-type",
        "lib",
        "--crate-type",
        "cdylib",
        "src/lib.rs",
    ]);

    for compiler in [Path::new("rustc"), Path::new("/tc/bin/clippy-driver")] {
        let EffectiveCompileArgs {
            args: effective,
            rustc_injected_remap_len,
        } = effective_compile_args_with_meta(
            raw.clone(),
            compiler,
            &root_path,
            Some(&root),
            Some(&env),
        );
        assert_eq!(rustc_injected_remap_len, 2);

        let direct =
            rustc_passthrough_args(compiler, &raw, &effective, rustc_injected_remap_len, true);
        assert_eq!(direct[0], "--remap-path-prefix");
        assert_eq!(direct[1], format!("{}=.", root_path.display()));
        assert_eq!(&direct[2..], raw.as_slice());
    }
}

#[test]
fn passthrough_args_places_remap_after_inner_rustc_for_dylint_driver() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root_path = tmp.path().join("workspace");
    let root = NormalizedPath::new(&root_path);
    let env = auto_env(&[]);
    let compiler = Path::new("/tc/bin/dylint-driver");
    let raw = argv(&[
        "/tc/bin/rustc",
        "--crate-name",
        "lint_crate",
        "--crate-type",
        "cdylib",
        "src/lib.rs",
    ]);

    let EffectiveCompileArgs {
        args: effective,
        rustc_injected_remap_len,
    } = effective_compile_args_with_meta(
        raw.clone(),
        compiler,
        &root_path,
        Some(&root),
        Some(&env),
    );
    assert_eq!(rustc_injected_remap_len, 2);

    let direct = rustc_passthrough_args(compiler, &raw, &effective, rustc_injected_remap_len, true);
    assert_eq!(direct[0], "/tc/bin/rustc");
    assert_eq!(direct[1], "--remap-path-prefix");
    assert_eq!(direct[2], format!("{}=.", root_path.display()));
    assert_eq!(&direct[3..], &raw[1..]);

    // A dylint-driver probe without an inner rustc must stay untouched.
    let probe = argv(&["--version"]);
    let EffectiveCompileArgs {
        args: probe_effective,
        rustc_injected_remap_len: probe_len,
    } = effective_compile_args_with_meta(
        probe.clone(),
        compiler,
        &root_path,
        Some(&root),
        Some(&env),
    );
    let direct_probe = rustc_passthrough_args(compiler, &probe, &probe_effective, probe_len, true);
    assert_eq!(direct_probe.as_ref(), probe.as_slice());
}

#[test]
fn passthrough_args_preserves_external_out_dir_remap_and_respects_user_remap() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root_path = tmp.path().join("workspace");
    let out_dir = tmp
        .path()
        .join("ext-target/debug/build/x11-dl-0123456789abcdef/out");
    let root = NormalizedPath::new(&root_path);
    let out_dir_str = out_dir.to_string_lossy().into_owned();
    let env = auto_env(&[("OUT_DIR", out_dir_str.as_str())]);
    let compiler = Path::new("rustc");
    let raw = argv(&[
        "--crate-name",
        "x11_dl",
        "--crate-type",
        "lib",
        "-l",
        "dl",
        "src/lib.rs",
    ]);

    let EffectiveCompileArgs {
        args: effective,
        rustc_injected_remap_len,
    } = effective_compile_args_with_meta(
        raw.clone(),
        compiler,
        &root_path,
        Some(&root),
        Some(&env),
    );
    assert_eq!(rustc_injected_remap_len, 4);
    let direct =
        rustc_passthrough_args(compiler, &raw, &effective, rustc_injected_remap_len, false);
    assert_eq!(direct[0], "--remap-path-prefix");
    assert_eq!(direct[1], format!("{}=.", root_path.display()));
    assert_eq!(direct[2], "--remap-path-prefix");
    assert_eq!(
        direct[3],
        format!(
            "{}=/zccache-out-dir/build/x11-dl-0123456789abcdef/out",
            out_dir.display()
        )
    );
    assert_eq!(&direct[4..], raw.as_slice());

    // When the caller already remapped the root, do not inject a duplicate.
    let user_remapped = argv(&[
        "--remap-path-prefix",
        &format!("{}=/custom", root_path.display()),
        "--crate-type",
        "cdylib",
        "src/lib.rs",
    ]);
    let EffectiveCompileArgs {
        args: user_effective,
        rustc_injected_remap_len: user_len,
    } = effective_compile_args_with_meta(
        user_remapped.clone(),
        compiler,
        &root_path,
        Some(&root),
        Some(&auto_env(&[])),
    );
    assert_eq!(user_len, 0);
    let direct_user =
        rustc_passthrough_args(compiler, &user_remapped, &user_effective, user_len, true);
    assert_eq!(direct_user.as_ref(), user_remapped.as_slice());
}

#[test]
fn passthrough_args_never_touches_probes_or_non_rustc_compilers() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root_path = tmp.path().join("workspace");
    let root = NormalizedPath::new(&root_path);
    let env = auto_env(&[]);

    let probes: &[&[&str]] = &[
        &["--version"],
        &["-V"],
        &["-vV"],
        &["-Vv"],
        &["--help"],
        &["-h"],
        &["-C", "help"],
        &["-Chelp"],
        &["-W", "help"],
        &["-Z", "help"],
        &["--print", "cfg"],
        &["--print=cfg"],
        &["--print=crate-name", "src/lib.rs"],
        &["--explain", "E0382"],
        &["--explain=E0382"],
        &["-", "--crate-name", "___", "--crate-type", "lib"],
        &["src/a.rs", "src/b.rs"],
        &[],
    ];

    for compiler in [Path::new("rustc"), Path::new("clippy-driver")] {
        for probe in probes {
            let raw = argv(probe);
            let EffectiveCompileArgs {
                args: effective,
                rustc_injected_remap_len,
            } = effective_compile_args_with_meta(
                raw.clone(),
                compiler,
                &root_path,
                Some(&root),
                Some(&env),
            );
            let direct =
                rustc_passthrough_args(compiler, &raw, &effective, rustc_injected_remap_len, true);
            assert_eq!(
                direct.as_ref(),
                raw.as_slice(),
                "compiler {} probe {:?} must stay untouched",
                compiler.display(),
                probe
            );
        }
    }

    // Non-rustc compilers must never get rustc passthrough remapping.
    for (compiler, raw) in [
        (Path::new("/usr/bin/clang++"), argv(&["-c", "src/main.cc"])),
        (Path::new("/usr/bin/gcc"), argv(&["--version"])),
        (Path::new("cl.exe"), argv(&["/c", "src\\main.cpp"])),
    ] {
        let EffectiveCompileArgs {
            args: effective,
            rustc_injected_remap_len,
        } = effective_compile_args_with_meta(
            raw.clone(),
            compiler,
            &root_path,
            Some(&root),
            Some(&env),
        );
        assert_eq!(rustc_injected_remap_len, 0);
        let direct =
            rustc_passthrough_args(compiler, &raw, &effective, rustc_injected_remap_len, true);
        assert_eq!(direct.as_ref(), raw.as_slice());
    }
}

#[cfg(unix)]
mod unix_daemon_passthrough {
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    use super::super::super::*;
    use super::super::CacheDirEnvGuard;

    fn write_fake_rustc(dir: &Path, answer_vv: bool) -> std::path::PathBuf {
        let compiler = dir.join("rustc");
        let script = if answer_vv {
            "#!/bin/sh\n\
if [ \"$#\" -eq 1 ] && [ \"$1\" = \"-vV\" ]; then\n\
  printf 'rustc 1.95.0 (fixture 2026-01-01)\\nbinary: rustc\\ncommit-hash: fixture\\ncommit-date: 2026-01-01\\nhost: x86_64-unknown-linux-gnu\\nrelease: 1.95.0\\nLLVM version: 20.1.0\\n'\n\
  exit 0\n\
fi\n\
printf '%s\\n' \"$@\"\n\
exit 0\n"
        } else {
            "#!/bin/sh\nprintf '%s\\n' \"$@\"\nexit 0\n"
        };
        std::fs::write(&compiler, script).expect("write fake rustc");
        std::fs::set_permissions(&compiler, std::fs::Permissions::from_mode(0o755))
            .expect("chmod fake rustc");
        compiler
    }

    fn auto_remap_env(worktree: &Path) -> Vec<(String, String)> {
        vec![
            (PATH_REMAP_ENV.to_string(), "auto".to_string()),
            (
                WORKTREE_ROOT_ENV.to_string(),
                worktree.to_string_lossy().into_owned(),
            ),
        ]
    }

    fn stdout_lines(bytes: &[u8]) -> Vec<String> {
        String::from_utf8_lossy(bytes)
            .lines()
            .map(ToOwned::to_owned)
            .collect()
    }

    fn assert_has_remap_pair(argv: &[String], worktree: &Path) {
        let expected_value = format!("{}=.", worktree.display());
        let found = argv
            .windows(2)
            .any(|pair| pair[0] == "--remap-path-prefix" && pair[1] == expected_value);
        assert!(
            found,
            "expected `--remap-path-prefix {expected_value}` in passthrough argv: {argv:?}"
        );
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn non_cacheable_cdylib_compile_preserves_remap_path_prefix() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let worktree = tmp.path().join("wt-a");
        std::fs::create_dir_all(worktree.join(".git")).expect("create .git");
        std::fs::create_dir_all(worktree.join("src")).expect("create src");
        std::fs::write(worktree.join("src/lib.rs"), "pub fn api() {}\n").expect("write lib.rs");

        let bin_dir = tmp.path().join("bin");
        std::fs::create_dir_all(&bin_dir).expect("create bin");
        let compiler = write_fake_rustc(&bin_dir, true);

        let _env_lock = CacheDirEnvGuard::lock();
        let server = super::super::bind_isolated_server(tmp.path());

        let raw_args: Vec<String> = [
            "--crate-name",
            "iroh",
            "--edition",
            "2021",
            "--crate-type",
            "lib",
            "--crate-type",
            "cdylib",
            "src/lib.rs",
        ]
        .into_iter()
        .map(String::from)
        .collect();

        let response = handle_compile_ephemeral(
            &server.state,
            std::process::id(),
            &worktree,
            &compiler,
            &raw_args,
            &worktree,
            Some(auto_remap_env(&worktree)),
            Vec::new(),
        )
        .await;

        let Response::CompileResult {
            exit_code,
            cached,
            stdout,
            stderr,
            ..
        } = response
        else {
            panic!("expected CompileResult, got {response:?}");
        };
        assert_eq!(
            exit_code,
            0,
            "fake rustc failed: {}",
            String::from_utf8_lossy(&stderr)
        );
        assert!(!cached, "cdylib compile must stay uncached");
        let received = stdout_lines(&stdout);
        assert_has_remap_pair(&received, &worktree);
        assert!(
            received.ends_with(&raw_args),
            "raw args must follow auto-remap prefix: {received:?}"
        );
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn native_inputs_error_compile_preserves_remap_path_prefix() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let worktree = tmp.path().join("wt-b");
        std::fs::create_dir_all(worktree.join(".git")).expect("create .git");
        std::fs::create_dir_all(worktree.join("src")).expect("create src");
        std::fs::write(worktree.join("src/lib.rs"), "pub fn dl() {}\n").expect("write lib.rs");

        let bin_dir = tmp.path().join("bin");
        std::fs::create_dir_all(&bin_dir).expect("create bin");
        let compiler = write_fake_rustc(&bin_dir, true);
        let log_file = tmp.path().join("session.log");

        let _env_lock = CacheDirEnvGuard::lock();
        let server = super::super::bind_isolated_server(tmp.path());
        let session_id = match handle_session_start(
            &server.state,
            SessionStartArgs {
                client_pid: std::process::id(),
                working_dir: &worktree,
                log_file: Some(log_file.clone().into()),
                track_stats: false,
                journal_path: None,
                profile: false,
                private_daemon: None,
            },
        )
        .await
        {
            Response::SessionStarted { session_id, .. } => session_id,
            other => panic!("expected SessionStarted, got {other:?}"),
        };

        let raw_args: Vec<String> = [
            "--crate-name",
            "x11_dl",
            "--edition",
            "2021",
            "--crate-type",
            "lib",
            "-l",
            "static=missing",
            "src/lib.rs",
        ]
        .into_iter()
        .map(String::from)
        .collect();

        let response = handle_compile(
            &server.state,
            &session_id,
            &raw_args,
            &worktree,
            &compiler,
            Some(auto_remap_env(&worktree)),
            Vec::new(),
        )
        .await;

        let Response::CompileResult {
            exit_code,
            cached,
            stdout,
            stderr,
            ..
        } = response
        else {
            panic!("expected CompileResult, got {response:?}");
        };
        assert_eq!(
            exit_code,
            0,
            "fake rustc failed: {}",
            String::from_utf8_lossy(&stderr)
        );
        assert!(!cached, "bare -l dl compile must stay uncached");
        let session_log = std::fs::read_to_string(&log_file).expect("read session log");
        assert!(
            session_log.contains("native Rust library inputs are incomplete"),
            "expected native_inputs_error bypass in session log, got:\n{session_log}"
        );
        let received = stdout_lines(&stdout);
        assert_has_remap_pair(&received, &worktree);
        assert!(
            received.ends_with(&raw_args),
            "raw args must follow auto-remap prefix: {received:?}"
        );
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn rustc_probe_invocations_do_not_receive_remap_path_prefix() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let worktree = tmp.path().join("wt-c");
        std::fs::create_dir_all(worktree.join(".git")).expect("create .git");
        std::fs::create_dir_all(worktree.join("src")).expect("create src");
        std::fs::write(worktree.join("src/lib.rs"), "pub fn probe() {}\n").expect("write lib.rs");

        let bin_dir = tmp.path().join("bin");
        std::fs::create_dir_all(&bin_dir).expect("create bin");
        let compiler = write_fake_rustc(&bin_dir, false);

        let _env_lock = CacheDirEnvGuard::lock();
        let server = super::super::bind_isolated_server(tmp.path());

        let probes: &[&[&str]] = &[
            &["--version"],
            &["-vV"],
            &["--print", "cfg"],
            &["--print=cfg"],
            &[
                "-",
                "--crate-name",
                "___",
                "--print=file-names",
                "--crate-type",
                "bin",
            ],
            &["--print", "crate-name", "src/lib.rs"],
            &["--print=crate-name", "--crate-type", "cdylib", "src/lib.rs"],
            &["--explain", "E0382"],
            &["--help"],
            &["-C", "help"],
        ];

        for probe in probes {
            let raw_args: Vec<String> = probe.iter().map(|s| (*s).to_string()).collect();
            let response = handle_compile_ephemeral(
                &server.state,
                std::process::id(),
                &worktree,
                &compiler,
                &raw_args,
                &worktree,
                Some(auto_remap_env(&worktree)),
                Vec::new(),
            )
            .await;

            let Response::CompileResult {
                exit_code,
                cached,
                stdout,
                stderr,
                ..
            } = response
            else {
                panic!("expected CompileResult for {probe:?}, got {response:?}");
            };
            assert_eq!(
                exit_code,
                0,
                "probe {probe:?} failed: {}",
                String::from_utf8_lossy(&stderr)
            );
            assert!(!cached);
            let received = stdout_lines(&stdout);
            assert_eq!(
                received, raw_args,
                "probe {probe:?} must not receive --remap-path-prefix"
            );
        }
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn non_cacheable_cdylib_with_response_file_preserves_remap_and_rsp() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let worktree = tmp.path().join("wt-d");
        std::fs::create_dir_all(worktree.join(".git")).expect("create .git");
        std::fs::create_dir_all(worktree.join("src")).expect("create src");
        std::fs::write(worktree.join("src/lib.rs"), "pub fn api() {}\n").expect("write lib.rs");
        let rsp = worktree.join("iroh.rsp");
        std::fs::write(
            &rsp,
            "--crate-name\niroh\n--crate-type\nlib\n--crate-type\ncdylib\nsrc/lib.rs\n",
        )
        .expect("write rsp");

        let bin_dir = tmp.path().join("bin");
        std::fs::create_dir_all(&bin_dir).expect("create bin");
        let compiler = write_fake_rustc(&bin_dir, true);

        let _env_lock = CacheDirEnvGuard::lock();
        let server = super::super::bind_isolated_server(tmp.path());

        let raw_args = vec![format!("@{}", rsp.display())];
        let response = handle_compile_ephemeral(
            &server.state,
            std::process::id(),
            &worktree,
            &compiler,
            &raw_args,
            &worktree,
            Some(auto_remap_env(&worktree)),
            Vec::new(),
        )
        .await;

        let Response::CompileResult {
            exit_code,
            cached,
            stdout,
            ..
        } = response
        else {
            panic!("expected CompileResult, got {response:?}");
        };
        assert_eq!(exit_code, 0);
        assert!(!cached);
        let received = stdout_lines(&stdout);
        assert_eq!(
            received,
            vec![
                "--remap-path-prefix".to_string(),
                format!("{}=.", worktree.display()),
                raw_args[0].clone(),
            ]
        );
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn non_cacheable_cdylib_without_auto_remap_passes_raw_args() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let worktree = tmp.path().join("wt-e");
        std::fs::create_dir_all(worktree.join(".git")).expect("create .git");
        std::fs::create_dir_all(worktree.join("src")).expect("create src");
        std::fs::write(worktree.join("src/lib.rs"), "pub fn api() {}\n").expect("write lib.rs");

        let bin_dir = tmp.path().join("bin");
        std::fs::create_dir_all(&bin_dir).expect("create bin");
        let compiler = write_fake_rustc(&bin_dir, true);

        let _env_lock = CacheDirEnvGuard::lock();
        let server = super::super::bind_isolated_server(tmp.path());

        let raw_args: Vec<String> = [
            "--crate-name",
            "iroh",
            "--crate-type",
            "lib",
            "--crate-type",
            "cdylib",
            "src/lib.rs",
        ]
        .into_iter()
        .map(String::from)
        .collect();

        let response = handle_compile_ephemeral(
            &server.state,
            std::process::id(),
            &worktree,
            &compiler,
            &raw_args,
            &worktree,
            None,
            Vec::new(),
        )
        .await;

        let Response::CompileResult {
            exit_code,
            cached,
            stdout,
            ..
        } = response
        else {
            panic!("expected CompileResult, got {response:?}");
        };
        assert_eq!(exit_code, 0);
        assert!(!cached);
        assert_eq!(stdout_lines(&stdout), raw_args);
    }

    /// soldr#5763 (T2-9): `prepare_dylint_request` failure must still inject
    /// `--remap-path-prefix` right after the inner rustc when falling back to
    /// `run_compiler_direct`.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn dylint_prep_failure_preserves_remap_path_prefix() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let worktree = tmp.path().join("wt-dylint");
        std::fs::create_dir_all(worktree.join(".git")).expect("create .git");
        std::fs::create_dir_all(worktree.join("src")).expect("create src");
        std::fs::write(worktree.join("src/lib.rs"), "pub fn linted() {}\n").expect("write lib.rs");

        let bin_dir = tmp.path().join("bin");
        std::fs::create_dir_all(&bin_dir).expect("create bin");
        let inner_rustc = write_fake_rustc(&bin_dir, true);
        let dylint_driver = bin_dir.join("dylint-driver");
        std::fs::write(&dylint_driver, "#!/bin/sh\nprintf '%s\\n' \"$@\"\nexit 0\n")
            .expect("write fake dylint-driver");
        std::fs::set_permissions(&dylint_driver, std::fs::Permissions::from_mode(0o755))
            .expect("chmod dylint-driver");

        let _env_lock = CacheDirEnvGuard::lock();
        let server = super::super::bind_isolated_server(tmp.path());

        let mut env = auto_remap_env(&worktree);
        // Point DYLINT_LIBS at a missing library so `prepare_dylint_request` fails closed.
        let missing_lib = tmp.path().join("missing_lint.so");
        env.push((
            "DYLINT_LIBS".to_string(),
            format!("[\"{}\"]", missing_lib.display()),
        ));

        let raw_args = vec![
            inner_rustc.to_string_lossy().into_owned(),
            "--crate-name".to_string(),
            "linted".to_string(),
            "--crate-type".to_string(),
            "lib".to_string(),
            "src/lib.rs".to_string(),
        ];

        let response = handle_compile_ephemeral(
            &server.state,
            std::process::id(),
            &worktree,
            &dylint_driver,
            &raw_args,
            &worktree,
            Some(env),
            Vec::new(),
        )
        .await;

        let Response::CompileResult {
            exit_code,
            cached,
            stdout,
            stderr,
            ..
        } = response
        else {
            panic!("expected CompileResult, got {response:?}");
        };
        assert_eq!(exit_code, 0);
        assert!(!cached);
        assert!(
            String::from_utf8_lossy(&stderr).contains("Dylint cache disabled"),
            "expected dylint prep failure stderr, got: {}",
            String::from_utf8_lossy(&stderr)
        );
        let received = stdout_lines(&stdout);
        assert_eq!(received[0], raw_args[0], "inner rustc must remain argv[0]");
        assert_has_remap_pair(&received, &worktree);
    }

    /// soldr#5763 (T2-9): `HashSourceOutcome::Fallback` (when a warm context's
    /// source file disappears before hashing) must still pass `--remap-path-prefix`
    /// through `rustc_passthrough_args`.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn hash_source_fallback_preserves_remap_path_prefix() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let worktree = tmp.path().join("wt-fallback");
        std::fs::create_dir_all(worktree.join(".git")).expect("create .git");
        std::fs::create_dir_all(worktree.join("src")).expect("create src");
        let src = worktree.join("src/lib.rs");
        std::fs::write(&src, "pub fn ok() {}\n").expect("write lib.rs");
        let out_dir = worktree.join("out");
        std::fs::create_dir_all(&out_dir).expect("create out");

        let bin_dir = tmp.path().join("bin");
        std::fs::create_dir_all(&bin_dir).expect("create bin");
        let compiler = bin_dir.join("rustc");
        let script = "#!/bin/sh\n\
if [ \"$#\" -eq 1 ] && [ \"$1\" = \"-vV\" ]; then\n\
  printf 'rustc 1.95.0 (fixture 2026-01-01)\\nbinary: rustc\\ncommit-hash: fixture\\ncommit-date: 2026-01-01\\nhost: x86_64-unknown-linux-gnu\\nrelease: 1.95.0\\nLLVM version: 20.1.0\\n'\n\
  exit 0\n\
fi\n\
printf '%s\\n' \"$@\"\n\
out=''\n\
prev=''\n\
for arg in \"$@\"; do\n\
  if [ \"$prev\" = \"--out-dir\" ]; then out=\"$arg\"; fi\n\
  prev=\"$arg\"\n\
done\n\
if [ -n \"$out\" ]; then\n\
  mkdir -p \"$out\"\n\
  printf 'rmeta' > \"$out/libdemo.rmeta\"\n\
fi\n\
exit 0\n";
        std::fs::write(&compiler, script).expect("write fake rustc");
        std::fs::set_permissions(&compiler, std::fs::Permissions::from_mode(0o755))
            .expect("chmod fake rustc");

        let _env_lock = CacheDirEnvGuard::lock();
        let server = super::super::bind_isolated_server(tmp.path());

        let raw_args = vec![
            "--crate-name".to_string(),
            "demo".to_string(),
            "--crate-type".to_string(),
            "lib".to_string(),
            "--emit=metadata".to_string(),
            "--out-dir".to_string(),
            out_dir.to_string_lossy().into_owned(),
            "src/lib.rs".to_string(),
        ];

        // First compile populates a warm context in dep_graph.
        let first = handle_compile_ephemeral(
            &server.state,
            std::process::id(),
            &worktree,
            &compiler,
            &raw_args,
            &worktree,
            Some(auto_remap_env(&worktree)),
            Vec::new(),
        )
        .await;
        assert!(matches!(
            first,
            Response::CompileResult { exit_code: 0, .. }
        ));

        // Remove source so `hash_and_verify` fails on the warm context and
        // returns `HashSourceOutcome::Fallback`.
        std::fs::remove_file(&src).expect("remove source");
        server.state.request_cache.clear();
        server.state.fast_hit_cache.clear();

        let second = handle_compile_ephemeral(
            &server.state,
            std::process::id(),
            &worktree,
            &compiler,
            &raw_args,
            &worktree,
            Some(auto_remap_env(&worktree)),
            Vec::new(),
        )
        .await;
        let Response::CompileResult {
            exit_code,
            cached,
            stdout,
            ..
        } = second
        else {
            panic!("expected CompileResult, got {second:?}");
        };
        assert_eq!(exit_code, 0);
        assert!(!cached);
        let received = stdout_lines(&stdout);
        assert_has_remap_pair(&received, &worktree);
    }

    /// soldr#5763 (T1-3): `compile_journal` must capture the root-normalized
    /// `logical_context_key` (`registration.key`), so two sibling worktrees
    /// compiling the same crate record identical `context_key` values.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn compile_journal_records_logical_context_key_across_worktrees() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let bin_dir = tmp.path().join("bin");
        std::fs::create_dir_all(&bin_dir).expect("create bin");
        let compiler = bin_dir.join("rustc");
        let script = "#!/bin/sh\n\
if [ \"$#\" -eq 1 ] && [ \"$1\" = \"-vV\" ]; then\n\
  printf 'rustc 1.95.0 (fixture 2026-01-01)\\nbinary: rustc\\ncommit-hash: fixture\\ncommit-date: 2026-01-01\\nhost: x86_64-unknown-linux-gnu\\nrelease: 1.95.0\\nLLVM version: 20.1.0\\n'\n\
  exit 0\n\
fi\n\
out=''\n\
prev=''\n\
for arg in \"$@\"; do\n\
  if [ \"$prev\" = \"--out-dir\" ]; then out=\"$arg\"; fi\n\
  prev=\"$arg\"\n\
done\n\
if [ -n \"$out\" ]; then\n\
  mkdir -p \"$out\"\n\
  printf 'rmeta' > \"$out/libdemo.rmeta\"\n\
fi\n\
exit 0\n";
        std::fs::write(&compiler, script).expect("write fake rustc");
        std::fs::set_permissions(&compiler, std::fs::Permissions::from_mode(0o755))
            .expect("chmod fake rustc");

        let _env_lock = CacheDirEnvGuard::lock();
        let server = super::super::bind_isolated_server(tmp.path());

        let mut recorded_keys = Vec::new();
        for wt_name in ["wt-one", "wt-two"] {
            let worktree = tmp.path().join(wt_name);
            std::fs::create_dir_all(worktree.join(".git")).expect("create .git");
            std::fs::create_dir_all(worktree.join("src")).expect("create src");
            std::fs::write(
                worktree.join("src/lib.rs"),
                "pub fn shared() -> u32 { 1 }\n",
            )
            .expect("write lib.rs");
            let out_dir = worktree.join("out");
            std::fs::create_dir_all(&out_dir).expect("create out");

            let raw_args = vec![
                "--crate-name".to_string(),
                "demo".to_string(),
                "--crate-type".to_string(),
                "lib".to_string(),
                "--emit=metadata".to_string(),
                "--out-dir".to_string(),
                out_dir.to_string_lossy().into_owned(),
                "src/lib.rs".to_string(),
            ];
            server.state.request_cache.clear();
            let (resp, _reason, ctx_key, _mem) =
                crate::daemon::compile_journal::capture_miss_reason(Box::pin(
                    handle_compile_ephemeral(
                        &server.state,
                        std::process::id(),
                        &worktree,
                        &compiler,
                        &raw_args,
                        &worktree,
                        Some(auto_remap_env(&worktree)),
                        Vec::new(),
                    ),
                ))
                .await;
            assert!(matches!(resp, Response::CompileResult { exit_code: 0, .. }));
            recorded_keys.push(ctx_key.expect("context_key must be recorded"));
        }

        assert_eq!(
            recorded_keys[0], recorded_keys[1],
            "sibling worktrees must record the same logical_context_key in compile_journal"
        );
    }
}
