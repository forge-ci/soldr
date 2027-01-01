//! Helpers for materializing multicall shim names from the main `soldr`
//! binary.
//!
//! Issue #1302 removes tiny sidecar shim executables from release
//! archives. Installers now create hardlinks to `soldr` under the desired
//! argv[0] name, falling back to byte-for-byte copies when hardlinks are
//! unavailable.

use crate::core::{LinkMode, SoldrError};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub(crate) const LINK_MODE_HARDLINK: LinkMode = LinkMode::Hardlink;
pub(crate) const LINK_MODE_COPY: LinkMode = LinkMode::Copy;
/// A copy-on-write clone (FICLONE, clonefile): its own inode and no second
/// copy of the data on disk, for source and target on one filesystem but not
/// one mount (a bind mount, an overlay), where a hardlink fails with EXDEV.
pub(crate) const LINK_MODE_REFLINK: LinkMode = LinkMode::Reflink;
pub(crate) const LINK_MODE_HARDLINK_OR_COPY: LinkMode = LinkMode::HardlinkOrCopy;
/// Reported for position-dependent sources (#1908), which get a
/// `#!/bin/sh` trampoline rather than a hardlink. Distinct from the others
/// so the slower path is visible in diagnostics instead of silently
/// masquerading as a hardlink.
pub(crate) const LINK_MODE_TRAMPOLINE: LinkMode = LinkMode::Trampoline;
/// A multicall shim that cannot be hard linked or reflinked. The kernel
/// follows it and keeps the shim's own path as argv[0].
pub(crate) const LINK_MODE_SYMLINK: LinkMode = LinkMode::Symlink;
const MATERIALIZATION_MEMO_VERSION: u32 = 1;

