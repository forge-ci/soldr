//! Compilation context and cache key computation.
//!
//! The context key identifies a unique (source + flags) combination
//! and maps to an include list. The artifact key incorporates content
//! hashes of all files for artifact store lookup.
//!
//! Split into focused submodules so each file stays under 1,000 LOC:
//! - this file: type definitions, context-key computation,
//!   path-normalization helpers, and the `VOLATILE_CARGO_ENV_VARS` allow-list.
//! - `artifact_keys`: generic C/C++ artifact identity.
//! - `rustc_keys`: rustc artifact, verdict, and env-dependency identity.
//! - `tests` (cfg(test) only): split per surface — `cc` (C/C++ tests) and
//!   `rustc` (rustc tests).

use std::borrow::Cow;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use zccache_core::path::normalize_for_key;
use zccache_core::NormalizedPath;
use zccache_hash::ContentHash;

use super::args::ParsedArgs;
use super::native_cpu::{host_cpu_identity_salt, is_cxx_native_cpu_flag, is_rustc_native_cpu_flag};
use super::rustc_args::RustcParsedArgs;
use super::search_paths::IncludeSearchPaths;
use extern_keys::{extern_context_paths, extern_path_key, rust_extern_paths};

const DYLINT_CACHE_INPUT_HASH_ENV: &str = "ZCCACHE_DYLINT_CACHE_INPUT_HASH";

mod artifact_keys;
mod extern_keys;
mod rustc_keys;

pub use artifact_keys::{
    compute_artifact_key, compute_artifact_key_normalized_inplace,
    compute_artifact_key_normalized_with_root, compute_artifact_key_with,
};
pub use rustc_keys::{
    compute_rustc_artifact_key, compute_rustc_artifact_key_with_root,
    compute_rustc_artifact_key_with_root_with, fold_rustc_env_deps_into_artifact_key,
    RustcVerdictContract, RustcVerdictKeys,
};

#[cfg(test)]
mod tests;

/// blake3 hash identifying a (source + include_dirs + defines + undefines + flags)
/// combination.
/// Same context key = same set of resolved headers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ContextKey(ContentHash);

impl ContextKey {
    /// Returns the underlying hash.
    #[must_use]
    pub fn hash(&self) -> &ContentHash {
        &self.0
    }

    /// Construct from raw 32-byte hash (for deserialization).
    #[must_use]
    pub fn from_raw(bytes: [u8; 32]) -> Self {
        Self(ContentHash::from_bytes(bytes))
    }
}

impl std::fmt::Display for ContextKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ctx:{}", self.0.to_hex())
    }
}

/// blake3 hash identifying a specific compilation output.
/// Same artifact key = the exact same `.o` file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ArtifactKey(ContentHash);

impl ArtifactKey {
    /// Returns the underlying hash.
    #[must_use]
    pub fn hash(&self) -> &ContentHash {
        &self.0
    }

    /// Construct from raw 32-byte hash (for deserialization).
    #[must_use]
    pub fn from_raw(bytes: [u8; 32]) -> Self {
        Self(ContentHash::from_bytes(bytes))
    }
}

impl std::fmt::Display for ArtifactKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "art:{}", self.0.to_hex())
    }
}

/// All inputs defining a compilation context.
#[derive(Debug, Clone)]
pub struct CompileContext {
    /// Absolute path to the source file.
    pub source_file: NormalizedPath,
    /// Ordered include search paths.
    pub include_search: IncludeSearchPaths,
    /// Sorted defines (-D flags).
    pub defines: Vec<String>,
    /// Sorted undefines (-U flags). Kept separate from `defines` because
    /// `-D FOO -U FOO` is NOT `-D FOO` (issue #1899).
    pub undefines: Vec<String>,
    /// Sorted cache-relevant flags (-std, -O, -f, etc.).
    pub flags: Vec<String>,
    /// Force-included files (-include).
    pub force_includes: Vec<NormalizedPath>,
    /// Sorted unknown flags — not recognized by the parser but still
    /// affect compilation output, so they must be part of the cache key.
    pub unknown_flags: Vec<String>,
    /// Hash of the compiler binary identity (issue #1166). Non-`Option` by
    /// design: making this field required means "compute a context key
    /// without compiler identity" is unrepresentable at the type level. An
    /// in-place toolchain upgrade (same path, new binary content) must
    /// always change this hash and therefore the resulting context key —
    /// otherwise a stale cache entry can be served for a compiler that no
    /// longer produces the same output.
    pub compiler_hash: ContentHash,
}

impl CompileContext {
    /// Build a `CompileContext` from parsed arguments (consumes the args to avoid cloning).
    ///
    /// Destructures `ParsedArgs` exhaustively so a newly added parser field is
    /// a compile error here rather than a silent drop before the cache key
    /// (issue #1899 was exactly that for `undefines`). `output_file` and
    /// `dep_flags` are deliberately excluded: neither changes the produced
    /// object, only where it and its depfile land.
    #[must_use]
    pub fn from_parsed_args(args: ParsedArgs, compiler_hash: ContentHash) -> Self {
        let ParsedArgs {
            source_file,
            output_file: _,
            include_search,
            defines,
            undefines,
            flags,
            force_includes,
            compiler: _,
            dep_flags: _,
            unknown_flags,
        } = args;

        let mut defines = defines;
        defines.sort();
        let mut undefines = undefines;
        undefines.sort();
        let mut flags = flags;
        flags.sort();
        let mut unknown_flags = unknown_flags;
        unknown_flags.sort();

        Self {
            source_file,
            include_search,
            defines,
            undefines,
            flags,
            force_includes,
            unknown_flags,
            compiler_hash,
        }
    }

    /// Compute the context key.
    ///
    /// Includes: source file path, include dirs (in order), sorted defines,
    /// sorted undefines, sorted flags, unknown flags, force includes. Passes
    /// `None` for both `key_root` and `worktree_salt` — callers that need
    /// either should call [`compute_context_key`] directly.
    #[must_use]
    pub fn context_key(&self) -> ContextKey {
        compute_context_key(self, None, None)
    }
}

