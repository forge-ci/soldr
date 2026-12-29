//! Resolve rustc metadata's named transitive inputs before every cache lookup.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, OnceLock};

use rayon::prelude::*;

use crate::core::NormalizedPath;
use crate::depgraph::{ExternCrate, NATIVE_INPUT_PREFIX};
use crate::fscache::{FileMetadata, MetadataCache};
use crate::hash::ContentHash;

use super::super::SharedState;
use super::library_metadata::{self, Dependency, ProbeContext};
use super::BuildContextResult;

const INPUT_PREFIX: &str = "__zccache_rust_library__:";
const INVENTORY_MIN_EXTERNS: usize = 8;
const INVENTORY_MIN_DIRS: usize = 16;
const PARALLEL_EXTERN_THRESHOLD: usize = 16;
const PARALLEL_DEP_THRESHOLD: usize = 32;
const MAX_RELOCATED_STEMS: usize = 16;
const UNRESOLVED_LIBRARY: &str = "unresolved transitive Rust library";

#[cfg(test)]
thread_local! {
    static CANDIDATE_PROBES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

struct DirectoryInventory {
    stamp: FileMetadata,
    names: Arc<HashSet<String>>,
    paths: Arc<Vec<NormalizedPath>>,
}

type SearchDirectory = (NormalizedPath, Option<DirectoryInventory>);
type RelocatedDirListings = [OnceLock<Result<Vec<String>, &'static str>>];
type TripleSearchState = (
    SearchIndex,
    Vec<OnceLock<Result<Vec<String>, &'static str>>>,
);

/// Inverted filename index over a compile's search directories (soldr#5025).
/// Avoids O(deps * 350+ dirs) scans on Cargo `build-dir-new-layout` builds while
/// preserving exact ambiguity checks and `stat()` semantics.
struct SearchIndex {
    dirs: Vec<SearchDirectory>,
    by_name: HashMap<String, Vec<usize>>,
    unindexed: Vec<usize>,
}

impl SearchIndex {
    fn from_dirs(dirs: Vec<SearchDirectory>) -> Self {
        let mut by_name: HashMap<String, Vec<usize>> = HashMap::new();
        let mut unindexed = Vec::new();
        for (idx, (_, inventory)) in dirs.iter().enumerate() {
            if let Some(inv) = inventory {
                for name in inv.names.iter() {
                    by_name.entry(name.clone()).or_default().push(idx);
                }
            } else {
                unindexed.push(idx);
            }
        }
        Self {
            dirs,
            by_name,
            unindexed,
        }
    }
}

fn indexed_names(path: &NormalizedPath) -> Option<DirectoryInventory> {
    // Preserve direct lookup on directories that cannot be traversed.
    let stamp = MetadataCache::stat_file(&path.as_path().join(".")).ok()?;
    if stamp.identity.file_id == 0 || stamp.identity.change_ns == 0 {
        return None;
    }
    let snapshot = super::library_inventory::directory_snapshot(path).ok()??;
    let names = snapshot.folded_names?;
    Some(DirectoryInventory {
        stamp,
        names,
        paths: snapshot.paths,
    })
}

fn verify_directory_inventories(search: &[SearchDirectory]) -> Result<(), &'static str> {
    for (directory, inventory) in search {
        if let Some(inventory) = inventory {
            let fresh = MetadataCache::stat_file(&directory.as_path().join("."))
                .map_err(|_| "Rust search directory disappeared after inventory")?;
            if !inventory.stamp.same_stamp(&fresh) {
                return Err("Rust search directory changed after inventory");
            }
        }
    }
    Ok(())
}

/// Non-linking Rust compiles (`lib`/`rlib` without `--test`, or metadata-only
/// `--emit` without `link`) read only upstream `.rmeta` metadata when it is
/// present alongside `.rlib`. Including co-located `.rlib` files would make a
/// cold pipelined compile (where the upstream crate has only emitted `.rmeta`
/// so far) key differently from a warm compile (where an upstream cache hit
/// materialized both `.rmeta` and `.rlib`), causing spurious warm misses on
/// downstream library crates (soldr#5670).
fn metadata_only_transitive_inputs(args: &crate::depgraph::RustcParsedArgs) -> bool {
    let emits_link =
        args.emit_types.is_empty() || args.emit_types.iter().any(|kind| kind == "link");
    if !emits_link {
        return true;
    }
    !args.crate_types.is_empty()
        && args
            .crate_types
            .iter()
            .all(|crate_type| matches!(crate_type.as_str(), "lib" | "rlib"))
        && !args.unknown_flags.iter().any(|flag| flag == "--test")
}

fn prefer_rmeta_over_rlib(
    mut paths: Vec<NormalizedPath>,
    metadata_only: bool,
) -> Vec<NormalizedPath> {
    if metadata_only
        && paths
            .iter()
            .any(|path| path.extension().is_some_and(|ext| ext == "rmeta"))
    {
        paths.retain(|path| path.extension().is_none_or(|ext| ext != "rlib"));
    }
    paths
}

/// Precise recheck after a directory stamp change: every resolved stem must
/// still select exactly the files chosen during resolution. Relocated
/// selections (no preferred name existed) must still have no preferred name
/// and still select the same relocated files.
fn reverify_lookups<'a>(
    search: &[SearchDirectory],
    lookups: impl Iterator<Item = &'a (&'a str, &'a str, Vec<NormalizedPath>)>,
    metadata_only: bool,
) -> Result<(), &'static str> {
    const CHANGED: &str = "Rust search directory changed after inventory";
    let direct: Vec<SearchDirectory> = search
        .iter()
        .map(|(path, inventory)| {
            if inventory.is_some() && std::fs::metadata(path.as_path()).is_err() {
                return Err("Rust search directory disappeared after inventory");
            }
            Ok((path.clone(), None))
        })
        .collect::<Result<_, _>>()?;
    for (_, stem, selected) in lookups {
        match candidates(stem, &direct, metadata_only) {
            Ok(paths) if paths == *selected => {}
            Ok(_) => {
                // A relocated selection never matches its own stem's files,
                // so a preferred name appearing here is a genuine change.
                return Err(CHANGED);
            }
            Err(UNRESOLVED_LIBRARY) if !selected_matches_stem(stem, selected) => {
                let Some(relocated) = selected_relocated_stem(stem, selected) else {
                    return Err(CHANGED);
                };
                match candidates(relocated, &direct, metadata_only) {
                    Ok(paths) if paths == *selected => {}
                    _ => return Err(CHANGED),
                }
            }
            Err(_) => return Err(CHANGED),
        }
    }
    Ok(())
}