/// Stable file identity for the materialization memo. Owned by the
/// platform crate: Unix fills the dev/ino/ctime members, Windows the
/// volume-serial/file-index/creation-time members, so this type is
/// neutral and serializable.
type FileStamp = crate::platform::fs::identity::FileIdentity;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct MaterializationMemo {
    version: u32,
    source_path: String,
    source: FileStamp,
    target: FileStamp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MaterializeResult {
    pub created: bool,
    pub link_mode: LinkMode,
}

/// Resolve the source `soldr` binary that should be used for installed
/// multicall shims. When self-relocation is active, prefer the original
/// executable path so long-lived shims do not point at a GC-managed runtime
/// copy.
pub(crate) fn soldr_binary_source() -> Result<PathBuf, SoldrError> {
    if let Some(original) = crate::core::EnvKey::SoldrOriginalExe.get_os() {
        let path = PathBuf::from(original);
        if path.is_file() {
            return Ok(path);
        }
    }
    std::env::current_exe().map_err(SoldrError::from)
}

/// Refuse to copy `source` to a location where it cannot load its libraries
/// (soldr#3403). A binary that names its bundled libraries relative to itself
/// (`$ORIGIN` / `@loader_path`) aborts in the loader when copied elsewhere,
/// before `main` and before any logging. Shims dodge that with a trampoline;
/// the broker's stable image is a byte-for-byte copy, so it must not silently
/// become a binary that cannot start.
/// [`soldr_core::self_relocate::exe_has_loader_path_reference`], remembered per
/// image content (soldr#3831).
///
/// The check parses the whole binary, which for a debug build is a 150 MB read
/// on every fresh soldr root -- the dominant cost of a cold broker route on CI.
/// The verdict depends only on the bytes, so it is keyed on the image's blake3,
/// which the machine-scoped image-hash memo already serves without a read. Any
/// memo failure falls back to the direct check.
pub(crate) fn has_loader_path_reference(source: &Path) -> bool {
    let dir = crate::daemon::image_hash::machine_scoped_cache_dir(&std::env::temp_dir());
    let Ok(digest) = crate::daemon::image_hash::cached_blake3_hex(&dir, source) else {
        return soldr_core::self_relocate::exe_has_loader_path_reference(source);
    };
    let entry = dir.join(format!("{digest}.loader-path"));
    match std::fs::read(&entry).as_deref() {
        Ok(b"1") => return true,
        Ok(b"0") => return false,
        _ => {}
    }
    let verdict = soldr_core::self_relocate::exe_has_loader_path_reference(source);
    let temporary = entry.with_extension(format!("loader-path.{}", std::process::id()));
    if std::fs::write(&temporary, if verdict { b"1" } else { b"0" }).is_ok()
        && std::fs::rename(&temporary, &entry).is_err()
    {
        let _ = std::fs::remove_file(&temporary);
    }
    verdict
}

pub(crate) fn require_relocatable(source: &Path, destination_role: &str) -> Result<(), String> {
    if has_loader_path_reference(source) {
        return Err(format!(
            "{} names its shared libraries relative to its own location ($ORIGIN or \
             @loader_path), so a copy staged as {destination_role} could not load them. This \
             happens when a source build was repaired with bundled libraries (for example \
             `pip install .` on a host with a system liblzma). Build with the libraries linked \
             statically, or run the installed release binary (soldr#3403).",
            source.display()
        ));
    }
    Ok(())
}

/// Point `target` at `source` with a `#!/bin/sh` trampoline instead of a
/// hardlink, for sources that only run from their own directory (#1908).
///
/// The trampoline forwards `"$@"` untouched and passes its own `$0` in the
/// environment, which [`crate::multicall::apply_shim_argv0_override`] restores
/// to argv[0]. That is what makes it equivalent to the hardlinked alias — the
/// earlier `exec <soldr> <stem> "$@"` form was not, and shifted every argument
/// right by one (soldr#1934). Because the identity no longer appears in the
/// script, the body does not depend on the target at all.
///
/// Compares against [`crate::shim_dir::trampoline_shim_body`] rather than
/// byte-comparing to `source`: comparing a small script to a Mach-O always
/// differs, which would republish the shim on every invocation and defeat
/// the #1831 memo fast path.
fn materialize_trampoline(source: &Path, target: &Path) -> Result<MaterializeResult, SoldrError> {
    let want = crate::shim_dir::trampoline_shim_body(source);
    if !is_symlink(target) {
        if let Ok(existing) = std::fs::read_to_string(target) {
            if existing == want {
                return Ok(MaterializeResult {
                    created: false,
                    link_mode: LINK_MODE_TRAMPOLINE,
                });
            }
        }
    }
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).map_err(SoldrError::Io)?;
    }
    // Replacing a running shim in place can hit ETXTBSY, and a partially
    // written trampoline is worse than none: write beside it and rename,
    // which is atomic and leaves no window where the shim is truncated.
    let tmp = tmp_path_for(target);
    let _ = std::fs::remove_file(&tmp);
    crate::shim_dir::write_trampoline_shim(&tmp, source)?;
    std::fs::rename(&tmp, target).map_err(SoldrError::Io)?;
    Ok(MaterializeResult {
        created: true,
        link_mode: LINK_MODE_TRAMPOLINE,
    })
}

fn host_os() -> crate::platform::host::facts::HostOs {
    crate::platform::host::facts::os()
}

/// True when `source` only runs from its own directory (#1908, #3403).
fn is_position_dependent(source: &Path) -> bool {
    soldr_core::self_relocate::exe_depends_on_bundled_wheel_libs(source)
        || has_loader_path_reference(source)
}

/// True when `target` is a symlink to `source` and `source` still exists.
fn links_to(target: &Path, source: &Path) -> bool {
    source.is_file() && std::fs::read_link(target).is_ok_and(|link| link == source)
}

/// Point the shim `target` at `source` without a shell in between (soldr#5287):
/// `dash` drops environment names such as `CARGO_BIN_EXE_my-bin`.
///
/// A link to a moved or deleted binary does not match and is replaced.
fn materialize_symlink(
    ops: &dyn LinkOps,
    source: &Path,
    target: &Path,
) -> Result<MaterializeResult, SoldrError> {
    let result = |created| MaterializeResult {
        created,
        link_mode: LINK_MODE_SYMLINK,
    };
    if links_to(target, source) {
        return Ok(result(false));
    }
    let link = source
        .to_str()
        .filter(|_| source.is_file())
        .ok_or_else(|| SoldrError::Other(format!("cannot link a shim to {}", source.display())))?;
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).map_err(SoldrError::Io)?;
    }
    let tmp = tmp_path_for(target);
    let _ = std::fs::remove_file(&tmp);
    ops.symlink(link, &tmp).map_err(SoldrError::Io)?;
    std::fs::rename(&tmp, target).map_err(SoldrError::Io)?;
    Ok(result(true))
}