pub(crate) const RUST_LIBRARY_INPUT_PREFIX: &str = "__zccache_rust_library__:";
const CC_OUT_DIR_KEY_MARKER: &str = "\0zccache-out-dir";
const RUSTC_OUT_DIR_KEY_MARKER: &str = "\0out-dir";
const CC_ENV_KEY_PREFIX: &str = "zccache:env:";

/// Parsed components of a Cargo build-script `OUT_DIR` path in either layout:
///
/// * classic: `<prefix>/build/<pkg>-<16-hex>/out[/<rel>]`
/// * new build-dir layout: `<prefix>/build/<pkg>/<16-hex>/out[/<rel>]`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CargoOutDirMatch {
    /// Canonical `build/<pkg>-<hash>/out` or `build/<pkg>/<hash>/out` suffix.
    pub unit_suffix: String,
    /// Package name (`<pkg>`), independent of the volatile 16-hex unit hash.
    pub package: String,
    /// Relative path inside `out/` (`""` when pointing at `out` itself).
    pub relative: String,
    /// Concrete prefix of the input path up to and including `out`.
    pub out_dir_root: NormalizedPath,
}

fn is_cargo_unit_hash(hash: &str) -> bool {
    hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Extract Cargo build-script `OUT_DIR` components from an absolute path.
///
/// Scans from the rightmost `"build"` segment so a parent workspace directory
/// named `"build"` never shadows Cargo's own `build/<pkg>[-|/]<hash>/out`.
#[must_use]
pub fn parse_cargo_out_dir_path(path: &Path) -> Option<CargoOutDirMatch> {
    if !path.is_absolute() {
        return None;
    }
    let components: Vec<Component<'_>> = path.components().collect();
    for i in (0..components.len()).rev() {
        let Component::Normal(seg) = components[i] else {
            continue;
        };
        if seg != "build" {
            continue;
        }
        // New build-dir layout: build/<pkg>/<16-hex>/out[/<rel>]
        if i + 3 < components.len() {
            if let (Component::Normal(pkg), Component::Normal(hash), Component::Normal(out)) =
                (components[i + 1], components[i + 2], components[i + 3])
            {
                if out == "out" {
                    if let (Some(pkg_str), Some(hash_str)) = (pkg.to_str(), hash.to_str()) {
                        if !pkg_str.is_empty() && is_cargo_unit_hash(hash_str) {
                            let out_dir_root: PathBuf = components[..=i + 3].iter().collect();
                            let rel_buf: PathBuf = components[i + 4..].iter().collect();
                            let relative = if rel_buf.as_os_str().is_empty() {
                                String::new()
                            } else {
                                normalize_for_key(&rel_buf)
                            };
                            let pkg_norm = normalize_for_key(Path::new(pkg_str));
                            let hash_norm = normalize_for_key(Path::new(hash_str));
                            return Some(CargoOutDirMatch {
                                unit_suffix: format!("build/{pkg_norm}/{hash_norm}/out"),
                                package: pkg_norm,
                                relative,
                                out_dir_root: NormalizedPath::from(out_dir_root),
                            });
                        }
                    }
                }
            }
        }
        // Classic layout: build/<pkg>-<16-hex>/out[/<rel>]
        if i + 2 < components.len() {
            if let (Component::Normal(unit), Component::Normal(out)) =
                (components[i + 1], components[i + 2])
            {
                if out == "out" {
                    if let Some(unit_str) = unit.to_str() {
                        if let Some((pkg_str, hash_str)) = unit_str.rsplit_once('-') {
                            if !pkg_str.is_empty() && is_cargo_unit_hash(hash_str) {
                                let out_dir_root: PathBuf = components[..=i + 2].iter().collect();
                                let rel_buf: PathBuf = components[i + 3..].iter().collect();
                                let relative = if rel_buf.as_os_str().is_empty() {
                                    String::new()
                                } else {
                                    normalize_for_key(&rel_buf)
                                };
                                let pkg_norm = normalize_for_key(Path::new(pkg_str));
                                let unit_norm = normalize_for_key(Path::new(unit_str));
                                return Some(CargoOutDirMatch {
                                    unit_suffix: format!("build/{unit_norm}/out"),
                                    package: pkg_norm,
                                    relative,
                                    out_dir_root: NormalizedPath::from(out_dir_root),
                                });
                            }
                        }
                    }
                }
            }
        }
    }
    None
}

/// Canonical package-keyed representation of a Cargo `OUT_DIR` path for C/C++
/// dual-root normalization (`BS-05`), stripping the volatile 16-hex build-script
/// hash so sibling worktrees and distinct build-script unit hashes share keys.
#[must_use]
pub fn normalize_cc_out_dir_key_path(path: &Path) -> Option<String> {
    let matched = parse_cargo_out_dir_path(path)?;
    if matched.relative.is_empty() {
        Some(format!("{CC_OUT_DIR_KEY_MARKER}/{}", matched.package))
    } else {
        Some(format!(
            "{CC_OUT_DIR_KEY_MARKER}/{}/{}",
            matched.package, matched.relative
        ))
    }
}

/// Canonical unit-keyed representation of a Cargo `OUT_DIR` path for rustc
/// artifact keys (`T1-4`) and linker operands (`T1-5`).
#[must_use]
pub fn normalize_rustc_out_dir_key_path(path: &Path) -> Option<String> {
    let matched = parse_cargo_out_dir_path(path)?;
    if matched.relative.is_empty() {
        Some(format!(
            "{RUSTC_OUT_DIR_KEY_MARKER}/{}",
            matched.unit_suffix
        ))
    } else {
        Some(format!(
            "{RUSTC_OUT_DIR_KEY_MARKER}/{}/{}",
            matched.unit_suffix, matched.relative
        ))
    }
}

/// Normalize a single linker operand (or `-Wl,...` / `opt=<path>` / `@<path>` /
/// `-L<path>`) by replacing Cargo `OUT_DIR` prefixes with a canonical token
/// and (when `key_root` is provided) stripping `key_root` from absolute file
/// operands (`T1-5`).
fn normalize_linker_token_for_key(token: &str, key_root: Option<&Path>) -> String {
    let normalize_path_str = |candidate: &str| -> Option<String> {
        let path = Path::new(candidate);
        if !path.is_absolute() {
            return None;
        }
        if let Some(out_dir) = normalize_rustc_out_dir_key_path(path) {
            return Some(out_dir);
        }
        if let Some(root) = key_root {
            if let Ok(stripped) = path.strip_prefix(root) {
                return Some(normalize_for_key(stripped));
            }
        }
        None
    };

    if let Some(wl_rest) = token.strip_prefix("-Wl,") {
        let normalized_parts: Vec<String> = wl_rest
            .split(',')
            .map(|part| normalize_linker_token_for_key(part, key_root))
            .collect();
        return format!("-Wl,{}", normalized_parts.join(","));
    }
    if let Some(normalized) = normalize_path_str(token) {
        return normalized;
    }
    for prefix in ["-L", "@", "/LIBPATH:", "-LIBPATH:"] {
        if let Some(rest) = token.strip_prefix(prefix).filter(|r| !r.is_empty()) {
            if let Some(normalized) = normalize_path_str(rest) {
                return format!("{prefix}{normalized}");
            }
        }
    }
    if let Some((left, right)) = token.split_once('=') {
        if !right.is_empty() {
            if let Some(normalized) = normalize_path_str(right) {
                return format!("{left}={normalized}");
            }
        }
    }
    token.to_string()
}

/// Normalize file operands inside a `link-arg=` or `link-args=` rustc codegen
/// flag (`T1-5`). Non-linker codegen flags are returned unchanged.
#[must_use]
pub fn normalize_rustc_linker_codegen_flag<'a>(
    flag: &'a str,
    key_root: Option<&Path>,
) -> Cow<'a, str> {
    if let Some(value) = flag.strip_prefix("link-arg=") {
        let normalized = normalize_linker_token_for_key(value, key_root);
        if normalized == value {
            return Cow::Borrowed(flag);
        }
        return Cow::Owned(format!("link-arg={normalized}"));
    }
    if let Some(value) = flag.strip_prefix("link-args=") {
        let normalized_tokens: Vec<String> = value
            .split_whitespace()
            .map(|tok| normalize_linker_token_for_key(tok, key_root))
            .collect();
        let rejoined = normalized_tokens.join(" ");
        if rejoined == value {
            return Cow::Borrowed(flag);
        }
        return Cow::Owned(format!("link-args={rejoined}"));
    }
    Cow::Borrowed(flag)
}

