//! Native archive context identity cannot use Cargo extern basename rules (#1945).
use super::make_rustc_context;
use std::path::Path;

#[test]
fn native_archive_paths_distinguish_contexts_and_metadata_aliases() {
    let mut first = make_rustc_context("/workspace/src/lib.rs", "2021");
    first.emit_types = vec!["metadata".into()];
    first.extern_crates = vec![(
        format!("{}0:static=foo", crate::NATIVE_INPUT_PREFIX),
        "/workspace/first/libfoo.a".into(),
    )];
    let mut second = first.clone();
    second.extern_crates[0].1 = "/workspace/second/libfoo.a".into();
    let root = Some(Path::new("/workspace"));
    assert_ne!(
        first.context_key_with_root(root),
        second.context_key_with_root(root)
    );
    let first_alias = first.check_metadata_compat_key_with_root(root);
    assert!(first_alias.is_some());
    assert_ne!(
        first_alias,
        second.check_metadata_compat_key_with_root(root)
    );
}

#[test]
fn native_archive_paths_keep_equivalent_worktree_keys_equal() {
    let mut first = make_rustc_context("/first/src/lib.rs", "2021");
    first.emit_types = vec!["metadata".into()];
    first.extern_crates = vec![(
        format!("{}0:static=foo", crate::NATIVE_INPUT_PREFIX),
        "/first/native/libfoo.a".into(),
    )];
    let mut second = first.clone();
    second.source_file = "/second/src/lib.rs".into();
    second.extern_crates[0].1 = "/second/native/libfoo.a".into();
    let root_a = Some(Path::new("/first"));
    let root_b = Some(Path::new("/second"));
    assert_eq!(
        first.context_key_with_root(root_a),
        second.context_key_with_root(root_b)
    );
    assert_eq!(
        first.check_metadata_compat_key_with_root(root_a),
        second.check_metadata_compat_key_with_root(root_b)
    );
}

/// zccache#2269: a registry crate's native archives live in each checkout's
/// own `<target>/debug/build/<pkg>-<hash>/out`, outside the remapped root.
/// The archive bytes are content-keyed; the target directory must not be.
#[test]
fn native_archive_outside_root_keys_by_name_not_checkout() {
    let mut first = make_rustc_context("/registry/blake3/src/lib.rs", "2021");
    first.extern_crates = vec![(
        format!("{}search:0:libblake3_sse2.a", crate::NATIVE_INPUT_PREFIX),
        "/checkout-a/target/debug/build/blake3-1/out/libblake3_sse2.a".into(),
    )];
    let mut second = first.clone();
    second.extern_crates[0].1 =
        "/checkout-b/target/proof/debug/build/blake3-1/out/libblake3_sse2.a".into();
    let root = Some(Path::new("/registry/blake3"));
    assert_eq!(
        first.context_key_with_root(root),
        second.context_key_with_root(root)
    );
}

#[test]
fn native_shared_library_does_not_make_plain_rustc_read_cargo_flags() {
    let context = |root: &str, proc_macro: bool, env_key: &str| {
        let search = format!("{root}/syslib/xz/lib");
        let mut args = crate::parse_rustc_args(
            &[
                "--crate-type=rlib".into(),
                "--emit=dep-info,link".into(),
                "src/lib.rs".into(),
            ],
            Path::new("/source"),
        );
        args.externs.push(crate::ExternCrate {
            name: format!("{}search:0:libxz.so", crate::NATIVE_INPUT_PREFIX),
            path: format!("{search}/libxz.so").as_str().into(),
        });
        if proc_macro {
            args.externs.push(crate::ExternCrate {
                name: "macros".into(),
                path: "/source/target/debug/deps/libmacros.so".into(),
            });
        }
        super::super::RustcCompileContext::from_parsed_args(
            &args,
            &[(env_key.into(), format!("-Lnative={search}"))],
            zccache_hash::hash_bytes(b"compiler"),
        )
        .context_key_with_root(Some(Path::new("/source")))
    };
    // A native shared library does not trigger conservative CARGO_* keying,
    // while a loaded proc-macro dylib still keys non-volatile CARGO_* vars.
    assert_eq!(
        context("/cold", false, "CARGO_PKG_DESCRIPTION"),
        context("/warm", false, "CARGO_PKG_DESCRIPTION")
    );
    assert_ne!(
        context("/cold", true, "CARGO_PKG_DESCRIPTION"),
        context("/warm", true, "CARGO_PKG_DESCRIPTION")
    );
    // Cargo already translates CARGO_ENCODED_RUSTFLAGS and
    // CARGO_TARGET_*_RUSTFLAGS into rustc argv, so they stay volatile even
    // when a proc-macro dylib is loaded (forge-ci/soldr#4519).
    for volatile in [
        "CARGO_ENCODED_RUSTFLAGS",
        "CARGO_TARGET_AARCH64_APPLE_DARWIN_RUSTFLAGS",
    ] {
        assert_eq!(
            context("/cold", true, volatile),
            context("/warm", true, volatile),
            "{volatile} must not bust proc-macro rustc keys across roots"
        );
    }
}

