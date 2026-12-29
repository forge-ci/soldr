//! Windows no-op page-cache eviction and Btrfs NOCOW facade (soldr#4704, soldr#5833).

use std::fs::File;
use std::io;
use std::path::Path;

pub(crate) fn drop_page_cache_range(_file: &File, _offset: u64, _len: u64) -> io::Result<()> {
    Ok(())
}

pub(crate) fn is_btrfs_path(_path: &Path) -> bool {
    false
}

pub(crate) fn try_set_nocow_on_empty_dir_or_file(_path: &Path) -> bool {
    false
}
