//! Linux running-image identity: the mapped GNU build ID.

/// The running executable's GNU build ID, read from the `PT_NOTE` segment
/// already mapped into this process. `None` when the image was linked
/// without one.
///
/// This exists so callers that only need to tell one linked image from
/// another do not have to read and hash the executable file: an
/// unoptimized Soldr image is 100+ MiB, and hashing it dominated broker
/// identity work (soldr#2517, soldr#2549). It is a linker-assigned
/// generation key, not an integrity measurement.
pub fn current_build_id() -> Option<Vec<u8>> {
    running_process::current_executable_build_id()
}

#[cfg(test)]
mod tests {
    use super::current_build_id;

    struct ElfReader<'a> {
        bytes: &'a [u8],
        is_le: bool,
    }

    impl<'a> ElfReader<'a> {
        fn u16(&self, off: usize) -> Option<u16> {
            let slice: [u8; 2] = self.bytes.get(off..off + 2)?.try_into().ok()?;
            Some(if self.is_le {
                u16::from_le_bytes(slice)
            } else {
                u16::from_be_bytes(slice)
            })
        }

        fn u32(&self, off: usize) -> Option<u32> {
            let slice: [u8; 4] = self.bytes.get(off..off + 4)?.try_into().ok()?;
            Some(if self.is_le {
                u32::from_le_bytes(slice)
            } else {
                u32::from_be_bytes(slice)
            })
        }

        fn u64(&self, off: usize) -> Option<u64> {
            let slice: [u8; 8] = self.bytes.get(off..off + 8)?.try_into().ok()?;
            Some(if self.is_le {
                u64::from_le_bytes(slice)
            } else {
                u64::from_be_bytes(slice)
            })
        }
    }

    /// Scan one `PT_NOTE` segment for `NT_GNU_BUILD_ID` (`type == 3`, name `"GNU\0"`).
    fn note_segment_gnu_build_id(
        reader: &ElfReader<'_>,
        seg_off: usize,
        seg_len: usize,
        align: usize,
    ) -> Option<Vec<u8>> {
        const NT_GNU_BUILD_ID: u32 = 3;
        let align = if align == 8 { 8 } else { 4 };
        let align_up = |n: usize| (n + align - 1) & !(align - 1);
        let seg_end = seg_off.checked_add(seg_len)?;
        let mut cursor = seg_off;
        while cursor + 12 <= seg_end {
            let namesz = usize::try_from(reader.u32(cursor)?).ok()?;
            let descsz = usize::try_from(reader.u32(cursor + 4)?).ok()?;
            let note_type = reader.u32(cursor + 8)?;
            let name_start = cursor + 12;
            let name_end = name_start.checked_add(namesz)?;
            let desc_start = name_start.checked_add(align_up(namesz))?;
            let desc_end = desc_start.checked_add(descsz)?;
            if desc_end > seg_end {
                break;
            }
            if note_type == NT_GNU_BUILD_ID && reader.bytes.get(name_start..name_end)? == b"GNU\0" {
                return Some(reader.bytes.get(desc_start..desc_end)?.to_vec());
            }
            cursor = desc_start.checked_add(align_up(descsz))?;
        }
        None
    }

    /// Parse the first `NT_GNU_BUILD_ID` from an ELF64/ELF32 `PT_NOTE` program header.
    fn elf_gnu_build_id(bytes: &[u8]) -> Option<Vec<u8>> {
        const PT_NOTE: u32 = 4;
        if bytes.len() < 64 || &bytes[0..4] != b"\x7fELF" {
            return None;
        }
        let is_64 = bytes[4] == 2;
        let reader = ElfReader {
            bytes,
            is_le: bytes[5] == 1,
        };
        let (phoff, phentsize, phnum) = if is_64 {
            (
                usize::try_from(reader.u64(32)?).ok()?,
                usize::from(reader.u16(54)?),
                usize::from(reader.u16(56)?),
            )
        } else {
            (
                usize::try_from(reader.u32(28)?).ok()?,
                usize::from(reader.u16(42)?),
                usize::from(reader.u16(44)?),
            )
        };
        for idx in 0..phnum {
            let entry = phoff.checked_add(idx.checked_mul(phentsize)?)?;
            if reader.u32(entry)? != PT_NOTE {
                continue;
            }
            let (seg_off, seg_len, align) = if is_64 {
                (
                    usize::try_from(reader.u64(entry + 8)?).ok()?,
                    usize::try_from(reader.u64(entry + 32)?).ok()?,
                    usize::try_from(reader.u64(entry + 48)?).ok()?.max(4),
                )
            } else {
                (
                    usize::try_from(reader.u32(entry + 4)?).ok()?,
                    usize::try_from(reader.u32(entry + 16)?).ok()?,
                    usize::try_from(reader.u32(entry + 28)?).ok()?.max(4),
                )
            };
            if let Some(id) = note_segment_gnu_build_id(&reader, seg_off, seg_len, align) {
                return Some(id);
            }
        }
        None
    }

    #[test]
    fn current_build_id_matches_elf_gnu_build_id_note() {
        let exe_bytes = std::fs::read("/proc/self/exe").expect("read /proc/self/exe");
        let expected = elf_gnu_build_id(&exe_bytes);
        assert_eq!(current_build_id(), expected);
    }
}
