//! Fast parallel non-recursive workspace format check for `soldr cargo fmt` (`soldr#5573`).
//!
//! `cargo fmt --all -- --check` spawns `rustfmt` recursively per crate root without
//! `skip_children=true`, bypassing zccache's BLAKE3 formatter cache and formatting
//! every file serially on one core (15-20s). When a check-only `cargo fmt` invocation
//! is eligible, this fast path resolves workspace targets via `cargo metadata`,
//! discovers the exact module tree, and runs `zccache::formatter::run_rustfmt_cached_parallel_with_runner`
//! with `--config skip_children=true` across worker chunks (warm `< 0.2s`, cold `~1.5-2s`,
//! zero daemon startup). Any exotic flag, `rustfmt.toml` `ignore`/`skip_children`,
//! or ambiguous module layout falls back cleanly to standard `cargo fmt`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::core::{suppress_windows_console_window, SoldrError, SoldrPaths};

const MAX_FMT_WORKERS: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct FastFmtRequest {
    pub(super) all: bool,
    pub(super) packages: Vec<String>,
    pub(super) edition_override: Option<String>,
    pub(super) color_arg: Option<String>,
}

/// Parse a `cargo fmt ...` argv into a [`FastFmtRequest`] when eligible for the
/// fast parallel check-only path; returns `None` to fall back to standard `cargo fmt`.
pub(super) fn parse_fast_fmt_request(args: &[String]) -> Option<FastFmtRequest> {
    let sub_idx = super::first_cargo_subcommand_index(args)?;
    if args.get(sub_idx).map(String::as_str) != Some("fmt") {
        return None;
    }
    // Any global cargo flags before `fmt` (e.g. `--manifest-path`, `--config`) fall back.
    if sub_idx != 0 {
        return None;
    }
    let mut all = false;
    let mut check = false;
    let mut packages = Vec::new();
    let mut edition_override = None;
    let mut color_arg = None;
    let mut after_sep = false;

    let mut i = sub_idx + 1;
    while i < args.len() {
        let arg = args[i].as_str();
        if !after_sep {
            match arg {
                "--" => after_sep = true,
                "--all" => all = true,
                "--check" => check = true,
                "-p" | "--package" => {
                    let pkg = args.get(i + 1)?;
                    packages.push(pkg.clone());
                    i += 1;
                }
                _ if arg.starts_with("--package=") => {
                    packages.push(arg["--package=".len()..].to_owned());
                }
                _ => return None,
            }
        } else {
            match arg {
                "--check" => check = true,
                "--edition" => {
                    edition_override = Some(args.get(i + 1)?.clone());
                    i += 1;
                }
                _ if arg.starts_with("--edition=") => {
                    edition_override = Some(arg["--edition=".len()..].to_owned());
                }
                "--color" => {
                    color_arg = Some(args.get(i + 1)?.clone());
                    i += 1;
                }
                _ if arg.starts_with("--color=") => {
                    color_arg = Some(arg["--color=".len()..].to_owned());
                }
                _ => return None,
            }
        }
        i += 1;
    }

    if !check || (!all && packages.is_empty()) {
        return None;
    }
    Some(FastFmtRequest {
        all,
        packages,
        edition_override,
        color_arg,
    })
}

