use std::ops::Range;

pub const BLOCK_SIZE: u64 = 8 << 20;

/// Map a client byte range to the canonical blocks needed to serve it.
/// Different client segment boundaries can then share the same upstream fill.
pub fn archive_blocks(
    size: u64,
    requested: Range<u64>,
) -> Option<impl Iterator<Item = Range<u64>>> {
    if requested.start >= requested.end || requested.end > size {
        return None;
    }
    let first = requested.start / BLOCK_SIZE;
    let last = (requested.end - 1) / BLOCK_SIZE;
    Some((first..=last).map(move |index| {
        let start = index * BLOCK_SIZE;
        start..start.saturating_add(BLOCK_SIZE).min(size)
    }))
}

/// A range fill must be from the exact generation advertised to the job.
pub fn valid_block_response(
    status: u16,
    content_range: &str,
    content_length: u64,
    response_etag: &str,
    expected_etag: &str,
    block: Range<u64>,
    size: u64,
) -> bool {
    if status != 206
        || response_etag != expected_etag
        || block.start >= block.end
        || block.end > size
        || content_length != block.end - block.start
    {
        return false;
    }
    content_range == format!("bytes {}-{}/{size}", block.start, block.end - 1)
}
