//! Context registration methods for [`DepGraph`].
//!
//! Carved out of `mod.rs` to keep each file under the 1k-LOC guard.

use std::path::Path;

use zccache_core::NormalizedPath;

use super::super::context::{
    compute_context_key_with, strip_root_prefix_canonical_aware, CompileContext, ContextKey,
};
use super::super::snapshot::now_unix_ms;
use super::{
    extract_cc_out_dir_roots_map, rebase_context_path, ContextEntry, ContextRegistration,
    ContextState, DepGraph, ExternVariantLaneKey, RebaseOutcome,
};

impl DepGraph {
    /// Register a compilation context. Returns the context key.
    /// If the context already exists, returns the existing key.
    pub fn register(&self, ctx: CompileContext) -> ContextKey {
        self.register_with_root(ctx, None)
    }

    /// Register a compilation context with an optional key root used to
    /// normalize project-local paths across workspace renames.
    /// Variant of [`Self::register_with_root`] that folds an optional
    /// `worktree_salt` into the context key (issue #474). Used by the
    /// multi-file compile path when `keys::requires_worktree_in_key` is
    /// true for the unit. Returns only the resulting [`ContextKey`].
    pub fn register_with_root_and_salt(
        &self,
        ctx: CompileContext,
        key_root: Option<NormalizedPath>,
        worktree_salt: Option<&Path>,
    ) -> ContextKey {
        self.register_with_root_and_salt_result(ctx, key_root, worktree_salt)
            .key
    }

    pub fn register_with_root(
        &self,
        ctx: CompileContext,
        key_root: Option<NormalizedPath>,
    ) -> ContextKey {
        self.register_with_root_result(ctx, key_root).key
    }

    pub fn register_with_root_result(
        &self,
        ctx: CompileContext,
        key_root: Option<NormalizedPath>,
    ) -> ContextRegistration {
        self.register_with_root_and_salt_result(ctx, key_root, None)
    }

    /// Issue #474: variant of [`Self::register_with_root_result`] that folds an
    /// optional `worktree_salt` into the context key. Used by the C/C++
    /// compile pipeline when `keys::requires_worktree_in_key` returns true
    /// (PCH builds + MSVC), so the resulting cache entry is scoped to one
    /// worktree and can't be served to a sibling clone whose embedded
    /// paths would diverge from the artifact's.
    pub fn register_with_root_and_salt_result(
        &self,
        ctx: CompileContext,
        key_root: Option<NormalizedPath>,
        worktree_salt: Option<&Path>,
    ) -> ContextRegistration {
        let key =
            compute_context_key_with(&ctx, key_root.as_deref(), worktree_salt, |path, root| {
                self.cached_normalize_key_path(path, root)
            });
        // Diagnostic for the warm-multi context_not_found investigation
        // (#1154 stabilization, PR #1198): log every key input so cold and
        // warm daemons' computations can be diffed from captured test output.
        tracing::debug!(
            key = %key.hash().to_hex(),
            source_file = %ctx.source_file.to_string_lossy(),
            key_root = ?key_root.as_ref().map(|p| p.to_string_lossy().into_owned()),
            worktree_salt = ?worktree_salt,
            system = ?ctx.include_search.system,
            user = ?ctx.include_search.user,
            defines = ?ctx.defines,
            undefines = ?ctx.undefines,
            flags = ?ctx.flags,
            unknown_flags = ?ctx.unknown_flags,
            force_includes = ?ctx.force_includes,
            "register_with_root_and_salt"
        );
        self.register_with_key_and_root_result(key, ctx, key_root)
    }

    /// Register a compilation context with a precomputed key.
    ///
    /// Used for Rustc compilations where the context key is computed from
    /// `RustcCompileContext` (different domain tag) but the dep_graph stores
    /// a `CompileContext` with the source file path for freshness checks.
    pub fn register_with_key(&self, key: ContextKey, ctx: CompileContext) -> ContextKey {
        self.register_with_key_and_root(key, ctx, None)
    }

    pub fn register_with_key_and_root(
        &self,
        key: ContextKey,
        ctx: CompileContext,
        key_root: Option<NormalizedPath>,
    ) -> ContextKey {
        self.register_with_key_and_root_result(key, ctx, key_root)
            .key
    }

    pub fn register_with_key_and_root_result(
        &self,
        key: ContextKey,
        ctx: CompileContext,
        key_root: Option<NormalizedPath>,
    ) -> ContextRegistration {
        let registration = self.register_context_entry(key, ctx, key_root);
        self.rustc_externs.remove(&registration.map_key);
        self.rustc_extern_variants.remove(&registration.map_key);
        self.queue_registration(registration)
    }

