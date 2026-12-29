//! Worktree-instance isolation regressions for the dependency graph.

use std::path::Path;
use std::sync::{Arc, Barrier};

use zccache_core::NormalizedPath;
use zccache_hash::{hash_bytes, ContentHash};

use super::super::context::{CompileContext, ContextKey};
use super::super::scanner::ScanResult;
use super::super::search_paths::IncludeSearchPaths;
use super::{CacheVerdict, ContextState, DepGraph};

fn context(root: &str) -> CompileContext {
    CompileContext {
        source_file: NormalizedPath::from(format!("{root}/src/lib.rs").as_str()),
        include_search: IncludeSearchPaths::default(),
        defines: Vec::new(),
        undefines: Vec::new(),
        flags: Vec::new(),
        force_includes: Vec::new(),
        unknown_flags: Vec::new(),
        compiler_hash: zccache_hash::hash_bytes(b"test-fixture"),
    }
}

fn scan(root: &str) -> ScanResult {
    ScanResult {
        resolved: vec![NormalizedPath::from(
            format!("{root}/include/shared.h").as_str(),
        )],
        unresolved: Vec::new(),
        has_computed: false,
    }
}

fn equivalent_hash(path: &Path) -> Option<ContentHash> {
    Some(hash_bytes(
        path.file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .as_bytes(),
    ))
}

#[test]
fn equivalent_worktree_b_update_preserves_a_artifact() {
    let graph = DepGraph::new();
    let root_a = NormalizedPath::from("/worktree-a");
    let root_b = NormalizedPath::from("/worktree-b");
    let a = graph.register_with_root_result(context("/worktree-a"), Some(root_a));
    assert_eq!(a.state, ContextState::Cold);
    let artifact_a = graph
        .update(&a.map_key, scan("/worktree-a"), equivalent_hash)
        .expect("A must become warm");

    let b = graph.register_with_root_result(context("/worktree-b"), Some(root_b));
    assert!(b.rebased_from_equivalent_root);
    assert_eq!(
        b.state,
        ContextState::Warm,
        "registration reports the state cloned from the equivalent root"
    );
    assert_eq!(
        a.key, b.key,
        "equivalent roots retain one artifact identity"
    );
    assert_ne!(
        a.map_key, b.map_key,
        "mutable state must be checkout-specific"
    );
    assert!(matches!(
        graph.check(&b.map_key, |_| true, equivalent_hash),
        CacheVerdict::Hit { artifact_key } if artifact_key == artifact_a
    ));

    let changed_b = |path: &Path| {
        let bytes: &[u8] = if path.ends_with("lib.rs") {
            b"B changed"
        } else {
            b"same header"
        };
        Some(hash_bytes(bytes))
    };
    let artifact_b = graph
        .update(&b.map_key, scan("/worktree-b"), changed_b)
        .expect("B update must succeed");
    assert_ne!(artifact_a, artifact_b, "edited B needs a distinct artifact");

    assert!(matches!(
        graph.check(&a.map_key, |_| true, equivalent_hash),
        CacheVerdict::Hit { artifact_key } if artifact_key == artifact_a
    ));
    assert_eq!(graph.stats().context_count, 2);
}

#[test]
fn equivalent_rustc_worktree_rebases_env_dependencies() {
    let graph = DepGraph::new();
    let logical_key = ContextKey::from_raw([0x31; 32]);
    let env_names = vec!["DYLINT_METADATA".to_string()];
    let env_value = |_: &str| Some("same-metadata".to_string());

    let a = graph.register_rustc_with_key_and_root_result(
        logical_key,
        context("/rustc-env-a"),
        Some(NormalizedPath::from("/rustc-env-a")),
        Vec::new(),
        None,
    );
    let artifact_a = graph
        .update_with_env(
            &a.map_key,
            ScanResult {
                resolved: Vec::new(),
                unresolved: Vec::new(),
                has_computed: false,
            },
            equivalent_hash,
            &env_names,
            env_value,
        )
        .expect("A must become warm");

    let b = graph.register_rustc_with_key_and_root_result(
        logical_key,
        context("/rustc-env-b"),
        Some(NormalizedPath::from("/rustc-env-b")),
        Vec::new(),
        None,
    );
    assert!(b.rebased_from_equivalent_root);
    assert_eq!(b.state, ContextState::Warm);
    assert_eq!(
        graph.get_rustc_env_deps(&b.map_key),
        graph.get_rustc_env_deps(&a.map_key),
        "the rebased artifact key and its env inputs must stay together"
    );
    assert!(matches!(
        graph.check_with_env(&b.map_key, |_| true, equivalent_hash, env_value),
        CacheVerdict::Hit { artifact_key } if artifact_key == artifact_a
    ));
    assert!(
        matches!(
            graph.check_with_env(
                &b.map_key,
                |_| true,
                equivalent_hash,
                |_| Some("changed-metadata".to_string()),
            ),
            CacheVerdict::SourceChanged { artifact_key } if artifact_key != artifact_a
        ),
        "a changed compile-time env input must never reuse the old artifact key"
    );
}

