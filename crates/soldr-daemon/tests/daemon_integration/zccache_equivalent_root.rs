//! soldr#4017 & soldr#5762 (`T1-3`): a fresh checkout must reuse a *warm*
//! equivalent-root context (workspace crates rebase from a warm sibling rather
//! than an abandoned cold one; external registry crates share one
//! root-independent context entry across checkouts).
//!
//! Soldr pins `ZCCACHE_WORKTREE_ROOT` to the checkout. For workspace crates,
//! each checkout registers its own instance sharing one logical
//! (root-normalized) key; a fresh checkout rebases its state from an existing
//! instance via `DepGraph::best_equivalent_candidate` (zccache#2034) so a
//! `Cold` abandoned checkout cannot poison a fresh checkout while a warm
//! sibling exists. For external registry crates outside `key_root` (`T1-3`,
//! soldr#5762), all checkouts share one root-independent `ContextEntry`
//! directly.

use std::path::Path;

use zccache::core::NormalizedPath;
use zccache::depgraph::{
    CacheVerdict, CompileContext, ContextKey, ContextState, DepGraph, ScanResult,
};
use zccache::hash::{hash_bytes, ContentHash};

const REGISTRY_SOURCE: &str = "/registry/src/index.crates.io-0000/regdep-1.0.0/src/lib.rs";

fn context_for(source_file: NormalizedPath) -> CompileContext {
    CompileContext {
        source_file,
        include_search: Default::default(),
        defines: Vec::new(),
        undefines: Vec::new(),
        flags: Vec::new(),
        force_includes: Vec::new(),
        unknown_flags: Vec::new(),
        compiler_hash: hash_bytes(b"soldr-4017-rustc"),
    }
}

fn workspace_context(checkout: &str) -> CompileContext {
    context_for(NormalizedPath::from(
        format!("{checkout}/src/lib.rs").as_str(),
    ))
}

fn registry_context() -> CompileContext {
    context_for(NormalizedPath::from(REGISTRY_SOURCE))
}

fn same_content(path: &Path) -> Option<ContentHash> {
    Some(hash_bytes(
        path.file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .as_bytes(),
    ))
}

#[test]
fn fresh_checkout_inherits_the_warm_equivalent_context_not_a_cold_one() {
    let graph = DepGraph::new();
    let logical_key = ContextKey::from_raw([0x17; 32]);
    let register = |checkout: &str| {
        graph.register_rustc_with_key_and_root_result(
            logical_key,
            workspace_context(checkout),
            Some(NormalizedPath::from(checkout)),
            Vec::new(),
            None,
        )
    };

    // A checkout whose compile never updated the graph stays Cold.
    let abandoned = register("/checkouts/abandoned");
    assert_eq!(abandoned.state, ContextState::Cold);

    // Another checkout compiles the crate and holds a valid artifact.
    let warm = register("/checkouts/warm");
    let artifact = graph
        .update(
            &warm.map_key,
            ScanResult {
                resolved: Vec::new(),
                unresolved: Vec::new(),
                has_computed: false,
            },
            same_content,
        )
        .expect("the warm checkout's compile updates its context");

    let fresh = register("/checkouts/fresh");
    assert!(fresh.rebased_from_equivalent_root);
    assert_eq!(
        fresh.state,
        ContextState::Warm,
        "a fresh checkout must rebase from the warm sibling, not the cold one"
    );
    assert!(
        matches!(
            graph.check(&fresh.map_key, |_| true, same_content),
            CacheVerdict::Hit { artifact_key } if artifact_key == artifact
        ),
        "the fresh checkout must hit the warm sibling's artifact"
    );
}

#[test]
fn registry_crate_shares_single_warm_context_across_checkouts() {
    let graph = DepGraph::new();
    let logical_key = ContextKey::from_raw([0x18; 32]);
    let register = |checkout: &str| {
        graph.register_rustc_with_key_and_root_result(
            logical_key,
            registry_context(),
            Some(NormalizedPath::from(checkout)),
            Vec::new(),
            None,
        )
    };

    let abandoned = register("/checkouts/abandoned");
    assert_eq!(abandoned.state, ContextState::Cold);

    let warm = register("/checkouts/warm");
    assert_eq!(warm.map_key, abandoned.map_key);
    let artifact = graph
        .update(
            &warm.map_key,
            ScanResult {
                resolved: Vec::new(),
                unresolved: Vec::new(),
                has_computed: false,
            },
            same_content,
        )
        .expect("the warm checkout's compile updates the shared registry context");

    let fresh = register("/checkouts/fresh");
    assert_eq!(fresh.map_key, warm.map_key);
    assert_eq!(graph.stats().context_count, 1);
    assert_eq!(
        fresh.state,
        ContextState::Warm,
        "a fresh checkout must reuse the shared warm registry context"
    );
    assert!(
        matches!(
            graph.check(&fresh.map_key, |_| true, same_content),
            CacheVerdict::Hit { artifact_key } if artifact_key == artifact
        ),
        "the fresh checkout must hit the shared registry artifact"
    );
}
