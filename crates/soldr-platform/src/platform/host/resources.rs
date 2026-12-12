//! Physical CPU topology and host memory/process pressure.

use std::path::Path;

/// `process_rss_bytes(pid)` reads one process's resident set size in bytes.
/// It is the per-process counterpart to [`HostResourceSnapshot`]'s
/// cgroup-wide fields — added for the daemon RSS ceiling (`SOLDR_DAEMON_RSS_
/// CEILING_BYTES`, see `soldr-daemon`'s maintenance module): a cgroup may
/// not exist at all (no `cgroup_v2_dir()`) or may be shared by more than one
/// process, so `cgroup_current_bytes` cannot answer "how much does *this*
/// daemon actually hold". `None` on a platform/host combination that cannot
/// answer (process gone, unreadable procfs, `ps`/API call failed).
///
/// `available_physical_memory_bytes()` is the OS-API counterpart of
/// `/proc/meminfo`'s `MemAvailable` on hosts that have no procfs: Windows
/// `ullAvailPhys`, macOS reclaimable pages (`host_statistics64`), and `None` on Linux,
/// whose answer is [`HostResourceSnapshot::system_available_bytes`].
pub use crate::platform_imp::host::resources::{
    available_physical_memory_bytes, cgroup_v2_dir, commit_charge_mb, physical_cores,
    process_rss_bytes, process_table,
};

const PROC_MEMINFO: &str = "/proc/meminfo";
pub(crate) const CGROUP_V2_ROOT: &str = "/sys/fs/cgroup";

/// Optional memory ceiling for Soldr's admission estimates, in MiB.
pub const MEMORY_BUDGET_MIB_ENV: &str = "SOLDR_MEMORY_BUDGET_MIB";

/// Return the configured positive memory budget in bytes, if present.
pub fn configured_memory_budget_bytes() -> Option<u64> {
    let mib: u64 = std::env::var(MEMORY_BUDGET_MIB_ENV)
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
            let reclaimable = read_text(ancestor.join("memory.stat"))
                .as_deref()
                .and_then(reclaimable_file_cache)
                .unwrap_or(0);
            let headroom = ceiling.saturating_sub(current.saturating_sub(reclaimable));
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
                .and_then(reclaimable_file_cache),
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

fn inactive_file(raw: &str) -> Option<u64> {
    raw.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        (fields.next()? == "inactive_file").then_some(())?;
        fields.next()?.parse().ok()
    })
}

/// Clean reclaimable page cache from cgroup v2 `memory.stat` (soldr#4740).
///
/// Uses `file - file_dirty - file_writeback` when `file` is present so clean
/// reclaimable `active_file` counts as headroom while `anon`, `file_dirty`,
/// and `file_writeback` remain charged as used. Falls back to `inactive_file`
/// when `file` is absent.
fn reclaimable_file_cache(raw: &str) -> Option<u64> {
    let mut file = None;
    let mut file_dirty = 0u64;
    let mut file_writeback = 0u64;
    let mut inactive = None;
    for line in raw.lines() {
        let mut fields = line.split_whitespace();
        let (Some(name), Some(value)) = (fields.next(), fields.next()) else {
            continue;
        };
        let Ok(bytes) = value.parse::<u64>() else {
            continue;
        };
        match name {
            "file" => file = Some(bytes),
            "file_dirty" => file_dirty = bytes,
            "file_writeback" => file_writeback = bytes,
            "inactive_file" => inactive = Some(bytes),
            _ => {}
        }
    }
    file.map(|bytes| bytes.saturating_sub(file_dirty.saturating_add(file_writeback)))
        .or(inactive)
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
        assert_eq!(snapshot.cgroup_inactive_file_bytes, Some(11_589_472_256));
        assert_eq!(
            snapshot.cgroup_headroom(),
            Some(17_179_869_184 - (15_580_610_560 - 11_589_472_256))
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
    fn admission_memory_counts_clean_active_file_as_headroom_and_charges_dirty_and_anon() {
        const GIB: u64 = 1024 * 1024 * 1024;
        const MIB: u64 = 1024 * 1024;

        let root = kernal_api::fs::TemporaryDirectory::new().expect("cgroup root");
        let slice = root.path().join("gh.slice");
        let leaf = slice.join("job.scope");
        std::fs::create_dir_all(&leaf).unwrap();

        // 16 GiB limit, 14 GiB charged: 3 GiB anon + 11 GiB file
        // (9 GiB active_file + 2 GiB inactive_file), with 1 GiB dirty + 512 MiB writeback.
        // Clean reclaimable file = 11 GiB - 1.5 GiB = 9.5 GiB -> used = 4.5 GiB -> headroom = 11.5 GiB.
        std::fs::write(slice.join("memory.max"), format!("{}\n", 16 * GIB)).unwrap();
        std::fs::write(slice.join("memory.current"), format!("{}\n", 14 * GIB)).unwrap();
        std::fs::write(
            slice.join("memory.stat"),
            format!(
                "anon {}\nfile {}\nactive_file {}\ninactive_file {}\nfile_dirty {}\nfile_writeback {}\n",
                3 * GIB,
                11 * GIB,
                9 * GIB,
                2 * GIB,
                GIB,
                512 * MIB,
            ),
        )
        .unwrap();
        std::fs::write(leaf.join("memory.max"), "max\n").unwrap();
        std::fs::write(leaf.join("memory.current"), format!("{}\n", GIB)).unwrap();

        let snap = HostResourceSnapshot::read_admission_memory_at(
            Some(&leaf),
            root.path(),
            Some("MemAvailable: 67108864 kB\n"),
        );
        let expected_headroom = 16 * GIB - (14 * GIB - (11 * GIB - GIB - 512 * MIB));
        assert_eq!(snap.cgroup_headroom(), Some(expected_headroom));
        assert_eq!(
            snap.effective_available_memory_bytes(),
            Some(expected_headroom)
        );

        // When `file` is absent from memory.stat, fall back to `inactive_file`.
        std::fs::write(
            slice.join("memory.stat"),
            format!("anon {}\ninactive_file {}\n", 3 * GIB, 2 * GIB),
        )
        .unwrap();
        let fallback = HostResourceSnapshot::read_admission_memory_at(
            Some(&leaf),
            root.path(),
            Some("MemAvailable: 67108864 kB\n"),
        );
        assert_eq!(fallback.cgroup_headroom(), Some(4 * GIB));
    }
}