/// The last two steps for a shim that cannot be hard linked or reflinked: a
/// symlink, or where the filesystem has none (exFAT, some SMB mounts) a copy
/// at `tmp` for the caller to publish.
fn symlink_or_copy(
    ops: &dyn LinkOps,
    source: &Path,
    tmp: &Path,
    target: &Path,
) -> Result<Option<MaterializeResult>, SoldrError> {
    let _ = std::fs::remove_file(tmp);
    if let Ok(linked) = materialize_symlink(ops, source, target) {
        return Ok(Some(linked));
    }
    {
        let _write = crate::core::spawn_exclusion::write_exclusive();
        ops.copy(source, tmp).map_err(SoldrError::Io)?;
    }
    Ok(None)
}

/// True when `target` is already an up-to-date POSIX trampoline pointing at
/// `source`. Checks byte length before reading so a large hardlinked binary
/// is rejected with one `stat` call.
pub(crate) fn trampoline_matches(target: &Path, source: &Path) -> bool {
    if is_symlink(target) {
        return false;
    }
    let resolved = std::fs::canonicalize(source).ok();
    let source = resolved.as_deref().unwrap_or(source);
    let want = crate::shim_dir::trampoline_shim_body(source);
    let Ok(meta) = std::fs::metadata(target) else {
        return false;
    };
    if meta.len() != want.len() as u64 {
        return false;
    }
    std::fs::read_to_string(target).is_ok_and(|existing| existing == want)
}

/// True when `target` already satisfies a multicall shim for `source`, either
/// as a matching executable (hardlink/reflink/copy) or — on Unix — as a
/// matching `#!/bin/sh` trampoline.
pub(crate) fn shim_matches(target: &Path, source: &Path) -> Result<bool, SoldrError> {
    let resolved = std::fs::canonicalize(source).ok();
    let real = resolved.as_deref().unwrap_or(source);
    if links_to(target, real) {
        return Ok(true);
    }
    // A script shim is only current where `materialize_symlink` cannot serve.
    if host_os() == crate::platform::host::facts::HostOs::MacOs
        && is_position_dependent(real)
        && trampoline_matches(target, real)
    {
        return Ok(true);
    }
    executable_matches(target, source)
}

/// The three ways to put `source`'s bytes at `tmp`, cheapest first. A trait so
/// the order and the fallbacks are testable without a filesystem that has the
/// capabilities (gh-runner#1235).
pub(crate) trait LinkOps {
    fn hard_link(&self, source: &Path, tmp: &Path) -> std::io::Result<()>;
    fn reflink(&self, source: &Path, tmp: &Path) -> std::io::Result<()>;
    fn copy(&self, source: &Path, tmp: &Path) -> std::io::Result<()>;
    fn symlink(&self, source: &str, link: &Path) -> std::io::Result<()> {
        crate::platform::fs::links::create(source, link, false)
    }
}

pub(crate) struct StdLinkOps;

impl LinkOps for StdLinkOps {
    fn hard_link(&self, source: &Path, tmp: &Path) -> std::io::Result<()> {
        std::fs::hard_link(source, tmp)
    }
    fn reflink(&self, source: &Path, tmp: &Path) -> std::io::Result<()> {
        crate::platform::fs::reflink::reflink_file(source, tmp)
    }
    fn copy(&self, source: &Path, tmp: &Path) -> std::io::Result<()> {
        std::fs::copy(source, tmp).map(|_| ())
    }
}

/// Hardlink when the filesystem allows it, else a reflink, else a byte copy.
/// A failed reflink may leave a partial `tmp`; it is removed before the copy.
pub(crate) fn place_file(
    ops: &dyn LinkOps,
    source: &Path,
    tmp: &Path,
) -> Result<LinkMode, SoldrError> {
    if let Some(mode) = place_file_zero_copy(ops, source, tmp) {
        return Ok(mode);
    }
    let _ = std::fs::remove_file(tmp);
    {
        let _write = crate::core::spawn_exclusion::write_exclusive();
        ops.copy(source, tmp).map_err(SoldrError::Io)?;
    }
    Ok(LINK_MODE_COPY)
}