    /// Derive the checkout-specific map key used by rustc metadata aliases.
    #[must_use]
    pub fn rustc_metadata_compat_map_key(
        compat_key: ContextKey,
        source_file: &NormalizedPath,
        key_root: Option<&NormalizedPath>,
    ) -> ContextKey {
        super::ContextInstanceKey::new(compat_key, source_file, key_root).map_key()
    }

    fn record_rustc_extern_variant(
        &self,
        map_key: ContextKey,
        source_file: &NormalizedPath,
        key_root: &Option<NormalizedPath>,
        externs: &[(String, NormalizedPath)],
    ) {
        let is_shared_external = key_root.as_ref().is_some_and(|root| {
            strip_root_prefix_canonical_aware(source_file.as_path(), root.as_path()).is_none()
        });
        if is_shared_external && !externs.is_empty() {
            let max_variants = max_equivalent_contexts();
            let lane_key = ExternVariantLaneKey::for_externs(key_root.clone(), externs);
            self.rustc_extern_variants
                .entry(map_key)
                .and_modify(|variants| {
                    if let Some(pos) = variants.iter().position(|(lane, _)| lane == &lane_key) {
                        variants.remove(pos);
                    }
                    variants.push((lane_key.clone(), externs.to_vec()));
                    if variants.len() > max_variants {
                        variants.remove(0);
                    }
                })
                .or_insert_with(|| vec![(lane_key, externs.to_vec())]);
        } else {
            self.rustc_extern_variants.remove(&map_key);
        }
        self.rustc_externs.insert(map_key, externs.to_vec());
    }

    /// Register a rustc context with its current `--extern` file inputs.
    ///
    /// Rustc context keys already reduce extern path prefixes to filename
    /// identity. The dependency graph keeps the actual extern paths here only
    /// for hashing/freshness; artifact keys incorporate them by crate name.
    pub fn register_rustc_with_key_and_root_result(
        &self,
        key: ContextKey,
        ctx: CompileContext,
        key_root: Option<NormalizedPath>,
        externs: Vec<(String, NormalizedPath)>,
        check_metadata_compat_key: Option<ContextKey>,
    ) -> ContextRegistration {
        let source_file = ctx.source_file.clone();
        let registration = self.register_context_entry(key, ctx, key_root.clone());
        self.record_rustc_extern_variant(registration.map_key, &source_file, &key_root, &externs);
        let metadata_compat_map_key = check_metadata_compat_key.map(|compat_key| {
            Self::rustc_metadata_compat_map_key(compat_key, &source_file, key_root.as_ref())
        });
        if let Some(compat_map_key) = metadata_compat_map_key {
            self.rustc_check_metadata_compat
                .insert(compat_map_key, registration.map_key);
        }
        self.queue_registration(ContextRegistration {
            metadata_compat_map_key,
            ..registration
        })
    }

    /// Atomically rebase a cold/stale sibling-worktree context instance in-place
    /// from a newly warmed equivalent sibling without calling `evict_contexts`
    /// (`A4-01`).
    ///
    /// Preserves `instance_key`, its `key_root`, and any
    /// `rustc_check_metadata_compat` alias, eliminates the O(N) depgraph scan
    /// per coalesced hit, and is idempotent under concurrent sibling waiters.
    pub fn rebase_cold_instance_in_place(
        &self,
        instance_key: ContextKey,
        logical_key: ContextKey,
        rustc_current_externs: Option<&[(String, NormalizedPath)]>,
        check_metadata_compat_key: Option<ContextKey>,
    ) -> RebaseOutcome {
        if let Some(entry) = self.contexts.get(&instance_key) {
            if entry.state == ContextState::Warm && entry.artifact_key.is_some() {
                return RebaseOutcome::AlreadyWarm;
            }
        } else {
            return RebaseOutcome::NoWarmSibling;
        }

        let Some((_candidate_key, candidate)) =
            self.best_warm_equivalent_sibling(&logical_key, instance_key)
        else {
            return RebaseOutcome::NoWarmSibling;
        };

        let (source_file, key_root) = {
            let Some(mut entry) = self.contexts.get_mut(&instance_key) else {
                return RebaseOutcome::NoWarmSibling;
            };
            if entry.state == ContextState::Warm && entry.artifact_key.is_some() {
                return RebaseOutcome::AlreadyWarm;
            }
            let new_out_dirs = extract_cc_out_dir_roots_map(&entry.context);
            let old_root = candidate.key_root.as_ref();
            let new_root = entry.key_root.clone();
            entry.resolved_includes = candidate
                .resolved_includes
                .iter()
                .map(|path| rebase_context_path(path, old_root, new_root.as_ref(), &new_out_dirs))
                .collect();
            entry.last_file_hashes = candidate
                .last_file_hashes
                .iter()
                .map(|(path, hash)| {
                    (
                        rebase_context_path(path, old_root, new_root.as_ref(), &new_out_dirs),
                        *hash,
                    )
                })
                .collect();
            entry.unresolved_includes = candidate.unresolved_includes;
            entry.has_computed_includes = candidate.has_computed_includes;
            entry.rustc_env_deps = candidate.rustc_env_deps;
            entry.state = candidate.state;
            entry.last_accessed_unix_ms = now_unix_ms();
            self.set_artifact_key(instance_key, &mut entry, candidate.artifact_key);
            self.queue_context(instance_key, &entry);
            (entry.context.source_file.clone(), entry.key_root.clone())
        };

        if let Some(externs) = rustc_current_externs {
            self.record_rustc_extern_variant(instance_key, &source_file, &key_root, externs);
        }
        if let Some(compat_key) = check_metadata_compat_key {
            let compat_map_key =
                Self::rustc_metadata_compat_map_key(compat_key, &source_file, key_root.as_ref());
            self.rustc_check_metadata_compat
                .insert(compat_map_key, instance_key);
        }
        self.mark_dirty();
        RebaseOutcome::Rebased
    }

