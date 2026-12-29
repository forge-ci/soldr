//! Precedence contract for the flags `soldr prepare --github-env` exports.
//!
//! `apply_blessed_prep_env` exports `CARGO_ENCODED_RUSTFLAGS`, which outranks
//! both `RUSTFLAGS` and `CARGO_TARGET_<triple>_RUSTFLAGS` in Cargo's
//! precedence order. Anything the caller already set in those lower-precedence
//! variables must therefore be folded into `CARGO_ENCODED_RUSTFLAGS` rather
//! than silently shadowed.
//!
//! Pairs with `applying_target_flags_consumes_higher_precedence_globals` in
//! `target_lifecycle`, which covers the in-process `apply_to_process` half.

use crate::blessed_build::BlessedPrep;
use crate::prepare_cmd::{apply_blessed_prep_env, TargetScope};
use crate::{EnvVarGuard, TEST_PROCESS_ENV_LOCK};

fn write_executable(path: &std::path::Path, body: &str) {
    std::fs::write(path, body).expect("write fake executable");
    let source = std::fs::metadata(path)
        .expect("stat fake executable")
        .permissions();
    crate::platform::fs::permissions::make_executable_from(path, &source)
        .expect("chmod fake executable");
}

fn prepared_key(key: &str) -> crate::core::EnvName {
    crate::core::EnvName::parse(key).unwrap_or_else(|| panic!("unregistered prepared key {key}"))
}

#[test]
#[expect(clippy::too_many_lines, reason = "baseline, zackees/ci.yml#229")]
fn managed_gnu_toolchain_is_exported_for_later_github_steps() {
    if crate::test_search_path::rerun_with_search_path("/usr/bin:/bin") {
        return;
    }
    if crate::platform::host::facts::os() != crate::platform::host::facts::HostOs::Linux {
        return;
    }
    let _lock = TEST_PROCESS_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // The fixtures stage bundles under a private root; a runner's read-only
    // lower (soldr#4319) or host-shared `~/.soldr` tools dir (soldr#4744)
    // would otherwise serve its own bundles first.
    let _lower = EnvVarGuard::remove(crate::core::EnvKey::SoldrToolchainLower);
    let _shared_tools = EnvVarGuard::set(crate::core::EnvKey::SoldrSharedToolsDir, "off");

    let (target, target_prefix, slug) = if crate::platform::host::facts::arch()
        == crate::platform::host::facts::HostArch::Aarch64
    {
        (
            "x86_64-unknown-linux-gnu",
            "x86_64-conda-linux-gnu",
            "linux-x64-gnu",
        )
    } else {
        (
            "aarch64-unknown-linux-gnu",
            "aarch64-conda-linux-gnu",
            "linux-arm64-gnu",
        )
    };
    let target_u = target.replace('-', "_");
    let target_upper = target_u.to_ascii_uppercase();
    let output_keys = [
        format!("CC_{target_u}"),
        format!("CXX_{target_u}"),
        format!("CXXSTDLIB_{target_u}"),
        "CXXSTDLIB".to_string(),
        format!("AR_{target_u}"),
        format!("RANLIB_{target_u}"),
        format!("CFLAGS_{target_u}"),
        format!("CXXFLAGS_{target_u}"),
        format!("CARGO_TARGET_{target_upper}_LINKER"),
        format!("CARGO_TARGET_{target_upper}_RUSTFLAGS"),
        "CMAKE_SYSROOT".to_string(),
        // soldr#3081: the managed sysroot is exported to the compiler and to
        // CMake, but never to pkg-config as a path-rewriting prefix.
        format!("PKG_CONFIG_ALLOW_CROSS_{target}"),
        "PKG_CONFIG_LIBDIR".to_string(),
        "SOLDR_GNU_LINUX_SYSROOT".to_string(),
        "SOLDR_GNU_LINUX_TOOLCHAIN_ROOT".to_string(),
    ];

    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let fake_bin = dir.path().join("fake-bin");
    std::fs::create_dir_all(&fake_bin).expect("create fake bin");
    let fake_rustup = fake_bin.join("rustup");
    write_executable(&fake_rustup, "#!/bin/sh\nexit 0\n");

    let _rustup = EnvVarGuard::set(crate::core::EnvKey::SoldrTestRustupBin, &fake_rustup);
    // soldr#3793: the fake rustup installs nothing, so keep the post-add
    // rust-std file check off the real managed home.
    let _rh = EnvVarGuard::set(
        crate::core::EnvKey::RustupHome,
        fake_rustup.with_file_name("rustup-home"),
    );
    // soldr#2874: this fixture seeds a FAKE bundle and asserts the env
    // contract, so it must reach the catalogue path on every host. Both
    // branches above are deliberately a cross, and on a native ARM64 runner
    // the x86_64-hosted bundle genuinely cannot execute -- selection now
    // refuses it, which is the fix working. The seam says "this host is
    // pretending it can run the Linux bundle", which is exactly what a fake
    // bundle made of `#!/bin/sh` stubs is doing.
    let _cross_guard = EnvVarGuard::set(crate::core::EnvKey::SoldrWindowsLinuxCrossGuard, "off");
    let _no_network = EnvVarGuard::set(crate::core::EnvKey::SoldrTestNoNetwork, "1");
    let _legacy_sys = EnvVarGuard::set(crate::core::EnvKey::SoldrUseLegacyVendoredSys, "1");
    let _system_cmake = EnvVarGuard::set(crate::core::EnvKey::SoldrUseSystemCmake, "1");
    let _manifest = EnvVarGuard::set(crate::core::EnvKey::SoldrManifestDisable, "1");
    let _ambient_cc = EnvVarGuard::set(crate::core::EnvKey::Cc, "ambient-cc");
    let _ambient_cxx = EnvVarGuard::set(crate::core::EnvKey::Cxx, "ambient-cxx");
    let _ambient_ar = EnvVarGuard::set(crate::core::EnvKey::Ar, "ambient-ar");
    let _ambient_ranlib = EnvVarGuard::set(crate::core::EnvKey::Ranlib, "ambient-ranlib");
    // soldr#2309: the stdlib pin is setdefault — an ambient value through any
    // spelling in cc-rs's lookup chain suppresses it, so the whole chain must
    // be cleared for the injection half of this test. Deduplicated: guarding
    // the same key twice would restore it twice, last writer wins, and the
    // second guard captured the already-removed state.
    let _output_guards: Vec<_> = output_keys
        .iter()
        .cloned()
        .chain(crate::fetch::gnu_linux_toolchain::cxx_stdlib_lookup_keys(
            target,
        ))
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .map(|key| EnvVarGuard::remove(prepared_key(&key)))
        .collect();

    let paths = crate::core::SoldrPaths::with_root(dir.path().join("soldr"));
    let bundle = paths
        .bin
        .join("syslib")
        .join("gnu-linux-toolchain")
        .join(crate::fetch::gnu_linux_toolchain::GNU_LINUX_TOOLCHAIN_VERSION)
        .join(slug);
    let package = bundle.join("package");
    let managed_bin = package.join("bin");
    let sysroot = package.join(target_prefix).join("sysroot");
    std::fs::create_dir_all(&managed_bin).expect("create managed bin");
    std::fs::create_dir_all(sysroot.join("usr/include")).expect("create sysroot includes");
    std::fs::create_dir_all(sysroot.join("usr/lib")).expect("create sysroot libraries");
    for tool in ["gcc", "g++", "ar", "ranlib", "ld", "readelf"] {
        write_executable(
            &managed_bin.join(format!("{target_prefix}-{tool}")),
            "#!/bin/sh\nexit 0\n",
        );
    }
    crate::fetch::syslib_common::seal_gnu_linux_bundle(&bundle).expect("seal GNU bundle");

    let prep = kernal_api::rt::tokio::runtime::Runtime::new()
        .expect("runtime")
        .block_on(crate::target_lifecycle::prepare_target(&paths, target, &[]))
        .expect("prepare managed GNU target");
    assert!(
        prep.path_dirs.contains(&managed_bin),
        "managed GNU bin directory missing from prepared PATH entries: {:?}",
        prep.path_dirs
    );

    let github_env = dir.path().join("github.env");
    apply_blessed_prep_env(
        Some(&github_env),
        &prep,
        &TargetScope::for_current_host(target),
    )
    .expect("export prepared env");

    let process_path =
        std::env::split_paths(&crate::core::EnvKey::Path.get_os().expect("process PATH"))
            .next()
            .expect("first process PATH entry");
    assert_eq!(process_path, managed_bin);

    let exported = std::fs::read_to_string(&github_env).expect("read github env");
    let exported_path = exported
        .lines()
        .find_map(|line| line.strip_prefix("PATH="))
        .expect("PATH was not exported");
    let first_exported = std::env::split_paths(std::ffi::OsStr::new(exported_path))
        .next()
        .expect("first exported PATH entry");
    assert_eq!(first_exported, managed_bin);

    for key in &output_keys {
        let process_value = prepared_key(key)
            .var()
            .unwrap_or_else(|_| panic!("{key} not applied"));
        assert!(
            exported
                .lines()
                .any(|line| line == format!("{key}={process_value}")),
            "{key} was not exported to GITHUB_ENV"
        );
    }
    assert_eq!(
        crate::core::EnvFamily::Cc
            .with_segment(&target_u)
            .var()
            .expect("C compiler"),
        managed_bin
            .join(format!("{target_prefix}-gcc"))
            .to_string_lossy()
    );
    assert_eq!(
        crate::core::EnvKey::SoldrGnuLinuxSysroot
            .var()
            .expect("sysroot"),
        sysroot.to_string_lossy()
    );
    // soldr#2309: both spellings of the C++ stdlib pin point at libstdc++ —
    // the only C++ runtime the catalogue GNU driver ships.
    assert_eq!(
        crate::core::EnvFamily::Cxxstdlib
            .with_segment(&target_u)
            .var()
            .expect("target-scoped stdlib pin"),
        "stdc++"
    );
    assert_eq!(
        crate::core::EnvKey::Cxxstdlib
            .var()
            .expect("bare stdlib pin on a Linux host"),
        "stdc++"
    );

    // Setdefault: with CXXSTDLIB now present in the process env (exported by
    // the first preparation above), a re-preparation must treat it as a
    // caller decision and inject no stdlib pin at all.
    let reprep = kernal_api::rt::tokio::runtime::Runtime::new()
        .expect("runtime")
        .block_on(crate::target_lifecycle::prepare_target(&paths, target, &[]))
        .expect("re-prepare managed GNU target");
    assert!(
        !reprep
            .env
            .iter()
            .any(|(key, _)| key.starts_with("CXXSTDLIB")),
        "a caller-set CXXSTDLIB must suppress the pin: {:?}",
        reprep.env
    );

    for (alias, ambient) in [
        ("CC", "ambient-cc"),
        ("CXX", "ambient-cxx"),
        ("AR", "ambient-ar"),
        ("RANLIB", "ambient-ranlib"),
    ] {
        assert!(
            !exported
                .lines()
                .any(|line| line.starts_with(&format!("{alias}="))),
            "cross-target {alias} must not leak into later Cargo host builds: {exported}"
        );
        assert_eq!(
            prepared_key(alias).get_os().as_deref(),
            Some(std::ffi::OsStr::new(ambient)),
            "{alias} must retain its ambient value in Soldr's process"
        );
    }
}