/// Issue #1749: rustc uses `OUT_DIR` only to locate an included generated
/// source file. Identical source and generated bytes under sibling roots
/// should reuse the already-compiled artifact, rather than treating the
/// physical `OUT_DIR` spelling as a changed output input.
#[test]
fn perf_out_dir_include_only_reuses_equivalent_worktree_with_certificate() {
    let temp = tempfile::tempdir().expect("tempdir");
    let graph = DepGraph::new();
    let logical_key = ContextKey::from_raw([0x49; 32]);
    let mut sources = Vec::new();
    let mut roots = Vec::new();
    let mut generated_paths = Vec::new();
    let mut out_dirs = Vec::new();

    for name in ["worktree-a", "worktree-b"] {
        let root = temp.path().join(name);
        let source = root.join("src/lib.rs");
        let out_dir = root.join("target/release/build/libsqlite3-sys-test/out");
        let generated = out_dir.join("bindgen.rs");
        std::fs::create_dir_all(source.parent().expect("source parent")).expect("source dir");
        std::fs::create_dir_all(&out_dir).expect("generated dir");
        std::fs::write(
            &source,
            "include!(concat!(env!(\"OUT_DIR\"), \"/bindgen.rs\"));\n",
        )
        .expect("source");
        std::fs::write(&generated, "pub const BINDING: u32 = 7;\n").expect("generated");

        sources.push(source);
        generated_paths.push(generated);
        out_dirs.push(out_dir.to_string_lossy().into_owned());
        roots.push(root);
    }
    assert_ne!(out_dirs[0], out_dirs[1]);

    // The daemon supplies this stable value only after validating an audited
    // include-only crate. The graph must still key generated input bytes.
    let certified_out_dir = || Some("zccache:path-only-out-dir:test:v1".to_string());

    let hash_file = |path: &Path| Some(hash_bytes(&std::fs::read(path).expect("input file")));
    let a = graph.register_rustc_with_key_and_root_result(
        logical_key,
        CompileContext {
            source_file: NormalizedPath::new(&sources[0]),
            ..context(&roots[0].to_string_lossy())
        },
        Some(NormalizedPath::new(&roots[0])),
        Vec::new(),
        None,
    );
    let artifact_a = graph
        .update_with_env(
            &a.map_key,
            ScanResult {
                resolved: vec![NormalizedPath::new(&generated_paths[0])],
                unresolved: Vec::new(),
                has_computed: false,
            },
            hash_file,
            &["OUT_DIR".to_string()],
            |_| certified_out_dir(),
        )
        .expect("A must become warm");
    let b = graph.register_rustc_with_key_and_root_result(
        logical_key,
        CompileContext {
            source_file: NormalizedPath::new(&sources[1]),
            ..context(&roots[1].to_string_lossy())
        },
        Some(NormalizedPath::new(&roots[1])),
        Vec::new(),
        None,
    );
    assert!(b.rebased_from_equivalent_root);
    assert_eq!(b.state, ContextState::Warm);

    assert!(matches!(
        graph.check_with_env(&b.map_key, |_| true, hash_file, |_| certified_out_dir()),
        CacheVerdict::Hit { artifact_key } if artifact_key == artifact_a
    ));

    std::fs::write(&generated_paths[1], "pub const BINDING: u32 = 8;\n")
        .expect("change generated input");
    assert!(matches!(
        graph.check_with_env(&b.map_key, |_| true, hash_file, |_| certified_out_dir()),
        CacheVerdict::HeadersChanged { .. }
    ));
}

#[test]
fn perf_out_dir_embedded_value_must_not_reuse_equivalent_worktree() {
    let graph = DepGraph::new();
    let logical_key = ContextKey::from_raw([0x4a; 32]);
    let source = "pub const PATH: &str = env!(\"OUT_DIR\");\n";
    let hash_file = |_: &Path| Some(hash_bytes(source.as_bytes()));
    let a = graph.register_rustc_with_key_and_root_result(
        logical_key,
        context("/rustc-out-dir-a"),
        Some(NormalizedPath::from("/rustc-out-dir-a")),
        Vec::new(),
        None,
    );
    let artifact_a = graph
        .update_with_env(
            &a.map_key,
            ScanResult {
                resolved: Vec::new(),
                unresolved: Vec::new(),
                has_computed: false,
            },
            hash_file,
            &["OUT_DIR".to_string()],
            |_| Some("/rustc-out-dir-a/target/out".to_string()),
        )
        .expect("A must become warm");
    let b = graph.register_rustc_with_key_and_root_result(
        logical_key,
        context("/rustc-out-dir-b"),
        Some(NormalizedPath::from("/rustc-out-dir-b")),
        Vec::new(),
        None,
    );
    assert!(b.rebased_from_equivalent_root);
    // The embedded OUT_DIR differs from A's, so B must never be handed A's
    // artifact key: the key for B's own value is looked up (and compiled on a
    // miss).
    assert!(matches!(
        graph.check_with_env(
            &b.map_key,
            |_| true,
            hash_file,
            |_| { Some("/rustc-out-dir-b/target/out".to_string()) }
        ),
        CacheVerdict::SourceChanged { artifact_key } if artifact_key != artifact_a
    ));
    let (verdict, reason) = graph.check_diagnostic_with_env(
        &b.map_key,
        |_| true,
        hash_file,
        |_| Some("/rustc-out-dir-b2/target/out".to_string()),
    );
    assert!(matches!(
        verdict,
        CacheVerdict::SourceChanged { artifact_key } if artifact_key != artifact_a
    ));
    assert!(reason.starts_with("rustc env dependency values changed"));
}

