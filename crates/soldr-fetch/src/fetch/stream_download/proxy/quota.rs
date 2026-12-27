//! Tier quota maintenance and the cross-process lock shared with readers.

use std::fs::{self, File};
use std::io;
use std::path::Path;
use std::sync::Arc;

use crate::fetch::extract_cache;

use super::{policy, store};

fn lock_file(dir: &Path) -> io::Result<File> {
    fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join("quota.lock"))
}

/// Advisory lock handle that unlocks explicitly on drop so concurrent
/// `fork()`-before-`exec()` subprocess spawns never retain the `flock` past
/// drop (soldr#4550).
#[derive(Debug)]
pub struct QuotaLease(File);

impl Drop for QuotaLease {
    fn drop(&mut self) {
        let _ = kernal_api::fs_unlock(&self.0);
    }
}

pub async fn lease(dir: &Path) -> io::Result<QuotaLease> {
    let file = lock_file(dir)?;
    if kernal_api::fs_try_lock_shared(&file).is_ok() {
        return Ok(QuotaLease(file));
    }
    kernal_api::rt::tokio::task::spawn_blocking(move || lock_shared(file)).await?
}

fn lock_shared(file: File) -> io::Result<QuotaLease> {
    kernal_api::fs_lock_shared(&file)?;
    Ok(QuotaLease(file))
}

pub(in crate::fetch) fn lease_blocking(dir: &Path) -> io::Result<QuotaLease> {
    lock_shared(lock_file(dir)?)
}

pub(in crate::fetch) fn try_exclusive(dir: &Path) -> io::Result<Option<QuotaLease>> {
    try_exclusive_file(lock_file(dir)?)
}

pub(in crate::fetch) fn try_exclusive_file(file: File) -> io::Result<Option<QuotaLease>> {
    match kernal_api::fs_try_lock_exclusive(&file) {
        Ok(()) => Ok(Some(QuotaLease(file))),
        Err(error)
            if error.kind() == io::ErrorKind::WouldBlock
                || kernal_api::fs_is_lock_conflict(&error) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

pub fn warn_overage(tier: &str, bytes: u64, max_bytes: u64) {
    if bytes > max_bytes {
        eprintln!("soldr proxy WARN: tier {tier} cache size {bytes} bytes exceeds quota of {max_bytes} bytes");
    }
}

pub fn gc(root: &Path, quotas: &policy::Quotas) -> io::Result<store::GcReport> {
    let mut total = store::GcReport::default();
    for (tier, &max_bytes) in &quotas.tiers {
        let dir = policy::tier_store(root, Some(tier));
        if !dir.is_dir() {
            continue;
        }
        let report = store::gc_tier(&dir, tier, max_bytes, true)?;
        total.evicted.extend(report.evicted);
        total.freed_bytes += report.freed_bytes;
        total.kept_bytes += report.kept_bytes;
        total.busy |= report.busy;
    }
    if let (Some(max_bytes), Some(root)) = (
        quotas.tree_max_bytes,
        extract_cache::root(root.join("trees")),
    ) {
        let report = extract_cache::gc(&root, max_bytes)?;
        total.evicted.extend(report.evicted);
        total.freed_bytes += report.freed_bytes;
        total.kept_bytes += report.kept_bytes;
        total.busy |= report.busy;
    }
    Ok(total)
}

pub(super) fn maybe_spawn_sweep(
    sweep: &mut Option<kernal_api::rt::tokio::task::JoinHandle<()>>,
    inner: &Arc<super::Inner>,
) {
    if sweep
        .as_ref()
        .is_none_or(kernal_api::rt::tokio::task::JoinHandle::is_finished)
    {
        let inner = Arc::clone(inner);
        *sweep = Some(kernal_api::rt::tokio::task::spawn_blocking(move || {
            if let Err(error) = gc(&inner.store, &inner.routes.quotas) {
                eprintln!("soldr proxy WARN: quota GC failed: {error}");
            }
        }));
    }
}

pub(super) async fn join_sweep(
    sweep: Option<kernal_api::rt::tokio::task::JoinHandle<()>>,
) -> io::Result<()> {
    let Some(handle) = sweep else {
        return Ok(());
    };
    kernal_api::rt::tokio::time::timeout(soldr_platform::durability::FLUSH_BUDGET, handle)
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "proxy quota GC drain timed out"))?
        .map_err(io::Error::other)
}