#[test]
#[expect(clippy::too_many_lines, reason = "baseline, zackees/ci.yml#229")]
fn managed_musl_toolchain_is_exported_without_zig_or_host_tools() {
    if crate::test_search_path::rerun_with_search_path("/usr/bin:/bin") {
        return;
    }
    if crate::platform::host::facts::os() != crate::platform::host::facts::HostOs::Linux {
        return;
    }
    let _lock = TEST_PROCESS_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // The fixtures stage bundles under a private root; a runner's read-only
    // lower (soldr#4319) or host-shared `~/.soldr` tools dir (soldr#4744)
    // would otherwise serve its own bundles first.
    let _lower = EnvVarGuard::remove(crate::core::EnvKey::SoldrToolchainLower);
    let _shared_tools = EnvVarGuard::set(crate::core::EnvKey::SoldrSharedToolsDir, "off");

    let (target, target_prefix, slug) = if crate::platform::host::facts::arch()
        == crate::platform::host::facts::HostArch::Aarch64
    {
        (
            "x86_64-unknown-linux-musl",
            "x86_64-linux-musl",
            "linux-x64-musl",
        )
    } else {
        (
            "aarch64-unknown-linux-musl",
            "aarch64-linux-musl",
            "linux-arm64-musl",
        )
    };
    let target_u = target.replace('-', "_");
    let target_upper = target_u.to_ascii_uppercase();
    let output_keys = [
        format!("CC_{target_u}"),
        format!("CXX_{target_u}"),
        format!("AR_{target_u}"),
        format!("RANLIB_{target_u}"),
        format!("CFLAGS_{target_u}"),
        format!("CXXFLAGS_{target_u}"),
        format!("CARGO_TARGET_{target_upper}_LINKER"),
        format!("CARGO_TARGET_{target_upper}_RUSTFLAGS"),
        "CMAKE_SYSROOT".to_string(),
        // soldr#3081: the managed sysroot is exported to the compiler and to
        // CMake, but never to pkg-config as a path-rewriting prefix.
        format!("PKG_CONFIG_ALLOW_CROSS_{target}"),
        "PKG_CONFIG_LIBDIR".to_string(),
        "SOLDR_MUSL_LINUX_SYSROOT".to_string(),
        "SOLDR_MUSL_LINUX_TOOLCHAIN_ROOT".to_string(),
    ];

    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let fake_bin = dir.path().join("fake-bin");
    std::fs::create_dir_all(&fake_bin).expect("create fake bin");
    let fake_rustup = fake_bin.join("rustup");
    write_executable(&fake_rustup, "#!/bin/sh\nexit 0\n");

    let _rustup = EnvVarGuard::set(crate::core::EnvKey::SoldrTestRustupBin, &fake_rustup);
    // soldr#3793: the fake rustup installs nothing, so keep the post-add
    // rust-std file check off the real managed home.
    let _rh = EnvVarGuard::set(
        crate::core::EnvKey::RustupHome,
        fake_rustup.with_file_name("rustup-home"),
    );
    let _no_network = EnvVarGuard::set(crate::core::EnvKey::SoldrTestNoNetwork, "1");
    let _legacy_sys = EnvVarGuard::set(crate::core::EnvKey::SoldrUseLegacyVendoredSys, "1");
    let _system_cmake = EnvVarGuard::set(crate::core::EnvKey::SoldrUseSystemCmake, "1");
    let _manifest = EnvVarGuard::set(crate::core::EnvKey::SoldrManifestDisable, "1");
    let _output_guards: Vec<_> = output_keys
        .iter()
        .map(|key| EnvVarGuard::remove(prepared_key(key)))
        .collect();

    let paths = crate::core::SoldrPaths::with_root(dir.path().join("soldr"));
    let bundle = paths
        .bin
        .join("syslib")
        .join("musl-linux-toolchain")
        .join(crate::fetch::musl_linux_toolchain::MUSL_LINUX_TOOLCHAIN_VERSION)
        .join(slug);
    let package = bundle.join("package");
    let managed_bin = package.join("bin");
    let sysroot = package.join(target_prefix);
    std::fs::create_dir_all(&managed_bin).expect("create managed bin");
    std::fs::create_dir_all(sysroot.join("include")).expect("create musl headers");
    std::fs::create_dir_all(sysroot.join("lib")).expect("create musl libraries");
    for tool in [
        "gcc", "g++", "ar", "ranlib", "ld", "readelf", "strip", "objcopy",
    ] {
        write_executable(
            &managed_bin.join(format!("{target_prefix}-{tool}")),
            "#!/bin/sh\nexit 0\n",
        );
    }
    for runtime in [
        "crt1.o",
        "rcrt1.o",
        "crti.o",
        "crtn.o",
        "libc.a",
        "libstdc++.a",
    ] {
        std::fs::write(sysroot.join("lib").join(runtime), "managed musl runtime")
            .expect("write managed musl runtime");
    }
    std::fs::write(bundle.join(".complete"), "test bundle").expect("write bundle stamp");

    let prep = kernal_api::rt::tokio::runtime::Runtime::new()
        .expect("runtime")
        .block_on(crate::target_lifecycle::prepare_target(&paths, target, &[]))
        .expect("prepare managed musl target");
    assert!(prep.path_dirs.contains(&managed_bin));
    assert!(
        !prep
            .path_dirs
            .iter()
            .any(|path| path.to_string_lossy().contains("zig")),
        "normal musl preparation must not add a Zig directory: {:?}",
        prep.path_dirs
    );
    let github_env = dir.path().join("github.env");
    apply_blessed_prep_env(
        Some(&github_env),
        &prep,
        &TargetScope::for_current_host(target),
    )
    .expect("export prepared env");
    let exported = std::fs::read_to_string(&github_env).expect("read github env");
    for key in &output_keys {
        let process_value = prepared_key(key)
            .var()
            .unwrap_or_else(|_| panic!("{key} not applied"));
        assert!(exported
            .lines()
            .any(|line| line == format!("{key}={process_value}")));
    }
    assert_eq!(
        crate::core::EnvFamily::Cc
            .with_segment(&target_u)
            .var()
            .expect("C compiler"),
        managed_bin
            .join(format!("{target_prefix}-gcc"))
            .to_string_lossy()
    );
    assert_eq!(
        crate::core::EnvKey::SoldrMuslLinuxSysroot
            .var()
            .expect("sysroot"),
        sysroot.to_string_lossy()
    );
    // soldr#2309: the C++ stdlib pin is a linux-gnu concern — the musl
    // lifecycle must stay unchanged.
    assert!(
        !exported.lines().any(|line| line.starts_with("CXXSTDLIB")),
        "musl preparation must not export a C++ stdlib pin: {exported}"
    );
}