#[test]
fn registration_reports_existing_stale_state_without_an_extra_lookup() {
    let graph = DepGraph::new();
    let root = NormalizedPath::from("/stale-worktree");
    let first = graph.register_with_root_result(context("/stale-worktree"), Some(root.clone()));
    graph
        .update(&first.map_key, scan("/stale-worktree"), equivalent_hash)
        .expect("context must become warm");
    assert!(graph.mark_stale(&first.map_key));

    let refreshed = graph.register_with_root_result(context("/stale-worktree"), Some(root));
    assert_eq!(refreshed.map_key, first.map_key);
    assert_eq!(refreshed.state, ContextState::Stale);
}

#[test]
fn concurrent_equivalent_registration_keeps_independent_instances() {
    let graph = Arc::new(DepGraph::new());
    let barrier = Arc::new(Barrier::new(2));
    let mut joins = Vec::new();
    for root in ["/concurrent-a", "/concurrent-b"] {
        let graph = Arc::clone(&graph);
        let barrier = Arc::clone(&barrier);
        joins.push(std::thread::spawn(move || {
            let registration =
                graph.register_with_root_result(context(root), Some(NormalizedPath::from(root)));
            barrier.wait();
            graph
                .update(&registration.map_key, scan(root), equivalent_hash)
                .expect("concurrent update must succeed");
            registration
        }));
    }
    let first = joins.remove(0).join().unwrap();
    let second = joins.remove(0).join().unwrap();
    assert_eq!(first.key, second.key);
    assert_ne!(first.map_key, second.map_key);
    assert_eq!(graph.stats().context_count, 2);
    assert_eq!(graph.get_state(&first.map_key), Some(ContextState::Warm));
    assert_eq!(graph.get_state(&second.map_key), Some(ContextState::Warm));
}

#[test]
fn equivalent_variant_bound_evicts_to_a_conservative_miss() {
    // zackees/soldr#2436 D11: the bound is resolver-driven (default 16,
    // ZCCACHE_MAX_EQUIVALENT_CONTEXTS override); register one past it.
    let limit = crate::graph::register::max_equivalent_contexts();
    let graph = DepGraph::new();
    let mut registrations = Vec::new();
    for index in 0..=limit {
        let root = format!("/evict-{index}");
        let registration = graph
            .register_with_root_result(context(&root), Some(NormalizedPath::from(root.as_str())));
        graph.update(&registration.map_key, scan(&root), equivalent_hash);
        registrations.push(registration);
    }
    assert_eq!(graph.stats().context_count, limit);
    assert!(matches!(
        graph.check(&registrations[0].map_key, |_| true, equivalent_hash),
        CacheVerdict::Cold
    ));
    for registration in registrations.iter().skip(1) {
        assert_eq!(
            graph.get_state(&registration.map_key),
            Some(ContextState::Warm)
        );
    }
}

#[test]
fn rustc_metadata_compatibility_aliases_are_checkout_specific() {
    let graph = DepGraph::new();
    let logical_key = ContextKey::from_raw([0x11; 32]);
    let compat_key = ContextKey::from_raw([0x22; 32]);
    let root_a = NormalizedPath::from("/compat-a");
    let root_b = NormalizedPath::from("/compat-b");

    let a = graph.register_rustc_with_key_and_root_result(
        logical_key,
        context("/compat-a"),
        Some(root_a),
        Vec::new(),
        Some(compat_key),
    );
    let b = graph.register_rustc_with_key_and_root_result(
        logical_key,
        context("/compat-b"),
        Some(root_b),
        Vec::new(),
        Some(compat_key),
    );

    let alias_a = a.metadata_compat_map_key.expect("A compat alias");
    let alias_b = b.metadata_compat_map_key.expect("B compat alias");
    assert_eq!(
        alias_a,
        DepGraph::rustc_metadata_compat_map_key(
            compat_key,
            &context("/compat-a").source_file,
            Some(&NormalizedPath::from("/compat-a")),
        )
    );
    assert_eq!(
        alias_b,
        DepGraph::rustc_metadata_compat_map_key(
            compat_key,
            &context("/compat-b").source_file,
            Some(&NormalizedPath::from("/compat-b")),
        )
    );
    assert_ne!(alias_a, alias_b);
    assert_eq!(
        graph
            .rustc_check_metadata_compat
            .get(&alias_a)
            .map(|entry| *entry),
        Some(a.map_key)
    );
    assert_eq!(
        graph
            .rustc_check_metadata_compat
            .get(&alias_b)
            .map(|entry| *entry),
        Some(b.map_key)
    );
}