#[test]
fn cargo_target_root_rebases_native_search_inputs() {
    let fixture = tempfile::tempdir().unwrap();
    let key = |checkout: &str, target: &str, archive_dir: &str| {
        let checkout = fixture.path().join(checkout);
        let target = checkout.join(target);
        let mut args = crate::parse_rustc_args(
            &[
                "--crate-type=rlib".into(),
                "--emit=dep-info,link".into(),
                "--out-dir".into(),
                target.join("debug/deps").to_string_lossy().into_owned(),
                "src/lib.rs".into(),
            ],
            &checkout,
        );
        args.externs.push(crate::ExternCrate {
            name: format!("{}search:0:libfoo.a", crate::NATIVE_INPUT_PREFIX),
            path: target
                .join("debug/build")
                .join(archive_dir)
                .join("out/libfoo.a")
                .into(),
        });
        super::super::RustcCompileContext::from_parsed_args(
            &args,
            &[(
                "CARGO_TARGET_DIR".into(),
                target.to_string_lossy().into_owned(),
            )],
            zccache_hash::hash_bytes(b"compiler"),
        )
        .context_key_with_root(Some(&checkout))
    };
    assert_eq!(
        key("cold", "target", "foo-sys-1"),
        key("warm", "target/warm", "foo-sys-1")
    );
    assert_ne!(
        key("cold", "target", "foo-sys-1"),
        key("warm", "target/warm", "foo-sys-2")
    );
}

/// `T1-5` / `BS-07`: `-L native=` archives under Cargo's `build/<pkg>[-|/]<hash>/out`
/// must produce the exact same context key regardless of whether
/// `CARGO_TARGET_DIR` is unset, set to a lint lane (`target/lint-targets/clippy`),
/// nested under Dylint (`dylint/target/nightly-...`), or in an external target dir.
#[test]
fn native_out_dir_archive_keys_identically_across_target_dir_layouts() {
    let fixture = tempfile::tempdir().unwrap();
    let wt_a = fixture.path().join("wt-a");
    let wt_b = fixture.path().join("wt-b");
    let ext = fixture.path().join("ext-target");

    let key_for =
        |wt: &Path, archive: std::path::PathBuf, target_dir: Option<std::path::PathBuf>| {
            let out_dir = target_dir
                .as_deref()
                .unwrap_or(&wt.join("target"))
                .join("debug/deps");
            let mut args = crate::parse_rustc_args(
                &[
                    "--crate-type=rlib".into(),
                    "--emit=dep-info,link".into(),
                    "--out-dir".into(),
                    out_dir.to_string_lossy().into_owned(),
                    "src/lib.rs".into(),
                ],
                wt,
            );
            args.externs.push(crate::ExternCrate {
                name: format!("{}search:0:libsqlite3.a", crate::NATIVE_INPUT_PREFIX),
                path: archive.into(),
            });
            let env: Vec<(String, String)> = target_dir
                .into_iter()
                .map(|dir| {
                    (
                        "CARGO_TARGET_DIR".into(),
                        dir.to_string_lossy().into_owned(),
                    )
                })
                .collect();
            super::super::RustcCompileContext::from_parsed_args(
                &args,
                &env,
                zccache_hash::hash_bytes(b"compiler"),
            )
            .context_key_with_root(Some(wt))
        };

    let unit = "debug/build/libsqlite3-sys/0123456789abcdef/out/libsqlite3.a";
    let k_unset = key_for(&wt_a, wt_a.join("target").join(unit), None);
    let clippy_target = wt_a.join("target/lint-targets/clippy");
    let k_clippy = key_for(&wt_a, clippy_target.join(unit), Some(clippy_target.clone()));
    let dylint_target = wt_b.join("target/lint-targets/dylint");
    let k_dylint = key_for(
        &wt_b,
        dylint_target
            .join("dylint/target/nightly-2026-11-13")
            .join(unit),
        Some(dylint_target.clone()),
    );
    let k_external_unset = key_for(&wt_b, ext.join(unit), None);

    assert_eq!(k_unset, k_clippy, "unset vs clippy CARGO_TARGET_DIR");
    assert_eq!(k_unset, k_dylint, "unset vs nested dylint CARGO_TARGET_DIR");
    assert_eq!(k_unset, k_external_unset, "unset vs external target dir");
}
