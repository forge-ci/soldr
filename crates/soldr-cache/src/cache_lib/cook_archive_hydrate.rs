//! Lease-protected unpacked-base hydration, boundary-safe target prefix
//! rewriting, and symlink-safe extraction helpers for [`super`] (`cook_archive.rs`,
//! `forge-ci/soldr#5830`, `ADV3-04`, `ADV3-05`, `ADV3-09`, `ADV3-10`, `ADV3-14`,
//! `ST-17`).

use super::{
    ensure_unpacked_cook_base, lexical_normalize, unpacked_dir_for_sha, verify_sha256,
    ExtractReport, COOK_TMP_SEQ,
};
use crate::cache_lib::artifact_lease::{ArtifactState, ArtifactUse, LeaseDirectory};
use crate::cache_lib::target_registry::RegistryError;
use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;

/// Strong path-role newtype for a `.tar.zst` cook archive file (`ST-17`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CookArchivePath(PathBuf);

impl CookArchivePath {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self(path.into())
    }

    pub fn as_path(&self) -> &Path {
        &self.0
    }
}

/// Strong path-role newtype for the `~/.soldr/cache/cook/` directory (`ST-17`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CookCacheDir(PathBuf);

impl CookCacheDir {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self(path.into())
    }

    pub fn as_path(&self) -> &Path {
        &self.0
    }
}

/// Strong path-role newtype for a writable destination `target/` directory (`ST-17`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WritableTargetDir(PathBuf);

impl WritableTargetDir {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self(path.into())
    }

    pub fn as_path(&self) -> &Path {
        &self.0
    }
}

/// Unforgeable witness proving that `<cook_dir>/unpacked/<sha256>/` exists, has
/// been integrity-verified, and is protected by a live shared [`ArtifactUse`]
/// lease so `cook_gc` cannot evict it mid-hydration (`ADV3-04`, `ST-17`).
#[must_use = "the unpacked cook base is only protected while VerifiedUnpackedBase is held"]
#[derive(Debug)]
pub struct VerifiedUnpackedBase {
    dir: PathBuf,
    _lease: ArtifactUse,
}

impl VerifiedUnpackedBase {
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Acquire the shared [`ArtifactUse`] lease on `<cook_dir>/unpacked/<sha256>/`
    /// FIRST, then either trust the already-sealed base under that lease or
    /// optionally verify the `.tar.zst` SHA-256 and unpack it while holding the
    /// lease (`ADV3-04`).
    pub fn acquire_and_prepare(
        archive_path: &CookArchivePath,
        cook_dir: &CookCacheDir,
        sha256: &[u8; 32],
        verify_before_unpack: bool,
    ) -> Result<VerifiedUnpackedOutcome, RegistryError> {
        let unpacked_dir = unpacked_dir_for_sha(cook_dir.as_path(), sha256);
        let lease_dir = LeaseDirectory::host()?;
        let lease = lease_dir
            .acquire_use(&unpacked_dir)
            .map_err(|unprotected| RegistryError::Io(io::Error::other(unprotected.to_string())))?;

        let present_real_dir = lease.state() == ArtifactState::Present
            && fs::symlink_metadata(&unpacked_dir)
                .is_ok_and(|m| m.file_type().is_dir() && !m.file_type().is_symlink());
        if present_real_dir {
            return Ok(VerifiedUnpackedOutcome::Ready(Self {
                dir: unpacked_dir,
                _lease: lease,
            }));
        }

        if verify_before_unpack && !verify_sha256(archive_path.as_path(), sha256)? {
            return Ok(VerifiedUnpackedOutcome::ShaMismatch);
        }

        let (base_dir, _outcome) =
            ensure_unpacked_cook_base(archive_path.as_path(), cook_dir.as_path(), sha256)?;
        Ok(VerifiedUnpackedOutcome::Ready(Self {
            dir: base_dir,
            _lease: lease,
        }))
    }
}

/// Outcome of [`VerifiedUnpackedBase::acquire_and_prepare`].
#[derive(Debug)]
pub enum VerifiedUnpackedOutcome {
    Ready(VerifiedUnpackedBase),
    ShaMismatch,
}

