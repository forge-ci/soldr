//! Tests for path-remap behaviour (issue #474).
//!
//! Covers the two halves of the fix:
//!
//! 1. **Flag injection** — `effective_compile_args` should inject
//!    `-fmacro-prefix-map=<root>=.` and `-fdebug-prefix-map=<root>=.` for
//!    clang / gcc (alongside the existing `-ffile-prefix-map`). Modern clang
//!    treats `-ffile-prefix-map` as an umbrella, but older clang (< 10) and
//!    some gcc versions need the explicit pair; we inject both for
//!    portability. MSVC has no equivalent flag and must skip.
//!
//! 2. **Worktree-keyed cache** — `requires_worktree_in_key` is true for the
//!    cases where the compiler embeds absolute paths the remap flags can't
//!    scrub (PCH `.pch`/`.gch` binaries; all of MSVC because it has no
//!    flag). When true, `compute_artifact_key` hashes the `worktree_salt`
//!    into the key so two sibling worktrees of the same commit get
//!    distinct cache entries for these artifacts — preventing the
//!    cross-clone path-leak from #474.
//!
//! All tests are fixture-based; none invoke a real compiler. They are fast
//! enough (< 10 ms each) to keep in the unit-test tier.

use super::super::*;
use crate::compiler::{CompilerFamily, SourceMode};

#[test]
fn dylint_remap_is_injected_after_the_inner_rustc() {
    let tmp = tempfile::tempdir().unwrap();
    let root_path = tmp.path().join("workspace");
    let root = NormalizedPath::new(&root_path);
    let env = vec![(PATH_REMAP_ENV.to_string(), "auto".to_string())];
    let args = vec![
        "/toolchains/nightly/bin/rustc".to_string(),
        "--crate-name".to_string(),
        "lint_target".to_string(),
        "src/lib.rs".to_string(),
    ];

    let effective = effective_compile_args(
        args.clone(),
        Path::new("/tmp/dylint-driver"),
        &root_path,
        Some(&root),
        Some(&env),
    );

    assert_eq!(effective[0], args[0]);
    assert_eq!(effective[1], "--remap-path-prefix");
    assert_eq!(effective[2], format!("{}=.", root_path.display()));
    assert_eq!(&effective[3..], &args[1..]);
}

// ── Piece A: flag injection ────────────────────────────────────────────────

#[test]
fn injects_macro_prefix_map_for_clang() {
    // Older clang doesn't honour `-ffile-prefix-map` as an umbrella over
    // `__FILE__` expansions; the explicit `-fmacro-prefix-map` is required
    // to stop fastled9 paths from leaking into the .rodata of artifacts
    // shipped to fastled10.
    let tmp = tempfile::tempdir().unwrap();
    let root_path = tmp.path().join("workspace");
    let root = NormalizedPath::new(&root_path);
    let env = vec![(PATH_REMAP_ENV.to_string(), "auto".to_string())];
    let args = vec!["-c".to_string(), "src/main.cc".to_string()];

    let effective = effective_compile_args(
        args.clone(),
        Path::new("/usr/bin/clang++"),
        &root_path,
        Some(&root),
        Some(&env),
    );

    assert!(
        effective.contains(&format!("-fmacro-prefix-map={}=.", root_path.display())),
        "expected -fmacro-prefix-map=<root>=. in {:?}",
        effective
    );
}

#[test]
fn injects_debug_prefix_map_for_clang() {
    // DWARF debug info embeds compilation-directory + source paths. Without
    // an explicit `-fdebug-prefix-map`, gdb/lldb on a sibling worktree show
    // the original clone's paths.
    let tmp = tempfile::tempdir().unwrap();
    let root_path = tmp.path().join("workspace");
    let root = NormalizedPath::new(&root_path);
    let env = vec![(PATH_REMAP_ENV.to_string(), "auto".to_string())];
    let args = vec!["-c".to_string(), "src/main.cc".to_string()];

    let effective = effective_compile_args(
        args.clone(),
        Path::new("/usr/bin/clang++"),
        &root_path,
        Some(&root),
        Some(&env),
    );

    assert!(
        effective.contains(&format!("-fdebug-prefix-map={}=.", root_path.display())),
        "expected -fdebug-prefix-map=<root>=. in {:?}",
        effective
    );
}

