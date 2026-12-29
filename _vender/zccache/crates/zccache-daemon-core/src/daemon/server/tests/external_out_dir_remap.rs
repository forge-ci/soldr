//! Unit tests for the external `OUT_DIR` remap (zccache#2359).
//!
//! A Cargo `OUT_DIR` outside the remapped worktree root gets its own
//! `--remap-path-prefix=<OUT_DIR>=/zccache-out-dir/<build/...>/out`, keyed by
//! the checkout-independent destination, and the destination is mapped back
//! to the physical `OUT_DIR` in diagnostics. The Cargo-driven RED -> GREEN
//! proof is `cache_rust::out_dir_external_target`.

use std::path::{Path, PathBuf};

use super::super::*;

fn env_with_out_dir(out_dir: &Path) -> Vec<(String, String)> {
    vec![
        ("ZCCACHE_PATH_REMAP".to_string(), "auto".to_string()),
        (
            "OUT_DIR".to_string(),
            out_dir.to_string_lossy().into_owned(),
        ),
    ]
}

fn abs(path: &str) -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(format!("C:{}", path.replace('/', "\\")))
    } else {
        PathBuf::from(path)
    }
}

fn remap_values(args: &[String]) -> Vec<&str> {
    args.windows(2)
        .filter(|pair| pair[0] == "--remap-path-prefix")
        .map(|pair| pair[1].as_str())
        .collect()
}

#[test]
fn target_relative_suffix_accepts_both_cargo_layouts() {
    assert_eq!(
        target_relative_out_dir_suffix(&abs("/t/debug/build/gen-0123456789abcdef/out")).as_deref(),
        Some("build/gen-0123456789abcdef/out")
    );
    assert_eq!(
        target_relative_out_dir_suffix(&abs("/t/debug/build/gen/0123456789abcdef/out")).as_deref(),
        Some("build/gen/0123456789abcdef/out"),
        "Cargo's build-dir layout build/<pkg>/<hash>/out (#2359)"
    );
    for rejected in [
        "/t/debug/build/gen-0123/out",
        "/t/debug/build/gen/0123/out",
        "/t/debug/notbuild/gen/0123456789abcdef/out",
        "/t/debug/build/gen-0123456789abcdef/gen",
    ] {
        assert_eq!(
            target_relative_out_dir_suffix(&abs(rejected)),
            None,
            "{rejected}"
        );
    }
}

#[test]
fn rebase_into_current_out_dir_accepts_build_dir_layout() {
    let old = abs("/target-a/debug/build/gen/0123456789abcdef/out");
    let current = abs("/target-b/debug/build/gen/0123456789abcdef/out");
    assert_eq!(
        rebase_into_current_out_dir(&old.join("generated.rs"), Some(&env_with_out_dir(&current))),
        Some(NormalizedPath::new(current.join("generated.rs")))
    );
}

#[test]
fn external_out_dir_remap_is_injected_and_keys_match_across_checkouts() {
    let mut keyed = Vec::new();
    for name in ["a", "b-longer"] {
        let root = abs(&format!("/checkout-{name}"));
        let out_dir = abs(&format!(
            "/target-{name}/debug/build/gen-0123456789abcdef/out"
        ));
        let env = env_with_out_dir(&out_dir);
        let args = effective_compile_args(
            vec!["src/lib.rs".to_string()],
            Path::new("rustc"),
            &root,
            Some(&NormalizedPath::new(&root)),
            Some(&env),
        );
        let remaps = remap_values(&args);
        let expected = format!(
            "{}=/zccache-out-dir/build/gen-0123456789abcdef/out",
            out_dir.display()
        );
        assert_eq!(
            remaps,
            [format!("{}=.", root.display()).as_str(), expected.as_str()],
            "{args:?}"
        );
        keyed.push(normalize_rust_remap_path_prefix_value_for_key(
            &expected,
            Some(&root),
        ));
        let fingerprint = request_fingerprint(Path::new("rustc"), &args, &root, Some(&root), None);
        keyed.push(Some(fingerprint.to_hex()));
    }
    assert_eq!(
        keyed[0], keyed[2],
        "remap key value must not name the target dir"
    );
    assert_eq!(
        keyed[1], keyed[3],
        "request fingerprint must not name the target dir"
    );
}