/// RAII temp file guard that unlinks on drop unless disarmed (`ADV3-14`).
pub(super) struct TempFileGuard {
    path: PathBuf,
    armed: bool,
}

impl TempFileGuard {
    pub(super) fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    pub(super) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Exclusive per-destination hydrate lock (`ADV3-05`).
struct HydrateTargetLockGuard {
    _lock: File,
}

impl HydrateTargetLockGuard {
    fn acquire(dest_root: &Path) -> io::Result<Self> {
        ensure_real_dir_or_create(dest_root)?;
        let lock_path = dest_root.join(".soldr-cook-hydrate.lock");
        if fs::symlink_metadata(&lock_path).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("refusing symlink lock at {}", lock_path.display()),
            ));
        }
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)?;
        crate::platform::wait::lock_exclusive_for(&file, Duration::from_secs(120))?;
        Ok(Self { _lock: file })
    }
}

/// Hydrate `dest_root` from an already-leased [`VerifiedUnpackedBase`]
/// (`ADV3-04`, `ADV3-05`, `ADV3-09`, `ADV3-10`).
pub fn hydrate_from_verified_base(
    base: &VerifiedUnpackedBase,
    dest_root: &WritableTargetDir,
) -> Result<ExtractReport, RegistryError> {
    let dest = dest_root.as_path();
    let _dest_lock = HydrateTargetLockGuard::acquire(dest)?;
    let base_dir = base.dir();

    let (packed_target_root, entries) = collect_unpacked_entries(base_dir)?;
    let dest_norm = fs::canonicalize(dest).unwrap_or_else(|_| dest.to_path_buf());
    let dest_str = dest_norm.to_string_lossy();
    let rewrite_pair = packed_target_root
        .as_deref()
        .filter(|packed| *packed != dest_str.as_ref())
        .map(|packed| (packed, dest_str.as_ref()));

    let mut non_fp_entries = Vec::new();
    let mut fp_entries = Vec::new();
    for entry in entries {
        if is_fingerprint_rel_path(&entry.rel) {
            fp_entries.push(entry);
        } else {
            non_fp_entries.push(entry);
        }
    }

    let reflink_state = AtomicU8::new(0);
    let mut report = ExtractReport::default();
    let mut created_dirs = BTreeSet::new();

    for entry in &non_fp_entries {
        materialize_one_base_entry(
            dest,
            entry,
            rewrite_pair,
            &reflink_state,
            &mut created_dirs,
            &mut report,
        )?;
    }
    // Commit `.fingerprint/` and `fingerprint/` LAST (ADV3-05).
    for entry in &fp_entries {
        materialize_one_base_entry(
            dest,
            entry,
            rewrite_pair,
            &reflink_state,
            &mut created_dirs,
            &mut report,
        )?;
    }

    Ok(report)
}

#[derive(Debug, Clone)]
enum BaseEntryKind {
    RegularFile,
    SafeRelSymlink(PathBuf),
}

#[derive(Debug, Clone)]
struct BaseEntry {
    src: PathBuf,
    rel: PathBuf,
    kind: BaseEntryKind,
}