#[test]
fn injects_macro_prefix_map_for_gcc() {
    let tmp = tempfile::tempdir().unwrap();
    let root_path = tmp.path().join("workspace");
    let root = NormalizedPath::new(&root_path);
    let env = vec![(PATH_REMAP_ENV.to_string(), "auto".to_string())];
    let args = vec!["-c".to_string(), "src/main.cc".to_string()];

    let effective = effective_compile_args(
        args.clone(),
        Path::new("/usr/bin/g++"),
        &root_path,
        Some(&root),
        Some(&env),
    );

    assert!(
        effective.contains(&format!("-fmacro-prefix-map={}=.", root_path.display())),
        "expected -fmacro-prefix-map=<root>=. for gcc in {:?}",
        effective
    );
}

#[test]
fn does_not_inject_redundant_macro_prefix_map_for_clang() {
    // User-supplied narrower `-fmacro-prefix-map` for the same root must
    // suppress the auto-injection — otherwise we'd ship two conflicting
    // remaps for the same FROM and the second-wins behaviour silently
    // changes which one is active.
    let tmp = tempfile::tempdir().unwrap();
    let root_path = tmp.path().join("workspace");
    let root = NormalizedPath::new(&root_path);
    let env = vec![(PATH_REMAP_ENV.to_string(), "auto".to_string())];
    let user_map = format!("-fmacro-prefix-map={}=/source", root_path.display());
    let args = vec![
        user_map.clone(),
        "-c".to_string(),
        "src/main.cc".to_string(),
    ];

    let effective = effective_compile_args(
        args.clone(),
        Path::new("/usr/bin/clang++"),
        &root_path,
        Some(&root),
        Some(&env),
    );

    let macro_maps: Vec<&String> = effective
        .iter()
        .filter(|a| a.starts_with("-fmacro-prefix-map="))
        .collect();
    assert_eq!(
        macro_maps.len(),
        1,
        "expected one -fmacro-prefix-map (the user's), got {:?}",
        macro_maps
    );
    assert_eq!(macro_maps[0], &user_map);
}

#[test]
fn does_not_inject_for_msvc() {
    // cl.exe doesn't support `-fmacro-prefix-map` / `-ffile-prefix-map` /
    // `-fdebug-prefix-map`. Auto-injecting any of them would make MSVC
    // reject the command line.
    let tmp = tempfile::tempdir().unwrap();
    let root_path = tmp.path().join("workspace");
    let root = NormalizedPath::new(&root_path);
    let env = vec![(PATH_REMAP_ENV.to_string(), "auto".to_string())];
    let args = vec!["/c".to_string(), "src\\main.cpp".to_string()];

    let effective = effective_compile_args(
        args.clone(),
        Path::new("cl.exe"),
        &root_path,
        Some(&root),
        Some(&env),
    );

    for arg in &effective {
        assert!(
            !arg.starts_with("-fmacro-prefix-map=")
                && !arg.starts_with("-fdebug-prefix-map=")
                && !arg.starts_with("-ffile-prefix-map="),
            "MSVC argv must not contain prefix-map flags, found {:?} in {:?}",
            arg,
            effective
        );
    }
}

#[test]
fn injects_remap_path_prefix_for_rustc() {
    // Pre-existing behaviour pinned: rustc gets `--remap-path-prefix=<root>=.`
    // when `ZCCACHE_PATH_REMAP=auto`. The new C++ flag injection must not
    // break this code path.
    let tmp = tempfile::tempdir().unwrap();
    let root_path = tmp.path().join("workspace");
    let root = NormalizedPath::new(&root_path);
    let env = vec![(PATH_REMAP_ENV.to_string(), "auto".to_string())];
    let args = vec![
        "--crate-type".to_string(),
        "lib".to_string(),
        "src/lib.rs".to_string(),
    ];

    let effective = effective_compile_args(
        args.clone(),
        Path::new("rustc"),
        &root_path,
        Some(&root),
        Some(&env),
    );

    assert_eq!(
        &effective[..2],
        &[
            "--remap-path-prefix".to_string(),
            format!("{}=.", root_path.display())
        ],
        "rustc should still get --remap-path-prefix=<root>=. as its first arg pair"
    );
}