/// #1806: `CARGO_PKG_*` values a crate reads are env-deps of one context, not
/// part of its key. Flipping such a value back must point at the artifact key
/// built earlier for it (so a stored artifact hits) instead of forcing a
/// recompile, and a value never built must get its own key.
#[test]
fn env_dep_value_flip_returns_the_earlier_artifact_key() {
    let graph = DepGraph::new();
    let logical_key = ContextKey::from_raw([0x52; 32]);
    let names = vec!["CARGO_PKG_VERSION".to_string()];
    let scan_result = || ScanResult {
        resolved: Vec::new(),
        unresolved: Vec::new(),
        has_computed: false,
    };
    let env_of = |version: &'static str| move |_: &str| Some(version.to_string());
    let a = graph.register_rustc_with_key_and_root_result(
        logical_key,
        context("/flip"),
        Some(NormalizedPath::from("/flip")),
        Vec::new(),
        None,
    );
    let key_v1 = graph
        .update_with_env(
            &a.map_key,
            scan_result(),
            equivalent_hash,
            &names,
            env_of("1.0.0"),
        )
        .expect("v1 compile becomes warm");
    assert!(matches!(
        graph.check_with_env(&a.map_key, |_| true, equivalent_hash, env_of("1.0.0")),
        CacheVerdict::Hit { artifact_key } if artifact_key == key_v1
    ));

    let CacheVerdict::SourceChanged {
        artifact_key: key_v2,
    } = graph.check_with_env(&a.map_key, |_| true, equivalent_hash, env_of("2.0.0"))
    else {
        panic!("a changed env-dep value must look up its own key");
    };
    assert_ne!(key_v1, key_v2, "a new value must never reuse the old key");
    let compiled_v2 = graph
        .update_with_env(
            &a.map_key,
            scan_result(),
            equivalent_hash,
            &names,
            env_of("2.0.0"),
        )
        .expect("v2 compile becomes warm");
    assert_eq!(compiled_v2, key_v2, "write side agrees with the read side");

    assert!(matches!(
        graph.check_with_env(&a.map_key, |_| true, equivalent_hash, env_of("1.0.0")),
        CacheVerdict::SourceChanged { artifact_key } if artifact_key == key_v1
    ));
    assert!(
        matches!(
            graph.check_with_env(&a.map_key, |_| true, equivalent_hash, env_of("1.0.0")),
            CacheVerdict::Hit { artifact_key } if artifact_key == key_v1
        ),
        "the env snapshot must follow the flip so the next check is a plain hit"
    );
}

/// soldr#4017: a workspace crate's context is registered once per checkout
/// (the checkout is its key root), and an instance can stay `Cold` forever
/// -- a request served by another path or a compile that never updated the
/// graph. A later checkout must rebase from a *warm* equivalent instance, not
/// whichever instance happens to be oldest, or every fresh checkout inherits
/// `Cold` and misses (`context_not_found`) although an equivalent checkout
/// holds a valid artifact.
#[test]
fn equivalent_root_rebases_from_a_warm_instance_not_the_oldest_cold_one() {
    let graph = DepGraph::new();
    let logical_key = ContextKey::from_raw([0x40; 32]);
    let register = |root: &str| {
        graph.register_rustc_with_key_and_root_result(
            logical_key,
            context(root),
            Some(NormalizedPath::from(root)),
            Vec::new(),
            None,
        )
    };
    let no_includes = || ScanResult {
        resolved: Vec::new(),
        unresolved: Vec::new(),
        has_computed: false,
    };

    let stale = register("/checkout-stale");
    assert_eq!(stale.state, ContextState::Cold);

    let warm = register("/checkout-warm");
    let artifact = graph
        .update(&warm.map_key, no_includes(), equivalent_hash)
        .expect("the warm checkout's compile must update its instance");

    let fresh = register("/checkout-fresh");
    assert!(fresh.rebased_from_equivalent_root);
    assert_eq!(
        fresh.state,
        ContextState::Warm,
        "a fresh checkout must inherit the warm equivalent instance"
    );
    assert!(matches!(
        graph.check(&fresh.map_key, |_| true, equivalent_hash),
        CacheVerdict::Hit { artifact_key } if artifact_key == artifact
    ));
}

