//! Windows process implementation index.
pub mod affinity;
pub mod command;
pub mod cpu_ticks;
pub mod exit;
pub mod inspect;
pub mod metadata;
pub mod open_files;
pub mod signal;
pub mod spawn;
pub mod spawn_helper;
pub mod terminate;
pub mod test_child;

/// Lower CPU and I/O priority for a dedicated background worker.
pub fn lower_current_thread_priority() {
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN,
    };
    // SAFETY: The pseudo-handle refers to this thread and does not need closing.
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN) };
}