// ── Piece B: `requires_worktree_in_key` truth table ────────────────────────

#[test]
fn requires_worktree_in_key_for_pch_clang() {
    // PCH binary stores absolute header paths in its serialised AST table.
    // Flag-based remap can't scrub them; the cache entry must be per-
    // worktree to prevent fastled9's PCH from being served to fastled10.
    assert!(requires_worktree_in_key(
        CompilerFamily::Clang,
        SourceMode::Header
    ));
}

#[test]
fn requires_worktree_in_key_for_pch_gcc() {
    assert!(requires_worktree_in_key(
        CompilerFamily::Gcc,
        SourceMode::Header
    ));
}

#[test]
fn requires_worktree_in_key_for_msvc_regardless_of_mode() {
    // cl.exe has no `-fmacro-prefix-map` equivalent — every MSVC compile
    // potentially embeds absolute paths in debug info + `$$PDB` refs.
    // Worktree-key is the only robust answer.
    assert!(requires_worktree_in_key(
        CompilerFamily::Msvc,
        SourceMode::Normal
    ));
    assert!(requires_worktree_in_key(
        CompilerFamily::Msvc,
        SourceMode::Header
    ));
}

#[test]
fn requires_worktree_in_key_false_for_normal_clang() {
    // Cross-worktree sharing must stay intact for the common case
    // (clang non-PCH .cpp compile with auto-remap). Returning true here
    // would tank the cache hit rate for FastLED-class workflows.
    assert!(!requires_worktree_in_key(
        CompilerFamily::Clang,
        SourceMode::Normal
    ));
}

#[test]
fn requires_worktree_in_key_false_for_normal_gcc() {
    assert!(!requires_worktree_in_key(
        CompilerFamily::Gcc,
        SourceMode::Normal
    ));
}

#[test]
fn requires_worktree_in_key_false_for_rustc() {
    // rustc's `--remap-path-prefix` is enough to scrub paths from .rlib /
    // .rmeta artifacts; rustc artifacts must share across worktrees.
    assert!(!requires_worktree_in_key(
        CompilerFamily::Rustc,
        SourceMode::Normal
    ));
}

#[test]
fn normal_clang_without_prefix_maps_requires_worktree_salt() {
    let root = Path::new("/repo/worktree-a");
    let args = vec!["-c".to_string(), "src/main.cpp".to_string()];

    assert!(cc_requires_worktree_salt(
        CompilerFamily::Clang,
        SourceMode::Normal,
        &args,
        root,
    ));
}

#[test]
fn rustc_keeps_its_existing_remap_gate() {
    let root = Path::new("/repo/worktree-a");
    assert!(!cc_requires_worktree_salt(
        CompilerFamily::Rustc,
        SourceMode::Normal,
        &[],
        root,
    ));
}

#[test]
fn normal_clang_with_complete_prefix_maps_can_share() {
    let root = Path::new("/repo/worktree-a");
    let args = [
        "-ffile-prefix-map",
        "-fmacro-prefix-map",
        "-fdebug-prefix-map",
    ]
    .into_iter()
    .map(|flag| format!("{flag}={}=.", root.display()))
    .collect::<Vec<_>>();

    assert!(!cc_requires_worktree_salt(
        CompilerFamily::Clang,
        SourceMode::Normal,
        &args,
        root,
    ));
}

#[test]
fn partial_prefix_mapping_remains_worktree_bound() {
    let root = Path::new("/repo/worktree-a");
    let args = vec![format!("-ffile-prefix-map={}=.", root.display())];

    assert!(cc_requires_worktree_salt(
        CompilerFamily::Gcc,
        SourceMode::Normal,
        &args,
        root,
    ));
}

// ── Piece B: `compute_context_key` worktree-salt behaviour ─────────────────
//
// The salt lives on the context key (not the artifact key) so all artifact
// keys derived from a salted context are automatically per-worktree without
// the eight downstream `compute_artifact_key` callers needing to know about
// the salt. Tests pin that compute_context_key's optional salt parameter
// (a) yields distinct keys when present and different, (b) yields identical
// keys when absent (the cross-worktree-share-preserving default), and
// (c) is deterministic.

