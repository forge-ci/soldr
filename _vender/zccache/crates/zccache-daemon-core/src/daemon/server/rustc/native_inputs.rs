//! Resolve bundled archives into the existing extern content-verification path (#1945).

use super::*;
use crate::depgraph::{ExternCrate, RustcParsedArgs, NATIVE_INPUT_PREFIX};

#[cfg(test)]
#[path = "native_inputs_tests.rs"]
mod tests;

/// Keep search-path kinds: dependency/crate/framework directories cannot
/// resolve a native archive. Preserve the parser's kind and search order while
/// deduplicating repeated `-L native=` entries (soldr#5763 T2-7).
fn native_search_dirs(parsed: &RustcParsedArgs) -> Vec<NormalizedPath> {
    let mut seen = std::collections::HashSet::new();
    parsed
        .search_paths
        .iter()
        .filter(|path| path.kind == "native" || path.kind == "all")
        .filter(|path| seen.insert(&path.path))
        .map(|path| path.path.clone())
        .collect()
}

fn archive_name(spec: &str) -> Result<Option<(&str, bool)>, &'static str> {
    let Some((kind, name)) = spec.split_once('=') else {
        return Ok(Some((spec, false)));
    };
    let (kind, modifiers) = kind.split_once(':').unwrap_or((kind, ""));
    match kind {
        "dylib" | "framework" => return Ok(None),
        "static" => {}
        _ => return Err("unsupported native library kind"),
    }
    if !modifiers.is_empty()
        && modifiers.split(',').any(|m| {
            !matches!(
                m,
                "+bundle" | "-bundle" | "+whole-archive" | "-whole-archive"
            )
        })
    {
        return Err("unsupported native library modifier");
    }
    Ok(Some((name, true)))
}

/// Whether two coexisting archive spellings (`{name}.lib` and `lib{name}.a`)
/// refer to the same file or byte-identical content (soldr#5763 T2-5).
fn same_archive_bytes(left: &NormalizedPath, right: &NormalizedPath) -> Result<bool, &'static str> {
    if let (Ok(left_meta), Ok(right_meta)) = (
        crate::fscache::MetadataCache::stat_file(left.as_path()),
        crate::fscache::MetadataCache::stat_file(right.as_path()),
    ) {
        if left_meta.identity.file_id != 0
            && left_meta.identity.change_ns != 0
            && left_meta.same_stamp(&right_meta)
        {
            return Ok(true);
        }
        if left_meta.size != right_meta.size {
            return Ok(false);
        }
    }
    let left_hash =
        crate::hash::hash_file(left.as_path()).map_err(|_| "unreadable native archive")?;
    let right_hash =
        crate::hash::hash_file(right.as_path()).map_err(|_| "unreadable native archive")?;
    Ok(left_hash == right_hash)
}

fn resolve_archive(
    name: &str,
    static_only: bool,
    dirs: &[NormalizedPath],
    cwd: &Path,
    msvc: bool,
) -> Result<NormalizedPath, &'static str> {
    if name.is_empty() || name.contains(['/', '\\', ':']) {
        return Err("unsupported native archive name");
    }
    // Reuse the link resolver's ordered directory walk and exact-file mode.
    // On MSVC rustc also accepts name.lib. Allow hardlinked or byte-identical
    // `{name}.lib` + `lib{name}.a` pairs (cc-rs cross-compiles), keeping
    // `{name}.lib`, while refusing genuinely distinct bytes.
    let names = if msvc {
        vec![format!(":{name}.lib"), format!(":lib{name}.a")]
    } else {
        vec![format!(":lib{name}.a")]
    };
    for dir in dirs {
        let search = std::slice::from_ref(dir);
        let shared = if static_only {
            None
        } else {
            [format!(":lib{name}.so"), format!(":lib{name}.dylib")]
                .iter()
                .find_map(|n| resolve_link_library(n, search, cwd))
        };
        let mut found: Option<NormalizedPath> = None;
        for candidate in &names {
            if let Some(path) = resolve_link_library(candidate, search, cwd) {
                if let Some(existing) = &found {
                    if !same_archive_bytes(existing, &path)? {
                        return Err("ambiguous native archive spelling");
                    }
                } else {
                    found = Some(path);
                }
            }
        }
        match (found, shared) {
            (Some(_), Some(_)) => return Err("ambiguous default native library kind"),
            // A plain `-l ssl` beside only `libssl.so` is a dynamic link:
            // key the shared library's bytes (soldr#4333, openssl-sys).
            (None, Some(path)) => {
                if looks_like_linker_script(path.as_path())? {
                    return Err("native input format has unmodeled indirect inputs");
                }
                return Ok(path);
            }
            (Some(path), None) => return Ok(path),
            (None, None) => {}
        }
    }
    Err("native archive not resolved in explicit native search paths")
}