/// Normalize transitive Rust library extern names (`__zccache_rust_library__:`)
/// to their crate stem for `check_metadata_compat` key and content comparison
/// (`T1-2`), stripping trailing `:<hash>`, `#<ordinal>`, library extension, and
/// Cargo's `-<extra-filename>` suffix.
#[must_use]
pub(crate) fn normalize_check_metadata_compat_extern_name(name: &str) -> Cow<'_, str> {
    let Some(rest) = name.strip_prefix(RUST_LIBRARY_INPUT_PREFIX) else {
        return Cow::Borrowed(name);
    };
    let rest = match rest.rsplit_once(':') {
        Some((head, tail)) if !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_hexdigit()) => {
            head
        }
        _ => rest,
    };
    let rest = match rest.rsplit_once('#') {
        Some((head, tail)) if !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit()) => head,
        _ => rest,
    };
    let stem = rest
        .strip_suffix(".rmeta")
        .or_else(|| rest.strip_suffix(".rlib"))
        .or_else(|| rest.strip_suffix(".so"))
        .or_else(|| rest.strip_suffix(".dylib"))
        .or_else(|| rest.strip_suffix(".dll"))
        .unwrap_or(rest);
    let crate_stem = stem.rsplit_once('-').map_or(stem, |(prefix, _)| prefix);
    Cow::Owned(format!("{RUST_LIBRARY_INPUT_PREFIX}{crate_stem}"))
}

/// Strip `root` from `path`, falling back to canonicalized comparison when
/// `root` (or `path`) traverses a symlink (`A4-11`).
///
/// The fast lexical `strip_prefix` path performs zero filesystem syscalls.
/// Only when lexical matching fails and both paths are absolute do we resolve
/// symlinks via `std::fs::canonicalize`, preventing symlinked worktrees
/// (`/var/wt1 -> /mnt/btrfs/wt1`) from leaking absolute paths or misclassifying
/// local crates as `"external-source"`.
#[must_use]
pub(crate) fn strip_root_prefix_canonical_aware(
    path: &Path,
    root: &Path,
) -> Option<std::path::PathBuf> {
    if let Ok(stripped) = path.strip_prefix(root) {
        return Some(stripped.to_path_buf());
    }
    if !path.is_absolute() || !root.is_absolute() {
        return None;
    }
    let canon_root = std::fs::canonicalize(root).ok()?;
    if let Ok(stripped) = path.strip_prefix(&canon_root) {
        return Some(stripped.to_path_buf());
    }
    let canon_path = std::fs::canonicalize(path).ok()?;
    canon_path
        .strip_prefix(&canon_root)
        .ok()
        .map(Path::to_path_buf)
}

pub fn normalize_key_path(path: &Path, key_root: Option<&Path>) -> String {
    if let Some(root) = key_root {
        if let Some(out_dir_key) = normalize_cc_out_dir_key_path(path) {
            return out_dir_key;
        }
        if let Some(stripped) = strip_root_prefix_canonical_aware(path, root) {
            return normalize_for_key(&stripped);
        }
    }

    normalize_for_key(path)
}

fn normalize_remap_path_prefix_for_key(remap: &str, key_root: Option<&Path>) -> String {
    let Some(root) = key_root else {
        return remap.to_string();
    };
    // Match rustc's `rsplit_once('=')` parsing so checkout paths containing `=`
    // split at the final separator (`T1-7`).
    let Some((from, to)) = remap.rsplit_once('=') else {
        return remap.to_string();
    };

    let from_path = Path::new(from);
    if let Some(out_dir_key) = normalize_cc_out_dir_key_path(from_path) {
        return format!("{out_dir_key}={to}");
    }
    if strip_root_prefix_canonical_aware(from_path, root).is_some() {
        format!("{}={}", normalize_key_path(from_path, key_root), to)
    } else {
        remap.to_string()
    }
}

fn is_suppressed_apple_cc_env_flag(flag: &str, include_apple: bool) -> bool {
    if include_apple {
        return false;
    }
    let Some(rest) = flag.strip_prefix(CC_ENV_KEY_PREFIX) else {
        return false;
    };
    let Some((name, _)) = rest.split_once('=') else {
        return false;
    };
    zccache_core::key_env::is_apple_env_var(name)
}

