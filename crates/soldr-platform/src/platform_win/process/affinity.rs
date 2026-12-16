//! Windows process CPU affinity widening (soldr#4000).
//!
//! When a long-lived broker or daemon is launched from a CPU-pinned parent
//! scope, it inherits a restricted process affinity mask and resolves
//! `available_parallelism()` to that pin. Resetting the process affinity mask
//! to the OS system mask restores full host parallelism on startup.

use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetProcessAffinityMask, SetProcessAffinityMask,
};

/// What [`widen_cpu_affinity`] observed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AffinityReset {
    /// CPUs the calling process could run on before the reset.
    pub before: usize,
    /// CPUs the calling process can run on after the reset.
    pub after: usize,
}

/// Widen this process's CPU affinity mask to the full system mask when it is
/// narrower than the system mask (soldr#4000).
pub fn widen_cpu_affinity() -> Option<AffinityReset> {
    // SAFETY: `GetCurrentProcess()` returns a pseudo-handle valid for the
    // lifetime of the process; both out pointers are valid stack locals.
    unsafe {
        let process = GetCurrentProcess();
        let mut proc_mask: usize = 0;
        let mut sys_mask: usize = 0;
        if GetProcessAffinityMask(process, &mut proc_mask, &mut sys_mask) == 0 {
            return None;
        }
        let before = proc_mask.count_ones() as usize;
        let after = sys_mask.count_ones() as usize;
        if after <= before || sys_mask == 0 {
            return None;
        }
        if SetProcessAffinityMask(process, sys_mask) == 0 {
            return None;
        }
        Some(AffinityReset { before, after })
    }
}