/// soldr#3246 contract: for a graph whose `links = "openssl"` provider is
/// `openssl-sys`, `soldr prepare --github-env` exports exactly these
/// target-scoped keys, and none for a graph without it:
///
/// | key | value |
/// |---|---|
/// | `<T>_OPENSSL_DIR` | `~/.soldr/bin/syslib/openssl/3.5.8/<slug>/package` |
/// | `<T>_OPENSSL_NO_VENDOR` | `1` |
/// | `<T>_OPENSSL_STATIC` | `1` |
/// | `PKG_CONFIG_PATH_<triple>` | `<package>/lib/pkgconfig` (not on MSVC) |
///
/// `<T>` is the triple uppercased with `-` → `_`, openssl-sys's own prefix.
/// No unscoped `OPENSSL_*` key is ever exported: GitHub env reaches host
/// build scripts too.
#[test]
#[expect(clippy::too_many_lines, reason = "baseline, zackees/ci.yml#229")]
fn managed_openssl_is_exported_only_for_graphs_linking_openssl_sys() {
    let _lock = TEST_PROCESS_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // The fixtures stage bundles under a private root; a runner's read-only
    // lower (soldr#4319) or host-shared `~/.soldr` tools dir (soldr#4744)
    // would otherwise serve its own bundles first.
    let _lower = EnvVarGuard::remove(crate::core::EnvKey::SoldrToolchainLower);
    let _shared_tools = EnvVarGuard::set(crate::core::EnvKey::SoldrSharedToolsDir, "off");
    let msvc = "x86_64-pc-windows-msvc";
    let gnu = "x86_64-unknown-linux-gnu";
    let _no_network = EnvVarGuard::set(crate::core::EnvKey::SoldrTestNoNetwork, "1");
    let _legacy_sys = EnvVarGuard::remove(crate::core::EnvKey::SoldrUseLegacyVendoredSys);
    let _flags: Vec<_> = [
        crate::core::EnvKey::Rustflags,
        crate::core::EnvKey::CargoEncodedRustflags,
    ]
    .into_iter()
    .map(EnvVarGuard::remove)
    .collect();
    let _output_guards: Vec<_> = [msvc, gnu]
        .into_iter()
        .flat_map(|triple| {
            let prefix = crate::blessed_build::openssl_env_prefix(triple);
            ["DIR", "LIB_DIR", "INCLUDE_DIR", "NO_VENDOR", "STATIC"]
                .into_iter()
                .map(move |suffix| format!("{prefix}_OPENSSL_{suffix}"))
                .chain([format!("PKG_CONFIG_PATH_{triple}")])
        })
        .chain(
            ["DIR", "LIB_DIR", "INCLUDE_DIR", "NO_VENDOR", "STATIC"]
                .into_iter()
                .map(|suffix| format!("OPENSSL_{suffix}")),
        )
        .map(|key| EnvVarGuard::remove(prepared_key(&key)))
        .collect();

    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let paths = crate::core::SoldrPaths::with_root(dir.path().join("soldr"));
    let seed = |slug: &str| {
        let install_root = paths
            .bin
            .join("syslib")
            .join("openssl")
            .join(crate::fetch::openssl_sysroot::MANAGED_OPENSSL_VERSION)
            .join(slug);
        let package = install_root.join("package");
        std::fs::create_dir_all(package.join("lib").join("pkgconfig")).expect("seed bundle");
        std::fs::write(install_root.join(".complete"), "test bundle").expect("seed stamp");
        package
    };
    let msvc_package = seed("windows-x64");
    let gnu_package = seed("linux-x64-gnu");
    let runtime = kernal_api::rt::tokio::runtime::Runtime::new().expect("runtime");

    // Export one graph for one target, returning the GitHub env file body.
    let export = |workspace: &str, triple: &str, packages: &str| {
        let root = dir.path().join(workspace);
        std::fs::create_dir_all(&root).expect("workspace");
        let _cwd = crate::CwdGuard::enter(&root);
        crate::blessed_build::prime_links_metadata_for_test(
            &std::env::current_dir().expect("cwd"),
            triple,
            format!("{{\"packages\":[{packages}]}}").as_bytes(),
        );
        let mut prep = BlessedPrep::default();
        runtime
            .block_on(crate::blessed_build::inject_sys_library_overrides(
                &paths,
                triple,
                &mut prep,
                &[],
            ))
            .expect("inject syslib overrides");
        let github_env = root.join(format!("{triple}.env"));
        apply_blessed_prep_env(
            Some(&github_env),
            &prep,
            &TargetScope::for_current_host(triple),
        )
        .expect("export prepared env");
        std::fs::read_to_string(&github_env).unwrap_or_default()
    };

    // Graphs without openssl-sys go first: a positive export sets
    // `<T>_OPENSSL_*` in this process, and soldr treats an already-set
    // `<T>_OPENSSL_DIR` as the caller's choice, which would make a later
    // negative case pass vacuously.
    for triple in [msvc, gnu] {
        let exported = export(
            &format!("no-openssl-{triple}"),
            triple,
            r#"{"name":"serde","links":null}"#,
        );
        assert!(
            !exported.contains("OPENSSL"),
            "{triple}: no openssl-sys, no OpenSSL keys: {exported}"
        );
    }

    let openssl_sys = r#"{"name":"openssl","links":null},{"name":"openssl-sys","links":"openssl"}"#;
    let msvc_exported = export("openssl-msvc", msvc, openssl_sys);
    let exported = &msvc_exported;
    let lines: Vec<&str> = exported.lines().collect();
    for expected in [
        format!(
            "X86_64_PC_WINDOWS_MSVC_OPENSSL_DIR={}",
            msvc_package.display()
        ),
        "X86_64_PC_WINDOWS_MSVC_OPENSSL_NO_VENDOR=1".to_string(),
        "X86_64_PC_WINDOWS_MSVC_OPENSSL_STATIC=1".to_string(),
    ] {
        assert!(lines.contains(&expected.as_str()), "{expected}: {exported}");
    }
    assert!(
        !lines
            .iter()
            .any(|line| line.starts_with("PKG_CONFIG_PATH_x86_64-pc-windows-msvc=")),
        "openssl-sys never uses pkg-config for MSVC: {exported}"
    );

    let gnu_exported = export("openssl-gnu", gnu, openssl_sys);
    let exported = &gnu_exported;
    let lines: Vec<&str> = exported.lines().collect();
    for expected in [
        format!(
            "X86_64_UNKNOWN_LINUX_GNU_OPENSSL_DIR={}",
            gnu_package.display()
        ),
        "X86_64_UNKNOWN_LINUX_GNU_OPENSSL_NO_VENDOR=1".to_string(),
        "X86_64_UNKNOWN_LINUX_GNU_OPENSSL_STATIC=1".to_string(),
        format!(
            "PKG_CONFIG_PATH_x86_64-unknown-linux-gnu={}",
            gnu_package.join("lib").join("pkgconfig").display()
        ),
    ] {
        assert!(lines.contains(&expected.as_str()), "{expected}: {exported}");
    }

    for exported in [&msvc_exported, &gnu_exported] {
        assert!(
            !exported.lines().any(|line| line.starts_with("OPENSSL_")),
            "unscoped OPENSSL_* must never be exported: {exported}"
        );
    }
}