#[test]
fn external_out_dir_remap_injects_in_root_cargo_out_dir_and_skips_overlapping_user_remaps() {
    let root = abs("/checkout");
    let root_norm = NormalizedPath::new(&root);
    let inside_cargo = root.join("target/debug/build/gen-0123456789abcdef/out");
    let inside_non_cargo = root.join("target/custom-out");
    let outside = abs("/ext/debug/build/gen-0123456789abcdef/out");

    // `T1-4`: in-root Cargo OUT_DIR MUST ALSO receive the canonical OUT_DIR
    // remap AFTER `<WT>=.`, so `target/debug` and `target/lint-targets/<lane>`
    // emit identical remapped paths.
    let args = effective_compile_args(
        Vec::new(),
        Path::new("rustc"),
        &root,
        Some(&root_norm),
        Some(&env_with_out_dir(&inside_cargo)),
    );
    assert_eq!(
        remap_values(&args),
        [
            format!("{}=.", root.display()).as_str(),
            format!(
                "{}=/zccache-out-dir/build/gen-0123456789abcdef/out",
                inside_cargo.display()
            )
            .as_str(),
        ],
        "in-root Cargo OUT_DIR must inject OUT_DIR remap after root remap: {args:?}"
    );

    // Non-Cargo in-root OUT_DIR keeps only the root remap.
    let args_non_cargo = effective_compile_args(
        Vec::new(),
        Path::new("rustc"),
        &root,
        Some(&root_norm),
        Some(&env_with_out_dir(&inside_non_cargo)),
    );
    assert_eq!(
        remap_values(&args_non_cargo).len(),
        1,
        "non-Cargo in-root OUT_DIR gets only the root remap: {args_non_cargo:?}"
    );

    for user in [abs("/ext"), outside.clone(), outside.join("nested")] {
        let user_arg = format!("--remap-path-prefix={}=/mine", user.display());
        let args = effective_compile_args(
            vec![user_arg.clone()],
            Path::new("rustc"),
            &root,
            Some(&root_norm),
            Some(&env_with_out_dir(&outside)),
        );
        assert!(
            !args.iter().any(|arg| arg.contains("/zccache-out-dir")),
            "overlapping user remap {user_arg} decides the spelling: {args:?}"
        );
    }

    let unrelated = format!(
        "--remap-path-prefix={}=/cargo",
        abs("/home/me/.cargo").display()
    );
    let args = effective_compile_args(
        vec![unrelated],
        Path::new("rustc"),
        &root,
        Some(&root_norm),
        Some(&env_with_out_dir(&outside)),
    );
    assert!(
        args.iter().any(|arg| arg.contains("/zccache-out-dir")),
        "an unrelated user remap keeps the OUT_DIR remap: {args:?}"
    );
}

#[test]
fn unmap_restores_physical_out_dir_in_text_and_json_diagnostics() {
    let destination = "/zccache-out-dir/build/gen-0123456789abcdef/out";
    let physical = r"C:\t\build\gen-0123456789abcdef\out";
    let input = format!(
        "warning: unused\n --> {destination}/generated.rs:1:1\n{{\"file_name\":\"{destination}\\\\generated.rs\"}}\n"
    );
    let output = unmap_out_dir_destination(input.as_bytes(), destination, physical)
        .expect("destination present");
    let output = String::from_utf8(output).expect("utf8");
    assert_eq!(
        output,
        "warning: unused\n --> C:\\t\\build\\gen-0123456789abcdef\\out/generated.rs:1:1\n\
         {\"file_name\":\"C:\\\\t\\\\build\\\\gen-0123456789abcdef\\\\out\\\\generated.rs\"}\n"
    );
    serde_json::from_str::<serde_json::Value>(output.lines().nth(2).expect("json line"))
        .expect("JSON diagnostics stay valid");
    assert_eq!(
        unmap_out_dir_destination(b"no match\n", destination, physical),
        None
    );
}

/// soldr#5670 (F2-03): a build script compiling a worktree C source (e.g.
/// `rust-native/native/checksum.c`) into an external `CARGO_TARGET_DIR`
/// `OUT_DIR` must keep the worktree root as key root when no non-output arg
/// references `OUT_DIR`, so sibling worktrees hit instead of re-keying on the
/// absolute source path.
#[test]
fn build_script_out_dir_root_preserves_worktree_for_worktree_c_source_into_external_out_dir() {
    let ws = abs("/checkout-a/rust-native");
    let root: NormalizedPath = ws.as_path().into();
    let out_dir = abs("/target-a/release/build/rust-native-0123456789abcdef/out");
    let env = env_with_out_dir(&out_dir);
    let cc = Path::new("/usr/bin/cc");

    let worktree_only = vec![
        "-O3".to_string(),
        "-o".to_string(),
        out_dir.join("checksum.o").to_string_lossy().into_owned(),
        "-c".to_string(),
        "native/checksum.c".to_string(),
    ];
    assert_eq!(
        build_script_out_dir_root(cc, &ws, &worktree_only, Some(&env), Some(&root)),
        None,
        "worktree C source with external OUT_DIR output only must keep worktree root"
    );

    let with_out_dir_include = vec![
        "-O3".to_string(),
        format!("-I{}", out_dir.join("include").display()),
        "-o".to_string(),
        out_dir.join("checksum.o").to_string_lossy().into_owned(),
        "-c".to_string(),
        "native/checksum.c".to_string(),
    ];
    // `BS-05`: dual-root C/C++ normalization keeps `worktree_root` even when
    // reading headers from an external Cargo `OUT_DIR`, so BOTH the worktree
    // source AND `-I <OUT_DIR>/include` normalize across checkouts.
    assert_eq!(
        build_script_out_dir_root(cc, &ws, &with_out_dir_include, Some(&env), Some(&root)),
        None,
        "worktree C source with external Cargo OUT_DIR include must keep worktree root (BS-05)"
    );

    let registry_source = vec![
        "-O3".to_string(),
        "-o".to_string(),
        out_dir.join("unit.o").to_string_lossy().into_owned(),
        "-c".to_string(),
        abs("/cargo/registry/demo-sys-1.0.0/unit.c")
            .to_string_lossy()
            .into_owned(),
    ];
    assert_eq!(
        build_script_out_dir_root(cc, &ws, &registry_source, Some(&env), Some(&root)).as_deref(),
        Some(out_dir.as_path()),
        "registry C source writing into external OUT_DIR keeps OUT_DIR root"
    );
}

