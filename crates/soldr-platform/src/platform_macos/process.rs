//! macOS process implementation index.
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
    unsafe extern "C" {
        fn pthread_set_qos_class_self_np(qos_class: u32, relative_priority: i32) -> i32;
    }
    // SAFETY: QOS_CLASS_BACKGROUND (0x09) and relative priority zero are valid.
    unsafe { pthread_set_qos_class_self_np(0x09, 0) };
}