/// `T1-3`: registering a registry crate outside `key_root` from 8 distinct
/// worktrees with 100 externs each must share ONE root-independent
/// `ContextEntry` (`context_count == 1`), concurrent worktrees must both hit
/// without clobbering each other's extern path lists, and snapshot size must
/// stay bounded regardless of worktree count or extern path length.
#[test]
fn registry_crate_shares_single_context_entry_across_8_worktrees_and_compact_snapshot() {
    let temp = tempfile::tempdir().expect("tempdir");
    let graph = DepGraph::new();
    let logical_key = ContextKey::from_raw([0x57; 32]);
    let registry_root = "/home/user/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/foo-1.0.0";
    let make_externs = |wt_idx: usize| -> Vec<(String, NormalizedPath)> {
        (0..100)
            .map(|i| {
                (
                    format!("dep_{i:03}"),
                    NormalizedPath::from(format!(
                        "/worktrees/wt-{wt_idx}/target/debug/deps/libdep_{i:03}-0123456789abcdef.rmeta"
                    )),
                )
            })
            .collect()
    };

    let mut regs: Vec<super::ContextRegistration> = Vec::new();
    for wt_idx in 0..8 {
        let root = NormalizedPath::from(format!("/worktrees/wt-{wt_idx}"));
        let reg = graph.register_rustc_with_key_and_root_result(
            logical_key,
            context(registry_root),
            Some(root),
            make_externs(wt_idx),
            None,
        );
        if wt_idx == 0 {
            let artifact = graph
                .update(
                    &reg.map_key,
                    ScanResult {
                        resolved: Vec::new(),
                        unresolved: Vec::new(),
                        has_computed: false,
                    },
                    equivalent_hash,
                )
                .expect("first worktree warms shared registry entry");
            assert_eq!(graph.get_state(&reg.map_key), Some(ContextState::Warm));
            let _ = artifact;
        } else {
            assert_eq!(reg.state, ContextState::Warm);
            assert_eq!(reg.map_key, regs[0].map_key);
        }
        regs.push(reg);
    }

    assert_eq!(
        graph.stats().context_count,
        1,
        "registry crate across 8 worktrees must share 1 ContextEntry"
    );

    // Concurrent check: wt-0's per-request hash map only knows wt-0's extern paths,
    // even though wt-7 registered last.
    let wt0_hash = |path: &Path| {
        let s = path.to_string_lossy();
        if s.contains("/wt-0/") || s.starts_with(registry_root) {
            equivalent_hash(path)
        } else {
            None
        }
    };
    assert!(
        matches!(
            graph.check(&regs[0].map_key, |_| true, wt0_hash),
            CacheVerdict::Hit { .. }
        ),
        "wt-0 must still hit after wt-7 registered its own extern paths"
    );

    let snap_path = temp.path().join("depgraph.bin");
    crate::snapshot::save_to_file(&graph, &snap_path).expect("save snapshot");
    let size = std::fs::metadata(&snap_path).expect("metadata").len();
    assert!(
        size < 4096,
        "snapshot must not persist 100 redundant rustc_externs paths; got {size} bytes"
    );
}

/// `LINT-07`: churning 40+ cold worktree/lane registrations must never evict
/// an active warm template from `equivalent_contexts`.
#[test]
fn equivalent_contexts_preserves_warm_template_across_40_cold_churns() {
    let graph = DepGraph::new();
    let warm_root = NormalizedPath::from("/wt-warm-main");
    let warm = graph.register_with_root_result(context("/wt-warm-main"), Some(warm_root));
    let artifact = graph
        .update(&warm.map_key, scan("/wt-warm-main"), equivalent_hash)
        .expect("warm");

    // Simulate 40 abandoned/cold lane registrations.
    for i in 0..40 {
        let root = format!("/wt-cold-{i}");
        let reg = graph
            .register_with_root_result(context(&root), Some(NormalizedPath::from(root.as_str())));
        // Force Cold state on the new instance (e.g., abandoned or failed compile).
        if let Some(mut entry) = graph.contexts.get_mut(&reg.map_key) {
            entry.state = ContextState::Cold;
        }
    }

    assert_eq!(
        graph.get_state(&warm.map_key),
        Some(ContextState::Warm),
        "warm template must survive 40 cold worktree churns"
    );
    let newcomer = graph.register_with_root_result(
        context("/wt-newcomer"),
        Some(NormalizedPath::from("/wt-newcomer")),
    );
    assert_eq!(newcomer.state, ContextState::Warm);
    assert!(matches!(
        graph.check(&newcomer.map_key, |_| true, equivalent_hash),
        CacheVerdict::Hit { artifact_key } if artifact_key == artifact
    ));
}

