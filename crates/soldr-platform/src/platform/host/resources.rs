//! Physical CPU topology and host memory/process pressure.

use serde::{Deserialize, Serialize};
use std::path::Path;

/// Private non-file resident memory (`RssAnon + RssShmem` on Linux,
/// `PrivateUsage` on Windows, `phys_footprint` on macOS, soldr#5009).
///
/// Distinct from [`TotalRssBytes`] and [`FileMappedBytes`] so memory ceilings
/// enforced against private heap/anonymous memory cannot accidentally be passed
/// file-backed `VmRSS` totals at compile time (soldr#5136).
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct PrivateAnonBytes(u64);

impl PrivateAnonBytes {
    /// Wrap a private non-file resident memory measurement in bytes.
    #[must_use]
    pub const fn new(bytes: u64) -> Self {
        Self(bytes)
    }

    /// Convert a KiB measurement (e.g. from Linux `/proc/<pid>/status`) to bytes.
    #[must_use]
    pub const fn from_kib(kib: u64) -> Self {
        Self(kib.saturating_mul(1024))
    }

    /// Return the raw byte count.
    #[must_use]
    pub const fn as_bytes(self) -> u64 {
        self.0
    }
}

/// File-backed resident memory (`RssFile` on Linux, soldr#5009 / soldr#5136).
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct FileMappedBytes(u64);

impl FileMappedBytes {
    /// Wrap a file-backed resident memory measurement in bytes.
    #[must_use]
    pub const fn new(bytes: u64) -> Self {
        Self(bytes)
    }

    /// Convert a KiB measurement to bytes.
    #[must_use]
    pub const fn from_kib(kib: u64) -> Self {
        Self(kib.saturating_mul(1024))
    }

    /// Return the raw byte count.
    #[must_use]
    pub const fn as_bytes(self) -> u64 {
        self.0
    }
}

/// Total resident set size (`VmRSS` on Linux, `WorkingSetSize` on Windows,
/// `ps -o rss=` on macOS, soldr#5009 / soldr#5136).
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct TotalRssBytes(u64);

impl TotalRssBytes {
    /// Wrap a total resident set size measurement in bytes.
    #[must_use]
    pub const fn new(bytes: u64) -> Self {
        Self(bytes)
    }

    /// Convert a KiB measurement to bytes.
    #[must_use]
    pub const fn from_kib(kib: u64) -> Self {
        Self(kib.saturating_mul(1024))
    }

    /// Return the raw byte count.
    #[must_use]
    pub const fn as_bytes(self) -> u64 {
        self.0
    }
}

/// Per-process memory usage breakdown returned by [`process_memory_usage`].
///
/// The daemon/broker RSS ceiling watchdog (`SOLDR_DAEMON_RSS_CEILING_BYTES`,
/// soldr#5009) enforces against [`Self::private_bytes`] so clean read-only
/// file mappings (such as large unstripped binaries or SQLite
/// `PRAGMA mmap_size` regions) do not trigger false memory-ceiling breaches,
/// while preserving [`Self::vm_rss_bytes`] and Linux's `Rss*` breakdown for
/// status reporting and breach forensics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessMemoryUsage {
    /// Total resident set size (`VmRSS` on Linux, `WorkingSetSize` on Windows,
    /// `ps -o rss=` on macOS), in bytes.
    pub vm_rss_bytes: u64,
    /// Private non-file memory enforced by the RSS ceiling watchdog:
    /// `RssAnon + RssShmem` on Linux (falling back to `vm_rss_bytes` when
    /// `/proc/<pid>/status` omits `RssAnon`), `PrivateUsage` on Windows, and
    /// `phys_footprint` on macOS (soldr#5307; `vm_rss_bytes` if unreadable).
    pub private_bytes: u64,
    /// Linux `RssAnon` (resident anonymous memory) in bytes, when available.
    pub rss_anon_bytes: Option<u64>,
    /// Linux `RssFile` (resident file-backed mappings) in bytes, when available.
    pub rss_file_bytes: Option<u64>,
    /// Linux `RssShmem` (resident shared memory) in bytes, when available.
    pub rss_shmem_bytes: Option<u64>,
}

