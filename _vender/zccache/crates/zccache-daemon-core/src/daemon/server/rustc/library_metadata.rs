//! Bounded, cached inspection of rustc's own metadata; never changes compile argv.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::io::{Read, Seek, SeekFrom};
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
type HeaderCache = HashMap<ContentHash, (EmbeddedHeaderParse, u64)>;
type CompilerVersionCache = HashMap<ContentHash, String>;
static PARSED: OnceLock<Box<[State<ParsedCache>]>> = OnceLock::new();
static DIRECTORIES: OnceLock<State<DirectoryCache>> = OnceLock::new();
static REGULAR_ARCHIVES: OnceLock<Box<[State<RegularArchiveCache>]>> = OnceLock::new();
static METADATA_HEADERS: OnceLock<Box<[State<HeaderCache>]>> = OnceLock::new();
static COMPILER_VERSIONS: OnceLock<State<CompilerVersionCache>> = OnceLock::new();
static ACCESS_TICK: AtomicU64 = AtomicU64::new(1);

fn next_tick() -> u64 {
    ACCESS_TICK.fetch_add(1, Ordering::Relaxed)
}

fn shard_index<K: Hash>(key: &K) -> usize {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    key.hash(&mut hasher);
    (hasher.finish() as usize) % NUM_SHARDS
}

/// Record the first line of `<compiler> -vV` (e.g.
/// `rustc 1.102.0-nightly (8eb778d04 2026-11-12)`) against its identity hash so
/// metadata inspection can reject version-mismatched artifacts before spawning
/// `-Zls=root` (soldr#4969).
pub(in crate::daemon::server) fn record_compiler_version(
    compiler_hash: ContentHash,
    version_line: &str,
) {
    let cache = COMPILER_VERSIONS.get_or_init(|| State::new(HashMap::new()));
    let _ = cache.try_with_blocking_for(STATE_WAIT, |cache| {
        if cache.len() >= 64 && !cache.contains_key(&compiler_hash) {
            if let Some(old) = cache.keys().next().copied() {
                cache.remove(&old);
            }
        }
        cache.insert(compiler_hash, version_line.to_owned());
    });
}