fn verify_search_lookups(
    triple: &str,
    search: &[SearchDirectory],
    lookups: &[(&str, &str, Vec<NormalizedPath>)],
    metadata_only: bool,
) -> Result<(), &'static str> {
    if verify_directory_inventories(search).is_err() {
        // A sibling Cargo unit finishing into the shared `deps/` directory
        // changes its stamp without touching this unit's inputs
        // (zccache#2270). Re-run only the lookups this unit performed,
        // by direct stat, and refuse only if one of them now selects a
        // different file set.
        return reverify_lookups(
            search,
            lookups.iter().filter(|(t, _, _)| *t == triple),
            metadata_only,
        );
    }
    if search.iter().any(|(_, inventory)| inventory.is_none()) {
        // Without a pre-built directory inventory (small dependency closures
        // or non-Linux hosts), reverify any relocated selection directly so
        // a concurrently published preferred name or co-located flavor is
        // never missed.
        let mut relocated = lookups
            .iter()
            .filter(|(t, stem, selected)| *t == triple && !selected_matches_stem(stem, selected))
            .peekable();
        if relocated.peek().is_some() {
            reverify_lookups(search, relocated, metadata_only)?;
        }
    }
    Ok(())
}

/// Whether `paths` were selected by `stem`'s own filename (not relocated).
fn selected_matches_stem(stem: &str, paths: &[NormalizedPath]) -> bool {
    paths.iter().any(|path| {
        path.file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.rsplit_once('.'))
            .is_some_and(|(base, _)| base == stem || base.strip_prefix("lib") == Some(stem))
    })
}

fn candidates(
    stem: &str,
    dirs: &[SearchDirectory],
    metadata_only: bool,
) -> Result<Vec<NormalizedPath>, &'static str> {
    let mut selected = Vec::new();
    let mut selected_directory = None;
    let names = [
        format!("lib{stem}.rmeta"),
        format!("lib{stem}.rlib"),
        format!("lib{stem}.so"),
        format!("lib{stem}.dylib"),
        format!("{stem}.dll"),
        format!("lib{stem}.dll"),
        format!("{stem}.dll.lib"),
        format!("lib{stem}.dll.lib"),
        format!("lib{stem}.dll.a"),
    ];
    let folded_names = names.each_ref().map(|name| name.to_ascii_lowercase());
    for (dir, inventory) in dirs {
        let mut files = Vec::new();
        for (name, folded) in names.iter().zip(&folded_names) {
            if name.is_ascii()
                && inventory
                    .as_ref()
                    .is_some_and(|inventory| !inventory.names.contains(folded))
            {
                continue;
            }
            let path = dir.join(name);
            #[cfg(test)]
            CANDIDATE_PROBES.with(|probes| probes.set(probes.get() + 1));
            match std::fs::metadata(&path) {
                Ok(metadata) if metadata.is_file() => files.push(path),
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => return Err("unreadable Rust library candidate"),
            }
        }
        if files.is_empty() {
            continue;
        }
        if selected_directory
            .as_ref()
            .is_some_and(|previous| previous != dir)
        {
            return Err("ambiguous Rust dependency search");
        }
        selected_directory = Some(dir.clone());
        selected.extend(files);
    }
    selected.sort();
    selected.dedup();
    if selected.is_empty() {
        return Err(UNRESOLVED_LIBRARY);
    }
    Ok(prefer_rmeta_over_rlib(selected, metadata_only))
}

