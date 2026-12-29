//! Tests for `host_tool_link` (soldr#3801): which links are rewritten to
//! the system `cc`, what is stripped from them, and fetch-state independence.

use super::*;
use crate::core::SoldrPaths;
use std::time::Duration;

const SHIM: &str = "clang-0123456789abcdef0123";
const CC: &str = "/run/current-system/sw/bin/cc";
/// A host where rustc never emits `-fuse-ld=lld` itself.
const OTHER_HOST: &str = "aarch64-unknown-linux-gnu";
const X86_LINUX: &str = "x86_64-unknown-linux-gnu";

fn args(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| (*s).to_string()).collect()
}

fn cc() -> Option<PathBuf> {
    Some(PathBuf::from(CC))
}

fn unit(name: &str, crate_type: &str, linker: &str) -> Vec<String> {
    args(&[
        "rustc",
        "--crate-name",
        name,
        "--crate-type",
        crate_type,
        "--emit=dep-info,link",
        "-C",
        &format!("linker={linker}"),
        "-C",
        "link-arg=--ld-path=reld",
        "-Clink-arg=-fuse-ld=lld",
        "-C",
        "link-arg=-Wl,--as-needed",
    ])
}

#[test]
fn the_rewrite_table() {
    let cases: Vec<(&str, Vec<String>, Option<PathBuf>, bool)> = vec![
        (
            "build script",
            unit("build_script_build", "bin", SHIM),
            cc(),
            true,
        ),
        (
            "proc-macro",
            unit("serde_derive", "proc-macro", SHIM),
            cc(),
            true,
        ),
        ("final bin", unit("app", "bin", SHIM), cc(), false),
        ("final cdylib", unit("lib", "cdylib", SHIM), cc(), false),
        (
            "build script, non-managed linker",
            unit("build_script_build", "bin", "/usr/bin/gcc"),
            cc(),
            false,
        ),
        (
            "proc-macro, host cc shim",
            unit("m", "proc-macro", "cc-0123456789abcdef0123"),
            cc(),
            true,
        ),
        (
            "build script, no system cc",
            unit("build_script_build", "bin", SHIM),
            None,
            false,
        ),
        (
            "check-mode proc-macro never links",
            args(&[
                "rustc",
                "--crate-type=proc-macro",
                "--emit=metadata",
                "-Clinker=clang-0123456789abcdef0123",
            ]),
            cc(),
            false,
        ),
    ];
    for (name, argv, cc, rewritten) in cases {
        assert_eq!(
            rewrite_host_tool_link(&argv, cc.as_deref(), OTHER_HOST).is_some(),
            rewritten,
            "{name}"
        );
    }
}

/// soldr#4774: a host-tool link with no `-C linker=` (Dylint's Cargo) is
/// rewritten to the very argv the managed-shim spelling (Clippy's Cargo)
/// produces, so both runs link the proc-macro identically and key it once.
#[test]
fn a_default_linker_host_unit_matches_the_managed_shim_rewrite() {
    let base = |linker: Option<&str>| {
        let mut argv = args(&[
            "rustc",
            "--crate-name",
            "serde_derive",
            "--crate-type",
            "proc-macro",
            "--emit=dep-info,link",
            "-C",
            "metadata=0136d59a1ce5ed59",
        ]);
        if let Some(linker) = linker {
            argv.extend(args(&["-C", &format!("linker={linker}")]));
        }
        argv
    };
    let from_shim = rewrite_host_tool_link(&base(Some(SHIM)), cc().as_deref(), X86_LINUX)
        .expect("shim spelling is rewritten");
    let from_default = rewrite_host_tool_link(&base(None), cc().as_deref(), X86_LINUX)
        .expect("default-linker spelling is rewritten");
    let linkers = |argv: &[String]| {
        argv.iter()
            .filter(|a| a.starts_with("linker="))
            .cloned()
            .collect::<Vec<_>>()
    };
    assert_eq!(linkers(&from_default), vec![format!("linker={CC}")]);
    assert_eq!(linkers(&from_shim), linkers(&from_default));
    assert!(from_default.iter().any(|a| a == "linker-features=-lld"));
    // A final link with no linker is not a host tool and is left alone.
    let mut final_bin = base(None);
    final_bin[4] = "bin".to_string();
    final_bin[2] = "app".to_string();
    assert_eq!(
        rewrite_host_tool_link(&final_bin, cc().as_deref(), X86_LINUX),
        None
    );
    // No system cc: nothing to rewrite to.
    assert_eq!(rewrite_host_tool_link(&base(None), None, X86_LINUX), None);
}