/// Zero-copy placement only: hardlink first, then reflink, returning `None`
/// when both fail (e.g. `EXDEV` across filesystems/mounts).
fn place_file_zero_copy(ops: &dyn LinkOps, source: &Path, tmp: &Path) -> Option<LinkMode> {
    if ops.hard_link(source, tmp).is_ok() {
        return Some(LINK_MODE_HARDLINK);
    }
    if ops.reflink(source, tmp).is_ok() {
        return Some(LINK_MODE_REFLINK);
    }
    None
}

/// Install a standalone executable binary at `target` from `source`
/// (hardlink, then reflink, then byte copy; a script only for a loader-path
/// binary, which cannot be relocated), unlike
/// [`materialize_multicall_shim`], soldr#5123, soldr#5135).
/// Returns `created=false` when the existing target already has identical bytes.
pub(crate) fn install_standalone_binary(
    source: &Path,
    target: &Path,
) -> Result<MaterializeResult, SoldrError> {
    materialize_executable_inner(&StdLinkOps, source, target, false)
}

/// Install a multicall `soldr` shim at `target` pointing to `source`.
///
/// Prefers hardlink then reflink for zero startup overhead. On Unix, when both
/// fail (for example `EXDEV` between `$RUNNER_TEMP` and an overlayfs cache),
/// writes a symlink instead of byte-copying the multi-hundred-MiB `soldr`
/// binary (soldr#5123). Never a shell script (soldr#5287).
pub(crate) fn materialize_multicall_shim(
    source: &Path,
    target: &Path,
) -> Result<MaterializeResult, SoldrError> {
    materialize_multicall_shim_with_ops(&StdLinkOps, source, target)
}

pub(crate) fn materialize_multicall_shim_with_ops(
    ops: &dyn LinkOps,
    source: &Path,
    target: &Path,
) -> Result<MaterializeResult, SoldrError> {
    materialize_executable_inner(ops, source, target, true)
}