/// Attempt the fast parallel non-recursive workspace format check.
/// Returns `Ok(Some(exit_code))` when handled, or `Ok(None)` to fall back to
/// verbatim `cargo fmt`.
pub(super) fn try_run_fast_fmt_check(
    args: &[String],
    explicit_toolchain: Option<&str>,
    cache_enabled: bool,
) -> Result<Option<i32>, SoldrError> {
    if super::porcelain::enabled() || crate::core::EnvKey::Rustfmt.get_os().is_some() {
        return Ok(None);
    }
    let Some(request) = parse_fast_fmt_request(args) else {
        return Ok(None);
    };
    let cwd = std::env::current_dir()?;
    if crate::toolchain_dir_name::absolute_toolchain_path(explicit_toolchain).is_none() {
        crate::toolchain::ensure_cargo_toolchain(explicit_toolchain)?;
    }
    let paths = SoldrPaths::new()?;
    paths.ensure_dirs()?;
    if crate::toolchain_dir_name::absolute_toolchain_path(explicit_toolchain).is_none() {
        super::component_install::maybe_install_component_for_subcommand(args, &paths);
    }
    let Ok(cargo) = crate::resolve_toolchain_binary_for_channel("cargo", explicit_toolchain) else {
        return Ok(None);
    };
    let Ok(rustfmt) = crate::resolve_toolchain_binary_for_channel("rustfmt", explicit_toolchain)
    else {
        return Ok(None);
    };

    let Some(metadata) = load_workspace_metadata(&cargo, &cwd) else {
        return Ok(None);
    };
    let Some(selected_packages) = select_packages(&metadata, &request) else {
        return Ok(None);
    };
    if selected_packages.is_empty() {
        return Ok(Some(0));
    }
    let workspace_root = PathBuf::from(&metadata.workspace_root);
    if has_unsupported_rustfmt_config(&workspace_root, &selected_packages) {
        return Ok(None);
    }

    let Some(files_by_edition) =
        collect_workspace_files_by_edition(&selected_packages, request.edition_override.as_deref())
    else {
        return Ok(None);
    };

    let cache_root = if cache_enabled {
        let root = if let Some(path) =
            crate::binaries::non_empty_env_path(crate::core::EnvKey::ZccacheCacheDir)
        {
            crate::zccache::normalize_path_for_compare(&path)?
        } else {
            crate::zccache::managed_zccache_cache_dir(&paths)?
        };
        std::fs::create_dir_all(&root)?;
        Some(root)
    } else {
        None
    };

    let max_workers = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(2)
        .clamp(1, MAX_FMT_WORKERS);

    for (edition, files) in files_by_edition {
        if files.is_empty() {
            continue;
        }
        let code = run_edition_check(
            &rustfmt,
            &cwd,
            &edition,
            request.color_arg.as_deref(),
            &files,
            cache_root.as_deref(),
            max_workers,
        )?;
        if code != 0 {
            return Ok(Some(code));
        }
    }
    Ok(Some(0))
}

