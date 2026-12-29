//! `-D` values that carry a build script's `OUT_DIR` (soldr#3860).
//!
//! openssl-src passes `-DENGINESDIR="<OUT_DIR>/..."` and `-DMODULESDIR=...`
//! to every one of its ~1,100 compiles, but only two objects embed the path.
//! Hashing the value verbatim re-keyed every object per target dir.
//!
//! For a compile keyed relative to its `OUT_DIR`, the shared context key sees
//! the `OUT_DIR` text in each define replaced by a placeholder. The object
//! bytes decide where the artifact is stored: an object that omits the
//! physical `OUT_DIR` goes under the shared key, one that names it under the
//! exact key (the verbatim defines, i.e. the key used before this change). A
//! lookup tries the shared key first, then the exact key.

use super::super::super::out_dir::PathText;
use super::super::super::*;
use super::{hash_and_verify, HashSourceOutcome, HashVerifyInput, HashVerifyOutcome};

/// Placeholder for the physical `OUT_DIR` inside a shared-key define. A NUL
/// cannot appear in a command-line argument, so no real define collides.
const OUT_DIR_DEFINE_TOKEN: &str = "\0zccache-out-dir";

/// The exact (verbatim) context for a compile whose shared context replaced
/// the `OUT_DIR` text in its defines.
pub(super) struct OutDirDefines {
    pub(super) exact: CompileContext,
    physical: String,
}

impl OutDirDefines {
    /// Replace the `OUT_DIR` text in `ctx.defines` with a placeholder when
    /// the compile is keyed relative to `OUT_DIR` (`key_root`) and is not
    /// worktree-bound. Returns the verbatim context, or `None` when no define
    /// names `OUT_DIR` and `ctx` is left untouched.
    pub(super) fn share(
        ctx: &mut CompileContext,
        client_env: Option<&[(String, String)]>,
        key_root: &Path,
        worktree_bound: bool,
    ) -> Option<Self> {
        if worktree_bound || !path_remap_auto_enabled(client_env) {
            return None;
        }
        let physical = client_env_value(client_env, "OUT_DIR")?;
        let out_dir = Path::new(physical);
        if !out_dir.is_absolute() || !same_key_path(out_dir, key_root) {
            return None;
        }
        let forward = physical.replace('\\', "/");
        let mut changed = false;
        let shared: Vec<String> = ctx
            .defines
            .iter()
            .map(|define| {
                let replaced = define
                    .replace(physical, OUT_DIR_DEFINE_TOKEN)
                    .replace(forward.as_str(), OUT_DIR_DEFINE_TOKEN);
                changed |= replaced != *define;
                replaced
            })
            .collect();
        // `-MD`/`-MMD` folds every argument into `unknown_flags` (the depfile
        // contract); a define there carries the same `OUT_DIR` text.
        let shared_flags: Vec<String> = ctx
            .unknown_flags
            .iter()
            .map(
                |flag| match share_depfile_define(flag, physical, &forward) {
                    Some(replaced) => {
                        changed = true;
                        replaced
                    }
                    None => flag.clone(),
                },
            )
            .collect();
        if !changed {
            return None;
        }
        let exact = ctx.clone();
        ctx.defines = shared;
        ctx.defines.sort();
        ctx.unknown_flags = shared_flags;
        Some(Self {
            exact,
            physical: physical.to_owned(),
        })
    }
}

/// Prefix of the depfile-contract entries `DependencyDiscoveryMode` adds to
/// `unknown_flags`: `zccache:user-depfile-argv=<index>:<len>:<arg>`.
const DEPFILE_ARGV_PREFIX: &str = "zccache:user-depfile-argv=";