/// Unlike output discovery, archive selection cannot overapproximate a
/// Windows host as MSVC: Windows-GNU may select a different file. Without
/// an explicit target, accept only an archive both ABI models agree on.
fn resolve_target_archive(
    name: &str,
    static_only: bool,
    dirs: &[NormalizedPath],
    cwd: &Path,
    target: Option<&str>,
    host_windows: bool,
) -> Result<NormalizedPath, &'static str> {
    if target.is_some_and(|target| target.ends_with(".json")) {
        return Err("custom target archive naming is not modeled");
    }
    let msvc = target.map_or(host_windows, |target| target.ends_with("-msvc"));
    let path = resolve_archive(name, static_only, dirs, cwd, msvc)?;
    if target.is_none()
        && host_windows
        && resolve_archive(name, static_only, dirs, cwd, false)? != path
    {
        return Err("host native archive ABI is ambiguous");
    }
    Ok(path)
}

fn is_metadata_only(parsed: &RustcParsedArgs) -> bool {
    parsed.emit_types.iter().any(|kind| kind == "metadata")
        && parsed
            .emit_types
            .iter()
            .all(|kind| matches!(kind.as_str(), "metadata" | "dep-info"))
}

fn is_non_linking_library_crate(parsed: &RustcParsedArgs) -> bool {
    !parsed.crate_types.is_empty()
        && parsed
            .crate_types
            .iter()
            .all(|crate_type| matches!(crate_type.as_str(), "lib" | "rlib"))
        && !parsed.unknown_flags.iter().any(|flag| flag == "--test")
}

/// Synthetic extern names are internal key material, never compiler argv.
/// Reusing externs covers fast hits, request hits, depgraph hits and stores.
fn inputs(
    parsed: &RustcParsedArgs,
    _raw: &[String],
    cwd: &Path,
) -> Result<Vec<ExternCrate>, &'static str> {
    // Metadata-only compiles (`cargo check` / `clippy` / `dylint`) never open
    // native archives or invoke the linker; `-l` names are already hashed via
    // `parsed.unknown_flags` (soldr#5763 T2-4 / BS-06).
    if is_metadata_only(parsed) {
        return Ok(Vec::new());
    }
    let libraries: Vec<_> = parsed
        .unknown_flags
        .iter()
        .filter_map(|flag| flag.strip_prefix("-l "))
        .collect();
    let dirs = native_search_dirs(parsed);
    if !dirs.is_empty()
        && parsed
            .target
            .as_deref()
            .is_some_and(|target| target.ends_with(".json"))
    {
        return Err("custom target archive naming is not modeled");
    }
    const UNRESOLVED_ARCHIVE: &str = "native archive not resolved in explicit native search paths";
    let non_linking_lib = is_non_linking_library_crate(parsed);
    let mut inputs = Vec::new();
    for (index, spec) in libraries.into_iter().enumerate() {
        let Some((name, static_only)) = archive_name(spec)? else {
            continue;
        };
        let path = match resolve_target_archive(
            name,
            static_only,
            &dirs,
            cwd,
            parsed.target.as_deref(),
            crate::platform::host::is_windows(),
        ) {
            Ok(path) => path,
            // Bare `-l <name>` defaults to dylib in rustc; when unresolved on
            // a non-linking `lib`/`rlib` crate or with no explicit `-L native=`
            // search dirs (system library like `-l dl`), skip like `-l dylib=`
            // (soldr#5763 T2-6). Explicit `-l static=<name>` still fails closed.
            Err(UNRESOLVED_ARCHIVE) if !static_only && (non_linking_lib || dirs.is_empty()) => {
                continue;
            }
            Err(reason) => return Err(reason),
        };
        inputs.push(ExternCrate {
            name: format!("{NATIVE_INPUT_PREFIX}{index}:{spec}"),
            path,
        });
    }
    add_transitive_archives(&dirs, cwd, &mut inputs)?;
    add_link_arg_files(&parsed.linker_args, cwd, &mut inputs)?;
    Ok(inputs)
}