fn recorded_compiler_version(compiler_hash: ContentHash) -> Option<String> {
    let cache = COMPILER_VERSIONS.get()?;
    cache
        .try_with_blocking_for(STATE_WAIT, |cache| cache.get(&compiler_hash).cloned())
        .ok()
        .flatten()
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

fn metadata_header_shard(digest: &ContentHash) -> &'static State<HeaderCache> {
    let shards = METADATA_HEADERS.get_or_init(|| {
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
        tracing::debug!(
            event = "rustc_library_metadata_probe_failed",
            compiler = %compiler.display(),
            exit_code = output.exit.raw_code(),
            stderr = %String::from_utf8_lossy(&output.stderr).trim(),
            "rustc library metadata probe exited unsuccessfully; failing closed"
        );
        return Err("rustc library inspection exited unsuccessfully");
    }
    String::from_utf8(output.stdout).map_err(|_| "non-UTF8 rustc library inspection")
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct EmbeddedMetadataHeader {
    rustc_version: String,
    crate_hash: Option<u128>,
    is_stub: bool,
}

const METADATA_HEADER_PREFIX_BYTES: usize = 512;
const AR_MAGIC: &[u8; 8] = b"!<arch>\n";
const ELF_MAGIC: &[u8; 4] = b"\x7fELF";
const RUST_META_MAGIC: &[u8; 4] = b"rust";
const MAX_AR_MEMBERS_SCANNED: usize = 4096;
const MAX_ELF_SECTIONS: usize = 4096;
const MAX_ELF_SHSTRTAB_BYTES: usize = 1_048_576;
const MAX_NON_ELF_RMETA_SCAN_BYTES: usize = 8192;

fn read_prefix_at(file: &mut std::fs::File, offset: u64, max_len: usize) -> Option<Vec<u8>> {
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut buf = vec![0u8; max_len];
    let mut read_total = 0usize;
    while read_total < max_len {
        match file.read(&mut buf[read_total..]) {
            Ok(0) => break,
            Ok(n) => read_total += n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
    buf.truncate(read_total);
    Some(buf)
}

/// Read the first `METADATA_HEADER_PREFIX_BYTES` of the `.rustc` section from
/// an ELF64 little-endian object or shared library located at
/// `[base_offset..base_offset + region_len]`.
fn read_elf64_rustc_section_prefix(
    file: &mut std::fs::File,
    base_offset: u64,
    region_len: u64,
) -> Option<Vec<u8>> {
    let ehdr = read_prefix_at(file, base_offset, 64)?;
    if ehdr.len() < 64 || &ehdr[0..4] != ELF_MAGIC || ehdr[4] != 2 || ehdr[5] != 1 {
        return None;
    }
    let e_shoff = u64::from_le_bytes(ehdr[40..48].try_into().ok()?);
    let e_shentsize = u64::from(u16::from_le_bytes(ehdr[58..60].try_into().ok()?));
    let e_shnum = usize::from(u16::from_le_bytes(ehdr[60..62].try_into().ok()?));
    let e_shstrndx = usize::from(u16::from_le_bytes(ehdr[62..64].try_into().ok()?));
    if e_shoff == 0
        || e_shentsize < 64
        || e_shnum == 0
        || e_shnum > MAX_ELF_SECTIONS
        || e_shstrndx >= e_shnum
    {
        return None;
    }
    let sh_table_size = e_shentsize.checked_mul(e_shnum as u64)?;
    if e_shoff.checked_add(sh_table_size)? > region_len {
        return None;
    }
    let sh_table_len = usize::try_from(sh_table_size).ok()?;
    let sh_table = read_prefix_at(file, base_offset.checked_add(e_shoff)?, sh_table_len)?;
    if sh_table.len() < sh_table_len {
        return None;
    }
    let shentsize = usize::try_from(e_shentsize).ok()?;
    let strtab_hdr_start = e_shstrndx.checked_mul(shentsize)?;
    let strtab_hdr = sh_table.get(strtab_hdr_start..strtab_hdr_start.checked_add(64)?)?;
    let strtab_off = u64::from_le_bytes(strtab_hdr[24..32].try_into().ok()?);
    let strtab_size = u64::from_le_bytes(strtab_hdr[32..40].try_into().ok()?);
    if strtab_size == 0
        || strtab_size > MAX_ELF_SHSTRTAB_BYTES as u64
        || strtab_off.checked_add(strtab_size)? > region_len
    {
        return None;
    }
    let strtab_len = usize::try_from(strtab_size).ok()?;
    let strtab = read_prefix_at(file, base_offset.checked_add(strtab_off)?, strtab_len)?;
    if strtab.len() < strtab_len {
        return None;
    }
    for idx in 0..e_shnum {
        let start = idx.checked_mul(shentsize)?;
        let sh = sh_table.get(start..start.checked_add(64)?)?;
        let name_off = usize::try_from(u32::from_le_bytes(sh[0..4].try_into().ok()?)).ok()?;
        let name_tail = strtab.get(name_off..)?;
        if name_tail.starts_with(b".rustc\0") || name_tail.starts_with(b".rmeta\0") {
            let sec_off = u64::from_le_bytes(sh[24..32].try_into().ok()?);
            let sec_size = u64::from_le_bytes(sh[32..40].try_into().ok()?);
            if sec_size == 0 || sec_off.checked_add(sec_size)? > region_len {
                return None;
            }
            let want = usize::try_from(sec_size.min(METADATA_HEADER_PREFIX_BYTES as u64)).ok()?;
            return read_prefix_at(file, base_offset.checked_add(sec_off)?, want);
        }
    }
    None
}

/// Extract the leading bytes of the embedded rustc metadata blob inside an
/// `.rmeta`, `.rlib`, or ELF64 `.so` artifact. Returns `None` when the file is
/// not a recognized rustc metadata container (e.g. synthetic test fixtures).
fn extract_metadata_prefix(path: &Path) -> Option<Vec<u8>> {
    let mut file = std::fs::File::open(path).ok()?;
    let file_len = file.metadata().ok()?.len();
    let head = read_prefix_at(&mut file, 0, METADATA_HEADER_PREFIX_BYTES)?;
    if head.starts_with(RUST_META_MAGIC) {
        return Some(head);
    }
    if head.starts_with(ELF_MAGIC) {
        return read_elf64_rustc_section_prefix(&mut file, 0, file_len);
    }
    if head.starts_with(AR_MAGIC) {
        let mut pos = AR_MAGIC.len() as u64;
        for _ in 0..MAX_AR_MEMBERS_SCANNED {
            if pos.checked_add(60)? > file_len {
                break;
            }
            let hdr = read_prefix_at(&mut file, pos, 60)?;
            if hdr.len() < 60 || &hdr[58..60] != b"\x60\n" {
                break;
            }
            let size = std::str::from_utf8(&hdr[48..58])
                .ok()?
                .trim()
                .parse::<u64>()
                .ok()?;
            let raw_name = std::str::from_utf8(&hdr[0..16]).ok()?.trim_end();
            let member_start = pos.checked_add(60)?;
            let member_end = member_start.checked_add(size)?;
            if member_end > file_len {
                break;
            }
            let (name, data_start, data_len) =
                if let Some(ext_len_str) = raw_name.strip_prefix("#1/") {
                    let ext_len = ext_len_str.trim().parse::<u64>().ok()?;
                    if ext_len > size || ext_len > 256 {
                        return None;
                    }
                    let name_bytes =
                        read_prefix_at(&mut file, member_start, usize::try_from(ext_len).ok()?)?;
                    let name = std::str::from_utf8(&name_bytes)
                        .ok()?
                        .trim_end_matches('\0')
                        .to_owned();
                    (name, member_start.checked_add(ext_len)?, size - ext_len)
                } else {
                    (
                        raw_name.trim_end_matches('/').to_owned(),
                        member_start,
                        size,
                    )
                };
            if name == "lib.rmeta" {
                let want =
                    usize::try_from(data_len.min(METADATA_HEADER_PREFIX_BYTES as u64)).ok()?;
                let member_head = read_prefix_at(&mut file, data_start, want)?;
                if member_head.starts_with(RUST_META_MAGIC) {
                    return Some(member_head);
                }
                if member_head.starts_with(ELF_MAGIC) {
                    return read_elf64_rustc_section_prefix(&mut file, data_start, data_len);
                }
                let scan_len =
                    usize::try_from(data_len.min(MAX_NON_ELF_RMETA_SCAN_BYTES as u64)).ok()?;
                let scan = read_prefix_at(&mut file, data_start, scan_len)?;
                // `A4-10`: scan past accidental symbol/string collisions on
                // `b"rust\x00\x00\x00"` in Mach-O / COFF objects by picking the
                // first candidate offset that parses as a valid or unknown-version
                // rustc metadata header.
                let mut fallback_unknown: Option<Vec<u8>> = None;
                let mut offset = 0usize;
                while offset + 7 <= scan.len() {
                    let Some(rel) = scan[offset..]
                        .windows(7)
                        .position(|window| window == b"rust\x00\x00\x00")
                    else {
                        break;
                    };
                    let magic_pos = offset + rel;
                    let candidate = &scan[magic_pos..];
                    match parse_embedded_metadata_header(candidate) {
                        EmbeddedHeaderParse::Valid(_) => return Some(candidate.to_vec()),
                        EmbeddedHeaderParse::UnknownVersion(_) => {
                            if fallback_unknown.is_none() {
                                fallback_unknown = Some(candidate.to_vec());
                            }
                        }
                        EmbeddedHeaderParse::Malformed => {}
                    }
                    offset = magic_pos + 1;
                }
                return fallback_unknown;
            }
            pos = if member_end % 2 == 1 {
                member_end.checked_add(1)?
            } else {
                member_end
            };
        }
    }
    None
}

/// Strong-typed classification of a rustc embedded metadata header (`A4-10`).
///
/// Exhaustive handling ensures `UnknownVersion` (e.g. rustc metadata v13+)
/// falls back cleanly to `-Zls=root` instead of breaking 100% of paired builds,
/// while `Malformed` always fails closed.
#[derive(Clone, Debug, PartialEq, Eq)]
enum EmbeddedHeaderParse {
    Valid(EmbeddedMetadataHeader),
    UnknownVersion(u32),
    Malformed,
}

/// Parse the leading bytes of a rustc metadata blob (format versions 10..=12).
/// Unknown future format versions return `UnknownVersion(v)` so callers fall
/// through to `-Zls=root` instead of falsely rejecting newer compilers.
fn parse_embedded_metadata_header(raw: &[u8]) -> EmbeddedHeaderParse {
    if raw.len() < 24 || &raw[0..4] != RUST_META_MAGIC {
        return EmbeddedHeaderParse::Malformed;
    }
    // Shared libraries (`.so`/`.dylib`/`.dll`) wrap the metadata in a 16-byte
    // outer header (`"rust" + be32(version) + le64(payload_len)`) followed by
    // the inner metadata header with the same magic and version.
    let buf = if raw.len() >= 40 && &raw[16..20] == RUST_META_MAGIC && raw[20..24] == raw[4..8] {
        &raw[16..]
    } else {
        raw
    };
    let Ok(ver_bytes) = buf[4..8].try_into() else {
        return EmbeddedHeaderParse::Malformed;
    };
    let version = u32::from_be_bytes(ver_bytes);
    match version {
        // rustc 1.95..1.99:
        // [0..4]   "rust"
        // [4..8]   be32(10)
        // [8..16]  le64(header_pos)
        // [16]     len(rustc_version) (< 128)
        // [17..]   rustc_version bytes
        // Stub metadata (sysroot `.rlib`/`.so`, `-Z embed-metadata=no`) places
        // `CrateHeader` immediately after `rustc_version` + 1 tag byte with no
        // encoded `CrateRoot`.
        10 => {
            let Ok(hpos_bytes) = buf[8..16].try_into() else {
                return EmbeddedHeaderParse::Malformed;
            };
            let header_pos = u64::from_le_bytes(hpos_bytes);
            let Some(&slen_byte) = buf.get(16) else {
                return EmbeddedHeaderParse::Malformed;
            };
            let slen = usize::from(slen_byte);
            if slen == 0 || slen >= 128 {
                return EmbeddedHeaderParse::Malformed;
            }
            let Some(rver) = buf
                .get(17..17 + slen)
                .and_then(|s| std::str::from_utf8(s).ok())
            else {
                return EmbeddedHeaderParse::Malformed;
            };
            if !rver.starts_with("rustc ") {
                return EmbeddedHeaderParse::Malformed;
            }
            let is_stub = header_pos <= (18 + slen) as u64;
            EmbeddedHeaderParse::Valid(EmbeddedMetadataHeader {
                rustc_version: rver.to_owned(),
                crate_hash: None,
                is_stub,
            })
        }
        // rustc 1.100+ / nightly-2026-11-13 (versions 11 and 12):
        // [0..4]   "rust"
        // [4..8]   be32(version)
        // [8..16]  le64(header_pos)
        // [16..24] le64(root_pos)  -- 0 for stub metadata without CrateRoot
        // [24..40] 16-byte crate hash (little-endian u128 matching -Zls=root hash)
        // [40]     len(rustc_version) (< 128)
        // [41..]   rustc_version bytes
        11 | 12 => {
            if buf.len() < 42 {
                return EmbeddedHeaderParse::Malformed;
            }
            let (Ok(hpos_b), Ok(rpos_b), Ok(chash_b)) = (
                buf[8..16].try_into(),
                buf[16..24].try_into(),
                buf[24..40].try_into(),
            ) else {
                return EmbeddedHeaderParse::Malformed;
            };
            let header_pos = u64::from_le_bytes(hpos_b);
            let root_pos = u64::from_le_bytes(rpos_b);
            let crate_hash = u128::from_le_bytes(chash_b);
            let Some(&slen_byte) = buf.get(40) else {
                return EmbeddedHeaderParse::Malformed;
            };
            let slen = usize::from(slen_byte);
            if slen == 0 || slen >= 128 {
                return EmbeddedHeaderParse::Malformed;
            }
            let Some(rver) = buf
                .get(41..41 + slen)
                .and_then(|s| std::str::from_utf8(s).ok())
            else {
                return EmbeddedHeaderParse::Malformed;
            };
            if !rver.starts_with("rustc ") {
                return EmbeddedHeaderParse::Malformed;
            }
            let is_stub = header_pos > 0 && root_pos == 0;
            EmbeddedHeaderParse::Valid(EmbeddedMetadataHeader {
                rustc_version: rver.to_owned(),
                crate_hash: Some(crate_hash),
                is_stub,
            })
        }
        v if v >= 13 && v <= 255 => EmbeddedHeaderParse::UnknownVersion(v),
        _ => EmbeddedHeaderParse::Malformed,
    }
}

fn validate_embedded_metadata_header(
    snapshot: &Path,
    compiler: &Path,
    library: &Path,
    compiler_hash: ContentHash,
) -> Result<(), &'static str> {
    let Some(raw) = extract_metadata_prefix(snapshot) else {
        return Ok(());
    };
    let EmbeddedHeaderParse::Valid(header) = parse_embedded_metadata_header(&raw) else {
        return Ok(());
    };
    if header.is_stub {
        tracing::debug!(
            event = "rustc_library_metadata_stub_skipped",
            compiler = %compiler.display(),
            library = %library.display(),
            artifact_rustc_version = %header.rustc_version,
            "skipping -Zls=root on stub rustc metadata without CrateRoot"
        );
        return Err("rustc library contains stub metadata without CrateRoot");
    }
    if let Some(expected_version) = recorded_compiler_version(compiler_hash) {
        if header.rustc_version != expected_version {
            tracing::debug!(
                event = "rustc_library_metadata_version_mismatch",
                compiler = %compiler.display(),
                library = %library.display(),
                expected_rustc_version = %expected_version,
                artifact_rustc_version = %header.rustc_version,
                "skipping -Zls=root on rustc metadata produced by a different compiler version"
            );
            return Err("rustc library metadata compiler version mismatch");
        }
    }
    Ok(())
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

fn cached_embedded_metadata_header(
    library: &NormalizedPath,
    digest: ContentHash,
    probe_dir: &Path,
) -> Result<EmbeddedHeaderParse, &'static str> {
    let cache = metadata_header_shard(&digest);
    if let Some(header) = cache
        .try_with_blocking_for(STATE_WAIT, |cache| {
            let (header, last_used) = cache.get_mut(&digest)?;
            *last_used = next_tick();
            Some(header.clone())
        })
        .map_err(|_| CACHE_TIMEOUT)?
    {
        return Ok(header);
    }
    let (_snapshot_dir, snapshot) = snapshot(library, digest, probe_dir)?;
    let header = extract_metadata_prefix(snapshot.as_path())
        .map_or(EmbeddedHeaderParse::Malformed, |raw| {
            parse_embedded_metadata_header(&raw)
        });
    cache
        .try_with_blocking_for(STATE_WAIT, |cache| {
            if !cache.contains_key(&digest) && cache.len() >= MAX_ENTRIES_PER_SHARD {
                if let Some(old) = cache
                    .iter()
                    .min_by_key(|(_, (_, tick))| *tick)
                    .map(|(key, _)| *key)
                {
                    cache.remove(&old);
                }
            }
            cache.insert(digest, (header.clone(), next_tick()));
        })
        .map_err(|_| CACHE_TIMEOUT)?;
    Ok(header)
}

/// Whether `library` has a valid embedded metadata header that is a stub
/// (`-Z embed-metadata=no`, no `CrateRoot`), used by `library_inputs` to probe
/// an on-disk sibling `.rmeta` when Cargo passed an unpaired stub `.rlib` (`A4-10`).
pub(super) fn is_stub_rlib(
    library: &NormalizedPath,
    files: &MetadataCache,
    probe_dir: &Path,
) -> bool {
    let Ok(digest) = files.lookup_normalized(library) else {
        return false;
    };
    matches!(
        cached_embedded_metadata_header(library, digest, probe_dir),
        Ok(EmbeddedHeaderParse::Valid(header)) if header.is_stub
    )
}

/// Lightweight soundness check for a root `--extern` `.rlib` paired with its
/// sibling `.rmeta` (soldr#5763 T2-1 / BS-08 / `A4-10`).
///
/// Validates that the `.rlib` is a regular archive, parses its embedded
/// metadata header (without spawning `-Zls=root`, which panics on
/// `-Z embed-metadata=no` stub `.rlib`s), and verifies `rustc_version` and
/// `crate_hash` against the paired `.rmeta` and probing compiler.
///
/// - On `UnknownVersion(v)` (rustc metadata v13+): falls back to `-Zls=root`
///   via [`inspect`] and compares `inspected.hash == paired_metadata.hash` so
///   future rustc metadata bumps never break paired builds.
/// - On v10 non-stub `.rlib`s (where header lacks `crate_hash`): falls back to
///   [`inspect`] and verifies `inspected.hash == paired_metadata.hash`.
/// - On `Malformed` or hash/version mismatch: fails closed.
pub(super) fn verify_paired_rlib(
    compiler: &NormalizedPath,
    compiler_hash: ContentHash,
    rlib: &NormalizedPath,
    paired_rmeta: &NormalizedPath,
    paired_metadata: &Metadata,
    files: &MetadataCache,
    probe: ProbeContext<'_>,
) -> Result<(), &'static str> {
    let rlib_digest = files
        .lookup_normalized(rlib)
        .map_err(|_| "unreadable Rust library")?;
    regular_archive(rlib, rlib_digest, probe.probe_dir)?;
    let rlib_header = match cached_embedded_metadata_header(rlib, rlib_digest, probe.probe_dir)? {
        EmbeddedHeaderParse::Valid(header) => header,
        EmbeddedHeaderParse::UnknownVersion(version) => {
            tracing::debug!(
                event = "rustc_paired_rlib_unknown_version_fallback",
                compiler = %compiler.display(),
                rlib = %rlib.display(),
                metadata_version = version,
                "paired rlib uses newer metadata version; falling back to -Zls=root"
            );
            let inspected = inspect(compiler, compiler_hash, rlib, files, probe)?;
            if inspected.hash != paired_metadata.hash {
                return Err("paired rlib metadata crate hash mismatch");
            }
            return Ok(());
        }
        EmbeddedHeaderParse::Malformed => {
            tracing::debug!(
                event = "rustc_paired_rlib_header_invalid",
                compiler = %compiler.display(),
                rlib = %rlib.display(),
                "paired rlib lacks a valid embedded metadata header; failing closed"
            );
            return Err("paired rlib has invalid or missing embedded metadata header");
        }
    };
    if let Some(expected_version) = recorded_compiler_version(compiler_hash) {
        if rlib_header.rustc_version != expected_version {
            return Err("rustc library metadata compiler version mismatch");
        }
    }
    match rlib_header.crate_hash {
        Some(rlib_crate_hash) => {
            if rlib_crate_hash != paired_metadata.hash {
                tracing::debug!(
                    event = "rustc_paired_rlib_hash_mismatch",
                    compiler = %compiler.display(),
                    rlib = %rlib.display(),
                    paired_rmeta = %paired_rmeta.display(),
                    "paired rlib crate hash does not match paired rmeta; failing closed"
                );
                return Err("paired rlib metadata crate hash mismatch");
            }
        }
        None if !rlib_header.is_stub => {
            // v10 full rlib: header omits crate_hash, so verify via cached `-Zls=root`.
            let inspected = inspect(compiler, compiler_hash, rlib, files, probe)?;
            if inspected.hash != paired_metadata.hash {
                return Err("paired rlib metadata crate hash mismatch");
            }
        }
        None => {}
    }
    if let Ok(rmeta_digest) = files.lookup_normalized(paired_rmeta) {
        if let EmbeddedHeaderParse::Valid(rmeta_header) =
            cached_embedded_metadata_header(paired_rmeta, rmeta_digest, probe.probe_dir)?
        {
            if rlib_header.rustc_version != rmeta_header.rustc_version {
                return Err("paired rlib metadata compiler version mismatch");
            }
            if let (Some(rlib_hash), Some(rmeta_hash)) =
                (rlib_header.crate_hash, rmeta_header.crate_hash)
            {
                if rlib_hash != rmeta_hash {
                    return Err("paired rlib metadata crate hash mismatch");
                }
            }
        }
    }
    Ok(())
}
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
            validate_embedded_metadata_header(
                snapshot.as_path(),
                compiler.as_path(),
                library.as_path(),
                compiler_hash,
            )?;
            let probe_cwd = if super::super::compiler_spawn::probe_needs_checkout_cwd(
                compiler.as_path(),
                ctx.env,
            ) {
                ctx.effective_cwd()
            } else {
                _snapshot_dir.path()
            };
            let spec = super::super::compiler_spawn::rustc_library_metadata_probe_spawn(
                compiler.as_path(),
                &snapshot,
                probe_cwd,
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
    let probe_cwd =
        if super::super::compiler_spawn::probe_needs_checkout_cwd(compiler.as_path(), ctx.env) {
            ctx.effective_cwd()
        } else {
            ctx.probe_dir
        };
    let spec = super::super::compiler_spawn::rustc_target_library_probe_spawn(
        compiler.as_path(),
        triple,
        probe_cwd,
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

    /// `A4-10`: `parse_embedded_metadata_header` must distinguish future rustc
    /// metadata versions (`>= 13` -> `UnknownVersion`) from genuinely corrupt
    /// payloads (`Malformed`), so `verify_paired_rlib` falls back to `-Zls=root`
    /// on future compilers instead of breaking 100% of paired builds.
    #[test]
    fn parse_embedded_metadata_header_classifies_v13_unknown_version_vs_malformed() {
        let mut v13 = Vec::new();
        v13.extend_from_slice(RUST_META_MAGIC);
        v13.extend_from_slice(&13u32.to_be_bytes());
        v13.extend_from_slice(&[0u8; 40]);
        assert_eq!(
            parse_embedded_metadata_header(&v13),
            EmbeddedHeaderParse::UnknownVersion(13)
        );

        assert_eq!(
            parse_embedded_metadata_header(b"not-rust-magic-at-all-000000000000"),
            EmbeddedHeaderParse::Malformed
        );
        assert_eq!(
            parse_embedded_metadata_header(b"rust\x00\x00\x00\x0cshort"),
            EmbeddedHeaderParse::Malformed
        );
    }

    /// `A4-10`: on non-ELF targets (Mach-O/COFF), `extract_metadata_prefix` must
    /// scan past an accidental earlier `b"rust\x00\x00\x00"` symbol/string byte
    /// collision to find the real embedded metadata header.
    #[test]
    fn extract_metadata_prefix_skips_false_magic_collision_in_non_elf_rmeta() {
        let temp = tempfile::tempdir().unwrap();
        let rlib = temp.path().join("libcollision.rlib");

        // Construct a synthetic non-ELF `lib.rmeta` member where an accidental
        // `b"rust\x00\x00\x00\x00..."` precedes a real v12 embedded metadata header.
        let mut rmeta_member = Vec::new();
        rmeta_member.extend_from_slice(&[0xcf, 0xfa, 0xed, 0xfe]); // Mach-O 64 magic
        rmeta_member.extend_from_slice(b"symbol_prefix_rust\x00\x00\x00\x00junk_bytes");
        // Real v12 metadata header follows:
        let ver_str = b"rustc 1.102.0-nightly (test)";
        rmeta_member.extend_from_slice(RUST_META_MAGIC);
        rmeta_member.extend_from_slice(&12u32.to_be_bytes());
        rmeta_member.extend_from_slice(&100u64.to_le_bytes()); // header_pos
        rmeta_member.extend_from_slice(&200u64.to_le_bytes()); // root_pos != 0
        rmeta_member
            .extend_from_slice(&0x1122_3344_5566_7788_99aa_bbcc_ddee_ff00u128.to_le_bytes());
        rmeta_member.push(ver_str.len() as u8);
        rmeta_member.extend_from_slice(ver_str);
        rmeta_member.extend_from_slice(&[0u8; 32]);

        // Wrap `lib.rmeta` in a valid `!<arch>\n` ar archive.
        let mut ar = Vec::new();
        ar.extend_from_slice(b"!<arch>\n");
        let header = format!(
            "{:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\n",
            "lib.rmeta/",
            0,
            0,
            0,
            "100644",
            rmeta_member.len()
        );
        assert_eq!(header.len(), 60);
        ar.extend_from_slice(header.as_bytes());
        ar.extend_from_slice(&rmeta_member);
        if rmeta_member.len() % 2 == 1 {
            ar.push(b'\n');
        }
        std::fs::write(&rlib, &ar).unwrap();

        let extracted = extract_metadata_prefix(&rlib)
            .expect("must skip false magic collision and extract real v12 header");
        match parse_embedded_metadata_header(&extracted) {
            EmbeddedHeaderParse::Valid(header) => {
                assert_eq!(header.rustc_version, "rustc 1.102.0-nightly (test)");
                assert_eq!(
                    header.crate_hash,
                    Some(0x1122_3344_5566_7788_99aa_bbcc_ddee_ff00u128)
                );
                assert!(!header.is_stub);
            }
            other => panic!("expected Valid v12 header after skipping collision, got {other:?}"),
        }
    }
}