#[test]
fn exported_encoded_rustflags_keep_caller_target_flags() {
    let _lock = TEST_PROCESS_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // The fixtures stage bundles under a private root; a runner's read-only
    // lower (soldr#4319) or host-shared `~/.soldr` tools dir (soldr#4744)
    // would otherwise serve its own bundles first.
    let _lower = EnvVarGuard::remove(crate::core::EnvKey::SoldrToolchainLower);
    let _shared_tools = EnvVarGuard::set(crate::core::EnvKey::SoldrSharedToolsDir, "off");
    let host_target = crate::pyo3_detect::host_triple();
    let target_env = crate::core::EnvFamily::CargoTargetRustflags.target(host_target);
    let target_key = target_env.name();
    let _target = EnvVarGuard::set(&target_env, "-C link-arg=advapi32.lib");
    let _global = EnvVarGuard::set(crate::core::EnvKey::Rustflags, "-Dwarnings");
    let _encoded = EnvVarGuard::remove(crate::core::EnvKey::CargoEncodedRustflags);

    let mut prep = BlessedPrep::default();
    prep.env.push((
        target_key.to_string(),
        "-C link-arg=/LIBPATH:/soldr/sdk".to_string(),
    ));

    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let github_env = dir.path().join("github.env");
    apply_blessed_prep_env(Some(&github_env), &prep, &TargetScope::native(host_target))
        .expect("apply prep env");

    let exported = std::fs::read_to_string(&github_env).expect("read github env");
    let encoded_line = exported
        .lines()
        .find_map(|line| line.strip_prefix("CARGO_ENCODED_RUSTFLAGS="))
        .expect("CARGO_ENCODED_RUSTFLAGS was not exported");
    let tokens: Vec<&str> = encoded_line.split('\u{1f}').collect();

    // soldr's own required SDK flags.
    assert!(
        tokens.contains(&"link-arg=/LIBPATH:/soldr/sdk"),
        "required SDK flag missing from {tokens:?}"
    );
    // The caller's target-scoped flag, which the encoded variable would
    // otherwise shadow into oblivion.
    assert!(
        tokens.contains(&"link-arg=advapi32.lib"),
        "caller's target-scoped flag was dropped from {tokens:?}"
    );
    // And the lower-precedence global.
    assert!(
        tokens.contains(&"-Dwarnings"),
        "caller's global RUSTFLAGS was dropped from {tokens:?}"
    );
}