/// Candidate file operands of one `-C link-arg=` / `-C link-args=` value:
/// bare operands, whitespace-split `link-args`, `-Wl,` comma lists and
/// `--option=path` values. A response file is refused outright because its
/// contents select further inputs.
fn link_arg_operands(flag: &str) -> Result<Vec<&str>, &'static str> {
    let tokens: Vec<&str> = match flag.split_once('=') {
        Some(("link-arg", value)) => vec![value],
        Some(("link-args", value)) => value.split_whitespace().collect(),
        _ => return Ok(Vec::new()),
    };
    let mut operands = Vec::new();
    for token in tokens {
        let pieces: Vec<&str> = match token.strip_prefix("-Wl,") {
            Some(list) => list.split(',').collect(),
            None => vec![token],
        };
        for piece in pieces {
            if piece.starts_with('@') {
                return Err("linker response file has unmodeled indirect inputs");
            }
            match piece.split_once('=') {
                Some((option, value)) if option.starts_with('-') => operands.push(value),
                _ if !piece.starts_with('-') && !piece.is_empty() => operands.push(piece),
                _ => {}
            }
        }
    }
    Ok(operands)
}

/// Validated, key-normalized linker operand (`A4-05`), ensuring Cargo `OUT_DIR`
/// prefixes are stripped before constructing synthetic `link-arg:` extern names.
struct NormalizedLinkerOperand(String);

impl NormalizedLinkerOperand {
    fn from_raw(operand: &str) -> Self {
        let synthetic_flag = format!("link-arg={operand}");
        let normalized =
            crate::depgraph::context::normalize_rustc_linker_codegen_flag(&synthetic_flag, None);
        let value = normalized
            .strip_prefix("link-arg=")
            .unwrap_or(operand)
            .to_owned();
        Self(value)
    }

    fn as_str(&self) -> &str {
        &self.0
    }
}

/// Build scripts hand the linker objects and archives directly with
/// `cargo:rustc-link-arg*=<path>` (#2212). The link-arg string is already
/// key material, but its path is stable across rebuilds, so the bytes it
/// names must be keyed too. Only self-contained objects/archives are
/// modeled; any other existing file (linker script, shared object, ...)
/// refuses caching rather than keying a partial input set.
fn add_link_arg_files(
    linker_args: &[String],
    cwd: &Path,
    inputs: &mut Vec<ExternCrate>,
) -> Result<(), &'static str> {
    for (index, flag) in linker_args.iter().enumerate() {
        for operand in link_arg_operands(flag)? {
            let path = link_path_to_absolute(Path::new(operand), cwd);
            if !path.is_file() {
                continue;
            }
            require_self_contained_native(&path)?;
            let path = NormalizedPath::new(path);
            if inputs.iter().any(|input| input.path == path) {
                continue;
            }
            let normalized = NormalizedLinkerOperand::from_raw(operand);
            inputs.push(ExternCrate {
                name: format!(
                    "{NATIVE_INPUT_PREFIX}link-arg:{index}:{}",
                    normalized.as_str()
                ),
                path,
            });
        }
    }
    Ok(())
}

/// Native names can be arbitrary with source `#[link(..., +verbatim)]`.
/// Only regular ar files contain their own input bytes. Thin archives,
/// linker scripts, shared libraries and unknown formats require more inputs.
pub(super) fn require_regular_archive(path: &Path) -> Result<(), &'static str> {
    use std::io::Read;
    let mut header = [0; 8];
    std::fs::File::open(path)
        .and_then(|mut file| file.read_exact(&mut header))
        .map_err(|_| "unreadable native archive header")?;
    if header != *b"!<arch>\n" {
        return Err("native library format has unmodeled indirect inputs");
    }
    Ok(())
}