impl ProcessMemoryUsage {
    /// Typed private non-file memory enforced against RSS ceilings.
    #[must_use]
    pub const fn private_anon(&self) -> PrivateAnonBytes {
        PrivateAnonBytes::new(self.private_bytes)
    }

    /// Typed total resident set size (`VmRSS` / `WorkingSetSize`).
    #[must_use]
    pub const fn total_rss(&self) -> TotalRssBytes {
        TotalRssBytes::new(self.vm_rss_bytes)
    }

    /// Typed file-backed resident memory (`RssFile`) when reported by the OS.
    #[must_use]
    pub fn file_mapped(&self) -> Option<FileMappedBytes> {
        self.rss_file_bytes.map(FileMappedBytes::new)
    }
}

/// `process_rss_bytes(pid)` reads one process's resident set size in bytes.
/// It is the per-process counterpart to [`HostResourceSnapshot`]'s
/// cgroup-wide fields — added for the daemon RSS ceiling (`SOLDR_DAEMON_RSS_
/// CEILING_BYTES`, see `soldr-daemon`'s maintenance module): a cgroup may
/// not exist at all (no `cgroup_v2_dir()`) or may be shared by more than one
/// process, so `cgroup_current_bytes` cannot answer "how much does *this*
/// daemon actually hold". `None` on a platform/host combination that cannot
/// answer (process gone, unreadable procfs, `ps`/API call failed).
///
/// `process_memory_usage(pid)` extends that probe with the private non-file
/// memory breakdown ([`ProcessMemoryUsage`], soldr#5009) so the ceiling
/// watchdog enforces private memory rather than file-backed page cache.
///
/// `available_physical_memory_bytes()` is the OS-API counterpart of
/// `/proc/meminfo`'s `MemAvailable` on hosts that have no procfs: Windows
/// `ullAvailPhys`, macOS reclaimable pages (`host_statistics64`), and `None` on Linux,
/// whose answer is [`HostResourceSnapshot::system_available_bytes`].
pub use crate::platform_imp::host::resources::{
    available_physical_memory_bytes, cgroup_v2_dir, commit_charge_mb, physical_cores,
    process_memory_usage, process_rss_bytes, process_table,
};

const PROC_MEMINFO: &str = "/proc/meminfo";
const LINUX_THP_ENABLED_PATH: &str = "/sys/kernel/mm/transparent_hugepage/enabled";
pub(crate) const CGROUP_V2_ROOT: &str = "/sys/fs/cgroup";

/// Parse `/sys/kernel/mm/transparent_hugepage/enabled` (e.g. `always [madvise] never`)
/// and return `Some(true)` when Transparent Huge Pages are enabled (`[always]` or
/// `[madvise]`), `Some(false)` when `[never]`, or `None` when unparseable (soldr#4780).
pub fn parse_linux_thp_enabled(text: &str) -> Option<bool> {
    let active = text.split_whitespace().find_map(|tok| {
        tok.strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
    })?;
    match active {
        "always" | "madvise" => Some(true),
        "never" => Some(false),
        _ => None,
    }
}

/// Whether the running Linux kernel allows Transparent Huge Pages (`always` or
/// `madvise`), or `None` on non-Linux hosts or when sysfs is unreadable (soldr#4780).
pub fn linux_thp_enabled() -> Option<bool> {
    if super::facts::os() != super::facts::HostOs::Linux {
        return None;
    }
    let text = read_text(LINUX_THP_ENABLED_PATH)?;
    parse_linux_thp_enabled(&text)
}

/// Optional memory ceiling for Soldr's admission estimates, in MiB.
pub const MEMORY_BUDGET_MIB_ENV: &str = crate::bootstrap_env::EnvKey::SoldrMemoryBudgetMib.name();

/// Return the configured positive memory budget in bytes, if present.
pub fn configured_memory_budget_bytes() -> Option<u64> {
    let mib: u64 = crate::bootstrap_env::EnvKey::SoldrMemoryBudgetMib
        .var()
        .ok()?
        .trim()
        .parse()
        .ok()?;
    mib.checked_mul(1024 * 1024).filter(|bytes| *bytes > 0)
}

