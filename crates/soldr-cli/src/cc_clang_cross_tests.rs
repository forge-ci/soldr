use super::*;

#[test]
fn handles_exactly_the_apple_and_msvc_targets() {
    for target in [
        "aarch64-apple-darwin",
        "x86_64-apple-darwin",
        "x86_64-pc-windows-msvc",
        "aarch64-pc-windows-msvc",
    ] {
        assert!(handles_target(target), "{target}");
    }
    for target in [
        "x86_64-unknown-linux-gnu",
        "x86_64-pc-windows-gnu",
        "aarch64-apple-ios",
        "i686-pc-windows-msvc",
    ] {
        assert!(!handles_target(target), "{target}");
    }
}

#[test]
fn apple_spec_carries_target_and_sdk_and_keeps_lld_link_only() {
    let spec = apple_spec(
        TargetTriple::AARCH64_APPLE_DARWIN,
        Path::new("/sdk/MacOSX14.5.sdk"),
    );
    assert!(spec
        .common
        .contains(&"--target=arm64-apple-darwin".to_string()));
    let at = spec.common.iter().position(|a| a == "-isysroot").unwrap();
    assert_eq!(spec.common[at + 1], "/sdk/MacOSX14.5.sdk");
    assert!(!spec.common.iter().any(|a| a.contains("fuse-ld")));
    assert_eq!(spec.config_lines, vec!["-fuse-ld=lld".to_string()]);
    assert_eq!(spec.cxx_extra, vec!["-stdlib=libc++".to_string()]);
}

#[test]
fn msvc_spec_lists_existing_sdk_dirs_only() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let xwin = tmp.path();
    for dir in [
        "crt/include",
        "sdk/include/ucrt",
        "crt/lib/arm64",
        "sdk/lib/um/arm64",
    ] {
        std::fs::create_dir_all(xwin.join(dir)).unwrap();
    }
    let spec = msvc_spec(
        TargetTriple::AARCH64_PC_WINDOWS_MSVC,
        &crate::core::BundleLocation::WritableManaged(xwin.to_path_buf()),
        Path::new("/llvm/lib/clang/21"),
    )
    .unwrap();
    assert!(spec
        .common
        .contains(&"--target=aarch64-pc-windows-msvc".to_string()));
    let isystems = spec.common.iter().filter(|a| *a == "-isystem").count();
    assert_eq!(isystems, 3, "{:?}", spec.common);
    assert!(!spec.common.iter().any(|a| a.contains("winrt")));
    let libs: Vec<_> = spec
        .config_lines
        .iter()
        .filter(|l| l.trim_start_matches('"').starts_with("-L"))
        .collect();
    assert_eq!(libs.len(), 2, "{:?}", spec.config_lines);
    assert!(spec.config_lines.contains(&"-fuse-ld=lld".to_string()));
}

#[test]
fn unix_driver_execs_absolute_clang_then_flags_then_caller_args() {
    if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
        return;
    }
    let body = render_driver(
        Path::new("/llvm/bin/clang"),
        &["--target=x".to_string(), "it's".to_string()],
    )
    .unwrap();
    assert!(body.starts_with("#!/bin/sh\n"));
    assert!(body.ends_with("exec '/llvm/bin/clang' '--target=x' 'it'\\''s' \"$@\"\n"));
}