#[test]
fn a_rewritten_unit_links_through_cc_without_clang_driver_args() {
    let out = rewrite_host_tool_link(
        &unit("build_script_build", "bin", SHIM),
        cc().as_deref(),
        OTHER_HOST,
    )
    .unwrap();
    assert_eq!(
        out,
        args(&[
            "rustc",
            "--crate-name",
            "build_script_build",
            "--crate-type",
            "bin",
            "--emit=dep-info,link",
            "-C",
            &format!("linker={CC}"),
            "-C",
            "link-arg=-Wl,--as-needed",
        ])
    );
    let spelled = args(&[
        "rustc",
        "--crate-name=build_script_build",
        "-Clinker=clang-0123456789abcdef0123",
        "--codegen=link-arg=--ld-path=reld",
        "--codegen",
        "link-args=-fuse-ld=lld -static",
    ]);
    assert_eq!(
        rewrite_host_tool_link(&spelled, cc().as_deref(), OTHER_HOST).unwrap(),
        args(&[
            "rustc",
            "--crate-name=build_script_build",
            &format!("-Clinker={CC}"),
            "--codegen",
            "link-args=-static",
        ])
    );
}

#[test]
fn incompatible_args_are_stripped_only_on_rewritten_units() {
    // Not rewritten: the original argv is untouched, driver args and all.
    for argv in [
        unit("app", "bin", SHIM),
        unit("build_script_build", "bin", "/usr/bin/gcc"),
    ] {
        assert!(rewrite_host_tool_link(&argv, cc().as_deref(), OTHER_HOST).is_none());
        assert!(argv.iter().any(|a| a.contains("--ld-path=")));
    }
    assert!(rewrite_host_tool_link(&unit("app", "bin", SHIM), None, OTHER_HOST).is_none());
}

#[test]
fn the_rewritten_argv_is_independent_of_the_fetch_and_never_waits() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = SoldrPaths::with_root(temp.path().join("root"));
    let pending = temp.path().join("pending");
    let complete = temp.path().join("complete");
    std::fs::create_dir_all(&complete).unwrap();
    std::fs::write(complete.join(".complete"), "").unwrap();
    for (name, crate_type) in [("build_script_build", "bin"), ("derive", "proc-macro")] {
        let original = unit(name, crate_type, SHIM);
        let keyed: Vec<Vec<String>> = [&pending, &complete]
            .iter()
            .map(|dir| {
                // This is the argv the compiler (and so zccache's linker key) sees.
                let rewritten =
                    rewrite_host_tool_link(&original, cc().as_deref(), OTHER_HOST).unwrap();
                crate::llvm_fetch_wait::gate_with(
                    &rewritten,
                    dir,
                    Some(&paths),
                    Some(7),
                    Duration::from_secs(1),
                    |_, _, _| panic!("a host-tool link must never wait"),
                )
                .unwrap();
                rewritten
            })
            .collect();
        assert_eq!(keyed[0], keyed[1], "{name}");
        assert_eq!(crate::llvm_fetch_wait::linker_arg(&keyed[0]), Some(CC));
    }
}

