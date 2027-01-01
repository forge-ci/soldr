use super::*;

#[test]
fn fuse_accepts_lld_and_every_soldr_linker_value_case_insensitively() {
    for (input, fuse) in [
        ("lld", Fuse::Lld),
        ("LLD", Fuse::Lld),
        ("default", Fuse::Lld),
        ("ld", Fuse::GnuLd),
        ("RELD", Fuse::Reld),
        ("reld", Fuse::Reld),
        ("fast", Fuse::Reld),
        ("Mold", Fuse::Mold),
        ("rust-lld", Fuse::RustLld),
    ] {
        assert_eq!(parse_fuse(Some(input)).unwrap(), fuse, "{input}");
    }
    assert!(parse_fuse(Some("gold")).is_err());
}

#[test]
fn families_cover_the_supported_targets() {
    assert_eq!(
        family(TargetTriple::X86_64_UNKNOWN_LINUX_GNU),
        Some(Family::LinuxGnu)
    );
    assert_eq!(
        family(TargetTriple::AARCH64_UNKNOWN_LINUX_MUSL),
        Some(Family::LinuxMusl)
    );
    assert_eq!(
        family(TargetTriple::AARCH64_APPLE_DARWIN),
        Some(Family::Darwin)
    );
    assert_eq!(
        family(TargetTriple::X86_64_PC_WINDOWS_GNU),
        Some(Family::WindowsGnu)
    );
    assert_eq!(
        family(TargetTriple::AARCH64_PC_WINDOWS_MSVC),
        Some(Family::WindowsMsvc)
    );
    assert_eq!(family(TargetTriple::AARCH64_PC_WINDOWS_GNU), None);
}

#[test]
fn the_wrong_verb_names_the_right_one() {
    let err = check_dialect(
        Dialect::Gnu,
        Family::WindowsMsvc,
        "win-x64",
        TargetTriple::X86_64_PC_WINDOWS_MSVC,
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("use `soldr link --target win-x64`"), "{err}");

    let err = check_dialect(
        Dialect::Msvc,
        Family::Darwin,
        "mac-arm64",
        TargetTriple::AARCH64_APPLE_DARWIN,
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("use `soldr ld --target mac-arm64`"), "{err}");

    for (family, target) in [
        (Family::LinuxGnu, TargetTriple::X86_64_UNKNOWN_LINUX_GNU),
        (Family::LinuxMusl, TargetTriple::X86_64_UNKNOWN_LINUX_MUSL),
        (Family::Darwin, TargetTriple::X86_64_APPLE_DARWIN),
        (Family::WindowsGnu, TargetTriple::X86_64_PC_WINDOWS_GNU),
    ] {
        assert!(check_dialect(Dialect::Gnu, family, "t", target).is_ok());
    }
    assert!(check_dialect(
        Dialect::Msvc,
        Family::WindowsMsvc,
        "t",
        TargetTriple::X86_64_PC_WINDOWS_MSVC
    )
    .is_ok());
}

#[test]
fn reld_and_mold_are_elf_only_and_say_what_is_supported() {
    for (family, target) in [
        (Family::LinuxGnu, TargetTriple::X86_64_UNKNOWN_LINUX_GNU),
        (Family::LinuxMusl, TargetTriple::X86_64_UNKNOWN_LINUX_MUSL),
    ] {
        assert!(check_fuse("ld", family, Fuse::Reld, target).is_ok());
        assert!(check_fuse("ld", family, Fuse::Mold, target).is_ok());
        assert!(check_fuse("ld", family, Fuse::GnuLd, target).is_ok());
    }
    let err = check_fuse(
        "ld",
        Family::Darwin,
        Fuse::Reld,
        TargetTriple::X86_64_APPLE_DARWIN,
    )
    .unwrap_err()
    .to_string();
    assert!(
        err.contains("--fuse=reld cannot link `x86_64-apple-darwin`"),
        "{err}"
    );
    assert!(err.contains("lld, rust-lld"), "{err}");
    assert!(check_fuse(
        "link",
        Family::WindowsMsvc,
        Fuse::GnuLd,
        TargetTriple::X86_64_PC_WINDOWS_MSVC
    )
    .is_err());
    assert!(check_fuse(
        "ld",
        Family::WindowsGnu,
        Fuse::GnuLd,
        TargetTriple::X86_64_PC_WINDOWS_GNU
    )
    .is_ok());
    for (family, target) in [
        (Family::LinuxGnu, TargetTriple::X86_64_UNKNOWN_LINUX_GNU),
        (Family::LinuxMusl, TargetTriple::X86_64_UNKNOWN_LINUX_MUSL),
        (Family::Darwin, TargetTriple::X86_64_APPLE_DARWIN),
        (Family::WindowsGnu, TargetTriple::X86_64_PC_WINDOWS_GNU),
        (Family::WindowsMsvc, TargetTriple::X86_64_PC_WINDOWS_MSVC),
    ] {
        assert!(check_fuse("ld", family, Fuse::Lld, target).is_ok());
    }
}