/// `BS-05`: dual-root C/C++ DepGraph hit across sibling worktrees and
/// different Cargo build-script unit hashes (both in-tree and external OUT_DIR).
#[test]
fn dual_root_cc_worktree_source_with_out_dir_include_hits_across_worktrees_and_hashes() {
    let graph = DepGraph::new();
    let make_cc = |wt: &str, out_dir: &str| CompileContext {
        source_file: NormalizedPath::from(format!("{wt}/rust/obs-c-oracle/oracle/foo.c")),
        include_search: IncludeSearchPaths {
            user: vec![NormalizedPath::from(format!("{out_dir}/gen"))],
            ..Default::default()
        },
        defines: Vec::new(),
        undefines: Vec::new(),
        flags: vec![
            format!("-ffile-prefix-map={wt}=."),
            format!("-ffile-prefix-map={out_dir}=/zccache-out-dir"),
        ],
        force_includes: Vec::new(),
        unknown_flags: Vec::new(),
        compiler_hash: hash_bytes(b"cc-test"),
    };

    let out_a = "/wt-a/target/debug/build/obs-c-oracle/1111111111111111/out";
    let out_b = "/wt-b/target/lint-targets/clippy/debug/build/obs-c-oracle/2222222222222222/out";
    let out_ext = "/ext-target/release/build/obs-c-oracle-3333333333333333/out";

    let reg_a = graph
        .register_with_root_result(make_cc("/wt-a", out_a), Some(NormalizedPath::from("/wt-a")));
    let art_a = graph
        .update(
            &reg_a.map_key,
            ScanResult {
                resolved: vec![NormalizedPath::from(format!("{out_a}/gen/defs.h"))],
                unresolved: Vec::new(),
                has_computed: false,
            },
            equivalent_hash,
        )
        .expect("A warm");

    // Sibling worktree + different in-tree target dir + different build-script hash.
    let reg_b = graph
        .register_with_root_result(make_cc("/wt-b", out_b), Some(NormalizedPath::from("/wt-b")));
    assert_eq!(reg_a.key, reg_b.key);
    assert_eq!(reg_b.state, ContextState::Warm);
    assert_eq!(
        graph.get_includes(&reg_b.map_key),
        Some(vec![NormalizedPath::from(format!("{out_b}/gen/defs.h"))]),
        "recorded OUT_DIR header must rebase to B's new OUT_DIR"
    );
    assert!(matches!(
        graph.check(&reg_b.map_key, |_| true, equivalent_hash),
        CacheVerdict::Hit { artifact_key } if artifact_key == art_a
    ));

    // Sibling worktree + external OUT_DIR.
    let reg_ext = graph.register_with_root_result(
        make_cc("/wt-c", out_ext),
        Some(NormalizedPath::from("/wt-c")),
    );
    assert_eq!(reg_a.key, reg_ext.key);
    assert_eq!(reg_ext.state, ContextState::Warm);
    assert_eq!(
        graph.get_includes(&reg_ext.map_key),
        Some(vec![NormalizedPath::from(format!("{out_ext}/gen/defs.h"))]),
        "recorded OUT_DIR header must rebase to external OUT_DIR"
    );
    assert!(matches!(
        graph.check(&reg_ext.map_key, |_| true, equivalent_hash),
        CacheVerdict::Hit { artifact_key } if artifact_key == art_a
    ));
}

/// `A4-08`: `DepGraph::evict_contexts` and `DepGraph::clear` must purge
/// `rustc_extern_variants` so evicted/cleared external crates never leak or
/// inherit stale pre-clear extern path variants.
#[test]
fn evict_contexts_and_clear_purge_rustc_extern_variants() {
    let graph = DepGraph::new();
    let logical_key = ContextKey::from_raw([0xa8; 32]);
    let ext_ctx = CompileContext {
        source_file: NormalizedPath::from("/cargo/registry/src/serde/src/lib.rs"),
        include_search: IncludeSearchPaths::default(),
        defines: Vec::new(),
        undefines: Vec::new(),
        flags: Vec::new(),
        force_includes: Vec::new(),
        unknown_flags: Vec::new(),
        compiler_hash: hash_bytes(b"rustc-a408"),
    };
    let reg = graph.register_rustc_with_key_and_root_result(
        logical_key,
        ext_ctx.clone(),
        Some(NormalizedPath::from("/wt-a")),
        vec![(
            "proc_macro2".into(),
            NormalizedPath::from("/wt-a/target/debug/deps/libproc_macro2-111.rmeta"),
        )],
        None,
    );
    assert_eq!(graph.rustc_extern_variants_len(), 1);

    graph.evict_contexts(&[reg.map_key]);
    assert_eq!(
        graph.rustc_extern_variants_len(),
        0,
        "evict_contexts must purge rustc_extern_variants"
    );

    let reg2 = graph.register_rustc_with_key_and_root_result(
        logical_key,
        ext_ctx,
        Some(NormalizedPath::from("/wt-b")),
        vec![(
            "proc_macro2".into(),
            NormalizedPath::from("/wt-b/target/debug/deps/libproc_macro2-222.rmeta"),
        )],
        None,
    );
    assert_eq!(graph.rustc_extern_variants_len(), 1);
    assert_eq!(graph.rustc_extern_variant_count_for(&reg2.map_key), 1);

    graph.clear();
    assert_eq!(
        graph.rustc_extern_variants_len(),
        0,
        "clear must purge rustc_extern_variants"
    );
}