fn cc_context_targets_apple_for_host(ctx: &CompileContext, host_is_apple: bool) -> bool {
    let target = zccache_core::key_env::argv_target_triple(&ctx.flags)
        .or_else(|| zccache_core::key_env::argv_target_triple(&ctx.unknown_flags));
    target.map_or(host_is_apple, zccache_core::key_env::triple_is_apple)
}

fn normalize_cxx_prefix_map_flag_for_key(flag: &str, key_root: Option<&Path>) -> String {
    const PREFIX_MAP_FLAGS: [&str; 5] = [
        "-ffile-prefix-map=",
        "-fdebug-prefix-map=",
        "-fmacro-prefix-map=",
        "-fcoverage-prefix-map=",
        "-fprofile-prefix-map=",
    ];

    for prefix in PREFIX_MAP_FLAGS {
        if let Some(remap) = flag.strip_prefix(prefix) {
            return format!(
                "{}{}",
                prefix,
                normalize_remap_path_prefix_for_key(remap, key_root)
            );
        }
    }

    flag.to_string()
}

/// The context's flags normalized for the key, in sorted order.
///
/// `CompileContext` stores flags sorted by their raw text, so two prefix maps
/// for different roots (`OUT_DIR` and the package directory, zccache#2275)
/// sort differently in two target dirs even though they normalize to the
/// same strings. Sorting after normalization keeps the key independent of
/// the root's path; the raw order was already not significant.
fn sorted_normalized_flags(
    flags: &[String],
    key_root: Option<&Path>,
    include_apple_env: bool,
) -> Vec<String> {
    let mut normalized: Vec<String> = flags
        .iter()
        .filter(|flag| !is_suppressed_apple_cc_env_flag(flag, include_apple_env))
        .map(|flag| normalize_cxx_prefix_map_flag_for_key(flag, key_root))
        .collect();
    normalized.sort();
    normalized
}

/// Compute the context key for a C/C++ compilation context.
///
/// When `key_root` is provided, paths under that root are hashed relative to it
/// so equivalent workspaces can share cache keys across root-directory renames.
///
/// When `worktree_salt` is provided, its byte representation is folded into the
/// hash so the resulting key is unique to that worktree. This is the
/// correctness escape hatch for compile modes whose artifacts the compiler
/// embeds absolute paths inside in a form the `-ffile-prefix-map` family of
/// flags can't scrub:
///
/// * PCH builds (`-x c++-header` / `-x c-header`) — the `.pch`/`.gch` binary
///   serialises the AST's header-path table.
/// * MSVC compiles — `cl.exe` has no `-fmacro-prefix-map` equivalent.
///
/// See `crate::daemon::server::keys::requires_worktree_in_key` for the
/// truth table and issue #474 for the cross-clone leak this guards against.
/// All other callers (rustc, clang/gcc non-PCH) pass `None` and continue to
/// share cache entries across worktrees of the same commit.
#[must_use]
pub fn compute_context_key(
    ctx: &CompileContext,
    key_root: Option<&Path>,
    worktree_salt: Option<&Path>,
) -> ContextKey {
    compute_context_key_with_native_cpu_salt(ctx, key_root, worktree_salt, None, |path, root| {
        normalize_key_path(path, root).into()
    })
}

/// Sibling of [`compute_context_key`] that accepts an injectable path
/// normalizer. Issue #561 — lets `DepGraph::register_context` thread its
/// `path_key_cache` (added by #553) through every `normalize_key_path`
/// call, amortizing the per-compile ~50 String allocations across
/// sequential compiles that share the same include / force-include set
/// (the cpp-inline Single-file Cold benchmark's 50 sequential
/// invocations are the dominant beneficiary).
///
/// The default `compute_context_key` delegates with
/// `|p, r| normalize_key_path(p, r).into()` so callers without a
/// `DepGraph` are unaffected.
#[must_use]
pub fn compute_context_key_with<F>(
    ctx: &CompileContext,
    key_root: Option<&Path>,
    worktree_salt: Option<&Path>,
    normalize: F,
) -> ContextKey
where
    F: FnMut(&Path, Option<&Path>) -> Arc<str>,
{
    compute_context_key_with_native_cpu_salt(ctx, key_root, worktree_salt, None, normalize)
}