fn run_edition_check(
    rustfmt: &Path,
    cwd: &Path,
    edition: &str,
    color_arg: Option<&str>,
    files: &[PathBuf],
    cache_root: Option<&Path>,
    max_workers: usize,
) -> Result<i32, SoldrError> {
    let mut base_flags = vec![
        "--edition".to_owned(),
        edition.to_owned(),
        "--config".to_owned(),
        "skip_children=true".to_owned(),
        "--check".to_owned(),
    ];
    if let Some(color) = color_arg {
        base_flags.push("--color".to_owned());
        base_flags.push(color.to_owned());
    }

    if let Some(cache_root) = cache_root {
        let mut full_args = base_flags;
        full_args.extend(files.iter().map(|p| p.to_string_lossy().into_owned()));
        let code = zccache::formatter::run_rustfmt_cached_parallel_with_runner(
            rustfmt,
            &full_args,
            cwd,
            Some(cache_root),
            max_workers,
            |command| {
                crate::binaries::apply_resolved_toolchain_homes(command, rustfmt);
                suppress_windows_console_window(command);
                let status =
                    crate::toolchain::run_toolchain_command(command, "parallel rustfmt check")
                        .map_err(|err| std::io::Error::other(err.to_string()))?;
                Ok(status.code().unwrap_or(1))
            },
        )?;
        return Ok(code);
    }

    // `--no-cache`: still parallelize non-recursive `--check` across cores
    // without touching the BLAKE3 format cache.
    const MIN_FILES_PER_WORKER: usize = 16;
    let worker_count = max_workers
        .max(1)
        .min(files.len().div_ceil(MIN_FILES_PER_WORKER).max(1));
    let chunk_size = files.len().div_ceil(worker_count);
    let check_flags = crate::core::tools::rustfmt::RustfmtCheckFlags {
        edition: Some(edition),
        skip_children: true,
        color: color_arg.map(crate::core::tools::rustfmt::RustfmtColor::parse),
    };
    let outcomes: Vec<Result<i32, SoldrError>> = std::thread::scope(|scope| {
        let handles: Vec<_> = files
            .chunks(chunk_size)
            .map(|chunk| {
                scope.spawn(move || -> Result<i32, SoldrError> {
                    let chunk_paths: Vec<&Path> = chunk.iter().map(PathBuf::as_path).collect();
                    let mut command = crate::core::tools::rustfmt::RustfmtTool::with_options(
                        crate::core::tools::rustfmt::RustfmtOptions {
                            executable: crate::core::tools::rustfmt::RustfmtExecutable::Path(
                                rustfmt,
                            ),
                            working_dir: Some(cwd),
                            ..crate::core::tools::rustfmt::RustfmtOptions::default()
                        },
                    )
                    .plan_command(
                        crate::core::tools::rustfmt::RustfmtRequest::CheckFiles {
                            flags: check_flags,
                            files: &chunk_paths,
                        },
                    );
                    crate::binaries::apply_resolved_toolchain_homes(&mut command, rustfmt);
                    let status = crate::toolchain::run_toolchain_command(
                        &mut command,
                        "parallel uncached rustfmt check",
                    )?;
                    Ok(status.code().unwrap_or(1))
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| {
                h.join().unwrap_or_else(|_| {
                    Err(SoldrError::CommandFailed {
                        message: "fast_fmt: rustfmt worker thread panicked".into(),
                    })
                })
            })
            .collect()
    });
    for outcome in outcomes {
        let code = outcome?;
        if code != 0 {
            return Ok(code);
        }
    }
    Ok(0)
}

#[derive(Debug, Deserialize)]
struct CargoMetadata {
    packages: Vec<MetadataPackage>,
    workspace_members: Vec<String>,
    workspace_root: String,
}

#[derive(Debug, Deserialize)]
struct MetadataPackage {
    id: String,
    name: String,
    edition: String,
    manifest_path: String,
    targets: Vec<MetadataTarget>,
}

#[derive(Debug, Deserialize)]
struct MetadataTarget {
    src_path: String,
    edition: Option<String>,
}

fn load_workspace_metadata(cargo: &Path, cwd: &Path) -> Option<CargoMetadata> {
    let mut command =
        crate::core::tools::cargo::Cargo::with_options(crate::core::tools::cargo::CargoOptions {
            executable: crate::core::tools::cargo::CargoExecutable::Path(cargo),
            working_dir: Some(cwd),
            ..crate::core::tools::cargo::CargoOptions::default()
        })
        .render_request(crate::core::tools::cargo::CargoRequest::Metadata(
            crate::core::tools::cargo::MetadataRequest {
                no_deps: true,
                offline: crate::core::tools::cargo::OfflinePolicy::Offline,
                ..crate::core::tools::cargo::MetadataRequest::default()
            },
        ));
    crate::binaries::apply_resolved_toolchain_homes(&mut command, cargo);
    crate::toolchain_dir_name::carry_toolchain_into_probe(&mut command, cwd);
    let output = crate::core::command_output_with_timeout_duration(
        &mut command,
        "fast_fmt cargo metadata",
        std::time::Duration::from_secs(30),
    )
    .ok()?;
    if !output.status.success() {
        return None;
    }
    serde_json::from_slice(&output.stdout).ok()
}

fn select_packages<'a>(
    metadata: &'a CargoMetadata,
    request: &FastFmtRequest,
) -> Option<Vec<&'a MetadataPackage>> {
    let member_ids: BTreeSet<&str> = metadata
        .workspace_members
        .iter()
        .map(String::as_str)
        .collect();
    let workspace_pkgs: Vec<&MetadataPackage> = metadata
        .packages
        .iter()
        .filter(|pkg| member_ids.contains(pkg.id.as_str()))
        .collect();
    if request.all && request.packages.is_empty() {
        return Some(workspace_pkgs);
    }
    let mut selected = Vec::new();
    for name in &request.packages {
        let mut matched = false;
        for pkg in &workspace_pkgs {
            if pkg.name == *name {
                selected.push(*pkg);
                matched = true;
            }
        }
        if !matched {
            return None;
        }
    }
    Some(selected)
}

fn has_unsupported_rustfmt_config(workspace_root: &Path, packages: &[&MetadataPackage]) -> bool {
    let mut dirs_to_check: BTreeSet<PathBuf> = BTreeSet::new();
    for ancestor in workspace_root.ancestors() {
        dirs_to_check.insert(ancestor.to_path_buf());
    }
    for pkg in packages {
        if let Some(dir) = Path::new(&pkg.manifest_path).parent() {
            dirs_to_check.insert(dir.to_path_buf());
        }
    }
    let mut found_configs = BTreeSet::new();
    for dir in dirs_to_check {
        for name in ["rustfmt.toml", ".rustfmt.toml"] {
            let candidate = dir.join(name);
            if candidate.is_file() {
                found_configs.insert(candidate.clone());
                let Ok(text) = std::fs::read_to_string(&candidate) else {
                    return true;
                };
                if text.contains("ignore") || text.contains("skip_children") {
                    return true;
                }
            }
        }
    }
    // Multiple distinct rustfmt.toml files across packages -> let cargo fmt resolve per package.
    found_configs.len() > 1
}

fn collect_workspace_files_by_edition(
    packages: &[&MetadataPackage],
    edition_override: Option<&str>,
) -> Option<BTreeMap<String, Vec<PathBuf>>> {
    let mut grouped: BTreeMap<String, BTreeSet<PathBuf>> = BTreeMap::new();
    for pkg in packages {
        for target in &pkg.targets {
            let edition = edition_override
                .or(target.edition.as_deref())
                .unwrap_or(&pkg.edition)
                .to_owned();
            let root_path = PathBuf::from(&target.src_path);
            let mut visited = BTreeSet::new();
            collect_crate_modules(&root_path, true, &mut visited)?;
            grouped.entry(edition).or_default().extend(visited);
        }
    }
    Some(
        grouped
            .into_iter()
            .map(|(ed, set)| (ed, set.into_iter().collect()))
            .collect(),
    )
}

/// Recursively discover all `.rs` module files reachable from `file_path`
/// following Rust's module resolution rules. Returns `None` on any ambiguous
/// construct (`cfg_attr` with `path`/`rustfmt`, missing child file, unreadable
/// file) so the caller falls back cleanly to standard `cargo fmt`.
pub(super) fn collect_crate_modules(
    file_path: &Path,
    is_crate_root: bool,
    visited: &mut BTreeSet<PathBuf>,
) -> Option<()> {
    let canonical = std::fs::canonicalize(file_path).ok()?;
    if !visited.insert(canonical.clone()) {
        return Some(());
    }
    let source = std::fs::read_to_string(&canonical).ok()?;
    let parent_dir = canonical.parent()?;
    let file_name = canonical.file_name().and_then(|n| n.to_str())?;
    let base_is_mod_root = is_crate_root || file_name == "mod.rs";
    let stem = canonical.file_stem().and_then(|s| s.to_str())?;
    let default_sub_dir = if base_is_mod_root {
        parent_dir.to_path_buf()
    } else {
        parent_dir.join(stem)
    };

    let children = scan_external_mods(&source, &default_sub_dir, parent_dir)?;
    for child in children {
        collect_crate_modules(&child, false, visited)?;
    }
    Some(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Ident(String),
    Punct(char),
    StringLit(String),
}

fn tokenize_rust(source: &str) -> Vec<Token> {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut tokens = Vec::new();
    while i < len {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        // Line comment
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Nested block comment
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            i += 2;
            let mut depth = 1usize;
            while i + 1 < len && depth > 0 {
                if bytes[i] == b'/' && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        // Raw string literal: r"...", r#"..."#, br#"..."#, cr#"..."#
        if let Some((lit, next_i)) = try_lex_raw_string(source, bytes, i) {
            tokens.push(Token::StringLit(lit));
            i = next_i;
            continue;
        }
        // Byte/C string literal: b"...", c"..."
        if (b == b'b' || b == b'c') && i + 1 < len && bytes[i + 1] == b'"' {
            let (lit, next_i) = lex_quoted_string(source, bytes, i + 1);
            tokens.push(Token::StringLit(lit));
            i = next_i;
            continue;
        }
        // Normal string literal
        if b == b'"' {
            let (lit, next_i) = lex_quoted_string(source, bytes, i);
            tokens.push(Token::StringLit(lit));
            i = next_i;
            continue;
        }
        // Byte char literal: b'x' / b'\n'
        if b == b'b' && i + 1 < len && bytes[i + 1] == b'\'' {
            i = skip_char_literal(bytes, i + 1);
            continue;
        }
        // Char literal or lifetime
        if b == b'\'' {
            if is_char_literal(bytes, i) {
                i = skip_char_literal(bytes, i);
                continue;
            }
            // Lifetime: skip `'` + ident
            i += 1;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            continue;
        }
        // Raw identifier: r#ident
        if b == b'r'
            && i + 2 < len
            && bytes[i + 1] == b'#'
            && (bytes[i + 2].is_ascii_alphabetic() || bytes[i + 2] == b'_')
        {
            let start = i + 2;
            let mut end = start;
            while end < len && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
                end += 1;
            }
            tokens.push(Token::Ident(source[start..end].to_owned()));
            i = end;
            continue;
        }
        // Identifier
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            i += 1;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            tokens.push(Token::Ident(source[start..i].to_owned()));
            continue;
        }
        tokens.push(Token::Punct(b as char));
        i += 1;
    }
    tokens
}

fn try_lex_raw_string(source: &str, bytes: &[u8], start: usize) -> Option<(String, usize)> {
    let len = bytes.len();
    let mut j = start;
    if bytes[j] == b'b' || bytes[j] == b'c' {
        j += 1;
    }
    if j >= len || bytes[j] != b'r' {
        return None;
    }
    j += 1;
    let mut hashes = 0usize;
    while j < len && bytes[j] == b'#' {
        hashes += 1;
        j += 1;
    }
    if j >= len || bytes[j] != b'"' {
        return None;
    }
    j += 1;
    let content_start = j;
    while j < len {
        if bytes[j] == b'"' {
            let mut k = j + 1;
            let mut matched = 0usize;
            while matched < hashes && k < len && bytes[k] == b'#' {
                matched += 1;
                k += 1;
            }
            if matched == hashes {
                return Some((source[content_start..j].to_owned(), k));
            }
        }
        j += 1;
    }
    Some((source[content_start..].to_owned(), len))
}

fn lex_quoted_string(source: &str, bytes: &[u8], quote_pos: usize) -> (String, usize) {
    let len = bytes.len();
    let mut i = quote_pos + 1;
    let mut out = String::new();
    while i < len {
        if bytes[i] == b'\\' && i + 1 < len {
            out.push(bytes[i + 1] as char);
            i += 2;
            continue;
        }
        if bytes[i] == b'"' {
            return (out, i + 1);
        }
        let ch = source[i..].chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8();
    }
    (out, len)
}

fn is_char_literal(bytes: &[u8], start: usize) -> bool {
    let len = bytes.len();
    if start + 2 >= len {
        return false;
    }
    if bytes[start + 1] == b'\\' {
        let mut j = start + 2;
        while j < len && j < start + 12 {
            if bytes[j] == b'\'' {
                return true;
            }
            if bytes[j] == b'\n' {
                return false;
            }
            j += 1;
        }
        return false;
    }
    // Single UTF-8 scalar followed by `'`
    let mut j = start + 1;
    if bytes[j] == b'\'' || bytes[j] == b'\n' {
        return false;
    }
    j += 1;
    while j < len && (bytes[j] & 0b1100_0000) == 0b1000_0000 {
        j += 1;
    }
    j < len && bytes[j] == b'\''
}

fn skip_char_literal(bytes: &[u8], start: usize) -> usize {
    let len = bytes.len();
    let mut i = start + 1;
    while i < len {
        if bytes[i] == b'\\' && i + 1 < len {
            i += 2;
            continue;
        }
        if bytes[i] == b'\'' {
            return i + 1;
        }
        i += 1;
    }
    len
}

#[derive(Default)]
struct PendingAttrs {
    skip_rustfmt: bool,
    explicit_path: Option<String>,
    ambiguous: bool,
}

fn parse_attribute(tokens: &[Token], start: usize) -> Option<(usize, PendingAttrs)> {
    // Expect `[` at `start`.
    if tokens.get(start) != Some(&Token::Punct('[')) {
        return None;
    }
    let mut depth = 1usize;
    let mut i = start + 1;
    while i < tokens.len() && depth > 0 {
        match tokens[i] {
            Token::Punct('[') => depth += 1,
            Token::Punct(']') => depth -= 1,
            Token::Ident(_) | Token::Punct(_) | Token::StringLit(_) => {}
        }
        i += 1;
    }
    let inner = &tokens[start + 1..i.saturating_sub(1)];
    let mut attrs = PendingAttrs::default();
    if matches!(inner.first(), Some(Token::Ident(name)) if name == "path")
        && inner.get(1) == Some(&Token::Punct('='))
    {
        if let Some(Token::StringLit(path)) = inner.get(2) {
            attrs.explicit_path = Some(path.clone());
        } else {
            attrs.ambiguous = true;
        }
    } else if matches!(inner.first(), Some(Token::Ident(name)) if name == "rustfmt")
        && inner.get(1) == Some(&Token::Punct(':'))
        && inner.get(2) == Some(&Token::Punct(':'))
        && matches!(inner.get(3), Some(Token::Ident(name)) if name == "skip")
    {
        attrs.skip_rustfmt = true;
    } else if matches!(inner.first(), Some(Token::Ident(name)) if name == "cfg_attr") {
        let mentions_sensitive = inner.iter().any(|tok| {
            matches!(
                tok,
                Token::Ident(id) if matches!(id.as_str(), "path" | "rustfmt" | "rustfmt_skip")
            )
        });
        if mentions_sensitive {
            attrs.ambiguous = true;
        }
    } else if matches!(inner.first(), Some(Token::Ident(name)) if name == "rustfmt_skip") {
        attrs.skip_rustfmt = true;
    }
    Some((i, attrs))
}

fn skip_balanced(tokens: &[Token], start: usize, open: char, close: char) -> usize {
    if tokens.get(start) != Some(&Token::Punct(open)) {
        return start;
    }
    let mut depth = 1usize;
    let mut i = start + 1;
    while i < tokens.len() && depth > 0 {
        match tokens[i] {
            Token::Punct(c) if c == open => depth += 1,
            Token::Punct(c) if c == close => depth -= 1,
            Token::Ident(_) | Token::Punct(_) | Token::StringLit(_) => {}
        }
        i += 1;
    }
    i
}

struct ModScanner<'a> {
    tokens: Vec<Token>,
    default_sub_dir: &'a Path,
    parent_dir: &'a Path,
    children: Vec<PathBuf>,
    attrs: PendingAttrs,
    dir_stack: Vec<(usize, PathBuf)>,
    brace_depth: usize,
}

