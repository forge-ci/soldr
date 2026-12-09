//! Windows no-op page-cache eviction facade (soldr#4704).

use std::fs::File;
use std::io;

pub(crate) fn drop_page_cache_range(_file: &File, _offset: u64, _len: u64) -> io::Result<()> {
    Ok(())
}
