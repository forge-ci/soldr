//! Streaming codecs and archive entry access for callers that manage extraction
//! policy or need control over archive metadata and compression settings.

use std::io::Read;

pub use bzip2::{write::BzEncoder, Compression as Bzip2Compression};
pub use flate2::{write::GzEncoder, Compression as GzipCompression};
pub use tar::{Archive as TarArchive, Builder as TarBuilder, Entry as TarEntry};
pub use tar::{EntryType as TarEntryType, Header as TarHeader, HeaderMode as TarHeaderMode};
pub use xz2::write::XzEncoder;
pub use zip::{result::ZipError, write::SimpleFileOptions, CompressionMethod, ZipArchive, ZipWriter};
pub use zstd::compression_level_range as zstd_compression_level_range;
pub use zstd::stream::{
    copy_encode as zstd_copy_encode, decode_all as zstd_decode_all, Decoder as ZstdDecoder,
    Encoder as ZstdEncoder,
};

/// Decode a gzip stream.
pub fn gzip_decoder(reader: impl Read) -> impl Read {
    flate2::read::GzDecoder::new(reader)
}

/// Decode a bzip2 stream.
pub fn bzip2_decoder(reader: impl Read) -> impl Read {
    bzip2::read::BzDecoder::new(reader)
}

/// Decode an xz stream.
pub fn xz_decoder(reader: impl Read) -> impl Read {
    xz2::read::XzDecoder::new(reader)
}
