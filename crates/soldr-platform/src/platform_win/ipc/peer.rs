//! Windows peer surface: the owner-only named-pipe server used by the
//! private control endpoint, plus peer-process observation.

use std::ffi::c_void;
use std::io;
use std::ptr::NonNull;
use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;

/// The accepted Windows named-pipe server, held as the concrete tokio
/// type inside the platform tree. The daemon drives it through the
/// facade functions below and the generic async frame codec.
pub type PipeServer = kernal_api::rt::tokio::net::windows::named_pipe::NamedPipeServer;

/// Create the **initial** owner-only named-pipe server instance
/// (`first_pipe_instance = true`; soldr#4688, soldr#5134).
///
/// Called synchronously during endpoint claim *before* route publication so
/// the pipe exists before any client dials and Windows fails a second initial
/// bind under the same name.
pub fn create_initial_owner_only_windows_pipe(endpoint: &str) -> io::Result<PipeServer> {
    create_owner_only_windows_pipe_inner(endpoint, true)
}

/// Create a subsequent accept-loop owner-only named-pipe server instance
/// (`first_pipe_instance = false`; soldr#4688, soldr#5134).
pub fn create_accept_owner_only_windows_pipe(endpoint: &str) -> io::Result<PipeServer> {
    create_owner_only_windows_pipe_inner(endpoint, false)
}

fn create_owner_only_windows_pipe_inner(endpoint: &str, first: bool) -> io::Result<PipeServer> {
    use kernal_api::rt::tokio::net::windows::named_pipe::ServerOptions;

    let descriptor = ParsedPipeSecurityDescriptor::new("D:P(A;;GA;;;OW)(A;;GA;;;SY)")?;
    let mut attributes = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0.as_ptr(),
        bInheritHandle: 0,
    };
    let mut options = ServerOptions::new();
    options
        .first_pipe_instance(first)
        .reject_remote_clients(true);
    // SAFETY: `attributes` and its descriptor remain alive through the create
    // call; Windows copies the descriptor into the new pipe object.
    unsafe {
        options.create_with_security_attributes_raw(
            endpoint,
            std::ptr::addr_of_mut!(attributes).cast(),
        )
    }
}

/// Await a client connection on the server instance. The daemon races
/// this against its shutdown signal so a retiring daemon drops the
/// instance without accepting.
pub async fn pipe_server_connect(server: &mut PipeServer) -> io::Result<()> {
    server.connect().await
}

/// Observe the client process id at the other end of a connected pipe
/// (`GetNamedPipeClientProcessId`). Best-effort telemetry: a failure
/// yields `None` and the peer is reported unknown.
#[expect(
    clippy::upper_case_acronyms,
    non_snake_case,
    reason = "Win32 FFI type and function spelling"
)]
pub fn peer_identity_of_pipe_server(server: &mut PipeServer) -> Option<u32> {
    use std::os::windows::io::AsRawHandle;
    use std::os::windows::raw::HANDLE;
    type BOOL = i32;
    type DWORD = u32;
    extern "system" {
        fn GetNamedPipeClientProcessId(pipe: HANDLE, client_pid: *mut DWORD) -> BOOL;
    }

    let mut pid = 0;
    // SAFETY: `server` owns a connected server handle for the duration of
    // the call and `pid` is a writable DWORD. Failure is best-effort
    // telemetry and intentionally becomes an unknown identity.
    if unsafe { GetNamedPipeClientProcessId(server.as_raw_handle(), &mut pid) } == 0 {
        return None;
    }
    Some(pid)
}

/// Resolve the executable path of `pid`, used to attribute a shutdown
/// request to the requesting process. `None` when the process cannot be
/// opened or its image name queried (already exited, access denied).
#[expect(
    clippy::upper_case_acronyms,
    non_snake_case,
    reason = "Win32 FFI type and function spelling"
)]
pub fn process_executable(pid: u32) -> Option<String> {
    use std::os::windows::raw::HANDLE;
    type BOOL = i32;
    type DWORD = u32;
    type WCHAR = u16;
    const PROCESS_QUERY_LIMITED_INFORMATION: DWORD = 0x1000;
    extern "system" {
        fn OpenProcess(desired_access: DWORD, inherit: BOOL, pid: DWORD) -> HANDLE;
        fn QueryFullProcessImageNameW(
            process: HANDLE,
            flags: DWORD,
            exe_name: *mut WCHAR,
            size: *mut DWORD,
        ) -> BOOL;
        fn CloseHandle(handle: HANDLE) -> BOOL;
    }

    // 32,767 UTF-16 code units is Windows' extended-path upper bound.
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if process.is_null() {
        return None;
    }
    let mut path = vec![0_u16; 32_767];
    let mut len = path.len() as DWORD;
    // SAFETY: `process` is closed below; `path` has `len` writable WCHARs.
    let ok = unsafe { QueryFullProcessImageNameW(process, 0, path.as_mut_ptr(), &mut len) };
    unsafe { CloseHandle(process) };
    (ok != 0).then(|| String::from_utf16_lossy(&path[..len as usize]))
}

pub(super) fn pipe_security_descriptor(
    sddl: &str,
) -> io::Result<kernal_api::ipc::raw::os::windows::security_descriptor::SecurityDescriptor> {
    use kernal_api::ipc::raw::os::windows::security_descriptor::{
        AsSecurityDescriptorExt, BorrowedSecurityDescriptor,
    };
    let descriptor = ParsedPipeSecurityDescriptor::new(sddl)?;
    // SAFETY: the parsed descriptor remains alive until the owned copy is made.
    unsafe { BorrowedSecurityDescriptor::from_ptr(descriptor.0.as_ptr()) }.to_owned_sd()
}

struct ParsedPipeSecurityDescriptor(NonNull<c_void>);

impl ParsedPipeSecurityDescriptor {
    fn new(sddl: &str) -> io::Result<Self> {
        let wide = kernal_api::fs::windows_strings::encode(sddl)?;
        let mut descriptor = std::ptr::null_mut();
        // SAFETY: the text is NUL-terminated and the output pointer is writable.
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                wide.as_ptr(),
                1,
                &mut descriptor,
                std::ptr::null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        NonNull::new(descriptor)
            .map(Self)
            .ok_or_else(|| io::Error::other("Windows returned a null security descriptor"))
    }
}

impl Drop for ParsedPipeSecurityDescriptor {
    fn drop(&mut self) {
        // SAFETY: the parser allocated this descriptor with LocalAlloc.
        unsafe { LocalFree(self.0.as_ptr()) };
    }
}