fn candidates_indexed(
    stem: &str,
    search: &SearchIndex,
    metadata_only: bool,
) -> Result<Vec<NormalizedPath>, &'static str> {
    if !stem.is_ascii() {
        return candidates(stem, &search.dirs, metadata_only);
    }
    let names = [
        format!("lib{stem}.rmeta"),
        format!("lib{stem}.rlib"),
        format!("lib{stem}.so"),
        format!("lib{stem}.dylib"),
        format!("{stem}.dll"),
        format!("lib{stem}.dll"),
        format!("{stem}.dll.lib"),
        format!("lib{stem}.dll.lib"),
        format!("lib{stem}.dll.a"),
    ];
    let folded_names = names.each_ref().map(|name| name.to_ascii_lowercase());
    let mut candidate_dir_indices: Vec<usize> = search.unindexed.clone();
    for folded in &folded_names {
        if let Some(indices) = search.by_name.get(folded) {
            candidate_dir_indices.extend_from_slice(indices);
        }
    }
    candidate_dir_indices.sort_unstable();
    candidate_dir_indices.dedup();

    let mut selected = Vec::new();
    let mut selected_directory = None;
    for dir_idx in candidate_dir_indices {
        let (dir, inventory) = &search.dirs[dir_idx];
        let mut files = Vec::new();
        for (name, folded) in names.iter().zip(&folded_names) {
            if inventory
                .as_ref()
                .is_some_and(|inventory| !inventory.names.contains(folded))
            {
                continue;
            }
            let path = dir.join(name);
            #[cfg(test)]
            CANDIDATE_PROBES.with(|probes| probes.set(probes.get() + 1));
            match std::fs::metadata(&path) {
                Ok(metadata) if metadata.is_file() => files.push(path),
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => return Err("unreadable Rust library candidate"),
            }
        }
        if files.is_empty() {
            continue;
        }
        if selected_directory
            .as_ref()
            .is_some_and(|previous| previous != dir)
        {
            return Err("ambiguous Rust dependency search");
        }
        selected_directory = Some(dir.clone());
        selected.extend(files);
    }
    selected.sort();
    selected.dedup();
    if selected.is_empty() {
        return Err(UNRESOLVED_LIBRARY);
    }
    Ok(prefer_rmeta_over_rlib(selected, metadata_only))
}

#[derive(Clone, Copy)]
struct ResolveContext<'a> {
    compiler: &'a NormalizedPath,
    compiler_hash: ContentHash,
    files: &'a MetadataCache,
    probe: ProbeContext<'a>,
    metadata_only: bool,
}

fn resolve_indexed(
    dependency: &Dependency,
    search: &SearchIndex,
    listings: Option<&RelocatedDirListings>,
    ctx: ResolveContext<'_>,
) -> Result<Vec<NormalizedPath>, &'static str> {
    let paths = match candidates_indexed(&dependency.stem, search, ctx.metadata_only) {
        Ok(paths) => paths,
        Err(UNRESOLVED_LIBRARY) => {
            return relocated_candidates(dependency, &search.dirs, listings, ctx);
        }
        Err(reason) => return Err(reason),
    };
    if !matches_identity(
        dependency,
        &paths,
        ctx.compiler,
        ctx.compiler_hash,
        ctx.files,
        ctx.probe,
    )? {
        return Err("transitive Rust crate identity does not match");
    }
    Ok(paths)
}

#[cfg(test)]
fn resolve(
    dependency: &Dependency,
    dirs: &[SearchDirectory],
    compiler: &NormalizedPath,
    compiler_hash: ContentHash,
    files: &MetadataCache,
    probe: ProbeContext<'_>,
) -> Result<Vec<NormalizedPath>, &'static str> {
    let ctx = ResolveContext {
        compiler,
        compiler_hash,
        files,
        probe,
        metadata_only: false,
    };
    let paths = match candidates(&dependency.stem, dirs, ctx.metadata_only) {
        Ok(paths) => paths,
        Err(UNRESOLVED_LIBRARY) => {
            return relocated_candidates(dependency, dirs, None, ctx);
        }
        Err(reason) => return Err(reason),
    };
    if !matches_identity(dependency, &paths, compiler, compiler_hash, files, probe)? {
        return Err("transitive Rust crate identity does not match");
    }
    Ok(paths)
}

