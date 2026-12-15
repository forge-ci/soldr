//! Bounded, cached inspection of rustc's own metadata; never changes compile argv.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use crate::core::{
    sync::{Gate, State},
    NormalizedPath,
};
use crate::fscache::MetadataCache;
use crate::hash::ContentHash;

const STATE_WAIT: Duration = Duration::from_secs(1);
const CACHE_TIMEOUT: &str = "timed out acquiring Rust library metadata cache";
const PROBE_WAIT: Duration = Duration::from_secs(30);
const NUM_SHARDS: usize = 64;
const MAX_ENTRIES_PER_SHARD: usize = 128; // 64 * 128 = 8,192 entries (soldr#5025)
const MAX_TARGET_DIRECTORIES: usize = 256;

#[derive(Debug)]
pub(super) struct Dependency {
    pub stem: String,
    pub hash: u128,
}

#[derive(Debug)]
pub(super) struct Metadata {
    pub stem: String,
    pub hash: u128,
    pub triple: String,
    pub dependencies: Vec<Dependency>,
}

#[derive(Default)]
struct ParsedEntry {
    probe_gate: Arc<Gate>,
    metadata: OnceLock<Arc<Metadata>>,
    last_used: AtomicU64,
}

type ParsedCache = HashMap<(ContentHash, ContentHash), Arc<ParsedEntry>>;
type DirectoryCache = HashMap<(NormalizedPath, ContentHash, Option<String>), NormalizedPath>;
type RegularArchiveCache = HashMap<ContentHash, u64>;
static PARSED: OnceLock<Box<[State<ParsedCache>]>> = OnceLock::new();
static DIRECTORIES: OnceLock<State<DirectoryCache>> = OnceLock::new();
static REGULAR_ARCHIVES: OnceLock<Box<[State<RegularArchiveCache>]>> = OnceLock::new();
static ACCESS_TICK: AtomicU64 = AtomicU64::new(1);

fn next_tick() -> u64 {
    ACCESS_TICK.fetch_add(1, Ordering::Relaxed)
}

fn shard_index<K: Hash>(key: &K) -> usize {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    key.hash(&mut hasher);
    (hasher.finish() as usize) % NUM_SHARDS
}

#[cfg(test)]
std::thread_local! { static PROBE_COUNT: std::cell::Cell<u64> = const { std::cell::Cell::new(0) }; }

#[cfg(test)]
pub(super) fn probe_count() -> u64 {
    PROBE_COUNT.with(std::cell::Cell::get)
}

#[derive(Default)]
struct DurableKvState {
    legacy_dir: Option<NormalizedPath>,
    attempted_dir: Option<NormalizedPath>,
    store: Option<Arc<crate::core::kv_store::FjallMetadataStore>>,
}

static DURABLE_KV: OnceLock<State<DurableKvState>> = OnceLock::new();
static DURABLE_KV_INIT_GATE: OnceLock<Arc<Gate>> = OnceLock::new();

fn durable_kv_state() -> &'static State<DurableKvState> {
    DURABLE_KV.get_or_init(|| State::new(DurableKvState::default()))
}

fn durable_kv_init_gate() -> &'static Arc<Gate> {
    DURABLE_KV_INIT_GATE.get_or_init(|| Arc::new(Gate::new()))
}

fn current_durable_kv() -> Option<Arc<crate::core::kv_store::FjallMetadataStore>> {
    durable_kv_state()
        .try_with_blocking_for(STATE_WAIT, |slot| slot.store.clone())
        .ok()
        .flatten()
}

