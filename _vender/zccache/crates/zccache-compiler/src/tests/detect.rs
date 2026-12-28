//! `detect_family` + `supports_depfile` for clang/gcc/msvc/emcc.

use super::super::{
    detect_family, is_msvc_cl, parse_invocation, CompilerDriver, CompilerFamily, CompilerIdentity,
    ParsedInvocation,
};

#[test]
fn detect_clang_family() {
    assert_eq!(detect_family("clang++"), CompilerFamily::Clang);
    assert_eq!(detect_family("/usr/bin/clang"), CompilerFamily::Clang);
    assert_eq!(detect_family("gcc"), CompilerFamily::Gcc);
    assert_eq!(detect_family("g++"), CompilerFamily::Gcc);
}

#[test]
fn detect_bare_cc_falls_through_to_gcc() {
    // Issue #391: the `zccache cc` subcommand routes invocations through
    // the existing wrap path, which relies on `detect_family("cc")` to
    // classify bare `cc` as a Gcc-style frontend. cc-rs build scripts
    // (libsqlite3-sys etc.) spawn whatever `$CC` points to, often the
    // platform's `cc` symlink — we must classify it.
    assert_eq!(detect_family("cc"), CompilerFamily::Gcc);
    assert_eq!(detect_family("/usr/bin/cc"), CompilerFamily::Gcc);
    assert_eq!(detect_family("cc.exe"), CompilerFamily::Gcc);
}

#[test]
fn detect_emcc_family() {
    assert_eq!(detect_family("emcc"), CompilerFamily::Clang);
    assert_eq!(detect_family("em++"), CompilerFamily::Clang);
    assert_eq!(detect_family("/usr/bin/emcc"), CompilerFamily::Clang);
    assert_eq!(detect_family("emcc.exe"), CompilerFamily::Clang);
    // emcc supports -MD -MF (same as clang)
    assert!(CompilerFamily::Clang.supports_depfile());
}

#[test]
fn detect_msvc_family() {
    assert_eq!(detect_family("cl"), CompilerFamily::Msvc);
    assert_eq!(detect_family("C:\\MSVC\\cl"), CompilerFamily::Msvc);
}

#[test]
fn detect_msvc_case_insensitive() {
    // MSVC cl.exe is commonly invoked in uppercase on Windows.
    // Bug: detect_family used case-sensitive `name == "cl"`, so
    // CL.EXE was misclassified as Gcc.
    assert_eq!(detect_family("CL"), CompilerFamily::Msvc);
    assert_eq!(detect_family("CL.EXE"), CompilerFamily::Msvc);
    assert_eq!(detect_family("Cl.exe"), CompilerFamily::Msvc);
    assert_eq!(detect_family("C:\\MSVC\\CL.EXE"), CompilerFamily::Msvc);
    assert_eq!(
        detect_family("C:\\Program Files\\MSVC\\cl.EXE"),
        CompilerFamily::Msvc
    );
}

#[test]
fn gcc_supports_depfile() {
    assert!(CompilerFamily::Gcc.supports_depfile());
}

#[test]
fn clang_supports_depfile() {
    assert!(CompilerFamily::Clang.supports_depfile());
}

#[test]
fn msvc_no_depfile() {
    assert!(!CompilerFamily::Msvc.supports_depfile());
}

// --- Issue #1530: cl.exe vs clang-cl for system-include discovery ---------

#[test]
fn is_msvc_cl_matches_only_microsofts_driver() {
    for compiler in [
        "cl",
        "cl.exe",
        "CL.EXE",
        "Cl.exe",
        r"C:\Program Files\MSVC\bin\cl.EXE",
        "/mnt/c/MSVC/cl",
    ] {
        assert!(is_msvc_cl(compiler), "expected cl.exe: {compiler}");
    }
}

#[test]
fn is_msvc_cl_excludes_clang_cl_and_others() {
    // clang-cl parses MSVC syntax (family Msvc) but is a clang driver: it
    // answers the `-v -E` include probe, so it must keep using it.
    for compiler in [
        "clang-cl",
        "clang-cl.exe",
        r"C:\LLVM\bin\clang-cl.exe",
        "clang-cl-17",
        "x86_64-pc-windows-msvc-clang-cl",
        "gcc",
        "clang",
        "cl-wrapper",
        "mycl.exe",
    ] {
        assert!(!is_msvc_cl(compiler), "expected not cl.exe: {compiler}");
    }
}

