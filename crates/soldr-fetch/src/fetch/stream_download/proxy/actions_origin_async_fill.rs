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
        output.sync_all().await?;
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
            let candidate = tempfile::NamedTempFile::new_in(staging)?;
            let file = File::from_std(candidate.reopen()?);
            fetch(range.clone(), file).await?;
            if candidate.as_file().metadata()?.len() != range.end - range.start {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "incorrect block length",
                ));
            }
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
