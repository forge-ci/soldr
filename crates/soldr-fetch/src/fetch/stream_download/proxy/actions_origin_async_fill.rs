use std::future::Future;
use std::io;
use std::ops::Range;
use std::path::Path;

use std::sync::OnceLock;
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::Semaphore;

use super::ranges::{archive_blocks, BLOCK_SIZE};

struct Block {
    fill: Semaphore,
    file: OnceLock<tempfile::NamedTempFile>,
}

/// Attempts per block before the stream gives up (soldr#4625). The response
/// headers are already committed when a later block is filled, so one
/// transient upstream failure would otherwise truncate the whole body.
pub const BLOCK_ATTEMPTS: usize = 3;

/// Fill one block into a fresh staging file, retrying transient failures.
/// `InvalidData` means the archive generation or range changed upstream; a
/// retry cannot fix that, so it fails at once. Every failure is logged with
/// its reason, because the client only sees a closed connection.
async fn fill_with_retry<F>(
    range: &Range<u64>,
    staging: &Path,
    fetch: &mut impl FnMut(Range<u64>, File) -> F,
) -> io::Result<tempfile::NamedTempFile>
where
    F: Future<Output = io::Result<()>>,
{
    let mut attempt = 1;
    loop {
        // A failed candidate is dropped, removing its file, before the retry.
        let candidate = tempfile::NamedTempFile::new_in(staging)?;
        let file = File::from_std(candidate.reopen()?);
        let error = match fetch(range.clone(), file).await {
            Ok(()) if candidate.as_file().metadata()?.len() == range.end - range.start => {
                return Ok(candidate);
            }
            Ok(()) => io::Error::new(io::ErrorKind::InvalidData, "incorrect block length"),
            Err(error) => error,
        };
        eprintln!(
            "soldr proxy: actions archive block {}-{} attempt {attempt}/{BLOCK_ATTEMPTS} failed: {error}",
            range.start,
            range.end - 1
        );
        if error.kind() == io::ErrorKind::InvalidData || attempt == BLOCK_ATTEMPTS {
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

    pub async fn assemble(&self, staging: &Path) -> io::Result<Option<tempfile::NamedTempFile>> {
        let mut inputs = Vec::with_capacity(self.blocks.len());
        for block in &self.blocks {
            let Some(file) = block.file.get() else {
                return Ok(None);
            };
            inputs.push(File::from_std(file.reopen()?));
        }
        let staged = tempfile::NamedTempFile::new_in(staging)?;
        let mut output = File::from_std(staged.reopen()?);
        let mut remaining = self.size;
        for mut input in inputs {
            let expected = remaining.min(BLOCK_SIZE);
            if input.metadata().await?.len() != expected
                || tokio::io::copy(&mut input, &mut output).await? != expected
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
        mut fetch: impl FnMut(Range<u64>, File) -> F,
    ) -> io::Result<()>
    where
        F: Future<Output = io::Result<()>>,
    {
        let first = archive_blocks(self.size, requested)
            .and_then(|mut blocks| blocks.next())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid archive range"))?;
        self.open_block(first, staging, &mut fetch).await?;
        Ok(())
    }

    async fn open_block<F>(
        &self,
        range: Range<u64>,
        staging: &Path,
        fetch: &mut impl FnMut(Range<u64>, File) -> F,
    ) -> io::Result<File>
    where
        F: Future<Output = io::Result<()>>,
    {
        let block = &self.blocks[(range.start / BLOCK_SIZE) as usize];
        let _fill = tokio::time::timeout(std::time::Duration::from_secs(30), block.fill.acquire())
            .await?
            .map_err(io::Error::other)?;
        if block.file.get().is_none() {
            let candidate = fill_with_retry(&range, staging, fetch).await?;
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
        mut fetch: impl FnMut(Range<u64>, File) -> F,
        output: &mut (impl AsyncWrite + Unpin),
    ) -> io::Result<()>
    where
        F: Future<Output = io::Result<()>>,
    {
        let ranges = archive_blocks(self.size, requested.clone())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid archive range"))?;
        for range in ranges {
            let mut file = self.open_block(range.clone(), staging, &mut fetch).await?;
            let start = requested.start.max(range.start);
            let len = requested.end.min(range.end) - start;
            file.seek(io::SeekFrom::Start(start - range.start)).await?;
            if tokio::io::copy(&mut file.take(len), output).await? != len {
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
    use std::sync::atomic::{AtomicUsize, Ordering};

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

    #[tokio::test]
    async fn transient_block_failure_is_retried_and_the_body_completes() {
        let staging = tempfile::tempdir().unwrap();
        let size = BLOCK_SIZE * 2 + 17;
        let archive = AsyncArchive::new(size).unwrap();
        let failures = AtomicUsize::new(0);
        let mut output = Vec::new();
        archive
            .stream(
                0..size,
                staging.path(),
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
    }

    #[tokio::test]
    async fn changed_generation_is_not_retried() {
        let staging = tempfile::tempdir().unwrap();
        let size = BLOCK_SIZE * 2;
        let archive = AsyncArchive::new(size).unwrap();
        let failures = AtomicUsize::new(0);
        let mut output = Vec::new();
        let error = archive
            .stream(
                0..size,
                staging.path(),
                |range, file| fill_block(&failures, io::ErrorKind::InvalidData, range, file),
                &mut output,
            )
            .await
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(failures.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn persistent_block_failure_gives_up_after_bounded_attempts() {
        let staging = tempfile::tempdir().unwrap();
        let archive = AsyncArchive::new(BLOCK_SIZE).unwrap();
        let attempts = AtomicUsize::new(0);
        let error = archive
            .prepare(0..BLOCK_SIZE, staging.path(), |_range, _file| {
                attempts.fetch_add(1, Ordering::SeqCst);
                async { Err(io::Error::new(io::ErrorKind::TimedOut, "slow upstream")) }
            })
            .await
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert_eq!(attempts.load(Ordering::SeqCst), BLOCK_ATTEMPTS);
        assert_eq!(std::fs::read_dir(staging.path()).unwrap().count(), 0);
    }
}