/// Available memory for this process, accounting for nested cgroup v2 limits
/// and host availability. On other platforms, use the native memory probe.
pub fn effective_available_memory_bytes() -> Option<u64> {
    available_physical_memory_bytes().or_else(|| {
        let meminfo = read_text(PROC_MEMINFO);
        HostResourceSnapshot::read_admission_memory_at(
            cgroup_v2_dir().as_deref(),
            Path::new(CGROUP_V2_ROOT),
            meminfo.as_deref(),
        )
        .effective_available_memory_bytes()
    })
}

/// One best-effort, portable observation of the resource boundary containing
/// Soldr. Cgroup fields are `None` off Linux or when the controller is not
/// readable; an unreadable value is never interpreted as zero.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostResourceSnapshot {
    /// Bytes charged to the current cgroup (`memory.current`).
    pub cgroup_current_bytes: Option<u64>,
    /// Reclaimable inactive page cache charged to the cgroup
    /// (`inactive_file` in `memory.stat`). Counted in `memory.current`, but
    /// the kernel drops it before reclaiming anon memory (soldr#4012).
    pub cgroup_inactive_file_bytes: Option<u64>,
    /// Lifetime peak bytes charged to the current cgroup (`memory.peak`).
    pub cgroup_peak_bytes: Option<u64>,
    /// Finite cgroup memory limit in bytes (`memory.max`).
    pub cgroup_limit_bytes: Option<u64>,
    /// Whether `memory.max` explicitly reports `max`.
    pub cgroup_limit_unbounded: bool,
    /// Swap bytes charged to the current cgroup (`memory.swap.current`).
    pub cgroup_swap_current_bytes: Option<u64>,
    /// Finite cgroup swap limit in bytes (`memory.swap.max`).
    pub cgroup_swap_limit_bytes: Option<u64>,
    /// Whether `memory.swap.max` explicitly reports `max`.
    pub cgroup_swap_limit_unbounded: bool,
    /// Sum of `oom_kill` and `oom_group_kill` from `memory.events`.
    pub cgroup_oom_kills: Option<u64>,
    /// Processes currently charged to the cgroup (`pids.current`).
    pub cgroup_pids_current: Option<u64>,
    /// Finite process limit for the cgroup (`pids.max`).
    pub cgroup_pids_limit: Option<u64>,
    /// Whether `pids.max` explicitly reports `max`.
    pub cgroup_pids_limit_unbounded: bool,
    /// Host-available memory parsed from `/proc/meminfo`, in bytes.
    pub system_available_bytes: Option<u64>,
}

impl HostResourceSnapshot {
    /// Capture the resource boundary containing this process.
    pub fn capture() -> Self {
        let meminfo = Path::new(PROC_MEMINFO);
        cgroup_v2_dir().map_or_else(
            || Self {
                system_available_bytes: Self::read_available_memory(meminfo),
                ..Self::default()
            },
            |cgroup_dir| Self::read_at(&cgroup_dir, meminfo),
        )
    }

    /// Read a snapshot from explicit fixture paths. This is also useful to
    /// callers observing a delegated cgroup rather than their own.
    pub fn read_at(cgroup_dir: &Path, meminfo_path: &Path) -> Self {
        let events = read_text(cgroup_dir.join("memory.events"));
        let memory = CgroupMemory::read_at(cgroup_dir);
        let (cgroup_swap_limit_bytes, cgroup_swap_limit_unbounded) =
            read_limit(cgroup_dir.join("memory.swap.max"));
        let (cgroup_pids_limit, cgroup_pids_limit_unbounded) =
            read_limit(cgroup_dir.join("pids.max"));
        Self {
            cgroup_current_bytes: memory.current,
            cgroup_inactive_file_bytes: read_text(cgroup_dir.join("memory.stat"))
                .as_deref()
                .and_then(inactive_file),
            cgroup_peak_bytes: read_u64(cgroup_dir.join("memory.peak")),
            cgroup_limit_bytes: memory.limit,
            cgroup_limit_unbounded: memory.unbounded,
            cgroup_swap_current_bytes: read_u64(cgroup_dir.join("memory.swap.current")),
            cgroup_swap_limit_bytes,
            cgroup_swap_limit_unbounded,
            cgroup_oom_kills: events.as_deref().and_then(total_oom_kills),
            cgroup_pids_current: read_u64(cgroup_dir.join("pids.current")),
            cgroup_pids_limit,
            cgroup_pids_limit_unbounded,
            system_available_bytes: Self::read_available_memory(meminfo_path),
        }
    }