fn collect_unpacked_entries(base_dir: &Path) -> io::Result<(Option<String>, Vec<BaseEntry>)> {
    let mut from_root_output: Option<String> = None;
    let mut from_dep_info: Option<String> = None;
    let mut entries = Vec::new();
    let base_lex = lexical_normalize(base_dir);
    let mut stack = vec![base_dir.to_path_buf()];

    while let Some(dir) = stack.pop() {
        let mut children: Vec<_> = fs::read_dir(&dir)?.collect::<Result<Vec<_>, _>>()?;
        children.sort_by_key(|e| e.file_name());
        for child in children {
            let path = child.path();
            let meta = fs::symlink_metadata(&path)?;
            let ft = meta.file_type();
            if ft.is_dir() {
                stack.push(path);
                continue;
            }
            let Ok(rel) = path.strip_prefix(base_dir).map(Path::to_path_buf) else {
                continue;
            };
            if ft.is_symlink() {
                let target = fs::read_link(&path)?;
                if is_safe_relative_symlink(&path, &target, &base_lex) {
                    entries.push(BaseEntry {
                        src: path,
                        rel,
                        kind: BaseEntryKind::SafeRelSymlink(target),
                    });
                }
                continue;
            }
            if !ft.is_file() {
                continue;
            }
            if from_root_output.is_none()
                && rel.file_name().and_then(|n| n.to_str()) == Some("root-output")
            {
                if let Ok(text) = fs::read_to_string(&path) {
                    from_root_output = extract_target_prefix_from_root_output(&rel, &text);
                }
            } else if from_root_output.is_none()
                && from_dep_info.is_none()
                && rel.extension().and_then(|e| e.to_str()) == Some("d")
            {
                if let Ok(text) = fs::read_to_string(&path) {
                    from_dep_info = extract_target_prefix_from_dep_info(&rel, &text);
                }
            }
            entries.push(BaseEntry {
                src: path,
                rel,
                kind: BaseEntryKind::RegularFile,
            });
        }
    }
    entries.sort_by(|a, b| a.rel.cmp(&b.rel));
    Ok((from_root_output.or(from_dep_info), entries))
}

fn is_fingerprint_rel_path(rel: &Path) -> bool {
    rel.components().any(|c| {
        matches!(
            c,
            Component::Normal(name) if name == ".fingerprint" || name == "fingerprint"
        )
    })
}