#[test]
fn cross_target_prepare_keeps_rustflags_target_scoped_out_of_encoded() {
    let _lock = TEST_PROCESS_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _lower = EnvVarGuard::remove(crate::core::EnvKey::SoldrToolchainLower);
    let cross_target = if crate::pyo3_detect::host_triple() == "x86_64-pc-windows-msvc" {
        "aarch64-apple-darwin"
    } else {
        "x86_64-pc-windows-msvc"
    };
    let target_env = crate::core::EnvFamily::CargoTargetRustflags.target(cross_target);
    let target_key = target_env.name().to_string();
    let _target = EnvVarGuard::set(&target_env, "-C link-arg=advapi32.lib");
    let _global = EnvVarGuard::set(crate::core::EnvKey::Rustflags, "-Dwarnings");
    let _encoded = EnvVarGuard::remove(crate::core::EnvKey::CargoEncodedRustflags);

    let mut prep = BlessedPrep::default();
    prep.env.push((
        target_key.clone(),
        "-C linker-flavor=lld-link -C link-arg=/LIBPATH:/soldr/sdk".to_string(),
    ));

    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let github_env = dir.path().join("github.env");
    apply_blessed_prep_env(
        Some(&github_env),
        &prep,
        &TargetScope::for_current_host(cross_target),
    )
    .expect("apply prep env");

    let exported = std::fs::read_to_string(&github_env).expect("read github env");
    assert!(
        !exported
            .lines()
            .any(|line| line.starts_with("CARGO_ENCODED_RUSTFLAGS=")),
        "soldr#4597: cross-target prepare must not export target link flags into global \
         CARGO_ENCODED_RUSTFLAGS:\n{exported}"
    );
    let target_line = exported
        .lines()
        .find_map(|line| line.strip_prefix(&format!("{target_key}=")))
        .expect("target-scoped RUSTFLAGS must still be exported");
    assert!(
        target_line.contains("linker-flavor=lld-link"),
        "{target_line}"
    );
    assert!(target_line.contains("advapi32.lib"), "{target_line}");
    assert!(target_line.contains("-Dwarnings"), "{target_line}");
}

/// A stamped, stub `gnu-linux-toolchain` bundle that passes `validate()`.
fn seed_fake_gnu_bundle(paths: &crate::core::SoldrPaths, slug: &str, target_prefix: &str) {
    let gnu = paths
        .bin
        .join("syslib")
        .join("gnu-linux-toolchain")
        .join(crate::fetch::gnu_linux_toolchain::GNU_LINUX_TOOLCHAIN_VERSION)
        .join(slug);
    let managed_bin = gnu.join("package").join("bin");
    let sysroot = gnu.join("package").join(target_prefix).join("sysroot");
    std::fs::create_dir_all(&managed_bin).expect("create managed bin");
    std::fs::create_dir_all(sysroot.join("usr/include")).expect("create sysroot includes");
    std::fs::create_dir_all(sysroot.join("usr/lib")).expect("create sysroot libraries");
    for tool in ["gcc", "g++", "ar", "ranlib", "ld", "readelf"] {
        write_executable(
            &managed_bin.join(format!("{target_prefix}-{tool}")),
            "#!/bin/sh\nexit 0\n",
        );
    }
    crate::fetch::syslib_common::seal_gnu_linux_bundle(&gnu).expect("seal GNU bundle");
}

/// A stamped libuuid bundle; returns its `package` root.
fn seed_fake_libuuid_bundle(paths: &crate::core::SoldrPaths, slug: &str) -> std::path::PathBuf {
    let uuid = paths
        .bin
        .join("syslib")
        .join("libuuid")
        .join(crate::fetch::libuuid_sysroot::MANAGED_LIBUUID_VERSION)
        .join(slug);
    let root = uuid.join("package");
    std::fs::create_dir_all(root.join("include/uuid")).expect("create uuid include");
    std::fs::create_dir_all(root.join("lib")).expect("create uuid lib");
    std::fs::write(root.join("include/uuid/uuid.h"), "").expect("write uuid.h");
    std::fs::write(root.join("lib/libuuid.a"), "!<arch>\n").expect("write libuuid.a");
    std::fs::write(uuid.join(".complete"), "test bundle").expect("stamp uuid bundle");
    root
}

fn seed_fake_gnu_pkg_bundle(
    paths: &crate::core::SoldrPaths,
    lib: &str,
    version: &str,
    slug: &str,
    pc_name: &str,
) -> std::path::PathBuf {
    let bundle = paths.bin.join("syslib").join(lib).join(version).join(slug);
    let root = bundle.join("package");
    std::fs::create_dir_all(root.join("include")).expect("create include");
    std::fs::create_dir_all(root.join("lib/pkgconfig")).expect("create lib/pkgconfig");
    std::fs::write(root.join("lib/pkgconfig").join(pc_name), "").expect("write pc");
    std::fs::write(bundle.join(".complete"), "test bundle").expect("stamp bundle");
    root
}

