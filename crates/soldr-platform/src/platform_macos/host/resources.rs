//! macOS host resources: CPU topology via sysctl, available memory via Mach. The Win32
//! process/commit probes have no macOS analogue and answer `None`.

use std::sync::OnceLock;

/// cgroup v2 is a Linux facility.
pub fn cgroup_v2_dir() -> Option<std::path::PathBuf> {
    None
}

/// Physical CPU cores on this machine, or `None` when the topology could
/// not be read. Memoized: the daemon asks once at startup.
pub fn physical_cores() -> Option<usize> {
    static CACHED: OnceLock<Option<usize>> = OnceLock::new();
    *CACHED.get_or_init(|| detect_cores().filter(|cores| *cores > 0))
}

/// `hw.physicalcpu` is the count for *this* process's allowed set,
/// which is what we want; `hw.physicalcpu_max` would ignore a
/// restricted CPU affinity.
fn detect_cores() -> Option<usize> {
    use crate::platform::ops::host::{parse_sysctl_positive_usize, HostOpsClient, SysctlKey};
    use crate::platform::ops::{CommandRunner as _, SystemRunner};

    let plan = HostOpsClient::new().plan_macos_sysctl(SysctlKey::HwPhysicalCpu);
    let output = SystemRunner::new().execute(&plan).ok()?;
    if !output.success() {
        return None;
    }
    let stdout = output.stdout_utf8(plan.context()).ok()?;
    parse_sysctl_positive_usize(stdout).ok()
}

/// The ToolHelp process walk is Windows-only; macOS callers get `None`
/// and keep only their neutral fields.
pub fn process_table() -> Option<Vec<(u32, String)>> {
    None
}

/// `GlobalMemoryStatusEx` is Windows-only; macOS callers get `None`.
pub fn commit_charge_mb() -> Option<(u64, u64)> {
    None
}

/// Memory the kernel could hand to a new process without paging, in bytes:
/// free + inactive + speculative + purgeable pages (soldr#2885). macOS has no
/// `/proc/meminfo`, so this is its counterpart of Linux's `MemAvailable`.
/// `None` when the kernel refuses the query -- never a guessed zero.
///
/// Read with `host_statistics64` directly rather than by running
/// `/usr/bin/vm_stat` (soldr#3427): the subprocess probe returned `None` in
/// every macOS Recovery replay while the Recovery harness itself reads memory
/// through `sysctl` because tools may be missing there. The Mach call needs no
/// file on disk.
pub fn available_physical_memory_bytes() -> Option<u64> {
    probe_available_memory().ok()
}

/// Shared Mach host port for `host_statistics` / `host_statistics64`.
///
/// `mach_host_self` hands out a fresh send right on every call, so take it
/// once instead of leaking one per probe.
pub(crate) fn mach_host_port() -> libc::mach_port_t {
    static HOST: OnceLock<libc::mach_port_t> = OnceLock::new();
    // SAFETY: `mach_host_self` takes no arguments and only returns a port name.
    // `libc` marks the Mach bindings deprecated in favor of the `mach2` crate;
    // a new third-party dependency for one call is not worth it, and the
    // symbol is stable system API.
    #[expect(
        deprecated,
        reason = "libc::mach_host_self is stable macOS system API without adding mach2 dep"
    )]
    *HOST.get_or_init(|| unsafe { libc::mach_host_self() })
}

