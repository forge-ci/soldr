//! NUL-terminated UTF-16 strings used by Windows filesystem and IPC APIs.

use std::io;

/// Encode a string for a Windows API that expects NUL-terminated UTF-16.
pub fn encode(text: &str) -> io::Result<Vec<u16>> {
    widestring::U16CString::from_str(text)
        .map(widestring::U16CString::into_vec_with_nul)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))
}

/// Decode a NUL-terminated UTF-16 string, replacing unpaired surrogates.
///
/// # Safety
///
/// The pointer must be non-null and readable through the first NUL code unit.
pub unsafe fn decode_lossy(text: *const u16) -> String {
    // SAFETY: the caller provides a readable NUL-terminated UTF-16 string.
    unsafe { widestring::U16CStr::from_ptr_str(text) }.to_string_lossy()
}