impl<'a> ModScanner<'a> {
    fn current_dir(&self) -> &Path {
        self.dir_stack
            .last()
            .map(|(_, dir)| dir.as_path())
            .unwrap_or(self.default_sub_dir)
    }

    fn handle_mod_keyword(&mut self, i: usize) -> Option<Option<usize>> {
        let Some(Token::Ident(mod_name)) = self.tokens.get(i + 1).cloned() else {
            return Some(None);
        };
        match self.tokens.get(i + 2) {
            Some(Token::Punct(';')) => {
                if self.attrs.ambiguous {
                    return None;
                }
                if !self.attrs.skip_rustfmt {
                    let resolved = resolve_mod_file(
                        self.current_dir(),
                        self.parent_dir,
                        &mod_name,
                        self.attrs.explicit_path.as_deref(),
                    )?;
                    self.children.push(resolved);
                }
                self.attrs = PendingAttrs::default();
                Some(Some(i + 3))
            }
            Some(Token::Punct('{')) => {
                if self.attrs.ambiguous {
                    return None;
                }
                if self.attrs.skip_rustfmt {
                    self.attrs = PendingAttrs::default();
                    return Some(Some(skip_balanced(&self.tokens, i + 2, '{', '}')));
                }
                let next_dir = match self.attrs.explicit_path.as_deref() {
                    Some(rel) => self.current_dir().join(rel),
                    None => self.current_dir().join(&mod_name),
                };
                self.attrs = PendingAttrs::default();
                self.brace_depth += 1;
                self.dir_stack.push((self.brace_depth, next_dir));
                Some(Some(i + 3))
            }
            Some(Token::Ident(_) | Token::Punct(_) | Token::StringLit(_)) | None => Some(None),
        }
    }