/// Variant of [`compute_context_key_with`] with an injectable opaque host-CPU
/// salt for `-march=native`-style invocations.
///
/// Production callers pass `None`, which obtains the current host's stable
/// salt. Tests and embedding applications can supply a synthetic salt to prove
/// cross-host behavior without depending on the CPU that runs the test.
#[must_use]
pub fn compute_context_key_with_native_cpu_salt<F>(
    ctx: &CompileContext,
    key_root: Option<&Path>,
    worktree_salt: Option<&Path>,
    native_cpu_salt: Option<&str>,
    mut normalize: F,
) -> ContextKey
where
    F: FnMut(&Path, Option<&Path>) -> Arc<str>,
{
    let mut hasher = kernal_api::hash::Blake3Hasher::new();

    hasher.update(b"zccache-context-key-v1\0");

    // Compiler binary identity (issue #1166): an in-place toolchain
    // upgrade (same path, new binary content) must change the context
    // key. Unconditional (non-Option field) so this is impossible to omit.
    hasher.update(b"compiler\0");
    hasher.update(ctx.compiler_hash.as_bytes());
    hasher.update(b"\0");

    if ctx
        .flags
        .iter()
        .chain(&ctx.unknown_flags)
        .any(|flag| is_cxx_native_cpu_flag(flag))
    {
        let salt = match native_cpu_salt {
            Some(salt) => salt,
            None => host_cpu_identity_salt(),
        };
        hasher.update(b"native-cpu-host\0");
        hasher.update(salt.as_bytes());
        hasher.update(b"\0");
    }

    if let Some(salt) = worktree_salt {
        // Domain-tagged so the salt can't collide with any future hash
        // input that happens to start with the same bytes. `None` is the
        // common case and writes no bytes — keys produced with no salt
        // are byte-identical to pre-#474 keys.
        hasher.update(b"worktree-salt\0");
        hasher.update(zccache_core::path::normalize_for_key(salt).as_bytes());
        hasher.update(b"\0");
    }

    hasher.update(normalize(ctx.source_file.as_ref(), key_root).as_bytes());
    hasher.update(b"\0");

    hasher.update(b"iquote\0");
    for dir in &ctx.include_search.iquote {
        hasher.update(normalize(dir.as_ref(), key_root).as_bytes());
        hasher.update(b"\0");
    }

    hasher.update(b"user\0");
    for dir in &ctx.include_search.user {
        hasher.update(normalize(dir.as_ref(), key_root).as_bytes());
        hasher.update(b"\0");
    }

    hasher.update(b"system\0");
    for dir in &ctx.include_search.system {
        hasher.update(normalize(dir.as_ref(), key_root).as_bytes());
        hasher.update(b"\0");
    }

    hasher.update(b"after\0");
    for dir in &ctx.include_search.after {
        hasher.update(normalize(dir.as_ref(), key_root).as_bytes());
        hasher.update(b"\0");
    }

    hasher.update(b"defines\0");
    for def in &ctx.defines {
        hasher.update(def.as_bytes());
        hasher.update(b"\0");
    }

    // Sorted undefines, domain-separated from `defines`: `-D FOO -U FOO`
    // is not `-D FOO` (issue #1899). Adding this section changes the key
    // for every context, undefines or not — one deliberate global cache
    // invalidation in exchange for correctness.
    hasher.update(b"undefines\0");
    for u in &ctx.undefines {
        hasher.update(u.as_bytes());
        hasher.update(b"\0");
    }

    let include_apple_env = cc_context_targets_apple_for_host(ctx, cfg!(target_vendor = "apple"));

    hasher.update(b"flags\0");
    for flag in sorted_normalized_flags(&ctx.flags, key_root, include_apple_env) {
        hasher.update(flag.as_bytes());
        hasher.update(b"\0");
    }

    hasher.update(b"force-include\0");
    for fi in &ctx.force_includes {
        hasher.update(normalize(fi.as_ref(), key_root).as_bytes());
        hasher.update(b"\0");
    }

    hasher.update(b"unknown\0");
    for flag in sorted_normalized_flags(&ctx.unknown_flags, key_root, include_apple_env) {
        hasher.update(flag.as_bytes());
        hasher.update(b"\0");
    }

    ContextKey(ContentHash::from_bytes(*hasher.finalize().as_bytes()))
}

pub use zccache_core::key_env::is_volatile_cargo_env_var;

/// All inputs defining a rustc compilation context.
///
/// Separate from `CompileContext` because Rust's compilation model differs
/// fundamentally from C/C++: no include paths, `--cfg` instead of `-D`,
/// `--extern` crates instead of headers, etc.
#[derive(Debug, Clone)]
pub struct RustcCompileContext {
    /// Absolute path to the source file.
    pub source_file: NormalizedPath,
    /// `--crate-name` value.
    pub crate_name: Option<String>,
    /// Sorted `--crate-type` values.
    pub crate_types: Vec<String>,
    /// `--edition` value.
    pub edition: Option<String>,
    /// Sorted `--emit` types.
    pub emit_types: Vec<String>,
    /// Sorted `--cfg` values.
    pub cfgs: Vec<String>,
    /// Sorted `--check-cfg` values.
    pub check_cfgs: Vec<String>,
    /// Cache-relevant `-C` codegen options in command-line order.
    pub codegen_flags: Vec<String>,
    /// Cargo's `-C metadata=` disambiguator for this compilation unit.
    pub cargo_metadata: Option<String>,
    /// Cargo's `-C extra-filename=` suffix for output artifact names.
    pub extra_filename: Option<String>,
    /// `--target` triple.
    pub target: Option<String>,
    /// `--cap-lints` value.
    pub cap_lints: Option<String>,
    /// Sorted, deduplicated `--json` selections. rustc tracks these, so they
    /// change the crate hash and output bytes, unlike the other rendering
    /// flags, which select a verdict (`RustcVerdictContract`, #1929).
    pub json_selections: Vec<String>,
    /// Extern crate `(name, path)` pairs, sorted. Paths included so that
    /// `--extern a=v1.rlib` and `--extern a=v2.rlib` get different context keys.
    pub extern_crates: Vec<(String, String)>,
    /// Sorted lint flags (`-A`, `-W`, `-D`, `-F`).
    pub lint_flags: Vec<String>,
    /// Sorted unknown flags.
    pub unknown_flags: Vec<String>,
    /// Sorted `--remap-path-prefix` values (affect embedded paths in output).
    pub remap_path_prefixes: Vec<String>,
    /// Sorted environment variables that key the context: rustc's own
    /// (`RUSTC_BOOTSTRAP`, Apple, linker) plus `CARGO_*` next to a proc-macro.
    /// See `zccache_core::key_env` (#1806).
    pub env_vars: Vec<(String, String)>,
    /// Hash of the compiler binary (different rustc versions produce
    /// different output). Non-`Option` by design (issue #1166): see the
    /// doc comment on `CompileContext::compiler_hash` for the rationale —
    /// making this required at the type level closes the hole where a
    /// `None` compiler_hash silently omits compiler identity from the key.
    pub compiler_hash: ContentHash,
}

impl RustcCompileContext {
    /// Build from parsed rustc args and client environment.
    ///
    /// `client_env` is the client process environment; only the variables
    /// `zccache_core::key_env` classifies as output-affecting reach the key.
    #[must_use]
    pub fn from_parsed_args(
        args: &RustcParsedArgs,
        client_env: &[(String, String)],
        compiler_hash: ContentHash,
    ) -> Self {
        Self::from_parsed_args_with_driver(args, client_env, compiler_hash, true)
    }

    /// [`Self::from_parsed_args`] for a known driver. `plain_rustc` is
    /// `false` for `clippy-driver`, `dylint-driver` and wrappers, whose
    /// in-process code may read `CARGO_*` invisibly to dep-info; the
    /// non-volatile `CARGO_*` set then stays keyed.
    #[must_use]
    pub fn from_parsed_args_with_driver(
        args: &RustcParsedArgs,
        client_env: &[(String, String)],
        compiler_hash: ContentHash,
        plain_rustc: bool,
    ) -> Self {
        Self::from_parsed_args_with_driver_and_host(
            args,
            client_env,
            compiler_hash,
            plain_rustc,
            cfg!(target_vendor = "apple"),
        )
    }