/// Persist probe output across daemon restarts and generations inside the
/// daemon-exclusive Fjall `rust_lib_meta_v1` keyspace (soldr#4705, replacing
/// thousands of loose `.ls` files in `rust-library-metadata-v1/`). Legacy `.ls`
/// files are still read as a transparent fallback when present.
///
/// Must run on a blocking thread (never a Tokio worker): opening Fjall performs
/// synchronous filesystem recovery and locking. Uses `FJALL_KV_DIR_NAME`
/// (`fjall-kv/`) rather than `kv/` so it never collides with
/// `zccache_artifact::kv::KvStore` (`exec_store`), serializes initialization
/// across concurrent `--extern` compiles, and latches failed opens for this
/// cache directory so a damaged store falls back cleanly to `.ls` files
/// without retrying on every compile (soldr#4763).
pub(in crate::daemon::server) fn set_durable_dir(dir: &Path) {
    let legacy_dir = NormalizedPath::new(dir.join("rust-library-metadata-v1"));
    let kv_dir = NormalizedPath::new(dir.join(crate::core::kv_store::FJALL_KV_DIR_NAME));
    let already_attempted = durable_kv_state()
        .try_with_blocking_for(STATE_WAIT, |slot| {
            slot.attempted_dir.as_ref() == Some(&kv_dir)
        })
        .unwrap_or(false);
    if already_attempted {
        return;
    }
    let Ok(_init_guard) = durable_kv_init_gate().try_blocking_acquire_for(PROBE_WAIT) else {
        return;
    };
    let already_attempted = durable_kv_state()
        .try_with_blocking_for(STATE_WAIT, |slot| {
            slot.attempted_dir.as_ref() == Some(&kv_dir)
        })
        .unwrap_or(false);
    if already_attempted {
        return;
    }
    let opened = match crate::core::kv_store::FjallMetadataStore::open_default(kv_dir.as_path()) {
        Ok(store) => Some(Arc::new(store)),
        Err(error) => {
            tracing::warn!(
                %error,
                path = %kv_dir.display(),
                "failed to open fjall rust_lib_meta_v1 store; falling back to loose .ls metadata files"
            );
            None
        }
    };
    let previous = durable_kv_state()
        .try_with_blocking_for(STATE_WAIT, |slot| {
            slot.legacy_dir = Some(legacy_dir);
            slot.attempted_dir = Some(kv_dir);
            std::mem::replace(&mut slot.store, opened)
        })
        .ok()
        .flatten();
    drop(previous);
}

/// Flush and release the process-cached Fjall `rust_lib_meta_v1` handle on
/// daemon shutdown so buffered writes persist cleanly and `fjall-kv/lock` is
/// released before `cache_root_lock` is dropped (soldr#4763).
pub(in crate::daemon::server) fn flush_and_close_durable_kv(dir: &Path, sync: bool) {
    let kv_dir = NormalizedPath::new(dir.join(crate::core::kv_store::FJALL_KV_DIR_NAME));
    let Ok(_init_guard) = durable_kv_init_gate().try_blocking_acquire_for(PROBE_WAIT) else {
        tracing::warn!(
            path = %kv_dir.display(),
            "timed out waiting for fjall rust_lib_meta_v1 init gate during shutdown"
        );
        return;
    };
    let store = durable_kv_state()
        .try_with_blocking_for(STATE_WAIT, |slot| {
            if slot.attempted_dir.as_ref() == Some(&kv_dir) {
                slot.legacy_dir = None;
                slot.attempted_dir = None;
                slot.store.take()
            } else {
                None
            }
        })
        .ok()
        .flatten();
    if let Some(store) = store {
        let flush_res = if sync {
            store.sync_durable()
        } else {
            store.flush_buffered()
        };
        if let Err(error) = flush_res {
            tracing::warn!(
                %error,
                path = %kv_dir.display(),
                "failed to flush fjall rust_lib_meta_v1 store on shutdown"
            );
        }
        drop(store);
    }
}

fn durable_key(key: (ContentHash, ContentHash)) -> String {
    format!("{}-{}", key.0.to_hex(), key.1.to_hex())
}

fn durable_path(key: (ContentHash, ContentHash)) -> Option<NormalizedPath> {
    let dir = durable_kv_state()
        .try_with_blocking_for(STATE_WAIT, |slot| slot.legacy_dir.clone())
        .ok()
        .flatten()?;
    Some(NormalizedPath::new(dir.as_path().join(format!(
        "{}-{}.ls",
        key.0.to_hex(),
        key.1.to_hex()
    ))))
}

fn durable_read(key: (ContentHash, ContentHash)) -> Option<Metadata> {
    let kv = current_durable_kv();
    if let Some(store) = kv.as_deref() {
        if let Ok(Some(text)) = store.get_rust_lib_meta(&durable_key(key)) {
            if let Ok(parsed) = parse(&text) {
                return Some(parsed);
            }
        }
    }
    let text = std::fs::read_to_string(durable_path(key)?.as_path()).ok()?;
    let parsed = parse(&text).ok()?;
    if let Some(store) = kv.as_deref() {
        let _ = store.put_rust_lib_meta(&durable_key(key), &text);
    }
    Some(parsed)
}