fn matches_identity(
    dependency: &Dependency,
    paths: &[NormalizedPath],
    compiler: &NormalizedPath,
    compiler_hash: ContentHash,
    files: &MetadataCache,
    probe: ProbeContext<'_>,
) -> Result<bool, &'static str> {
    // Prefer metadata for inspection: shipped sysroot rlibs may deliberately
    // omit their embedded metadata. Hash all co-located flavors below because
    // rustc can read rmeta for type checking and rlib/dylib bytes for codegen.
    let selected = paths
        .iter()
        .find(|path| path.extension().is_some_and(|ext| ext == "rmeta"))
        .or_else(|| {
            paths
                .iter()
                .find(|path| path.extension().is_some_and(|ext| ext == "rlib"))
        })
        .or_else(|| {
            paths.iter().find(|path| {
                path.extension()
                    .is_some_and(|ext| matches!(ext.to_str(), Some("so" | "dylib" | "dll")))
            })
        })
        .ok_or("missing dependency metadata")?;
    let metadata = library_metadata::inspect(compiler, compiler_hash, selected, files, probe)?;
    Ok(metadata.stem == dependency.stem && metadata.hash == dependency.hash)
}

fn has_relocated_library_extension(file_name: &str) -> bool {
    file_name.rsplit_once('.').is_some_and(|(_, extension)| {
        matches!(extension, "rmeta" | "rlib" | "so" | "dylib" | "dll")
    })
}

fn relocated_stem<'a>(file_name: &'a str, crate_name: &str) -> Option<&'a str> {
    let (stem, extension) = file_name.rsplit_once('.')?;
    if !matches!(extension, "rmeta" | "rlib" | "so" | "dylib" | "dll") {
        return None;
    }
    let stem = if extension == "dll" && stem.starts_with(crate_name) {
        stem
    } else {
        stem.strip_prefix("lib")?
    };
    stem.starts_with(crate_name).then_some(stem)
}

fn selected_relocated_stem<'a>(stem: &str, paths: &'a [NormalizedPath]) -> Option<&'a str> {
    let (crate_name, _) = stem.rsplit_once('-')?;
    paths.iter().find_map(|path| {
        path.file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| relocated_stem(name, crate_name))
    })
}

fn list_relocated_library_names(dir: &NormalizedPath) -> Result<Vec<String>, &'static str> {
    let entries = std::fs::read_dir(dir.as_path()).map_err(|_| UNRESOLVED_LIBRARY)?;
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|_| UNRESOLVED_LIBRARY)?;
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if has_relocated_library_extension(name) {
            names.push(name.to_owned());
        }
    }
    Ok(names)
}

fn record_relocated_stem(
    file_name: &str,
    crate_name: &str,
    stems: &mut std::collections::BTreeSet<String>,
) -> Result<(), &'static str> {
    let Some(stem) = relocated_stem(file_name, crate_name) else {
        return Ok(());
    };
    stems.insert(stem.to_owned());
    if stems.len() > MAX_RELOCATED_STEMS {
        return Err(UNRESOLVED_LIBRARY);
    }
    Ok(())
}

fn collect_relocated_stems(
    dir: &NormalizedPath,
    inventory: Option<&DirectoryInventory>,
    listing_slot: Option<&OnceLock<Result<Vec<String>, &'static str>>>,
    crate_name: &str,
    stems: &mut std::collections::BTreeSet<String>,
) -> Result<(), &'static str> {
    if let Some(inventory) = inventory {
        for path in inventory.paths.iter() {
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            record_relocated_stem(name, crate_name, stems)?;
        }
        return Ok(());
    }
    if let Some(slot) = listing_slot {
        let names = slot
            .get_or_init(|| list_relocated_library_names(dir))
            .as_ref()
            .map_err(|err| *err)?;
        for name in names {
            record_relocated_stem(name, crate_name, stems)?;
        }
        return Ok(());
    }
    let entries = std::fs::read_dir(dir.as_path()).map_err(|_| UNRESOLVED_LIBRARY)?;
    for entry in entries {
        let entry = entry.map_err(|_| UNRESOLVED_LIBRARY)?;
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        record_relocated_stem(name, crate_name, stems)?;
    }
    Ok(())
}