    /// [`Self::from_parsed_args_with_driver`] with an injectable `host_is_apple`
    /// flag so cross-host Apple env-gating (`T1-1` / `BS-03`) is purely testable.
    #[must_use]
    pub fn from_parsed_args_with_driver_and_host(
        args: &RustcParsedArgs,
        client_env: &[(String, String)],
        compiler_hash: ContentHash,
        plain_rustc: bool,
        host_is_apple: bool,
    ) -> Self {
        let mut crate_types = args.crate_types.clone();
        crate_types.sort();
        let mut emit_types = args.emit_types.clone();
        emit_types.sort();
        let extern_crates = extern_context_paths(args, client_env);
        let mut remap_path_prefixes = args.remap_path_prefixes.clone();
        remap_path_prefixes.sort();

        // Environment keying (#1806). `env!()` / `option_env!()` reads are
        // NOT keyed here: rustc reports them as dep-info `# env-dep:` lines,
        // which the artifact key folds in (`fold_rustc_env_deps_into_artifact_key`)
        // and the fast path replays from the prior compile's recorded list.
        // The context key keeps only what rustc itself reads, and, because a
        // proc-macro's untracked `std::env::var` is invisible to dep-info,
        // every non-volatile `CARGO_*` when a proc-macro dylib is loaded or the
        // driver is not plain `rustc` (clippy reads `CARGO_PKG_RUST_VERSION`).
        let facts = zccache_core::key_env::RustcEnvFacts::from_parts_with_crate_name_for_host(
            args.target.as_deref(),
            &args.crate_types,
            &args.emit_types,
            rust_extern_paths(args),
            plain_rustc,
            args.crate_name.as_deref(),
            host_is_apple,
        );
        let mut env_vars: Vec<(String, String)> =
            zccache_core::key_env::keyed_rustc_env(client_env, facts)
                .into_iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
        if facts.build_script {
            for (k, v) in zccache_core::key_env::keyed_build_script_env(client_env) {
                if !env_vars.iter().any(|(existing, _)| existing == k) {
                    env_vars.push((k.to_string(), v.to_string()));
                }
            }
        }
        if facts.may_read_env_untracked {
            env_vars.extend(
                client_env
                    .iter()
                    .filter(|(k, _)| zccache_core::key_env::is_conservatively_keyed_cargo_env(k))
                    .cloned(),
            );
        }
        env_vars.sort();
        env_vars.dedup();

        let mut json_selections: Vec<String> = args
            .json_format
            .as_deref()
            .unwrap_or("")
            .split(',')
            .filter(|selection| !selection.is_empty())
            .map(str::to_string)
            .collect();
        json_selections.sort_unstable();
        json_selections.dedup();

        Self {
            source_file: args.source_file.clone(),
            crate_name: args.crate_name.clone(),
            crate_types,
            edition: args.edition.clone(),
            emit_types,
            cfgs: args.cfgs.clone(),
            check_cfgs: args.check_cfgs.clone(),
            codegen_flags: args.codegen_flags.clone(),
            cargo_metadata: args.cargo_metadata.clone(),
            extra_filename: args.extra_filename.clone(),
            target: args.target.clone(),
            cap_lints: args.cap_lints.clone(),
            json_selections,
            extern_crates,
            lint_flags: args.lint_flags.clone(),
            unknown_flags: args.unknown_flags.clone(),
            remap_path_prefixes,
            env_vars,
            compiler_hash,
        }
    }

    /// Compute the context key.
    ///
    /// Uses a different domain tag from C/C++ to avoid collisions.
    #[must_use]
    pub fn context_key(&self) -> ContextKey {
        self.context_key_with_root_and_native_cpu_salt(None, None)
    }

    /// Compute the context key, optionally normalizing project-local paths.
    ///
    /// When `key_root` is provided, source paths and safe path-bearing key
    /// fields under that root are hashed relative to it so equivalent
    /// workspaces can share cache keys across root-directory renames.
    #[must_use]
    pub fn context_key_with_root(&self, key_root: Option<&Path>) -> ContextKey {
        self.context_key_with_root_and_native_cpu_salt(key_root, None)
    }

