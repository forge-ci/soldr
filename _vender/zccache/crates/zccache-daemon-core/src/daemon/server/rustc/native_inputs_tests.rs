#![allow(clippy::expect_used)]

use super::*;

fn parsed(raw: &[&str], cwd: &Path) -> (RustcParsedArgs, Vec<String>) {
    let mut raw: Vec<String> = raw.iter().map(|s| (*s).into()).collect();
    raw.extend([
        "--target=x86_64-unknown-linux-gnu".into(),
        "src/lib.rs".into(),
    ]);
    (crate::depgraph::parse_rustc_args(&raw, cwd), raw)
}

fn archive(root: &Path, directory: &str, name: &str) -> NormalizedPath {
    let directory = root.join(directory);
    std::fs::create_dir_all(&directory).expect("directory");
    let path = directory.join(name);
    std::fs::write(&path, b"!<arch>\narchive content").expect("archive");
    path.into()
}

#[test]
fn native_archive_inputs_cover_static_plain_and_all_search_paths() {
    let temp = tempfile::tempdir().expect("fixture");
    let path = archive(temp.path(), "native", "libfoo.a");
    for library in ["static=foo", "foo", "static:+bundle=foo"] {
        for search in ["native=native", "all=native", "native"] {
            let (args, raw) = parsed(
                &["--crate-type=rlib", "-L", search, "-l", library],
                temp.path(),
            );
            let inputs = inputs(&args, &raw, temp.path()).expect("resolved");
            assert_eq!(inputs.len(), 1);
            assert_eq!(inputs[0].path, path);
        }
    }
}

#[test]
fn native_archive_search_order_is_first_directory_not_sorted_path() {
    let temp = tempfile::tempdir().expect("fixture");
    let first = archive(temp.path(), "z", "libfoo.a");
    let second = archive(temp.path(), "a", "libfoo.a");
    for (dirs, expected) in [
        (["-Lnative=z", "-Lall=a"], first),
        (["-Lall=a", "-Lnative=z"], second),
    ] {
        let (args, raw) = parsed(&[dirs[0], dirs[1], "-lstatic=foo"], temp.path());
        assert_eq!(
            inputs(&args, &raw, temp.path()).expect("resolved")[0].path,
            expected
        );
    }
}

#[test]
fn native_archive_resolution_fails_closed_without_eligible_search_path() {
    let temp = tempfile::tempdir().expect("fixture");
    archive(temp.path(), "native", "libfoo.a");
    for search in [
        "dependency=native",
        "crate=native",
        "framework=native",
        "native=missing",
    ] {
        let (args, raw) = parsed(&["-L", search, "-lstatic=foo"], temp.path());
        assert!(inputs(&args, &raw, temp.path()).is_err());
    }
}

#[test]
fn native_archive_msvc_spelling_and_ambiguity_use_compiler_target() {
    let temp = tempfile::tempdir().expect("fixture");
    let path = archive(temp.path(), "native", "foo.lib");
    let (mut args, raw) = parsed(&["-Lnative=native", "-lstatic=foo"], temp.path());
    args.target = Some("x86_64-pc-windows-msvc".into());
    assert_eq!(
        inputs(&args, &raw, temp.path()).expect("resolved")[0].path,
        path
    );
    archive(temp.path(), "native", "libfoo.a");
    // Byte-identical foo.lib and libfoo.a resolve cleanly to foo.lib (T2-5).
    assert_eq!(
        inputs(&args, &raw, temp.path()).expect("identical resolves")[0].path,
        path
    );
    // Distinct bytes fail closed with ambiguous spelling.
    std::fs::write(
        temp.path().join("native/libfoo.a"),
        b"!<arch>\ndifferent archive content",
    )
    .expect("distinct archive");
    assert!(inputs(&args, &raw, temp.path()).is_err());
}

#[test]
fn native_archive_plain_library_rejects_a_competing_dynamic_library() {
    let temp = tempfile::tempdir().expect("fixture");
    archive(temp.path(), "native", "libfoo.a");
    archive(temp.path(), "native", "libfoo.so");
    let (args, raw) = parsed(&["-Lnative=native", "-lfoo"], temp.path());
    assert!(inputs(&args, &raw, temp.path()).is_err());
    let (args, raw) = parsed(&["-Lnative=native", "-lstatic=foo"], temp.path());
    assert!(inputs(&args, &raw, temp.path()).is_ok());
}