    /// Strict bytes remaining under a finite cgroup limit, including page cache
    /// in the usage charged by the kernel.
    pub fn cgroup_memory_remaining_bytes(&self) -> Option<u64> {
        Some(
            self.cgroup_limit_bytes?
                .saturating_sub(self.cgroup_current_bytes?),
        )
    }

    /// Available memory constrained by both the host and the cgroup.
    /// Reclaimable inactive page cache (`memory.stat` `inactive_file`,
    /// soldr#4012) is excluded from cgroup usage so build I/O does not starve
    /// admission. An unbounded or unavailable cgroup boundary falls back to
    /// the host.
    pub fn effective_available_memory_bytes(&self) -> Option<u64> {
        match (self.system_available_bytes, self.cgroup_headroom()) {
            (Some(host), Some(cgroup)) => Some(host.min(cgroup)),
            (host, cgroup) => host.or(cgroup),
        }
    }

    /// Sample only the memory fields used by adaptive admission. A parent
    /// cgroup may run out of memory even when the leaf has no limit of its own,
    /// and a finite `memory.high` throttles before `memory.max` OOM-kills.
    pub(crate) fn read_admission_memory_at(
        cgroup_dir: Option<&Path>,
        cgroup_root: &Path,
        meminfo: Option<&str>,
    ) -> Self {
        let mut snapshot = Self {
            system_available_bytes: meminfo.and_then(mem_available),
            ..Self::default()
        };
        if let Some(dir) = cgroup_dir {
            for ancestor in dir
                .ancestors()
                .take_while(|path| path.starts_with(cgroup_root))
            {
                let memory = CgroupMemory::read_admission_at(ancestor);
                if let Some((limit, current)) = memory.limit.zip(memory.current) {
                    let used = current.saturating_sub(memory.inactive_file.unwrap_or(0));
                    let headroom = limit.saturating_sub(used);
                    if snapshot
                        .cgroup_headroom()
                        .is_none_or(|existing| headroom < existing)
                    {
                        snapshot.cgroup_limit_bytes = Some(limit);
                        snapshot.cgroup_current_bytes = Some(current);
                        snapshot.cgroup_inactive_file_bytes = memory.inactive_file;
                    }
                }
            }
        }
        snapshot
    }

    fn read_available_memory(meminfo_path: &Path) -> Option<u64> {
        read_text(meminfo_path).as_deref().and_then(mem_available)
    }

    /// Return finite cgroup memory headroom, saturating at zero.
    ///
    /// Reclaimable inactive page cache does not count as used: build I/O
    /// grows `memory.current` with file cache the kernel drops on demand, and
    /// counting it starved admission until the daemon restarted (soldr#4012).
    pub fn cgroup_headroom(&self) -> Option<u64> {
        let current = self.cgroup_current_bytes?;
        let used = current.saturating_sub(self.cgroup_inactive_file_bytes.unwrap_or(0));
        Some(self.cgroup_limit_bytes?.saturating_sub(used))
    }

    /// Tightest reclaim-aware headroom across this cgroup and its ancestors,
    /// considering both finite `memory.max` and finite `memory.high` ceilings.
    ///
    /// A runner lane slice (e.g. `gh-lane-forge_ci.slice`) often sets a finite
    /// `MemoryHigh` while leaving `memory.max=max`; walking ancestors ensures
    /// child test admission respects that ceiling whenever it is visible in
    /// the current cgroup namespace.
    pub fn capture_ancestor_headroom() -> Option<u64> {
        let dir = cgroup_v2_dir()?;
        Self::ancestor_headroom_at(&dir, Path::new(CGROUP_V2_ROOT))
    }

