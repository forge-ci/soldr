//! Tests for `toolchain_resolve.rs` (split via `#[path]` for the 1,000-line ceiling).

use super::*;
use kernal_api::fs::TemporaryDirectory;
use std::fs;

static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

type EnvVarGuard = crate::test_util::ScopedEnv;

fn is_windows_test_host() -> bool {
    crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows
}

fn fake_script_path(dir: &Path, name: &str) -> PathBuf {
    if is_windows_test_host() {
        dir.join(format!("{name}.bat"))
    } else {
        dir.join(name)
    }
}

fn write_fake_script(path: &Path, script: &str) {
    fs::write(path, script).unwrap();
    if !is_windows_test_host() {
        // `PermissionsExt::set_mode` is unix-only, so go through the
        // shell instead of a cfg'd import.
        let status = std::process::Command::new("chmod")
            .args(["755"])
            .arg(path)
            .status()
            .unwrap();
        assert!(status.success(), "chmod 755 failed for {}", path.display());
    }
}

fn fake_rustc_script(triple: &str) -> String {
    if is_windows_test_host() {
        format!(
            "@echo off\r\n\
             if \"%~1\"==\"--print\" if \"%~2\"==\"host-tuple\" (\r\n\
             echo {triple}\r\n\
             exit /b 0\r\n\
             )\r\n\
             echo unexpected rustc args %* 1>&2\r\n\
             exit /b 1\r\n"
        )
    } else {
        format!(
            "#!/bin/sh\n\
             if [ \"$1\" = \"--print\" ] && [ \"$2\" = \"host-tuple\" ]; then\n\
                 printf '%s\\n' '{triple}'\n\
                 exit 0\n\
             fi\n\
             echo \"unexpected rustc args: $*\" >&2\n\
             exit 1\n"
        )
    }
}

fn fake_failing_rustup_script(log_path: &Path) -> String {
    if is_windows_test_host() {
        format!(
            "@echo off\r\n\
             echo rustup %*>>\"{}\"\r\n\
             echo rustup should not have been invoked 1>&2\r\n\
             exit /b 1\r\n",
            log_path.display()
        )
    } else {
        format!(
            "#!/bin/sh\n\
             echo \"rustup $*\" >> \"{}\"\n\
             echo \"rustup should not have been invoked\" >&2\n\
             exit 1\n",
            log_path.display()
        )
    }
}

fn assert_rustup_not_invoked(log_path: &Path) {
    let log = fs::read_to_string(log_path).unwrap_or_default();
    assert!(
        log.trim().is_empty(),
        "direct tool resolution should bypass rustup entirely: {log}"
    );
}

fn lock_env() -> std::sync::MutexGuard<'static, ()> {
    ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[test]
fn detects_target_override_from_cargo_config() {
    let dir = TemporaryDirectory::new().unwrap();
    let cargo_dir = dir.path().join(".cargo");
    std::fs::create_dir_all(&cargo_dir).unwrap();
    std::fs::write(
        cargo_dir.join("config.toml"),
        "[build]\ntarget = \"x86_64-unknown-linux-musl\"\n",
    )
    .unwrap();

    let target = TargetTriple::detect_in_dir(dir.path()).unwrap();
    assert_eq!(target.triple(), "x86_64-unknown-linux-musl");
}

fn write_cargo_config(dir: &Path, text: &str) {
    let cargo_dir = dir.join(".cargo");
    std::fs::create_dir_all(&cargo_dir).unwrap();
    std::fs::write(cargo_dir.join("config.toml"), text).unwrap();
}

#[test]
fn detects_single_element_array_target_from_cargo_config() {
    let dir = TemporaryDirectory::new().unwrap();
    write_cargo_config(
        dir.path(),
        "[build]\ntarget = [\"x86_64-unknown-linux-musl\"]\n",
    );

    assert_eq!(
        read_explicit_target_override(Some(dir.path())),
        Some("x86_64-unknown-linux-musl".to_string())
    );
    let target = TargetTriple::detect_in_dir(dir.path()).unwrap();
    assert_eq!(target.triple(), "x86_64-unknown-linux-musl");
}

#[test]
fn ambiguous_array_target_in_cargo_config_yields_no_override() {
    let dir = TemporaryDirectory::new().unwrap();
    write_cargo_config(dir.path(), "[build]\ntarget = []\n");

    assert_eq!(read_explicit_target_override(Some(dir.path())), None);
}