fn assert_gnu_pkg_overlay(
    prep: &BlessedPrep,
    target: &str,
    target_u: &str,
    root: &std::path::Path,
) {
    let value = |key: &str| {
        prep.env
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.clone())
            .unwrap_or_else(|| panic!("{key} missing from {:?}", prep.env))
    };
    let encoded = crate::target_lifecycle::encoded_rustflags_for_prep(prep)
        .expect("prepared target rustflags are encoded");
    let tokens: Vec<_> = encoded.split('\u{1f}').collect();
    let include = format!("-isystem {}", root.join("include").display());
    let lib_dir = root.join("lib");
    let link_arg = format!("link-arg=-L{}", lib_dir.display());
    let rpath_link = format!("link-arg=-Wl,-rpath-link,{}", lib_dir.display());
    let pc_dir = lib_dir.join("pkgconfig").to_string_lossy().into_owned();
    for key in [format!("CFLAGS_{target_u}"), format!("CXXFLAGS_{target_u}")] {
        assert!(value(&key).contains(&include), "{key} lacks {include}");
    }
    assert!(
        tokens
            .windows(2)
            .any(|pair| pair == ["-C", link_arg.as_str()]),
        "encoded rustflags lack {link_arg}: {tokens:?}"
    );
    assert!(
        tokens
            .windows(2)
            .any(|pair| pair == ["-C", rpath_link.as_str()]),
        "encoded rustflags lack {rpath_link}: {tokens:?}"
    );
    let pc_libdir = value("PKG_CONFIG_LIBDIR");
    assert!(
        pc_libdir.contains(&pc_dir),
        "PKG_CONFIG_LIBDIR lacks {pc_dir}: {pc_libdir}"
    );
    let pc_path_key = format!("PKG_CONFIG_PATH_{target}");
    let pc_path = value(&pc_path_key);
    assert!(
        pc_path.contains(&pc_dir),
        "{pc_path_key} lacks {pc_dir}: {pc_path}"
    );
}

/// Managed GNU sysroot must layer ALSA and XCB bundles (include, link search,
/// rpath-link, PKG_CONFIG_LIBDIR, and target-scoped PKG_CONFIG_PATH_<triple>)
/// onto the glibc 2.17 toolchain so GUI/audio crates build cleanly.
#[test]
fn managed_gnu_target_layers_alsa_and_xcb_onto_the_sysroot() {
    if crate::platform::host::facts::os() != crate::platform::host::facts::HostOs::Linux {
        return;
    }
    let _lock = TEST_PROCESS_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _lower = EnvVarGuard::remove(crate::core::EnvKey::SoldrToolchainLower);
    let (target, target_prefix, slug) = if crate::platform::host::facts::arch()
        == crate::platform::host::facts::HostArch::Aarch64
    {
        (
            "x86_64-unknown-linux-gnu",
            "x86_64-conda-linux-gnu",
            "linux-x64-gnu",
        )
    } else {
        (
            "aarch64-unknown-linux-gnu",
            "aarch64-conda-linux-gnu",
            "linux-arm64-gnu",
        )
    };
    let target_u = target.replace('-', "_");
    let rustflags_key = format!("CARGO_TARGET_{}_RUSTFLAGS", target_u.to_ascii_uppercase());
    let pc_path_key = format!("PKG_CONFIG_PATH_{target}");

    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let fake_rustup = dir.path().join("rustup");
    write_executable(&fake_rustup, "#!/bin/sh\nexit 0\n");
    let _rustup = EnvVarGuard::set(crate::core::EnvKey::SoldrTestRustupBin, &fake_rustup);
    let _rh = EnvVarGuard::set(
        crate::core::EnvKey::RustupHome,
        fake_rustup.with_file_name("rustup-home"),
    );
    let _cross_guard = EnvVarGuard::set(crate::core::EnvKey::SoldrWindowsLinuxCrossGuard, "off");
    let _no_network = EnvVarGuard::set(crate::core::EnvKey::SoldrTestNoNetwork, "1");
    let _legacy_sys = EnvVarGuard::set(crate::core::EnvKey::SoldrUseLegacyVendoredSys, "1");
    let _system_cmake = EnvVarGuard::set(crate::core::EnvKey::SoldrUseSystemCmake, "1");
    let _manifest = EnvVarGuard::set(crate::core::EnvKey::SoldrManifestDisable, "1");
    let _ambient_flags: Vec<_> = [
        "RUSTFLAGS".to_string(),
        "CARGO_ENCODED_RUSTFLAGS".to_string(),
        rustflags_key,
        pc_path_key,
    ]
    .into_iter()
    .map(|key| EnvVarGuard::remove(prepared_key(&key)))
    .collect();

    let paths = crate::core::SoldrPaths::with_root(dir.path().join("soldr"));
    seed_fake_gnu_bundle(&paths, slug, target_prefix);
    let alsa_root = seed_fake_gnu_pkg_bundle(
        &paths,
        "alsa",
        crate::fetch::alsa_sysroot::MANAGED_ALSA_VERSION,
        slug,
        "alsa.pc",
    );
    let xcb_root = seed_fake_gnu_pkg_bundle(
        &paths,
        "xcb",
        crate::fetch::xcb_sysroot::MANAGED_XCB_VERSION,
        slug,
        "xcb.pc",
    );

    let prep = kernal_api::rt::tokio::runtime::Runtime::new()
        .expect("runtime")
        .block_on(crate::target_lifecycle::prepare_target(&paths, target, &[]))
        .expect("prepare managed GNU target");
    assert_gnu_pkg_overlay(&prep, target, &target_u, &alsa_root);
    assert_gnu_pkg_overlay(&prep, target, &target_u, &xcb_root);
}