/// A cache hit may materialize metadata under a different Cargo filename.
/// Rustc can locate those files by crate name and exact embedded hash.
fn relocated_candidates(
    dependency: &Dependency,
    dirs: &[SearchDirectory],
    listings: Option<&RelocatedDirListings>,
    ctx: ResolveContext<'_>,
) -> Result<Vec<NormalizedPath>, &'static str> {
    let (crate_name, _) = dependency.stem.rsplit_once('-').ok_or(UNRESOLVED_LIBRARY)?;
    let mut stems = std::collections::BTreeSet::new();
    for (index, (dir, inventory)) in dirs.iter().enumerate() {
        let slot = listings.and_then(|slots| slots.get(index));
        collect_relocated_stems(dir, inventory.as_ref(), slot, crate_name, &mut stems)?;
    }
    let mut selected = None;
    for stem in &stems {
        let paths = candidates(stem, dirs, ctx.metadata_only)?;
        if matches_identity(
            dependency,
            &paths,
            ctx.compiler,
            ctx.compiler_hash,
            ctx.files,
            ctx.probe,
        )? && selected.replace(paths).is_some()
        {
            return Err("ambiguous relocated Rust dependency search");
        }
    }
    selected.ok_or(UNRESOLVED_LIBRARY)
}

fn inputs(
    externs: &[ExternCrate],
    dirs: &[NormalizedPath],
    compiler: &NormalizedPath,
    compiler_hash: ContentHash,
    files: &MetadataCache,
    probe: ProbeContext<'_>,
) -> Result<Vec<ExternCrate>, &'static str> {
    // Amortize the default sysroot inventory only across a large fanout. Small
    // graphs and explicit targets retain exact discovery and relocation reuse.
    if externs.len() >= INVENTORY_MIN_EXTERNS {
        for external in externs {
            if external.path.extension().is_some_and(|extension| {
                extension
                    .to_str()
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("rlib"))
            }) {
                let hash = files
                    .lookup_normalized(&external.path)
                    .map_err(|_| "unreadable Rust library")?;
                library_metadata::regular_archive(&external.path, hash, probe.probe_dir)?;
            }
        }
        if let Some(inputs) =
            super::library_inventory::inputs(dirs, compiler, compiler_hash, files, probe)?
        {
            return Ok(inputs);
        }
    }
    named_inputs(externs, dirs, compiler, compiler_hash, files, probe, false)
}

fn search_directories(
    dirs: &[NormalizedPath],
    sysroot: NormalizedPath,
    use_inventory: bool,
) -> Vec<SearchDirectory> {
    let mut paths = dirs.to_vec();
    if !paths.contains(&sysroot) {
        paths.push(sysroot);
    }
    let use_inventory = use_inventory && kernal_api::platform::host::target_is_linux();
    paths
        .into_iter()
        .map(|path| {
            // The index only rules out absent names. Always stat candidates
            // so symlinks and permissions retain their normal semantics.
            let inventory = use_inventory.then(|| indexed_names(&path)).flatten();
            (path, inventory)
        })
        .collect()
}

/// Assign stable, hash-free synthetic extern names (`{INPUT_PREFIX}{filename}`,
/// with ordinal disambiguator `#{n}` only when two distinct files share a
/// basename; soldr#5763 T1-2). Content hashes are verified separately in
/// `ArtifactKey` by `collect_rustc_extern_hashes`.
fn assign_transitive_extern_names(
    paths: Vec<NormalizedPath>,
) -> Result<Vec<ExternCrate>, &'static str> {
    let mut keyed: Vec<(String, NormalizedPath)> = Vec::with_capacity(paths.len());
    for path in paths {
        let filename = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or("invalid Rust library filename")?
            .to_owned();
        keyed.push((filename, path));
    }
    keyed.sort_by(|(left_name, left_path), (right_name, right_path)| {
        left_name
            .cmp(right_name)
            .then_with(|| left_path.cmp(right_path))
    });
    keyed.dedup_by(|a, b| a.1 == b.1);

    let mut seen_counts: HashMap<String, usize> = HashMap::new();
    let mut result = Vec::with_capacity(keyed.len());
    for (filename, path) in keyed {
        let ordinal = seen_counts.entry(filename.clone()).or_insert(0);
        let name = if *ordinal == 0 {
            format!("{INPUT_PREFIX}{filename}")
        } else {
            format!("{INPUT_PREFIX}{filename}#{ordinal}")
        };
        *ordinal += 1;
        result.push(ExternCrate { name, path });
    }
    result.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(result)
}