#[test]
fn native_archive_failure_does_not_publish_a_partial_extern_set() {
    let temp = tempfile::tempdir().expect("fixture");
    archive(temp.path(), "native", "libfoo.a");
    let (mut args, raw) = parsed(
        &["-Lnative=native", "-lstatic=foo", "-lstatic=missing"],
        temp.path(),
    );
    assert!(!add_inputs(&mut args, &raw, temp.path()));
    assert!(args.externs.is_empty());
    for spec in ["static:+verbatim=foo", "static=foo:renamed", "unknown=foo"] {
        let (args, raw) = parsed(&["-Lnative=native", "-l", spec], temp.path());
        assert!(inputs(&args, &raw, temp.path()).is_err());
    }
}

#[test]
fn metadata_only_does_not_scan_unrelated_files_in_native_search_directories() {
    let temp = tempfile::tempdir().expect("fixture");
    let explicit = archive(temp.path(), "native", "libprobe.a");
    std::fs::write(temp.path().join("native/flag_check.c"), b"int main() {}\n")
        .expect("build-script output");
    let metadata = [
        "-Lnative=native",
        "-lstatic=probe",
        "--emit=dep-info,metadata",
    ];
    let (args, raw) = parsed(&metadata, temp.path());
    let resolved = inputs(&args, &raw, temp.path()).expect("resolved");
    assert!(
        resolved.is_empty(),
        "metadata-only compile skips native archive resolution (T2-4)"
    );

    let link = [metadata[0], metadata[1], "--emit=dep-info,metadata,link"];
    let (args, raw) = parsed(&link, temp.path());
    // A linked unit scans the directory, but a build-script source is not a
    // link input (zccache#2270): only the archive is keyed.
    let linked = inputs(&args, &raw, temp.path()).expect("resolved");
    assert!(linked.iter().all(|input| input.path == explicit));
}

#[test]
fn native_products_hash_libraries_without_explicit_l_flags() {
    let temp = tempfile::tempdir().expect("fixture");
    let first = archive(temp.path(), "native", "libfoo.a");
    let second = archive(temp.path(), "native", "bar.LIB");
    let verbatim = archive(temp.path(), "native", "choice.custom");
    for kind in ["bin", "staticlib", "rlib", "lib", "proc-macro"] {
        let (args, raw) = parsed(&["--crate-type", kind, "-Lnative=native"], temp.path());
        let paths: Vec<_> = inputs(&args, &raw, temp.path())
            .expect("resolved")
            .into_iter()
            .map(|input| input.path)
            .collect();
        assert_eq!(paths.len(), 3);
        assert!(paths.contains(&first));
        assert!(paths.contains(&second));
        assert!(paths.contains(&verbatim));
    }
    let (args, raw) = parsed(&["--crate-type=bin", "-Lnative=missing"], temp.path());
    assert!(inputs(&args, &raw, temp.path()).is_err());
}

#[test]
fn native_archive_unknown_windows_abi_requires_matching_resolutions() {
    let temp = tempfile::tempdir().expect("fixture");
    let common = archive(temp.path(), "common", "libfoo.a");
    let dirs = vec![temp.path().join("common").into()];
    assert_eq!(
        resolve_target_archive("foo", true, &dirs, temp.path(), None, true)
            .expect("both ABIs agree"),
        common
    );
    let msvc = archive(temp.path(), "early", "foo.lib");
    let dirs = vec![
        temp.path().join("early").into(),
        temp.path().join("common").into(),
    ];
    assert!(resolve_target_archive("foo", true, &dirs, temp.path(), None, true).is_err());
    assert_eq!(
        resolve_target_archive(
            "foo",
            true,
            &dirs,
            temp.path(),
            Some("x86_64-pc-windows-msvc"),
            true
        )
        .expect("explicit MSVC"),
        msvc
    );
    assert_eq!(
        resolve_target_archive(
            "foo",
            true,
            &dirs,
            temp.path(),
            Some("x86_64-pc-windows-gnu"),
            true
        )
        .expect("explicit GNU"),
        common
    );
    let dirs = vec![temp.path().join("early").into()];
    assert!(resolve_target_archive("foo", true, &dirs, temp.path(), None, true).is_err());
    assert!(
        resolve_target_archive("foo", true, &dirs, temp.path(), Some("custom.json"), false)
            .is_err()
    );
}