#[test]
fn drivers_are_content_addressed_and_idempotent() {
    if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
        return;
    }
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = SoldrPaths::with_root(tmp.path().join("root"));
    let bin = tmp.path().join("llvm");
    std::fs::create_dir_all(&bin).unwrap();
    for tool in ["clang", "clang++"] {
        std::fs::write(bin.join(tool), "").unwrap();
    }
    let spec = apple_spec(TargetTriple::X86_64_APPLE_DARWIN, Path::new("/sdk"));
    let (cc, cxx) = write_drivers(&paths, TargetTriple::X86_64_APPLE_DARWIN, &bin, &spec).unwrap();
    assert_eq!(
        write_drivers(&paths, TargetTriple::X86_64_APPLE_DARWIN, &bin, &spec).unwrap(),
        (cc.clone(), cxx.clone())
    );
    let cc_body = std::fs::read_to_string(&cc).unwrap();
    let cxx_body = std::fs::read_to_string(&cxx).unwrap();
    assert!(cc_body.contains("--target=x86_64-apple-darwin"));
    assert!(cc_body.contains("--config="));
    assert!(!cc_body.contains("-stdlib=libc++"));
    assert!(cxx_body.contains("-stdlib=libc++"));
    let other = apple_spec(TargetTriple::X86_64_APPLE_DARWIN, Path::new("/other-sdk"));
    let (cc2, _) = write_drivers(&paths, TargetTriple::X86_64_APPLE_DARWIN, &bin, &other).unwrap();
    assert_ne!(cc, cc2, "a different SDK must be a different driver path");
}

#[test]
fn drivers_sit_beside_the_llvm_binutils_cmake_needs() {
    // soldr#3806: without llvm-ranlib beside the driver, CMake used the host
    // GNU ranlib and corrupted a Mach-O static archive.
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = SoldrPaths::with_root(tmp.path().join("root"));
    let bin = tmp.path().join("llvm");
    std::fs::create_dir_all(&bin).unwrap();
    let native = crate::platform::executable::name::native;
    for tool in ["clang", "clang++", "llvm-ranlib", "llvm-rc"] {
        std::fs::write(bin.join(native(tool)), tool).unwrap();
    }
    let spec = apple_spec(TargetTriple::AARCH64_APPLE_DARWIN, Path::new("/sdk"));
    let (cc, _) = write_drivers(&paths, TargetTriple::AARCH64_APPLE_DARWIN, &bin, &spec).unwrap();
    let dir = cc.parent().unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.join(native("llvm-ranlib"))).unwrap(),
        "llvm-ranlib"
    );
    assert!(dir.join(native("llvm-rc")).is_file());
    assert!(
        !dir.join(native("llvm-ar")).exists(),
        "absent tools are skipped"
    );
}

#[test]
fn msvc_objects_name_the_crt_and_link_only_flags_stay_in_the_config() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let spec = msvc_spec(
        TargetTriple::X86_64_PC_WINDOWS_MSVC,
        &crate::core::BundleLocation::WritableManaged(tmp.path().to_path_buf()),
        Path::new("/llvm/lib/clang/21"),
    )
    .unwrap();
    assert!(spec.common.contains(&"-fms-runtime-lib=dll".to_string()));
    assert!(!spec.common.iter().any(|arg| arg.contains("vfsoverlay")));
    assert!(!spec.common.iter().any(|arg| arg.contains("fuse-ld")));
}

#[test]
fn msvc_defaultlib_case_overlay_reaches_both_drivers_and_direct_linker() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let libs = tmp.path().join("crt/lib/x86_64");
    std::fs::create_dir_all(&libs).unwrap();
    std::fs::write(libs.join("msvcrt.lib"), "archive").unwrap();
    std::fs::write(libs.join("oldnames.lib"), "archive").unwrap();
    let spec = msvc_spec(
        TargetTriple::X86_64_PC_WINDOWS_MSVC,
        &crate::core::BundleLocation::WritableManaged(tmp.path().to_path_buf()),
        tmp.path(),
    )
    .unwrap();
    let cl = spec.cl.unwrap();
    for args in [&spec.config_lines, &cl.config_lines, &cl.linker_args] {
        assert!(
            args.iter().any(|arg| arg.contains("/vfsoverlay:")),
            "{args:?}"
        );
    }
}

