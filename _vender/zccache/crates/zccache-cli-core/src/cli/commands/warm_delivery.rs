//! Per-file delivery for `zccache warm` under `ZCCACHE_MODE` (#1683).

use std::path::Path;

/// Deliver one `zccache warm` payload per `ZCCACHE_MODE` (#1683).
///
/// `zccache warm` restores rustc outputs into a cargo `target/`, so it never
/// hardlinks in any mode (soldr#4382): reflink where the volume can clone
/// (COPY excepted), else an independent copy. `LINK` and
/// `REFLINK_OR_LINK_OR_COPY` take AUTO's reflink-else-copy ladder.
///
/// `now` is zccache's LRU recency stamp for the cache file, not a cargo
/// freshness signal. A hardlinked output carries it to the shared inode; an
/// independent output gets the cache file stamped directly, through
/// `mtime::touch_cache_object`, which (unlike a read-only handle on Windows) also works
/// on a read-only cache file.
///
/// [`MaterializationMode::tiers_for_shareable`]: crate::core::config::MaterializationMode::tiers_for_shareable
pub(crate) fn deliver_warm_file(
    src: &Path,
    dst: &Path,
    mode: crate::core::config::MaterializationMode,
    now: std::time::SystemTime,
) -> std::io::Result<()> {
    let parent = dst
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let tmp = tempfile::NamedTempFile::new_in(parent)?.into_temp_path();
    let tmp_path: &Path = tmp.as_ref();
    // Adv-2-01 / Adv-2-03 / Adv-2-11: stage into a sibling temp file using the
    // mode-aware cached reflink-or-copy helper so ext4 performs zero doomed
    // FICLONE syscalls, COPY uses kernel copy_file_range on non-CoW mounts,
    // and any ENOSPC or chmod/mtime failure cleans up without leaving a
    // partial or read-only destination in target/.
    mode.reflink_or_copy_file(src, tmp_path)?;
    let stamp = crate::core::mtime::FileTime::from_system_time(now);
    kernal_api::platform::fs::set_readonly(tmp_path, false)?;
    // The output carries the cache object's mtime (#1771 contract). The object
    // is stamped `now`, so every mode agrees.
    crate::core::mtime::stamp_mtime(tmp_path, stamp)?;
    kernal_api::platform::fs::replacement::replace_with_delete_fallback(tmp_path, dst)?;
    // Moved into `dst`; disarm TempPath cleanup.
    let _ = tmp.keep();
    let _ = crate::core::mtime::touch_cache_object(src, stamp);
    Ok(())
}

#[cfg(test)]
#[path = "tests/warm_delivery.rs"]
mod tests;