/// soldr#3771: the catalogue glibc 2.17 sysroot ships no libuuid, so a
/// `cc` build that includes `<uuid/uuid.h>` and emits
/// `cargo:rustc-link-lib=uuid` (obs-rust/obs-studio#516) failed for
/// `--target *-unknown-linux-gnu`. When the managed libuuid bundle is
/// materialized, preparation must layer its include and link-search
/// directories onto the same target-scoped flags that carry `--sysroot`.
#[test]
fn managed_gnu_target_layers_libuuid_onto_the_sysroot() {
    if crate::platform::host::facts::os() != crate::platform::host::facts::HostOs::Linux {
        return;
    }
    let _lock = TEST_PROCESS_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // The fixtures stage bundles under a private root; a runner's read-only
    // lower (soldr#4319) or host-shared `~/.soldr` tools dir (soldr#4744)
    // would otherwise serve its own bundles first.
    let _lower = EnvVarGuard::remove(crate::core::EnvKey::SoldrToolchainLower);
    let _shared_tools = EnvVarGuard::set(crate::core::EnvKey::SoldrSharedToolsDir, "off");
    let (target, target_prefix, slug) = if crate::platform::host::facts::arch()
        == crate::platform::host::facts::HostArch::Aarch64
    {
        (
            "x86_64-unknown-linux-gnu",
            "x86_64-conda-linux-gnu",
            "linux-x64-gnu",
        )
    } else {
        (
            "aarch64-unknown-linux-gnu",
            "aarch64-conda-linux-gnu",
            "linux-arm64-gnu",
        )
    };
    let target_u = target.replace('-', "_");
    let rustflags_key = format!("CARGO_TARGET_{}_RUSTFLAGS", target_u.to_ascii_uppercase());

    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let fake_rustup = dir.path().join("rustup");
    write_executable(&fake_rustup, "#!/bin/sh\nexit 0\n");
    let _rustup = EnvVarGuard::set(crate::core::EnvKey::SoldrTestRustupBin, &fake_rustup);
    // soldr#3793: the fake rustup installs nothing, so keep the post-add
    // rust-std file check off the real managed home.
    let _rh = EnvVarGuard::set(
        crate::core::EnvKey::RustupHome,
        fake_rustup.with_file_name("rustup-home"),
    );
    let _cross_guard = EnvVarGuard::set(crate::core::EnvKey::SoldrWindowsLinuxCrossGuard, "off");
    let _no_network = EnvVarGuard::set(crate::core::EnvKey::SoldrTestNoNetwork, "1");
    let _legacy_sys = EnvVarGuard::set(crate::core::EnvKey::SoldrUseLegacyVendoredSys, "1");
    let _system_cmake = EnvVarGuard::set(crate::core::EnvKey::SoldrUseSystemCmake, "1");
    let _manifest = EnvVarGuard::set(crate::core::EnvKey::SoldrManifestDisable, "1");
    let _ambient_flags: Vec<_> = [
        "RUSTFLAGS".to_string(),
        "CARGO_ENCODED_RUSTFLAGS".to_string(),
        rustflags_key.clone(),
    ]
    .into_iter()
    .map(|key| EnvVarGuard::remove(prepared_key(&key)))
    .collect();

    let paths = crate::core::SoldrPaths::with_root(dir.path().join("soldr"));
    seed_fake_gnu_bundle(&paths, slug, target_prefix);
    let uuid_root = seed_fake_libuuid_bundle(&paths, slug);

    let prep = kernal_api::rt::tokio::runtime::Runtime::new()
        .expect("runtime")
        .block_on(crate::target_lifecycle::prepare_target(&paths, target, &[]))
        .expect("prepare managed GNU target");
    let value = |key: &str| {
        prep.env
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.clone())
            .unwrap_or_else(|| panic!("{key} missing from {:?}", prep.env))
    };
    let include = format!("-isystem {}", uuid_root.join("include").display());
    let link_arg = format!("link-arg=-L{}", uuid_root.join("lib").display());
    for key in [format!("CFLAGS_{target_u}"), format!("CXXFLAGS_{target_u}")] {
        let flags = value(&key);
        assert!(
            flags.contains("--sysroot="),
            "{key} lost --sysroot: {flags}"
        );
        assert!(
            flags.contains(&include),
            "{key} lacks libuuid include: {flags}"
        );
    }
    let rustflags = value(&rustflags_key);
    assert!(rustflags.contains("link-arg=--sysroot="), "{rustflags}");
    // What rustc actually receives: the search path must survive encoding
    // as its own `-C link-arg=` pair, not glued onto `--sysroot`.
    let encoded = crate::target_lifecycle::encoded_rustflags_for_prep(&prep)
        .expect("prepared target rustflags are encoded");
    let tokens: Vec<_> = encoded.split('\u{1f}').collect();
    assert!(
        tokens
            .windows(2)
            .any(|pair| pair == ["-C", link_arg.as_str()]),
        "encoded rustflags lack a standalone libuuid search path: {tokens:?}"
    );
}