fn named_inputs(
    externs: &[ExternCrate],
    dirs: &[NormalizedPath],
    compiler: &NormalizedPath,
    compiler_hash: ContentHash,
    files: &MetadataCache,
    probe: ProbeContext<'_>,
    metadata_only: bool,
) -> Result<Vec<ExternCrate>, &'static str> {
    // Partition root `--extern` entries: when Cargo passes both
    // `--extern foo=.../libfoo-H.rlib` and `--extern foo=.../libfoo-H.rmeta`,
    // inspect only the `.rmeta` via `-Zls=root` and verify the paired `.rlib`
    // via lightweight archive + embedded metadata header checks (soldr#5763 T2-1).
    //
    // `A4-10`: when Cargo passes an unpaired stub `.rlib` (`-Z embed-metadata=no`)
    // without `--extern foo=.../libfoo-H.rmeta`, probe an on-disk sibling `.rmeta`,
    // inspect it, verify the `.rlib` against it, and include the sibling `.rmeta`
    // in `resolved_paths` so its bytes are content-hashed too.
    let mut inspect_paths: Vec<NormalizedPath> = Vec::with_capacity(externs.len());
    let mut inspect_index_by_key: HashMap<(String, NormalizedPath), usize> =
        HashMap::with_capacity(externs.len());
    let mut pending_rlibs: Vec<(&ExternCrate, NormalizedPath)> = Vec::new();
    let mut discovered_sibling_rmetas: Vec<NormalizedPath> = Vec::new();
    for external in externs {
        let is_rlib = external
            .path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("rlib"));
        if is_rlib {
            let sibling_rmeta =
                NormalizedPath::new(external.path.as_path().with_extension("rmeta"));
            if externs
                .iter()
                .any(|other| other.name == external.name && other.path == sibling_rmeta)
            {
                pending_rlibs.push((external, sibling_rmeta));
                continue;
            }
            if sibling_rmeta.as_path().is_file()
                && library_metadata::is_stub_rlib(&external.path, files, probe.probe_dir)
            {
                let key = (external.name.clone(), sibling_rmeta.clone());
                if !inspect_index_by_key.contains_key(&key) {
                    let idx = inspect_paths.len();
                    inspect_paths.push(sibling_rmeta.clone());
                    inspect_index_by_key.insert(key, idx);
                    discovered_sibling_rmetas.push(sibling_rmeta.clone());
                }
                pending_rlibs.push((external, sibling_rmeta));
                continue;
            }
        }
        let key = (external.name.clone(), external.path.clone());
        if !inspect_index_by_key.contains_key(&key) {
            let idx = inspect_paths.len();
            inspect_paths.push(external.path.clone());
            inspect_index_by_key.insert(key, idx);
        }
    }

    let roots = if inspect_paths.len() >= PARALLEL_EXTERN_THRESHOLD {
        inspect_paths
            .par_iter()
            .map(|path| library_metadata::inspect(compiler, compiler_hash, path, files, probe))
            .collect::<Result<Vec<_>, _>>()?
    } else {
        inspect_paths
            .iter()
            .map(|path| library_metadata::inspect(compiler, compiler_hash, path, files, probe))
            .collect::<Result<Vec<_>, _>>()?
    };

    let paired_rlibs: Vec<(&ExternCrate, usize)> = pending_rlibs
        .into_iter()
        .map(|(rlib, sibling_rmeta)| {
            let rmeta_idx = inspect_index_by_key[&(rlib.name.clone(), sibling_rmeta)];
            (rlib, rmeta_idx)
        })
        .collect();
    if paired_rlibs.len() >= PARALLEL_EXTERN_THRESHOLD {
        paired_rlibs.par_iter().try_for_each(|(rlib, rmeta_idx)| {
            library_metadata::verify_paired_rlib(
                compiler,
                compiler_hash,
                &rlib.path,
                &inspect_paths[*rmeta_idx],
                &roots[*rmeta_idx],
                files,
                probe,
            )
        })?;
    } else {
        for (rlib, rmeta_idx) in &paired_rlibs {
            library_metadata::verify_paired_rlib(
                compiler,
                compiler_hash,
                &rlib.path,
                &inspect_paths[*rmeta_idx],
                &roots[*rmeta_idx],
                files,
                probe,
            )?;
        }
    }

    let mut resolved_paths: Vec<NormalizedPath> = Vec::new();
    let mut seen_paths: HashSet<NormalizedPath> = HashSet::new();
    for sibling_rmeta in discovered_sibling_rmetas {
        if seen_paths.insert(sibling_rmeta.clone()) {
            resolved_paths.push(sibling_rmeta);
        }
    }
    let mut inspected = HashSet::new();
    let mut searches: HashMap<&str, TripleSearchState> = HashMap::new();
    let mut lookups: Vec<(&str, &str, Vec<NormalizedPath>)> = Vec::new();
    for metadata in &roots {
        // Each root carries the complete closure. Workspace links often repeat
        // the same sysroot crates in dozens of roots: verify each identity once
        // per request, while still rechecking directory membership on every hit.
        let dependencies = metadata
            .dependencies
            .iter()
            .filter(|dependency| {
                inspected.insert((
                    metadata.triple.as_str(),
                    dependency.stem.as_str(),
                    dependency.hash,
                ))
            })
            .collect::<Vec<_>>();
        if dependencies.is_empty() {
            continue;
        }
        let (search, listings) = match searches.entry(metadata.triple.as_str()) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                let sysroot = library_metadata::target_directory(
                    compiler,
                    compiler_hash,
                    Some(&metadata.triple),
                    probe,
                )?;
                let use_inventory =
                    dependencies.len() >= INVENTORY_MIN_EXTERNS || dirs.len() >= INVENTORY_MIN_DIRS;
                let search =
                    SearchIndex::from_dirs(search_directories(dirs, sysroot, use_inventory));
                let listings: Vec<OnceLock<Result<Vec<String>, &'static str>>> =
                    (0..search.dirs.len()).map(|_| OnceLock::new()).collect();
                entry.insert((search, listings))
            }
        };
        let resolve_ctx = ResolveContext {
            compiler,
            compiler_hash,
            files,
            probe,
            metadata_only,
        };
        // rustc's crate-number table includes the complete external crate
        // closure, not only the producer's direct --extern declarations.
        let groups = if dependencies.len() >= PARALLEL_DEP_THRESHOLD {
            dependencies
                .par_iter()
                .map(|dependency| {
                    // An unused explicit alias need not participate in rustc's crate
                    // lookup. Resolve each named dependency through its search paths.
                    resolve_indexed(dependency, search, Some(listings.as_slice()), resolve_ctx)
                })
                .collect::<Result<Vec<_>, _>>()?
        } else {
            dependencies
                .iter()
                .map(|dependency| {
                    resolve_indexed(dependency, search, Some(listings.as_slice()), resolve_ctx)
                })
                .collect::<Result<Vec<_>, _>>()?
        };
        for (dependency, paths) in dependencies.iter().zip(&groups) {
            lookups.push((
                metadata.triple.as_str(),
                dependency.stem.as_str(),
                paths.clone(),
            ));
        }
        for paths in groups {
            for path in paths {
                if path
                    .extension()
                    .is_some_and(|extension| extension == "rlib")
                {
                    super::native_inputs::require_regular_archive(path.as_path())?;
                }
                if !seen_paths.insert(path.clone()) {
                    continue;
                }
                let _ = files
                    .lookup_normalized(&path)
                    .map_err(|_| "unreadable transitive Rust input")?;
                resolved_paths.push(path);
            }
        }
    }
    // A parallel Cargo job can publish a preferred name after the snapshot.
    // Refuse cache reuse if any directory used for a negative lookup changed.
    for (triple, (search, _)) in &searches {
        verify_search_lookups(triple, &search.dirs, &lookups, metadata_only)?;
    }
    assign_transitive_extern_names(resolved_paths)
}