/// `A4-08`: two concurrent lanes in the SAME worktree with distinct target dirs
/// (`target/debug/deps` vs `target/lint-targets/clippy/debug/deps`) must not
/// clobber each other's extern path variants or cause `update_with_env` to
/// return `None` and silently drop the compiled artifact.
#[test]
fn same_worktree_multi_target_dir_lanes_do_not_clobber_extern_variants_or_drop_updates() {
    let graph = DepGraph::new();
    let logical_key = ContextKey::from_raw([0xa9; 32]);
    let worktree = Some(NormalizedPath::from("/wt-same"));
    let ext_ctx = CompileContext {
        source_file: NormalizedPath::from("/cargo/registry/src/serde/src/lib.rs"),
        include_search: IncludeSearchPaths::default(),
        defines: Vec::new(),
        undefines: Vec::new(),
        flags: Vec::new(),
        force_includes: Vec::new(),
        unknown_flags: Vec::new(),
        compiler_hash: hash_bytes(b"rustc-a408-lanes"),
    };
    let lane1_extern = NormalizedPath::from("/wt-same/target/debug/deps/libdep-1.rmeta");
    let lane2_extern =
        NormalizedPath::from("/wt-same/target/lint-targets/clippy/debug/deps/libdep-1.rmeta");
    let lane1_externs = vec![("dep".to_string(), lane1_extern.clone())];
    let lane2_externs = vec![("dep".to_string(), lane2_extern.clone())];

    let reg1 = graph.register_rustc_with_key_and_root_result(
        logical_key,
        ext_ctx.clone(),
        worktree.clone(),
        lane1_externs.clone(),
        None,
    );
    let reg2 = graph.register_rustc_with_key_and_root_result(
        logical_key,
        ext_ctx,
        worktree,
        lane2_externs.clone(),
        None,
    );
    assert_eq!(reg1.map_key, reg2.map_key, "shared T1-3 external context");
    assert_eq!(
        graph.rustc_extern_variant_count_for(&reg1.map_key),
        2,
        "same-worktree distinct target-dir lanes must keep separate extern variants"
    );

    // Lane 1 hashes ONLY its own target-dir extern (simulating its own request hash_map).
    let lane1_hash = |p: &Path| {
        if p == Path::new("/cargo/registry/src/serde/src/lib.rs") {
            Some(hash_bytes(b"serde-src"))
        } else if p == lane1_extern.as_path() {
            Some(hash_bytes(b"dep-bytes"))
        } else {
            None
        }
    };
    let art1 = graph
        .update_with_env(
            &reg1.map_key,
            ScanResult {
                resolved: Vec::new(),
                unresolved: Vec::new(),
                has_computed: false,
            },
            lane1_hash,
            &[],
            |_| None,
        )
        .expect("lane 1 update must NOT silently drop its artifact after lane 2 registered");

    // And explicit request-extern check for lane 1 hits with the same artifact key.
    let (verdict, _reason) = graph.check_diagnostic_with_env_and_externs(
        &reg1.map_key,
        |_| true,
        lane1_hash,
        |_| None,
        Some(&lane1_externs),
    );
    assert!(
        matches!(verdict, CacheVerdict::Hit { artifact_key } if artifact_key == art1),
        "lane 1 must hit with its own externs, got {verdict:?}"
    );
}