#[test]
fn msvc_driver_switches_to_real_cl_arguments_and_publishes_clang_cl() {
    if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
        return;
    }
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = SoldrPaths::with_root(tmp.path().join("root"));
    let bin = tmp.path().join("llvm/bin");
    let xwin = tmp.path().join("sdk with spaces");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(xwin.join("crt/include")).unwrap();
    std::fs::create_dir_all(xwin.join("crt/lib/x86_64")).unwrap();
    for tool in ["clang", "clang++", "lld-link"] {
        let path = bin.join(tool);
        std::fs::write(&path, "#!/bin/sh\nprintf '%s\\n' \"$@\"\n").unwrap();
        crate::platform::fs::permissions::make_executable(&path).unwrap();
    }
    let spec = msvc_spec(
        TargetTriple::X86_64_PC_WINDOWS_MSVC,
        &crate::core::BundleLocation::WritableManaged(xwin.clone()),
        Path::new("/llvm/lib/clang/21"),
    )
    .unwrap();
    let (cc, _) = write_drivers(&paths, TargetTriple::X86_64_PC_WINDOWS_MSVC, &bin, &spec).unwrap();
    let mut command = std::process::Command::new(&cc);
    command.args(["--driver-mode=cl", "/c", "probe.c", "/Foprobe.obj"]);
    let output = soldr_core::test_util::output_staged(&mut command).unwrap();
    assert!(output.status.success());
    let args = String::from_utf8(output.stdout).unwrap();
    assert!(args.contains("/imsvc"), "{args}");
    assert!(!args.contains("-isystem"), "{args}");
    assert!(!args.contains("-fms-runtime-lib"), "{args}");
    assert!(cc
        .parent()
        .unwrap()
        .join("x86_64-pc-windows-msvc-clang-cl")
        .is_file());
    let mut linker_cmd = std::process::Command::new(cc.parent().unwrap().join("lld-link"));
    linker_cmd.args(["/dll", "probe.obj"]);
    let linker = soldr_core::test_util::output_staged(&mut linker_cmd).unwrap();
    assert!(linker.status.success());
    let linker_args = String::from_utf8(linker.stdout).unwrap();
    assert!(linker_args.contains("/LIBPATH:"));
    assert!(linker_args.contains("lib/windows/clang_rt.builtins-x86_64.lib"));
    assert!(linker_args.contains("probe.obj"));
    // soldr#5291: lld takes a symbol from the first archive that has it. The
    // builtins must come after the caller's inputs, or their members clash
    // with the compiler-rt objects of a whole Rust staticlib.
    let position = |needle: &str| linker_args.lines().position(|arg| arg.ends_with(needle));
    assert!(
        position("clang_rt.builtins-x86_64.lib") > position("probe.obj"),
        "{linker_args}"
    );
    assert!(position("crt/lib/x86_64") < position("probe.obj"));
}

#[test]
fn msvc_resource_headers_precede_sdk_in_both_modes_and_keep_overlay() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let sdk = tmp.path().join("SDK with spaces");
    std::fs::create_dir_all(sdk.join("crt/include")).unwrap();
    std::fs::write(sdk.join("crt/include/intrin.h"), "#pragma once\n").unwrap();
    std::fs::create_dir_all(sdk.join("crt/lib/x86_64")).unwrap();
    let resource = Path::new("/LLVM with spaces/lib/clang/21");
    let spec = msvc_spec(
        TargetTriple::X86_64_PC_WINDOWS_MSVC,
        &crate::core::BundleLocation::WritableManaged(sdk.clone()),
        resource,
    )
    .unwrap();
    let at = spec.common.iter().position(|a| a == "-isystem").unwrap();
    assert_eq!(
        spec.common[at + 1],
        resource.join("include").display().to_string()
    );
    let cl = spec.cl.as_ref().unwrap();
    let includes: Vec<_> = cl
        .common
        .iter()
        .filter(|a| a.starts_with("/imsvc"))
        .collect();
    assert_eq!(
        includes[0],
        &format!("/imsvc{}", resource.join("include").display())
    );
    assert_eq!(
        includes[1],
        &format!("/imsvc{}", sdk.join("crt/include").display())
    );
    assert!(cl
        .config_lines
        .iter()
        .any(|a| a.contains("-Xclang -ivfsoverlay -Xclang")));
    assert!(cl.config_lines.iter().any(|a| a == "$-Xlinker"));
    assert!(cl
        .config_lines
        .iter()
        .any(|a| a.starts_with("\"$/LIBPATH:")));
    // soldr#5291: `-rtlib=compiler-rt` makes clang itself place the builtins
    // before the inputs. The explicit `$` entry, which clang keeps last, is
    // the only copy.
    for lines in [&spec.config_lines, &cl.config_lines] {
        assert!(!lines.iter().any(|a| a.contains("rtlib=")), "{lines:?}");
        assert_eq!(
            lines
                .iter()
                .filter(|a| a.starts_with("\"$") && a.contains("clang_rt.builtins-x86_64.lib"))
                .count(),
            1,
            "{lines:?}"
        );
    }
    assert!(!cl.common.iter().any(|a| a == "-isystem"));
    assert!(!cl.config_lines.iter().any(|a| a.starts_with("-L")));
    let policy: serde_json::Value =
        serde_json::from_str(&msvc_runtime_policy("x86_64-pc-windows-msvc")).unwrap();
    assert_eq!(policy["vc_runtime"], "hosted-runner-System32");
    assert_eq!(
        policy["redistributed_microsoft_dlls"],
        serde_json::json!([])
    );
}