    /// Computes a context key with an injectable opaque native-CPU salt.
    ///
    /// A salt is folded in only for `-C target-cpu=native` (or the defensive
    /// `target-feature=native` spelling), so explicit portable feature lists
    /// retain their ordinary cross-host reuse behavior.
    #[must_use]
    pub fn context_key_with_root_and_native_cpu_salt(
        &self,
        key_root: Option<&Path>,
        native_cpu_salt: Option<&str>,
    ) -> ContextKey {
        let mut hasher = kernal_api::hash::Blake3Hasher::new();

        // #1930: never reuse entries created before complete library verification.
        hasher.update(b"zccache-rustc-context-key-v6\0");

        // Compiler binary hash (different rustc versions -> different
        // output). Unconditional (non-Option field, issue #1166).
        hasher.update(b"compiler\0");
        hasher.update(self.compiler_hash.as_bytes());
        hasher.update(b"\0");

        if self
            .codegen_flags
            .iter()
            .any(|flag| is_rustc_native_cpu_flag(flag))
        {
            let salt = match native_cpu_salt {
                Some(salt) => salt,
                None => host_cpu_identity_salt(),
            };
            hasher.update(b"native-cpu-host\0");
            hasher.update(salt.as_bytes());
            hasher.update(b"\0");
        }

        // Source file.
        let source_file = normalize_key_path(&self.source_file, key_root);
        hasher.update(source_file.as_bytes());
        hasher.update(b"\0");

        // Crate name.
        if let Some(ref name) = self.crate_name {
            hasher.update(b"crate-name\0");
            hasher.update(name.as_bytes());
            hasher.update(b"\0");
        }

        // Crate types (sorted).
        hasher.update(b"crate-types\0");
        for ct in &self.crate_types {
            hasher.update(ct.as_bytes());
            hasher.update(b"\0");
        }

        // Edition.
        if let Some(ref edition) = self.edition {
            hasher.update(b"edition\0");
            hasher.update(edition.as_bytes());
            hasher.update(b"\0");
        }

        // Emit types (sorted).
        hasher.update(b"emit\0");
        for et in &self.emit_types {
            hasher.update(et.as_bytes());
            hasher.update(b"\0");
        }

        // Cfg values (sorted).
        hasher.update(b"cfg\0");
        for cfg in &self.cfgs {
            hasher.update(cfg.as_bytes());
            hasher.update(b"\0");
        }

        // Check-cfg values (sorted).
        hasher.update(b"check-cfg\0");
        for cfg in &self.check_cfgs {
            hasher.update(cfg.as_bytes());
            hasher.update(b"\0");
        }

        // Codegen flags retain command-line order. Repeated options can be
        // additive or last-one-wins, so reordering would risk false hits.
        // File operands in `link-arg=`/`link-args=` normalize `key_root` and
        // Cargo `OUT_DIR` prefixes (`T1-5`).
        hasher.update(b"codegen\0");
        for flag in &self.codegen_flags {
            let normalized = normalize_rustc_linker_codegen_flag(flag, key_root);
            hasher.update(normalized.as_bytes());
            hasher.update(b"\0");
        }

        if let Some(ref metadata) = self.cargo_metadata {
            hasher.update(b"cargo-metadata\0");
            hasher.update(metadata.as_bytes());
            hasher.update(b"\0");
        }

        if let Some(ref extra_filename) = self.extra_filename {
            hasher.update(b"extra-filename\0");
            hasher.update(extra_filename.as_bytes());
            hasher.update(b"\0");
        }

        // Target.
        if let Some(ref target) = self.target {
            hasher.update(b"target\0");
            hasher.update(target.as_bytes());
            hasher.update(b"\0");
        }

        // Cap lints.
        if let Some(ref cap) = self.cap_lints {
            hasher.update(b"cap-lints\0");
            hasher.update(cap.as_bytes());
            hasher.update(b"\0");
        }

        // `--json` selections (sorted).
        hasher.update(b"json\0");
        for selection in &self.json_selections {
            hasher.update(selection.as_bytes());
            hasher.update(b"\0");
        }

        // Extern crate (name, path) pairs - hash only the file name component,
        // not the absolute directory prefix. The file name carries cargo's
        // per-package `metadata=` hash (e.g. `libserde-abc123.rmeta`), which
        // uniquely identifies the extern's identity. Including the directory
        // prefix would cascade cache misses across workspace clones / renames
        // (issue #139, fix #1). Different `--extern a=v1.rmeta` vs
        // `--extern a=v2.rmeta` still get different keys because the metadata
        // suffix is part of the file name.
        hasher.update(b"externs\0");
        let mut normalized_externs: Vec<(Cow<'_, str>, Cow<'_, str>)> = self
            .extern_crates
            .iter()
            .map(|(name, path)| {
                (
                    extern_keys::normalize_extern_name_for_key(name, key_root),
                    extern_path_key(name, path, key_root),
                )
            })
            .collect();
        normalized_externs.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        for (name, path_key) in &normalized_externs {
            hasher.update(name.as_bytes());
            hasher.update(b"=");
            hasher.update(path_key.as_bytes());
            hasher.update(b"\0");
        }

        // Lint flags (sorted).
        hasher.update(b"lints\0");
        for flag in &self.lint_flags {
            hasher.update(flag.as_bytes());
            hasher.update(b"\0");
        }

        // Unknown flags (sorted).
        hasher.update(b"unknown\0");
        for flag in &self.unknown_flags {
            hasher.update(flag.as_bytes());
            hasher.update(b"\0");
        }

        // --remap-path-prefix values (sorted, affect embedded paths in output).
        hasher.update(b"remap\0");
        if key_root.is_some() {
            let mut remap_path_prefixes: Vec<String> = self
                .remap_path_prefixes
                .iter()
                .map(|remap| normalize_remap_path_prefix_for_key(remap, key_root))
                .collect();
            remap_path_prefixes.sort();
            for remap in &remap_path_prefixes {
                hasher.update(remap.as_bytes());
                hasher.update(b"\0");
            }
        } else {
            for remap in &self.remap_path_prefixes {
                hasher.update(remap.as_bytes());
                hasher.update(b"\0");
            }
        }

        // CARGO_* environment variables (sorted, affect env!() macro output).
        //
        // Defense-in-depth: we ALSO filter VOLATILE_CARGO_ENV_VARS here, not
        // only in `from_parsed_args`. The struct is public and may be built
        // directly (in tests or by future call sites). Hashing must be the
        // single source of truth on what counts. See `VOLATILE_CARGO_ENV_VARS`
        // for the rationale (issue #139).
        hasher.update(b"env\0");
        for (key, val) in &self.env_vars {
            if is_volatile_cargo_env_var(key)
                || key == DYLINT_CACHE_INPUT_HASH_ENV
                || zccache_core::key_env::is_never_keyed_env(key)
            {
                continue;
            }
            hasher.update(key.as_bytes());
            hasher.update(b"=");
            hasher.update(val.as_bytes());
            hasher.update(b"\0");
        }

        ContextKey(ContentHash::from_bytes(*hasher.finalize().as_bytes()))
    }

    /// Compatibility key for reusing build-mode rustc metadata during check.
    ///
    /// This is deliberately narrower than the normal rustc context key. It is
    /// only produced for Cargo's check-style metadata emits and the matching
    /// build-style metadata+link emits:
    ///
    /// - `metadata` <-> `metadata,link`
    /// - `dep-info,metadata` <-> `dep-info,metadata,link`
    ///
    /// Cargo gives check and build units different `-C metadata` /
    /// `-C extra-filename` values, so those output-placement fields are not
    /// part of this alias. Correctness is guarded later by source/dependency
    /// content hashes and by comparing current extern content hashes with the
    /// candidate build entry's extern content hashes.
    #[must_use]
    pub fn check_metadata_compat_key_with_root(
        &self,
        key_root: Option<&Path>,
    ) -> Option<ContextKey> {
        self.check_metadata_compat_key_with_root_and_native_cpu_salt(key_root, None)
    }