#[expect(clippy::too_many_lines, reason = "baseline, zackees/ci.yml#229")]
fn materialize_executable_inner(
    ops: &dyn LinkOps,
    source: &Path,
    target: &Path,
    multicall: bool,
) -> Result<MaterializeResult, SoldrError> {
    // A symlinked source must be resolved first: `uv tool install` puts
    // `~/.local/bin/soldr` on PATH as a symlink, and on macOS `current_exe()`
    // returns it unresolved. A hard link of the symlink is itself a symlink to
    // `.../soldr`, so an alias such as `soldr-daemon` canonicalizes back to
    // the name `soldr` and starts as the plain CLI instead of the daemon.
    let resolved = std::fs::canonicalize(source).ok();
    let source = resolved.as_deref().unwrap_or(source);
    // #1908: a position-dependent binary cannot be hardlinked or copied
    // anywhere -- it names its libraries relative to its own location, so
    // dyld aborts the copy at exec, before main and before any logging.
    //
    // The guard lives *here*, in the one function every shim writer calls,
    // rather than at each call site. #1856 fixed the two writers known at
    // the time and #1908 was the writers it missed -- including one that
    // overwrote a correct trampoline with a hardlink, so the same path
    // could look right and then break. An opt-in guard makes every new
    // writer a fresh chance to reintroduce the bug; this makes the safe
    // behaviour the default; the verdict is memoized per image content.
    let multicall_link = multicall && host_os() != crate::platform::host::facts::HostOs::Windows;
    let position_dependent = if multicall_link {
        is_position_dependent(source)
    } else {
        has_loader_path_reference(source)
    };
    if position_dependent {
        // Linux resolves `$ORIGIN` from the real file, so a link works. macOS
        // keeps the script: its `/bin/sh` is bash, which passes every name on.
        return if multicall_link && host_os() == crate::platform::host::facts::HostOs::Linux {
            materialize_symlink(ops, source, target)
        } else {
            materialize_trampoline(source, target)
        };
    }
    if multicall_link && links_to(target, source) {
        return materialize_symlink(ops, source, target);
    }
    // Regression for #1831: these shims are large copies on installations
    // where the Soldr binary and cache live on different volumes. Rehashing
    // both files for every cargo invocation made a no-op build reread
    // hundreds of MiB before Cargo could start.
    if !is_symlink(target) && materialization_memo_matches(source, target) {
        return Ok(MaterializeResult {
            created: false,
            link_mode: LINK_MODE_HARDLINK_OR_COPY,
        });
    }
    let verified_snapshot = materialization_memo(source, target);
    if executable_matches(target, source)? {
        if let Some(verified) = verified_snapshot.as_ref() {
            write_materialization_memo_if_unchanged(
                source,
                target,
                &verified.source,
                Some(&verified.target),
            );
        }
        return Ok(MaterializeResult {
            created: false,
            link_mode: LINK_MODE_HARDLINK_OR_COPY,
        });
    }

    let source_meta = std::fs::metadata(source).map_err(SoldrError::Io)?;
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).map_err(SoldrError::Io)?;
    }

    sweep_dead_temporaries(target, std::time::SystemTime::now());
    let tmp = tmp_path_for(target);
    let _ = std::fs::remove_file(&tmp);
    let link_mode = if multicall_link {
        match place_file_zero_copy(ops, source, &tmp) {
            Some(mode) => mode,
            None => match symlink_or_copy(ops, source, &tmp, target)? {
                Some(linked) => return Ok(linked),
                None => LINK_MODE_COPY,
            },
        }
    } else {
        place_file(ops, source, &tmp)?
    };

    // The platform applies publish permissions: fixed 0o755 where exec
    // bits exist, the source's permissions where they don't.
    crate::platform::fs::permissions::make_executable_from(&tmp, &source_meta.permissions())
        .map_err(SoldrError::Io)?;

    if link_mode != LINK_MODE_HARDLINK {
        if let Ok(mtime) = source_meta.modified() {
            let _write = crate::core::spawn_exclusion::write_exclusive();
            std::fs::File::options()
                .write(true)
                .open(&tmp)
                .and_then(|f| f.set_modified(mtime))
                .map_err(SoldrError::Io)?;
        }
    }

    // Concurrent first-use materialization can put several writers here.
    // Publish first so identical winners are normally observed without being
    // removed. For stale targets on Windows (where rename does not replace),
    // remove and retry; bounded rechecks tolerate another writer publishing or
    // removing an identical target between any two filesystem operations.
    const PUBLISH_ATTEMPTS: usize = 20;
    let mut last_error = None;
    for attempt in 0..PUBLISH_ATTEMPTS {
        match std::fs::rename(&tmp, target) {
            Ok(()) => {
                // POSIX rename does nothing, and succeeds, when both names are
                // one inode: another writer published the same source first.
                let _ = std::fs::remove_file(&tmp);
                // Re-verify after publication before memoizing. This is
                // intentionally a cold-path hash for cross-volume copies:
                // it closes the source/target mutation window, while every
                // subsequent unchanged call takes the metadata-only memo.
                let verified_snapshot = materialization_memo(source, target);
                if executable_matches(target, source).unwrap_or(false) {
                    if let Some(verified) = verified_snapshot.as_ref() {
                        write_materialization_memo_if_unchanged(
                            source,
                            target,
                            &verified.source,
                            Some(&verified.target),
                        );
                    }
                }
                return Ok(MaterializeResult {
                    created: true,
                    link_mode,
                });
            }
            Err(err) => last_error = Some(err),
        }

        let verified_snapshot = materialization_memo(source, target);
        if executable_matches(target, source).unwrap_or(false) {
            let _ = std::fs::remove_file(&tmp);
            if let Some(verified) = verified_snapshot.as_ref() {
                write_materialization_memo_if_unchanged(
                    source,
                    target,
                    &verified.source,
                    Some(&verified.target),
                );
            }
            return Ok(MaterializeResult {
                created: false,
                link_mode: LINK_MODE_HARDLINK_OR_COPY,
            });
        }

        match swap_stale_target(&tmp, target) {
            Ok(()) => {
                let _ = std::fs::remove_file(&tmp);
                let verified_snapshot = materialization_memo(source, target);
                if executable_matches(target, source).unwrap_or(false) {
                    if let Some(verified) = verified_snapshot.as_ref() {
                        write_materialization_memo_if_unchanged(
                            source,
                            target,
                            &verified.source,
                            Some(&verified.target),
                        );
                    }
                }
                return Ok(MaterializeResult {
                    created: true,
                    link_mode,
                });
            }
            Err(err) => {
                if err.kind() != std::io::ErrorKind::NotFound {
                    last_error = Some(err);
                }
            }
        }
        if attempt + 1 < PUBLISH_ATTEMPTS {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    let verified_snapshot = materialization_memo(source, target);
    if executable_matches(target, source).unwrap_or(false) {
        let _ = std::fs::remove_file(&tmp);
        if let Some(verified) = verified_snapshot.as_ref() {
            write_materialization_memo_if_unchanged(
                source,
                target,
                &verified.source,
                Some(&verified.target),
            );
        }
        return Ok(MaterializeResult {
            created: false,
            link_mode: LINK_MODE_HARDLINK_OR_COPY,
        });
    }
    let _ = std::fs::remove_file(&tmp);
    Err(SoldrError::Io(last_error.unwrap_or_else(|| {
        std::io::Error::other(format!(
            "failed to publish executable shim {}",
            target.display()
        ))
    })))
}

/// Swap `tmp` into `target`, displacing a stale shim that cannot simply be
/// overwritten.
///
/// The previous behaviour deleted the target and let the next loop iteration
/// retry the rename, which left the shim path absent in between. A concurrent
/// build spawning `<shims>/rustc.exe` inside that window fails with a bare
/// "cannot find the path specified" and no compiler diagnostics, so
/// reinstalling `soldr` could break every build running at the time.
///
/// Renaming the stale file aside and immediately publishing narrows the gap to
/// two back-to-back renames, and works in the case that made `remove_file`
/// fail outright: Windows refuses to delete or overwrite a running executable
/// image but does allow renaming it. If publication still fails the stale file
/// is put back, so a failed attempt never leaves the shim missing.
///
/// The displaced file is deleted best-effort — it stays on disk while some
/// process still maps it, and is swept by a later materialization.
fn swap_stale_target(tmp: &Path, target: &Path) -> std::io::Result<()> {
    let aside = stale_path_for(target);
    let _ = std::fs::remove_file(&aside);
    match std::fs::rename(target, &aside) {
        Ok(()) => match std::fs::rename(tmp, target) {
            Ok(()) => {
                let _ = std::fs::remove_file(&aside);
                sweep_stale_siblings(target);
                Ok(())
            }
            Err(err) => {
                // Put the stale shim back rather than leaving a hole.
                let _ = std::fs::rename(&aside, target);
                Err(err)
            }
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => std::fs::rename(tmp, target),
        // The target could not be renamed aside. Fall back to the historical
        // delete so a same-volume stale file still gets replaced rather than
        // failing publication outright.
        Err(_) => {
            std::fs::remove_file(target)?;
            std::fs::rename(tmp, target)
        }
    }
}

/// Best-effort cleanup of displaced shims left behind by earlier publishes in
/// *this* process whose images were still mapped at the time.
///
/// Scoped to our own PID on purpose: another process may be mid-swap and still
/// need to rename its own displaced file back over the target, so deleting it
/// here would turn its recoverable failure into a missing shim.
fn sweep_stale_siblings(target: &Path) {
    let (Some(parent), Some(name)) = (target.parent(), target.file_name()) else {
        return;
    };
    let prefix = {
        let mut p = name.to_os_string();
        p.push(STALE_INFIX);
        p.push(format!("{}-", std::process::id()));
        p.to_string_lossy().into_owned()
    };
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_name().to_string_lossy().starts_with(&prefix) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// How long a dead publisher's temp name is left alone. Its pid can look dead
/// from another pid namespace while it is still publishing.
const DEAD_TEMPORARY_GRACE: std::time::Duration = std::time::Duration::from_secs(60 * 60);

/// Remove the temp names beside `target` whose publisher is gone (soldr#5977).
fn sweep_dead_temporaries(target: &Path, now: std::time::SystemTime) {
    let (Some(parent), Some(name)) = (target.parent(), target.file_name()) else {
        return;
    };
    let prefix = format!("{}.tmp.", name.to_string_lossy());
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let dead = file_name
            .to_str()
            .and_then(|name| name.strip_prefix(&prefix))
            .and_then(|rest| rest.split_once('-'))
            .and_then(|(pid, _)| pid.parse::<u32>().ok())
            .is_some_and(|pid| !crate::platform::process::inspect::is_alive(pid));
        if !dead {
            continue;
        }
        // Change time: linking sets it, while a hard link keeps the source's
        // modification time. Where it is unknown the name stays.
        let path = entry.path();
        let old = file_stamp(&path)
            .and_then(|stamp| u64::try_from(stamp.ctime?).ok())
            .is_some_and(|seconds| {
                let changed = std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds);
                now.duration_since(changed)
                    .is_ok_and(|age| age >= DEAD_TEMPORARY_GRACE)
            });
        if old {
            let _ = std::fs::remove_file(path);
        }
    }
}

const STALE_INFIX: &str = ".stale.";

fn stale_path_for(target: &Path) -> PathBuf {
    static STALE_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let sequence = STALE_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut path = target.as_os_str().to_os_string();
    path.push(STALE_INFIX);
    path.push(format!("{pid}-{nanos}-{sequence}"));
    PathBuf::from(path)
}

fn tmp_path_for(target: &Path) -> PathBuf {
    // Threads in one process can observe the same clock tick, especially on
    // macOS. A colliding fallback copy can otherwise truncate another
    // thread's hardlinked temp file (and therefore the source executable).
    static TMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let sequence = TMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let suffix = format!("tmp.{pid}-{nanos}-{sequence}");
    let mut path = target.as_os_str().to_os_string();
    path.push(".");
    path.push(suffix);
    PathBuf::from(path)
}

fn materialization_memo_path(target: &Path) -> PathBuf {
    let mut path = target.as_os_str().to_os_string();
    path.push(".materialized-v1.json");
    PathBuf::from(path)
}

fn file_stamp(path: &Path) -> Option<FileStamp> {
    crate::platform::fs::identity::file_identity(path)
}

fn materialization_memo(source: &Path, target: &Path) -> Option<MaterializationMemo> {
    Some(MaterializationMemo {
        version: MATERIALIZATION_MEMO_VERSION,
        source_path: source.as_os_str().to_string_lossy().into_owned(),
        source: file_stamp(source)?,
        target: file_stamp(target)?,
    })
}

fn materialization_memo_matches(source: &Path, target: &Path) -> bool {
    let path = materialization_memo_path(target);
    let Ok(raw) = std::fs::read(path) else {
        return false;
    };
    let Ok(saved) = serde_json::from_slice::<MaterializationMemo>(&raw) else {
        return false;
    };
    materialization_memo(source, target).is_some_and(|current| current == saved)
}

fn write_materialization_memo_if_unchanged(
    source: &Path,
    target: &Path,
    expected_source: &FileStamp,
    expected_target: Option<&FileStamp>,
) -> bool {
    let Some(memo) = materialization_memo(source, target) else {
        return false;
    };
    if &memo.source != expected_source
        || expected_target.is_some_and(|expected| &memo.target != expected)
    {
        return false;
    }
    let Ok(raw) = serde_json::to_vec(&memo) else {
        return false;
    };
    // This is a performance memo, not authoritative state. A partial or
    // racing write cannot produce a false match: parse failure falls back to
    // the content hash, while a complete memo is validated against both
    // files' current metadata before use.
    std::fs::write(materialization_memo_path(target), raw).is_ok()
}

/// True when `path` itself is a symlink (not followed).
fn is_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .is_ok_and(|meta| crate::platform::fs::links::is_link_or_reparse(&meta))
}