/// Refs #4167: the CL parser counts even forwarded linker inputs before /Fo.
/// A real driver plan catches this without downloading an SDK or linking.
#[test]
fn real_clang_cl_config_keeps_libpaths_out_of_compile_only_inputs() {
    // A host compiler wrapper (notably Nix cc-wrapper) can inject GNU flags
    // independently of Soldr. Exercise the managed, unwrapped LLVM executable.
    let clang = crate::core::EnvKey::SoldrTestClang
        .get_os()
        .map(PathBuf::from);
    let Some(clang) = clang else {
        eprintln!("skip: set SOLDR_TEST_CLANG to the managed, unwrapped Clang 21+ executable");
        return;
    };
    let version = std::process::Command::new(&clang)
        .arg("--version")
        .output()
        .unwrap();
    let version = String::from_utf8_lossy(&version.stdout);
    let major = version
        .split("clang version ")
        .nth(1)
        .and_then(|s| s.split('.').next())
        .and_then(|s| s.parse::<u32>().ok());
    if major.is_none_or(|v| v < 21) {
        eprintln!("skip: real CL parser regression needs Clang 21+, found {version}");
        return;
    }
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let sdk = temp.path().join("SDK with spaces");
    std::fs::create_dir_all(sdk.join("crt/lib/x86_64")).unwrap();
    let spec = msvc_spec(
        TargetTriple::X86_64_PC_WINDOWS_MSVC,
        &crate::core::BundleLocation::WritableManaged(sdk.clone()),
        temp.path(),
    )
    .unwrap();
    let cl = spec.cl.unwrap();
    let config = temp.path().join("cl.cfg");
    std::fs::write(&config, cl.config_lines.join("\n")).unwrap();
    let mut args = cl.common;
    args.push(format!("--config={}", config.display()));
    let suffix = crate::platform::executable::name::script_suffix();
    let driver = temp.path().join(format!("clang-cl{suffix}"));
    crate::linker_shim::write_content_addressed_shim(
        &driver,
        &render_msvc_driver(&clang, &spec.common, &args).unwrap(),
    )
    .unwrap();
    let input = temp.path().join("probe.c");
    std::fs::write(&input, "int probe(void) { return 42; }\n").unwrap();
    let mut compile_cmd = std::process::Command::new(&driver);
    compile_cmd.args(["-###", "/c", "/Foprobe.obj"]).arg(&input);
    let compile = soldr_core::test_util::output_staged(&mut compile_cmd).unwrap();
    assert!(
        compile.status.success(),
        "{}",
        String::from_utf8_lossy(&compile.stderr)
    );
    let mut link_cmd = std::process::Command::new(&driver);
    link_cmd
        .args(["-###", "/LD", "/clang:-nostdlib"])
        .arg(input);
    let link = soldr_core::test_util::output_staged(&mut link_cmd).unwrap();
    assert!(
        link.status.success(),
        "{}",
        String::from_utf8_lossy(&link.stderr)
    );
    assert!(String::from_utf8_lossy(&link.stderr).contains(&format!(
        "/LIBPATH:{}",
        sdk.join("crt/lib/x86_64").display()
    )));
    assert!(
        String::from_utf8_lossy(&link.stderr).contains("lib/windows/clang_rt.builtins-x86_64.lib")
    );
}