#[test]
fn darwin_link_args_name_arch_platform_and_sdk() {
    let args = darwin_link_args(TargetTriple::AARCH64_APPLE_DARWIN, Path::new("/sdk"));
    assert_eq!(&args[..2], ["-arch", "arm64"]);
    assert_eq!(&args[2..4], ["-platform_version", "macos"]);
    assert_eq!(&args[6..], ["-syslibroot", "/sdk"]);
    let x64 = darwin_link_args(TargetTriple::X86_64_APPLE_DARWIN, Path::new("/sdk"));
    assert_eq!(x64[1], "x86_64");
}

#[test]
fn msvc_link_args_set_machine_and_libpaths() {
    let args = msvc_link_args(
        TargetTriple::AARCH64_PC_WINDOWS_MSVC,
        &[PathBuf::from("/x/crt/lib/arm64")],
    );
    assert_eq!(args, ["/MACHINE:ARM64", "/LIBPATH:/x/crt/lib/arm64"]);
    let x64 = msvc_link_args(TargetTriple::X86_64_PC_WINDOWS_MSVC, &[]);
    assert_eq!(x64, ["/MACHINE:X64"]);
}

#[test]
fn elf_search_args_only_name_existing_sysroot_dirs() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    std::fs::create_dir_all(tmp.path().join("usr/lib")).unwrap();
    let args = elf_search_args(tmp.path());
    assert_eq!(args[0], format!("--sysroot={}", tmp.path().display()));
    assert_eq!(
        &args[1..],
        [format!("-L{}", tmp.path().join("usr/lib").display())]
    );
}

/// soldr#4281: `soldr link --fuse reld` links MSVC through `reld-link`.
#[test]
fn reld_links_msvc_and_is_listed_as_supported() {
    assert!(check_fuse(
        "link",
        Family::WindowsMsvc,
        Fuse::Reld,
        TargetTriple::X86_64_PC_WINDOWS_MSVC,
    )
    .is_ok());
    let err = check_fuse(
        "link",
        Family::WindowsMsvc,
        Fuse::Mold,
        TargetTriple::X86_64_PC_WINDOWS_MSVC,
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("lld, reld, rust-lld"), "{err}");
    let suffix = std::env::consts::EXE_SUFFIX;
    let reld = PathBuf::from(format!("/bin/reld-glibc-0.2.3/reld{suffix}"));
    assert_eq!(
        reld_link_beside(&reld),
        PathBuf::from(format!("/bin/reld-glibc-0.2.3/reld-link{suffix}"))
    );
}

/// The printed `soldr link` shim keeps what `tail` holds behind the caller's
/// inputs: the MSVC x64 compiler-rt builtins (soldr#5291).
#[test]
fn linker_shim_puts_the_tail_behind_the_callers_arguments() {
    if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
        return;
    }
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let program = tmp.path().join("lld-link");
    std::fs::write(&program, "#!/bin/sh\nprintf '%s\\n' \"$@\"\n").unwrap();
    crate::platform::fs::permissions::make_executable(&program).unwrap();
    let builtins = "/res with spaces/clang_rt.builtins-x86_64.lib";
    let linker = PreparedLinker {
        program,
        args: vec!["/MACHINE:X64".into()],
        tail: vec![builtins.into()],
        sysroot: None,
    };
    let paths = SoldrPaths::with_root(tmp.path().join("root"));
    let shim = write_linker_shim(
        &paths,
        TargetTriple::X86_64_PC_WINDOWS_MSVC,
        "link",
        &linker,
    )
    .unwrap();
    let output = std::process::Command::new(shim)
        .args(["a b.obj", "/wholearchive:rust.lib"])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .collect::<Vec<_>>(),
        [
            "/MACHINE:X64",
            "a b.obj",
            "/wholearchive:rust.lib",
            builtins
        ]
    );
}
