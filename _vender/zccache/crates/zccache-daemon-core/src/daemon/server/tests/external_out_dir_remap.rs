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
fn external_out_dir_remap_skips_in_root_and_overlapping_user_remaps() {
    let root = abs("/checkout");
    let root_norm = NormalizedPath::new(&root);
    let inside = root.join("target/debug/build/gen-0123456789abcdef/out");
    let outside = abs("/ext/debug/build/gen-0123456789abcdef/out");

    let args = effective_compile_args(
        Vec::new(),
        Path::new("rustc"),
        &root,
        Some(&root_norm),
        Some(&env_with_out_dir(&inside)),
    );
    assert_eq!(
        remap_values(&args).len(),
        1,
        "in-root OUT_DIR is covered: {args:?}"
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
    assert_eq!(
        build_script_out_dir_root(cc, &ws, &with_out_dir_include, Some(&env), Some(&root))
            .as_deref(),
        Some(out_dir.as_path()),
        "worktree C source that also reads headers from external OUT_DIR keeps OUT_DIR root"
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