/// Pathless `--extern` names admitted by
/// [`crate::compiler::is_sysroot_extern`], in argv order without duplicates.
fn sysroot_extern_names(args: &[String]) -> Vec<String> {
    let mut names = Vec::new();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let spec = if arg == "--extern" {
            args.next().map(String::as_str)
        } else {
            arg.strip_prefix("--extern=")
        };
        let Some(spec) = spec.filter(|spec| !spec.contains('=')) else {
            continue;
        };
        if crate::compiler::is_sysroot_extern(spec) {
            let name = spec.strip_prefix("noprelude:").unwrap_or(spec).to_owned();
            if !names.contains(&name) {
                names.push(name);
            }
        }
    }
    names
}

/// The single library rustc selects for a toolchain crate in its default
/// target directory. The sysroot ships exactly one `lib<name>-<hash>` rlib
/// per crate; anything else is refused rather than guessed.
fn sysroot_library(name: &str, sysroot: &NormalizedPath) -> Result<NormalizedPath, &'static str> {
    let prefix = format!("lib{name}-");
    let mut found = None;
    for entry in std::fs::read_dir(sysroot.as_path())
        .map_err(|_| "unreadable default Rust target libraries")?
    {
        let path = entry
            .map_err(|_| "unreadable default Rust target libraries")?
            .path();
        let Some(file) = path.file_name().and_then(|file| file.to_str()) else {
            continue;
        };
        if file.starts_with(&prefix)
            && file.ends_with(".rlib")
            && found.replace(NormalizedPath::new(&path)).is_some()
        {
            return Err("ambiguous sysroot Rust library");
        }
    }
    found.ok_or("unresolved sysroot Rust library")
}

