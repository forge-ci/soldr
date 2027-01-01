//! Host-specific process metadata.

use crate::process::metadata::ProcessEntry;
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};

struct SnapshotHandle(HANDLE);

impl Drop for SnapshotHandle {
    fn drop(&mut self) {
        // SAFETY: `self.0` is a valid handle returned by `CreateToolhelp32Snapshot`
        // and is closed exactly once here.
        unsafe {
            CloseHandle(self.0);
        }
    }
}

/// Enumerate live processes via ToolHelp without opening per-process handles.
///
/// The kernal-api snapshot calls `sysinfo::System::new_all()`, which initializes
/// PDH CPU counters and opens every process to query memory and PEB metadata
/// that callers immediately discard. On Windows ARM64 that full scan can exceed
/// 15 s during `soldr doctor` (soldr#4992). A single ToolHelp snapshot provides
/// `(pid, parent_pid, image_name)` in milliseconds.
pub fn snapshot() -> Vec<ProcessEntry> {
    // SAFETY: `TH32CS_SNAPPROCESS` with pid 0 snapshots all processes; the
    // handle is validated before wrapping in `SnapshotHandle`.
    let handle = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if handle == INVALID_HANDLE_VALUE || handle.is_null() {
        return Vec::new();
    }
    let handle = SnapshotHandle(handle);

    let mut entries = Vec::new();
    // SAFETY: `PROCESSENTRY32W` is plain-old-data; Win32 requires it zeroed
    // with `dwSize` set before calling `Process32FirstW`.
    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;

    // SAFETY: `handle.0` is valid and `entry` is properly sized; the API fills
    // `entry` in-place.
    let mut ok = unsafe { Process32FirstW(handle.0, &mut entry) };
    while ok != 0 {
        if entry.th32ProcessID != 0 {
            entries.push(ProcessEntry {
                pid: entry.th32ProcessID,
                parent_pid: (entry.th32ParentProcessID != 0).then_some(entry.th32ParentProcessID),
                name: image_name_from_entry(&entry.szExeFile),
                running: true,
            });
        }
        // SAFETY: same invariants as `Process32FirstW`; advances the snapshot.
        ok = unsafe { Process32NextW(handle.0, &mut entry) };
    }

    entries
}

/// Decode a NUL-terminated UTF-16 `szExeFile` buffer into a Rust `String`.
fn image_name_from_entry(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

/// Whole Unix seconds, as stored by previous Soldr releases in broker leases.
pub fn start_time_unix(pid: u32) -> Option<u64> {
    let token = super::inspect::process_start_token(pid)?;
    // FILETIME uses 100 ns intervals since 1601-01-01.
    (token / 10_000_000).checked_sub(11_644_473_600)
}

/// Read argv and any available environment entries for this process.
pub fn arguments_and_environment(pid: u32) -> (Vec<String>, Vec<String>) {
    // The process environment is private on Windows. The inventory can
    // still infer the home of installed brokers and daemons from their path.
    (windows_arguments(pid).unwrap_or_default(), Vec::new())
}

fn windows_arguments(pid: u32) -> Option<Vec<String>> {
    use windows_sys::Win32::{Foundation::LocalFree, UI::Shell::CommandLineToArgvW};

    let cmd = kernal_api::platform::process::read_process_cmdline(pid).ok()?;
    if cmd.is_empty() {
        return None;
    }
    let wide = kernal_api::fs::windows_strings::encode(&cmd).ok()?;
    let mut argc = 0;
    // SAFETY: wide is NUL-terminated and argc is a writable output.
    let argv = unsafe { CommandLineToArgvW(wide.as_ptr(), &mut argc) };
    if argv.is_null() {
        return None;
    }
    // SAFETY: the API returns argc pointers to NUL-terminated strings in an
    // allocation owned by this call. All strings are copied before LocalFree.
    let args = unsafe {
        let args = std::slice::from_raw_parts(argv, argc as usize)
            .iter()
            .map(|&arg| kernal_api::fs::windows_strings::decode_lossy(arg))
            .collect();
        LocalFree(argv.cast());
        args
    };
    Some(args)
}

/// Mapped files are not enumerated here; the image path covers a running shim.
pub fn mapped_paths(_pid: u32) -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::image_name_from_entry;

    #[test]
    fn image_name_stops_at_first_nul_and_handles_full_buffer() {
        let mut buf = [0u16; 16];
        let name: Vec<u16> = "soldr.exe".encode_utf16().collect();
        buf[..name.len()].copy_from_slice(&name);
        buf[name.len() + 1] = u16::from(b'X');
        assert_eq!(image_name_from_entry(&buf), "soldr.exe");

        let full: Vec<u16> = "soldr-broker.exe".encode_utf16().collect();
        assert_eq!(image_name_from_entry(&full), "soldr-broker.exe");

        assert_eq!(image_name_from_entry(&[0u16; 4]), "");
    }
}