/// The shared spelling of a depfile-contract entry whose argument is a `-D`
/// naming `OUT_DIR`, or `None` when the entry is anything else. A define
/// cannot change the depfile's contents except through the sources it
/// selects, which the key already covers.
fn share_depfile_define(flag: &str, physical: &str, forward: &str) -> Option<String> {
    let rest = flag.strip_prefix(DEPFILE_ARGV_PREFIX)?;
    let (index, rest) = rest.split_once(':')?;
    let (_, arg) = rest.split_once(':')?;
    if !arg.starts_with("-D") {
        return None;
    }
    let replaced = arg
        .replace(physical, OUT_DIR_DEFINE_TOKEN)
        .replace(forward, OUT_DIR_DEFINE_TOKEN);
    (replaced != arg).then(|| format!("{DEPFILE_ARGV_PREFIX}{index}:{}:{replaced}", replaced.len()))
}

/// The context key a successful compile is stored under: the exact key when
/// the object names the physical `OUT_DIR` (or cannot be read), else the
/// shared key.
pub(super) fn store_key<'a>(
    shared: &'a ContextKey,
    exact: Option<(&'a ContextKey, &str)>,
    object: &[u8],
) -> &'a ContextKey {
    match exact {
        Some((exact, physical))
            if object.is_empty()
                || PathText::new(physical).is_none_or(|text| !text.absent_from(object)) =>
        {
            exact
        }
        _ => shared,
    }
}

/// The exact key of a compile whose defines were shared, and its verified
/// lookup when the shared key did not hit.
pub(super) struct ExactOutDir {
    pub(super) key: ContextKey,
    pub(super) physical: String,
    /// The verbatim context and its verdict, when the exact key hits.
    pub(super) hit: Option<(CompileContext, HashVerifyOutcome)>,
}

pub(super) struct ExactOutDirLookup<'a> {
    pub(super) state: &'a SharedState,
    pub(super) sid: &'a SessionId,
    pub(super) key_root: &'a NormalizedPath,
    pub(super) source_path: &'a NormalizedPath,
    pub(super) client_env: Option<&'a [(String, String)]>,
    pub(super) snap_clock: Clock,
    /// Verify the exact key; `false` only registers it (the shared key hit).
    pub(super) verify: bool,
}

/// Register the exact context and, when asked, check it for a hit.
pub(super) fn lookup_exact(defines: OutDirDefines, lookup: ExactOutDirLookup<'_>) -> ExactOutDir {
    let OutDirDefines { exact, physical } = defines;
    // An OUT_DIR-rooted compile is never worktree-bound (see `share`).
    let key = lookup
        .state
        .dep_graph
        .load()
        .register_with_root_and_salt_result(exact.clone(), Some(lookup.key_root.clone()), None)
        .map_key;
    let hit = if lookup.verify {
        match hash_and_verify(HashVerifyInput {
            state: lookup.state,
            sid: lookup.sid,
            context_key: key,
            source_path: lookup.source_path,
            ctx: &exact,
            rustc_extern_paths: &[],
            rustc_current_externs: None,
            request_key_root: Some(lookup.key_root.as_path()),
            client_env: lookup.client_env,
            snap_clock: lookup.snap_clock,
        }) {
            HashSourceOutcome::Ready(outcome)
                if matches!(outcome.verdict, crate::depgraph::CacheVerdict::Hit { .. }) =>
            {
                Some((exact, outcome))
            }
            _ => None,
        }
    } else {
        None
    };
    ExactOutDir { key, physical, hit }
}

/// After the shared key's verdict: register the exact key, and when the
/// shared key missed and the exact key hits, switch the request over to the
/// exact context. Returns the exact key and `OUT_DIR` for the store.
pub(super) fn apply_exact(
    defines: Option<OutDirDefines>,
    lookup: ExactOutDirLookup<'_>,
    ctx: &mut CompileContext,
    context_key: &mut ContextKey,
    outcome: &mut HashVerifyOutcome,
) -> Option<(ContextKey, String)> {
    let verify = !matches!(outcome.verdict, crate::depgraph::CacheVerdict::Hit { .. });
    let exact = lookup_exact(defines?, ExactOutDirLookup { verify, ..lookup });
    if let Some((exact_ctx, exact_outcome)) = exact.hit {
        *ctx = exact_ctx;
        *context_key = exact.key;
        *outcome = exact_outcome;
    }
    Some((exact.key, exact.physical))
}