    fn best_warm_equivalent_sibling(
        &self,
        logical_key: &ContextKey,
        exclude: ContextKey,
    ) -> Option<(ContextKey, ContextEntry)> {
        let instances = self.indexes.equivalent_contexts.get(logical_key)?;
        let best_key = instances
            .iter()
            .filter(|candidate_key| **candidate_key != exclude)
            .filter_map(|candidate_key| {
                self.contexts.get(candidate_key).and_then(|entry| {
                    (entry.state == ContextState::Warm && entry.artifact_key.is_some())
                        .then_some((entry.last_accessed_unix_ms, *candidate_key))
                })
            })
            .max_by_key(|(accessed, _)| *accessed)
            .map(|(_, candidate_key)| candidate_key)?;
        self.contexts
            .get(&best_key)
            .map(|entry| (best_key, entry.clone()))
    }

    pub(super) fn register_context_entry(
        &self,
        key: ContextKey,
        ctx: CompileContext,
        key_root: Option<NormalizedPath>,
    ) -> ContextRegistration {
        let max_equivalent_contexts = max_equivalent_contexts();

        let instance = super::ContextInstanceKey::for_context(key, &ctx, key_root.as_ref());
        let instance_key = instance.map_key();
        self.mark_dirty();
        if let Some(mut existing) = self.contexts.get_mut(&instance_key) {
            existing.last_accessed_unix_ms =
                self.record_context_access(instance_key, now_unix_ms());
            let state = existing.state;
            return ContextRegistration {
                key,
                map_key: instance_key,
                instance,
                metadata_compat_map_key: None,
                rebased_from_equivalent_root: false,
                state,
            };
        }

        let new_out_dirs = extract_cc_out_dir_roots_map(&ctx);
        let candidate = self.best_equivalent_candidate(&key);
        let rebased_from_equivalent_root = candidate.as_ref().is_some_and(|(_, entry)| {
            (entry.key_root.is_some() && key_root.is_some() && entry.key_root != key_root)
                || !new_out_dirs.is_empty()
        });
        let entry = candidate.map_or_else(
            || ContextEntry {
                logical_key: key,
                context: ctx.clone(),
                key_root: key_root.clone(),
                resolved_includes: Vec::new(),
                unresolved_includes: Vec::new(),
                has_computed_includes: false,
                artifact_key: None,
                last_file_hashes: Vec::new(),
                rustc_env_deps: Vec::new(),
                last_accessed_unix_ms: now_unix_ms(),
                state: ContextState::Cold,
            },
            |(_, mut candidate)| {
                let old_root = candidate.key_root.clone();
                candidate.resolved_includes = candidate
                    .resolved_includes
                    .iter()
                    .map(|path| {
                        rebase_context_path(
                            path,
                            old_root.as_ref(),
                            key_root.as_ref(),
                            &new_out_dirs,
                        )
                    })
                    .collect();
                candidate.last_file_hashes = candidate
                    .last_file_hashes
                    .iter()
                    .map(|(path, hash)| {
                        (
                            rebase_context_path(
                                path,
                                old_root.as_ref(),
                                key_root.as_ref(),
                                &new_out_dirs,
                            ),
                            *hash,
                        )
                    })
                    .collect();
                candidate.context = ctx.clone();
                candidate.key_root = key_root.clone();
                candidate.last_accessed_unix_ms = now_unix_ms();
                candidate
            },
        );
        let state = match self.contexts.entry(instance_key) {
            dashmap::mapref::entry::Entry::Occupied(existing) => existing.get().state,
            dashmap::mapref::entry::Entry::Vacant(slot) => {
                let inserted = slot.insert(entry);
                self.indexes
                    .add_artifact_reference(instance_key, inserted.artifact_key);
                inserted.state
            }
        };

        let mut evicted = self
            .indexes
            .equivalent_contexts
            .entry(key)
            .and_modify(|instances| {
                if !instances.contains(&instance_key) {
                    instances.push(instance_key);
                }
            })
            .or_insert_with(|| vec![instance_key]);
        let evicted = if evicted.len() > max_equivalent_contexts {
            // Preserve warm templates across 32+ worktree/lane churn (`LINT-07`):
            // never evict the newly registered instance, evict Cold before Stale
            // before Warm, and break ties by oldest `last_accessed_unix_ms` then
            // insertion order.
            let state_rank = |state: ContextState| match state {
                ContextState::Cold => 0u8,
                ContextState::Stale => 1,
                ContextState::Warm => 2,
            };
            let victim_index = evicted
                .iter()
                .enumerate()
                .filter(|(_, candidate)| **candidate != instance_key)
                .min_by_key(|&(idx, candidate)| match self.contexts.get(candidate) {
                    Some(entry) => (state_rank(entry.state), entry.last_accessed_unix_ms, idx),
                    None => (0, 0, idx),
                })
                .map(|(idx, _)| idx)
                .unwrap_or(0);
            Some(evicted.remove(victim_index))
        } else {
            None
        };
        if let Some(evicted) = evicted {
            self.remove_context(evicted);
            self.queue_removed_context(evicted);
            self.rustc_externs.remove(&evicted);
            self.rustc_extern_variants.remove(&evicted);
            let stale_compat: Vec<ContextKey> = self
                .rustc_check_metadata_compat
                .iter()
                .filter_map(|entry| (*entry.value() == evicted).then_some(*entry.key()))
                .collect();
            for compat_key in stale_compat {
                self.rustc_check_metadata_compat.remove(&compat_key);
            }
        }

        ContextRegistration {
            key,
            map_key: instance_key,
            instance,
            metadata_compat_map_key: None,
            rebased_from_equivalent_root,
            state,
        }
    }