/// soldr#4348: a native host cargo invocation (no `--target`) -- every
/// `soldr lint --host-only` clippy step -- must export the managed OpenSSL
/// for the host triple when the caller's features pull openssl-sys in.
/// Before the fix `prepare_cargo_invocation` returned before any prep, so
/// openssl-sys fell back to `openssl-src` (kernal-api, 2026-11-28).
#[test]
fn native_host_cargo_invocation_exports_managed_openssl_for_feature_gated_openssl_sys() {
    let _lock = TEST_PROCESS_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // The fixtures stage bundles under a private root; a runner's read-only
    // lower (soldr#4319) or host-shared `~/.soldr` tools dir (soldr#4744)
    // would otherwise serve its own bundles first.
    let _lower = EnvVarGuard::remove(crate::core::EnvKey::SoldrToolchainLower);
    let _shared_tools = EnvVarGuard::set(crate::core::EnvKey::SoldrSharedToolsDir, "off");
    let host = crate::system_toolchain_pin::toolchain_host_triple()
        .unwrap_or_else(crate::pyo3_detect::host_triple);
    let Some(slug) = crate::fetch::openssl_sysroot::catalogue_slug_for(host) else {
        eprintln!("skipping: no managed OpenSSL recipe for host {host}");
        return;
    };
    let prefix = crate::blessed_build::openssl_env_prefix(host);
    let _guards: Vec<_> = ["DIR", "LIB_DIR", "INCLUDE_DIR", "NO_VENDOR", "STATIC"]
        .into_iter()
        .flat_map(|suffix| {
            [
                format!("{prefix}_OPENSSL_{suffix}"),
                format!("OPENSSL_{suffix}"),
            ]
        })
        .chain([
            format!("PKG_CONFIG_PATH_{host}"),
            format!("PKG_CONFIG_PATH_{}", host.replace('-', "_")),
            "HOST_PKG_CONFIG_PATH".to_string(),
            "PKG_CONFIG_LIBDIR".to_string(),
        ])
        .map(|key| EnvVarGuard::remove(prepared_key(&key)))
        .collect();
    // soldr#4407: the caller's host search path (glib-2.0.pc on NixOS) must
    // survive behind the managed OpenSSL dir.
    let _caller_pkg_config = EnvVarGuard::set(crate::core::EnvKey::PkgConfigPath, "/a:/b");
    let _no_network = EnvVarGuard::set(crate::core::EnvKey::SoldrTestNoNetwork, "1");
    let _legacy_sys = EnvVarGuard::remove(crate::core::EnvKey::SoldrUseLegacyVendoredSys);

    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let root = dir.path().join("soldr");
    let _cache_dir = EnvVarGuard::set(
        crate::core::EnvKey::SoldrCacheDir,
        root.to_str().expect("utf-8 tempdir"),
    );
    let paths = crate::core::SoldrPaths::new().expect("paths");
    let install_root = paths
        .bin
        .join("syslib")
        .join("openssl")
        .join(crate::fetch::openssl_sysroot::MANAGED_OPENSSL_VERSION)
        .join(slug);
    let package = install_root.join("package");
    std::fs::create_dir_all(package.join("lib").join("pkgconfig")).expect("seed bundle");
    std::fs::write(install_root.join(".complete"), "test bundle").expect("seed stamp");

    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).expect("workspace");
    std::fs::write(
        workspace.join("Cargo.lock"),
        "[[package]]\nname = \"openssl-sys\"\nversion = \"0.9.117\"\n",
    )
    .expect("lockfile");
    let _cwd = crate::CwdGuard::enter(&workspace);
    // openssl-sys exists only under `--all-features` (an optional dependency).
    crate::blessed_build::prime_links_metadata_with_features_for_test(
        &std::env::current_dir().expect("cwd"),
        host,
        &["--all-features".to_string()],
        br#"{"packages":[{"name":"openssl","links":null},{"name":"openssl-sys","links":"openssl"}]}"#,
    );

    let args: Vec<String> = ["clippy", "--all-targets", "--all-features"]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    let runtime = kernal_api::rt::tokio::runtime::Runtime::new().expect("runtime");
    let out = runtime
        .block_on(crate::target_lifecycle::prepare_cargo_invocation(
            args.clone(),
        ))
        .expect("prepare");
    assert_eq!(out, args, "a native invocation's argv is unchanged");
    assert_eq!(
        crate::core::EnvFamily::OpensslDir
            .target(host)
            .var()
            .ok()
            .as_deref(),
        Some(package.to_str().expect("utf-8")),
        "native host invocation must export the managed OpenSSL"
    );
    assert_eq!(
        crate::core::EnvFamily::OpensslNoVendor
            .target(host)
            .var()
            .ok()
            .as_deref(),
        Some("1")
    );
    assert!(
        crate::core::EnvKey::OpensslDir.get_os().is_none(),
        "never an unscoped OPENSSL_DIR"
    );
    assert_caller_pkg_config_path_kept(host, &package);
}

/// soldr#4407: the managed dir is prepended to the caller's search path.
fn assert_caller_pkg_config_path_kept(host: &str, package: &std::path::Path) {
    let managed_pc = package.join("lib").join("pkgconfig");
    assert_eq!(
        crate::core::EnvFamily::PkgConfigPath
            .target(host)
            .var()
            .ok(),
        Some(format!(
            "{}{}/a:/b",
            managed_pc.display(),
            crate::platform::host::facts::path_list_separator()
        )),
        "the managed dir is prepended to the caller's PKG_CONFIG_PATH, never replacing it"
    );
    assert!(
        crate::core::EnvKey::PkgConfigLibdir.get_os().is_none(),
        "PKG_CONFIG_LIBDIR is left alone"
    );
}

#[test]
fn clippy_batch_keeps_linux_sdk_settings_target_scoped() {
    let _lock = TEST_PROCESS_ENV_LOCK
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    let _global_sysroot = EnvVarGuard::set(crate::core::EnvKey::CmakeSysroot, "/caller/sysroot");
    let _encoded = EnvVarGuard::remove(crate::core::EnvKey::CargoEncodedRustflags);
    let _flags = EnvVarGuard::remove(crate::core::EnvKey::Rustflags);
    let targets = ["aarch64-unknown-linux-gnu", "x86_64-unknown-linux-musl"];
    let mut guards = Vec::new();
    let mut preps = Vec::new();
    for target in targets {
        let suffix = target.replace('-', "_");
        let rustflags = format!("CARGO_TARGET_{}_RUSTFLAGS", suffix.to_ascii_uppercase());
        let mut prep = BlessedPrep {
            env: vec![
                ("CMAKE_SYSROOT".into(), format!("/sdk/{target}")),
                // No dedicated family: the scoped name resolves through
                // `EnvFamily::LinuxBundleScoped` (the #4973 linux-batch break).
                ("CMAKE_AR".into(), format!("/sdk/{target}/bin/ar")),
                (
                    "PKG_CONFIG_LIBDIR".into(),
                    format!("/sdk/{target}/pkgconfig"),
                ),
                (rustflags, format!("-C link-arg=--sysroot=/sdk/{target}")),
            ],
            cargo_args: vec![
                "--config".into(),
                format!("target.{target}.links_fixture.root=\"/sdk/{target}\""),
            ],
            ..BlessedPrep::default()
        };
        let parsed_target = crate::core::TargetTriple::from_triple(target).expect("canonical");
        crate::target_lifecycle::clippy_batch::scope_linux_bundle_env(&mut prep.env, parsed_target);
        guards.extend(
            prep.env
                .iter()
                .map(|(key, _)| EnvVarGuard::remove(prepared_key(key))),
        );
        preps.push(prep);
    }
    let args = [
        "clippy",
        "--target",
        targets[0],
        "--target",
        targets[1],
        "--",
        "-Dwarnings",
    ]
    .map(str::to_owned)
    .to_vec();
    let prepared =
        crate::target_lifecycle::clippy_batch::apply_clippy_batch_prep(args.clone(), &preps)
            .unwrap();
    assert_eq!(&prepared[5..], &args[1..]);
    for prep in preps {
        for (key, value) in prep.env {
            assert_eq!(prepared_key(&key).var().unwrap(), value);
        }
    }
    assert_eq!(
        crate::core::EnvKey::CmakeSysroot.var().unwrap(),
        "/caller/sysroot"
    );
    assert!(crate::core::EnvKey::CargoEncodedRustflags
        .get_os()
        .is_none());
}