#[test]
fn native_search_refuses_indirect_and_unknown_formats() {
    for (name, bytes) in [
        ("libchoice.a", &b"!<thin>\nmember.o"[..]),
        ("libchoice.so", &b"INPUT(/other/libchoice.so)"[..]),
        ("choice.custom", &b"INPUT(/other/libchoice.so)"[..]),
        ("libbad.a", &b"\x7fELFobject"[..]),
    ] {
        let temp = tempfile::tempdir().expect("fixture");
        let path = archive(temp.path(), "native", name);
        std::fs::write(path, bytes).expect("unsupported format");
        let (args, raw) = parsed(&["--crate-type=rlib", "-Lnative=native"], temp.path());
        assert!(inputs(&args, &raw, temp.path()).is_err(), "{name}");
    }
}

/// A minimal relocatable ELF header: `require_self_contained_native` accepts
/// `e_type == ET_REL` objects as owning their bytes.
fn relocatable_object(root: &Path, name: &str) -> NormalizedPath {
    let path = root.join(name);
    let mut header = vec![0u8; 64];
    header[..4].copy_from_slice(b"\x7fELF");
    header[4] = 2;
    header[5] = 1;
    header[16] = 1;
    std::fs::write(&path, header).expect("object");
    path.into()
}

#[test]
fn link_arg_object_and_archive_operands_are_content_inputs() {
    // #2212: `cargo:rustc-link-arg*=$OUT_DIR/foo.o` keeps a stable path, so
    // only the file's bytes can tell two links apart.
    let temp = tempfile::tempdir().expect("fixture");
    let object = relocatable_object(temp.path(), "foo.o");
    let archive = archive(temp.path(), "out", "libbar.a");
    let absolute = format!("-Clink-arg={}", object.as_path().display());
    for flags in [
        vec![absolute.as_str()],
        vec!["-Clink-arg=foo.o"],
        vec!["-C", "link-args=-Wl,-O1 foo.o"],
        vec!["-Clink-arg=-Wl,--whole-archive,foo.o,--no-whole-archive"],
        vec!["-Clink-arg=-Wl,--just-symbols=foo.o"],
    ] {
        let mut raw = vec!["--crate-type=bin"];
        raw.extend(flags.iter().copied());
        let (args, raw) = parsed(&raw, temp.path());
        let paths: Vec<_> = inputs(&args, &raw, temp.path())
            .expect("resolved")
            .into_iter()
            .map(|input| input.path)
            .collect();
        assert_eq!(paths, vec![object.clone()], "{flags:?}");
    }
    let (args, raw) = parsed(
        &[
            "--crate-type=bin",
            "-Clink-arg=out/libbar.a",
            "-Clink-arg=foo.o",
        ],
        temp.path(),
    );
    let paths: Vec<_> = inputs(&args, &raw, temp.path())
        .expect("resolved")
        .into_iter()
        .map(|input| input.path)
        .collect();
    assert_eq!(paths, vec![archive, object]);
}

#[test]
fn link_arg_flags_without_file_operands_add_no_inputs() {
    let temp = tempfile::tempdir().expect("fixture");
    std::fs::create_dir(temp.path().join("dir")).expect("directory");
    let (args, raw) = parsed(
        &[
            "--crate-type=bin",
            "-Clink-arg=-Wl,-O1",
            "-Clink-arg=-Wl,-rpath,dir",
            "-Clink-arg=missing.o",
            "-Clink-args=-nostartfiles -static",
        ],
        temp.path(),
    );
    assert!(inputs(&args, &raw, temp.path())
        .expect("resolved")
        .is_empty());
}

#[test]
fn link_arg_indirect_or_unknown_files_refuse_caching() {
    for (flag, name, bytes) in [
        (
            "-Clink-arg=-Wl,--version-script=f.map",
            "f.map",
            &b"{ local: *; };"[..],
        ),
        ("-Clink-arg=f.ld", "f.ld", &b"INPUT(/other/libx.a)"[..]),
        (
            "-Clink-arg=libthin.a",
            "libthin.a",
            &b"!<thin>\nmember.o"[..],
        ),
        ("-Clink-arg=@args.rsp", "args.rsp", &b"foo.o"[..]),
    ] {
        let temp = tempfile::tempdir().expect("fixture");
        std::fs::write(temp.path().join(name), bytes).expect("input");
        let (mut args, raw) = parsed(&["--crate-type=bin", flag], temp.path());
        assert!(inputs(&args, &raw, temp.path()).is_err(), "{flag}");
        assert!(!add_inputs(&mut args, &raw, temp.path()), "{flag}");
        assert!(args.externs.is_empty(), "{flag}");
    }
}