    /// Native-CPU-salt-injectable variant of
    /// [`Self::check_metadata_compat_key_with_root`].
    #[must_use]
    pub fn check_metadata_compat_key_with_root_and_native_cpu_salt(
        &self,
        key_root: Option<&Path>,
        native_cpu_salt: Option<&str>,
    ) -> Option<ContextKey> {
        let normalized_emit = normalized_check_metadata_emit(&self.emit_types)?;
        if self.crate_types.iter().any(|ct| {
            matches!(
                ct.as_str(),
                "bin" | "proc-macro" | "staticlib" | "dylib" | "cdylib"
            )
        }) {
            return None;
        }

        let mut hasher = kernal_api::hash::Blake3Hasher::new();
        hasher.update(b"zccache-rustc-check-metadata-compat-key-v2\0");

        // Unconditional (non-Option field, issue #1166) — see
        // `context_key_with_root` above for the rationale.
        hasher.update(b"compiler\0");
        hasher.update(self.compiler_hash.as_bytes());
        hasher.update(b"\0");

        if self
            .codegen_flags
            .iter()
            .any(|flag| is_rustc_native_cpu_flag(flag))
        {
            let salt = match native_cpu_salt {
                Some(salt) => salt,
                None => host_cpu_identity_salt(),
            };
            hasher.update(b"native-cpu-host\0");
            hasher.update(salt.as_bytes());
            hasher.update(b"\0");
        }

        let source_file = normalize_key_path(&self.source_file, key_root);
        hasher.update(source_file.as_bytes());
        hasher.update(b"\0");

        if let Some(ref name) = self.crate_name {
            hasher.update(b"crate-name\0");
            hasher.update(name.as_bytes());
            hasher.update(b"\0");
        }

        hasher.update(b"crate-types\0");
        for ct in &self.crate_types {
            hasher.update(ct.as_bytes());
            hasher.update(b"\0");
        }

        if let Some(ref edition) = self.edition {
            hasher.update(b"edition\0");
            hasher.update(edition.as_bytes());
            hasher.update(b"\0");
        }

        hasher.update(b"emit\0");
        for et in normalized_emit {
            hasher.update(et.as_bytes());
            hasher.update(b"\0");
        }

        hasher.update(b"cfg\0");
        for cfg in &self.cfgs {
            hasher.update(cfg.as_bytes());
            hasher.update(b"\0");
        }

        hasher.update(b"check-cfg\0");
        for cfg in &self.check_cfgs {
            hasher.update(cfg.as_bytes());
            hasher.update(b"\0");
        }

        hasher.update(b"codegen\0");
        for flag in &self.codegen_flags {
            let normalized = normalize_rustc_linker_codegen_flag(flag, key_root);
            hasher.update(normalized.as_bytes());
            hasher.update(b"\0");
        }

        if let Some(ref target) = self.target {
            hasher.update(b"target\0");
            hasher.update(target.as_bytes());
            hasher.update(b"\0");
        }

        if let Some(ref cap) = self.cap_lints {
            hasher.update(b"cap-lints\0");
            hasher.update(cap.as_bytes());
            hasher.update(b"\0");
        }

        // Extern paths carry Cargo's check/build-specific filename suffixes.
        // The compatibility lookup compares extern content hashes by crate
        // name, so the alias key only needs the names to preserve dependency
        // shape without baking in the output suffix. Transitive Rust library
        // inputs (`__zccache_rust_library__:`) are normalized to their crate
        // stem just like direct `--extern` names (`T1-2`).
        hasher.update(b"externs\0");
        let mut normalized_externs: Vec<(Cow<'_, str>, Option<Cow<'_, str>>)> = self
            .extern_crates
            .iter()
            .map(|(name, path)| {
                let compat_name = normalize_check_metadata_compat_extern_name(name);
                let native_path = name
                    .starts_with(crate::NATIVE_INPUT_PREFIX)
                    .then(|| extern_path_key(name, path, key_root));
                (compat_name, native_path)
            })
            .collect();
        normalized_externs.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        for (name, native_path) in &normalized_externs {
            hasher.update(name.as_bytes());
            if let Some(path_key) = native_path {
                hasher.update(b"=");
                hasher.update(path_key.as_bytes());
            }
            hasher.update(b"\0");
        }

        hasher.update(b"lints\0");
        for flag in &self.lint_flags {
            hasher.update(flag.as_bytes());
            hasher.update(b"\0");
        }

        hasher.update(b"unknown\0");
        for flag in &self.unknown_flags {
            hasher.update(flag.as_bytes());
            hasher.update(b"\0");
        }

        hasher.update(b"remap\0");
        if key_root.is_some() {
            let mut remap_path_prefixes: Vec<String> = self
                .remap_path_prefixes
                .iter()
                .map(|remap| normalize_remap_path_prefix_for_key(remap, key_root))
                .collect();
            remap_path_prefixes.sort();
            for remap in &remap_path_prefixes {
                hasher.update(remap.as_bytes());
                hasher.update(b"\0");
            }
        } else {
            for remap in &self.remap_path_prefixes {
                hasher.update(remap.as_bytes());
                hasher.update(b"\0");
            }
        }

        hasher.update(b"env\0");
        for (key, val) in &self.env_vars {
            if is_volatile_cargo_env_var(key)
                || key == DYLINT_CACHE_INPUT_HASH_ENV
                || zccache_core::key_env::is_never_keyed_env(key)
            {
                continue;
            }
            hasher.update(key.as_bytes());
            hasher.update(b"=");
            hasher.update(val.as_bytes());
            hasher.update(b"\0");
        }

        Some(ContextKey(ContentHash::from_bytes(
            *hasher.finalize().as_bytes(),
        )))
    }
}

fn normalized_check_metadata_emit(emit_types: &[String]) -> Option<&'static [&'static str]> {
    let has = |needle: &str| emit_types.iter().any(|emit| emit == needle);
    match emit_types.len() {
        1 if has("metadata") => Some(&["metadata"]),
        2 if has("metadata") && has("link") => Some(&["metadata"]),
        2 if has("dep-info") && has("metadata") => Some(&["dep-info", "metadata"]),
        3 if has("dep-info") && has("metadata") && has("link") => Some(&["dep-info", "metadata"]),
        _ => None,
    }
}