    /// Walk `cgroup_dir` up to `cgroup_root` and return the tightest
    /// reclaim-aware headroom across finite `memory.max` and `memory.high`.
    pub fn ancestor_headroom_at(cgroup_dir: &Path, cgroup_root: &Path) -> Option<u64> {
        let mut tightest: Option<u64> = None;
        for ancestor in cgroup_dir
            .ancestors()
            .take_while(|path| path.starts_with(cgroup_root))
        {
            let memory = CgroupMemory::read_at(ancestor);
            let (high, _) = read_limit(ancestor.join("memory.high"));
            let ceiling = match (memory.limit, high) {
                (Some(max), Some(high)) => Some(max.min(high)),
                (limit, high) => limit.or(high),
            };
            let Some((ceiling, current)) = ceiling.zip(memory.current) else {
                continue;
            };
            let inactive = read_text(ancestor.join("memory.stat"))
                .as_deref()
                .and_then(inactive_file)
                .unwrap_or(0);
            let headroom = ceiling.saturating_sub(current.saturating_sub(inactive));
            tightest = Some(tightest.map_or(headroom, |prev| prev.min(headroom)));
        }
        tightest
    }
}

struct CgroupMemory {
    current: Option<u64>,
    inactive_file: Option<u64>,
    limit: Option<u64>,
    unbounded: bool,
}

impl CgroupMemory {
    fn read_at(dir: &Path) -> Self {
        let (limit, unbounded) = read_limit(dir.join("memory.max"));
        Self {
            current: read_u64(dir.join("memory.current")),
            inactive_file: None,
            limit,
            unbounded,
        }
    }

    fn read_admission_at(dir: &Path) -> Self {
        let (max_limit, unbounded) = read_limit(dir.join("memory.max"));
        let (high_limit, _) = read_limit(dir.join("memory.high"));
        let limit = match (max_limit, high_limit) {
            (Some(max), Some(high)) => Some(max.min(high)),
            (max, high) => max.or(high),
        };
        Self {
            current: read_u64(dir.join("memory.current")),
            inactive_file: read_text(dir.join("memory.stat"))
                .as_deref()
                .and_then(inactive_file),
            limit,
            unbounded,
        }
    }
}

fn read_text(path: impl AsRef<Path>) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

fn read_u64(path: impl AsRef<Path>) -> Option<u64> {
    read_text(path)?.trim().parse().ok()
}

fn read_limit(path: impl AsRef<Path>) -> (Option<u64>, bool) {
    let Some(raw) = read_text(path) else {
        return (None, false);
    };
    match raw.trim() {
        "max" => (None, true),
        raw => (raw.parse().ok(), false),
    }
}

fn mem_available(raw: &str) -> Option<u64> {
    meminfo_bytes(raw, "MemAvailable:")
}

pub(crate) fn meminfo_bytes(raw: &str, field: &str) -> Option<u64> {
    raw.lines().find_map(|line| {
        let value = line.strip_prefix(field)?;
        value
            .split_whitespace()
            .next()?
            .parse::<u64>()
            .ok()?
            .checked_mul(1024)
    })
}

/// Clean reclaimable file cache from a cgroup `memory.stat` (soldr#4740):
/// `file - shmem - file_dirty - file_writeback`, so clean `active_file` counts
/// as headroom too while `anon`, dirty and writeback pages stay charged as used.
/// The kernel's `file` includes tmpfs pages (`shmem`), which it cannot drop
/// (soldr#5373).
/// Falls back to `inactive_file` when the kernel reports no `file` total.
fn inactive_file(raw: &str) -> Option<u64> {
    let field = |name: &str| -> Option<u64> {
        raw.lines().find_map(|line| {
            let mut fields = line.split_whitespace();
            (fields.next()? == name).then_some(())?;
            fields.next()?.parse().ok()
        })
    };
    match field("file") {
        Some(file) => Some(
            file.saturating_sub(field("shmem").unwrap_or(0))
                .saturating_sub(field("file_dirty").unwrap_or(0))
                .saturating_sub(field("file_writeback").unwrap_or(0)),
        ),
        None => field("inactive_file"),
    }
}

fn total_oom_kills(raw: &str) -> Option<u64> {
    let mut total = None;
    for line in raw.lines() {
        let mut fields = line.split_whitespace();
        let (Some(name), Some(value)) = (fields.next(), fields.next()) else {
            continue;
        };
        if name != "oom_kill" && name != "oom_group_kill" {
            continue;
        }
        if let Ok(value) = value.parse::<u64>() {
            total = Some(total.unwrap_or(0u64).saturating_add(value));
        }
    }
    total
}