/// zccache#2270: blake3's build script leaves a `flag_check` executable and
/// its `flag_check.c` source beside the archives; they are not link inputs.
#[test]
fn native_search_ignores_build_script_probes_and_sources() {
    let temp = tempfile::tempdir().expect("fixture");
    let lib = archive(temp.path(), "out", "libblake3_sse2.a");
    let _object = relocatable_object(&temp.path().join("out"), "x-blake3_sse2.o");
    std::fs::write(temp.path().join("out/flag_check.c"), b"int main(void){}").expect("source");
    let mut exec = vec![0u8; 64];
    exec[..4].copy_from_slice(b"\x7fELF");
    exec[4] = 2;
    exec[5] = 1;
    exec[16] = 3;
    std::fs::write(temp.path().join("out/flag_check"), exec).expect("probe");
    let (args, raw) = parsed(&["--crate-type=rlib", "-Lnative=out"], temp.path());
    let paths: Vec<_> = inputs(&args, &raw, temp.path())
        .expect("resolved")
        .into_iter()
        .map(|input| input.path)
        .collect();
    assert_eq!(paths, vec![lib]);
}

#[test]
fn native_search_keys_system_shared_libraries() {
    let temp = tempfile::tempdir().expect("fixture");
    std::fs::create_dir_all(temp.path().join("prefix/lib")).expect("dir");
    let ssl = temp.path().join("prefix/lib/libssl.so.3");
    std::fs::write(&ssl, b"\x7fELF shared").expect("lib");
    let (args, raw) = parsed(&["--crate-type=rlib", "-Lnative=prefix/lib"], temp.path());
    let resolved = inputs(&args, &raw, temp.path()).expect("shared libraries are keyed");
    assert!(resolved
        .iter()
        .any(|input| input.path == NormalizedPath::new(ssl.clone())));
}

/// forge-ci/soldr#4519: metadata-only units (`cargo check` / `clippy` /
/// `dylint`) never invoke the linker, so `-C link-arg=` files (linker scripts,
/// response files, or objects) must not force `non_cacheable` fallbacks.
#[test]
fn metadata_only_skips_link_arg_files() {
    let temp = tempfile::tempdir().expect("fixture");
    let object = relocatable_object(temp.path(), "foo.o");
    std::fs::write(temp.path().join("f.ld"), b"INPUT(/other/libx.a)").expect("linker script");
    std::fs::write(temp.path().join("args.rsp"), b"foo.o").expect("response file");

    for emit in ["--emit=metadata", "--emit=dep-info,metadata"] {
        for flag in [
            "-Clink-arg=f.ld",
            "-Clink-arg=@args.rsp",
            "-Clink-arg=foo.o",
        ] {
            let (mut args, raw) = parsed(&["--crate-type=bin", emit, flag], temp.path());
            let resolved = inputs(&args, &raw, temp.path()).expect("metadata-only skips link args");
            assert!(resolved.is_empty(), "{emit} {flag}");
            assert!(add_inputs(&mut args, &raw, temp.path()), "{emit} {flag}");
            assert!(args.externs.is_empty(), "{emit} {flag}");
        }
    }

    // Linking invocations still enforce link-arg validation and content keying.
    let (args, raw) = parsed(
        &[
            "--crate-type=bin",
            "--emit=dep-info,metadata,link",
            "-Clink-arg=f.ld",
        ],
        temp.path(),
    );
    assert!(inputs(&args, &raw, temp.path()).is_err());

    let (args, raw) = parsed(
        &[
            "--crate-type=bin",
            "--emit=dep-info,metadata,link",
            "-Clink-arg=foo.o",
        ],
        temp.path(),
    );
    let paths: Vec<_> = inputs(&args, &raw, temp.path())
        .expect("linked unit keys object")
        .into_iter()
        .map(|input| input.path)
        .collect();
    assert_eq!(paths, vec![object]);
}

