use kernal_api::rt::tokio::fs::File;
use kernal_api::rt::tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWrite, AsyncWriteExt};
use kernal_api::rt::tokio::sync::Semaphore;
use std::future::Future;
use std::io;
use std::ops::Range;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::OnceLock;
use std::time::Duration;

use super::ranges::{archive_blocks, BLOCK_SIZE};
use super::ProxyStats;

/// Attempts per block before the stream gives up (soldr#4625). The response
/// headers are already committed when a later block is filled, so one
/// transient upstream failure would otherwise truncate the whole body.
pub const BLOCK_ATTEMPTS: usize = 3;

/// Maximum wait for another concurrent reader filling the same block across
/// up to `BLOCK_ATTEMPTS` attempts.
const FILL_PERMIT_TIMEOUT: Duration = Duration::from_secs(180);

struct Block {
    fill: Semaphore,
    file: OnceLock<kernal_api::fs::TemporaryFile>,
}

/// Fill one block into a fresh staging file, retrying transient failures.
/// `InvalidData` means the archive generation, range, or length changed
/// upstream; a retry cannot fix that, so it fails at once. Every failed
/// attempt drops its candidate tempfile immediately, logs its reason to stderr,
/// and updates `stats` when provided.
async fn fill_with_retry<F>(
    range: &Range<u64>,
    staging: &Path,
    stats: Option<&ProxyStats>,
    fetch: &mut impl FnMut(Range<u64>, File) -> F,
) -> io::Result<kernal_api::fs::TemporaryFile>
where
    F: Future<Output = io::Result<()>>,
{
    let expected_len = range.end - range.start;
    let mut attempt = 1;
    loop {
        let candidate = kernal_api::fs::TemporaryFile::new_in(staging)?;
        let file = File::from_std(candidate.reopen()?);
        let result = fetch(range.clone(), file).await;
        let error = match result {
            Ok(()) => {
                let actual_len = candidate.as_file().metadata()?.len();
                if actual_len == expected_len {
                    return Ok(candidate);
                }
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("incorrect block length (actual={actual_len} expected={expected_len})"),
                )
            }
            Err(error) => error,
        };
        // Drop and unlink the failed candidate before logging, retrying, or returning.
        drop(candidate);
        let retry = error.kind() != io::ErrorKind::InvalidData && attempt < BLOCK_ATTEMPTS;
        eprintln!(
            "soldr proxy: actions archive block {}-{} attempt {attempt}/{BLOCK_ATTEMPTS} failed (retry={retry}): {error}",
            range.start,
            range.end - 1,
        );
        if let Some(stats) = stats {
            if retry {
                stats
                    .actions_archive_block_retries
                    .fetch_add(1, Ordering::Relaxed);
            } else {
                stats
                    .actions_archive_block_failures
                    .fetch_add(1, Ordering::Relaxed);
            }
        }
        if !retry {
            return Err(error);
        }
        attempt += 1;
    }
}

pub struct AsyncArchive {
    size: u64,
    blocks: Vec<Block>,
}