/// Resolution runs on the blocking lane, without retaining any data guard.
/// The normal extern-input machinery then verifies these paths on all hit and
/// publication lanes, and the daemon watcher tracks them like explicit inputs.
pub(in crate::daemon::server) async fn complete_context(
    state: &Arc<SharedState>,
    compilation: &crate::compiler::CacheableCompilation,
    result: &mut BuildContextResult,
    cwd: &Path,
    client_env: &[(String, String)],
) -> Result<(), &'static str> {
    let BuildContextResult::Rustc {
        rustc_args,
        rustc_ctx,
        ..
    } = result
    else {
        return Ok(());
    };
    let externs: Vec<_> = rustc_args
        .externs
        .iter()
        .filter(|input| !input.name.starts_with(NATIVE_INPUT_PREFIX))
        .cloned()
        .collect();
    let sysroot_names = sysroot_extern_names(&compilation.original_args);
    if externs.is_empty() && sysroot_names.is_empty() {
        return Ok(());
    }
    let mut seen = HashSet::new();
    let dirs = rustc_args
        .search_paths
        .iter()
        .filter(|path| path.kind == "dependency" || path.kind == "all")
        .map(|path| &path.path)
        .filter(|path| seen.insert(*path))
        .cloned()
        .collect::<Vec<_>>();
    let compiler = super::rustc_identity_path(compilation, cwd);
    let compiler_hash = rustc_ctx.compiler_hash;
    let inventory_link = rustc_args.crate_types == ["staticlib"]
        && rustc_args.target.is_none()
        && !rustc_args.emit_types.iter().any(|kind| kind == "metadata")
        && !super::library_inventory::candidate(compilation.output_file.as_path());
    let metadata_only = metadata_only_transitive_inputs(rustc_args);
    let state = Arc::clone(state);
    let target = rustc_args.target.clone();
    let probe_cwd = cwd.to_path_buf();
    let probe_env = super::super::compiler_spawn::rustup_probe_env(client_env);
    let resolved = kernal_api::async_engine::launch_blocking(move || {
        // Open/initialize the durable library-metadata cache on the blocking
        // pool rather than on a Tokio worker thread (soldr#4763).
        library_metadata::set_durable_dir(state.cache_dir.as_path());
        let files = state.cache_system.metadata();
        let probe = ProbeContext {
            probe_dir: state.depfile_tmpdir.as_path(),
            cwd: probe_cwd.as_path(),
            env: &probe_env,
        };
        let mut sysroot_paths = Vec::new();
        if !sysroot_names.is_empty() {
            let sysroot = library_metadata::target_directory(
                &compiler,
                compiler_hash,
                target.as_deref(),
                probe,
            )?;
            for name in &sysroot_names {
                let path = sysroot_library(name, &sysroot)?;
                let _ = files
                    .lookup_normalized(&path)
                    .map_err(|_| "unreadable sysroot Rust library")?;
                let _ = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .ok_or("invalid Rust library filename")?;
                // Rustc resolves the pathless extern in this sysroot. Shipped
                // sysroot rlibs need not carry inspectable metadata, and the
                // closure (std/core/alloc) is the same toolchain the compiler
                // identity already keys, so key the selected bytes only.
                sysroot_paths.push(path);
            }
        }
        let mut resolved = if externs.is_empty() {
            Ok(Vec::new())
        } else if inventory_link {
            inputs(&externs, &dirs, &compiler, compiler_hash, files, probe)
        } else {
            named_inputs(
                &externs,
                &dirs,
                &compiler,
                compiler_hash,
                files,
                probe,
                metadata_only,
            )
        }?;
        if !sysroot_paths.is_empty() {
            if inventory_link {
                for input in assign_transitive_extern_names(sysroot_paths)? {
                    if !resolved.iter().any(|known| known.path == input.path) {
                        resolved.push(input);
                    }
                }
                resolved.sort_by(|left, right| left.name.cmp(&right.name));
            } else {
                let mut combined: Vec<NormalizedPath> =
                    resolved.into_iter().map(|input| input.path).collect();
                combined.extend(sysroot_paths);
                resolved = assign_transitive_extern_names(combined)?;
            }
        }
        Ok(resolved)
    })
    .await;
    match resolved {
        Ok(Ok(inputs)) => {
            for input in inputs {
                rustc_ctx.extern_crates.push((
                    input.name.clone(),
                    input.path.to_string_lossy().into_owned(),
                ));
                rustc_args.externs.push(input);
            }
            rustc_ctx.extern_crates.sort();
            Ok(())
        }
        Ok(Err(reason)) => Err(reason),
        Err(error) => {
            tracing::debug!(?error, "transitive Rust library inspection task failed");
            Err("Rust library inspection task failed")
        }
    }
}

#[cfg(test)]
#[path = "library_inputs_tests.rs"]
mod tests;
