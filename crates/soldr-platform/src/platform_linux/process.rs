//! Linux process implementation index.
pub mod affinity;
pub mod child_termination;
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
    // SAFETY: Linux's zero ID selects the calling thread for both operations.
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, 0, 19);
        // IOPRIO_WHO_PROCESS = 1, IOPRIO_CLASS_IDLE = 3.
        libc::syscall(libc::SYS_ioprio_set, 1, 0, 3 << 13);
    }
}