impl AsyncArchive {
    pub fn new(size: u64) -> io::Result<Self> {
        if !(1..=4 << 30).contains(&size) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid archive size",
            ));
        }
        let blocks = (0..size.div_ceil(BLOCK_SIZE))
            .map(|_| Block {
                fill: Semaphore::new(1),
                file: OnceLock::new(),
            })
            .collect();
        Ok(Self { size, blocks })
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    pub async fn assemble(
        &self,
        staging: &Path,
    ) -> io::Result<Option<kernal_api::fs::TemporaryFile>> {
        let mut inputs = Vec::with_capacity(self.blocks.len());
        for block in &self.blocks {
            let Some(file) = block.file.get() else {
                return Ok(None);
            };
            inputs.push(File::from_std(file.reopen()?));
        }
        let staged = kernal_api::fs::TemporaryFile::new_in(staging)?;
        let mut output = File::from_std(staged.reopen()?);
        let mut remaining = self.size;
        for mut input in inputs {
            let expected = remaining.min(BLOCK_SIZE);
            if input.metadata().await?.len() != expected
                || kernal_api::rt::tokio::io::copy(&mut input, &mut output).await? != expected
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid staged archive block",
                ));
            }
            remaining -= expected;
        }
        output.flush().await?;
        Ok(Some(staged))
    }

    pub async fn prepare<F>(
        &self,
        requested: Range<u64>,
        staging: &Path,
        stats: Option<&ProxyStats>,
        mut fetch: impl FnMut(Range<u64>, File) -> F,
    ) -> io::Result<()>
    where
        F: Future<Output = io::Result<()>>,
    {
        let first = archive_blocks(self.size, requested)
            .and_then(|mut blocks| blocks.next())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid archive range"))?;
        self.open_block(first, staging, stats, &mut fetch).await?;
        Ok(())
    }

    async fn open_block<F>(
        &self,
        range: Range<u64>,
        staging: &Path,
        stats: Option<&ProxyStats>,
        fetch: &mut impl FnMut(Range<u64>, File) -> F,
    ) -> io::Result<File>
    where
        F: Future<Output = io::Result<()>>,
    {
        let block = &self.blocks[(range.start / BLOCK_SIZE) as usize];
        let _fill = kernal_api::rt::tokio::time::timeout(FILL_PERMIT_TIMEOUT, block.fill.acquire())
            .await?
            .map_err(io::Error::other)?;
        if block.file.get().is_none() {
            let candidate = fill_with_retry(&range, staging, stats, fetch).await?;
            block
                .file
                .set(candidate)
                .expect("block publication under its permit");
        }
        Ok(File::from_std(
            block.file.get().expect("block published").reopen()?,
        ))
    }

    pub async fn stream<F>(
        &self,
        requested: Range<u64>,
        staging: &Path,
        stats: Option<&ProxyStats>,
        mut fetch: impl FnMut(Range<u64>, File) -> F,
        output: &mut (impl AsyncWrite + Unpin),
    ) -> io::Result<()>
    where
        F: Future<Output = io::Result<()>>,
    {
        let ranges = archive_blocks(self.size, requested.clone())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid archive range"))?;
        for range in ranges {
            let mut file = self
                .open_block(range.clone(), staging, stats, &mut fetch)
                .await?;
            let start = requested.start.max(range.start);
            let len = requested.end.min(range.end) - start;
            file.seek(io::SeekFrom::Start(start - range.start)).await?;
            if kernal_api::rt::tokio::io::copy(&mut file.take(len), output).await? != len {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "short cached block",
                ));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    async fn fill_block(
        failures: &AtomicUsize,
        kind: io::ErrorKind,
        range: Range<u64>,
        mut file: File,
    ) -> io::Result<()> {
        // soldr#4625: the second block fails on its first attempt only.
        if range.start == BLOCK_SIZE && failures.fetch_add(1, Ordering::SeqCst) == 0 {
            file.write_all(&[1; 1024]).await?;
            return Err(io::Error::new(kind, "injected block failure"));
        }
        let len = (range.end - range.start) as usize;
        file.write_all(&vec![(range.start / BLOCK_SIZE) as u8; len])
            .await?;
        file.flush().await
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn transient_block_failure_is_retried_and_the_body_completes() {
        let staging = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let size = BLOCK_SIZE * 2 + 17;
        let archive = AsyncArchive::new(size).unwrap();
        let stats = ProxyStats::default();
        let failures = AtomicUsize::new(0);
        let mut output = Vec::new();
        archive
            .stream(
                0..size,
                staging.path(),
                Some(&stats),
                |range, file| fill_block(&failures, io::ErrorKind::ConnectionReset, range, file),
                &mut output,
            )
            .await
            .unwrap();
        assert_eq!(output.len() as u64, size);
        assert!(output[BLOCK_SIZE as usize..2 * BLOCK_SIZE as usize]
            .iter()
            .all(|byte| *byte == 1));
        assert_eq!(failures.load(Ordering::SeqCst), 2);
        assert_eq!(
            stats.actions_archive_block_retries.load(Ordering::Relaxed),
            1
        );
        assert_eq!(
            stats.actions_archive_block_failures.load(Ordering::Relaxed),
            0
        );
        // Only the 3 published block files should remain in staging (failed candidate removed).
        assert_eq!(std::fs::read_dir(staging.path()).unwrap().count(), 3);
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn changed_generation_is_not_retried() {
        let staging = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let size = BLOCK_SIZE * 2;
        let archive = AsyncArchive::new(size).unwrap();
        let stats = ProxyStats::default();
        let failures = AtomicUsize::new(0);
        let mut output = Vec::new();
        let error = archive
            .stream(
                0..size,
                staging.path(),
                Some(&stats),
                |range, file| fill_block(&failures, io::ErrorKind::InvalidData, range, file),
                &mut output,
            )
            .await
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(failures.load(Ordering::SeqCst), 1);
        assert_eq!(
            stats.actions_archive_block_retries.load(Ordering::Relaxed),
            0
        );
        assert_eq!(
            stats.actions_archive_block_failures.load(Ordering::Relaxed),
            1
        );
        // Only block 0 remains; failed block 1 candidate was removed immediately.
        assert_eq!(std::fs::read_dir(staging.path()).unwrap().count(), 1);
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn persistent_block_failure_gives_up_after_bounded_attempts() {
        let staging = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let archive = AsyncArchive::new(BLOCK_SIZE).unwrap();
        let stats = ProxyStats::default();
        let attempts = AtomicUsize::new(0);
        let error = archive
            .prepare(
                0..BLOCK_SIZE,
                staging.path(),
                Some(&stats),
                |_range, mut file| {
                    attempts.fetch_add(1, Ordering::SeqCst);
                    async move {
                        file.write_all(&[9; 512]).await?;
                        Err(io::Error::new(io::ErrorKind::TimedOut, "slow upstream"))
                    }
                },
            )
            .await
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert_eq!(attempts.load(Ordering::SeqCst), BLOCK_ATTEMPTS);
        assert_eq!(
            stats.actions_archive_block_retries.load(Ordering::Relaxed),
            (BLOCK_ATTEMPTS - 1) as u64
        );
        assert_eq!(
            stats.actions_archive_block_failures.load(Ordering::Relaxed),
            1
        );
        assert_eq!(std::fs::read_dir(staging.path()).unwrap().count(), 0);
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn incorrect_block_length_fails_fast_and_removes_candidate() {
        let staging = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let archive = AsyncArchive::new(BLOCK_SIZE).unwrap();
        let stats = ProxyStats::default();
        let attempts = AtomicUsize::new(0);
        let error = archive
            .prepare(
                0..BLOCK_SIZE,
                staging.path(),
                Some(&stats),
                |_range, mut file| {
                    attempts.fetch_add(1, Ordering::SeqCst);
                    async move {
                        file.write_all(&[4; 128]).await?;
                        file.flush().await
                    }
                },
            )
            .await
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        assert_eq!(
            stats.actions_archive_block_retries.load(Ordering::Relaxed),
            0
        );
        assert_eq!(
            stats.actions_archive_block_failures.load(Ordering::Relaxed),
            1
        );
        assert_eq!(std::fs::read_dir(staging.path()).unwrap().count(), 0);
    }
}