/// Total physical RAM installed on this macOS host (`hw.memsize`), in bytes.
/// Memoized: physical memory size does not change during daemon lifetime.
pub(crate) fn total_physical_memory_bytes() -> Option<u64> {
    static TOTAL: OnceLock<Option<u64>> = OnceLock::new();
    *TOTAL.get_or_init(|| {
        let mut memsize: u64 = 0;
        let mut len = std::mem::size_of::<u64>();
        // SAFETY: `hw.memsize` is a NUL-terminated static C string, `memsize`
        // points to `len` writable bytes of aligned storage, and `sysctlbyname`
        // writes at most `len` bytes when `oldp` is non-null and `newp` is null.
        let rc = unsafe {
            libc::sysctlbyname(
                c"hw.memsize".as_ptr(),
                (&raw mut memsize).cast::<libc::c_void>(),
                &raw mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        (rc == 0 && len == std::mem::size_of::<u64>() && memsize > 0).then_some(memsize)
    })
}

/// Typed failure when probing macOS available physical memory (soldr#5753).
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum MemoryProbeError {
    /// `host_statistics64(HOST_VM_INFO64)` returned a non-success Mach code.
    #[error("host_statistics64 failed: kern_return_t {0}")]
    HostStatisticsFailed(libc::kern_return_t),
    /// Reclaimable page counts summed to zero or overflowed.
    #[error("host_statistics64 reported no reclaimable pages")]
    NoReclaimablePages,
}

/// [`available_physical_memory_bytes`] with the reason for a `None`.
pub fn probe_available_memory() -> Result<u64, MemoryProbeError> {
    let host = mach_host_port();
    let mut stats = std::mem::MaybeUninit::<libc::vm_statistics64>::zeroed();
    let mut count = libc::HOST_VM_INFO64_COUNT;
    // SAFETY: `stats` provides `count` 32-bit words of storage for the
    // HOST_VM_INFO64 flavor, exactly as `HOST_VM_INFO64_COUNT` states.
    let status = unsafe {
        libc::host_statistics64(
            host,
            libc::HOST_VM_INFO64,
            stats.as_mut_ptr().cast::<libc::integer_t>(),
            &mut count,
        )
    };
    if status != libc::KERN_SUCCESS {
        return Err(MemoryProbeError::HostStatisticsFailed(status));
    }
    // SAFETY: the successful call initialized the structure.
    let stats = unsafe { stats.assume_init() };
    // SAFETY: `vm_page_size` is a plain integer the system library initializes
    // before `main`.
    let page_size = unsafe { libc::vm_page_size } as u64;
    available_bytes(
        [
            stats.free_count,
            stats.inactive_count,
            stats.speculative_count,
            stats.purgeable_count,
        ]
        .map(u64::from),
        page_size,
    )
    .ok_or(MemoryProbeError::NoReclaimablePages)
}

/// Sum the reclaimable page classes and scale by the page size. `None` when
/// the total is zero or overflows, which is unreadable rather than "no memory".
fn available_bytes(page_counts: [u64; 4], page_size: u64) -> Option<u64> {
    let pages = page_counts
        .iter()
        .try_fold(0u64, |total, count| total.checked_add(*count))?;
    if pages == 0 {
        return None;
    }
    pages.checked_mul(page_size)
}

/// Per-process memory usage breakdown for `pid`, in bytes (soldr#5009).
///
/// `private_bytes` is the physical footprint, which leaves out clean
/// file-backed pages: `ps` counts them, so a broker that had only mapped a
/// large executable used to breach the memory ceiling (soldr#5307). It falls
/// back to the total when the kernel refuses the reading.
pub fn process_memory_usage(pid: u32) -> Option<crate::host::resources::ProcessMemoryUsage> {
    let vm_rss_bytes = process_rss_bytes(pid)?;
    Some(crate::host::resources::ProcessMemoryUsage {
        vm_rss_bytes,
        private_bytes: phys_footprint_bytes(pid).unwrap_or(vm_rss_bytes),
        rss_anon_bytes: None,
        rss_file_bytes: None,
        rss_shmem_bytes: None,
    })
}

/// Physical footprint of `pid` in bytes, from `proc_pid_rusage`: anonymous,
/// compressed and dirty memory charged to the process. `None` if the process
/// has exited or belongs to another user.
fn phys_footprint_bytes(pid: u32) -> Option<u64> {
    let pid = libc::c_int::try_from(pid).ok()?;
    let mut info = std::mem::MaybeUninit::<libc::rusage_info_v4>::zeroed();
    // SAFETY: `info` is writable storage of exactly the type that the
    // `RUSAGE_INFO_V4` flavor fills.
    let status =
        unsafe { libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V4, info.as_mut_ptr().cast()) };
    if status != 0 {
        return None;
    }
    // SAFETY: the storage was zeroed, and the successful call filled it.
    Some(unsafe { info.assume_init() }.ri_phys_footprint)
}

/// Resident set size for `pid`, in bytes.
///
/// Shells out to `ps` rather than the `mach_task_self`/`task_info` FFI
/// pair: this file's `detect_cores` already establishes that a one-shot
/// subprocess probe is an accepted pattern here, and `ps -o rss=` needs no
/// new FFI surface or `libc` struct layout to keep in sync with the SDK.
/// `ps` reports `rss` in kB. `None` if the process has exited or the
/// subprocess could not be run.
pub fn process_rss_bytes(pid: u32) -> Option<u64> {
    use crate::platform::ops::process::{parse_ps_rss_bytes, ProcessId, ProcessOpsClient};
    use crate::platform::ops::{CommandRunner as _, SystemRunner};

    let pid = ProcessId::new(pid).ok()?;
    let plan = ProcessOpsClient::new().plan_ps_rss(pid);
    let output = SystemRunner::new().execute(&plan).ok()?;
    if !output.success() {
        return None;
    }
    let stdout = output.stdout_utf8(plan.context()).ok()?;
    parse_ps_rss_bytes(stdout).ok().flatten()
}

#[cfg(test)]
mod available_memory_tests {
    use super::*;

    #[test]
    fn reclaimable_page_classes_are_summed_and_scaled() {
        assert_eq!(available_bytes([10, 20, 3, 2], 16384), Some(35 * 16384));
    }

    #[test]
    fn an_unreadable_total_is_none_not_zero() {
        assert_eq!(available_bytes([0, 0, 0, 0], 16384), None);
        assert_eq!(available_bytes([u64::MAX, 1, 0, 0], 16384), None);
        assert_eq!(available_bytes([u64::MAX, 0, 0, 0], 16384), None);
    }

    #[test]
    fn live_mach_probe_reports_nonzero_available_memory() {
        let available = probe_available_memory().unwrap_or_else(|why| panic!("probe: {why}"));
        assert!(available > 0);
    }
}

#[cfg(test)]
mod process_memory_tests {
    use super::*;
    use std::os::fd::AsRawFd;

    const MAPPED_BYTES: usize = 128 * 1024 * 1024;

    /// soldr#5307: resident pages of a mapped file count towards the total,
    /// never towards the private figure that the memory ceiling enforces.
    #[test]
    fn a_mapped_file_is_resident_but_not_private() {
        let path =
            std::env::temp_dir().join(format!("soldr-phys-footprint-{}", std::process::id()));
        std::fs::write(&path, vec![1_u8; MAPPED_BYTES]).expect("write the file to map");
        let file = std::fs::File::open(&path).expect("open the file to map");
        let before = process_memory_usage(std::process::id()).expect("usage before mapping");

        // SAFETY: a fresh read-only mapping of a file at least this long.
        let mapping = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                MAPPED_BYTES,
                libc::PROT_READ,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        assert_ne!(mapping, libc::MAP_FAILED, "map the file");
        // SAFETY: the mapping is live, readable and `MAPPED_BYTES` long.
        let bytes = unsafe { std::slice::from_raw_parts(mapping.cast::<u8>(), MAPPED_BYTES) };
        let touched: u64 = bytes.iter().step_by(4096).map(|b| u64::from(*b)).sum();
        assert_eq!(touched, (MAPPED_BYTES / 4096) as u64);
        let after = process_memory_usage(std::process::id()).expect("usage while mapped");

        // SAFETY: unmaps exactly the mapping made above; `bytes` is not used again.
        assert_eq!(unsafe { libc::munmap(mapping, MAPPED_BYTES) }, 0);
        std::fs::remove_file(&path).expect("remove the mapped file");

        let half = (MAPPED_BYTES / 2) as u64;
        assert!(
            after.vm_rss_bytes > before.vm_rss_bytes + half,
            "the mapping must be resident: {before:?} -> {after:?}"
        );
        assert!(
            after.private_bytes < before.private_bytes + half,
            "a clean file mapping must not count as private: {before:?} -> {after:?}"
        );
    }

    #[test]
    fn only_a_real_process_has_a_footprint() {
        assert_eq!(phys_footprint_bytes(u32::MAX), None);
        assert!(phys_footprint_bytes(std::process::id()).is_some_and(|bytes| bytes > 0));
    }
}