fn materialize_one_base_entry(
    dest_root: &Path,
    entry: &BaseEntry,
    rewrite_pair: Option<(&str, &str)>,
    reflink_state: &AtomicU8,
    created_dirs: &mut BTreeSet<PathBuf>,
    report: &mut ExtractReport,
) -> io::Result<()> {
    let dst = dest_root.join(&entry.rel);
    if let Some(parent) = dst.parent() {
        ensure_safe_dest_ancestors(dest_root, parent)?;
        if fs::symlink_metadata(parent).is_err() {
            fs::create_dir_all(parent)?;
            if created_dirs.insert(parent.to_path_buf()) {
                report.dirs_created = report.dirs_created.saturating_add(1);
            }
        }
    }

    match fs::symlink_metadata(&dst) {
        Ok(meta) if meta.file_type().is_symlink() => {
            if is_dangling_symlink(&dst) {
                fs::remove_file(&dst)?;
            } else {
                report.files_skipped = report.files_skipped.saturating_add(1);
                return Ok(());
            }
        }
        Ok(_) => {
            report.files_skipped = report.files_skipped.saturating_add(1);
            return Ok(());
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }

    match &entry.kind {
        BaseEntryKind::SafeRelSymlink(link_target) => {
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(link_target, &dst)?;
                report.files_written = report.files_written.saturating_add(1);
            }
            #[cfg(not(unix))]
            {
                let _ = link_target;
            }
            Ok(())
        }
        BaseEntryKind::RegularFile => {
            let meta = fs::symlink_metadata(&entry.src)?;
            let src_mode = soldr_platform::fs::permissions::mode(&entry.src);
            let src_mtime = meta
                .modified()
                .ok()
                .map(zccache::core::mtime::FileTime::from_system_time);
            let writable_mode = src_mode.map(|bits| (bits & 0o777) | 0o200);

            let rewrite_kind = rewrite_pair
                .and_then(|pair| classify_rewritable_path(&entry.rel).map(|syntax| (pair, syntax)));

            let mut tmp = unique_sibling_temp(&dst, "cook-hydrate");
            let mut materialized = false;
            if let Some(((packed_prefix, dest_prefix), syntax)) = rewrite_kind {
                if let Ok(text) = fs::read_to_string(&entry.src) {
                    if let Some(updated) =
                        rewrite_target_prefix_text(&text, packed_prefix, dest_prefix, syntax)
                    {
                        fs::write(tmp.path(), updated.as_bytes())?;
                        materialized = true;
                    }
                }
            }

            if !materialized {
                let did_reflink = if reflink_state.load(Ordering::Relaxed) != 2 {
                    match soldr_platform::fs::reflink::reflink_file(&entry.src, tmp.path()) {
                        Ok(()) => {
                            reflink_state.store(1, Ordering::Relaxed);
                            true
                        }
                        Err(err) => {
                            let _ = fs::remove_file(tmp.path());
                            if is_permanent_reflink_unsupported(&err) {
                                reflink_state.store(2, Ordering::Relaxed);
                            }
                            false
                        }
                    }
                } else {
                    false
                };
                if !did_reflink {
                    fs::copy(&entry.src, tmp.path())?;
                }
            }

            crate::platform::fs::permissions::restore_mode(tmp.path(), writable_mode)?;
            if let Some(mtime) = src_mtime {
                zccache::core::mtime::stamp_mtime(tmp.path(), mtime)?;
            }

            match place_temp_no_clobber(tmp.path(), &dst)? {
                PlaceOutcome::Placed => {
                    tmp.disarm();
                    report.files_written = report.files_written.saturating_add(1);
                }
                PlaceOutcome::AlreadyExisted => {
                    report.files_skipped = report.files_skipped.saturating_add(1);
                }
            }
            Ok(())
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PlaceOutcome {
    Placed,
    AlreadyExisted,
}

pub(super) fn place_temp_no_clobber(tmp_path: &Path, dst: &Path) -> io::Result<PlaceOutcome> {
    match fs::hard_link(tmp_path, dst) {
        Ok(()) => {
            let _ = fs::remove_file(tmp_path);
            Ok(PlaceOutcome::Placed)
        }
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Ok(PlaceOutcome::AlreadyExisted),
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::Unsupported | io::ErrorKind::PermissionDenied
            ) =>
        {
            if fs::symlink_metadata(dst).is_ok() {
                return Ok(PlaceOutcome::AlreadyExisted);
            }
            fs::rename(tmp_path, dst)?;
            Ok(PlaceOutcome::Placed)
        }
        Err(err) => Err(err),
    }
}

pub(super) fn unique_sibling_temp(dst: &Path, tag: &str) -> TempFileGuard {
    let seq = COOK_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut name = dst.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{}.{seq}.{tag}", std::process::id()));
    TempFileGuard::new(dst.with_file_name(name))
}

fn is_permanent_reflink_unsupported(err: &io::Error) -> bool {
    if matches!(
        err.kind(),
        io::ErrorKind::Unsupported | io::ErrorKind::CrossesDevices
    ) {
        return true;
    }
    #[cfg(target_os = "linux")]
    if matches!(err.raw_os_error(), Some(95 | 18 | 38)) {
        return true;
    }
    #[cfg(target_os = "macos")]
    if matches!(err.raw_os_error(), Some(45 | 18 | 78)) {
        return true;
    }
    false
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CookRewriteSyntax {
    PlainText,
    DepInfo,
    JsonString,
}

pub(super) fn classify_rewritable_path(rel: &Path) -> Option<CookRewriteSyntax> {
    if rel.extension().and_then(|e| e.to_str()) == Some("d") {
        return Some(CookRewriteSyntax::DepInfo);
    }
    let file_name = rel.file_name().and_then(|n| n.to_str());
    if matches!(
        file_name,
        Some("root-output" | "stdout" | "stderr" | "output")
    ) {
        return Some(CookRewriteSyntax::PlainText);
    }
    let is_json = rel
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("json"));
    if is_json {
        let parent_name = rel
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str());
        let grandparent_name = rel
            .parent()
            .and_then(|p| p.parent())
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str());
        if parent_name == Some("fingerprint") || grandparent_name == Some(".fingerprint") {
            return Some(CookRewriteSyntax::JsonString);
        }
    }
    None
}