#[test]
fn malformed_cargo_config_falls_through_to_toolchain_target() {
    let dir = TemporaryDirectory::new().unwrap();
    write_cargo_config(dir.path(), "[build\ntarget=");
    std::fs::write(
        dir.path().join("rust-toolchain.toml"),
        "[toolchain]\ntargets = [\"x86_64-unknown-linux-musl\"]\n",
    )
    .unwrap();

    assert_eq!(
        read_explicit_target_override(Some(dir.path())),
        Some("x86_64-unknown-linux-musl".to_string())
    );
}

#[test]
fn detects_gnu_override_from_rust_toolchain_toml() {
    let dir = TemporaryDirectory::new().unwrap();
    std::fs::write(
        dir.path().join("rust-toolchain.toml"),
        "[toolchain]\ntargets = [\"x86_64-pc-windows-gnu\"]\n",
    )
    .unwrap();

    let target = TargetTriple::detect_in_dir(dir.path()).unwrap();
    assert_eq!(target.triple(), "x86_64-pc-windows-gnu");
}

#[test]
fn detects_msvc_override_from_rust_toolchain_toml() {
    let dir = TemporaryDirectory::new().unwrap();
    std::fs::write(
        dir.path().join("rust-toolchain.toml"),
        "[toolchain]\ntargets = [\"x86_64-pc-windows-msvc\"]\n",
    )
    .unwrap();

    let target = TargetTriple::detect_in_dir(dir.path()).unwrap();
    assert_eq!(target.triple(), "x86_64-pc-windows-msvc");
}

#[test]
fn detects_macos_override_from_rust_toolchain_toml() {
    let dir = TemporaryDirectory::new().unwrap();
    std::fs::write(
        dir.path().join("rust-toolchain.toml"),
        "[toolchain]\ntargets = [\"aarch64-apple-darwin\"]\n",
    )
    .unwrap();

    let target = TargetTriple::detect_in_dir(dir.path()).unwrap();
    assert_eq!(target.triple(), "aarch64-apple-darwin");
}

#[test]
fn detects_override_from_parent_directory() {
    let dir = TemporaryDirectory::new().unwrap();
    std::fs::write(
        dir.path().join("rust-toolchain.toml"),
        "[toolchain]\ntargets = [\"aarch64-apple-darwin\"]\n",
    )
    .unwrap();
    let nested = dir.path().join("nested").join("child");
    std::fs::create_dir_all(&nested).unwrap();

    let target = TargetTriple::detect_in_dir(&nested).unwrap();
    assert_eq!(target.triple(), "aarch64-apple-darwin");
}

#[test]
fn ignores_ambiguous_toolchain_target_list() {
    let dir = TemporaryDirectory::new().unwrap();
    std::fs::write(
        dir.path().join("rust-toolchain.toml"),
        "[toolchain]\ntargets = [\"x86_64-pc-windows-msvc\", \"aarch64-pc-windows-msvc\"]\n",
    )
    .unwrap();

    let _target = TargetTriple::detect_in_dir(dir.path()).unwrap();
    // Ambiguous list → fall back to the host arch on Windows.
    if is_windows_test_host() {
        let expected_arch = if std::env::consts::ARCH == "x86_64" {
            "x86_64"
        } else {
            "aarch64"
        };
        assert_eq!(_target.triple(), format!("{expected_arch}-pc-windows-msvc"));
    }
}

#[test]
fn implicit_toolchain_homes_detect_repo_local_directories_from_ancestors() {
    let dir = TemporaryDirectory::new().unwrap();
    std::fs::create_dir_all(dir.path().join(".cargo").join("bin")).unwrap();
    std::fs::create_dir_all(dir.path().join(".rustup")).unwrap();
    let nested = dir.path().join("workspace").join("crate");
    std::fs::create_dir_all(&nested).unwrap();

    let homes = ImplicitToolchainHomes::from_env(Some(nested.as_path()), None, None);
    assert_eq!(homes.cargo_home, Some(dir.path().join(".cargo")));
    assert_eq!(homes.rustup_home, Some(dir.path().join(".rustup")));
}