    /// Returns `true` if the context has never been updated (no artifact key).
    /// The equivalent-root instance a new checkout rebases from (soldr#4017).
    ///
    /// Prefers a `Warm` instance, then a `Stale` one, then any; ties go to the
    /// most recently accessed. Taking the oldest instance regardless of state
    /// let one never-updated `Cold` instance (a request served another way, a
    /// failed compile) shadow every warm sibling, so each fresh checkout
    /// inherited `Cold` and missed every shared registry crate. Correctness is
    /// unchanged: the inherited state is still validated by `check` against
    /// the new checkout's current file hashes.
    fn best_equivalent_candidate(&self, key: &ContextKey) -> Option<(ContextKey, ContextEntry)> {
        let rank = |state: ContextState| match state {
            ContextState::Warm => 2u8,
            ContextState::Stale => 1,
            ContextState::Cold => 0,
        };
        let instances = self.indexes.equivalent_contexts.get(key)?;
        let best_key = instances
            .iter()
            .filter_map(|candidate_key| {
                self.contexts.get(candidate_key).map(|entry| {
                    (
                        (rank(entry.state), entry.last_accessed_unix_ms),
                        *candidate_key,
                    )
                })
            })
            .max_by_key(|(order, _)| *order)
            .map(|(_, candidate_key)| candidate_key)?;
        self.contexts
            .get(&best_key)
            .map(|entry| (best_key, entry.clone()))
    }

    /// Used by the server to skip pre-compile hashing on cold contexts where
    /// `check_diagnostic` would return `Cold` without examining any hashes.
    #[must_use]
    pub fn is_cold(&self, key: &ContextKey) -> bool {
        let Some(key) = self.resolve_instance_key(key) else {
            return true;
        };
        match self.contexts.get(&key) {
            Some(entry) => entry.state == ContextState::Cold,
            None => true,
        }
    }
}

/// zackees/soldr#2436 D11: how many equivalent-root context instances one
/// logical context key may hold before the oldest is evicted.
///
/// The historical limit of 4 was measured against single-checkout use; the
/// multi-worktree finding showed a shared parent cache legitimately
/// registering one instance per live worktree (plus renames), so 4 caused
/// silent eviction churn — every eviction is a future `context_not_found`
/// miss for the evicted root. 16 covers the observed worktree counts with
/// headroom; `ZCCACHE_MAX_EQUIVALENT_CONTEXTS` overrides for unusual fleets.
pub(crate) fn max_equivalent_contexts() -> usize {
    static LIMIT: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *LIMIT.get_or_init(|| {
        std::env::var("ZCCACHE_MAX_EQUIVALENT_CONTEXTS")
            .ok()
            .and_then(|value| value.trim().parse::<usize>().ok())
            .filter(|value| *value >= 1)
            .unwrap_or(32)
    })
}