/// `T1-4`: in-worktree `target/debug/.../out`, `target/lint-targets/<lane>/.../out`,
/// and external `/ext-*/.../out` produce identical remapped request fingerprints
/// and identical rustc `ArtifactKey`s.
#[test]
fn in_tree_lint_lane_and_debug_out_dirs_share_remap_fingerprint_and_artifact_key() {
    let root_a = abs("/wt-a");
    let root_b = abs("/wt-b");
    let out_debug = root_a.join("target/debug/build/demo/0123456789abcdef/out");
    let out_lint =
        root_a.join("target/lint-targets/clippy-linux/debug/build/demo/0123456789abcdef/out");
    let out_ext = abs("/ext-b/debug/build/demo/0123456789abcdef/out");

    let run = |root: &Path, out_dir: &Path| {
        let env = env_with_out_dir(out_dir);
        let args = effective_compile_args(
            vec!["src/lib.rs".to_string()],
            Path::new("rustc"),
            root,
            Some(&NormalizedPath::new(root)),
            Some(&env),
        );
        let fp = request_fingerprint(Path::new("rustc"), &args, root, Some(root), None);
        let ck = ContextKey::from_raw([0x14; 32]);
        let ak = crate::depgraph::context::compute_rustc_artifact_key_with_root(
            &ck,
            &mut [
                (
                    NormalizedPath::new(root.join("src/lib.rs")),
                    crate::hash::hash_bytes(b"src"),
                ),
                (
                    NormalizedPath::new(out_dir.join("gen.rs")),
                    crate::hash::hash_bytes(b"gen"),
                ),
            ],
            &mut Vec::new(),
            Some(root),
        );
        (fp, ak)
    };

    let (fp_debug, ak_debug) = run(&root_a, &out_debug);
    let (fp_lint, ak_lint) = run(&root_a, &out_lint);
    let (fp_ext, ak_ext) = run(&root_b, &out_ext);
    assert_eq!(fp_debug, fp_lint);
    assert_eq!(fp_debug, fp_ext);
    assert_eq!(ak_debug, ak_lint);
    assert_eq!(ak_debug, ak_ext);
}

/// `BS-05`: dual-root C/C++ prefix maps and request fingerprints match across
/// sibling worktrees and distinct Cargo build-script hashes for BOTH in-tree
/// and external `OUT_DIR`s.
#[test]
fn dual_root_cc_injects_both_prefix_maps_and_matches_across_worktrees_and_hashes() {
    let cc = Path::new("/usr/bin/clang");
    let check_pair = |root_a: PathBuf, out_a: PathBuf, root_b: PathBuf, out_b: PathBuf| {
        let make = |root: &Path, out_dir: &Path| {
            let env = env_with_out_dir(out_dir);
            let raw = vec![
                "-O2".to_string(),
                format!("-I{}", out_dir.join("gen").display()),
                "-o".to_string(),
                out_dir.join("foo.o").to_string_lossy().into_owned(),
                "-c".to_string(),
                root.join("native/foo.c").to_string_lossy().into_owned(),
            ];
            let effective =
                effective_compile_args(raw, cc, root, Some(&NormalizedPath::new(root)), Some(&env));
            let root_map = format!("-ffile-prefix-map={}=.", root.display());
            let out_map = format!(
                "-ffile-prefix-map={}={OUT_DIR_REMAP_TOKEN}",
                out_dir.display()
            );
            let root_idx = effective
                .iter()
                .position(|a| a == &root_map)
                .expect("worktree root prefix map must be injected");
            let out_idx = effective
                .iter()
                .position(|a| a == &out_map)
                .expect("OUT_DIR prefix map must be injected");
            assert!(
                out_idx > root_idx,
                "OUT_DIR prefix map must come after worktree root prefix map: {effective:?}"
            );
            request_fingerprint(cc, &effective, root, Some(root), Some(&env))
        };
        assert_eq!(make(&root_a, &out_a), make(&root_b, &out_b));
    };

    // 1. In-tree OUT_DIR across sibling worktrees and different build-script hashes.
    check_pair(
        abs("/wt-a"),
        abs("/wt-a/target/debug/build/obs-c-oracle/1111111111111111/out"),
        abs("/wt-b"),
        abs("/wt-b/target/lint-targets/clippy/debug/build/obs-c-oracle/2222222222222222/out"),
    );

    // 2. External OUT_DIR across sibling worktrees and different build-script hashes.
    check_pair(
        abs("/wt-a"),
        abs("/ext-a/release/build/obs-c-oracle-1111111111111111/out"),
        abs("/wt-b"),
        abs("/ext-b/release/build/obs-c-oracle-2222222222222222/out"),
    );
}