/// forge-ci/soldr#5023: `libsqlite3-sys` / `rquickjs-sys` emit `bindgen.rs`
/// starting with `/* automatically generated by rust-bindgen ... */` inside
/// `OUT_DIR` (passed as `-L native=<OUT_DIR>`). Known non-linkable source and
/// metadata files must never be flagged as GNU ld scripts.
#[test]
fn native_search_ignores_bindgen_rs_and_commented_sources() {
    let temp = tempfile::tempdir().expect("fixture");
    let lib = archive(temp.path(), "out", "libsqlite3.a");
    std::fs::write(
        temp.path().join("out/bindgen.rs"),
        b"/* automatically generated by rust-bindgen 0.71.1 */\npub const SQLITE_OK: i32 = 0;\n",
    )
    .expect("bindgen.rs");
    std::fs::write(
        temp.path().join("out/sqlite3.c"),
        b"/* SQLite amalgamation */\nint sqlite3_open(void) { return 0; }\n",
    )
    .expect("sqlite3.c");
    std::fs::write(
        temp.path().join("out/sqlite3.h"),
        b"/* header */\nint sqlite3_open(void);\n",
    )
    .expect("sqlite3.h");
    std::fs::write(
        temp.path().join("out/build.txt"),
        b"INPUT(/should/be/ignored/in/txt)\n",
    )
    .expect("build.txt");

    let (mut args, raw) = parsed(&["--crate-type=rlib", "-Lnative=out"], temp.path());
    assert!(
        add_inputs(&mut args, &raw, temp.path()),
        "bindgen.rs and C/metadata files in -L native must not poison caching"
    );
    let paths: Vec<_> = args
        .externs
        .iter()
        .map(|input| input.path.clone())
        .collect();
    assert_eq!(paths, vec![lib]);
}

/// forge-ci/soldr#5023: a leading `/* ... */` block comment alone is not a GNU
/// ld script, nor is an identifier merely prefixed by a directive name; real
/// GNU ld scripts (with or without leading comments) must still fail closed.
#[test]
fn native_search_distinguishes_commented_files_from_real_gnu_ld_scripts() {
    for (name, bytes) in [
        ("comment_only", &b"/* just a comment */\nfoo\n"[..]),
        ("unclosed_comment", &b"/* unclosed block comment"[..]),
        ("slash_star_slash", &b"/*/\nINPUT(libfoo.a)"[..]),
        (
            "directive_prefix_ident",
            &b"/* header */\nINPUT_DIR = /tmp\n"[..],
        ),
        ("entry_prefix_ident", &b"ENTRY_POINT = main\n"[..]),
    ] {
        let temp = tempfile::tempdir().expect("fixture");
        let lib = archive(temp.path(), "out", "libfoo.a");
        std::fs::write(temp.path().join("out").join(name), bytes).expect("fixture file");
        let (mut args, raw) = parsed(&["--crate-type=rlib", "-Lnative=out"], temp.path());
        assert!(
            add_inputs(&mut args, &raw, temp.path()),
            "{name} should not be treated as a linker script"
        );
        let paths: Vec<_> = args
            .externs
            .iter()
            .map(|input| input.path.clone())
            .collect();
        assert_eq!(paths, vec![lib], "{name}");
    }

    for (name, bytes) in [
        (
            "libfoo.so",
            &b"/* GNU ld script */\nGROUP ( /lib/libc.so.6 )"[..],
        ),
        (
            "libfoo.so",
            &b"/* GNU ld script\n   multiline */\nOUTPUT_FORMAT(elf64-x86-64)\nGROUP ( /lib/libc.so.6 )"[..],
        ),
        ("choice.ld", &b"/* GNU ld script */\nINPUT ( libfoo.a )"[..]),
        (
            "multi_comment_script",
            &b"/* first */\n  /* second */\nSEARCH_DIR(/usr/lib)"[..],
        ),
        (
            "layout.lds",
            &b"/* layout */\nSECTIONS { .text : { *(.text) } }"[..],
        ),
        (
            "slash_inside_comment.lds",
            &b"/* / * still comment */\nINPUT(libfoo.a)"[..],
        ),
        ("include_script", &b"INCLUDE common.ld\n"[..]),
    ] {
        let temp = tempfile::tempdir().expect("fixture");
        archive(temp.path(), "out", "libfoo.a");
        std::fs::write(temp.path().join("out").join(name), bytes).expect("linker script");
        let (mut args, raw) = parsed(&["--crate-type=rlib", "-Lnative=out"], temp.path());
        assert!(
            inputs(&args, &raw, temp.path()).is_err(),
            "real linker script {name} must fail closed"
        );
        assert!(
            !add_inputs(&mut args, &raw, temp.path()),
            "real linker script {name} must return false from add_inputs"
        );
        assert_eq!(
            add_inputs_result(&mut args, &raw, temp.path()),
            Err("native input format has unmodeled indirect inputs"),
            "real linker script {name} must preserve inner refusal detail"
        );
        assert!(args.externs.is_empty(), "{name}");
    }
}