#[cfg(test)]
mod snapshot_tests {
    use super::*;

    #[test]
    fn snapshot_canonically_captures_memory_swap_pids_and_group_oom_kills() {
        let dir = kernal_api::fs::TemporaryDirectory::new().expect("cgroup fixture");
        for (name, value) in [
            ("memory.current", "1073741824\n"),
            ("memory.peak", "4294967296\n"),
            ("memory.max", "8589934592\n"),
            ("memory.swap.current", "536870912\n"),
            ("memory.swap.max", "2147483648\n"),
            ("pids.current", "37\n"),
            ("pids.max", "512\n"),
            ("memory.events", "oom_kill 1\noom_group_kill 2\n"),
        ] {
            std::fs::write(dir.path().join(name), value).unwrap();
        }
        let meminfo = dir.path().join("meminfo");
        std::fs::write(&meminfo, "MemAvailable: 7000000 kB\n").unwrap();

        let snapshot = HostResourceSnapshot::read_at(dir.path(), &meminfo);
        assert_eq!(snapshot.cgroup_current_bytes, Some(1 << 30));
        assert_eq!(snapshot.cgroup_peak_bytes, Some(4 << 30));
        assert_eq!(snapshot.cgroup_limit_bytes, Some(8 << 30));
        assert_eq!(snapshot.cgroup_swap_current_bytes, Some(1 << 29));
        assert_eq!(snapshot.cgroup_swap_limit_bytes, Some(2 << 30));
        assert_eq!(snapshot.cgroup_oom_kills, Some(3));
        assert_eq!(snapshot.cgroup_pids_current, Some(37));
        assert_eq!(snapshot.cgroup_pids_limit, Some(512));
        assert_eq!(snapshot.system_available_bytes, Some(7_000_000 * 1024));
    }

    #[test]
    fn max_is_unbounded_and_missing_oom_keys_are_unknown() {
        let dir = kernal_api::fs::TemporaryDirectory::new().expect("cgroup fixture");
        std::fs::write(dir.path().join("memory.max"), "max\n").unwrap();
        std::fs::write(dir.path().join("memory.events"), "oom 4\n").unwrap();
        let snapshot = HostResourceSnapshot::read_at(dir.path(), &dir.path().join("missing"));
        assert!(snapshot.cgroup_limit_unbounded);
        assert_eq!(snapshot.cgroup_oom_kills, None);
    }

    #[test]
    fn inactive_page_cache_is_headroom_not_usage() {
        // soldr#4012 host: 16 GiB limit, 15.6 GB charged, 11.6 GB inactive file.
        let dir = kernal_api::fs::TemporaryDirectory::new().expect("cgroup fixture");
        std::fs::write(dir.path().join("memory.max"), "17179869184\n").unwrap();
        std::fs::write(dir.path().join("memory.current"), "15580610560\n").unwrap();
        std::fs::write(
            dir.path().join("memory.stat"),
            "anon 2931073024\nfile 12390547456\nactive_file 801099776\ninactive_file 11589472256\n",
        )
        .unwrap();
        let snapshot = HostResourceSnapshot::read_at(dir.path(), &dir.path().join("meminfo"));
        // soldr#4740: clean active_file counts too (file total, no dirty).
        assert_eq!(snapshot.cgroup_inactive_file_bytes, Some(12_390_547_456));
        assert_eq!(
            snapshot.cgroup_headroom(),
            Some(17_179_869_184 - (15_580_610_560 - 12_390_547_456))
        );
    }

