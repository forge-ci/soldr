//! Typed build-output and Dylint library validation boundaries (soldr#5656).
//!
//! - [`SuccessfulBuildOutput`]: witness wrapper proving a build or compiler
//!   invocation exited with status `0` before its output enters a cache or
//!   publication path.
//! - [`ValidatedDylintLibrary`]: witness wrapper proving a compiled Dylint
//!   cdylib on disk is non-empty, is a recognized dynamic library format
//!   (ELF, Mach-O, or PE), and exports the required `dylint_version` ABI
//!   symbol. Prevents symbol-less stub dylibs from poisoning the shared Dylint
//!   library store, freshness markers, uplift targets, or hand-off cache.

use std::path::{Path, PathBuf};
use std::process::ExitStatus;

use thiserror::Error;

/// The C-ABI symbol every loadable Dylint lint library must export.
pub const DYLINT_VERSION_SYMBOL: &str = "dylint_version";

const MAX_SECTIONS: usize = 4096;
const MAX_LOAD_COMMANDS: usize = 4096;
const MAX_SYMBOLS: usize = 262_144;
const MAX_FAT_ARCHS: usize = 64;
const MAX_TRIE_DEPTH: usize = 64;
const MAX_SYMBOL_NAME_BYTES: usize = 256;

/// Failure returned when attempting to wrap a non-zero exit as a
/// [`SuccessfulBuildOutput`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum FailedBuildOutputError {
    #[error("build failed with non-zero exit code {exit_code}; refusing to cache output")]
    NonZeroExitCode { exit_code: i32 },
    #[error("build terminated by signal without exit code; refusing to cache output")]
    TerminatedBySignal,
}

/// Witness wrapper proving a build step exited with status `0` before its
/// outputs can be cached, stamped fresh, or published (soldr#5656).
#[must_use]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SuccessfulBuildOutput<T> {
    output: T,
}

impl<T> SuccessfulBuildOutput<T> {
    /// Construct a [`SuccessfulBuildOutput`] only when `exit_code == 0`.
    pub fn from_exit_code(exit_code: i32, output: T) -> Result<Self, FailedBuildOutputError> {
        if exit_code == 0 {
            Ok(Self { output })
        } else {
            Err(FailedBuildOutputError::NonZeroExitCode { exit_code })
        }
    }

    /// Construct a [`SuccessfulBuildOutput`] only when `status.success()`.
    pub fn from_exit_status(status: ExitStatus, output: T) -> Result<Self, FailedBuildOutputError> {
        if status.success() {
            Ok(Self { output })
        } else if let Some(exit_code) = status.code() {
            Err(FailedBuildOutputError::NonZeroExitCode { exit_code })
        } else {
            Err(FailedBuildOutputError::TerminatedBySignal)
        }
    }

    #[must_use]
    pub fn output(&self) -> &T {
        &self.output
    }

    #[must_use]
    pub fn into_inner(self) -> T {
        self.output
    }
}

impl<T> AsRef<T> for SuccessfulBuildOutput<T> {
    fn as_ref(&self) -> &T {
        &self.output
    }
}

/// Recognized dynamic-library binary container format for a Dylint lint cdylib.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DylibBinaryFormat {
    Elf,
    MachO,
    Pe,
}

impl DylibBinaryFormat {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Elf => "ELF",
            Self::MachO => "Mach-O",
            Self::Pe => "PE",
        }
    }
}

/// Reason a candidate Dylint library failed ABI/export verification.
#[derive(Debug, Error)]
pub enum DylintLibraryValidationError {
    #[error("cannot read Dylint library {}: {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("Dylint library {} is empty (0 bytes)", path.display())]
    EmptyFile { path: PathBuf },
    #[error(
        "Dylint library {} is not a recognized ELF, Mach-O, or PE shared library",
        path.display()
    )]
    UnrecognizedBinaryFormat { path: PathBuf },
    #[error(
        "Dylint library {} ({format:?}, {size} bytes) does not export `{symbol}` (possible symbol-less stub dylib)",
        path.display()
    )]
    MissingExportSymbol {
        path: PathBuf,
        symbol: &'static str,
        format: DylibBinaryFormat,
        size: u64,
    },
}