#[tokio::test]
async fn add_inputs_async_preserves_inner_refusal_reason() {
    let temp = tempfile::tempdir().expect("fixture");
    archive(temp.path(), "out", "libfoo.a");
    std::fs::write(
        temp.path().join("out/libfoo.so"),
        b"/* GNU ld script */\nGROUP ( /lib/libc.so.6 )",
    )
    .expect("linker script");
    let (mut args, raw) = parsed(&["--crate-type=rlib", "-Lnative=out"], temp.path());
    assert_eq!(
        add_inputs_async(&mut args, &raw, temp.path()).await,
        Err("native input format has unmodeled indirect inputs")
    );
    assert!(args.externs.is_empty());
}

/// soldr#5763 (T2-4 / BS-06): metadata-only compiles never invoke the linker
/// or read native archives, so `native_inputs::inputs` and `add_inputs_async`
/// return `Ok([])` immediately without resolving `-l` flags.
#[tokio::test]
async fn metadata_only_returns_empty_without_resolving_l_flags() {
    let temp = tempfile::tempdir().expect("fixture");
    let lib_path = archive(temp.path(), "msvc", "foo.lib");
    std::fs::write(temp.path().join("msvc/libfoo.a"), b"!<arch>\ndifferent").expect("diff");

    for raw_flags in [
        vec!["--crate-type=lib", "--emit=dep-info,metadata", "-l", "dl"],
        vec![
            "--crate-type=lib",
            "--emit=dep-info,metadata",
            "-l",
            "static=missing",
        ],
        vec![
            "--crate-type=lib",
            "--emit=dep-info,metadata",
            "-Lnative=msvc",
            "-lstatic=foo",
        ],
    ] {
        let (mut args, raw) = parsed(&raw_flags, temp.path());
        if raw_flags.contains(&"-Lnative=msvc") {
            args.target = Some("x86_64-pc-windows-msvc".into());
        }
        assert_eq!(
            inputs(&args, &raw, temp.path()),
            Ok(Vec::new()),
            "metadata-only must skip -l resolution: {raw_flags:?}"
        );
        assert_eq!(
            add_inputs_async(&mut args, &raw, temp.path()).await,
            Ok(()),
            "add_inputs_async must short-circuit metadata-only: {raw_flags:?}"
        );
        assert!(args.externs.is_empty());
    }

    // Link-emitting compiles keep full validation.
    let (mut link_args, link_raw) = parsed(
        &[
            "--crate-type=lib",
            "--emit=dep-info,metadata,link",
            "-Lnative=msvc",
            "-lstatic=foo",
        ],
        temp.path(),
    );
    link_args.target = Some("x86_64-pc-windows-msvc".into());
    assert_eq!(
        inputs(&link_args, &link_raw, temp.path()),
        Err("ambiguous native archive spelling")
    );
    let _ = lib_path;
}