// cc-rs leaves relocatable objects alongside its archives. These also own
// their bytes, unlike shared objects or linker scripts with the same suffix.
fn require_self_contained_native(path: &Path) -> Result<(), &'static str> {
    use std::io::Read;
    let mut header = [0; 32];
    let size = std::fs::File::open(path)
        .and_then(|mut file| file.read(&mut header))
        .map_err(|_| "unreadable native input header")?;
    if size >= 8 && header[..8] == *b"!<arch>\n" {
        return Ok(());
    }
    if size >= 20 {
        let elf = header[..4] == *b"\x7fELF"
            && match header[5] {
                1 => u16::from_le_bytes([header[16], header[17]]) == 1,
                2 => u16::from_be_bytes([header[16], header[17]]) == 1,
                _ => false,
            };
        let coff = matches!(
            u16::from_le_bytes([header[0], header[1]]),
            0x14c | 0x8664 | 0xaa64
        ) && header[16..18] == [0, 0];
        let macho = match &header[..4] {
            [0xce, 0xfa, 0xed, 0xfe] | [0xcf, 0xfa, 0xed, 0xfe] => {
                u32::from_le_bytes(header[12..16].try_into().map_err(|_| "native header")?) == 1
            }
            [0xfe, 0xed, 0xfa, 0xce] | [0xfe, 0xed, 0xfa, 0xcf] => {
                u32::from_be_bytes(header[12..16].try_into().map_err(|_| "native header")?) == 1
            }
            _ => false,
        };
        if elf || coff || macho {
            return Ok(());
        }
    }
    Err("native input format has unmodeled indirect inputs")
}

enum LinkSelectable {
    Other,
    Static,
    Shared,
}

const LINKER_SCRIPT_DIRECTIVES: &[&str] = &[
    "INPUT",
    "GROUP",
    "SEARCH_DIR",
    "OUTPUT_FORMAT",
    "EXTERN",
    "SECTIONS",
    "MEMORY",
    "ENTRY",
    "AS_NEEDED",
    "INCLUDE",
];

const NON_LINKABLE_EXTENSIONS: &[&str] = &[
    "rs", "c", "cc", "cpp", "cxx", "h", "hh", "hpp", "hxx", "m", "mm", "d", "dep", "txt", "json",
    "toml", "yaml", "yml", "md", "log", "lock", "stamp", "pc", "cmake", "py", "sh", "o", "obj",
];

/// Source, generated, and metadata files commonly left in `OUT_DIR` alongside
/// native archives (e.g., `bindgen.rs`, `flag_check.c`, depfiles). These are
/// never linker scripts or linkable native binaries.
fn is_known_non_linkable_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            NON_LINKABLE_EXTENSIONS
                .iter()
                .any(|known| ext.eq_ignore_ascii_case(known))
        })
}

fn strip_leading_ws_and_comments(mut text: &str) -> Option<&str> {
    text = text.strip_prefix('\u{feff}').unwrap_or(text);
    loop {
        text = text.trim_start();
        let Some(after_open) = text.strip_prefix("/*") else {
            return Some(text);
        };
        let (_, rest) = after_open.split_once("*/")?;
        text = rest;
    }
}

fn starts_with_linker_directive(text: &str) -> bool {
    let Some(rest) = strip_leading_ws_and_comments(text) else {
        return false;
    };
    LINKER_SCRIPT_DIRECTIVES.iter().any(|directive| {
        rest.strip_prefix(directive).is_some_and(|after| {
            after
                .chars()
                .next()
                .is_none_or(|ch| ch.is_ascii_whitespace() || matches!(ch, '(' | '{'))
        })
    })
}

/// GNU ld accepts a text linker script wherever it accepts a library.
fn looks_like_linker_script(path: &Path) -> Result<bool, &'static str> {
    use std::io::Read;
    let mut head = [0; 4096];
    let size = std::fs::File::open(path)
        .and_then(|mut file| file.read(&mut head))
        .map_err(|_| "unreadable native input header")?;
    let text = String::from_utf8_lossy(&head[..size]);
    Ok(starts_with_linker_directive(&text))
}

/// What a linker `-l name` could pick from a native search directory:
/// `libname.a` / `name.lib` (static) or `libname.so*` / `.dylib` / `.dll`
/// (shared). Bare `.o`/`.obj` files are never selected by `-l` (explicit
/// `-C link-arg=<path>.o` operands are keyed in `add_link_arg_files`;
/// soldr#5763 T2-7).
fn link_selectable_kind(path: &Path) -> LinkSelectable {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return LinkSelectable::Static;
    };
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".lib") || (lower.starts_with("lib") && lower.ends_with(".a")) {
        return LinkSelectable::Static;
    }
    if lower.ends_with(".dylib")
        || lower.ends_with(".dll")
        || (lower.starts_with("lib") && (lower.ends_with(".so") || lower.contains(".so.")))
    {
        return LinkSelectable::Shared;
    }
    LinkSelectable::Other
}