// soldr#4185: a driver directory left without `.complete` (killed writer,
// partial cache restore) must be replaced, not fail every later build.
#[test]
fn incomplete_driver_dir_is_replaced() {
    if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
        return;
    }
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = SoldrPaths::with_root(tmp.path().join("root"));
    let bin = tmp.path().join("llvm");
    std::fs::create_dir_all(&bin).unwrap();
    for tool in ["clang", "clang++"] {
        std::fs::write(bin.join(tool), "").unwrap();
    }
    let spec = apple_spec(TargetTriple::X86_64_APPLE_DARWIN, Path::new("/sdk"));
    let (cc, cxx) = write_drivers(&paths, TargetTriple::X86_64_APPLE_DARWIN, &bin, &spec).unwrap();
    let dir = cc.parent().unwrap();
    std::fs::remove_file(dir.join(".complete")).unwrap();
    std::fs::write(dir.join("leftover"), "partial").unwrap();
    assert_eq!(
        write_drivers(&paths, TargetTriple::X86_64_APPLE_DARWIN, &bin, &spec).unwrap(),
        (cc.clone(), cxx)
    );
    assert!(dir.join(".complete").is_file());
    assert!(!dir.join("leftover").exists());
    assert!(cc.is_file());
}

// Regression: the v0.9.67 release ran `soldr --no-cache build
// --target x86_64-pc-windows-msvc` under a setup-soldr-exported CC_<t> naming
// setup's cc-driver. The inner build kept that driver (its own SDK root baked in)
// next to CFLAGS_<t> for a different root, and ring's <stdint.h> lost int32_t.
#[test]
fn msvc_compiler_env_replaces_another_roots_cc_driver() {
    let ours = Path::new(
        "/opt/forge-cache/zccache/soldr-host-ci/bin/cc-driver/v2/x86_64-pc-windows-msvc/4a05/x86_64-pc-windows-msvc-clang-cl",
    );
    let setup = "/opt/forge/soldr/linux-x64-u1001/setup-soldr-soldr/bin/cc-driver/v2/x86_64-pc-windows-msvc/71de/x86_64-pc-windows-msvc-clang-cl";
    let env = msvc_compiler_env("x86_64-pc-windows-msvc", ours, |name| {
        matches!(
            name,
            "CC_x86_64_pc_windows_msvc"
                | "CXX_x86_64_pc_windows_msvc"
                | "CC_x86_64-pc-windows-msvc"
        )
        .then(|| setup.into())
    });
    let ours_s = ours.to_string_lossy().into_owned();
    for key in [
        "CC_x86_64_pc_windows_msvc",
        "CXX_x86_64_pc_windows_msvc",
        "CC_x86_64-pc-windows-msvc",
    ] {
        assert!(
            env.contains(&(key.to_string(), ours_s.clone())),
            "{key} must point at this root's driver: {env:?}"
        );
    }
    assert!(env.iter().all(|(_, value)| value == &ours_s), "{env:?}");
}