fn write_disk_cache(key: (ContentHash, ContentHash), text: &str) {
    if let Some(store) = current_durable_kv() {
        if store.put_rust_lib_meta(&durable_key(key), text).is_ok() {
            return;
        }
    }
    let Some(path) = durable_path(key) else {
        return;
    };
    let Some(dir) = path.as_path().parent() else {
        return;
    };
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    if let Ok(mut file) = tempfile::NamedTempFile::new_in(dir) {
        use std::io::Write;
        if file.write_all(text.as_bytes()).is_ok() {
            let _ = file.persist(path.as_path());
        }
    }
}

fn parsed_cache_shard(key: &(ContentHash, ContentHash)) -> &'static State<ParsedCache> {
    let shards = PARSED.get_or_init(|| {
        (0..NUM_SHARDS)
            .map(|_| State::new(HashMap::new()))
            .collect::<Vec<_>>()
            .into_boxed_slice()
    });
    &shards[shard_index(key)]
}

fn regular_archive_shard(digest: &ContentHash) -> &'static State<RegularArchiveCache> {
    let shards = REGULAR_ARCHIVES.get_or_init(|| {
        (0..NUM_SHARDS)
            .map(|_| State::new(HashMap::new()))
            .collect::<Vec<_>>()
            .into_boxed_slice()
    });
    &shards[shard_index(digest)]
}

fn component(value: &str) -> bool {
    !value.is_empty() && value.len() <= 255 && !value.contains(['/', '\\', ':'])
}

/// `-Zls=root` is an inspection-only rustc facility. Bootstrap is confined to
/// this child: user compilations retain their original stable/nightly policy.
/// Unknown output, including a compiler rejecting the facility, fails closed.
pub(super) fn parse(text: &str) -> Result<Metadata, &'static str> {
    let mut lines = text.lines();
    if lines.next() != Some("Crate info:") {
        return Err("unrecognized rustc library metadata");
    }
    let stem = lines
        .next()
        .and_then(|line| line.strip_prefix("name "))
        .filter(|name| component(name))
        .ok_or("invalid metadata crate name")?;
    let hash = lines
        .next()
        .and_then(|line| line.strip_prefix("hash "))
        .and_then(|line| line.split_whitespace().next())
        .and_then(|hash| u128::from_str_radix(hash, 16).ok())
        .ok_or("invalid metadata crate hash")?;
    let mut triple = None;
    let mut dependencies = Vec::new();
    let mut in_dependencies = false;
    let mut ended_dependencies = false;
    for line in lines {
        if let Some(value) = line.strip_prefix("triple ") {
            triple = Some(value.to_string());
        } else if line == "=External Dependencies=" {
            in_dependencies = true;
        } else if in_dependencies && line.trim().is_empty() {
            ended_dependencies = true;
        } else if in_dependencies && !line.trim().is_empty() {
            let fields: Vec<_> = line.split_whitespace().collect();
            if ended_dependencies
                || fields.len() < 9
                || fields[0].parse::<usize>().ok() != Some(dependencies.len() + 1)
                || !component(fields[1])
                || fields[2] != "hash"
                || fields[4] != "host_hash"
                || fields[5] != "None"
                || fields[6] != "kind"
                || dependencies.len() >= 1024
            {
                return Err("unsupported rustc dependency metadata");
            }
            dependencies.push(Dependency {
                stem: fields[1].to_string(),
                hash: u128::from_str_radix(fields[3], 16).map_err(|_| "invalid dependency hash")?,
            });
        }
    }
    let triple = triple
        .filter(|value| component(value))
        .ok_or("missing metadata target")?;
    if !in_dependencies || !ended_dependencies {
        return Err("missing or incomplete metadata dependency list");
    }
    Ok(Metadata {
        stem: stem.to_string(),
        hash,
        triple,
        dependencies,
    })
}

fn probe(spec: kernal_api::SpawnSpec, compiler: &Path) -> Result<String, &'static str> {
    #[cfg(test)]
    PROBE_COUNT.with(|count| count.set(count.get() + 1));
    let output = crate::core::small_tool::output_for_recorded(
        &compiler.display().to_string(),
        spec,
        PROBE_WAIT,
    )
    .map_err(|_| "rustc library inspection failed")?;
    if output.exit.raw_code() != 0 {
        return Err("rustc library inspection exited unsuccessfully");
    }
    String::from_utf8(output.stdout).map_err(|_| "non-UTF8 rustc library inspection")
}