/// Witness proving a Dylint cdylib file on disk is non-empty, has a valid
/// ELF/Mach-O/PE container, and exports [`DYLINT_VERSION_SYMBOL`] (soldr#5656).
#[must_use]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedDylintLibrary {
    path: PathBuf,
    size: u64,
    format: DylibBinaryFormat,
}

impl ValidatedDylintLibrary {
    /// Read and validate `path` as a loadable Dylint cdylib exporting
    /// `dylint_version`.
    pub fn validate(path: &Path) -> Result<Self, DylintLibraryValidationError> {
        let bytes = std::fs::read(path).map_err(|source| DylintLibraryValidationError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        Self::validate_bytes(path, &bytes)
    }

    /// Validate already-read `bytes` for `path` as a Dylint cdylib exporting
    /// `dylint_version`.
    pub fn validate_bytes(path: &Path, bytes: &[u8]) -> Result<Self, DylintLibraryValidationError> {
        if bytes.is_empty() {
            return Err(DylintLibraryValidationError::EmptyFile {
                path: path.to_path_buf(),
            });
        }
        let format = detect_binary_format(bytes).ok_or_else(|| {
            DylintLibraryValidationError::UnrecognizedBinaryFormat {
                path: path.to_path_buf(),
            }
        })?;
        let exports = match format {
            DylibBinaryFormat::Elf => elf_exports_symbol(bytes, DYLINT_VERSION_SYMBOL.as_bytes()),
            DylibBinaryFormat::MachO => {
                macho_exports_symbol(bytes, DYLINT_VERSION_SYMBOL.as_bytes())
            }
            DylibBinaryFormat::Pe => pe_exports_symbol(bytes, DYLINT_VERSION_SYMBOL.as_bytes()),
        };
        if !exports {
            return Err(DylintLibraryValidationError::MissingExportSymbol {
                path: path.to_path_buf(),
                symbol: DYLINT_VERSION_SYMBOL,
                format,
                size: bytes.len() as u64,
            });
        }
        Ok(Self {
            path: path.to_path_buf(),
            size: bytes.len() as u64,
            format,
        })
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    #[must_use]
    pub fn size(&self) -> u64 {
        self.size
    }

    #[must_use]
    pub fn format(&self) -> DylibBinaryFormat {
        self.format
    }

    #[must_use]
    pub fn into_path_buf(self) -> PathBuf {
        self.path
    }
}

fn detect_binary_format(bytes: &[u8]) -> Option<DylibBinaryFormat> {
    if bytes.get(..4) == Some(b"\x7fELF") {
        return Some(DylibBinaryFormat::Elf);
    }
    if let Some(magic_be) = read_u32_be(bytes, 0) {
        if matches!(
            magic_be,
            0xfeed_face | 0xcefa_edfe | 0xfeed_facf | 0xcffa_edfe | 0xcafe_babe | 0xcafe_babf
        ) {
            return Some(DylibBinaryFormat::MachO);
        }
    }
    if bytes.get(..2) == Some(b"MZ") {
        if let Some(pe_off) = read_u32_le(bytes, 0x3c).and_then(|off| usize::try_from(off).ok()) {
            if bytes.get(pe_off..pe_off.saturating_add(4)) == Some(b"PE\0\0") {
                return Some(DylibBinaryFormat::Pe);
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// ELF dynamic-symbol export parser (32/64-bit, LE/BE)
// ---------------------------------------------------------------------------

struct ElfSectionTable {
    shoff: usize,
    shentsize: usize,
    shnum: usize,
    is_64: bool,
    little: bool,
}

impl ElfSectionTable {
    fn section_bounds(&self, bytes: &[u8], sec_base: usize) -> Option<(usize, usize)> {
        let (off, size) = if self.is_64 {
            (
                read_u64_endian(bytes, sec_base + 24, self.little)?,
                read_u64_endian(bytes, sec_base + 32, self.little)?,
            )
        } else {
            (
                u64::from(read_u32_endian(bytes, sec_base + 16, self.little)?),
                u64::from(read_u32_endian(bytes, sec_base + 20, self.little)?),
            )
        };
        Some((usize::try_from(off).ok()?, usize::try_from(size).ok()?))
    }

    fn dynsym_section_exports(&self, bytes: &[u8], sec_base: usize, symbol: &[u8]) -> bool {
        const STB_GLOBAL: u8 = 1;
        const STB_WEAK: u8 = 2;

        let Some((sym_off, sym_size)) = self.section_bounds(bytes, sec_base) else {
            return false;
        };
        let (sh_link, entsize) = if self.is_64 {
            let (Some(link), Some(ent)) = (
                read_u32_endian(bytes, sec_base + 40, self.little),
                read_u64_endian(bytes, sec_base + 56, self.little),
            ) else {
                return false;
            };
            (link as usize, ent)
        } else {
            let (Some(link), Some(ent)) = (
                read_u32_endian(bytes, sec_base + 24, self.little),
                read_u32_endian(bytes, sec_base + 36, self.little).map(u64::from),
            ) else {
                return false;
            };
            (link as usize, ent)
        };
        if sh_link >= self.shnum {
            return false;
        }
        let Some(str_sec_base) = sh_link
            .checked_mul(self.shentsize)
            .and_then(|off| self.shoff.checked_add(off))
        else {
            return false;
        };
        let Some((str_off, str_size)) = self.section_bounds(bytes, str_sec_base) else {
            return false;
        };
        let Some(strtab) = str_off
            .checked_add(str_size)
            .and_then(|end| bytes.get(str_off..end))
        else {
            return false;
        };
        let default_entsize = if self.is_64 { 24usize } else { 16usize };
        let step = usize::try_from(entsize)
            .ok()
            .filter(|&e| e >= default_entsize)
            .unwrap_or(default_entsize);
        let count = (sym_size / step).min(MAX_SYMBOLS);
        for sym_idx in 0..count {
            let Some(entry_off) = sym_idx
                .checked_mul(step)
                .and_then(|off| sym_off.checked_add(off))
            else {
                break;
            };
            let Some(st_name) = read_u32_endian(bytes, entry_off, self.little) else {
                break;
            };
            let (info_off, shndx_off) = if self.is_64 { (4, 6) } else { (12, 14) };
            let (Some(&st_info), Some(st_shndx)) = (
                bytes.get(entry_off + info_off),
                read_u16_endian(bytes, entry_off + shndx_off, self.little),
            ) else {
                break;
            };
            let binding = st_info >> 4;
            if st_shndx != 0
                && matches!(binding, STB_GLOBAL | STB_WEAK)
                && cstr_eq(strtab, st_name as usize, symbol)
            {
                return true;
            }
        }
        false
    }
}

fn elf_exports_symbol(bytes: &[u8], symbol: &[u8]) -> bool {
    if bytes.get(..4) != Some(b"\x7fELF") {
        return false;
    }
    let is_64 = match bytes.get(4) {
        Some(1) => false,
        Some(2) => true,
        _ => return false,
    };
    let little = match bytes.get(5) {
        Some(1) => true,
        Some(2) => false,
        _ => return false,
    };
    let (shoff, shentsize, shnum) = if is_64 {
        let (Some(shoff), Some(shentsize), Some(shnum)) = (
            read_u64_endian(bytes, 40, little),
            read_u16_endian(bytes, 58, little),
            read_u16_endian(bytes, 60, little),
        ) else {
            return false;
        };
        (shoff, usize::from(shentsize), usize::from(shnum))
    } else {
        let (Some(shoff), Some(shentsize), Some(shnum)) = (
            read_u32_endian(bytes, 32, little).map(u64::from),
            read_u16_endian(bytes, 46, little),
            read_u16_endian(bytes, 48, little),
        ) else {
            return false;
        };
        (shoff, usize::from(shentsize), usize::from(shnum))
    };

    const SHT_DYNSYM: u32 = 11;
    let min_shdr = if is_64 { 64 } else { 40 };
    let Ok(shoff) = usize::try_from(shoff) else {
        return false;
    };
    if shoff == 0 || shentsize < min_shdr || shnum == 0 {
        return false;
    }
    let table = ElfSectionTable {
        shoff,
        shentsize,
        shnum: shnum.min(MAX_SECTIONS),
        is_64,
        little,
    };

    for idx in 0..table.shnum {
        let Some(sec_base) = idx
            .checked_mul(table.shentsize)
            .and_then(|off| table.shoff.checked_add(off))
        else {
            return false;
        };
        if read_u32_endian(bytes, sec_base + 4, little) == Some(SHT_DYNSYM)
            && table.dynsym_section_exports(bytes, sec_base, symbol)
        {
            return true;
        }
    }
    false
}

// ---------------------------------------------------------------------------
// Mach-O export parser (thin 32/64 LE/BE + fat/universal, LC_SYMTAB + trie)
// ---------------------------------------------------------------------------

fn macho_exports_symbol(bytes: &[u8], symbol: &[u8]) -> bool {
    const FAT_MAGIC: u32 = 0xcafe_babe;
    const FAT_MAGIC_64: u32 = 0xcafe_babf;

    let Some(magic_be) = read_u32_be(bytes, 0) else {
        return false;
    };
    if magic_be == FAT_MAGIC || magic_be == FAT_MAGIC_64 {
        let Some(nfat) = read_u32_be(bytes, 4) else {
            return false;
        };
        let nfat = usize::try_from(nfat).ok().unwrap_or(0);
        if nfat == 0 || nfat > MAX_FAT_ARCHS {
            return false;
        }
        let entry_size = if magic_be == FAT_MAGIC {
            20usize
        } else {
            32usize
        };
        for idx in 0..nfat {
            let base = 8 + idx * entry_size;
            let (off, size) = if magic_be == FAT_MAGIC {
                let Some(off) = read_u32_be(bytes, base + 8).map(|v| v as usize) else {
                    return false;
                };
                let Some(size) = read_u32_be(bytes, base + 12).map(|v| v as usize) else {
                    return false;
                };
                (off, size)
            } else {
                let Some(off) = read_u64_be(bytes, base + 8).and_then(|v| usize::try_from(v).ok())
                else {
                    return false;
                };
                let Some(size) =
                    read_u64_be(bytes, base + 16).and_then(|v| usize::try_from(v).ok())
                else {
                    return false;
                };
                (off, size)
            };
            let Some(slice) = off.checked_add(size).and_then(|end| bytes.get(off..end)) else {
                return false;
            };
            if !thin_macho_exports_symbol(slice, symbol) {
                return false;
            }
        }
        return true;
    }
    thin_macho_exports_symbol(bytes, symbol)
}

fn thin_macho_exports_symbol(bytes: &[u8], symbol: &[u8]) -> bool {
    let Some(magic_be) = read_u32_be(bytes, 0) else {
        return false;
    };
    let (is_64, little) = match magic_be {
        0xfeed_facf => (true, false),
        0xcffa_edfe => (true, true),
        0xfeed_face => (false, false),
        0xcefa_edfe => (false, true),
        _ => return false,
    };
    let Some(ncmds) = read_u32_endian(bytes, 16, little) else {
        return false;
    };
    let Some(sizeofcmds) = read_u32_endian(bytes, 20, little) else {
        return false;
    };
    let header_len = if is_64 { 32usize } else { 28usize };
    let cmds_end = header_len
        .saturating_add(sizeofcmds as usize)
        .min(bytes.len());

    let mut prefixed = Vec::with_capacity(symbol.len() + 1);
    prefixed.push(b'_');
    prefixed.extend_from_slice(symbol);

    const LC_SYMTAB: u32 = 0x0000_0002;
    const LC_DYLD_INFO: u32 = 0x0000_0022;
    const LC_DYLD_INFO_ONLY: u32 = 0x8000_0022;
    const LC_DYLD_EXPORTS_TRIE: u32 = 0x8000_0033;

    let mut offset = header_len;
    for _ in 0..(ncmds as usize).min(MAX_LOAD_COMMANDS) {
        if offset + 8 > cmds_end {
            break;
        }
        let Some(cmd) = read_u32_endian(bytes, offset, little) else {
            break;
        };
        let Some(cmdsize) = read_u32_endian(bytes, offset + 4, little).map(|v| v as usize) else {
            break;
        };
        if cmdsize < 8 || offset.saturating_add(cmdsize) > cmds_end {
            break;
        }
        match cmd {
            LC_SYMTAB if cmdsize >= 24 => {
                if macho_symtab_exports(bytes, offset, is_64, little, &prefixed, symbol) {
                    return true;
                }
            }
            LC_DYLD_EXPORTS_TRIE if cmdsize >= 16 => {
                if let (Some(dataoff), Some(datasize)) = (
                    read_u32_endian(bytes, offset + 8, little).map(|v| v as usize),
                    read_u32_endian(bytes, offset + 12, little).map(|v| v as usize),
                ) {
                    if let Some(trie) = dataoff
                        .checked_add(datasize)
                        .and_then(|end| bytes.get(dataoff..end))
                    {
                        if macho_exports_trie_contains(trie, &prefixed)
                            || macho_exports_trie_contains(trie, symbol)
                        {
                            return true;
                        }
                    }
                }
            }
            LC_DYLD_INFO | LC_DYLD_INFO_ONLY if cmdsize >= 48 => {
                if let (Some(export_off), Some(export_size)) = (
                    read_u32_endian(bytes, offset + 40, little).map(|v| v as usize),
                    read_u32_endian(bytes, offset + 44, little).map(|v| v as usize),
                ) {
                    if let Some(trie) = export_off
                        .checked_add(export_size)
                        .and_then(|end| bytes.get(export_off..end))
                    {
                        if macho_exports_trie_contains(trie, &prefixed)
                            || macho_exports_trie_contains(trie, symbol)
                        {
                            return true;
                        }
                    }
                }
            }
            _ => {}
        }
        offset += cmdsize;
    }
    false
}

fn macho_symtab_exports(
    bytes: &[u8],
    cmd_offset: usize,
    is_64: bool,
    little: bool,
    prefixed: &[u8],
    unprefixed: &[u8],
) -> bool {
    const N_STAB: u8 = 0xe0;
    const N_TYPE: u8 = 0x0e;
    const N_SECT: u8 = 0x0e;
    const N_EXT: u8 = 0x01;

    let Some(symoff) = read_u32_endian(bytes, cmd_offset + 8, little).map(|v| v as usize) else {
        return false;
    };
    let Some(nsyms) = read_u32_endian(bytes, cmd_offset + 12, little).map(|v| v as usize) else {
        return false;
    };
    let Some(stroff) = read_u32_endian(bytes, cmd_offset + 16, little).map(|v| v as usize) else {
        return false;
    };
    let Some(strsize) = read_u32_endian(bytes, cmd_offset + 20, little).map(|v| v as usize) else {
        return false;
    };
    let Some(strtab) = stroff
        .checked_add(strsize)
        .and_then(|end| bytes.get(stroff..end))
    else {
        return false;
    };
    let step = if is_64 { 16usize } else { 12usize };
    for idx in 0..nsyms.min(MAX_SYMBOLS) {
        let Some(entry) = idx
            .checked_mul(step)
            .and_then(|off| symoff.checked_add(off))
        else {
            break;
        };
        let Some(n_strx) = read_u32_endian(bytes, entry, little).map(|v| v as usize) else {
            break;
        };
        let Some(&n_type) = bytes.get(entry + 4) else {
            break;
        };
        let Some(&n_sect) = bytes.get(entry + 5) else {
            break;
        };
        if (n_type & N_STAB) != 0
            || (n_type & N_EXT) == 0
            || (n_type & N_TYPE) != N_SECT
            || n_sect == 0
        {
            continue;
        }
        if cstr_eq(strtab, n_strx, prefixed) || cstr_eq(strtab, n_strx, unprefixed) {
            return true;
        }
    }
    false
}

fn macho_exports_trie_contains(trie: &[u8], target: &[u8]) -> bool {
    if trie.is_empty() {
        return false;
    }
    let mut node_off = 0usize;
    let mut remaining = target;
    for _ in 0..MAX_TRIE_DEPTH {
        let Some((terminal_size, mut cursor)) = read_uleb128(trie, node_off) else {
            return false;
        };
        if remaining.is_empty() {
            return terminal_size > 0;
        }
        let Ok(term_len) = usize::try_from(terminal_size) else {
            return false;
        };
        cursor = match cursor.checked_add(term_len) {
            Some(next) if next < trie.len() => next,
            _ => return false,
        };
        let child_count = trie[cursor];
        cursor += 1;
        let mut matched_child = None;
        for _ in 0..child_count {
            let edge_start = cursor;
            while cursor < trie.len() && trie[cursor] != 0 {
                cursor += 1;
            }
            if cursor >= trie.len() {
                return false;
            }
            let edge = &trie[edge_start..cursor];
            cursor += 1; // skip NUL
            let Some((child_offset, next_cursor)) = read_uleb128(trie, cursor) else {
                return false;
            };
            cursor = next_cursor;
            if !edge.is_empty() && remaining.starts_with(edge) {
                let Ok(next_node) = usize::try_from(child_offset) else {
                    return false;
                };
                matched_child = Some((next_node, &remaining[edge.len()..]));
                break;
            }
        }
        match matched_child {
            Some((next_node, next_remaining)) if next_node < trie.len() => {
                node_off = next_node;
                remaining = next_remaining;
            }
            _ => return false,
        }
    }
    false
}

fn read_uleb128(bytes: &[u8], mut offset: usize) -> Option<(u64, usize)> {
    let mut result = 0u64;
    let mut shift = 0u32;
    for _ in 0..10 {
        let byte = *bytes.get(offset)?;
        offset += 1;
        result |= u64::from(byte & 0x7f).checked_shl(shift)?;
        if (byte & 0x80) == 0 {
            return Some((result, offset));
        }
        shift += 7;
    }
    None
}

// ---------------------------------------------------------------------------
// PE / COFF export directory parser (PE32 and PE32+)
// ---------------------------------------------------------------------------

fn pe_exports_symbol(bytes: &[u8], symbol: &[u8]) -> bool {
    if bytes.get(..2) != Some(b"MZ") {
        return false;
    }
    let Some(pe_off) = read_u32_le(bytes, 0x3c).and_then(|v| usize::try_from(v).ok()) else {
        return false;
    };
    if bytes.get(pe_off..pe_off.saturating_add(4)) != Some(b"PE\0\0") {
        return false;
    }
    let coff = pe_off + 4;
    let Some(num_sections) = read_u16_le(bytes, coff + 2).map(usize::from) else {
        return false;
    };
    let Some(opt_size) = read_u16_le(bytes, coff + 16).map(usize::from) else {
        return false;
    };
    let opt = coff + 20;
    let Some(opt_magic) = read_u16_le(bytes, opt) else {
        return false;
    };
    let (rva_count_off, export_dir_off) = match opt_magic {
        0x010b => (92usize, 96usize),   // PE32
        0x020b => (108usize, 112usize), // PE32+
        _ => return false,
    };
    if opt_size < export_dir_off + 8 {
        return false;
    }
    let Some(num_rvas) = read_u32_le(bytes, opt + rva_count_off) else {
        return false;
    };
    if num_rvas == 0 {
        return false;
    }
    let Some(export_rva) = read_u32_le(bytes, opt + export_dir_off) else {
        return false;
    };
    let Some(export_size) = read_u32_le(bytes, opt + export_dir_off + 4) else {
        return false;
    };
    if export_rva == 0 || export_size == 0 {
        return false;
    }

    let sec_table = opt + opt_size;
    let mut sections = Vec::with_capacity(num_sections.min(MAX_SECTIONS));
    for idx in 0..num_sections.min(MAX_SECTIONS) {
        let s = sec_table + idx * 40;
        let Some(vaddr) = read_u32_le(bytes, s + 12) else {
            break;
        };
        let Some(raw_size) = read_u32_le(bytes, s + 16) else {
            break;
        };
        let Some(raw_ptr) = read_u32_le(bytes, s + 20) else {
            break;
        };
        sections.push((vaddr, raw_size, raw_ptr));
    }
    let rva_to_off = |rva: u32| -> Option<usize> {
        for &(vaddr, raw_size, raw_ptr) in &sections {
            if let Some(delta) = rva.checked_sub(vaddr) {
                if delta < raw_size {
                    return raw_ptr
                        .checked_add(delta)
                        .and_then(|v| usize::try_from(v).ok());
                }
            }
        }
        None
    };

    let Some(dir_off) = rva_to_off(export_rva) else {
        return false;
    };
    let Some(num_names) = read_u32_le(bytes, dir_off + 24).map(|v| v as usize) else {
        return false;
    };
    let Some(names_rva) = read_u32_le(bytes, dir_off + 32) else {
        return false;
    };
    let Some(names_off) = rva_to_off(names_rva) else {
        return false;
    };
    for idx in 0..num_names.min(MAX_SYMBOLS) {
        let Some(slot) = idx
            .checked_mul(4)
            .and_then(|off| names_off.checked_add(off))
        else {
            break;
        };
        let Some(name_rva) = read_u32_le(bytes, slot) else {
            break;
        };
        let Some(name_off) = rva_to_off(name_rva) else {
            continue;
        };
        if cstr_eq(bytes, name_off, symbol) {
            return true;
        }
    }
    false
}

fn cstr_eq(buf: &[u8], start: usize, expected: &[u8]) -> bool {
    let Some(tail) = buf.get(start..) else {
        return false;
    };
    let len = tail
        .iter()
        .take(MAX_SYMBOL_NAME_BYTES)
        .position(|&b| b == 0)
        .unwrap_or_else(|| tail.len().min(MAX_SYMBOL_NAME_BYTES));
    &tail[..len] == expected
}

fn read_u16_le(bytes: &[u8], at: usize) -> Option<u16> {
    let raw: [u8; 2] = bytes.get(at..at.checked_add(2)?)?.try_into().ok()?;
    Some(u16::from_le_bytes(raw))
}

fn read_u32_le(bytes: &[u8], at: usize) -> Option<u32> {
    let raw: [u8; 4] = bytes.get(at..at.checked_add(4)?)?.try_into().ok()?;
    Some(u32::from_le_bytes(raw))
}

fn read_u32_be(bytes: &[u8], at: usize) -> Option<u32> {
    let raw: [u8; 4] = bytes.get(at..at.checked_add(4)?)?.try_into().ok()?;
    Some(u32::from_be_bytes(raw))
}

fn read_u64_be(bytes: &[u8], at: usize) -> Option<u64> {
    let raw: [u8; 8] = bytes.get(at..at.checked_add(8)?)?.try_into().ok()?;
    Some(u64::from_be_bytes(raw))
}

fn read_u16_endian(bytes: &[u8], at: usize, little: bool) -> Option<u16> {
    let raw: [u8; 2] = bytes.get(at..at.checked_add(2)?)?.try_into().ok()?;
    Some(if little {
        u16::from_le_bytes(raw)
    } else {
        u16::from_be_bytes(raw)
    })
}

fn read_u32_endian(bytes: &[u8], at: usize, little: bool) -> Option<u32> {
    let raw: [u8; 4] = bytes.get(at..at.checked_add(4)?)?.try_into().ok()?;
    Some(if little {
        u32::from_le_bytes(raw)
    } else {
        u32::from_be_bytes(raw)
    })
}

fn read_u64_endian(bytes: &[u8], at: usize, little: bool) -> Option<u64> {
    let raw: [u8; 8] = bytes.get(at..at.checked_add(8)?)?.try_into().ok()?;
    Some(if little {
        u64::from_le_bytes(raw)
    } else {
        u64::from_be_bytes(raw)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::{synthetic_elf_cdylib, synthetic_macho_cdylib, synthetic_pe_cdylib};

    #[test]
    fn successful_build_output_rejects_nonzero_exit_code() {
        assert_eq!(
            SuccessfulBuildOutput::from_exit_code(0, "ok")
                .unwrap()
                .into_inner(),
            "ok"
        );
        assert_eq!(
            SuccessfulBuildOutput::from_exit_code(1, "failed"),
            Err(FailedBuildOutputError::NonZeroExitCode { exit_code: 1 })
        );
        assert_eq!(
            SuccessfulBuildOutput::from_exit_code(101, "cargo fail"),
            Err(FailedBuildOutputError::NonZeroExitCode { exit_code: 101 })
        );
    }

    #[test]
    fn validated_dylint_library_accepts_valid_elf_macho_pe_and_rejects_stubs() {
        for (format, valid_bytes, stub_bytes) in [
            (
                DylibBinaryFormat::Elf,
                synthetic_elf_cdylib(true, b"payload"),
                synthetic_elf_cdylib(false, &vec![0u8; 16 * 1024]),
            ),
            (
                DylibBinaryFormat::MachO,
                synthetic_macho_cdylib(true, b"payload"),
                synthetic_macho_cdylib(false, &vec![0u8; 16 * 1024]),
            ),
            (
                DylibBinaryFormat::Pe,
                synthetic_pe_cdylib(true, b"payload"),
                synthetic_pe_cdylib(false, &vec![0u8; 16 * 1024]),
            ),
        ] {
            let valid = ValidatedDylintLibrary::validate_bytes(Path::new("libdemo"), &valid_bytes)
                .expect("valid cdylib exporting dylint_version must pass");
            assert_eq!(valid.format(), format);
            assert_eq!(valid.size(), valid_bytes.len() as u64);

            let err = ValidatedDylintLibrary::validate_bytes(Path::new("libstub"), &stub_bytes)
                .expect_err("16 KB symbol-less stub dylib must be rejected");
            assert!(
                matches!(
                    err,
                    DylintLibraryValidationError::MissingExportSymbol {
                        symbol: "dylint_version",
                        format: f,
                        ..
                    } if f == format
                ),
                "unexpected error for {format:?}: {err}"
            );
        }

        assert!(matches!(
            ValidatedDylintLibrary::validate_bytes(Path::new("empty.so"), b""),
            Err(DylintLibraryValidationError::EmptyFile { .. })
        ));
        assert!(matches!(
            ValidatedDylintLibrary::validate_bytes(Path::new("junk.so"), b"not-a-library"),
            Err(DylintLibraryValidationError::UnrecognizedBinaryFormat { .. })
        ));
    }

    #[test]
    fn validated_dylint_library_handles_truncated_inputs_without_panicking() {
        for bytes in [
            synthetic_elf_cdylib(true, b""),
            synthetic_macho_cdylib(true, b""),
            synthetic_pe_cdylib(true, b""),
        ] {
            for cut in 0..bytes.len() {
                let _ = ValidatedDylintLibrary::validate_bytes(Path::new("cut"), &bytes[..cut]);
            }
        }
    }
}