    fn skip_macro_rules(&mut self, i: usize) -> usize {
        self.attrs = PendingAttrs::default();
        let mut next = i + 2;
        if matches!(self.tokens.get(next), Some(Token::Ident(_))) {
            next += 1;
        }
        match self.tokens.get(next) {
            Some(Token::Punct('{')) => skip_balanced(&self.tokens, next, '{', '}'),
            Some(Token::Punct('(')) => skip_balanced(&self.tokens, next, '(', ')'),
            Some(Token::Punct('[')) => skip_balanced(&self.tokens, next, '[', ']'),
            Some(Token::Ident(_) | Token::Punct(_) | Token::StringLit(_)) | None => next,
        }
    }

    fn advance_plain_token(&mut self, i: usize) -> usize {
        match &self.tokens[i] {
            Token::Punct('{') => {
                self.brace_depth += 1;
                self.attrs = PendingAttrs::default();
            }
            Token::Punct('}') => {
                if self
                    .dir_stack
                    .last()
                    .is_some_and(|(d, _)| *d == self.brace_depth)
                {
                    self.dir_stack.pop();
                }
                self.brace_depth = self.brace_depth.saturating_sub(1);
                self.attrs = PendingAttrs::default();
            }
            Token::Punct(';') => {
                self.attrs = PendingAttrs::default();
            }
            Token::Ident(id) if is_attr_clearing_keyword(id) => {
                self.attrs = PendingAttrs::default();
            }
            Token::Ident(_) | Token::Punct(_) | Token::StringLit(_) => {}
        }
        i + 1
    }