/// A plain `-l foo` or `static:-bundle=foo` can defer linking to a downstream
/// binary without changing the rlib bytes. Cargo forwards its native search
/// directories, but not its `-l` flags, to that binary. Track every static
/// archive in those explicit directories rather than guessing which extern
/// introduced it. This deliberately does not search sysroots or implicit paths.
/// Bound per-directory hashing; a broad system directory stays uncached.
const MAX_NATIVE_SEARCH_INPUTS: usize = 256;

fn add_transitive_archives(
    dirs: &[NormalizedPath],
    cwd: &Path,
    inputs: &mut Vec<ExternCrate>,
) -> Result<(), &'static str> {
    for (index, dir) in dirs.iter().enumerate() {
        let directory = link_path_to_absolute(dir.as_path(), cwd);
        let mut paths = Vec::new();
        for entry in
            std::fs::read_dir(directory).map_err(|_| "unreadable native search directory")?
        {
            let path = entry
                .map_err(|_| "unreadable native directory entry")?
                .path();
            if !path
                .metadata()
                .map_err(|_| "unreadable native archive")?
                .is_file()
            {
                continue;
            }
            match link_selectable_kind(&path) {
                // A system/package library directory (openssl-sys's
                // `-L native=<prefix>/lib`) holds shared libraries the final
                // link may select. Key their bytes like archives instead of
                // refusing the unit (soldr#4333); any library change re-keys.
                LinkSelectable::Shared => {
                    if looks_like_linker_script(&path)? {
                        return Err("native input format has unmodeled indirect inputs");
                    }
                }
                LinkSelectable::Static => require_self_contained_native(&path)?,
                // Build scripts leave probes and sources beside their archives
                // (blake3's `flag_check` executable and `flag_check.c`). A
                // `+verbatim` link can name any file, so keep every
                // self-contained archive/object and refuse linker scripts,
                // but a file no linker consumes is not an input (zccache#2270).
                LinkSelectable::Other => {
                    if is_known_non_linkable_extension(&path) {
                        continue;
                    }
                    if require_self_contained_native(&path).is_err() {
                        if looks_like_linker_script(&path)? {
                            return Err("native input format has unmodeled indirect inputs");
                        }
                        continue;
                    }
                }
            }
            paths.push(NormalizedPath::new(path));
        }
        if paths.len() > MAX_NATIVE_SEARCH_INPUTS {
            return Err("native search directory holds too many link inputs");
        }
        paths.sort();
        for path in paths {
            if inputs.iter().any(|input| input.path == path) {
                continue;
            }
            let name = path
                .as_path()
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or("unsupported native archive filename")?;
            inputs.push(ExternCrate {
                name: format!("{NATIVE_INPUT_PREFIX}search:{index}:{name}"),
                path,
            });
        }
    }
    Ok(())
}

pub(super) fn add_inputs_result(
    parsed: &mut RustcParsedArgs,
    raw: &[String],
    cwd: &Path,
) -> Result<(), &'static str> {
    match inputs(parsed, raw, cwd) {
        Ok(inputs) => {
            parsed.externs.extend(inputs);
            Ok(())
        }
        Err(reason) => {
            tracing::debug!(reason, "native input resolution refused caching");
            Err(reason)
        }
    }
}

#[cfg(test)]
pub(super) fn add_inputs(parsed: &mut RustcParsedArgs, raw: &[String], cwd: &Path) -> bool {
    add_inputs_result(parsed, raw, cwd).is_ok()
}

pub(super) async fn add_inputs_async(
    parsed: &mut RustcParsedArgs,
    raw: &[String],
    cwd: &Path,
) -> Result<(), &'static str> {
    if is_metadata_only(parsed) {
        return Ok(());
    }
    if !parsed
        .unknown_flags
        .iter()
        .any(|flag| flag.starts_with("-l "))
        && native_search_dirs(parsed).is_empty()
        && parsed.linker_args.is_empty()
    {
        return Ok(());
    }
    let raw = raw.to_vec();
    let cwd = cwd.to_path_buf();
    match kernal_api::async_engine::launch_blocking(move || {
        let parsed = crate::depgraph::parse_rustc_args(&raw, &cwd);
        inputs(&parsed, &raw, &cwd)
    })
    .await
    {
        Ok(Ok(inputs)) => {
            parsed.externs.extend(inputs);
            Ok(())
        }
        Ok(Err(reason)) => {
            tracing::debug!(reason, "native input resolution refused caching");
            Err(reason)
        }
        Err(_) => Err("native input resolution task failed"),
    }
}