/// `A4-01`: atomic in-place rebasing preserves `key_root`, preserves
/// `rustc_check_metadata_compat`, avoids eviction, and is idempotent under
/// concurrent sibling waiters.
#[test]
fn rebase_cold_instance_in_place_is_idempotent_and_preserves_key_root_and_compat() {
    let graph = DepGraph::new();
    let logical_key = ContextKey::from_raw([0xa1; 32]);
    let compat_key = ContextKey::from_raw([0xc1; 32]);
    let root_a = NormalizedPath::from("/wt-coalesce-a");
    let root_b = NormalizedPath::from("/wt-coalesce-b");
    let externs_a = vec![(
        "dep".to_string(),
        NormalizedPath::from("/wt-coalesce-a/target/deps/libdep.rmeta"),
    )];
    let externs_b = vec![(
        "dep".to_string(),
        NormalizedPath::from("/wt-coalesce-b/target/deps/libdep.rmeta"),
    )];

    let reg_a = graph.register_rustc_with_key_and_root_result(
        logical_key,
        context("/wt-coalesce-a"),
        Some(root_a),
        externs_a,
        Some(compat_key),
    );
    let reg_b = graph.register_rustc_with_key_and_root_result(
        logical_key,
        context("/wt-coalesce-b"),
        Some(root_b.clone()),
        externs_b.clone(),
        Some(compat_key),
    );
    assert_eq!(reg_b.state, ContextState::Cold);

    // Leader A compiles and warms its context.
    let art_a = graph
        .update(&reg_a.map_key, scan("/wt-coalesce-a"), equivalent_hash)
        .expect("leader A warm");

    // Waiter B1 rebases in place; Waiter B2 rebases concurrently right after.
    let r1 = graph.rebase_cold_instance_in_place(
        reg_b.map_key,
        logical_key,
        Some(&externs_b),
        Some(compat_key),
    );
    let r2 = graph.rebase_cold_instance_in_place(
        reg_b.map_key,
        logical_key,
        Some(&externs_b),
        Some(compat_key),
    );
    assert_eq!(r1, super::RebaseOutcome::Rebased);
    assert_eq!(r2, super::RebaseOutcome::AlreadyWarm);
    assert_eq!(
        graph.get_key_root(&reg_b.map_key),
        Some(root_b.clone()),
        "key_root must never become None after in-place rebase"
    );
    assert!(matches!(
        graph.check(&reg_b.map_key, |_| true, equivalent_hash),
        CacheVerdict::Hit { artifact_key } if artifact_key == art_a
    ));

    // Check-style metadata compat alias for worktree B must remain intact!
    let compat_map_b = DepGraph::rustc_metadata_compat_map_key(
        compat_key,
        &NormalizedPath::from("/wt-coalesce-b/src/lib.rs"),
        Some(&root_b),
    );
    let (compat_verdict, reason, actual) = graph.check_rustc_metadata_compat_diagnostic(
        &compat_map_b,
        &externs_b,
        |_| true,
        equivalent_hash,
    );
    assert!(
        matches!(compat_verdict, CacheVerdict::Hit { artifact_key } if artifact_key == art_a),
        "metadata compat alias must survive coalesce rebase: {reason}"
    );
    assert_eq!(actual, Some(reg_b.map_key));
}

/// `A4-11`: symlinked worktree root (`/var/wt -> /real/wt`) paired with a
/// canonical `source_file` (`/real/wt/src/lib.rs`) must normalize as project-
/// relative (not leaking absolute paths) and classify as worktree-local (not
/// `"external-source"`).
#[cfg(unix)]
#[test]
fn symlinked_worktree_root_normalizes_local_source_and_instance_key() {
    let dir = tempfile::tempdir().unwrap();
    let real_wt = dir.path().join("real-wt");
    let link_wt = dir.path().join("link-wt");
    std::fs::create_dir_all(real_wt.join("src")).unwrap();
    let real_src = real_wt.join("src/lib.rs");
    std::fs::write(&real_src, "pub fn ok() {}\n").unwrap();
    std::os::unix::fs::symlink(&real_wt, &link_wt).unwrap();

    let canonical_src = std::fs::canonicalize(&real_src).unwrap();
    let normalized =
        super::super::context::normalize_key_path(&canonical_src, Some(link_wt.as_path()));
    assert_eq!(
        normalized, "src/lib.rs",
        "canonical source under symlinked key_root must normalize relative, not leak absolute path"
    );

    // Register two sibling symlinked worktrees pointing to distinct real dirs:
    // both must get distinct worktree-local instance keys (not collapse into `"external-source"`).
    let real_wt2 = dir.path().join("real-wt-2");
    let link_wt2 = dir.path().join("link-wt-2");
    std::fs::create_dir_all(real_wt2.join("src")).unwrap();
    let real_src2 = real_wt2.join("src/lib.rs");
    std::fs::write(&real_src2, "pub fn ok() {}\n").unwrap();
    std::os::unix::fs::symlink(&real_wt2, &link_wt2).unwrap();

    let graph = DepGraph::new();
    let logical = ContextKey::from_raw([0xa4; 32]);
    let ctx1 = CompileContext {
        source_file: NormalizedPath::new(&canonical_src),
        include_search: IncludeSearchPaths::default(),
        defines: Vec::new(),
        undefines: Vec::new(),
        flags: Vec::new(),
        force_includes: Vec::new(),
        unknown_flags: Vec::new(),
        compiler_hash: hash_bytes(b"rustc-symlink"),
    };
    let reg1 = graph.register_with_key_and_root_result(
        logical,
        ctx1,
        Some(NormalizedPath::new(&link_wt)),
    );
    // Verify the instance key for canonical_src + link_wt is NOT equal to an external-source key.
    let ext_key = super::ContextInstanceKey::new(
        logical,
        &NormalizedPath::new(&canonical_src),
        Some(&NormalizedPath::new(&link_wt2)),
    )
    .map_key();
    assert_ne!(
        reg1.map_key, ext_key,
        "local source under symlinked worktree must not collapse into external-source instance key"
    );
}