/// soldr#5763 (T2-5): hardlinked or byte-identical `{name}.lib` and
/// `lib{name}.a` on MSVC resolve cleanly to `{name}.lib`; distinct bytes
/// still fail closed with `"ambiguous native archive spelling"`.
#[test]
fn msvc_identical_lib_and_a_resolve_to_lib_while_distinct_bytes_fail() {
    let temp = tempfile::tempdir().expect("fixture");

    // 1. Hardlinked pair.
    let foo_lib = archive(temp.path(), "hl", "foo.lib");
    std::fs::hard_link(foo_lib.as_path(), temp.path().join("hl/libfoo.a")).expect("hardlink");
    let (mut args, raw) = parsed(
        &[
            "--crate-type=lib",
            "--emit=dep-info,metadata,link",
            "-Lnative=hl",
            "-lstatic=foo",
        ],
        temp.path(),
    );
    args.target = Some("x86_64-pc-windows-msvc".into());
    let resolved = inputs(&args, &raw, temp.path()).expect("hardlinked pair resolves");
    assert_eq!(resolved[0].path, foo_lib);

    // 2. Byte-identical copy (distinct inodes).
    let bar_lib = archive(temp.path(), "copy", "bar.lib");
    archive(temp.path(), "copy", "libbar.a");
    let (mut args, raw) = parsed(
        &[
            "--crate-type=lib",
            "--emit=dep-info,metadata,link",
            "-Lnative=copy",
            "-lstatic=bar",
        ],
        temp.path(),
    );
    args.target = Some("x86_64-pc-windows-msvc".into());
    let resolved = inputs(&args, &raw, temp.path()).expect("identical copy resolves");
    assert_eq!(resolved[0].path, bar_lib);

    // 3. Distinct bytes must still fail closed.
    archive(temp.path(), "diff", "baz.lib");
    std::fs::write(
        temp.path().join("diff/libbaz.a"),
        b"!<arch>\ndistinct archive bytes",
    )
    .expect("distinct archive");
    let (mut args, raw) = parsed(
        &[
            "--crate-type=lib",
            "--emit=dep-info,metadata,link",
            "-Lnative=diff",
            "-lstatic=baz",
        ],
        temp.path(),
    );
    args.target = Some("x86_64-pc-windows-msvc".into());
    assert_eq!(
        inputs(&args, &raw, temp.path()),
        Err("ambiguous native archive spelling")
    );
}

/// soldr#5763 (T2-6): bare `-l <syslib>` skips cleanly when unresolved on
/// `lib`/`rlib` or empty `-L native=`, while explicit `-l static=<missing>`
/// and unresolved bare `-l` on `bin` with explicit `-L native=` still fail closed.
#[test]
fn bare_system_lib_skips_cleanly_on_rlib_or_empty_native_dirs() {
    let temp = tempfile::tempdir().expect("fixture");
    let foo = archive(temp.path(), "out", "libfoo.a");

    // Bare `-l dl` on `lib` with no `-L native=`.
    let (args, raw) = parsed(
        &[
            "--crate-type=lib",
            "--emit=dep-info,metadata,link",
            "-l",
            "dl",
        ],
        temp.path(),
    );
    assert!(inputs(&args, &raw, temp.path())
        .expect("bare -l dl on lib")
        .is_empty());

    // Bare `-l uuid` + `-l static=foo` on `lib` with `-L native=out`.
    let (args, raw) = parsed(
        &[
            "--crate-type=lib",
            "--emit=dep-info,metadata,link",
            "-Lnative=out",
            "-l",
            "uuid",
            "-l",
            "static=foo",
        ],
        temp.path(),
    );
    let paths: Vec<_> = inputs(&args, &raw, temp.path())
        .expect("bare -l uuid skips while static=foo resolves")
        .into_iter()
        .map(|i| i.path)
        .collect();
    assert_eq!(paths, vec![foo]);

    // Bare `-l dl` on `bin` with no `-L native=` (pure system lib).
    let (args, raw) = parsed(
        &[
            "--crate-type=bin",
            "--emit=dep-info,metadata,link",
            "-l",
            "dl",
        ],
        temp.path(),
    );
    assert!(inputs(&args, &raw, temp.path())
        .expect("bare -l dl with empty dirs")
        .is_empty());

    // Explicit `-l static=missing` must still fail closed.
    let (args, raw) = parsed(
        &[
            "--crate-type=lib",
            "--emit=dep-info,metadata,link",
            "-Lnative=out",
            "-l",
            "static=missing",
        ],
        temp.path(),
    );
    assert_eq!(
        inputs(&args, &raw, temp.path()),
        Err("native archive not resolved in explicit native search paths")
    );
}