/// A project's `.cargo/` holding only `config.toml` is Cargo's
/// per-project *config* directory, never a `CARGO_HOME`. Treating it as
/// one made Cargo download a full crates.io registry cache into the
/// repository (`<repo>/.cargo/registry`, hundreds of MB).
#[test]
fn a_project_config_dir_is_not_a_cargo_home() {
    let dir = TemporaryDirectory::new().unwrap();
    let project = dir.path().join("project");
    let config_dir = project.join(".cargo");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("config.toml"),
        "[target.'cfg(unix)']\nrunner = \"ci/test_guard.sh\"\n",
    )
    .unwrap();

    let homes = ImplicitToolchainHomes::from_env(Some(project.as_path()), None, None);
    assert_eq!(homes.cargo_home, None);

    // A config dir an earlier soldr already polluted with a registry
    // cache is still not a home: it has no `bin/`.
    std::fs::create_dir_all(config_dir.join("registry").join("index")).unwrap();
    let homes = ImplicitToolchainHomes::from_env(Some(project.as_path()), None, None);
    assert_eq!(homes.cargo_home, None);

    // The walk goes past the config dir to a real repo-local home.
    let real_home = dir.path().join(".cargo");
    std::fs::create_dir_all(real_home.join("bin")).unwrap();
    let homes = ImplicitToolchainHomes::from_env(Some(project.as_path()), None, None);
    assert_eq!(homes.cargo_home, Some(real_home));
}

#[test]
fn implicit_toolchain_homes_only_fill_missing_env_vars() {
    let dir = TemporaryDirectory::new().unwrap();
    let repo_cargo_home = dir.path().join(".cargo");
    let repo_rustup_home = dir.path().join(".rustup");
    std::fs::create_dir_all(repo_cargo_home.join("bin")).unwrap();
    std::fs::create_dir_all(&repo_rustup_home).unwrap();

    let homes = ImplicitToolchainHomes::from_env(
        Some(dir.path()),
        Some(OsStr::new("C:/explicit-cargo-home")),
        None,
    );
    assert_eq!(homes.cargo_home, None);
    assert_eq!(homes.rustup_home, Some(repo_rustup_home));
}

#[test]
fn implicit_toolchain_homes_treat_empty_env_as_explicit() {
    let dir = TemporaryDirectory::new().unwrap();
    std::fs::create_dir_all(dir.path().join(".cargo").join("bin")).unwrap();
    std::fs::create_dir_all(dir.path().join(".rustup")).unwrap();

    let homes = ImplicitToolchainHomes::from_env(
        Some(dir.path()),
        Some(OsStr::new("")),
        Some(OsStr::new("")),
    );
    assert_eq!(homes, ImplicitToolchainHomes::default());
}

#[test]
fn explicit_rustup_toolchain_env_disables_direct_probe() {
    assert!(rustup_toolchain_env_is_explicit(Some(OsStr::new("stable"))));
    assert!(!rustup_toolchain_env_is_explicit(Some(OsStr::new(""))));
    assert!(!rustup_toolchain_env_is_explicit(None));
}

#[test]
fn resolve_runtime_rustc_prefers_path_before_rustup() {
    let _env_lock = lock_env();
    let dir = TemporaryDirectory::new().unwrap();
    let tool_dir = dir.path().join("tools");
    fs::create_dir_all(&tool_dir).unwrap();
    let log_path = dir.path().join("rustup.log");
    let rustc = fake_script_path(&tool_dir, "rustc");
    let rustup = fake_script_path(&tool_dir, "rustup");
    write_fake_script(&rustc, &fake_rustc_script("x86_64-unknown-linux-gnu"));
    write_fake_script(&rustup, &fake_failing_rustup_script(&log_path));

    let _path = EnvVarGuard::set(
        crate::core::EnvKey::Path,
        std::env::join_paths([&tool_dir]).unwrap(),
    );
    let _cargo_home = EnvVarGuard::remove(crate::core::EnvKey::CargoHome);
    let _rustup_home = EnvVarGuard::remove(crate::core::EnvKey::RustupHome);
    let _rustup_toolchain = EnvVarGuard::remove(crate::core::EnvKey::RustupToolchain);

    assert_eq!(resolve_runtime_rustc(None), Some(rustc));
    assert_rustup_not_invoked(&log_path);
}