    #[test]
    fn ancestor_headroom_respects_parent_memory_high_and_subtracts_inactive_file() {
        let root = kernal_api::fs::TemporaryDirectory::new().expect("cgroup root");
        let slice = root.path().join("gh-lane-forge_ci.slice");
        let leaf = slice.join("job-1.scope");
        std::fs::create_dir_all(&leaf).unwrap();
        // Parent slice sets finite memory.high (12 GiB) with memory.max=max.
        std::fs::write(slice.join("memory.max"), "max\n").unwrap();
        std::fs::write(slice.join("memory.high"), "12884901888\n").unwrap();
        std::fs::write(slice.join("memory.current"), "9663676416\n").unwrap();
        std::fs::write(slice.join("memory.stat"), "inactive_file 1073741824\n").unwrap();
        // Leaf has no limit of its own.
        std::fs::write(leaf.join("memory.max"), "max\n").unwrap();
        std::fs::write(leaf.join("memory.high"), "max\n").unwrap();
        std::fs::write(leaf.join("memory.current"), "1073741824\n").unwrap();

        let headroom = HostResourceSnapshot::ancestor_headroom_at(&leaf, root.path());
        // 12 GiB - (9 GiB - 1 GiB) = 4 GiB.
        assert_eq!(headroom, Some(4 * 1024 * 1024 * 1024));
    }

    #[test]
    fn clean_active_file_is_headroom_but_anon_dirty_and_writeback_stay_used() {
        // soldr#4740: 10 GiB charged = 4 GiB anon + 6 GiB file, of which
        // 1 GiB dirty and 0.5 GiB under writeback; 3 GiB of the file is active.
        const GIB: u64 = 1 << 30;
        let stat = format!(
            "anon {}\nfile {}\nactive_file {}\ninactive_file {}\nfile_dirty {}\nfile_writeback {}\n",
            4 * GIB,
            6 * GIB,
            3 * GIB,
            3 * GIB,
            GIB,
            GIB / 2
        );
        // 6 - 1 - 0.5 = 4.5 GiB reclaimable (more than inactive_file alone).
        assert_eq!(inactive_file(&stat), Some(4 * GIB + GIB / 2));
        let dir = kernal_api::fs::TemporaryDirectory::new().expect("cgroup fixture");
        std::fs::write(dir.path().join("memory.max"), (16 * GIB).to_string()).unwrap();
        std::fs::write(dir.path().join("memory.current"), (10 * GIB).to_string()).unwrap();
        std::fs::write(dir.path().join("memory.stat"), &stat).unwrap();
        let snapshot = HostResourceSnapshot::read_at(dir.path(), &dir.path().join("meminfo"));
        // used = 10 - 4.5 = 5.5 GiB (anon 4 + dirty 1 + writeback 0.5).
        assert_eq!(
            snapshot.cgroup_headroom(),
            Some(16 * GIB - (5 * GIB + GIB / 2))
        );
        // No `file` total: fall back to inactive_file; all-dirty cache is not headroom.
        assert_eq!(inactive_file("inactive_file 123\n"), Some(123));
        assert_eq!(inactive_file("file 100\nfile_dirty 100\n"), Some(0));
        assert_eq!(inactive_file("file 100\nfile_dirty 300\n"), Some(0));
    }

    #[test]
    fn tmpfs_pages_are_used_memory_not_headroom() {
        // soldr#5373: 6 GiB of `file`, 5 GiB of it tmpfs, under memory.high.
        const GIB: u64 = 1 << 30;
        let stat = format!("anon {GIB}\nfile {}\nshmem {}\n", 6 * GIB, 5 * GIB);
        assert_eq!(inactive_file(&stat), Some(GIB));
        let root = kernal_api::fs::TemporaryDirectory::new().expect("cgroup root");
        let leaf = root.path().join("job.scope");
        std::fs::create_dir_all(&leaf).unwrap();
        for (name, value) in [
            ("memory.max", "max".to_string()),
            ("memory.high", (16 * GIB).to_string()),
            ("memory.current", (7 * GIB).to_string()),
            ("memory.stat", stat),
        ] {
            std::fs::write(leaf.join(name), value).unwrap();
        }
        assert_eq!(
            HostResourceSnapshot::ancestor_headroom_at(&leaf, root.path()),
            Some(10 * GIB)
        );
    }

    #[test]
    fn parse_linux_thp_enabled_classifies_kernel_modes() {
        assert_eq!(
            parse_linux_thp_enabled("always [madvise] never\n"),
            Some(true)
        );
        assert_eq!(
            parse_linux_thp_enabled("[always] madvise never\n"),
            Some(true)
        );
        assert_eq!(
            parse_linux_thp_enabled("always madvise [never]\n"),
            Some(false)
        );
        assert_eq!(parse_linux_thp_enabled("unknown"), None);
    }
}