fn snapshot(
    library: &NormalizedPath,
    digest: ContentHash,
    probe_dir: &Path,
) -> Result<(tempfile::TempDir, NormalizedPath), &'static str> {
    let snapshot_dir =
        tempfile::tempdir_in(probe_dir).map_err(|_| "metadata snapshot directory failed")?;
    let snapshot = snapshot_dir
        .path()
        .join(library.file_name().ok_or("invalid library filename")?);
    {
        let mut source =
            std::fs::File::open(library).map_err(|_| "metadata snapshot source failed")?;
        let mut target =
            std::fs::File::create(&snapshot).map_err(|_| "metadata snapshot file failed")?;
        std::io::copy(&mut source, &mut target).map_err(|_| "metadata snapshot copy failed")?;
    }
    // This runs under a per-key gate on a Rayon worker. Parallel hashing can
    // let that worker run a waiter for its own gate before the hash returns.
    // Same identity rule as the metadata cache that produced `digest`
    // (`deps/lib*.so` keyed without its checkout runpath, zccache#2269).
    let snapshot_digest = crate::fscache::relocatable::file_identity(library, &snapshot);
    if snapshot_digest.ok() != Some(digest) {
        return Err("Rust library changed while snapshotting metadata");
    }
    Ok((snapshot_dir, snapshot.into()))
}

/// The format verdict belongs to the verified bytes, never a path/mtime alone.
pub(super) fn regular_archive(
    library: &NormalizedPath,
    digest: ContentHash,
    probe_dir: &Path,
) -> Result<(), &'static str> {
    let cache = regular_archive_shard(&digest);
    if cache
        .try_with_blocking_for(STATE_WAIT, |cache| {
            if let Some(last_used) = cache.get_mut(&digest) {
                *last_used = next_tick();
                true
            } else {
                false
            }
        })
        .map_err(|_| CACHE_TIMEOUT)?
    {
        return Ok(());
    }
    let (_snapshot_dir, snapshot) = snapshot(library, digest, probe_dir)?;
    super::native_inputs::require_regular_archive(&snapshot)?;
    cache
        .try_with_blocking_for(STATE_WAIT, |cache| {
            if !cache.contains_key(&digest) && cache.len() >= MAX_ENTRIES_PER_SHARD {
                if let Some(old) = cache
                    .iter()
                    .min_by_key(|(_, tick)| **tick)
                    .map(|(key, _)| *key)
                {
                    cache.remove(&old);
                }
            }
            cache.insert(digest, next_tick());
        })
        .map_err(|_| CACHE_TIMEOUT)?;
    Ok(())
}

/// Execution context for rustc metadata/sysroot probes so rustup proxies
/// resolve the same toolchain as the user compile.
#[derive(Clone, Copy)]
pub(super) struct ProbeContext<'a> {
    pub(super) probe_dir: &'a Path,
    pub(super) cwd: &'a Path,
    pub(super) env: &'a [(String, String)],
}

impl<'a> ProbeContext<'a> {
    pub(super) fn effective_cwd(self) -> &'a Path {
        if self.cwd.is_dir() {
            self.cwd
        } else {
            self.probe_dir
        }
    }

    #[cfg(test)]
    pub(super) fn for_dir(dir: &'a Path) -> Self {
        Self {
            probe_dir: dir,
            cwd: dir,
            env: &[],
        }
    }
}

pub(super) fn inspect(
    compiler: &NormalizedPath,
    compiler_hash: ContentHash,
    library: &NormalizedPath,
    files: &MetadataCache,
    ctx: ProbeContext<'_>,
) -> Result<Arc<Metadata>, &'static str> {
    // The daemon's normal metadata cache owns stat/identity/racy-write checks.
    let digest = files
        .lookup_normalized(library)
        .map_err(|_| "unreadable Rust library")?;
    let key = (compiler_hash, digest);
    let (metadata, recheck_digest) =
        cached_probe(parsed_cache_shard(&key), key, PROBE_WAIT, || {
            if let Some(metadata) = durable_read((compiler_hash, digest)) {
                return Ok(metadata);
            }
            // Inspect an immutable private copy whose digest is the memo key. Merely
            // hashing the original before/after a child would allow an ABA replacement
            // to memoize another file's metadata under the original digest.
            let (_snapshot_dir, snapshot) = snapshot(library, digest, ctx.probe_dir)?;
            if library
                .extension()
                .is_some_and(|extension| extension == "rlib")
            {
                super::native_inputs::require_regular_archive(&snapshot)?;
            }
            let spec = super::super::compiler_spawn::rustc_library_metadata_probe_spawn(
                compiler.as_path(),
                &snapshot,
                ctx.effective_cwd(),
                ctx.env,
            );
            let text = probe(spec, compiler.as_path())?;
            let metadata = parse(&text)?;
            write_disk_cache((compiler_hash, digest), &text);
            Ok(metadata)
        })?;
    // The shared result describes the verified snapshot. Each caller that
    // probed or waited still checks that its own path has the expected bytes.
    if recheck_digest && files.lookup_normalized(library).ok() != Some(digest) {
        return Err("Rust library changed during metadata inspection");
    }
    Ok(metadata)
}