fn extract_target_prefix_from_root_output(rel: &Path, text: &str) -> Option<String> {
    let line = text.lines().map(str::trim).find(|l| !l.is_empty())?;
    let parent = rel.parent()?;
    let out_rel = if parent.file_name().and_then(|n| n.to_str()) == Some("run") {
        parent.parent()?.join("out")
    } else {
        parent.join("out")
    };
    let out_slash = out_rel.to_string_lossy().replace('\\', "/");
    for sep in ['/', '\\'] {
        let suffix = if sep == '/' {
            format!("/{out_slash}")
        } else {
            format!("\\{}", out_slash.replace('/', "\\"))
        };
        if let Some(prefix) = line.strip_suffix(&suffix) {
            if !prefix.is_empty() {
                return Some(prefix.to_owned());
            }
        }
    }
    None
}

pub(super) fn split_dep_info_escaped_tokens(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            if let Some(&next) = chars.peek() {
                if next == ' ' {
                    cur.push(chars.next().unwrap());
                    continue;
                }
                if next == '\n' {
                    let _ = chars.next();
                    if !cur.is_empty() {
                        out.push(std::mem::take(&mut cur));
                    }
                    continue;
                }
            }
            cur.push(ch);
        } else if ch.is_whitespace() {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
        } else {
            cur.push(ch);
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn extract_target_prefix_from_dep_info(rel: &Path, text: &str) -> Option<String> {
    let parent_rel = rel.parent()?;
    let parent_slash = parent_rel.to_string_lossy().replace('\\', "/");
    let markers = [
        format!("/{parent_slash}/"),
        format!("\\{}\\", parent_slash.replace('/', "\\")),
    ];
    for token in split_dep_info_escaped_tokens(text) {
        let trimmed = token.trim_end_matches(':');
        for marker in &markers {
            if let Some(idx) = trimmed.find(marker.as_str()) {
                if idx > 0 {
                    return Some(trimmed[..idx].to_owned());
                }
            }
        }
    }
    None
}

fn is_cook_path_boundary(b: u8) -> bool {
    matches!(
        b,
        b'/' | b'\\'
            | b'"'
            | b'\''
            | b'\0'
            | b':'
            | b'\n'
            | b'\r'
            | b' '
            | b'\t'
            | b','
            | b']'
            | b'}'
            | b';'
    )
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            other => out.push(other),
        }
    }
    out
}

pub(super) fn rewrite_target_prefix_text(
    text: &str,
    packed_prefix: &str,
    dest_prefix: &str,
    syntax: CookRewriteSyntax,
) -> Option<String> {
    if packed_prefix.is_empty() || packed_prefix == dest_prefix {
        return None;
    }
    let (froms, to): (Vec<String>, String) = match syntax {
        CookRewriteSyntax::PlainText => (vec![packed_prefix.to_owned()], dest_prefix.to_owned()),
        CookRewriteSyntax::DepInfo => {
            let escaped_from = packed_prefix.replace(' ', "\\ ");
            let mut froms = vec![escaped_from.clone()];
            if escaped_from != packed_prefix {
                froms.push(packed_prefix.to_owned());
            }
            froms.sort_by_key(|a| std::cmp::Reverse(a.len()));
            (froms, dest_prefix.replace(' ', "\\ "))
        }
        CookRewriteSyntax::JsonString => {
            let escaped_from = json_escape(packed_prefix);
            let mut froms = vec![escaped_from.clone()];
            if escaped_from != packed_prefix {
                froms.push(packed_prefix.to_owned());
            }
            froms.sort_by_key(|a| std::cmp::Reverse(a.len()));
            (froms, json_escape(dest_prefix))
        }
    };

    let bytes = text.as_bytes();
    let mut out = String::new();
    let mut cursor = 0usize;
    let mut changed = false;
    while cursor < bytes.len() {
        let matched = froms.iter().find_map(|from| {
            let fb = from.as_bytes();
            let end = cursor + fb.len();
            let boundary = bytes.get(end).is_none_or(|&b| is_cook_path_boundary(b));
            (end <= bytes.len() && &bytes[cursor..end] == fb && boundary).then_some(fb.len())
        });
        if let Some(len) = matched {
            if !changed {
                out.reserve(text.len());
                out.push_str(&text[..cursor]);
                changed = true;
            }
            out.push_str(&to);
            cursor += len;
        } else {
            let ch_len = text[cursor..].chars().next().map_or(1, char::len_utf8);
            if changed {
                out.push_str(&text[cursor..cursor + ch_len]);
            }
            cursor += ch_len;
        }
    }
    changed.then_some(out)
}