    fn run(mut self) -> Option<Vec<PathBuf>> {
        let mut i = 0;
        while i < self.tokens.len() {
            if self.tokens[i] == Token::Punct('#')
                && self.tokens.get(i + 1) == Some(&Token::Punct('!'))
                && self.tokens.get(i + 2) == Some(&Token::Punct('['))
            {
                let (next_i, inner) = parse_attribute(&self.tokens, i + 2)?;
                if inner.skip_rustfmt {
                    return Some(Vec::new());
                }
                if inner.ambiguous {
                    return None;
                }
                i = next_i;
                continue;
            }
            if self.tokens[i] == Token::Punct('#')
                && self.tokens.get(i + 1) == Some(&Token::Punct('['))
            {
                let (next_i, parsed) = parse_attribute(&self.tokens, i + 1)?;
                self.attrs.skip_rustfmt |= parsed.skip_rustfmt;
                self.attrs.ambiguous |= parsed.ambiguous;
                if parsed.explicit_path.is_some() {
                    self.attrs.explicit_path = parsed.explicit_path;
                }
                i = next_i;
                continue;
            }
            if matches!(&self.tokens[i], Token::Ident(id) if id == "macro_rules")
                && self.tokens.get(i + 1) == Some(&Token::Punct('!'))
            {
                i = self.skip_macro_rules(i);
                continue;
            }
            if matches!(&self.tokens[i], Token::Ident(id) if id == "pub") {
                i += 1;
                if self.tokens.get(i) == Some(&Token::Punct('(')) {
                    i = skip_balanced(&self.tokens, i, '(', ')');
                }
                continue;
            }
            if matches!(&self.tokens[i], Token::Ident(id) if id == "mod") {
                if let Some(next_i) = self.handle_mod_keyword(i)? {
                    i = next_i;
                    continue;
                }
            }
            i = self.advance_plain_token(i);
        }
        Some(self.children)
    }
}