fn cached_probe(
    cache: &State<ParsedCache>,
    key: (ContentHash, ContentHash),
    wait: Duration,
    inspect: impl FnOnce() -> Result<Metadata, &'static str>,
) -> Result<(Arc<Metadata>, bool), &'static str> {
    let (entry, retired) = cache
        .try_with_blocking_for(STATE_WAIT, |cache| {
            if let Some(entry) = cache.get(&key) {
                entry.last_used.store(next_tick(), Ordering::Relaxed);
                return (Arc::clone(entry), None);
            }

            let retired = if cache.len() >= MAX_ENTRIES_PER_SHARD {
                // An active reader or producer may still be inspecting this key.
                // Keep its entry reachable so other callers can join the flight.
                cache
                    .iter()
                    .filter(|(_, entry)| Arc::strong_count(entry) == 1)
                    .min_by_key(|(_, entry)| entry.last_used.load(Ordering::Relaxed))
                    .map(|(key, _)| *key)
                    .and_then(|old| cache.remove(&old))
            } else {
                None
            };
            let entry = Arc::new(ParsedEntry {
                probe_gate: Arc::new(Gate::new()),
                metadata: OnceLock::new(),
                last_used: AtomicU64::new(next_tick()),
            });
            if cache.len() < MAX_ENTRIES_PER_SHARD {
                cache.insert(key, Arc::clone(&entry));
            }
            (entry, retired)
        })
        .map_err(|_| CACHE_TIMEOUT)?;
    drop(retired);

    if let Some(metadata) = entry.metadata.get() {
        return Ok((Arc::clone(metadata), false));
    }
    let _permit = entry
        .probe_gate
        .try_blocking_acquire_for(wait)
        .map_err(|_| "timed out waiting for Rust library metadata inspection")?;
    let metadata = match entry.metadata.get() {
        Some(metadata) => Arc::clone(metadata),
        None => {
            let metadata = Arc::new(inspect()?);
            Arc::clone(entry.metadata.get_or_init(|| metadata))
        }
    };
    Ok((metadata, true))
}