pub(super) fn ensure_real_dir_or_create(dir: &Path) -> io::Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(meta) if meta.file_type().is_symlink() => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("refusing symlink directory {}", dir.display()),
        )),
        Ok(meta) if !meta.file_type().is_dir() => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("expected directory at {}", dir.display()),
        )),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => fs::create_dir_all(dir),
        Err(err) => Err(err),
    }
}

pub(super) fn ensure_safe_dest_ancestors(dest_root: &Path, target_dir: &Path) -> io::Result<()> {
    let Ok(rel) = target_dir.strip_prefix(dest_root) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "destination {} escapes root {}",
                target_dir.display(),
                dest_root.display()
            ),
        ));
    };
    let mut cur = dest_root.to_path_buf();
    for component in rel.components() {
        match component {
            Component::Normal(part) => {
                cur.push(part);
                match fs::symlink_metadata(&cur) {
                    Ok(meta) if meta.file_type().is_symlink() => {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            format!(
                                "refusing symlink ancestor {} inside {}",
                                cur.display(),
                                dest_root.display()
                            ),
                        ));
                    }
                    Ok(meta) if !meta.file_type().is_dir() => {
                        return Err(io::Error::new(
                            io::ErrorKind::AlreadyExists,
                            format!("expected directory ancestor at {}", cur.display()),
                        ));
                    }
                    Ok(_) => {}
                    Err(err) if err.kind() == io::ErrorKind::NotFound => break,
                    Err(err) => return Err(err),
                }
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("unsafe destination path {}", target_dir.display()),
                ));
            }
        }
    }
    Ok(())
}

pub(super) fn is_dangling_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
        && fs::metadata(path).is_err()
}

pub(super) fn is_safe_relative_symlink(
    link_path: &Path,
    link_target: &Path,
    bound_lex: &Path,
) -> bool {
    if link_target.is_absolute() || link_target.as_os_str().is_empty() {
        return false;
    }
    let Some(parent) = link_path.parent() else {
        return false;
    };
    lexical_normalize(&parent.join(link_target)).starts_with(bound_lex)
}

#[cfg(test)]
mod adversarial_tests {
    use super::*;
    use crate::cache_lib::artifact_lease::{delete_artifact, DeleteOutcome, KeepReason, Recheck};
    use crate::cache_lib::cook_archive::{extract_skip_existing, pack_cook_archive_at_level};
    use kernal_api::fs::TemporaryDirectory as TempDir;