#[test]
fn suppress_windows_console_window_preserves_piped_output() {
    // Use absolute paths so this test does NOT race with the
    // PATH-mutating tests elsewhere in this module (the
    // `resolve_runtime_rustc_*` family temporarily sets PATH to a
    // synthetic tool dir; if their `EnvVarGuard` hasn't dropped by
    // the time this test runs in parallel, `Command::new("sh")`
    // fails with `NotFound` because the shell isn't on the
    // synthetic PATH). Surfaced as an intermittent Linux CI
    // failure on PR #431.
    let mut command = if is_windows_test_host() {
        let comspec = crate::core::EnvKey::ComSpec
            .get_os()
            .unwrap_or_else(|| std::ffi::OsString::from(r"C:\Windows\System32\cmd.exe"));
        let mut command = Command::new(comspec);
        command.args(["/C", "echo soldr-no-window"]);
        command
    } else {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "printf soldr-no-window"]);
        command
    };

    suppress_windows_console_window(&mut command);
    let output = command.output().expect("failed to run child command");
    assert!(
        output.status.success(),
        "child command failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("soldr-no-window"),
        "missing expected stdout: {}",
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn resolve_runtime_rustc_prefers_explicit_rustup_home_toolchain_before_rustup() {
    let _env_lock = lock_env();
    let dir = TemporaryDirectory::new().unwrap();
    let explicit_rustup_home = dir.path().join("explicit-rustup-home");
    let rustc = fake_script_path(
        &explicit_rustup_home
            .join("toolchains")
            .join("stable-test")
            .join("bin"),
        "rustc",
    );
    fs::create_dir_all(rustc.parent().unwrap()).unwrap();
    write_fake_script(&rustc, &fake_rustc_script("aarch64-apple-darwin"));

    let tool_dir = dir.path().join("tools");
    fs::create_dir_all(&tool_dir).unwrap();
    let log_path = dir.path().join("rustup.log");
    let rustup = fake_script_path(&tool_dir, "rustup");
    write_fake_script(&rustup, &fake_failing_rustup_script(&log_path));

    let _path = EnvVarGuard::set(crate::core::EnvKey::Path, OsStr::new(""));
    let _cargo_home = EnvVarGuard::remove(crate::core::EnvKey::CargoHome);
    let _rustup_home = EnvVarGuard::set(crate::core::EnvKey::RustupHome, &explicit_rustup_home);
    let _rustup_toolchain = EnvVarGuard::remove(crate::core::EnvKey::RustupToolchain);

    assert_eq!(resolve_runtime_rustc(None), Some(rustc));
    assert_rustup_not_invoked(&log_path);
}

#[test]
fn resolve_runtime_rustc_prefers_repo_local_rustup_home_toolchain_before_rustup() {
    let _env_lock = lock_env();
    let dir = TemporaryDirectory::new().unwrap();
    let nested = dir.path().join("workspace").join("crate");
    fs::create_dir_all(&nested).unwrap();

    let rustc = fake_script_path(
        &dir.path()
            .join(".rustup")
            .join("toolchains")
            .join("stable-test")
            .join("bin"),
        "rustc",
    );
    fs::create_dir_all(rustc.parent().unwrap()).unwrap();
    write_fake_script(&rustc, &fake_rustc_script("x86_64-pc-windows-msvc"));

    let _path = EnvVarGuard::set(crate::core::EnvKey::Path, OsStr::new(""));
    let _cargo_home = EnvVarGuard::remove(crate::core::EnvKey::CargoHome);
    let _rustup_home = EnvVarGuard::remove(crate::core::EnvKey::RustupHome);
    let _rustup_toolchain = EnvVarGuard::remove(crate::core::EnvKey::RustupToolchain);

    assert_eq!(resolve_runtime_rustc(Some(&nested)), Some(rustc));
}

#[test]
fn resolve_runtime_rustc_prefers_repo_local_rustup_home_before_explicit_cargo_home_shim() {
    let _env_lock = lock_env();
    let dir = TemporaryDirectory::new().unwrap();
    let nested = dir.path().join("workspace").join("crate");
    fs::create_dir_all(&nested).unwrap();

    let repo_local_rustc = fake_script_path(
        &dir.path()
            .join(".rustup")
            .join("toolchains")
            .join("stable-test")
            .join("bin"),
        "rustc",
    );
    fs::create_dir_all(repo_local_rustc.parent().unwrap()).unwrap();
    write_fake_script(
        &repo_local_rustc,
        &fake_rustc_script("x86_64-pc-windows-msvc"),
    );

    let explicit_cargo_home = dir.path().join("explicit-cargo-home");
    let shim_rustc = fake_script_path(&explicit_cargo_home.join("bin"), "rustc");
    fs::create_dir_all(shim_rustc.parent().unwrap()).unwrap();
    write_fake_script(&shim_rustc, &fake_rustc_script("x86_64-unknown-linux-gnu"));

    let tool_dir = dir.path().join("tools");
    fs::create_dir_all(&tool_dir).unwrap();
    let log_path = dir.path().join("rustup.log");
    let rustup = fake_script_path(&tool_dir, "rustup");
    write_fake_script(&rustup, &fake_failing_rustup_script(&log_path));

    let _path = EnvVarGuard::set(
        crate::core::EnvKey::Path,
        std::env::join_paths([&tool_dir]).unwrap(),
    );
    let _cargo_home = EnvVarGuard::set(crate::core::EnvKey::CargoHome, &explicit_cargo_home);
    let _rustup_home = EnvVarGuard::remove(crate::core::EnvKey::RustupHome);
    let _rustup_toolchain = EnvVarGuard::remove(crate::core::EnvKey::RustupToolchain);

    assert_eq!(resolve_runtime_rustc(Some(&nested)), Some(repo_local_rustc));
    assert_rustup_not_invoked(&log_path);
}

#[test]
fn detect_runtime_rustc_triple_probes_host_tuple_and_caches_in_process() {
    let _env_lock = lock_env();
    let dir = TemporaryDirectory::new().unwrap();
    let tool_dir = dir.path().join("tools");
    fs::create_dir_all(&tool_dir).unwrap();
    let count_file = dir.path().join("calls.log");
    let rustc = fake_script_path(&tool_dir, "rustc");
    let script = if is_windows_test_host() {
        format!(
            "@echo off\r\n\
             echo call>>\"{}\"\r\n\
             if \"%~1\"==\"--print\" if \"%~2\"==\"host-tuple\" (\r\n\
             echo x86_64-unknown-linux-gnu\r\n\
             exit /b 0\r\n\
             )\r\n\
             exit /b 1\r\n",
            count_file.display()
        )
    } else {
        format!(
            "#!/bin/sh\n\
             echo call >> \"{}\"\n\
             if [ \"$1\" = \"--print\" ] && [ \"$2\" = \"host-tuple\" ]; then\n\
                 printf 'x86_64-unknown-linux-gnu\\n'\n\
                 exit 0\n\
             fi\n\
             exit 1\n",
            count_file.display()
        )
    };
    write_fake_script(&rustc, &script);

    let _path = EnvVarGuard::set(
        crate::core::EnvKey::Path,
        std::env::join_paths([&tool_dir]).unwrap(),
    );
    let _cargo_home = EnvVarGuard::remove(crate::core::EnvKey::CargoHome);
    let _rustup_home = EnvVarGuard::remove(crate::core::EnvKey::RustupHome);
    let _rustup_toolchain = EnvVarGuard::remove(crate::core::EnvKey::RustupToolchain);

    assert_eq!(
        detect_runtime_rustc_triple(None).as_deref(),
        Some("x86_64-unknown-linux-gnu")
    );
    assert_eq!(
        detect_runtime_rustc_triple(None).as_deref(),
        Some("x86_64-unknown-linux-gnu")
    );
    let calls = fs::read_to_string(&count_file).unwrap().lines().count();
    assert_eq!(
        calls, 1,
        "second detect_runtime_rustc_triple call must hit in-process cache"
    );
}

#[test]
fn detect_runtime_rustc_triple_accepts_real_host_rustc() {
    let _env_lock = lock_env();
    let Some(triple) = detect_runtime_rustc_triple(None) else {
        // Skip only if no rustc is installed at all on this host.
        assert!(
            resolve_runtime_rustc(None).is_none(),
            "real rustc must accept --print host-tuple (soldr#4931)"
        );
        return;
    };
    assert!(
        TargetTriple::from_triple(&triple).is_ok(),
        "unexpected real rustc host-tuple: {triple}"
    );
}

#[test]
fn resolve_runtime_rustc_returns_none_when_rustup_is_missing_and_toolchain_is_explicit() {
    let _env_lock = lock_env();
    let empty_dir = TemporaryDirectory::new().unwrap();

    let _path = EnvVarGuard::set(
        crate::core::EnvKey::Path,
        std::env::join_paths([empty_dir.path()]).unwrap(),
    );
    let _cargo_home = EnvVarGuard::remove(crate::core::EnvKey::CargoHome);
    let _rustup_home = EnvVarGuard::remove(crate::core::EnvKey::RustupHome);
    let _rustup_toolchain = EnvVarGuard::set(crate::core::EnvKey::RustupToolchain, "stable");

    assert_eq!(resolve_runtime_rustc(None), None);
}