mod context_key_salt {
    use crate::core::NormalizedPath;
    use crate::depgraph::context::{compute_context_key, CompileContext};
    use crate::depgraph::search_paths::IncludeSearchPaths;

    fn minimal_context() -> CompileContext {
        CompileContext {
            source_file: NormalizedPath::from("src/main.cpp"),
            include_search: IncludeSearchPaths::default(),
            defines: Vec::new(),
            undefines: Vec::new(),
            flags: Vec::new(),
            force_includes: Vec::new(),
            unknown_flags: Vec::new(),
            compiler_hash: crate::hash::hash_bytes(b"test-fixture"),
        }
    }

    #[test]
    fn context_key_differs_across_worktrees_when_salt_supplied() {
        // The whole point of the salt: same context in two different
        // worktrees → distinct context keys → distinct downstream
        // artifact keys, even though every other input is identical.
        let tmp = tempfile::tempdir().unwrap();
        let root_a = tmp.path().join("worktree-a");
        let root_b = tmp.path().join("worktree-b");
        let ctx = minimal_context();

        let key_a = compute_context_key(&ctx, None, Some(&root_a));
        let key_b = compute_context_key(&ctx, None, Some(&root_b));

        assert_ne!(
            key_a, key_b,
            "PCH / MSVC: per-worktree salt must yield distinct context keys"
        );
    }

    #[test]
    fn context_key_matches_across_worktrees_when_no_salt() {
        // Cross-worktree sharing for the common case: clang non-PCH .cpp,
        // rustc, etc. Salt is None → same content → same key, regardless
        // of which worktree the build happens in.
        let ctx = minimal_context();

        let key_a = compute_context_key(&ctx, None, None);
        let key_b = compute_context_key(&ctx, None, None);

        assert_eq!(
            key_a, key_b,
            "no salt → identical keys; cross-worktree sharing must work"
        );
    }

    #[test]
    fn context_key_stable_for_same_worktree_salt() {
        // Sanity: the salt is deterministic. Same context + same salt →
        // same key on repeat invocation. Otherwise the first build in a
        // worktree would store a key the second build couldn't match.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("worktree-a");
        let ctx = minimal_context();

        let key_1 = compute_context_key(&ctx, None, Some(&root));
        let key_2 = compute_context_key(&ctx, None, Some(&root));

        assert_eq!(key_1, key_2, "salt must be deterministic across calls");
    }

    #[test]
    fn context_key_with_salt_differs_from_no_salt() {
        // Sanity: Some(x) and None must be distinguishable, otherwise the
        // salt branch is dead code and #474 stays broken.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("worktree");
        let ctx = minimal_context();

        let key_with_salt = compute_context_key(&ctx, None, Some(&root));
        let key_no_salt = compute_context_key(&ctx, None, None);

        assert_ne!(
            key_with_salt, key_no_salt,
            "Some(salt) must produce a different key from None — \
             otherwise the salt branch is a no-op"
        );
    }
}

/// #1982: a C compile run inside a build script's `OUT_DIR` keys relative to
/// that directory, so two target-dir paths produce the same request key.
#[test]
fn build_script_cc_compile_keys_relative_to_out_dir() {
    let cc = Path::new("/usr/bin/cc");
    let ws = std::env::temp_dir().join("ws");
    let keyed = |target: &str| {
        let out_dir = ws.join(target).join("debug/build/openssl-sys-0123/out");
        let env = vec![
            ("ZCCACHE_PATH_REMAP".to_string(), "auto".to_string()),
            (
                "OUT_DIR".to_string(),
                out_dir.to_string_lossy().into_owned(),
            ),
        ];
        let root = build_script_out_dir_root(cc, &out_dir.join("build/src"), &[], Some(&env), None)
            .expect("OUT_DIR root");
        assert_eq!(root.as_path(), out_dir.as_path());
        let include = out_dir.join("build/src/include");
        normalize_request_arg(&format!("-I{}", include.display()), Some(root.as_path()))
    };
    assert_eq!(keyed("tA"), keyed("tB"));
}