pub(crate) fn executable_matches(target: &Path, source: &Path) -> Result<bool, SoldrError> {
    // A symlinked target reads the same bytes but keeps its link's name
    // only until something canonicalizes it, so it never counts as current.
    if is_symlink(target) {
        return Ok(false);
    }
    let Ok(target_meta) = std::fs::metadata(target) else {
        return Ok(false);
    };
    let Ok(source_meta) = std::fs::metadata(source) else {
        return Ok(false);
    };
    if target_meta.len() != source_meta.len() {
        return Ok(false);
    }
    if crate::platform::fs::identity::same_file(target, source) {
        return Ok(true);
    }
    Ok(blake3_file(target)? == blake3_file(source)?)
}

fn blake3_file(path: &Path) -> Result<[u8; 32], SoldrError> {
    zccache::hash::hash_file(path)
        .map(|hash| *hash.as_bytes())
        .map_err(SoldrError::Io)
}

/// Alias for [`install_standalone_binary`] kept for existing test callers.
#[cfg(test)]
pub(crate) fn materialize_executable(
    source: &Path,
    target: &Path,
) -> Result<MaterializeResult, SoldrError> {
    install_standalone_binary(source, target)
}

#[cfg(test)]
#[path = "shim_materialize_tests.rs"]
mod tests;