    #[test]
    fn adv3_09_classic_fingerprint_json_and_nested_target_rewrite_no_double_rewrite() {
        assert_eq!(
            classify_rewritable_path(Path::new("debug/.fingerprint/foo-123/lib-foo.json")),
            Some(CookRewriteSyntax::JsonString)
        );
        assert_eq!(
            classify_rewritable_path(Path::new("debug/build/foo/123/fingerprint/lib-foo.json")),
            Some(CookRewriteSyntax::JsonString)
        );
        let input = "/ws/target/debug/out/a.rs /ws/target-custom/src/lib.rs";
        let out = rewrite_target_prefix_text(
            input,
            "/ws/target",
            "/ws/target/lint-targets/clippy",
            CookRewriteSyntax::PlainText,
        )
        .expect("should rewrite");
        assert_eq!(
            out,
            "/ws/target/lint-targets/clippy/debug/out/a.rs /ws/target-custom/src/lib.rs"
        );
        let json_in = r#"{"out":"/ws/target/debug/out/h.rs"}"#;
        let json_out = rewrite_target_prefix_text(
            json_in,
            "/ws/target",
            r#"C:\new "dir"\target"#,
            CookRewriteSyntax::JsonString,
        )
        .expect("json rewrite");
        let parsed: serde_json::Value =
            serde_json::from_str(&json_out).expect("rewritten json must remain valid JSON");
        assert_eq!(
            parsed["out"].as_str(),
            Some(r#"C:\new "dir"\target/debug/out/h.rs"#)
        );
    }

    #[cfg(unix)]
    #[test]
    fn adv3_10_extract_skip_existing_never_follows_dangling_symlink_outside_dest() {
        let tmp = TempDir::new().unwrap();
        let src_dir = tmp.path().join("src/debug");
        fs::create_dir_all(&src_dir).unwrap();
        fs::write(src_dir.join("payload.txt"), b"ARCHIVE_DATA").unwrap();
        let cook_dir = tmp.path().join("cook");
        let packed = pack_cook_archive_at_level(&src_dir, &cook_dir, 1).unwrap();

        let outside = tmp.path().join("outside-secret.txt");
        let dest = tmp.path().join("dest");
        fs::create_dir_all(dest.join("debug")).unwrap();
        std::os::unix::fs::symlink(&outside, dest.join("debug/payload.txt")).unwrap();

        let report = extract_skip_existing(&packed.path, &dest).unwrap();
        assert_eq!(report.files_written, 1);
        assert!(
            !outside.exists(),
            "dangling symlink MUST NOT allow writes outside dest_root"
        );
        assert_eq!(
            fs::read(dest.join("debug/payload.txt")).unwrap(),
            b"ARCHIVE_DATA"
        );
    }

    #[test]
    fn adv3_04_verified_unpacked_base_holds_artifact_lease_blocking_gc_delete() {
        let tmp = TempDir::new().unwrap();
        let src_dir = tmp.path().join("src/debug");
        fs::create_dir_all(&src_dir).unwrap();
        fs::write(src_dir.join("unit.rlib"), b"RLIB").unwrap();
        let cook_dir = tmp.path().join("cook");
        let packed = pack_cook_archive_at_level(&src_dir, &cook_dir, 1).unwrap();

        let archive = CookArchivePath::new(&packed.path);
        let cache = CookCacheDir::new(&cook_dir);
        let base =
            match VerifiedUnpackedBase::acquire_and_prepare(&archive, &cache, &packed.sha256, true)
                .unwrap()
            {
                VerifiedUnpackedOutcome::Ready(b) => b,
                VerifiedUnpackedOutcome::ShaMismatch => panic!("expected verified match"),
            };

        let outcome = delete_artifact(base.dir(), |_| Ok(Recheck::Delete(())));
        assert_eq!(outcome, DeleteOutcome::Kept(KeepReason::InUse));
        assert!(base.dir().is_dir());

        let dest = WritableTargetDir::new(tmp.path().join("dest-target"));
        let report = hydrate_from_verified_base(&base, &dest).unwrap();
        assert_eq!(report.files_written, 1);
        assert!(dest.as_path().join("debug/unit.rlib").is_file());
    }

    #[test]
    fn adv3_14_extract_falls_back_to_tar_header_mtime_when_pax_absent() {
        let tmp = TempDir::new().unwrap();
        let archive_path = tmp.path().join("no-pax.tar.zst");
        {
            let file = File::create(&archive_path).unwrap();
            let mut enc = kernal_api::archive::streaming::ZstdEncoder::new(file, 1).unwrap();
            let mut tar = kernal_api::archive::streaming::TarBuilder::new(&mut enc);
            let mut header = kernal_api::archive::streaming::TarHeader::new_gnu();
            header.set_size(4);
            header.set_mode(0o644);
            header.set_mtime(1_700_000_555);
            header.set_cksum();
            tar.append_data(&mut header, "debug/no-pax.txt", &b"DATA"[..])
                .unwrap();
            tar.finish().unwrap();
            drop(tar);
            enc.finish().unwrap();
        }
        let dest = tmp.path().join("dest");
        let report = extract_skip_existing(&archive_path, &dest).unwrap();
        assert_eq!(report.files_written, 1);
        let got = fs::metadata(dest.join("debug/no-pax.txt"))
            .unwrap()
            .modified()
            .unwrap();
        assert_eq!(
            got,
            std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_555)
        );
    }
}