/// soldr#5763 (T2-7): `native_search_dirs` deduplicates repeated `-L native=`
/// paths and `add_transitive_archives` ignores `.o`/`.obj` files so cc-rs
/// intermediate objects do not hit `MAX_NATIVE_SEARCH_INPUTS`.
#[test]
fn native_search_deduplicates_dirs_and_ignores_object_files() {
    let temp = tempfile::tempdir().expect("fixture");
    let lib = archive(temp.path(), "out", "libfoo.a");
    let out_dir = temp.path().join("out");
    for idx in 0..300usize {
        relocatable_object(&out_dir, &format!("unit_{idx:03}.o"));
    }
    let (args, raw) = parsed(
        &[
            "--crate-type=bin",
            "--emit=dep-info,link",
            "-Lnative=out",
            "-Lnative=out",
            "-Lnative=out",
            "-Lnative=out",
        ],
        temp.path(),
    );
    assert_eq!(native_search_dirs(&args).len(), 1);
    let paths: Vec<_> = inputs(&args, &raw, temp.path())
        .expect("300 .o files alongside libfoo.a must not exceed MAX_NATIVE_SEARCH_INPUTS")
        .into_iter()
        .map(|i| i.path)
        .collect();
    assert_eq!(paths, vec![lib]);
}

/// `A4-05`: `-C link-arg=<OUT_DIR>/extra.o` and `-C link-arg=<worktree>/extra.o`
/// must normalize both `ExternCrate.name` and path keys across sibling worktrees
/// and target directories so `ContextKey` and `ArtifactKey` match (`T1-5`).
#[test]
fn link_arg_object_under_out_dir_and_worktree_normalizes_identically_across_worktrees() {
    let temp = tempfile::tempdir().expect("fixture");
    let wt_a = temp.path().join("wt-a");
    let wt_b = temp.path().join("wt-b");
    let out_a = wt_a.join("target/debug/build/demo/0123456789abcdef/out");
    let out_b = wt_b.join("target/lint-targets/clippy/debug/build/demo/0123456789abcdef/out");
    std::fs::create_dir_all(&out_a).unwrap();
    std::fs::create_dir_all(&out_b).unwrap();
    let obj_out_a = relocatable_object(&out_a, "extra.o");
    let obj_out_b = relocatable_object(&out_b, "extra.o");
    let obj_wt_a = relocatable_object(&wt_a, "local.o");
    let obj_wt_b = relocatable_object(&wt_b, "local.o");

    let build_ctx = |wt: &Path, obj_out: &NormalizedPath, obj_wt: &NormalizedPath| {
        let link_out = format!("link-arg={}", obj_out.display());
        let link_wt = format!("link-arg={}", obj_wt.display());
        let (mut args, raw) = parsed(
            &[
                "--crate-type=bin",
                "--emit=dep-info,link",
                "-C",
                &link_out,
                "-C",
                &link_wt,
                "src/main.rs",
            ],
            wt,
        );
        assert!(add_inputs(&mut args, &raw, wt));
        let ctx = crate::depgraph::RustcCompileContext::from_parsed_args(
            &args,
            &[],
            crate::hash::hash_bytes(b"rustc-a405"),
        );
        let ctx_key = ctx.context_key_with_root(Some(wt));
        let mut files = vec![(wt.join("src/main.rs"), crate::hash::hash_bytes(b"main"))];
        let mut externs: Vec<(String, crate::hash::ContentHash)> = args
            .externs
            .iter()
            .map(|e| (e.name.clone(), crate::hash::hash_bytes(b"obj-bytes")))
            .collect();
        let art_key = crate::depgraph::context::compute_rustc_artifact_key_with_root(
            &ctx_key,
            &mut files,
            &mut externs,
            Some(wt),
        );
        (args, ctx_key, art_key)
    };

    let (args_a, ctx_a, art_a) = build_ctx(&wt_a, &obj_out_a, &obj_wt_a);
    let (_args_b, ctx_b, art_b) = build_ctx(&wt_b, &obj_out_b, &obj_wt_b);
    assert!(
        args_a
            .externs
            .iter()
            .any(|e| e.name.contains("\0out-dir/build/demo/0123456789abcdef/out/extra.o")),
        "OUT_DIR link-arg extern name must be normalized at creation: {:?}",
        args_a.externs
    );
    assert_eq!(
        ctx_a, ctx_b,
        "link-arg object under OUT_DIR or worktree must produce identical ContextKey across worktrees (A4-05)"
    );
    assert_eq!(
        art_a, art_b,
        "link-arg object under OUT_DIR or worktree must produce identical ArtifactKey across worktrees (A4-05)"
    );
}