#[test]
fn a_final_link_still_waits() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = SoldrPaths::with_root(temp.path().join("root"));
    let waited = std::cell::Cell::new(false);
    let argv = unit("app", "bin", SHIM);
    assert!(rewrite_host_tool_link(&argv, cc().as_deref(), OTHER_HOST).is_none());
    crate::llvm_fetch_wait::gate_with(
        &argv,
        &temp.path().join("pending"),
        Some(&paths),
        Some(8),
        Duration::from_secs(1),
        |_, _, _| {
            waited.set(true);
            Ok(())
        },
    )
    .unwrap();
    assert!(waited.get());
}

#[test]
fn cc_is_found_on_the_given_path_only() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let dir = temp.path().join("bin");
    std::fs::create_dir_all(&dir).unwrap();
    let path = std::env::join_paths([temp.path().join("none"), dir.clone()]).unwrap();
    assert_eq!(find_cc(Some(path.as_os_str())), None);
    let file = dir.join(format!("cc{}", std::env::consts::EXE_SUFFIX));
    std::fs::write(&file, "").unwrap();
    // ADV-7-10: on Unix a non-executable `cc` file must be rejected.
    if crate::platform::fs::permissions::mode(&file).is_some() {
        assert_eq!(
            find_cc(Some(path.as_os_str())),
            None,
            "ADV-7-10: non-executable cc must be skipped"
        );
        crate::platform::fs::permissions::make_executable(&file).unwrap();
    }
    let expected = std::fs::canonicalize(&file).unwrap_or(file);
    assert_eq!(find_cc(Some(path.as_os_str())), Some(expected));
    assert_eq!(find_cc(None), None);
}

#[test]
fn an_x86_64_linux_host_switches_off_rustc_lld_for_host_units() {
    // rustc emits -fuse-ld=lld itself on this triple; with
    // -Clink-self-contained=-linker gcc then fails "cannot find 'ld'".
    let off = ["-C".to_string(), "linker-features=-lld".to_string()];
    let host_unit = unit("build_script_build", "bin", SHIM);
    let out = rewrite_host_tool_link(&host_unit, cc().as_deref(), X86_LINUX).unwrap();
    assert!(out.ends_with(&off), "{out:?}");

    let mut same_target = unit("derive", "proc-macro", SHIM);
    same_target.push(format!("--target={X86_LINUX}"));
    let out = rewrite_host_tool_link(&same_target, cc().as_deref(), X86_LINUX).unwrap();
    assert!(out.ends_with(&off), "{out:?}");

    let mut cross = unit("derive", "proc-macro", SHIM);
    cross.extend([
        "--target".to_string(),
        "aarch64-unknown-linux-gnu".to_string(),
    ]);
    let out = rewrite_host_tool_link(&cross, cc().as_deref(), X86_LINUX).unwrap();
    assert!(
        !out.iter().any(|a| a.starts_with("linker-features")),
        "{out:?}"
    );

    let out = rewrite_host_tool_link(&host_unit, cc().as_deref(), OTHER_HOST).unwrap();
    assert!(
        !out.iter().any(|a| a.starts_with("linker-features")),
        "{out:?}"
    );
}