pub(super) fn target_directory(
    compiler: &NormalizedPath,
    compiler_hash: ContentHash,
    triple: Option<&str>,
    ctx: ProbeContext<'_>,
) -> Result<NormalizedPath, &'static str> {
    let cache = DIRECTORIES.get_or_init(|| State::new(HashMap::new()));
    let key = (compiler.clone(), compiler_hash, triple.map(str::to_owned));
    if let Some(path) = cache
        .try_with_blocking_for(STATE_WAIT, |cache| cache.get(&key).cloned())
        .map_err(|_| CACHE_TIMEOUT)?
    {
        return Ok(path);
    }
    let spec = super::super::compiler_spawn::rustc_target_library_probe_spawn(
        compiler.as_path(),
        triple,
        ctx.effective_cwd(),
        ctx.env,
    );
    let output = probe(spec, compiler.as_path())?;
    let path = NormalizedPath::new(output.trim());
    if !path.is_absolute() || !path.is_dir() {
        return Err("unresolved default Rust target libraries");
    }
    cache
        .try_with_blocking_for(STATE_WAIT, |cache| {
            if cache.len() >= MAX_TARGET_DIRECTORIES {
                if let Some(old) = cache.keys().next().cloned() {
                    cache.remove(&old);
                }
            }
            cache.insert(key, path.clone());
        })
        .map_err(|_| CACHE_TIMEOUT)?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn parsed_cache_acquisition_timeout_allows_uncached_compile() {
        let cache = State::new(HashMap::new());
        let key = (
            crate::hash::hash_bytes(b"compiler"),
            crate::hash::hash_bytes(b"rlib"),
        );
        let deadline = Duration::from_secs(10);
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        std::thread::scope(|scope| {
            let cache = &cache;
            let holder = scope.spawn(move || {
                cache.with_blocking_for(STATE_WAIT, |_| {
                    started_tx.send(()).unwrap();
                    release_rx.recv_timeout(deadline)
                })
            });
            started_rx.recv_timeout(deadline).unwrap();
            let result = cached_probe(cache, key, PROBE_WAIT, || Err("unexpected probe"));
            release_tx.send(()).unwrap();
            holder.join().unwrap().unwrap();
            assert!(matches!(
                result,
                Err("timed out acquiring Rust library metadata cache")
            ));
            let (metadata, _) = cached_probe(cache, key, PROBE_WAIT, || {
                Ok(Metadata {
                    stem: "test".into(),
                    hash: 0,
                    triple: "test".into(),
                    dependencies: Vec::new(),
                })
            })
            .unwrap();
            assert_eq!(metadata.stem, "test");
        });
    }

    #[test]
    fn perf_concurrent_metadata_inspections_share_a_probe() {
        let cache = State::new(HashMap::new());
        let key = (
            crate::hash::hash_bytes(b"compiler"),
            crate::hash::hash_bytes(b"rlib"),
        );
        let deadline = Duration::from_secs(2);
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        std::thread::scope(|scope| {
            let cache = &cache;
            let leader = scope.spawn(move || {
                cached_probe(cache, key, PROBE_WAIT, || {
                    started_tx.send(()).unwrap();
                    release_rx.recv_timeout(deadline).unwrap();
                    Ok(Metadata {
                        stem: "test".into(),
                        hash: 0,
                        triple: "test".into(),
                        dependencies: Vec::new(),
                    })
                })
            });
            started_rx.recv_timeout(deadline).unwrap();
            let duplicate = || Err("duplicate probe");
            let while_busy = cached_probe(cache, key, Duration::ZERO, duplicate);
            release_tx.send(()).unwrap();
            let (original, _) = leader.join().unwrap().unwrap();
            assert!(matches!(
                while_busy,
                Err("timed out waiting for Rust library metadata inspection")
            ));
            let (reused, _) = cached_probe(cache, key, Duration::ZERO, duplicate).unwrap();
            assert!(Arc::ptr_eq(&original, &reused));
        });
    }

    #[test]
    fn sharded_parsed_cache_retains_1000_entries_concurrently_without_eviction_or_timeout() {
        let compiler_hash = crate::hash::hash_bytes(b"5025-sharded-compiler");
        let keys: Vec<(ContentHash, ContentHash)> = (0..1000u32)
            .map(|idx| {
                (
                    compiler_hash,
                    crate::hash::hash_bytes(format!("5025-rlib-{idx}").as_bytes()),
                )
            })
            .collect();

        // Populate 1,000 distinct library metadata keys across the 64 shards.
        let originals: Vec<Arc<Metadata>> = keys
            .iter()
            .enumerate()
            .map(|(idx, &key)| {
                let (meta, _) = cached_probe(parsed_cache_shard(&key), key, PROBE_WAIT, || {
                    Ok(Metadata {
                        stem: format!("crate_{idx}"),
                        hash: idx as u128,
                        triple: "x86_64-unknown-linux-gnu".into(),
                        dependencies: Vec::new(),
                    })
                })
                .expect("populate sharded parsed cache");
                meta
            })
            .collect();

        // Re-read all 1,000 entries concurrently across 8 threads with a failing probe:
        // every single lookup must hit in memory with zero evictions and zero timeouts.
        std::thread::scope(|scope| {
            for _ in 0..8 {
                let keys = &keys;
                let originals = &originals;
                scope.spawn(move || {
                    for (&key, expected) in keys.iter().zip(originals.iter()) {
                        let (hit, recheck) =
                            cached_probe(parsed_cache_shard(&key), key, PROBE_WAIT, || {
                                Err("unexpected eviction or cache miss")
                            })
                            .expect("warm sharded lookup must hit without timeout");
                        assert!(!recheck, "warm hit must not re-probe");
                        assert!(Arc::ptr_eq(&hit, expected));
                    }
                });
            }
        });
    }
}