#[test]
fn out_dir_key_root_needs_auto_remap_a_cc_compiler_and_a_cwd_inside_it() {
    let ws = std::env::temp_dir().join("ws");
    let out_dir = ws.join("t/debug/build/zstd-sys-0123/out");
    let inside = out_dir.join("src");
    let env = |extra: &[(&str, &str)]| {
        let mut env = vec![(
            "OUT_DIR".to_string(),
            out_dir.to_string_lossy().into_owned(),
        )];
        env.extend(extra.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        env
    };
    let auto = env(&[("ZCCACHE_PATH_REMAP", "auto")]);
    let cc = Path::new("/usr/bin/cc");
    assert!(build_script_out_dir_root(cc, &inside, &[], Some(&env(&[])), None).is_none());
    assert!(
        build_script_out_dir_root(Path::new("/bin/rustc"), &inside, &[], Some(&auto), None)
            .is_none()
    );
    // cc-rs compiling registry sources writes into OUT_DIR but runs elsewhere.
    assert!(build_script_out_dir_root(cc, &ws.join("registry"), &[], Some(&auto), None).is_none());
    let ws_str = ws.to_string_lossy().into_owned();
    let explicit = env(&[
        ("ZCCACHE_PATH_REMAP", "auto"),
        ("ZCCACHE_WORKTREE_ROOT", ws_str.as_str()),
    ]);
    // soldr#3860: Soldr sets ZCCACHE_WORKTREE_ROOT on every compile; it must
    // not take the OUT_DIR root away.
    assert!(build_script_out_dir_root(cc, &inside, &[], Some(&explicit), None).is_some());
    assert!(build_script_out_dir_root(cc, &inside, &[], Some(&auto), None).is_some());
}

/// An in-tree `OUT_DIR` written from a worktree source keeps the worktree
/// root (cross-checkout sharing); a registry or staged source takes the
/// `OUT_DIR` root (cross-target-dir sharing).
#[test]
fn in_tree_out_dir_root_depends_on_where_the_source_lives() {
    let ws = std::env::temp_dir().join("ws");
    let out_dir = ws.join("target/debug/build/demo-0123456789abcdef/out");
    let env = vec![
        ("ZCCACHE_PATH_REMAP".to_string(), "auto".to_string()),
        (
            "OUT_DIR".to_string(),
            out_dir.to_string_lossy().into_owned(),
        ),
    ];
    let cc = Path::new("/usr/bin/gcc");
    let root: NormalizedPath = ws.as_path().into();
    let args = |source: &Path| {
        vec![
            "-I".to_string(),
            "include".to_string(),
            "-o".to_string(),
            out_dir.join("unit.o").to_string_lossy().into_owned(),
            "-c".to_string(),
            source.to_string_lossy().into_owned(),
        ]
    };
    let pkg = ws.join("demo");
    let worktree_source = args(&pkg.join("src/unit.c"));
    assert!(
        build_script_out_dir_root(cc, &pkg, &worktree_source, Some(&env), Some(&root)).is_none()
    );
    let registry = std::env::temp_dir().join("registry/demo-sys-0.1.0/unit.c");
    let registry_source = args(&registry);
    assert_eq!(
        build_script_out_dir_root(cc, &pkg, &registry_source, Some(&env), Some(&root))
            .unwrap()
            .as_path(),
        out_dir.as_path()
    );
    let staged_source = args(&out_dir.join("src/unit.c"));
    assert!(build_script_out_dir_root(cc, &pkg, &staged_source, Some(&env), Some(&root)).is_some());
}

/// soldr#5671 (ZC-01): when `ZCCACHE_PATH_REMAP=auto` is active, rustc contexts
/// across different runner slot directories (`s2` vs `s7`) must retain a
/// non-None `rustc_key_root` and rebase onto the warm sibling context even when
/// `remap_path_prefixes` has no explicit `--remap-path-prefix` or carries an
/// ancestor prefix covering the worktree root. When `ZCCACHE_PATH_REMAP` is off,
/// missing `--remap-path-prefix` stays conservative (`None`).
#[test]
fn cross_slot_rustc_context_key_root_rebases_under_path_remap_auto() {
    let slot_s2 = NormalizedPath::new("/var/lib/obs-runner/dyn/forge-ci/s2/_work/soldr/soldr");
    let slot_s7 = NormalizedPath::new("/var/lib/obs-runner/dyn/forge-ci/s7/_work/soldr/soldr");

    // Conservative mode (`path_remap_auto = false`) still requires an explicit remap.
    assert!(
        rustc::rustc_context_key_root_for_request(&[], Some(&slot_s2), false).is_none(),
        "without ZCCACHE_PATH_REMAP=auto and without --remap-path-prefix, key root must be None"
    );

    // Ancestor remap covering the worktree root satisfies both the gate and key root.
    let ancestor_remaps = vec!["/var/lib/obs-runner/dyn/forge-ci/s2/_work/soldr=/src".to_string()];
    assert_eq!(
        rust_remap_gate(&ancestor_remaps, Some(&slot_s2)),
        RustRemapGate::Ok
    );
    assert_eq!(
        rustc::rustc_context_key_root_for_request(&ancestor_remaps, Some(&slot_s2), false),
        Some(slot_s2.clone())
    );

    // Under ZCCACHE_PATH_REMAP=auto, both slots get their respective worktree root
    // even if remap_path_prefixes is empty, so logical context keys match and s7
    // rebases onto s2's warm context instead of missing with context_not_found.
    let root_s2 = rustc::rustc_context_key_root_for_request(&[], Some(&slot_s2), true)
        .expect("s2 must resolve rustc key root under ZCCACHE_PATH_REMAP=auto");
    let root_s7 = rustc::rustc_context_key_root_for_request(&[], Some(&slot_s7), true)
        .expect("s7 must resolve rustc key root under ZCCACHE_PATH_REMAP=auto");
    assert_eq!(root_s2, slot_s2);
    assert_eq!(root_s7, slot_s7);

    let compiler_hash = crate::hash::hash_bytes(b"rustc-1.100.1-soldr-5671");
    let make_ctx = |slot: &NormalizedPath| {
        let args = vec![
            "--crate-name".to_string(),
            "demo".to_string(),
            "--crate-type".to_string(),
            "lib".to_string(),
            "--emit=dep-info,metadata,link".to_string(),
            slot.join("crates/demo/src/lib.rs")
                .to_string_lossy()
                .into_owned(),
        ];
        let parsed = crate::depgraph::parse_rustc_args(&args, slot.as_path());
        let rustc_ctx =
            crate::depgraph::RustcCompileContext::from_parsed_args(&parsed, &[], compiler_hash);
        let compat_ctx = crate::depgraph::CompileContext {
            source_file: parsed.source_file,
            include_search: Default::default(),
            defines: Vec::new(),
            undefines: Vec::new(),
            flags: Vec::new(),
            force_includes: Vec::new(),
            unknown_flags: Vec::new(),
            compiler_hash,
        };
        (rustc_ctx, compat_ctx)
    };

    let (rustc_s2, compat_s2) = make_ctx(&slot_s2);
    let (rustc_s7, compat_s7) = make_ctx(&slot_s7);
    let key_s2 = rustc_s2.context_key_with_root(Some(root_s2.as_path()));
    let key_s7 = rustc_s7.context_key_with_root(Some(root_s7.as_path()));
    assert_eq!(
        key_s2, key_s7,
        "identical crate across Dell slots s2 and s7 must share the same logical context key"
    );

    let graph = crate::depgraph::DepGraph::new();
    let reg_s2 = graph.register_rustc_with_key_and_root_result(
        key_s2,
        compat_s2,
        Some(root_s2),
        Vec::new(),
        None,
    );
    let fixed_hash = |_path: &Path| Some(crate::hash::hash_bytes(b"pub fn demo() {}"));
    let artifact = graph
        .update(
            &reg_s2.map_key,
            crate::depgraph::ScanResult {
                resolved: Vec::new(),
                unresolved: Vec::new(),
                has_computed: false,
            },
            fixed_hash,
        )
        .expect("s2 update produces artifact key");

    let reg_s7 = graph.register_rustc_with_key_and_root_result(
        key_s7,
        compat_s7,
        Some(root_s7),
        Vec::new(),
        None,
    );
    assert!(
        reg_s7.rebased_from_equivalent_root,
        "s7 must rebase from s2's equivalent root context"
    );
    assert!(
        matches!(
            graph.check(&reg_s7.map_key, |_| true, fixed_hash),
            crate::depgraph::CacheVerdict::Hit { artifact_key } if artifact_key == artifact
        ),
        "s7 must hit s2's warm artifact instead of missing with context_not_found"
    );
}