// soldr#5766 (BS-02 / META-07): soldr's managed catalogue Linux linkers
// (`x86_64-conda-linux-gnu-gcc`) and host `cc-<digest>` shims must rewrite to
// system `cc` + `-C linker-features=-lld` on host build scripts and proc-macros,
// matching the no-linker (`dylint`) invocation byte-for-byte.
#[test]
fn bs_02_catalogue_gnu_linker_and_cc_shim_normalize_to_system_cc() {
    const CONDA_GCC: &str = "/home/u/.soldr/bin/syslib/gnu-linux-toolchain/\
        gcc-13.3.0-glibc-2.17-1/linux-x64-gnu/package/bin/x86_64-conda-linux-gnu-gcc";
    const CC_SHIM: &str = "/home/u/.soldr/bin/linker-shims/v1/cc-0123456789abcdef0123";

    let build_argv = |name: &str, crate_type: &str, linker: Option<&str>| {
        let mut argv = args(&[
            "rustc",
            "--crate-name",
            name,
            "--crate-type",
            crate_type,
            "--emit=dep-info,link",
            "-C",
            "metadata=0136d59a1ce5ed59",
        ]);
        if let Some(linker) = linker {
            argv.extend(args(&["-C", &format!("linker={linker}")]));
        }
        argv
    };

    for (name, crate_type) in [
        ("build_script_build", "bin"),
        ("serde_derive", "proc-macro"),
    ] {
        let from_default = rewrite_host_tool_link(
            &build_argv(name, crate_type, None),
            cc().as_deref(),
            X86_LINUX,
        )
        .expect("default linker host tool rewrites");
        let from_conda = rewrite_host_tool_link(
            &build_argv(name, crate_type, Some(CONDA_GCC)),
            cc().as_deref(),
            X86_LINUX,
        )
        .expect("BS-02: catalogue conda-gcc host tool must rewrite to system cc");
        let from_cc_shim = rewrite_host_tool_link(
            &build_argv(name, crate_type, Some(CC_SHIM)),
            cc().as_deref(),
            X86_LINUX,
        )
        .expect("META-07: managed cc-<digest> shim host tool must rewrite to system cc");

        assert_eq!(from_conda, from_default, "{name}: conda-gcc vs default");
        assert_eq!(from_cc_shim, from_default, "{name}: cc-shim vs default");
    }

    // Final non-host binaries using conda-gcc must still NOT be rewritten.
    assert_eq!(
        rewrite_host_tool_link(
            &build_argv("app", "bin", Some(CONDA_GCC)),
            cc().as_deref(),
            X86_LINUX,
        ),
        None
    );
}

#[test]
fn adv_7_10_rewrite_is_idempotent_and_strips_leaked_catalogue_sysroot() {
    const CONDA_GCC: &str = "/home/u/.soldr/bin/syslib/gnu-linux-toolchain/\
        gcc-13.3.0-glibc-2.17-1/linux-x64-gnu/package/bin/x86_64-conda-linux-gnu-gcc";
    let argv = args(&[
        "rustc",
        "--crate-name",
        "build_script_build",
        "--crate-type",
        "bin",
        "--emit=dep-info,link",
        "-C",
        &format!("linker={CONDA_GCC}"),
        "-C",
        "link-arg=--sysroot=/home/u/.soldr/bin/syslib/gnu-linux-toolchain/gcc-13.3.0-glibc-2.17-1/linux-x64-gnu/package/sysroot",
        "-C",
        "link-arg=-L/home/u/.soldr/bin/syslib/libuuid-sysroot/2.40/linux-x64-gnu/lib",
        "-C",
        "link-self-contained=no",
        "-C",
        "linker-features=-lld",
        "-C",
        "link-arg=-Wl,--as-needed",
    ]);

    let out = rewrite_host_tool_link(&argv, cc().as_deref(), X86_LINUX)
        .expect("catalogue gcc host tool must rewrite");
    assert!(
        !out.iter().any(|a| a.contains("--sysroot=")),
        "ADV-7-10: leaked catalogue --sysroot must be stripped on system cc: {out:?}"
    );
    assert!(
        !out.iter().any(|a| a.contains("libuuid-sysroot")),
        "ADV-7-10: leaked catalogue libuuid -L must be stripped on system cc: {out:?}"
    );
    assert!(
        !out.iter().any(|a| a.contains("link-self-contained=no")),
        "ADV-7-10: link-self-contained=no must be stripped alongside catalogue sysroot: {out:?}"
    );
    assert_eq!(
        out.iter().filter(|a| *a == "linker-features=-lld").count(),
        1,
        "ADV-7-10: linker-features=-lld must not be duplicated: {out:?}"
    );
    assert!(
        out.iter().any(|a| a == "link-arg=-Wl,--as-needed"),
        "{out:?}"
    );
}