#[test]
fn msvc_compiler_env_keeps_explicit_and_own_compilers() {
    let ours = Path::new(
        "/root/bin/cc-driver/v2/x86_64-pc-windows-msvc/abcd/x86_64-pc-windows-msvc-clang-cl",
    );
    for inherited in [
        "/usr/bin/clang-cl".to_string(),
        "/opt/llvm/cc-driver/latest/clang-cl".to_string(),
        ours.to_string_lossy().into_owned(),
    ] {
        let env = msvc_compiler_env("x86_64-pc-windows-msvc", ours, |name| {
            (name == "CC_x86_64-pc-windows-msvc").then(|| inherited.clone().into())
        });
        assert!(
            !env.iter().any(|(name, _)| name.starts_with("CC_")),
            "explicit CC {inherited} must be inherited: {env:?}"
        );
        assert!(env
            .iter()
            .any(|(name, _)| name == "CXX_x86_64_pc_windows_msvc"));
    }
    let unset = msvc_compiler_env("x86_64-pc-windows-msvc", ours, |_| None);
    assert_eq!(unset.len(), 2, "{unset:?}");
}

#[test]
fn cross_mount_exdev_cc_driver_binutils_use_symlinks_under_5_mib_and_execute() {
    if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
        return;
    }
    struct ExdevSiblingOps {
        copies: std::sync::atomic::AtomicUsize,
    }
    impl SiblingLinkOps for ExdevSiblingOps {
        fn hard_link(&self, _: &Path, _: &Path) -> std::io::Result<()> {
            Err(std::io::Error::from_raw_os_error(18))
        }
        fn symlink(&self, target: &str, dest: &Path) -> std::io::Result<()> {
            crate::platform::fs::links::create(target, dest, false)
        }
        fn copy(&self, source: &Path, dest: &Path) -> std::io::Result<u64> {
            self.copies
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            std::fs::copy(source, dest)
        }
    }

    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let lower_llvm_bin = tmp.path().join("ro-lower-llvm/bin");
    let driver_dir = tmp.path().join("bin/cc-driver/v2/target/hash");
    std::fs::create_dir_all(&lower_llvm_bin).unwrap();
    std::fs::create_dir_all(&driver_dir).unwrap();

    // 9 tools x 1 MiB each = 9 MiB if copied (> 5 MiB ceiling).
    for tool in SIBLING_TOOLS {
        let p = lower_llvm_bin.join(tool);
        let mut payload = b"#!/bin/sh\nprintf 'BINUTIL=%s ARGS=%s\\n' \"$0\" \"$*\"\n#".to_vec();
        payload.resize(1024 * 1024, b'b');
        payload.push(b'\n');
        std::fs::write(&p, &payload).unwrap();
        crate::platform::fs::permissions::make_executable(&p).unwrap();
    }

    let ops = ExdevSiblingOps {
        copies: std::sync::atomic::AtomicUsize::new(0),
    };
    link_sibling_tools_with_ops(&ops, &lower_llvm_bin, &driver_dir).unwrap();
    assert_eq!(
        ops.copies.load(std::sync::atomic::Ordering::Relaxed),
        0,
        "EXDEV on Unix must symlink LLVM binutils without byte-copying"
    );

    let regular_bytes: u64 = std::fs::read_dir(&driver_dir)
        .unwrap()
        .flatten()
        .filter_map(|e| std::fs::symlink_metadata(e.path()).ok())
        .filter(|m| m.is_file())
        .map(|m| m.len())
        .sum();
    assert!(
        regular_bytes < 5 * 1024 * 1024,
        "bin/cc-driver must stay under 5 MiB across EXDEV, got {regular_bytes} bytes"
    );

    let ar = driver_dir.join("llvm-ar");
    assert!(
        crate::platform::fs::links::is_link_or_reparse(&std::fs::symlink_metadata(&ar).unwrap()),
        "llvm-ar should be a symlink into the lower LLVM dir"
    );
    let mut ar_cmd = std::process::Command::new(&ar);
    ar_cmd.args(["rcs", "libdemo.a"]);
    let out = soldr_core::test_util::output_staged(&mut ar_cmd).expect("execute symlinked llvm-ar");
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("ARGS=rcs libdemo.a"), "{stdout}");
}