fn is_attr_clearing_keyword(id: &str) -> bool {
    matches!(
        id,
        "fn" | "struct"
            | "enum"
            | "trait"
            | "impl"
            | "use"
            | "const"
            | "static"
            | "type"
            | "extern"
            | "async"
            | "unsafe"
    )
}

fn scan_external_mods(
    source: &str,
    default_sub_dir: &Path,
    parent_dir: &Path,
) -> Option<Vec<PathBuf>> {
    if !source.contains("mod") {
        return Some(Vec::new());
    }
    ModScanner {
        tokens: tokenize_rust(source),
        default_sub_dir,
        parent_dir,
        children: Vec::new(),
        attrs: PendingAttrs::default(),
        dir_stack: Vec::new(),
        brace_depth: 0,
    }
    .run()
}

fn resolve_mod_file(
    mod_dir: &Path,
    parent_dir: &Path,
    mod_name: &str,
    explicit_path: Option<&str>,
) -> Option<PathBuf> {
    if let Some(rel) = explicit_path {
        let in_mod_dir = mod_dir.join(rel);
        if in_mod_dir.is_file() {
            return Some(in_mod_dir);
        }
        let in_parent = parent_dir.join(rel);
        if in_parent.is_file() {
            return Some(in_parent);
        }
        return None;
    }
    let file_candidate = mod_dir.join(format!("{mod_name}.rs"));
    if file_candidate.is_file() {
        return Some(file_candidate);
    }
    let mod_rs_candidate = mod_dir.join(mod_name).join("mod.rs");
    if mod_rs_candidate.is_file() {
        return Some(mod_rs_candidate);
    }
    None
}

#[cfg(test)]
#[path = "fast_fmt_tests.rs"]
mod tests;