// --- soldr#5345: target-prefixed clang-cl wrappers ------------------------

#[test]
fn detect_target_prefixed_clang_cl_is_msvc_and_disables_depfile() {
    for compiler in [
        "clang-cl",
        "foo-clang-cl",
        "x86_64-pc-windows-msvc-clang-cl",
        "aarch64-pc-windows-msvc-clang-cl",
        "x86_64-pc-windows-msvc-clang-cl-19.exe",
        "x86_64-pc-windows-msvc-clang-cl.EXE",
        "/home/runner/.soldr/bin/x86_64-pc-windows-msvc-clang-cl",
        r"C:\soldr\bin\aarch64-pc-windows-msvc-clang-cl-21.exe",
    ] {
        let family = detect_family(compiler);
        assert_eq!(
            family,
            CompilerFamily::Msvc,
            "expected Msvc (clang-cl) for {compiler}, got {family:?}"
        );
        assert!(
            !family.supports_depfile(),
            "{compiler} must not inject GCC -MF depfile flags"
        );
        assert!(
            !is_msvc_cl(compiler),
            "{compiler} is clang-cl, not Microsoft cl.exe"
        );
    }

    // Regular target-prefixed clang / clang++ stay Clang (not Msvc).
    for compiler in [
        "x86_64-pc-windows-msvc-clang",
        "x86_64-pc-windows-msvc-clang++",
        "x86_64-unknown-linux-gnu-clang-19",
    ] {
        assert_eq!(
            detect_family(compiler),
            CompilerFamily::Clang,
            "expected Clang for {compiler}"
        );
    }
}

#[test]
fn compiler_identity_parses_target_driver_and_version_suffix() {
    assert_eq!(
        CompilerIdentity::parse("x86_64-pc-windows-msvc-clang-cl"),
        CompilerIdentity {
            target_prefix: Some("x86_64-pc-windows-msvc".to_string()),
            driver: CompilerDriver::ClangCl,
            version_suffix: None,
        }
    );
    assert_eq!(
        CompilerIdentity::parse(r"C:\tools\x86_64-pc-windows-msvc-clang-cl-19.exe"),
        CompilerIdentity {
            target_prefix: Some("x86_64-pc-windows-msvc".to_string()),
            driver: CompilerDriver::ClangCl,
            version_suffix: Some("19".to_string()),
        }
    );
    assert_eq!(
        CompilerIdentity::parse("aarch64-pc-windows-msvc-clang-cl-21.1"),
        CompilerIdentity {
            target_prefix: Some("aarch64-pc-windows-msvc".to_string()),
            driver: CompilerDriver::ClangCl,
            version_suffix: Some("21.1".to_string()),
        }
    );
    assert_eq!(
        CompilerIdentity::parse("clang-cl-17.exe"),
        CompilerIdentity {
            target_prefix: None,
            driver: CompilerDriver::ClangCl,
            version_suffix: Some("17".to_string()),
        }
    );
    assert_eq!(
        CompilerIdentity::parse("/usr/bin/x86_64-linux-gnu-gcc-14"),
        CompilerIdentity {
            target_prefix: Some("x86_64-linux-gnu".to_string()),
            driver: CompilerDriver::Gcc,
            version_suffix: Some("14".to_string()),
        }
    );
}

#[test]
fn parse_invocation_treats_target_prefixed_clang_cl_cpp_as_msvc() {
    // Exact reproduction from soldr#5345:
    // zccache-soldr x86_64-pc-windows-msvc-clang-cl /nologo /O2 -c /Foz.obj -- z.cpp
    let args: Vec<String> = ["/nologo", "/O2", "-c", "/Foz.obj", "--", "z.cpp"]
        .into_iter()
        .map(String::from)
        .collect();
    let parsed = parse_invocation(
        "/home/runner/.soldr/bin/x86_64-pc-windows-msvc-clang-cl",
        &args,
    );
    match parsed {
        ParsedInvocation::Cacheable(c) => {
            assert_eq!(c.family, CompilerFamily::Msvc);
            assert!(!c.family.supports_depfile());
            assert_eq!(c.source_file.as_os_str(), "z.cpp");
            assert_eq!(c.output_file.as_os_str(), "z.obj");
        }
        other => {
            panic!("expected Cacheable MSVC invocation for target-prefixed clang-cl, got {other:?}")
        }
    }
}
